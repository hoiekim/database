package io.github.hoiekim.database.client;

import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.Arrays;
import java.util.List;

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
