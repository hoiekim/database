package io.github.hoiekim.database.client;

import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.locks.Condition;
import java.util.concurrent.locks.ReentrantLock;
import javax.net.ssl.SSLContext;

/** A few connections, shared by a client's threads. */
final class Pool {
    /**
     * A pooled connection that sat idle this long is pinged before it is
     * trusted with a request: a server restart may have closed it.
     */
    static final long IDLE_CHECK_NANOS = 20_000_000_000L;

    final Config config;
    private final Connector connector;
    private final List<Conn> idle = new ArrayList<>();
    private SSLContext context;
    private final ReentrantLock lock = new ReentrantLock();
    private final Condition freed = lock.newCondition();
    /** Connections that may still be leased. */
    private int free;
    /** Counts the calls of {@link #clear()}: a connection leased before one is closed when it comes back. */
    private long generation;

    /** With a {@code connector}, the connections are the ones it opens and the address in {@code config} is not used. */
    Pool(Config config, Connector connector) {
        this.config = config;
        this.connector = connector;
        this.free = Math.max(1, config.poolSize());
    }

    Lease acquire() {
        lock.lock();
        try {
            while (free == 0) {
                freed.awaitUninterruptibly();
            }
            free--;
        } finally {
            lock.unlock();
        }
        try {
            while (true) {
                Conn conn;
                long gen;
                SSLContext ctx;
                lock.lock();
                try {
                    conn = idle.isEmpty() ? null : idle.remove(idle.size() - 1);
                    gen = generation;
                    if (conn == null && connector == null && config.tls() != null && context == null) {
                        context = config.tls().context();
                    }
                    ctx = context;
                } finally {
                    lock.unlock();
                }
                if (conn == null) {
                    return new Lease(this, new Conn(config, ctx, connector), gen);
                }
                if (System.nanoTime() - conn.lastUsed > IDLE_CHECK_NANOS) {
                    try {
                        conn.call(new Request(Codec.PING));
                    } catch (DbException e) {
                        conn.close();
                        continue;
                    }
                }
                return new Lease(this, conn, gen);
            }
        } catch (RuntimeException | Error e) {
            giveSlot();
            throw e;
        }
    }

    private void giveSlot() {
        lock.lock();
        try {
            free++;
            freed.signal();
        } finally {
            lock.unlock();
        }
    }

    void release(Conn conn, boolean keep, long gen) {
        lock.lock();
        try {
            keep = keep && gen == generation;
            if (keep) {
                idle.add(conn);
            }
            free++;
            freed.signal();
        } finally {
            lock.unlock();
        }
        if (!keep) {
            conn.close();
        }
    }

    /** Closes the idle connections. Ones in use close when released. */
    void clear() {
        List<Conn> closing;
        lock.lock();
        try {
            generation++;
            closing = new ArrayList<>(idle);
            idle.clear();
        } finally {
            lock.unlock();
        }
        for (Conn conn : closing) {
            conn.close();
        }
    }

    /** For tests: the idle connections, newest last. */
    List<Conn> idle() {
        lock.lock();
        try {
            return new ArrayList<>(idle);
        } finally {
            lock.unlock();
        }
    }
}
