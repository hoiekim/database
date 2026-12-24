package io.github.hoiekim.database.client;

/**
 * An open transaction. Statements run through it see each other's effects;
 * nobody else sees them until {@link #commit()}.
 *
 * <p>As a resource of {@code try}, it is rolled back when the block ends
 * unless it was committed or rolled back in the block: commit is the last
 * statement of the block, so an exception thrown before it leaves nothing
 * behind. After a statement fails, the transaction can only be rolled
 * back, or rolled back to a savepoint taken before the failure.
 *
 * <p>A transaction holds one of the client's connections until it ends (in a
 * sharded database, one to each shard it has come to). One that is never
 * ended keeps it, and the server keeps the transaction open, so always end
 * it, as {@code try} does.
 */
public final class Transaction extends Db implements AutoCloseable {
    private Lease lease;
    /** In a sharded database: the transaction as it is on each shard it has come to, in place of {@code lease}. Null once ended. */
    private Across across;
    /** Whether it has come to more than one shard of a sharded database. */
    private volatile boolean spanned;
    private volatile boolean conflicted;
    private volatile boolean severalShards;
    /**
     * How to begin it, while it has not begun on the server: its first
     * statement takes the begin along. Null once it has begun.
     */
    private TxnKind pending;
    private final long lockWaitMs;
    /** What kind of transaction it is. */
    final TxnKind kind;

    /** A transaction already begun on the server, or with {@code later} one that begins with its first statement. */
    Transaction(Lease lease, TxnKind kind, long lockWaitMs, boolean later) {
        this.lease = lease;
        this.kind = kind;
        this.lockWaitMs = lockWaitMs;
        this.pending = later ? kind : null;
        lease.held = !later;
    }

    /** A transaction of a sharded database, which has begun nowhere: it begins on each shard its statements come to. */
    Transaction(Across across, TxnKind kind) {
        this.across = across;
        this.kind = kind;
        this.lockWaitMs = 0;
        this.pending = null;
    }

    /**
     * A transaction already begun on the server that has the database to
     * itself, as {@link Client#begin()} begins one: its statements go out as
     * they are, and it cannot conflict.
     */
    Transaction(Lease lease) {
        this(lease, TxnKind.EXCLUSIVE, 0, false);
    }

    private static DbException ended() {
        return new DbException(ErrorCode.TRANSACTION_ABORTED, "the transaction has already ended");
    }

    private void note(DbException e) {
        if (e.code() == ErrorCode.CONFLICT) {
            conflicted = true;
        }
        if (e.code() == ErrorCode.SEVERAL_SHARDS) {
            severalShards = true;
        }
    }

    @Override
    synchronized Response call(Request request) {
        if (across != null) {
            try {
                return across.call(request);
            } catch (DbException e) {
                note(e);
                throw e;
            } finally {
                spanned |= across.spans();
            }
        }
        Conn conn = lease == null ? null : lease.conn();
        if (conn == null) {
            throw ended();
        }
        TxnKind begin = pending;
        if (begin != null) {
            // Its first statement: the server begins the transaction and
            // runs the statement in it. Whatever it answers, the connection
            // then carries a transaction that has to be ended.
            pending = null;
            lease.held = true;
            request = new Request(Codec.BEGIN_WITH, begin, lockWaitMs, request);
        }
        try {
            return conn.call(request);
        } catch (DbException e) {
            note(e);
            unsent(begin, conn);
            throw e;
        } catch (RuntimeException | Error e) {
            unsent(begin, conn);
            throw e;
        }
    }

    /**
     * After a first statement that failed: if it was refused here, before it
     * was sent (it could not be written, or was too large to send), the
     * server has begun nothing. The transaction is still to begin, with
     * whatever statement comes next; were it taken for begun, that statement
     * would go out alone.
     */
    private void unsent(TxnKind begin, Conn conn) {
        if (begin != null && conn.unsent) {
            pending = begin;
            lease.held = false;
        }
    }

    /** Whether the transaction has begun on the server: it has run a statement, or was begun at once. */
    synchronized boolean hasBegun() {
        return pending == null;
    }

    private void finish(int kind) {
        Response response;
        synchronized (this) {
            if (across != null) {
                Across ending = across;
                across = null;
                try {
                    ending.finish(kind == Codec.COMMIT);
                } catch (DbException e) {
                    note(e);
                    throw e;
                }
                return;
            }
            Lease ending = lease;
            lease = null;
            Conn conn = ending == null ? null : ending.conn();
            if (conn == null) {
                throw ended();
            }
            if (pending != null) {
                // It ran no statement, so it never began: there is nothing
                // on the server to end.
                pending = null;
                ending.release();
                return;
            }
            try {
                // Whatever the answer, the server has ended the transaction:
                // an error on commit means it was rolled back.
                response = conn.call(new Request(kind));
            } catch (DbException e) {
                note(e);
                throw e;
            } finally {
                ending.held = false;
                ending.release();
            }
        }
        ok(response);
    }

    /** Whether the transaction was committed or rolled back. */
    public synchronized boolean isEnded() {
        return lease == null && across == null;
    }

    /** Whether, in a sharded database, it has come to more than one shard: no run of its work can then be the only writer. */
    boolean spansShards() {
        return spanned;
    }

    /**
     * Whether the server has ended the transaction because a commit made
     * beside it changed something it had read: it can be run again. Only an
     * optimistic transaction ever is.
     */
    public boolean isConflicted() {
        return conflicted;
    }

    /**
     * Whether the server refused it a statement for a second shard of a
     * sharded database: only a transaction that is its shard's only writer
     * is refused so, and run beside other writers it may come to both.
     */
    boolean cameToSeveralShards() {
        return severalShards;
    }

    /** Makes the transaction's changes permanent and visible. When this returns they are on disk. */
    public void commit() {
        finish(Codec.COMMIT);
    }

    public void rollback() {
        finish(Codec.ROLLBACK);
    }

    /** Marks a point to return to with {@link #rollbackTo}. */
    public void savepoint(String name) {
        ok(call(new Request(Codec.SAVEPOINT, name)));
    }

    /**
     * Undoes everything since the savepoint, which stays in place. Also
     * clears the failed state a statement error left behind.
     */
    public void rollbackTo(String name) {
        ok(call(new Request(Codec.ROLLBACK_TO, name)));
    }

    /** Forgets the savepoint, keeping what was done since. */
    public void release(String name) {
        ok(call(new Request(Codec.RELEASE, name)));
    }

    /**
     * Rolls back unless the transaction has ended. An error in doing so is
     * not thrown: the connection is then closed, which ends the transaction
     * on the server as well.
     */
    @Override
    public void close() {
        if (!isEnded()) {
            try {
                rollback();
            } catch (DbException e) {
                // The rollback failed, and its connection was closed: the
                // server rolls back what a closed connection held.
            }
        }
    }
}
