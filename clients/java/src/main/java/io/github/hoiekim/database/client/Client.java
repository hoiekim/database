package io.github.hoiekim.database.client;

import java.io.IOException;
import java.io.PipedInputStream;
import java.io.PipedOutputStream;
import java.util.ArrayList;
import java.util.List;
import java.util.Optional;
import java.util.function.BiFunction;
import java.util.function.Function;
import java.util.stream.Collectors;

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
    /** How long one wait for a named lock lasts, so a statement timeout cannot cut the wait. */
    private static final long LOCK_SLICE_MS = 5_000;
    /**
     * The most runs {@link #transaction} gives, in all, to work that came to
     * several shards of a sharded database.
     */
    private static final int RUNS_ACROSS = 24;

    private final Config config;
    final Pool pool;
    /** What the client keeps of a sharded database: see {@link #onItsShard}. */
    final Shards shards = new Shards();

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
        Response answer = onItsShard(request, Conn::call);
        if (answer != null) {
            return answer;
        }
        try (Lease lease = pool.acquire()) {
            return lease.conn().call(request);
        }
    }

    /**
     * Sends a statement or a batch of a sharded database, outside a
     * transaction, straight to the shard that holds every row it names, by
     * {@code send} on a connection to that shard, and gives the answer. Gives
     * null where there is no such shard, or the database is not sharded: the
     * request then goes to the database itself. A shard that says the map
     * this client keeps is old has run nothing: the map is read again, and
     * null is given, so that the request goes to the database itself that
     * once. Any other error is thrown, as on any connection, and nothing is
     * sent again.
     */
    private <T> T onItsShard(Request request, BiFunction<Conn, Request, T> send) {
        switch (request.kind) {
            case Codec.QUERY, Codec.INSERT, Codec.UPDATE, Codec.DELETE, Codec.PREPARED, Codec.BATCH -> {}
            default -> {
                return null;
            }
        }
        if (!pool.sharded) {
            return null;
        }
        int shard = shards.shardFor(shards.read(pool), request);
        if (shard < 0) {
            return null;
        }
        try (Lease lease = shards.pool(pool, shard).acquire()) {
            return send.apply(lease.conn(), Shards.fresh(request));
        } catch (DbException e) {
            if (e.code() != ErrorCode.WRONG_SHARD) {
                throw e;
            }
        }
        shards.readAgain(pool);
        return null;
    }

    /** Whether the server answers: throws if it does not. */
    public void ping() {
        ok(call(new Request(Codec.PING)));
    }

    /**
     * In a sharded database: creates a table whose rows are split between
     * the shards by {@code keyColumns}, the first columns of its primary
     * key. Rows that agree on them are in one shard, and a statement that
     * names them runs on that shard alone. An error if a table of that name
     * exists. {@link #createTable} is refused on a sharded database.
     *
     * @throws DbException with {@link ErrorCode#INVALID_REQUEST}, before
     *     anything is sent, if {@code keyColumns} is empty or is not the
     *     first columns of the table's primary key
     */
    public void createShardedTable(TableDef table, List<String> keyColumns) {
        List<String> primaryKey = table.spec().primaryKey();
        List<String> key = List.copyOf(keyColumns);
        if (key.isEmpty() || key.size() > primaryKey.size() || !primaryKey.subList(0, key.size()).equals(key)) {
            throw new DbException(ErrorCode.INVALID_REQUEST, "the shard key of table " + quoted(table.spec().name())
                    + " is the first columns of its primary key " + quoted(primaryKey) + ": not " + quoted(key));
        }
        ok(call(new Request(Codec.SHARD, Codec.SHARD_CREATE_TABLE, table.spec(), (long) key.size(), false)));
    }

    /**
     * In a sharded database: creates a reference table, copied whole into
     * every shard. For small tables read beside the others and seldom
     * written: every statement finds it on its own shard, and a write to it
     * is made on all of them or on none. An error if a table of that name
     * exists.
     */
    public void createReferenceTable(TableDef table) {
        ok(call(new Request(Codec.SHARD, Codec.SHARD_CREATE_TABLE, table.spec(), 0L, false)));
    }

    /** Closes idle connections. The client can still be used and will reconnect. */
    @Override
    public void close() {
        pool.clear();
        shards.clear();
    }

    // ----------------------------------------------------------- transactions

    private Transaction begin(TxnKind kind) {
        Lease lease = pool.acquire();
        long lockWaitMs = Conn.millis(config.lockWait());
        if (pool.sharded) {
            lease.release();
            return across(kind);
        }
        try {
            ok(lease.conn().call(new Request(Codec.BEGIN, kind, lockWaitMs)));
        } catch (RuntimeException | Error e) {
            lease.release();
            throw e;
        }
        return new Transaction(lease, kind, lockWaitMs, false);
    }

    /**
     * A transaction that begins on the server with its first statement: the
     * two travel as one request. Until then nothing has been sent, and it
     * reads and holds nothing.
     */
    Transaction beginLater(TxnKind kind) {
        Lease lease = pool.acquire();
        if (pool.sharded) {
            lease.release();
            return across(kind);
        }
        return new Transaction(lease, kind, Conn.millis(config.lockWait()), true);
    }

    /** A transaction of a sharded database, which has begun nowhere: it begins on each shard its statements come to, and on none before. */
    private Transaction across(TxnKind kind) {
        return new Transaction(new Across(pool, shards, kind, Conn.millis(config.lockWait())), kind);
    }

    /**
     * Starts a transaction that is the database's only writer until it
     * ends. It waits for any other writer to finish, and every other writer
     * then waits for it: keep it short. Its commit cannot conflict. On a
     * sharded database it is the only writer of one shard, and a statement
     * of it for a second is refused with {@link ErrorCode#SEVERAL_SHARDS}.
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
     * other writers (see {@link #beginOptimistic()}), so that it holds nobody
     * up while it waits for its statements' answers. If another writer's
     * commit then proves to have changed something it read, that run is
     * undone whole and {@code work} is called again: once more the same way,
     * and after that as the database's only writer, which cannot fail so.
     * {@code work} should therefore do nothing but talk to the database
     * through the transaction it is given; use {@link #exclusive} for work
     * that must run exactly once.
     *
     * <p>How many runs it gets beside the others is
     * {@link Config#optimisticRuns()}, 2 unless set. While more than a third
     * of this client's transactions conflict on their first run, a second
     * such run would mostly conflict again, and a transaction that conflicts
     * goes straight to the write lock instead; and only one transaction in
     * eight is then run beside the others at all, which is enough to notice
     * when the conflicts are over.
     *
     * <p>On a sharded database the only writer is one shard's. Work whose run
     * came to several shards, or that, run as the only writer, comes to a
     * second and is refused ({@link ErrorCode#SEVERAL_SHARDS}), is run beside
     * the others again, and again after each conflict, until it commits or
     * has had 24 runs in all: the last conflict is then thrown.
     *
     * <p>The transaction begins on the server with its first statement, not
     * when {@code work} is called: the two are sent as one request. What it
     * sees of the database is as of that statement. (For statements that
     * need nothing from each other's answers, {@link #batch} sends the whole
     * transaction as one.)
     */
    public <T> T transaction(Function<Transaction, T> work) {
        // Where conflicts are the rule, a run beside the others mostly
        // conflicts: a second such run is not made, and of the first runs
        // only enough to notice when that is over.
        int first = pool.firstRun();
        // Whether the run as the only writer was refused because the work
        // came to a second shard of a sharded database, where the only
        // writer is one shard's: the work is then run beside the others
        // again, and never as the only writer.
        boolean across = false;
        RuntimeException conflict = null;
        for (int run = 0; !across || run < RUNS_ACROSS; run++) {
            if (across && run > 1) {
                // After the second run each waits a moment first, more each
                // time up to 10 ms, for the commits it conflicts with to be over.
                try {
                    Thread.sleep(Math.min(run, 10));
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                    throw new DbException(ErrorCode.CONNECTION, "interrupted between runs of a transaction");
                }
            }
            if (!across && (run >= config.optimisticRuns() || (run == 0 ? first == 0 : pool.contended()))) {
                Transaction alone = beginLater(TxnKind.EXCLUSIVE);
                T value;
                try {
                    value = work.apply(alone);
                } catch (RuntimeException e) {
                    across = alone.cameToSeveralShards();
                    alone.close();
                    if (!across) {
                        throw e;
                    }
                    continue;
                } catch (Error e) {
                    alone.close();
                    throw e;
                }
                try {
                    alone.commit();
                } catch (DbException e) {
                    if (e.code() != ErrorCode.SEVERAL_SHARDS && !alone.cameToSeveralShards()) {
                        throw e;
                    }
                    across = true;
                    continue;
                }
                return value;
            }
            Transaction tx = beginLater(TxnKind.OPTIMISTIC);
            T value;
            try {
                value = work.apply(tx);
            } catch (RuntimeException e) {
                boolean conflicted = tx.isConflicted();
                tx.close();
                if (!conflicted) {
                    throw e;
                }
                if (run == 0) {
                    pool.noteFirstRun(true, 1);
                }
                // One that came to several shards cannot be their only writer.
                across |= tx.spansShards();
                conflict = e;
                continue;
            } catch (Error e) {
                tx.close();
                throw e;
            }
            try {
                tx.commit();
            } catch (DbException e) {
                if (e.code() != ErrorCode.CONFLICT) {
                    throw e;
                }
                if (run == 0) {
                    pool.noteFirstRun(true, 1);
                }
                across |= tx.spansShards();
                conflict = e;
                continue;
            }
            if (run == 0) {
                pool.noteFirstRun(false, first);
            }
            return value;
        }
        // Each of its runs beside the others conflicted: the last one's.
        throw conflict;
    }

    /**
     * Runs {@code work.apply(tx)}, once, in a transaction that is the
     * database's only writer while it runs (see {@link #begin()}): commits if
     * it returns, rolls back if it throws. It becomes the writer with its
     * first statement, which is when it begins on the server.
     */
    public <T> T exclusive(Function<Transaction, T> work) {
        Transaction tx = beginLater(TxnKind.EXCLUSIVE);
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

    /**
     * The same for a transaction that only reads: {@code work} sees one
     * moment of the database, that of its first statement.
     */
    public <T> T read(Function<Transaction, T> work) {
        try (Transaction tx = beginLater(TxnKind.READ)) {
            return work.apply(tx);
        }
    }

    /**
     * Runs the statements of {@code batch} as one transaction, in one
     * request: all of them take effect or none does, nothing else is
     * written between them, and they are on disk when this returns. Gives
     * one result for each statement, in order. A batch of no statements
     * sends nothing and gives none.
     *
     * <p>This is for a transaction whose statements need nothing from each
     * other's answers. Where {@link #transaction} talks to the server once
     * per statement and may be run again after a conflict, a batch is one
     * round trip and runs once, as the database's only writer for the moment
     * it takes. A statement can still be made a condition of the rest: see
     * {@link Batch#expect}. A batch of queries alone reads one moment of the
     * database and holds nobody up.
     *
     * @throws DbException with the error of the statement that failed, or
     *     {@link ErrorCode#UNMET}; nothing of the batch then took effect
     */
    public List<Rows> batch(Batch batch) {
        int statements = batch.size();
        if (statements == 0) {
            return List.of();
        }
        Request request = batch.request();
        List<Response> answers = onItsShard(request, (conn, sent) -> conn.callBatch(sent, statements));
        if (answers == null) {
            try (Lease lease = pool.acquire()) {
                answers = lease.conn().callBatch(request, statements);
            }
        }
        List<Rows> results = new ArrayList<>(statements);
        for (Response answer : answers) {
            results.add(rows(answer));
        }
        return List.copyOf(results);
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

    /**
     * The roles of this client's database: who else may connect to it, and
     * what they may do. For a client that connected with the database's own
     * password or the administrator's, not as a role.
     */
    public Roles roles() {
        return new Roles(this);
    }

    /** How much of a dump a move holds between the source and the destination. */
    private static final int MOVE_BUFFER = 1 << 20;

    /**
     * Moves a database from one server to another, with everything it holds:
     * tables, rows, counters, roles and its password. {@code source} and
     * {@code destination} are clients with each server's administrator's
     * password; the source's needs a pool of two connections at least, one
     * to hold the database and one to dump it. Returns the bytes copied.
     *
     * <p>The database takes no write from the moment the move begins: a
     * write is answered {@link ErrorCode#UNAVAILABLE}, and reads go on (see
     * {@link Admin#hold}). It is then copied as it stands, and dropped from
     * the source only once the destination holds all of it. So every commit
     * acknowledged before the move is at the destination after it, and none
     * was acknowledged during it. A move that fails, or is cut off, before
     * the destination has been sent the end of the restore leaves the
     * database on the source, taking writes again, and nothing at the
     * destination.
     *
     * <p>The outcomes that are not one of those two come after that. The
     * connection to the source lost while it is asked to drop the database:
     * whether it did is then not known here. The connection to the
     * destination lost once it has been sent the end of the restore: whether
     * the destination put the database in place is not known here. Either
     * error says so and what to look at, and nothing is removed. And a move
     * cut off once the destination has been sent that end (this process or
     * the source killed) may leave the database on both; the source's then
     * takes writes again and is the one to keep.
     */
    public static long moveDatabase(Client source, Client destination, String name) {
        if (destination.admin().listDatabases().contains(name)) {
            throw new DbException(ErrorCode.ALREADY_EXISTS,
                    "the destination already has a database " + quoted(name) + ": nothing was moved");
        }
        try (Held held = source.admin().hold(name)) {
            long bytes = copy(source, destination, name);
            try {
                held.dropDatabase();
            } catch (DbException e) {
                if (e.code() == ErrorCode.CONNECTION) {
                    throw new DbException(ErrorCode.CONNECTION, "database " + quoted(name) + " was copied to the destination,"
                            + " and the connection to the source was lost as it was asked to drop it: " + e.message()
                            + ". Look at the source (`database list`). If it no longer has " + quoted(name)
                            + ", the move is done. If it has, it takes writes again and is the one to keep: drop the copy at"
                            + " the destination");
                }
                // The source refused, and keeps the database: the copy goes.
                String copy;
                try {
                    destination.admin().dropDatabase(name);
                    copy = "the copy at the destination was removed";
                } catch (DbException cleaning) {
                    copy = "the copy at the destination could not be removed (" + cleaning.message() + "): drop it there";
                }
                throw new DbException(e.code(), "database " + quoted(name) + " was not moved: the source would not drop it ("
                        + e.message() + "); it takes writes again, and " + copy);
            }
            return bytes;
        }
    }

    /**
     * The held database's dump, from the source into a restore at the
     * destination as it is read: the dump on a thread of its own, which waits
     * whenever the restore is a buffer behind.
     */
    private static long copy(Client source, Client destination, String name) {
        PipedInputStream from = new PipedInputStream(MOVE_BUFFER);
        PipedOutputStream into;
        try {
            into = new PipedOutputStream(from);
        } catch (IOException e) {
            throw new IllegalStateException(e);
        }
        long[] dumped = new long[1];
        RuntimeException[] dumpFailed = new RuntimeException[1];
        Thread dump = new Thread(() -> {
            try (into) {
                dumped[0] = source.admin().dump(into, List.of(name));
            } catch (IOException e) {
                // The restore stopped reading, and its reason is the one.
                dumpFailed[0] = new DbException(ErrorCode.IO, "writing the dump: " + e.getMessage());
            } catch (RuntimeException e) {
                dumpFailed[0] = e;
            }
        }, "database-move-dump");
        dump.setDaemon(true);
        dump.start();
        DbException restoreFailed = null;
        try (from) {
            destination.admin().restore(from, false);
        } catch (DbException e) {
            restoreFailed = e;
        } catch (IOException e) {
            restoreFailed = new DbException(ErrorCode.IO, "reading the dump: " + e.getMessage());
        }
        // When the restore ended early, its end of the pipe is closed, and
        // the dump stops at its next write instead of waiting for a reader.
        boolean interrupted = false;
        while (true) {
            try {
                dump.join();
                break;
            } catch (InterruptedException e) {
                interrupted = true;
            }
        }
        if (interrupted) {
            Thread.currentThread().interrupt();
        }
        // A restore that failed stopped the dump too: its reason is the one.
        if (restoreFailed != null && restoreFailed.code() == ErrorCode.CONNECTION) {
            // Lost on the way, the restore's end may have reached the
            // destination, which then put the database in place.
            throw new DbException(restoreFailed.code(), "database " + quoted(name)
                    + " was not moved: the connection to the destination was lost (" + restoreFailed.message()
                    + "); it takes writes again here; if the destination now has " + quoted(name)
                    + " (`database list` there), drop it there");
        }
        if (restoreFailed != null) {
            throw new DbException(restoreFailed.code(), "database " + quoted(name)
                    + " was not moved: the destination did not take it: " + restoreFailed.message());
        }
        if (dumpFailed[0] != null) {
            // The restore ended on a stream that did: it loaded nothing, or
            // it would have failed. Nothing is left to chance.
            try {
                destination.admin().dropDatabaseIfExists(name);
            } catch (DbException ignored) {
                // The move has failed either way; that is what is said.
            }
            RuntimeException e = dumpFailed[0];
            ErrorCode code = e instanceof DbException db ? db.code() : ErrorCode.IO;
            String why = e instanceof DbException db ? db.message() : String.valueOf(e.getMessage());
            throw new DbException(code, "database " + quoted(name) + " was not moved: the source did not give it whole: " + why);
        }
        return dumped[0];
    }

    /**
     * A name as Rust's {@code {:?}} writes it, as the other clients' messages
     * do: what Rust takes for unprintable, and the combining marks, escaped.
     * Unlike Rust, the few other characters Unicode counts as extending a
     * grapheme (such as U+09BE) are written as they are, and so is a
     * character the two take from different versions of Unicode.
     */
    static String quoted(String name) {
        StringBuilder out = new StringBuilder("\"");
        name.codePoints().forEach(c -> {
            switch (c) {
                case '"', '\\' -> out.append('\\').appendCodePoint(c);
                case 0 -> out.append("\\0");
                case '\t' -> out.append("\\t");
                case '\r' -> out.append("\\r");
                case '\n' -> out.append("\\n");
                default -> {
                    int type = Character.getType(c);
                    if (type == Character.CONTROL || type == Character.FORMAT || type == Character.UNASSIGNED
                            || type == Character.SURROGATE || type == Character.PRIVATE_USE
                            || type == Character.LINE_SEPARATOR || type == Character.PARAGRAPH_SEPARATOR
                            || (type == Character.SPACE_SEPARATOR && c != ' ')
                            || type == Character.NON_SPACING_MARK || type == Character.ENCLOSING_MARK) {
                        out.append("\\u{").append(Integer.toHexString(c)).append('}');
                    } else {
                        out.appendCodePoint(c);
                    }
                }
            }
        });
        return out.append('"').toString();
    }

    /** Names as Rust's {@code {:?}} writes a list of them: {@code ["a", "b"]}. */
    static String quoted(List<String> names) {
        return names.stream().map(Client::quoted).collect(Collectors.joining(", ", "[", "]"));
    }
}
