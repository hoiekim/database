package io.github.hoiekim.database.client;

import static io.github.hoiekim.database.client.ConnTest.error;
import static io.github.hoiekim.database.client.ConnTest.frames;
import static io.github.hoiekim.database.client.ConnTest.ok;
import static io.github.hoiekim.database.client.ConnTest.rows;
import static io.github.hoiekim.database.client.Expr.all;
import static io.github.hoiekim.database.client.Expr.col;
import static io.github.hoiekim.database.client.Expr.count;
import static io.github.hoiekim.database.client.Expr.param;
import static io.github.hoiekim.database.client.Expr.scalar;
import static io.github.hoiekim.database.client.Expr.val;
import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import io.github.hoiekim.database.client.NewRequestsTest.Recorder;
import io.github.hoiekim.database.client.NewRequestsTest.Sent;
import io.github.hoiekim.database.client.ShardMap.Route;
import java.io.ByteArrayOutputStream;
import java.nio.charset.StandardCharsets;
import java.time.Instant;
import java.time.LocalDate;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Map;
import java.util.function.Function;
import java.util.function.Supplier;
import org.junit.jupiter.api.Test;

/**
 * A sharded database, without a server: the hash of a shard key, the shard
 * map, where a statement is sent by it, and what the client sends a
 * transport that says its database is sharded.
 */
class ShardsTest {
    /** The bytes of a shard key's values, as the wire has them. */
    static byte[] key(Object... values) {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        for (Object value : values) {
            Codec.Writer w = new Codec.Writer();
            Codec.putValue(w, value);
            out.writeBytes(w.toByteArray());
        }
        return out.toByteArray();
    }

    /** {@code docs/PROTOCOL.md}, "The shard map": every client is held to these. */
    @Test
    void theHashOfAShardKeyIsTheOneTheDocumentGives() {
        assertEquals(0xff5386ce, ShardMap.hash(key(1L)));
        assertEquals(0x6258b25d, ShardMap.hash(key(2L)));
        assertEquals(0xa23f0cc3, ShardMap.hash(key("ann")));
        assertEquals(0x1bbe63a2, ShardMap.hash(key(1L, "ann")));
        assertEquals(0xab3e7c0b, ShardMap.hash(key()));
        // Of four shards of two bits each, Int(1) is in shard 2 and Int(2)
        // in shard 1; a database of one shard holds every key.
        int[] four = {2, 2, 2, 2};
        assertEquals(2, ShardMap.shardOf(four, ShardMap.hash(key(1))));
        assertEquals(1, ShardMap.shardOf(four, ShardMap.hash(key(2))));
        assertTrue(ShardMap.holds(0, 0, 0xdeadbeef));
        assertTrue(ShardMap.holds(7, 32, 7));
        assertFalse(ShardMap.holds(7, 32, 8));
        // Four shards, of which shard 1 has split into 1 and 5, each of
        // three bits: every key is held by one of them.
        int[] after = {2, 3, 2, 2, 0, 3};
        for (long n = 0; n < 4096; n++) {
            int h = ShardMap.hash(key(n));
            long holders = Arrays.stream(new int[] {0, 1, 2, 3, 5}).filter(s -> ShardMap.holds(s, after[s], h)).count();
            assertEquals(1, holders, String.valueOf(n));
        }
    }

    /** A key counts only as a value of its column's own type. */
    @Test
    void aKeyFallsInAShardOnlyAsAValueOfItsColumnsOwnType() {
        assertArrayEquals(ShardMap.stored(Type.INT, 5L), ShardMap.stored(Type.INT, 5));
        assertNotNull(ShardMap.stored(Type.INT, (short) 5));
        assertNull(ShardMap.stored(Type.INT, "5"));
        assertNull(ShardMap.stored(Type.INT, 5.0));
        assertNull(ShardMap.stored(Type.TIMESTAMP, 5L));
        assertNotNull(ShardMap.stored(Type.TIMESTAMP, Instant.EPOCH));
        assertNull(ShardMap.stored(Type.TEXT, null));
        assertNull(ShardMap.stored(Type.TEXT, Map.of("a", 1)));
        assertNull(ShardMap.stored(Type.FLOAT, 5.0));
        assertNotNull(ShardMap.stored(Type.BOOL, false));
        assertNotNull(ShardMap.stored(Type.DATE, LocalDate.EPOCH));
        assertNull(ShardMap.stored(Type.INT, new Object()));
    }

    /** {@code docs/PROTOCOL.md}'s map of {@code shop}: four shards, orders split by one column, items a reference table. */
    static final String SHOP_MAP = "map 3\nshards 2,2,2,2\ntable 1 6f7264657273\ntable 0 6974656d73\n";

    /** The orders, split by the customer, with an index that begins with it and one that does not. */
    static final TableDef ORDERS = new TableDef("orders").column(new ColumnDef("customer", Type.INT))
            .column(new ColumnDef("n", Type.INT)).column(new ColumnDef("item", Type.INT))
            .primaryKey(List.of("customer", "n"))
            .index(new IndexDef("orders_by_item").on(List.of("customer", "item")))
            .index(new IndexDef("orders_item").on(List.of("item")));
    static final TableDef ITEMS = new TableDef("items").column(new ColumnDef("id", Type.INT))
            .column(new ColumnDef("price", Type.INT)).primaryKey(List.of("id"));

    @Test
    void theShardMapIsReadAsTheDocumentWritesIt() {
        ShardMap map = ShardMap.parse(SHOP_MAP, List.of(ORDERS.spec(), ITEMS.spec()));
        assertEquals(3, map.version);
        assertArrayEquals(new int[] {2, 2, 2, 2}, map.bits);
        assertEquals(new ShardMap.Split(List.of("customer"), List.of(Type.INT), List.of("orders_by_item"),
                Map.of("customer", Type.INT, "n", Type.INT, "item", Type.INT)), map.tables.get("orders"));
        assertEquals(new ShardMap.Split(List.of(), List.of(), List.of(), Map.of("id", Type.INT, "price", Type.INT)),
                map.tables.get("items"));
        // A line of a later version is passed over, as is a table the
        // definitions do not hold; a line read wrong is not.
        ShardMap later = ShardMap.parse("map 1\r\nshards 0\nlater 5\ntable 1 676f6e65\n", List.of(ORDERS.spec()));
        assertArrayEquals(new int[] {0}, later.bits);
        assertEquals(Map.of(), later.tables);
        for (String bad : List.of("", "map 1\n", "shards 1,x\n", "map 1\nshards 1\ntable 1 6f7\n",
                "map 1\nshards 1\ntable x 6f\n", "map 1\nshards 1\n\n", "shards 256\n", "shards -1\n")) {
            assertEquals(ErrorCode.INVALID_REQUEST,
                    assertThrows(DbException.class, () -> ShardMap.parse(bad, List.of()), bad).code());
        }
    }

    static String hex(String name) {
        return Describe.hex(name.getBytes(StandardCharsets.UTF_8));
    }

    /**
     * The map of {@code shop} with three more tables: returns, split as the
     * orders are; named, split by a key of another type; and customers, a
     * reference table with a column {@code customer}.
     */
    static ShardMap shop() {
        TableDef returns = new TableDef("returns").column(new ColumnDef("customer", Type.INT))
                .column(new ColumnDef("n", Type.INT)).primaryKey(List.of("customer", "n"));
        TableDef named = new TableDef("named").column(new ColumnDef("name", Type.TEXT)).primaryKey(List.of("name"));
        TableDef customers = new TableDef("customers").column(new ColumnDef("id", Type.INT))
                .column(new ColumnDef("customer", Type.INT)).primaryKey(List.of("id"));
        String text = SHOP_MAP + "table 1 " + hex("returns") + "\ntable 1 " + hex("named") + "\ntable 0 " + hex("customers") + "\n";
        return ShardMap.parse(text, List.of(ORDERS.spec(), ITEMS.spec(), returns.spec(), named.spec(), customers.spec()));
    }

    static Route on(Integer... shards) {
        return Route.of(List.of(shards));
    }

    /** A customer of each shard, by the hash: Int(1) is in shard 2, Int(2) in shard 1. */
    static final int IN_TWO = 1;
    static final int IN_ONE = 2;

    @Test
    void aStatementThatNamesItsShardKeyIsForThatShard() {
        ShardMap map = shop();
        Function<Statement, Route> route = s -> map.route(Prepared.request(s), List.of());
        Query byKey = Query.table("orders").key(List.of(IN_TWO, 1));
        assertEquals(on(2), route.apply(byKey), "a query by key");
        assertEquals(on(1), route.apply(Query.table("orders").range(KeyRange.eq(List.of(IN_ONE)))), "a run of keys of one customer");
        assertEquals(on(2), route.apply(Query.table("orders").index("orders_by_item", KeyRange.eq(List.of(IN_TWO, 3)))), "an index that begins with it");
        assertEquals(on(2), route.apply(Update.table("orders").key(List.of(IN_TWO, 1)).set("item", 4)), "an update by key");
        assertEquals(on(1), route.apply(Delete.from("orders").key(List.of(IN_ONE, 1))), "a delete by key");
        assertEquals(on(2), route.apply(Insert.into("orders").columns(List.of("customer", "n"))
                .values(List.of(IN_TWO, 1)).values(List.of(IN_TWO, 2))), "an insert of one shard's rows");
        assertEquals(on(1, 2), route.apply(Insert.into("orders").columns(List.of("customer", "n"))
                .values(List.of(IN_TWO, 1)).values(List.of(IN_ONE, 1))), "an insert of two shards' rows");
        assertEquals(on(1, 2), route.apply(Query.table("orders").keys(List.of(List.of(IN_TWO, 1), List.of(IN_ONE, 1)))), "keys of two shards");
        for (Statement every : List.<Statement>of(
                Query.table("orders").planned(),
                Query.table("orders").index("orders_item", KeyRange.eq(List.of(3))),
                Query.table("orders").range(KeyRange.of(Bound.included(List.of(1)), Bound.included(List.of(3)))),
                Query.table("orders").key(List.of("1", 1)),
                Query.table("orders").key(List.of(1.0, 1)),
                Query.table("orders").key(List.of(col("n"), col("n"))),
                Query.table("unknown").key(List.of(1)),
                Insert.into("orders").set("n", 1),
                Insert.into("orders").fromQuery(Query.table("returns").key(List.of(IN_TWO, 1))),
                Update.table("items").key(List.of(3)).set("price", 4),
                Insert.into("items").set("id", 3),
                Update.table("orders").key(List.of(IN_TWO, 1))
                        .set("item", scalar(Query.table("orders").planned().columns(List.of("item")))),
                Query.table("orders").key(List.of(IN_TWO, 1)).join(Query.table("returns").key(List.of(col("n"), col("n")))),
                Query.table("orders").key(List.of(IN_TWO, 1)).join(Query.table("named").key(List.of(col("customer")))),
                Query.table("orders").key(List.of(IN_TWO, 1)).join(Query.table("customers").key(List.of(col("item"))))
                        .join(Query.table("returns").key(List.of(col("customer"), col("n")))))) {
            assertEquals(Route.EVERY, route.apply(every), every::toString);
        }
        // A reference table, or no table, is read on any shard.
        assertEquals(Route.ANY, route.apply(Query.table("items").key(List.of(3))));
        assertEquals(Route.ANY, route.apply(Query.row().select("one", 1)));
        // The queries inside a statement hold it to their shards too.
        assertEquals(on(2), route.apply(Insert.into("orders").set("customer", IN_TWO).set("n", 2)
                .set("item", scalar(Query.table("items").key(List.of(3)).columns(List.of("price"))))));
        assertEquals(on(2), route.apply(Update.table("orders").key(List.of(IN_TWO, 1))
                .set("item", scalar(Query.table("orders").key(List.of(IN_TWO, 2)).columns(List.of("item"))))));
        assertEquals(on(1, 2), route.apply(Update.table("orders").key(List.of(IN_TWO, 1))
                .set("item", scalar(Query.table("orders").key(List.of(IN_ONE, 2)).columns(List.of("item"))))));
        assertEquals(on(2), route.apply(byKey.join(Query.table("returns").key(List.of(col("customer"), col("n"))))), "a join on the shard key");
        assertEquals(on(2), route.apply(byKey.join(Query.table("items").key(List.of(col("item"))))
                .join(Query.table("returns").key(List.of(col("customer"), col("n"))))));

        // With the key given as a parameter, of its type or not.
        Prepared prepared = new Prepared(Query.table("orders").key(List.of(param(0), param(1))));
        assertEquals(on(1), map.route(prepared.run(List.of(IN_ONE, 1)), List.of()));
        assertEquals(Route.EVERY, map.route(prepared.run(List.of("2", 1)), List.of()));
        // A batch runs where its statements do.
        assertEquals(on(2), map.route(new Batch().add(Query.table("items").key(List.of(3)))
                .add(Update.table("orders").key(List.of(IN_TWO, 1)).set("item", 4))
                .addPrepared(prepared, List.of(IN_TWO, 2)).request(), List.of()));
        assertEquals(on(1, 2), map.route(new Batch().add(Delete.from("orders").key(List.of(IN_TWO, 1)))
                .add(Delete.from("orders").key(List.of(IN_ONE, 1))).request(), List.of()));
        assertEquals(Route.ANY, map.route(new Batch().add(Query.table("items").key(List.of(3))).request(), List.of()));
        // Nothing else goes to a shard.
        for (Request request : List.of(
                new Request(Codec.EXPLAIN, Prepared.request(byKey)),
                new Request(Codec.BEGIN_WITH, TxnKind.OPTIMISTIC, 0L, Prepared.request(byKey)),
                new Request(Codec.DDL, Codec.DROP_TABLE, "orders", false),
                new Request(Codec.PREPARED, 7L, null, List.of(IN_TWO, 1)))) {
            assertEquals(Route.EVERY, map.route(request, List.of()), request::toString);
        }
    }

    /**
     * A query that names no way in, whose filter gives the shard key one
     * value and fails on no row, is for that key's shard: the rows of the
     * others are rows it leaves out.
     */
    @Test
    void aStatementWhoseFilterNamesItsShardKeyIsForThatShard() {
        ShardMap map = shop();
        Function<Statement, Route> route = s -> map.route(Prepared.request(s), List.of());
        Supplier<Expr> two = () -> col("customer").eq(IN_TWO);
        for (Query one : List.of(
                Query.table("orders").planned().filter(two.get()),
                Query.table("orders").planned().filter(val(IN_TWO).eq(col("customer"))),
                Query.table("orders").planned().filter(col("customer").isNotDistinctFrom(IN_TWO)),
                Query.table("orders").planned().filter(col("item").gt(3).and(two.get()).and(col("n").isNull())),
                Query.table("orders").planned().filter(col("n").ne(1).and(all(Arrays.asList(col("item").le(null), two.get())))),
                Query.table("orders").alias("o").planned().filter(col("o.customer").eq(IN_TWO)),
                Query.table("orders").planned().filter(col("orders.customer").eq(IN_TWO)),
                Query.table("orders").planned().filter(two.get()).select("n", count()))) {
            assertEquals(on(2), route.apply(one), one::toString);
        }
        assertEquals(on(2), route.apply(Update.table("orders").planned().filter(two.get()).set("item", 4)));
        assertEquals(on(2), route.apply(Delete.from("orders").planned().filter(two.get())));
        Prepared byFilter = new Prepared(Query.table("orders").planned().filter(col("customer").eq(param(0))));
        assertEquals(on(2), map.route(byFilter.run(List.of(IN_TWO)), List.of()));
        assertEquals(Route.EVERY, map.route(byFilter.run(List.of()), List.of()));
        // Not one value, a filter that may fail on a row another shard has,
        // a way in asked for, a join, or another query's column: every
        // shard.
        for (Query every : List.of(
                Query.table("orders").planned().filter(col("customer").inList(List.of(IN_TWO, IN_ONE))),
                Query.table("orders").planned().filter(two.get().or(col("customer").eq(IN_ONE))),
                Query.table("orders").planned().filter(col("customer").ge(IN_TWO)),
                Query.table("orders").planned().filter(col("customer").eq(col("n"))),
                Query.table("orders").planned().filter(col("customer").eq("1")),
                Query.table("orders").planned().filter(col("customer").eq(null)),
                Query.table("orders").planned().filter(two.get().and(col("item").div(col("n")).eq(1))),
                Query.table("orders").planned().filter(two.get().and(col("item").eq("x"))),
                Query.table("orders").planned().filter(two.get().and(col("price").eq(1))),
                Query.table("orders").planned().filter(two.get().and(two.get().not())),
                Query.table("orders").planned().filter(col("x.customer").eq(IN_TWO)),
                Query.table("orders").whole().filter(two.get()),
                Query.table("orders").planned().reverse().filter(two.get()),
                Query.table("orders").planned().filter(two.get()).join(Query.table("items").key(List.of(col("item")))),
                Query.table("orders").planned())) {
            assertEquals(Route.EVERY, route.apply(every), every::toString);
        }
        // A query inside a statement, by its filter, as by its key.
        Expr theirs = scalar(Query.table("orders").planned().filter(col("customer").eq(IN_ONE)).select("n", count()));
        assertEquals(on(1), route.apply(Query.table("items").key(List.of(3)).select("x", theirs)));
        assertEquals(on(1, 2), route.apply(Update.table("orders").key(List.of(IN_TWO, 1)).set("item", theirs)));
    }

    /** What any shard answers alike is asked of each shard in turn. */
    @Test
    void whatAnyShardAnswersIsSentToEachInTurn() {
        ShardMap map = shop();
        Shards shards = new Shards();
        List<Integer> turns = new ArrayList<>();
        for (int i = 0; i < 5; i++) {
            turns.add(shards.shardFor(map, Prepared.request(Query.table("items").key(List.of(3)))));
        }
        assertEquals(List.of(0, 1, 2, 3, 0), turns);
        assertEquals(1, shards.shardFor(map, Prepared.request(Query.table("orders").key(List.of(IN_ONE, 1)))));
        assertEquals(-1, shards.shardFor(map, Prepared.request(Query.table("orders").planned())));
    }

    // ------------------------------------------------------------- a client

    /**
     * A client of a transport played as servers of the sharded database
     * {@code shop}: its map is the document's, with {@link #ORDERS} and
     * {@link #ITEMS}. The first statements sent to a shard are refused with
     * {@code refusals}, in order; a null one is answered.
     */
    static Client sharded(List<Sent> sent, ErrorCode... refusals) {
        List<ErrorCode> refused = new ArrayList<>(Arrays.asList(refusals));
        Function<Sent, byte[]> answer = request -> {
            Codec.Writer w = new Codec.Writer();
            if (request.kind() == Codec.SHARD) {
                w.u8(Codec.R_TEXT);
                w.text(SHOP_MAP);
                return frames(w);
            }
            if (request.kind() == Codec.DESCRIBE) {
                w.u8(Codec.R_TABLES);
                w.varint(2);
                Codec.putTable(w, ORDERS.spec());
                Codec.putTable(w, ITEMS.spec());
                return frames(w);
            }
            if (request.kind() == Codec.COMMIT || request.kind() == Codec.ROLLBACK) {
                return frames(ok());
            }
            if (!request.database().equals("shop") && !refused.isEmpty()) {
                ErrorCode code = refused.remove(0);
                if (code != null) {
                    return frames(error(code));
                }
            }
            return request.kind() == Codec.BATCH ? frames(rows(false), rows(false)) : frames(rows(false));
        };
        return Client.connect(new Config("", 0).withDatabase("shop").withPoolSize(1),
                () -> new Recorder(sent, answer, "shop (sharded)"));
    }

    /** Each request sent, by its tag and the database of its connection. */
    static List<String> sentOn(List<Sent> sent) {
        return sent.stream().map(s -> s.kind() + " " + s.database()).toList();
    }

    @Test
    void aStatementForOneShardIsSentOnAConnectionToThatShard() {
        List<Sent> sent = new ArrayList<>();
        try (Client db = sharded(sent)) {
            // The map is read once, through the database itself, and with it
            // the tables; then each statement for one shard goes to it.
            db.query(Query.table("orders").key(List.of(IN_TWO, 1)));
            db.insert(Insert.into("orders").set("customer", IN_ONE).set("n", 1));
            db.execute(new Prepared(Delete.from("orders").key(List.of(param(0), 1))), List.of(IN_ONE));
            db.batch(new Batch().add(Update.table("orders").key(List.of(IN_TWO, 1)).set("n", 2))
                    .add(Query.table("items").key(List.of(1))));
            // What is for every shard, or given a key of another type, goes
            // to the database itself; so does a transaction.
            db.query(Query.table("orders").planned());
            db.query(Query.table("orders").key(List.of("2", 1)));
            db.read(tx -> tx.query(Query.table("orders").key(List.of(IN_TWO, 1))));
            assertEquals(List.of(1, 2), db.shards.reached());
        }
        assertEquals(List.of("23 shop", "14 shop", "9 shop--2", "10 shop--1", "19 shop--1", "21 shop--2", "9 shop", "9 shop",
                "20 shop", "5 shop"), sentOn(sent));
    }

    /**
     * A shard that says the client's map is old has run nothing: the map is
     * read again, and the statement goes to the database itself that once,
     * whole. Any other error is the caller's, and nothing is sent again.
     */
    @Test
    void aStatementRefusedAsAnotherShardsGoesToTheDatabaseAfterTheMapIsReadAgain() {
        List<Sent> sent = new ArrayList<>();
        try (Client db = sharded(sent, ErrorCode.WRONG_SHARD, ErrorCode.UNAVAILABLE)) {
            db.update(Update.table("orders").key(List.of(IN_TWO, 1)).set("n", 2));
            assertEquals(ErrorCode.UNAVAILABLE, assertThrows(DbException.class,
                    () -> db.insert(Insert.into("orders").set("customer", IN_ONE).set("n", 1))).code());
        }
        assertEquals(List.of("23 shop", "14 shop", "11 shop--2", "23 shop", "14 shop", "11 shop", "10 shop--1"), sentOn(sent));

        // A prepared statement the shard keeps goes by its number there,
        // and whole to the database.
        sent.clear();
        Prepared byKey = new Prepared(Query.table("orders").key(List.of(param(0), 1)));
        try (Client db = sharded(sent, null, ErrorCode.WRONG_SHARD)) {
            db.execute(byKey, List.of(IN_TWO));
            db.execute(byKey, List.of(IN_TWO));
        }
        assertEquals(List.of("23 shop", "14 shop", "19 shop--2", "19 shop--2", "23 shop", "14 shop", "19 shop"), sentOn(sent));
        assertEquals(List.of(true, false, true),
                List.of(sent.get(2), sent.get(3), sent.get(6)).stream().map(s -> NewRequestsTest.carries(s, byKey.id())).toList());
    }

    /** Of a database that is not sharded, nothing more is asked. */
    @Test
    void ofADatabaseThatIsNotShardedNothingMoreIsAsked() {
        List<Sent> sent = new ArrayList<>();
        try (Client db = NewRequestsTest.scripted(sent, request -> frames(rows(false)))) {
            db.query(Query.table("orders").key(List.of(IN_TWO, 1)));
        }
        assertEquals(List.of("9 shop"), sentOn(sent));
    }
}
