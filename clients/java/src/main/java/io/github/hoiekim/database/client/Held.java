package io.github.hoiekim.database.client;

/**
 * A database held for a move: see {@link Admin#hold}. The hold lasts until
 * {@link #release()} or {@link #close()}, which close its connection, or
 * until the connection or the server is lost: the database then takes
 * writes again.
 */
public final class Held implements AutoCloseable {
    private final Lease lease;
    private final String name;

    Held(Lease lease, String name) {
        this.lease = lease;
        this.name = name;
    }

    public String name() {
        return name;
    }

    /**
     * Drops the held database, on the connection that holds it. If the hold
     * was lost meanwhile (the server restarted, the connection broke), so
     * was the connection, and nothing is dropped: a database that took writes
     * since it was copied is never removed by this.
     */
    public synchronized void dropDatabase() {
        Conn conn = lease.conn();
        if (conn == null) {
            throw new DbException(ErrorCode.INVALID_REQUEST, "the hold on database \"" + name + "\" was released");
        }
        Db.ok(conn.call(new Request(Codec.ADMIN, Codec.DROP_DATABASE, name, false)));
    }

    /** Lets go of the database, which takes writes again: its connection is closed. */
    public void release() {
        lease.release();
    }

    /** {@link #release()}. */
    @Override
    public void close() {
        release();
    }
}
