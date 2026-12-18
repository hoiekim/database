package io.github.hoiekim.database.client;

/**
 * A named lock held on the server; see {@link Client#lock}. As a resource
 * of {@code try}, it unlocks when the block ends.
 *
 * <p>The guard holds one of the client's connections until it unlocks, so
 * always unlock it, as {@code try} does.
 */
public final class LockGuard implements AutoCloseable {
    private Lease lease;
    private final String name;

    LockGuard(Lease lease, String name) {
        this.lease = lease;
        this.name = name;
    }

    /** The lock's name. */
    public String name() {
        return name;
    }

    /** Gives the lock up. Calling it again does nothing. */
    public synchronized void unlock() {
        Lease held = lease;
        lease = null;
        Conn conn = held == null ? null : held.conn();
        if (conn == null) {
            return;
        }
        try {
            Db.ok(conn.call(new Request(Codec.UNLOCK, name)));
            held.held = false;
        } finally {
            // Still held, the connection is closed, which gives the lock up too.
            held.release();
        }
    }

    @Override
    public void close() {
        unlock();
    }
}
