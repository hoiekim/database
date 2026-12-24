package io.github.hoiekim.database.client;

import java.util.ArrayList;
import java.util.List;

/**
 * A transaction of a sharded database: begun on each shard a statement of
 * it comes to, with the one clock, and ended on all of them at once.
 *
 * <p>A statement inside it names its shard, or reads tables every shard
 * holds whole. A transaction that stays on one shard is that shard's, and
 * commits there as on any database. One that came to several commits
 * through the database's order: each shard <em>seals</em> its part (ends it
 * without committing, keeping its requests), and a server that answers for
 * the database has every shard run its part again at one place in the
 * order, where each request must answer as it did.
 */
final class Across {
    /** A shard it has begun on, with the connection it holds there. */
    private record Open(int shard, Lease lease) {}

    /** The connections to the database itself. */
    private final Pool whole;
    private final Shards shards;
    private final TxnKind kind;
    private final long lockWaitMs;
    /** What {@code now()} reads in it, once it has begun somewhere. */
    private Long time;
    /** The shards it has begun on, in the order it came to them. */
    private final List<Open> open = new ArrayList<>();
    /** The ticket each shard gave an optimistic transaction when it began there, for its part once sealed: the seals go with the commit that names them. */
    private final java.util.Map<Integer, byte[]> tickets = new java.util.HashMap<>();
    /** The savepoints that stand, the oldest first: a shard it comes to later is given them before anything else. */
    private final List<String> savepoints = new ArrayList<>();
    /** It was refused a second shard, as its first shard's only writer: it can only be ended, and nothing of it takes effect. */
    private boolean refused;
    /** A statement of it failed: only a rollback is left. */
    private boolean failed;

    Across(Pool whole, Shards shards, TxnKind kind, long lockWaitMs) {
        this.whole = whole;
        this.shards = shards;
        this.kind = kind;
        this.lockWaitMs = lockWaitMs;
    }

    private static DbException failedBefore() {
        return new DbException(ErrorCode.TRANSACTION_ABORTED, "an earlier statement failed: the transaction can only be rolled back");
    }

    private static DbException unexpected(String what) {
        return new DbException(ErrorCode.INTERNAL, "a shard gave an unexpected answer to " + what);
    }

    /** Whether it has begun on more than one shard. */
    boolean spans() {
        return open.size() > 1;
    }

    /** The shard a request of the transaction is for. */
    private int shardFor(Request request) {
        if (request.kind == Codec.DDL) {
            throw new DbException(ErrorCode.INVALID_REQUEST, "the tables of a sharded database are changed outside a transaction");
        }
        ShardMap map = shards.read(whole);
        ShardMap.Route route = map.route(request, List.of());
        if (route.any()) {
            // What any shard answers alike, a shard it is on already does.
            return open.isEmpty() ? shards.shardFor(map, request) : open.get(0).shard();
        }
        int shard = route.one();
        if (shard < 0) {
            throw new DbException(
                    ErrorCode.INVALID_REQUEST,
                    "inside a transaction on a sharded database a statement names the shard key of its rows, or reads only reference tables: "
                            + "this one is for several shards, or for all of them. Send it on its own, or in a batch");
        }
        return shard;
    }

    /** Refuses an exclusive transaction a second shard. */
    private void second() {
        if (kind == TxnKind.EXCLUSIVE && !open.isEmpty()) {
            refused = true;
            throw new DbException(
                    ErrorCode.SEVERAL_SHARDS,
                    "a transaction that is its shard's only writer is on one shard: this one has come to a second. "
                            + "Run it with `transaction`, which runs beside other writers and may span shards");
        }
    }

    /**
     * Whether the transaction is begun on {@code shard} with {@code request},
     * its first statement there, in one round trip: where it has not begun
     * there yet, is not one that only reads, which goes on past a statement
     * that failed, and has no savepoint the shard must be given first.
     */
    private boolean withBegin(int shard, Request request) {
        boolean statement = switch (request.kind) {
            case Codec.QUERY, Codec.INSERT, Codec.UPDATE, Codec.DELETE, Codec.PREPARED -> true;
            default -> false;
        };
        return statement && kind != TxnKind.READ && savepoints.isEmpty() && open.stream().noneMatch(o -> o.shard() == shard);
    }

    /**
     * Begins the transaction on {@code shard} with its first statement there,
     * and answers what the statement does. Whatever the answer, the shard
     * holds the transaction from then on, unless the connection was lost.
     */
    private Response beginWith(int shard, Request request) {
        second();
        Pool pool = shards.pool(whole, shard);
        try {
            return first(shard, pool.acquire(), request);
        } catch (DbException e) {
            if (e.code() != ErrorCode.CONNECTION) {
                throw e;
            }
        }
        // As in on: the shard was let go where the connection was kept, and
        // what was sent on it was undone with it.
        pool.clear();
        return first(shard, pool.acquire(), request);
    }

    /** Sends a shard the transaction's begin and its first statement there. */
    private Response first(int shard, Lease lease, Request statement) {
        Conn conn = lease.conn();
        List<Response> answers;
        try {
            answers = kind == TxnKind.OPTIMISTIC
                    ? conn.callBatch(new Request(Codec.SHARD, Codec.SHARD_BEGIN_WITH, time, statement), 3)
                    : List.of(conn.call(new Request(Codec.BEGIN_WITH, kind, lockWaitMs, statement)));
        } catch (DbException e) {
            // Lost, the connection took the transaction with it; otherwise
            // the shard holds it, to be ended.
            if (e.code() == ErrorCode.CONNECTION) {
                lease.release();
            } else {
                held(shard, lease);
            }
            throw e;
        } catch (RuntimeException | Error e) {
            lease.release();
            throw e;
        }
        held(shard, lease);
        if (kind != TxnKind.OPTIMISTIC) {
            return answers.get(0);
        }
        begun(shard, answers);
        return answers.get(2);
    }

    /** Notes a connection that holds the transaction on its shard. */
    private void held(int shard, Lease lease) {
        lease.held = true;
        open.add(new Open(shard, lease));
    }

    /** The transaction's connection to a shard, begun there if it has not been. */
    private Conn on(int shard) {
        for (Open o : open) {
            if (o.shard() == shard) {
                return o.lease().conn();
            }
        }
        second();
        Pool pool = shards.pool(whole, shard);
        Lease lease = pool.acquire();
        try {
            try {
                begin(shard, lease);
            } catch (DbException e) {
                if (e.code() != ErrorCode.CONNECTION) {
                    throw e;
                }
                // The shard's server closed the connection: the shard was let
                // go there, as a move does, and the connections kept to it
                // are no good. Nothing of the transaction was on it; it is
                // begun again on a new connection, which finds the shard
                // where it is now.
                lease.release();
                pool.clear();
                lease = pool.acquire();
                begin(shard, lease);
            }
            Conn conn = lease.conn();
            for (String name : savepoints) {
                Db.ok(conn.call(new Request(Codec.SAVEPOINT, name)));
            }
            open.add(new Open(shard, lease));
            return conn;
        } catch (RuntimeException | Error e) {
            // Still held, the connection is closed, and the shard ends what it began.
            lease.release();
            throw e;
        }
    }

    /** Takes the time and the ticket a shard answered an optimistic transaction's beginning with. */
    private void begun(int shard, List<Response> answers) {
        time = (Long) answers.get(0).value;
        tickets.put(shard, (byte[]) answers.get(1).value);
    }

    /** Begins the transaction on a shard's connection. */
    private void begin(int shard, Lease lease) {
        Conn conn = lease.conn();
        if (kind == TxnKind.OPTIMISTIC) {
            begun(shard, conn.callBatch(new Request(Codec.SHARD, Codec.SHARD_BEGIN_WITH, time, null), 2));
        } else {
            Response answer = conn.call(new Request(Codec.BEGIN, kind, lockWaitMs));
            if (answer.kind != Codec.R_OK) {
                throw unexpected("the beginning of a transaction");
            }
        }
        lease.held = true;
    }

    /** A savepoint made, gone back to or let go of: on every shard the transaction has begun on. */
    private Response savepoint(Request request) {
        String name = (String) request.args[0];
        if (request.kind == Codec.SAVEPOINT) {
            savepoints.add(name);
        } else {
            int at = savepoints.lastIndexOf(name);
            if (at < 0) {
                throw new DbException(ErrorCode.NOT_FOUND, "no savepoint \"" + name + "\"");
            }
            savepoints.subList(request.kind == Codec.ROLLBACK_TO ? at + 1 : at, savepoints.size()).clear();
        }
        for (Object answer : Conn.callEach(conns(open), open.stream().map(o -> request).toList())) {
            if (answer instanceof DbException e) {
                throw e;
            }
        }
        return new Response(Codec.R_OK, null, false);
    }

    Response call(Request request) {
        // After a statement that failed, only a rollback is left, to the
        // transaction's beginning or to a savepoint: as on one database,
        // where the server holds to it. Here a statement can fail before any
        // shard is sent it, and no shard knows.
        if (failed && request.kind != Codec.ROLLBACK_TO) {
            throw failedBefore();
        }
        if (request.kind == Codec.SAVEPOINT || request.kind == Codec.ROLLBACK_TO || request.kind == Codec.RELEASE) {
            Response answer = savepoint(request);
            // Every savepoint that stands was made before anything failed:
            // back at one, nothing has.
            if (request.kind == Codec.ROLLBACK_TO) {
                failed = false;
            }
            return answer;
        }
        try {
            return statement(request);
        } catch (RuntimeException | Error e) {
            // One that only reads has nothing to commit, and goes on.
            if (kind != TxnKind.READ) {
                failed = true;
            }
            throw e;
        }
    }

    private Response statement(Request request) {
        int shard = shardFor(request);
        try {
            return withBegin(shard, request) ? beginWith(shard, request) : on(shard).call(request);
        } catch (DbException e) {
            if (e.code() != ErrorCode.WRONG_SHARD) {
                throw e;
            }
        }
        // The shards changed under it: nothing was run, and the transaction
        // can be run again by the map as it is now.
        shards.readAgain(whole);
        throw new DbException(ErrorCode.CONFLICT, "the shards of the database changed while the transaction ran: nothing of it took effect, and it can be run again");
    }

    /** The connections the shards are held on. */
    private static List<Conn> conns(List<Open> on) {
        return on.stream().map(o -> o.lease().conn()).toList();
    }

    /**
     * Ends each shard's part with {@code kind}, a commit or a rollback, all
     * at once, and gives their connections back. The first error, if any.
     */
    private static DbException end(List<Open> ending, int kind) {
        List<Object> answers = Conn.callEach(conns(ending), ending.stream().map(o -> new Request(kind)).toList());
        DbException outcome = null;
        for (int i = 0; i < ending.size(); i++) {
            // Whatever the answer, the shard has ended it.
            Lease lease = ending.get(i).lease();
            lease.held = false;
            lease.release();
            if (outcome == null && answers.get(i) instanceof DbException e) {
                outcome = e;
            }
        }
        return outcome;
    }

    /** Commits the transaction, or rolls it back, on every shard it has begun on. */
    void finish(boolean commit) {
        boolean failedEarlier = commit && failed && !refused;
        boolean refusedCommit = commit && refused;
        // Refused a second shard, what it did on the first is undone: also
        // for whoever goes on to commit regardless.
        commit = commit && !refused && !failed;
        List<Open> ending = new ArrayList<>(open);
        open.clear();
        if (!commit || ending.size() < 2 || kind != TxnKind.OPTIMISTIC) {
            DbException outcome = end(ending, commit ? Codec.COMMIT : Codec.ROLLBACK);
            if (refusedCommit) {
                throw new DbException(ErrorCode.TRANSACTION_ABORTED, "the transaction was refused a second shard: nothing of it took effect");
            }
            if (failedEarlier) {
                throw failedBefore();
            }
            if (outcome != null) {
                throw outcome;
            }
            return;
        }
        // On several shards: each seals its part, under the ticket it gave
        // the transaction when it began there, and the database is asked to
        // commit the parts, at one place in its order or none of them: all at
        // once. A shard brought the commit before the seal waits for it.
        List<Object[]> parts = new ArrayList<>();
        Lease whole;
        try {
            for (Open o : ending) {
                byte[] ticket = tickets.get(o.shard());
                if (ticket == null) {
                    throw unexpected("the beginning of a transaction");
                }
                parts.add(new Object[] {o.shard(), ticket});
            }
            whole = this.whole.acquire();
        } catch (RuntimeException | Error e) {
            // Where nothing can be asked, each shard's part is rolled back
            // and its connection given back.
            end(ending, Codec.ROLLBACK);
            throw e;
        }
        List<Object> answers;
        try (whole) {
            List<Conn> conns = new ArrayList<>(conns(ending));
            List<Request> requests = new ArrayList<>(ending.stream().map(o -> new Request(Codec.SHARD, Codec.SHARD_SEAL)).toList());
            conns.add(whole.conn());
            requests.add(new Request(Codec.SHARD, Codec.SHARD_COMMIT, parts));
            answers = Conn.callEach(conns, requests);
        }
        List<Open> unsealed = new ArrayList<>();
        DbException sealing = null;
        for (int i = 0; i < ending.size(); i++) {
            Open o = ending.get(i);
            if (answers.get(i) instanceof Response) {
                o.lease().held = false;
                o.lease().release();
            } else {
                if (sealing == null) {
                    sealing = (DbException) answers.get(i);
                }
                unsealed.add(o);
            }
        }
        if (sealing != null) {
            // A part not sealed is not committed: the database's answer says
            // so, and the seal's says why. What was not sealed is rolled back.
            end(unsealed, Codec.ROLLBACK);
            throw sealing;
        }
        if (answers.get(ending.size()) instanceof DbException e) {
            throw e;
        }
    }
}
