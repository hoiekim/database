package io.github.hoiekim.database.client;

import io.github.hoiekim.database.client.Ast.TableSpec;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.locks.ReentrantLock;

/**
 * What a client keeps of the sharded database it is connected to: one
 * database, whose statements the client sends each to the shard that has
 * its rows.
 *
 * <p>A connection that names the database itself reaches a server that
 * answers for all of it, at the price of that server sending each statement
 * on. So a client whose greeting says the database is sharded asks once for
 * its map, which says how many shards there are and which columns of each
 * table decide a row's shard, and from then on sends a statement that names
 * those columns straight to its shard: it then costs what it costs on any
 * database. Whatever names no one shard still goes to the database itself.
 * A transaction is begun on each shard a statement of it comes to, and its
 * statements go straight to their shards too ({@link Across}).
 *
 * <p>A shard sent a statement for rows that are not its own refuses it with
 * {@link ErrorCode#WRONG_SHARD}, having run nothing: the map changed, as a
 * split changes it. The client reads the map again, and the statement goes
 * to the database itself that once.
 */
final class Shards {
    /** The map, once it has been read. */
    private volatile ShardMap map;
    /** Held while the map is read the first time, so that it is read once. */
    private final ReentrantLock reading = new ReentrantLock();
    /** The connections to each shard the client has sent something, by its number. */
    private final Map<Integer, Pool> pools = new HashMap<>();
    /** Which shard is next asked what any shard can answer. */
    private final AtomicInteger next = new AtomicInteger();

    /** The name of shard {@code n} of a database, as a connection to the shard names it. */
    static String name(String database, int n) {
        return database + "--" + n;
    }

    /**
     * The database's map, read through {@code whole}, the connections to the
     * database itself, the first time it is asked for.
     */
    ShardMap read(Pool whole) {
        ShardMap known = map;
        if (known != null) {
            return known;
        }
        reading.lock();
        try {
            return map != null ? map : readAgain(whole);
        } finally {
            reading.unlock();
        }
    }

    /**
     * Reads the map, with {@code Describe} for the tables' columns and
     * indexes: a shard has said that the one kept is old.
     */
    @SuppressWarnings("unchecked")
    ShardMap readAgain(Pool whole) {
        Response text;
        Response described;
        try (Lease lease = whole.acquire()) {
            text = lease.conn().call(new Request(Codec.SHARD, Codec.SHARD_MAP));
            described = lease.conn().call(new Request(Codec.DESCRIBE));
        }
        ShardMap read = ShardMap.parse((String) text.value, (List<TableSpec>) described.value);
        map = read;
        return read;
    }

    /**
     * The shard a request can be sent straight to: the one that holds every
     * row it names, or any shard for what reads only tables that every shard
     * holds whole. -1 for none.
     */
    int shardFor(ShardMap current, Request request) {
        ShardMap.Route route = current.route(request, List.of());
        if (route.any()) {
            return Integer.remainderUnsigned(next.getAndIncrement(), current.bits.length);
        }
        return route.one();
    }

    /**
     * The connections to shard {@code n}, made the first time they are asked
     * for: with the credentials, options and TLS of {@code whole}'s.
     */
    synchronized Pool pool(Pool whole, int n) {
        return pools.computeIfAbsent(n, shard -> new Pool(whole.config.withDatabase(name(whole.config.database(), shard)), whole.connector));
    }

    /** Closes the idle connections to the shards. */
    synchronized void clear() {
        pools.values().forEach(Pool::clear);
    }

    /** For tests: the numbers of the shards the client has sent something, in order. */
    synchronized List<Integer> reached() {
        List<Integer> reached = new ArrayList<>(pools.keySet());
        reached.sort(null);
        return reached;
    }

    /**
     * The request with each prepared statement in it made anew, so that what
     * a connection takes out of one, as the server keeps it, is still in the
     * request: a statement a shard did not run then goes whole to the
     * database itself.
     */
    @SuppressWarnings("unchecked")
    static Request fresh(Request request) {
        if (request.kind == Codec.PREPARED) {
            return new Request(Codec.PREPARED, request.args.clone());
        }
        if (request.kind == Codec.BATCH) {
            List<Batch.Item> items = new ArrayList<>();
            for (Batch.Item item : (List<Batch.Item>) request.args[0]) {
                items.add(new Batch.Item(fresh(item.statement()), item.expect()));
            }
            return new Request(Codec.BATCH, items);
        }
        return request;
    }
}
