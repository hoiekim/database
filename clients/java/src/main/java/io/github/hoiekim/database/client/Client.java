package io.github.hoiekim.database.client;

import java.util.Optional;
import java.util.function.Function;

/**
 * A handle on the database, safe to share between threads. It keeps a
 * small pool of connections and opens them as they are needed.
 *
 * <pre>{@code
 * try (Client db = Client.connect("database://shop:secret@localhost")) {
 *     db.insert(Insert.into("users").set("name", "ann"));
 * }
 * }</pre>
 */
public final class Client extends Db implements AutoCloseable {
    /**
     * How many times {@link #transaction} runs its work beside other writers
     * before it runs it as the only one.
     */
    static final int OPTIMISTIC_RUNS = 2;

    /** How long one wait for a named lock lasts, so a statement timeout cannot cut the wait. */
    private static final long LOCK_SLICE_MS = 5_000;

    private final Config config;
    final Pool pool;

    private Client(Config config, Connector connector) {
        this.config = config;
        this.pool = new Pool(config, connector);
    }

    /**
     * Builds a client from a {@code database://} URL without opening a
     * connection. A malformed URL still throws here; connections open on
     * the first request, so a service can start while the database is
     * temporarily unreachable.
     */
    public static Client lazy(String url) {
        return new Client(Config.fromUrl(url), null);
    }

    /** The same from a {@link Config}. */
    public static Client lazy(Config config) {
        return new Client(config, null);
    }

    /**
     * The same with a {@link Connector}: the connections are the ones it
     * opens, and the address in {@code config} is not used.
     */
    public static Client lazy(Config config, Connector connector) {
        return new Client(config, connector);
    }

    /** Connects to a {@code database://} URL, checking the address and the password with one connection. */
    public static Client connect(String url) {
        return checked(lazy(url));
    }

    /** The same from a {@link Config}. */
    public static Client connect(Config config) {
        return checked(lazy(config));
    }

    /**
     * The same with a {@link Connector}: the connections are the ones it
     * opens, and the address in {@code config} is not used.
     */
    public static Client connect(Config config, Connector connector) {
        return checked(lazy(config, connector));
    }

    private static Client checked(Client client) {
        client.ping();
        return client;
    }

    /** Where the client connects, and how. */
    public Config config() {
        return config;
    }

    @Override
    Response call(Request request) {
        try (Lease lease = pool.acquire()) {
            return lease.conn().call(request);
        }
    }

    /** Whether the server answers: throws if it does not. */
    public void ping() {
        ok(call(new Request(Codec.PING)));
    }

    /** Closes idle connections. The client can still be used and will reconnect. */
    @Override
    public void close() {
        pool.clear();
    }

    // ----------------------------------------------------------- transactions

    private Transaction begin(TxnKind kind) {
        Lease lease = pool.acquire();
        try {
            ok(lease.conn().call(new Request(Codec.BEGIN, kind, Conn.millis(config.lockWait()))));
        } catch (RuntimeException | Error e) {
            lease.release();
            throw e;
        }
        lease.held = true;
        return new Transaction(lease);
    }

    /**
     * Starts a transaction that is the database's only writer until it
     * ends. It waits for any other writer to finish, and every other writer
     * then waits for it: keep it short. Its commit cannot conflict.
     */
    public Transaction begin() {
        return begin(TxnKind.EXCLUSIVE);
    }

    /**
     * Starts a transaction that may write and holds nobody up: it runs
     * beside other writers, on a copy of the database that only it sees. Its
     * {@code commit} checks that no commit made meanwhile has changed
     * anything it was told; if one has, the commit fails with
     * {@link ErrorCode#CONFLICT}, nothing of the transaction takes effect,
     * and it can be run again. {@link #transaction} does all of that.
     */
    public Transaction beginOptimistic() {
        return begin(TxnKind.OPTIMISTIC);
    }

    /**
     * Starts a transaction that only reads. It sees the database as of this
     * moment whatever is written meanwhile, and blocks nobody.
     */
    public Transaction beginRead() {
        return begin(TxnKind.READ);
    }

    /**
     * Runs {@code work.apply(tx)} in a writing transaction: commits if it
     * returns, rolls back if it throws. The result is as if nothing else had
     * written while it ran.
     *
     * <p>{@code work} may be called more than once. It runs first beside
     * other writers (see {@link #beginOptimistic()}). If another writer's
     * commit then proves to have changed something it read, that run is
     * undone whole and {@code work} is called again: once more the same way,
     * and after that as the database's only writer, which cannot fail so.
     * {@code work} should therefore do nothing but talk to the database
     * through the transaction it is given; use {@link #exclusive} for work
     * that must run exactly once.
     */
    public <T> T transaction(Function<Transaction, T> work) {
        for (int run = 0; run < OPTIMISTIC_RUNS; run++) {
            Transaction tx = beginOptimistic();
            T value;
            try {
                value = work.apply(tx);
            } catch (RuntimeException e) {
                boolean conflicted = tx.isConflicted();
                tx.close();
                if (conflicted) {
                    continue;
                }
                throw e;
            } catch (Error e) {
                tx.close();
                throw e;
            }
            try {
                tx.commit();
                return value;
            } catch (DbException e) {
                if (e.code() != ErrorCode.CONFLICT) {
                    throw e;
                }
            }
        }
        return exclusive(work);
    }

    /**
     * Runs {@code work.apply(tx)}, once, in a transaction that is the
     * database's only writer while it runs (see {@link #begin()}).
     */
    public <T> T exclusive(Function<Transaction, T> work) {
        Transaction tx = begin();
        T value;
        try {
            value = work.apply(tx);
        } catch (RuntimeException | Error e) {
            tx.close();
            throw e;
        }
        tx.commit();
        return value;
    }

    /**
     * Runs {@code work.apply(tx)}, once, in a transaction that is the
     * database's only writer while it runs, as {@link #exclusive} does, but
     * without first waiting for the commits before it to reach the disk: for
     * transactions that queue for the same rows.
     *
     * <p>An {@code exclusive} transaction shows {@code work} only what is on
     * disk, so each begins by waiting for the sync of the one before it, and
     * a queue of them moves at one sync apiece. Here {@code work} reads the
     * newest commit as it stands, which a crash in the next moment may still
     * take back, and nothing leaves this call until that cannot happen: the
     * value {@code work} returns, or what it throws, is given to the caller
     * only once every commit the transaction read is on disk, and its own
     * with them. The transactions then follow each other as fast as they run
     * and share the syncs.
     *
     * <p>If that never comes to pass, because the disk fails first, the call
     * throws the disk's error whatever {@code work} did: what {@code work}
     * made of a commit that may never have been is nobody's to act on.
     *
     * <p>The price is a rule for {@code work}: it must do nothing but talk to
     * the database through the transaction it is given. Whatever else it did
     * with what it read (a message sent, a line written) could be about a
     * commit that, after a crash, was never made. What it returns is safe to
     * act on, as with any other transaction.
     *
     * <p>Only a database held in this process ({@code kim.hoie:database}) has
     * such transactions. Over a connection to a server this is
     * {@code exclusive}.
     */
    public <T> T serial(Function<Transaction, T> work) {
        Lease lease = pool.acquire();
        boolean serial;
        try {
            serial = lease.conn().beginSerial(config.lockWait());
        } catch (RuntimeException | Error e) {
            lease.release();
            throw e;
        }
        if (!serial) {
            lease.release();
            return exclusive(work);
        }
        lease.held = true;
        Transaction tx = new Transaction(lease);
        T value;
        try {
            value = work.apply(tx);
        } catch (RuntimeException | Error e) {
            // What work threw may rest on what it read, so it is the
            // caller's only once that is on disk, which is what the rollback
            // waits for. If the wait fails (the disk did, and the commit
            // work read may be one that never was), the caller is told that
            // and not what work made of the commit. A transaction work ended
            // itself has waited already.
            if (!tx.isEnded()) {
                try {
                    tx.rollback();
                } catch (RuntimeException lost) {
                    lost.addSuppressed(e);
                    throw lost;
                }
            }
            throw e;
        }
        tx.commit();
        return value;
    }

    /** The same for a transaction that only reads: {@code work} sees one moment of the database. */
    public <T> T read(Function<Transaction, T> work) {
        try (Transaction tx = beginRead()) {
            return work.apply(tx);
        }
    }

    // ------------------------------------------------------------ named locks

    /**
     * Takes the named lock, waiting as long as it takes. The lock belongs to
     * the guard, not to a transaction: it is held until
     * {@link LockGuard#unlock()}. For work that only one process should do
     * at a time, such as migrations.
     */
    public LockGuard lock(String name) {
        while (true) {
            Optional<LockGuard> guard = lockFor(name, LOCK_SLICE_MS);
            if (guard.isPresent()) {
                return guard.get();
            }
        }
    }

    /** Takes the named lock if nobody holds it. */
    public Optional<LockGuard> tryLock(String name) {
        return lockFor(name, 0);
    }

    private Optional<LockGuard> lockFor(String name, long waitMs) {
        Lease lease = pool.acquire();
        Response response;
        try {
            response = lease.conn().call(new Request(Codec.LOCK, name, waitMs));
            if (response.kind != Codec.R_FLAG) {
                throw unexpected("lock");
            }
        } catch (RuntimeException | Error e) {
            lease.release();
            throw e;
        }
        if ((Boolean) response.value) {
            lease.held = true;
            return Optional.of(new LockGuard(lease, name));
        }
        lease.release();
        return Optional.empty();
    }

    /** Server-wide operations. Most need the administrator's password. */
    public Admin admin() {
        return new Admin(this);
    }
}
