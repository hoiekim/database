package io.github.hoiekim.database.client;

/**
 * A connection out of the pool. Released, it goes back, unless it is
 * broken or still holds a transaction or a lock, in which case it is closed
 * and the server undoes what it held.
 */
final class Lease implements AutoCloseable {
    private final Pool pool;
    private final long generation;
    private Conn conn;
    /** The server holds state for this connection: an open transaction or a named lock. */
    boolean held;

    Lease(Pool pool, Conn conn, long generation) {
        this.pool = pool;
        this.conn = conn;
        this.generation = generation;
    }

    /** The connection, or null once released. */
    synchronized Conn conn() {
        return conn;
    }

    synchronized void release() {
        Conn c = conn;
        conn = null;
        if (c != null) {
            pool.release(c, !c.broken && !c.gone && !held, generation);
        }
    }

    @Override
    public void close() {
        release();
    }
}
