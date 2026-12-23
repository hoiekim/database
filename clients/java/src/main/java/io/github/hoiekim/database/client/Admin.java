package io.github.hoiekim.database.client;

import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.Arrays;
import java.util.List;
import java.util.Objects;

/** Server-wide operations; see {@link Client#admin()}. */
public final class Admin {
    /** How much of a dump goes in one request of a restore. */
    private static final int RESTORE_CHUNK = 1 << 20;

    private final Client client;

    Admin(Client client) {
        this.client = client;
    }

    private Response call(Object... args) {
        return client.call(new Request(Codec.ADMIN, args));
    }

    public void createDatabase(String name, String password) {
        Db.ok(call(Codec.CREATE_DATABASE, name, password, false));
    }

    public void createDatabaseIfNotExists(String name, String password) {
        Db.ok(call(Codec.CREATE_DATABASE, name, password, true));
    }

    /**
     * Asks a server of a cluster to make a sharded database: one database to
     * whoever connects to it by its name, held as {@code shards} shards, a
     * power of two from 1 to 1024, each a database of the cluster with this
     * password. Its tables are made with {@link Client#createShardedTable}
     * and {@link Client#createReferenceTable}. An error if a database of
     * that name exists; a server that is not one of a cluster refuses with
     * {@link ErrorCode#INVALID_REQUEST}.
     */
    public void createShardedDatabase(String name, String password, int shards) {
        createSharded(name, password, shards, false);
    }

    /** Makes a sharded database unless a database of that name exists. Does not compare the shards. */
    public void createShardedDatabaseIfNotExists(String name, String password, int shards) {
        createSharded(name, password, shards, true);
    }

    private void createSharded(String name, String password, int shards, boolean ifNotExists) {
        Db.ok(call(Codec.CREATE_SHARDED, Objects.requireNonNull(name, "name"), Objects.requireNonNull(password, "password"),
                (long) shards, ifNotExists));
    }

    /**
     * Asks a server of a cluster to make database {@code name} sharded where
     * it is, of at least {@code shards} shards, with nothing copied and
     * writes refused only for moments ({@code docs/SCALING.md}, section 7).
     * A database that is not sharded names each of its tables in
     * {@code tables} with the columns it is split by, the first of its
     * primary key, or none for a reference table, sent in the list's order;
     * a table that may not be what that makes it is refused by name, and
     * nothing is changed. Of a sharded database, {@code tables} is empty,
     * and shards are split until there are {@code shards}.
     */
    public void shardDatabase(String name, int shards, List<ShardKey> tables) {
        Db.ok(call(Codec.SHARD_DATABASE, Objects.requireNonNull(name, "name"), (long) shards, List.copyOf(tables)));
    }

    /**
     * Splits the shards of a sharded database until there are
     * {@code shards}: {@link #shardDatabase(String, int, List)} with no tables.
     */
    public void shardDatabase(String name, int shards) {
        shardDatabase(name, shards, List.of());
    }

    /** Removes a database and its files. */
    public void dropDatabase(String name) {
        Db.ok(call(Codec.DROP_DATABASE, name, false));
    }

    public void dropDatabaseIfExists(String name) {
        Db.ok(call(Codec.DROP_DATABASE, name, true));
    }

    public void setPassword(String name, String password) {
        Db.ok(call(Codec.SET_PASSWORD, name, password));
    }

    @SuppressWarnings("unchecked")
    public List<String> listDatabases() {
        Response response = call(Codec.LIST_DATABASES);
        if (response.kind != Codec.R_NAMES) {
            throw Db.unexpected("list databases");
        }
        return (List<String>) response.value;
    }

    /** Moves everything the log holds into the data file. */
    public void checkpoint() {
        Db.ok(call(Codec.CHECKPOINT));
    }

    private String text(int sub, String what) {
        Response response = call(sub);
        if (response.kind != Codec.R_TEXT) {
            throw Db.unexpected(what);
        }
        return (String) response.value;
    }

    /**
     * Verifies the files of the connection's database, or of every database
     * on an administering connection. Returns a report; throws if anything is
     * wrong.
     */
    public String check() {
        return text(Codec.CHECK, "check");
    }

    public String stats() {
        return text(Codec.STATS, "stats");
    }

    private String text(String what, Object... args) {
        Response response = call(args);
        if (response.kind != Codec.R_TEXT) {
            throw Db.unexpected(what);
        }
        return (String) response.value;
    }

    /** A base of every database; see {@link #base(List)}. */
    public String base() {
        return base(List.of());
    }

    /**
     * Writes a base of the named databases, or of all of them when none is
     * named, to the server's archive (its {@code DATABASE_ARCHIVE}): the
     * data file as of a checkpoint, which the archived log after it brings
     * to any later moment. The server writes one by itself where the archive
     * has none; a newer one makes a recovery shorter, and lets what is older
     * be removed from the archive. Returns a line for each base.
     */
    public String base(List<String> databases) {
        return text("base", Codec.BASE, List.copyOf(databases));
    }

    /**
     * Reads the server's archive and reports what it holds of the histories
     * {@code history} names: a database's name, one history's name, or the
     * empty string for all of them. Throws if one is not whole: a base or a
     * log file is damaged or missing. With {@code commits}, the report has a
     * line for every commit: its position in the log, as
     * {@link Moment#position} takes it, and its time.
     */
    public String archive(String history, boolean commits) {
        return text("archive", Codec.ARCHIVE, Objects.requireNonNull(history, "history"), commits);
    }

    /**
     * Makes the database {@code target} what {@code from} held at the moment
     * {@code to}, from the server's archive. {@code from} is a database's
     * name, or the name of one history in the archive. {@code target} must
     * not exist unless {@code replace} is given; replaced, it keeps its
     * password, and new, it takes {@code password}. The server is as it was
     * if this fails. Returns a report.
     */
    public String recover(String from, Moment to, String target, boolean replace, String password) {
        return text("recover", Codec.RECOVER, Objects.requireNonNull(from, "from"), Objects.requireNonNull(to, "to"),
                Objects.requireNonNull(target, "target"), replace, Objects.requireNonNull(password, "password"));
    }

    /**
     * Holds the named database for a move to another server: once this
     * returns it takes no write, and a dump taken from then on holds every
     * commit it ever acknowledged. Reads go on. The hold occupies one of the
     * client's connections and lasts as long as the guard: released, or lost
     * with its connection or with the server, the database takes writes
     * again. Only a server built with the cluster feature holds a database;
     * another refuses with {@link ErrorCode#INVALID_REQUEST}. See
     * {@link Client#moveDatabase}.
     */
    public Held hold(String name) {
        Lease lease = client.pool.acquire();
        // Closed when the guard goes, never used again by another.
        lease.held = true;
        try {
            Db.ok(lease.conn().call(new Request(Codec.ADMIN, Codec.HOLD, Objects.requireNonNull(name, "name"))));
        } catch (RuntimeException | Error e) {
            lease.release();
            throw e;
        }
        return new Held(lease, name);
    }

    /**
     * Asks a server of a cluster to have the named database, restoring it
     * from the cluster's archive if no server has it. With {@code force},
     * also when another server has it: for a server that is gone for good,
     * at the price of what it committed since its last log file reached the
     * archive.
     */
    public void attach(String name, boolean force) {
        Db.ok(call(Codec.ATTACH, Objects.requireNonNull(name, "name"), force));
    }

    /**
     * Asks a server of a cluster to let the named database go: all of it is
     * then in the cluster's archive, and the next connection to it has it
     * restored on whichever server is given it.
     */
    public void detach(String name) {
        Db.ok(call(Codec.DETACH, Objects.requireNonNull(name, "name")));
    }

    /** A dump of every database; see {@link #dump(OutputStream, List)}. */
    public long dump(OutputStream out) throws IOException {
        return dump(out, List.of());
    }

    /**
     * Writes a dump of the named databases, or of all of them when none is
     * named, to {@code out}. The dump is each database as of one moment,
     * taken without stopping writers.
     *
     * @return the bytes written
     * @throws IOException if {@code out} fails; the connection is then
     *     closed, as the rest of the dump is not read
     */
    public long dump(OutputStream out, List<String> databases) throws IOException {
        long written = 0;
        try (Lease lease = client.pool.acquire()) {
            Conn conn = lease.conn();
            conn.send(new Request(Codec.ADMIN, Codec.DUMP, databases));
            while (true) {
                Response response = conn.receive();
                if (response.kind == Codec.R_CHUNK) {
                    byte[] chunk = (byte[]) response.value;
                    out.write(chunk);
                    written += chunk.length;
                } else if (response.kind == Codec.R_OK) {
                    conn.settle();
                    out.flush();
                    return written;
                } else if (response.kind == Codec.R_ERROR) {
                    conn.settle();
                    DbException error = (DbException) response.value;
                    if (error.code() == ErrorCode.UNAVAILABLE) {
                        // As for any other request: the connection is not
                        // kept, and the next one finds the database where it
                        // now is.
                        conn.gone = true;
                    }
                    throw error;
                } else {
                    throw Db.unexpected("dump");
                }
            }
        }
    }

    /** Loads a dump; see {@link #restore(InputStream, boolean)}. */
    public void restore(InputStream source) throws IOException {
        restore(source, false);
    }

    /**
     * Loads a dump read from {@code source}. Each database in it is
     * created; one that already exists is an error unless {@code replace},
     * which swaps it for the dump's. Nothing is changed unless the whole dump
     * is read and verified.
     *
     * @throws IOException if {@code source} fails; nothing is then changed
     */
    public void restore(InputStream source, boolean replace) throws IOException {
        try (Lease lease = client.pool.acquire()) {
            Conn conn = lease.conn();
            // Until the restore ends, the connection holds a half-loaded dump.
            lease.held = true;
            Db.ok(conn.call(new Request(Codec.ADMIN, Codec.RESTORE_BEGIN, replace)));
            byte[] buf = new byte[RESTORE_CHUNK];
            while (true) {
                int n = source.readNBytes(buf, 0, buf.length);
                if (n == 0) {
                    break;
                }
                Db.ok(conn.call(new Request(Codec.ADMIN, Codec.RESTORE_CHUNK, Arrays.copyOf(buf, n))));
            }
            try {
                Db.ok(conn.call(new Request(Codec.ADMIN, Codec.RESTORE_END)));
            } finally {
                lease.held = false;
            }
        }
    }
}
