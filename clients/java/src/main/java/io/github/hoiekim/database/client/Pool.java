package io.github.hoiekim.database.client;

import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.atomic.AtomicInteger;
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

    /** Where {@link #conflicts} stops rising, and from where it counts as contention. */
    static final int CONFLICTS_MOST = 16;
    static final int CONFLICTS_MANY = 8;
    /** While conflicts are the rule, one transaction in this many is still run beside the others first. */
    static final int PROBE_EVERY = 8;

    /**
     * How the first runs of transactions beside other writers have lately
     * ended: up 2 for one that conflicted, down for one that committed, so
     * that it stays high while more than a third of them conflict.
     */
    final AtomicInteger conflicts = new AtomicInteger();
    /** Counts the transactions begun while {@link #contended()}, to pick the one in {@link #PROBE_EVERY} that probes. */
    private final AtomicInteger begunContended = new AtomicInteger();

    final Config config;
    final Connector connector;
    /** Whether a server has said the database is a sharded one. */
    volatile boolean sharded;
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

    /**
     * Notes how a transaction's first run beside other writers ended. A
     * commit counts for the transactions the run {@code stoodFor}: one, or
     * those that went straight to the lock around it ({@link #firstRun()}).
     */
    void noteFirstRun(boolean conflicted, int stoodFor) {
        conflicts.updateAndGet(n -> conflicted ? Math.min(n + 2, CONFLICTS_MOST) : Math.max(0, n - stoodFor));
    }

    /**
     * Whether conflicts have lately been the rule. A transaction that
     * conflicts then is not run beside the others a second time, where it
     * would conflict again: it goes straight to the write lock.
     */
    boolean contended() {
        return conflicts.get() >= CONFLICTS_MANY;
    }

    /**
     * Whether a transaction that begins now is run beside the other writers
     * first, and how many transactions that run then stands for: always, and
     * for itself, unless conflicts have lately been the rule. Then one in
     * {@link #PROBE_EVERY} still is, so that the client goes on learning how
     * such runs end and notices when the conflicts are over, and the others
     * go straight to the write lock (0).
     */
    int firstRun() {
        if (!contended()) {
            return 1;
        }
        return Integer.remainderUnsigned(begunContended.getAndIncrement(), PROBE_EVERY) == 0 ? PROBE_EVERY : 0;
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
                    Conn opened = new Conn(config, ctx, connector);
                    if (opened.sharded) {
                        sharded = true;
                    }
                    return new Lease(this, opened, gen);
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
