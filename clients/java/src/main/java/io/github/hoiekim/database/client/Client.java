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
