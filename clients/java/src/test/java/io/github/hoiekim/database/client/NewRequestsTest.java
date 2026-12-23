package io.github.hoiekim.database.client;

import static io.github.hoiekim.database.client.ConnTest.error;
import static io.github.hoiekim.database.client.ConnTest.frames;
import static io.github.hoiekim.database.client.ConnTest.ok;
import static io.github.hoiekim.database.client.ConnTest.rows;
import static io.github.hoiekim.database.client.Expr.col;
import static io.github.hoiekim.database.client.Expr.param;
import static io.github.hoiekim.database.client.Expr.val;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.io.IOException;
import java.net.SocketTimeoutException;
import java.net.StandardProtocolFamily;
import java.net.UnixDomainSocketAddress;
import java.nio.channels.ServerSocketChannel;
import java.nio.channels.SocketChannel;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Duration;
import java.time.Instant;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.List;
import java.util.function.Function;
import java.util.function.Supplier;
import org.junit.jupiter.api.Test;

/**
 * What protocol versions 3 to 11 added, without a server: the bytes of each
 * new request as {@code docs/PROTOCOL.md} gives them, the settings that came
 * with them, and how a connection keeps prepared statements and begins a
 * transaction with its first statement, against a transport that answers
 * what each test tells it to.
 */
class NewRequestsTest {
    // ------------------------------------------------------------- the bytes

    /** {@code Query::table("t").key([param(0)])}: the statement PROTOCOL.md's examples share. */
    static final Query BY_KEY = Query.table("t").key(List.of(param(0)));
    static final String BY_KEY_HEX = "090174000100010101160001011600" + "00" + "000000000000" + "0000000000";

    static String encoded(Request request) {
        return Describe.hex(Codec.encodeRequest(request, 1000));
    }

    static Request prepared7(boolean withStatement) {
        return new Request(Codec.PREPARED, 7L, withStatement ? Prepared.request(BY_KEY) : null, List.of(5L));
    }

    @Test
    void preparedStatementsAreTheBytesTheProtocolGives() {
        assertEquals(27, BY_KEY_HEX.length() / 2);
        assertEquals("e807" + "13" + "07" + "01" + BY_KEY_HEX + "01" + "030a", encoded(prepared7(true)));
        assertEquals("e807" + "13" + "07" + "00" + "01" + "030a", encoded(prepared7(false)));
    }

    @Test
    void aTransactionBegunWithItsFirstStatementIsTheBytesTheProtocolGives() {
        Request begin = new Request(Codec.BEGIN_WITH, TxnKind.OPTIMISTIC, 5000L, prepared7(false));
        assertEquals("e807" + "14" + "02" + "8827" + "130700" + "01030a", encoded(begin));
    }

    @Test
    void aBatchIsTheBytesTheProtocolGives() {
        Update debit = Update.table("t").key(List.of(1)).set("a", col("a").sub(1));
        Request batch = new Request(Codec.BATCH, List.of(new Batch.Item(Prepared.request(debit), 1L),
                new Batch.Item(prepared7(false), null)));
        String update = "0b" + "0174000100" + "01" + "0101010302" + "0101010302" + "00" + "0000000000000000000000"
                + "01" + "0161" + "0e01" + "02000161" + "010302" + "00";
        assertEquals("e807" + "15" + "02" + update + "0101" + "130700" + "01030a" + "00", encoded(batch));
        // The builder makes the same request.
        Batch built = new Batch().add(debit).expect(1);
        assertEquals("e807" + "15" + "01" + update + "0101", encoded(built.request()));
    }

    @Test
    void explainAndTheWholeTableAreTheBytesTheProtocolGives() {
        assertEquals("e807" + "16" + "130700" + "01030a", encoded(new Request(Codec.EXPLAIN, prepared7(false))));
        Query whole = Query.table("t").whole();
        assertEquals("e807" + "16" + "09" + "0174" + "00" + "05" + "000000000000" + "0000" + "000000",
                encoded(new Request(Codec.EXPLAIN, Prepared.request(whole))));
        // Read back, the access is the same.
        Codec.Reader r = new Codec.Reader(Describe.hex("01740005" + "000000000000" + "0000" + "000000"), false);
        assertEquals(whole.spec(), Codec.getQuery(r));
        // Reversed, it stays as it is, as a walk or a search does.
        assertEquals(whole, whole.reverse());
    }

    @Test
    void anExplainedQueryIsReadFromItsAnswer() {
        String answer = "03" + "00" + "05"
                + "0d696e6465785f656e7472696573" + "09726f77735f72656164" + "0d726f77735f72657475726e6564"
                + "066d6963726f73" + "03776179"
                + "01" + "00" + "01" + "030003640364" + "03e003"
                + "0616" + "227422206279207468652077686f6c65207461626c65";
        Response response = Codec.decodeResponse(Describe.hex(answer), false);
        Explained explained = Explained.of(Db.rows(response));
        assertEquals(new Explained(0, 50, 50, Duration.ofNanos(240_000), "\"t\" by the whole table"), explained);
        // An answer of version 6, with no way, is not one this client asked for.
        String old = "03" + "00" + "04"
                + "0d696e6465785f656e7472696573" + "09726f77735f72656164" + "0d726f77735f72657475726e6564"
                + "066d6963726f73"
                + "01" + "00" + "01" + "030003020302" + "03e003";
        Rows four = Db.rows(Codec.decodeResponse(Describe.hex(old), false));
        assertEquals(ErrorCode.CONNECTION, assertThrows(DbException.class, () -> Explained.of(four)).code());
    }

    @Test
    void aGrantIsTheBytesTheProtocolGives() {
        Request grant = new Request(Codec.ADMIN, Codec.GRANT, "reader", "orders", Rights.READ.and(Rights.INSERT));
        assertEquals("e807" + "12" + "0f" + "06726561646572" + "01" + "066f7264657273" + "03", encoded(grant));
        Request everywhere = new Request(Codec.ADMIN, Codec.REVOKE, "reader", null, Rights.ALL);
        assertEquals("e807" + "12" + "10" + "06726561646572" + "00" + "1f", encoded(everywhere));
    }

    @Test
    void theAdminRequestsOfVersionsSixToNineAreTheirFields() {
        assertEquals("e807120c" + "0161" + "0162" + "01", encoded(new Request(Codec.ADMIN, Codec.CREATE_ROLE, "a", "b", true)));
        assertEquals("e807120d" + "0161" + "00", encoded(new Request(Codec.ADMIN, Codec.DROP_ROLE, "a", false)));
        assertEquals("e807120e" + "0161" + "0162", encoded(new Request(Codec.ADMIN, Codec.SET_ROLE_PASSWORD, "a", "b")));
        assertEquals("e8071211", encoded(new Request(Codec.ADMIN, Codec.LIST_ROLES)));
        assertEquals("e8071212" + "02" + "0161" + "0162", encoded(new Request(Codec.ADMIN, Codec.BASE, List.of("a", "b"))));
        assertEquals("e8071213" + "0161" + "01", encoded(new Request(Codec.ADMIN, Codec.ARCHIVE, "a", true)));
        // A moment: its tag, then a time as a zigzag or a position as two varints.
        assertEquals("e8071214" + "0161" + "00" + "0162" + "00" + "0170",
                encoded(new Request(Codec.ADMIN, Codec.RECOVER, "a", Moment.end(), "b", false, "p")));
        assertEquals("e8071214" + "0161" + "01" + "01" + "0162" + "01" + "0170",
                encoded(new Request(Codec.ADMIN, Codec.RECOVER, "a", Moment.timeMicros(-1), "b", true, "p")));
        assertEquals("e8071214" + "0161" + "01" + "d00f" + "0162" + "01" + "0170",
                encoded(new Request(Codec.ADMIN, Codec.RECOVER, "a", Moment.time(Instant.ofEpochSecond(0, 1_000_999)), "b",
                        true, "p")));
        assertEquals("e8071214" + "0161" + "02" + "03" + "ac02" + "0162" + "00" + "00",
                encoded(new Request(Codec.ADMIN, Codec.RECOVER, "a", Moment.position(3, 300), "b", false, "")));
        assertEquals("e8071215" + "0161", encoded(new Request(Codec.ADMIN, Codec.HOLD, "a")));
        assertEquals("e8071216" + "0161" + "01", encoded(new Request(Codec.ADMIN, Codec.ATTACH, "a", true)));
        assertEquals("e8071217" + "0161", encoded(new Request(Codec.ADMIN, Codec.DETACH, "a")));
    }

    /** The tables PROTOCOL.md's examples of version 11 make: {@code orders}, split by its first column, and {@code items}. */
    static final TableDef ORDERS = new TableDef("orders").column(new ColumnDef("customer", Type.INT))
            .column(new ColumnDef("n", Type.INT)).primaryKey(List.of("customer", "n"));
    static final String ORDERS_HEX = "066f7264657273" + "02" + "08637573746f6d6572" + "02000000" + "016e" + "02000000"
            + "02" + "08637573746f6d6572" + "016e" + "00000000";
    static final TableDef ITEMS = new TableDef("items").column(new ColumnDef("id", Type.INT)).primaryKey(List.of("id"));
    static final String ITEMS_HEX = "056974656d73" + "01" + "026964" + "02000000" + "01" + "026964" + "00000000";

    @Test
    void theRequestsOfAShardedDatabaseAreTheBytesTheProtocolGives() {
        assertEquals("e807" + "12" + "18" + "0473686f70" + "027077" + "40" + "01",
                encoded(new Request(Codec.ADMIN, Codec.CREATE_SHARDED, "shop", "pw", 64L, true)));
        assertEquals("e807" + "17" + "02" + ORDERS_HEX + "01" + "00",
                encoded(new Request(Codec.SHARD, Codec.SHARD_CREATE_TABLE, ORDERS.spec(), 1L, false)));
        assertEquals("e807" + "17" + "02" + ITEMS_HEX + "00" + "01",
                encoded(new Request(Codec.SHARD, Codec.SHARD_CREATE_TABLE, ITEMS.spec(), 0L, true)));
        assertEquals("e807" + SHOP_SHARDED_HEX, encoded(new Request(Codec.ADMIN, Codec.SHARD_DATABASE, "shop", 4L,
                List.of(new ShardKey("accounts", List.of("id")), new ShardKey("items", List.of())))));
        // A sharded database names no tables.
        assertEquals("e807" + "12" + "19" + "0473686f70" + "08" + "00",
                encoded(new Request(Codec.ADMIN, Codec.SHARD_DATABASE, "shop", 8L, List.of())));
        assertEquals("e807" + "12" + "19" + "0473686f70" + "ffffffff0f" + "00",
                encoded(new Request(Codec.ADMIN, Codec.SHARD_DATABASE, "shop", 0xFFFF_FFFFL, List.of())));
    }

    /**
     * PROTOCOL.md's database {@code shop} made sharded where it is, of four shards:
     * {@code accounts} split by {@code id}, {@code items} a reference table.
     */
    static final String SHOP_SHARDED_HEX = "12" + "19" + "0473686f70" + "04" + "02" + "086163636f756e7473" + "01" + "026964"
            + "056974656d73" + "00";

    /** A payload after its {@code timeout_ms}: the request alone. */
    static String request(Sent sent) {
        Codec.Reader r = new Codec.Reader(sent.payload(), false);
        r.varintBits();
        return Describe.hex(Arrays.copyOfRange(sent.payload(), r.pos, sent.payload().length));
    }

    @Test
    void theClientMakesAShardedDatabaseAndItsTablesWithThoseRequests() {
        List<Sent> sent = new ArrayList<>();
        try (Client db = scripted(sent, request -> frames(ok()))) {
            db.admin().createShardedDatabaseIfNotExists("shop", "pw", 64);
            db.admin().createShardedDatabase("shop", "pw", 1024);
            db.createShardedTable(ORDERS, List.of("customer"));
            db.createShardedTable(ORDERS, List.of("customer", "n"));
            db.createReferenceTable(ITEMS);
            db.admin().shardDatabase("shop", 4, List.of(new ShardKey("accounts", List.of("id")), new ShardKey("items", List.of())));
            db.admin().shardDatabase("shop", 8);
            assertEquals(List.of(
                    "12" + "18" + "0473686f70" + "027077" + "40" + "01",
                    "12" + "18" + "0473686f70" + "027077" + "8008" + "00",
                    "17" + "02" + ORDERS_HEX + "01" + "00",
                    "17" + "02" + ORDERS_HEX + "02" + "00",
                    "17" + "02" + ITEMS_HEX + "00" + "00",
                    SHOP_SHARDED_HEX,
                    "12" + "19" + "0473686f70" + "08" + "00"), sent.stream().map(NewRequestsTest::request).toList());
        }
        // The error a shard answers is thrown with its code, and the connection is kept.
        try (Client db = scripted(new ArrayList<>(), request -> frames(error(ErrorCode.WRONG_SHARD)))) {
            assertEquals(ErrorCode.WRONG_SHARD, assertThrows(DbException.class, () -> db.createReferenceTable(ITEMS)).code());
            assertEquals(1, db.pool.idle().size());
        }
    }

    // ------------------------------------------------- refused when built

    @Test
    void whatCannotBeSentIsRefusedWhenItIsBuilt() {
        assertEquals("16" + "ffffffff0f", exprHex(param(0xFFFF_FFFFL)));
        for (long n : new long[] {-1, 1L << 32, Long.MAX_VALUE}) {
            assertThrows(IllegalArgumentException.class, () -> param(n), String.valueOf(n));
        }
        assertThrows(IllegalArgumentException.class, () -> new Batch().add(BY_KEY).expect(-1));
        assertThrows(IllegalArgumentException.class, () -> Moment.position(-1, 0));
        assertThrows(IllegalArgumentException.class, () -> Moment.position(0, -1));
        assertThrows(IllegalArgumentException.class, () -> Rights.of(32));
        assertThrows(IllegalArgumentException.class, () -> Rights.parse("drop"));
        assertThrows(IllegalArgumentException.class, () -> Rights.parse(""));
        assertThrows(NullPointerException.class, () -> new Prepared(null));
        assertThrows(NullPointerException.class, () -> new Prepared(BY_KEY).run(null));
        // A value the database has none for, when the request is built.
        assertThrows(IllegalArgumentException.class, () -> new Prepared(BY_KEY).run(List.of(new Object())));
        assertThrows(IllegalArgumentException.class, () -> new Batch().addPrepared(new Prepared(BY_KEY), List.of(new Object())));
        assertEquals(1, new Batch().addPrepared(new Prepared(BY_KEY), Arrays.asList(null, "x")).size());
        // A parameter's number read off the wire must fit 32 bits too.
        assertThrows(ProtocolError.class, () -> Codec.getExpr(new Codec.Reader(Describe.hex("1680808080" + "10"), false)));
        assertEquals(new Ast.Param(7), Codec.getExpr(new Codec.Reader(Describe.hex("1607"), false)));
    }

    @Test
    void aShardKeyThatIsNotTheFirstColumnsOfThePrimaryKeyIsRefusedBeforeAnythingIsSent() {
        List<Sent> sent = new ArrayList<>();
        try (Client db = scripted(sent, request -> frames(ok()))) {
            DbException second = assertThrows(DbException.class, () -> db.createShardedTable(ORDERS, List.of("n")));
            assertEquals(ErrorCode.INVALID_REQUEST, second.code());
            assertEquals("the shard key of table \"orders\" is the first columns of its primary key [\"customer\", \"n\"]: "
                    + "not [\"n\"]", second.message());
            DbException none = assertThrows(DbException.class, () -> db.createShardedTable(ORDERS, List.of()));
            assertEquals(ErrorCode.INVALID_REQUEST, none.code());
            assertEquals("the shard key of table \"orders\" is the first columns of its primary key [\"customer\", \"n\"]: "
                    + "not []", none.message());
            // Out of order, longer than the primary key, and right only where it begins.
            for (List<String> key : List.of(List.of("n", "customer"), List.of("customer", "n", "n"), List.of("customer", "item"))) {
                DbException refused = assertThrows(DbException.class, () -> db.createShardedTable(ORDERS, key), key.toString());
                assertEquals(ErrorCode.INVALID_REQUEST, refused.code(), key.toString());
            }
            // A table without a primary key has no shard key to give.
            DbException keyless = assertThrows(DbException.class,
                    () -> db.createShardedTable(new TableDef("log").column(new ColumnDef("line", Type.TEXT)), List.of("line")));
            assertEquals("the shard key of table \"log\" is the first columns of its primary key []: not [\"line\"]",
                    keyless.message());
            // A count of shards that its field cannot hold is refused when the request is written.
            assertThrows(IllegalArgumentException.class, () -> db.admin().createShardedDatabase("shop", "pw", -1));
            assertThrows(IllegalArgumentException.class, () -> db.admin().shardDatabase("shop", -1));
            // A table and its columns are named.
            assertThrows(NullPointerException.class, () -> new ShardKey(null, List.of()));
            assertThrows(NullPointerException.class, () -> new ShardKey("items", null));
            assertThrows(NullPointerException.class, () -> db.admin().shardDatabase("shop", 4, null));
            assertEquals(List.of(), sent, "nothing was sent");
            assertEquals(1, db.pool.idle().size(), "and the connection is kept");
        }
    }

    static String exprHex(Expr e) {
        Codec.Writer w = new Codec.Writer();
        Codec.putExpr(w, e.node());
        return Describe.hex(w.toByteArray());
    }

    @Test
    void aBatchIsImmutableAndSaysHowManyStatementsItHolds() {
        Batch empty = new Batch();
        assertTrue(empty.isEmpty());
        assertSame(empty, empty.expect(3), "an expect on no statement changes nothing");
        Batch one = empty.add(BY_KEY);
        Batch two = one.add(Insert.into("t").set("id", 1)).expect(1);
        assertEquals(List.of(0, 1, 2), List.of(empty.size(), one.size(), two.size()));
        assertFalse(one.isEmpty());
        // expect said nothing of the batch it was called on.
        assertTrue(encoded(one.request()).endsWith("00"));
        assertTrue(encoded(two.request()).endsWith("0101"));
    }

    @Test
    void rightsAreReadFromTheirNamesAndWrittenBack() {
        assertEquals(Rights.READ, Rights.parse("read"));
        assertEquals(Rights.READ.and(Rights.INSERT), Rights.parse("read, insert"));
        assertEquals(Rights.INSERT.and(Rights.UPDATE).and(Rights.DELETE), Rights.parse("write"));
        assertEquals(Rights.ALL, Rights.parse("all"));
        assertEquals("read, insert, update, delete, schema", Rights.ALL.toString());
        assertEquals(List.of("read", "schema"), Rights.parse("schema,read").names());
        assertEquals(Rights.READ.and(Rights.SCHEMA), Rights.ALL.without(Rights.WRITE));
        assertTrue(Rights.ALL.contains(Rights.WRITE) && !Rights.WRITE.contains(Rights.READ));
        assertTrue(Rights.WRITE.intersects(Rights.DELETE.and(Rights.READ)) && !Rights.READ.intersects(Rights.WRITE));
        for (int bits = 0; bits < 32; bits++) {
            assertEquals(bits, Rights.of(bits).bits());
        }
        assertTrue(Rights.NONE.isEmpty());
    }

    // -------------------------------------------------------------- settings

    @Test
    void aSocketAndTheOptimisticRunsAreReadFromTheUrl() {
        Config admin = Config.fromUrl("database://pw@db");
        assertNull(admin.socket());
        assertEquals(2, admin.optimisticRuns());
        Config local = Config.fromUrl("database://shop:pw@localhost?socket=%2Frun%2Fdatabase%2Fdatabase.sock&optimistic_runs=1");
        assertEquals("/run/database/database.sock", local.socket());
        assertEquals(1, local.optimisticRuns());
        assertEquals("/run/database/database.sock", local.address());
        assertEquals("db:5454", admin.address());
        assertEquals(0, Config.fromUrl("database://a:b@h/d?optimistic_runs=0").optimisticRuns());
        assertEquals(7, Config.fromUrl("database://a:b@h/d?optimistic_runs=+7").optimisticRuns());
        // As many as a 64-bit count holds, which is more than will ever run.
        assertEquals(Integer.MAX_VALUE, Config.fromUrl("database://a:b@h/d?optimistic_runs=18446744073709551615").optimisticRuns());
        for (String bad : List.of("database://a:b@h/d?socket=", "database://a:b@h/d?optimistic_runs=two",
                "database://a:b@h/d?optimistic_runs=", "database://a:b@h/d?optimistic_runs=-1",
                "database://a:b@h/d?optimistic_runs=18446744073709551616", "database://a:b@h/d?optimistic_runs=1.5",
                "database://a:b@h/d?tls=on&socket=%2Frun%2Fdb.sock", "database://a:b@h/d?socket=%2Frun%2Fdb.sock&tls_name=db",
                "database://a:b@h/d?tls_ca=a&tls_cert=b", "database://a:b@h/d?tls_cert=", "database://a:b@h/d?tls=off&tls_cert=a")) {
            DbException e = assertThrows(DbException.class, () -> Config.fromUrl(bad), bad);
            assertEquals(ErrorCode.INVALID_REQUEST, e.code(), bad);
        }
        assertTrue(assertThrows(DbException.class, () -> Config.fromUrl("database://a:b@h/d?socket=%2Fs&tls=on")).message()
                .contains("a Unix domain socket is not encrypted"));
    }

    @Test
    void aCertificateToTrustIsReadFromTheUrl() {
        Config exactly = Config.fromUrl("database://shop:pw@db?tls=on&tls_cert=server.pem");
        assertEquals(Tls.certificate("server.pem"), exactly.tls());
        assertEquals("server.pem", exactly.tls().certificate());
        assertNull(exactly.tls().ca());
        assertEquals(Tls.certificate("server.pem").name("db.test"),
                Config.fromUrl("database://shop:pw@db?tls_cert=server.pem&tls_name=db.test").tls());
        assertFalse(Tls.certificate("a.pem").equals(Tls.authority("a.pem")));
    }

    @Test
    void aConfigurationWithBothASocketAndTlsCannotBeMade() {
        Config plain = new Config("localhost");
        assertEquals("/s", plain.withSocket("/s").socket());
        assertNull(plain.withSocket("/s").withSocket(null).socket());
        assertThrows(IllegalArgumentException.class, () -> plain.withSocket(""));
        assertThrows(IllegalArgumentException.class, () -> plain.withSocket("/s").withTls(Tls.system()));
        assertThrows(IllegalArgumentException.class, () -> plain.withTls(Tls.system()).withSocket("/s"));
        assertThrows(IllegalArgumentException.class, () -> plain.withOptimisticRuns(-1));
        assertEquals(0, plain.withOptimisticRuns(0).optimisticRuns());
        assertFalse(plain.equals(plain.withSocket("/s")));
        assertFalse(plain.equals(plain.withOptimisticRuns(3)));
        assertEquals(plain.withOptimisticRuns(3), plain.withOptimisticRuns(3));
    }

    // ---------------------------------------------------------- contention

    @Test
    void whileMoreThanAThirdOfFirstRunsConflictOnlyOneTransactionInEightRunsBesideTheOthers() {
        Pool pool = new Pool(new Config("localhost"), null);
        assertEquals(1, pool.firstRun());
        // A commit brings the count down, and not below none.
        pool.noteFirstRun(false, 1);
        assertEquals(0, pool.conflicts.get());
        // One conflict in three first runs holds the count where it is.
        for (int i = 0; i < 30; i++) {
            pool.noteFirstRun(i % 3 == 0, 1);
            assertFalse(pool.contended(), "at " + i);
        }
        // More than that, and conflicts are the rule.
        for (int i = 0; i < 4; i++) {
            pool.noteFirstRun(true, 1);
        }
        assertTrue(pool.contended());
        // The count rises no further than its most.
        for (int i = 0; i < 20; i++) {
            pool.noteFirstRun(true, 1);
        }
        assertEquals(Pool.CONFLICTS_MOST, pool.conflicts.get());
        List<Integer> firsts = new ArrayList<>();
        for (int i = 0; i < 16; i++) {
            firsts.add(pool.firstRun());
        }
        assertEquals(List.of(8, 0, 0, 0, 0, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0), firsts);
        // The probe that commits stands for the eight, and the count falls with it.
        pool.noteFirstRun(false, 8);
        assertEquals(8, pool.conflicts.get());
        pool.noteFirstRun(false, 8);
        assertFalse(pool.contended());
        assertEquals(1, pool.firstRun());
    }

    // ----------------------------------------------- against a scripted wire

    /** One payload of a request, read as far as its tag, and the database its connection greeted. */
    record Sent(int kind, byte[] payload, String database) {
        String hex() {
            return Describe.hex(payload);
        }
    }

    /**
     * A transport that records each request and answers as the test says,
     * and the greeting with {@code name} as the server's name.
     */
    static final class Recorder implements Conn.KeepsStatements {
        final List<Sent> sent;
        private final Function<Sent, byte[]> answer;
        private final String name;
        /** The database the greeting named. */
        private String database;
        boolean closed;

        Recorder(List<Sent> sent, Function<Sent, byte[]> answer) {
            this(sent, answer, "scripted");
        }

        Recorder(List<Sent> sent, Function<Sent, byte[]> answer, String name) {
            this.sent = sent;
            this.answer = answer;
            this.name = name;
        }

        @Override
        public byte[] call(byte[] frame, Duration timeout) throws IOException {
            byte[] payload = Arrays.copyOfRange(frame, 4, frame.length);
            Codec.Reader r = new Codec.Reader(payload, false);
            r.varintBits();
            int kind = r.u8();
            if (kind == Codec.HELLO) {
                r.u32();
                database = r.text();
                Codec.Writer w = new Codec.Writer();
                w.u8(Codec.R_HELLO);
                w.u32(Codec.PROTOCOL_VERSION);
                w.text(name);
                return frames(w);
            }
            if (kind == Codec.PING) {
                return frames(ok());
            }
            if (kind == Codec.ADMIN) {
                kind = 100 + r.u8();
            }
            Sent request = new Sent(kind, payload, database);
            sent.add(request);
            byte[] answered = answer.apply(request);
            if (answered == null) {
                throw new SocketTimeoutException("no answer in time");
            }
            return answered;
        }

        @Override
        public void close() {
            closed = true;
        }
    }

    static Client scripted(List<Sent> sent, Function<Sent, byte[]> answer) {
        return Client.connect(new Config("", 0).withDatabase("shop").withPoolSize(1), () -> new Recorder(sent, answer));
    }

    /** Whether a {@code Prepared} payload carries its statement: the byte after its id, 0 or 1. */
    static boolean carries(Sent sent, long id) {
        Codec.Reader r = new Codec.Reader(sent.payload(), false);
        r.varintBits();
        int tag = r.u8();
        if (tag == Codec.BEGIN_WITH) {
            r.u8();
            r.varintBits();
            tag = r.u8();
        } else if (tag == Codec.EXPLAIN) {
            tag = r.u8();
        }
        assertEquals(Codec.PREPARED, tag);
        assertEquals(id, r.varint());
        return r.flag();
    }

    /** The kind of transaction a {@code BeginWith} begins. */
    static TxnKind begins(Sent sent) {
        assertEquals(Codec.BEGIN_WITH, sent.kind());
        Codec.Reader r = new Codec.Reader(sent.payload(), false);
        r.varintBits();
        r.u8();
        return TxnKind.values()[r.u8()];
    }

    @Test
    void aPreparedStatementIsSentOnceAndAgainWhenTheServerHasLetItGo() {
        List<Sent> sent = new ArrayList<>();
        boolean[] forgets = {false};
        Prepared byKey = new Prepared(BY_KEY);
        try (Client db = scripted(sent, request -> {
            if (forgets[0] && !carries(request, byKey.id())) {
                return frames(error(ErrorCode.NOT_PREPARED));
            }
            return frames(rows(false));
        })) {
            db.execute(byKey, List.of(1));
            db.execute(byKey, List.of(2));
            assertEquals(List.of(true, false), sent.stream().map(s -> carries(s, byKey.id())).toList());
            // The server let it go: the number alone is answered NotPrepared,
            // and the request goes again with the statement, once.
            forgets[0] = true;
            sent.clear();
            db.execute(byKey, List.of(3));
            assertEquals(List.of(false, true), sent.stream().map(s -> carries(s, byKey.id())).toList());
            forgets[0] = false;
            sent.clear();
            db.execute(byKey, List.of(4));
            assertEquals(List.of(false), sent.stream().map(s -> carries(s, byKey.id())).toList());
        }
    }

    @Test
    void theDatabaseHeldInTheProcessIsSentEveryPreparedStatementWhole() {
        // A transport of the database held in this process, whose sessions
        // keep no statements: it answers a number alone NotPrepared, as
        // they do.
        List<Sent> sent = new ArrayList<>();
        Prepared byKey = new Prepared(BY_KEY);
        Function<Sent, byte[]> answer = request -> {
            if (request.kind() == Codec.BATCH) {
                return frames(rows(false), rows(false));
            }
            return carries(request, byKey.id()) ? frames(rows(false)) : frames(error(ErrorCode.NOT_PREPARED));
        };
        try (Client db = Client.connect(new Config("", 0).withDatabase("shop").withPoolSize(1), () -> {
            Recorder recorder = new Recorder(sent, answer);
            return new Transport() {
                @Override
                public byte[] call(byte[] frame, Duration timeout) throws IOException {
                    return recorder.call(frame, timeout);
                }

                @Override
                public void close() {
                    recorder.close();
                }
            };
        })) {
            int runs = 5;
            for (int n = 0; n < runs; n++) {
                db.execute(byKey, List.of(n));
            }
            // One call a run, each with the statement.
            assertEquals(Collections.nCopies(runs, true), sent.stream().map(s -> carries(s, byKey.id())).toList());
            sent.clear();
            Batch batch = new Batch().addPrepared(byKey, List.of(1)).addPrepared(byKey, List.of(2));
            db.batch(batch);
            db.batch(batch);
            Codec.Writer whole = new Codec.Writer();
            Codec.putRequest(whole, batch.request());
            assertEquals(2, sent.size());
            for (Sent s : sent) {
                assertTrue(s.hex().endsWith(Describe.hex(whole.toByteArray())), "a batch, with its statements");
            }
            Conn conn = db.pool.idle().get(0);
            assertEquals(0, conn.keptStatements());
        }
    }

    @Test
    void aStatementSentWithARequestTheServerRefusedAsItStoodIsNotTakenForKept() {
        List<Sent> sent = new ArrayList<>();
        Prepared byKey = new Prepared(BY_KEY);
        for (ErrorCode refusal : List.of(ErrorCode.INVALID_REQUEST, ErrorCode.UNAVAILABLE)) {
            sent.clear();
            ErrorCode[] next = {refusal};
            try (Client db = scripted(sent, request -> {
                ErrorCode answer = next[0];
                next[0] = null;
                return answer == null ? frames(rows(false)) : frames(error(answer));
            })) {
                assertEquals(refusal, assertThrows(DbException.class, () -> db.execute(byKey, List.of(1))).code());
                db.execute(byKey, List.of(2));
                assertEquals(List.of(true, true), sent.stream().map(s -> carries(s, byKey.id())).toList(), refusal.name());
            }
        }
        // An error of the statement's own run says the server took it in.
        sent.clear();
        boolean[] fail = {true};
        try (Client db = scripted(sent, request -> {
            boolean failing = fail[0];
            fail[0] = false;
            return failing ? frames(error(ErrorCode.TYPE_MISMATCH)) : frames(rows(false));
        })) {
            assertThrows(DbException.class, () -> db.execute(byKey, List.of("x")));
            db.execute(byKey, List.of(2));
            assertEquals(List.of(true, false), sent.stream().map(s -> carries(s, byKey.id())).toList());
        }
    }

    @Test
    void aConnectionForgetsWhatItKeptOnceItRemembersTooMany() {
        List<Sent> sent = new ArrayList<>();
        try (Client db = scripted(sent, request -> frames(rows(false)))) {
            Prepared first = new Prepared(BY_KEY);
            db.execute(first, List.of(1));
            for (int i = 1; i < Conn.REMEMBERED_STATEMENTS; i++) {
                db.execute(new Prepared(BY_KEY), List.of(1));
            }
            Conn conn = db.pool.idle().get(0);
            assertEquals(Conn.REMEMBERED_STATEMENTS, conn.keptStatements());
            sent.clear();
            db.execute(first, List.of(1));
            assertFalse(carries(sent.get(0), first.id()), "still remembered");
            db.execute(new Prepared(BY_KEY), List.of(1));
            assertEquals(1, conn.keptStatements());
            sent.clear();
            db.execute(first, List.of(1));
            assertTrue(carries(sent.get(0), first.id()), "forgotten, so sent again");
        }
    }

    @Test
    void aBatchAnswersEachStatementAndSendsAgainWhatTheServerLetGo() {
        List<Sent> sent = new ArrayList<>();
        Prepared byKey = new Prepared(BY_KEY);
        boolean[] forgets = {false};
        try (Client db = scripted(sent, request -> {
            if (forgets[0]) {
                forgets[0] = false;
                return frames(error(ErrorCode.NOT_PREPARED));
            }
            // Each statement's result, the second in two frames.
            return frames(rows(false), rows(true), rows(false), rows(false));
        })) {
            assertEquals(List.of(), db.batch(new Batch()));
            assertEquals(List.of(), sent, "a batch of nothing is not sent");
            Batch batch = new Batch().addPrepared(byKey, List.of(1)).add(BY_KEY).addPrepared(byKey, List.of(2));
            assertEquals(3, db.batch(batch).size());
            assertEquals(1, db.pool.idle().size());
            Codec.Writer whole = new Codec.Writer();
            Codec.putRequest(whole, batch.request());
            assertTrue(sent.get(0).hex().endsWith(Describe.hex(whole.toByteArray())), "the first time, with the statement");
            forgets[0] = true;
            sent.clear();
            assertEquals(3, db.batch(batch).size());
            assertEquals(2, sent.size(), "sent without the statement, then with it");
            assertTrue(sent.get(0).payload().length < sent.get(1).payload().length);
            // Sent again whole; and the batch itself still holds its
            // statement, for another connection.
            assertTrue(sent.get(1).hex().endsWith(Describe.hex(whole.toByteArray())), "again, with the statement");
            Codec.Writer after = new Codec.Writer();
            Codec.putRequest(after, batch.request());
            assertEquals(Describe.hex(whole.toByteArray()), Describe.hex(after.toByteArray()));
        }
        // A batch that failed is answered with its error, and the connection is kept.
        try (Client db = scripted(sent, request -> frames(error(ErrorCode.UNMET)))) {
            assertEquals(ErrorCode.UNMET, assertThrows(DbException.class, () -> db.batch(new Batch().add(BY_KEY).expect(1))).code());
            assertEquals(1, db.pool.idle().size());
        }
    }

    @Test
    void aTransactionBeginsWithItsFirstStatementAndEndsWithNothingSentIfItRanNone() {
        List<Sent> sent = new ArrayList<>();
        try (Client db = scripted(sent, request -> request.kind() == Codec.COMMIT || request.kind() == Codec.ROLLBACK
                || request.kind() == Codec.BEGIN ? frames(ok()) : frames(rows(false)))) {
            assertEquals("none", db.exclusive(t -> "none"));
            assertEquals("none", db.read(t -> "none"));
            assertEquals("none", db.transaction(t -> "none"));
            assertEquals(List.of(), sent, "nothing begun, nothing ended");
            assertEquals(1, db.pool.idle().size(), "and the connection is kept");

            db.exclusive(t -> {
                t.query(BY_KEY);
                return t.query(BY_KEY);
            });
            assertEquals(List.of(Codec.BEGIN_WITH, Codec.QUERY, Codec.COMMIT), sent.stream().map(Sent::kind).toList());
            assertEquals(TxnKind.EXCLUSIVE, begins(sent.get(0)));

            // A first statement that cannot be written was never sent: the
            // next one begins the transaction.
            sent.clear();
            db.read(t -> {
                // The builders refuse such a value; a request made here
                // without them reaches the encoding with it.
                Prepared byKey = new Prepared(BY_KEY);
                assertThrows(IllegalArgumentException.class, () -> t.execute(byKey, List.of(new Object())));
                Request unwritable = new Request(Codec.PREPARED, byKey.id(), Prepared.request(BY_KEY), List.of(new Object()));
                assertThrows(IllegalArgumentException.class, () -> t.call(unwritable));
                return t.query(BY_KEY);
            });
            assertEquals(List.of(Codec.BEGIN_WITH, Codec.ROLLBACK), sent.stream().map(Sent::kind).toList());
            assertEquals(TxnKind.READ, begins(sent.get(0)));
            assertEquals(1, db.pool.idle().size());

            // A begin at once is a Begin.
            sent.clear();
            try (Transaction tx = db.begin()) {
                tx.query(BY_KEY);
            }
            assertEquals(List.of(Codec.BEGIN, Codec.QUERY, Codec.ROLLBACK), sent.stream().map(Sent::kind).toList());
        }
    }

    @Test
    void aTransactionMadeOverALeaseAlreadyBegunIsExclusiveAndBegunAtOnce() {
        List<Sent> sent = new ArrayList<>();
        try (Client db = scripted(sent, request -> request.kind() == Codec.COMMIT ? frames(ok()) : frames(rows(false)))) {
            Lease lease = db.pool.acquire();
            try (Transaction tx = new Transaction(lease)) {
                assertEquals(TxnKind.EXCLUSIVE, tx.kind);
                assertTrue(tx.hasBegun());
                tx.query(BY_KEY);
                tx.commit();
            }
            assertEquals(List.of(Codec.QUERY, Codec.COMMIT), sent.stream().map(Sent::kind).toList());
            assertEquals(1, db.pool.idle().size(), "the connection is given back");
        }
    }

    @Test
    void aFirstStatementThatFailedOnTheServerLeavesATransactionToEnd() {
        List<Sent> sent = new ArrayList<>();
        try (Client db = scripted(sent, request -> request.kind() == Codec.BEGIN_WITH ? frames(error(ErrorCode.LOCK_TIMEOUT))
                : frames(ok()))) {
            assertEquals(ErrorCode.LOCK_TIMEOUT, assertThrows(DbException.class, () -> db.exclusive(t -> t.query(BY_KEY))).code());
            assertEquals(List.of(Codec.BEGIN_WITH, Codec.ROLLBACK), sent.stream().map(Sent::kind).toList());
        }
    }

    @Test
    void theRetryLoopRunsAsTheSettingsAndTheConflictsSay() {
        // Every optimistic commit conflicts; an exclusive one cannot.
        List<Sent> sent = new ArrayList<>();
        TxnKind[] current = {null};
        Function<Sent, byte[]> server = request -> {
            if (request.kind() == Codec.BEGIN_WITH) {
                current[0] = begins(request);
                return frames(rows(false));
            }
            if (request.kind() == Codec.COMMIT && current[0] == TxnKind.OPTIMISTIC) {
                return frames(error(ErrorCode.CONFLICT));
            }
            return request.kind() == Codec.COMMIT || request.kind() == Codec.ROLLBACK ? frames(ok()) : frames(rows(false));
        };
        for (int runs = 0; runs <= 3; runs++) {
            int optimistic = runs;
            Config config = new Config("", 0).withDatabase("shop").withOptimisticRuns(optimistic);
            try (Client db = Client.connect(config, () -> new Recorder(sent, server))) {
                List<TxnKind> kinds = new ArrayList<>();
                db.transaction(t -> {
                    kinds.add(t.kind);
                    return t.query(BY_KEY);
                });
                // Fresh, the pool has seen no conflict: each run is made,
                // and then one that waits for the lock.
                List<TxnKind> expected = new ArrayList<>();
                for (int i = 0; i < optimistic; i++) {
                    expected.add(TxnKind.OPTIMISTIC);
                }
                expected.add(TxnKind.EXCLUSIVE);
                assertEquals(expected, kinds, optimistic + " runs");
            }
        }
        // A conflict told to a statement inside the work is retried the same way.
        try (Client db = Client.connect(new Config("", 0).withDatabase("shop"), () -> new Recorder(sent, request -> {
            if (request.kind() == Codec.BEGIN_WITH) {
                current[0] = begins(request);
                return frames(rows(false));
            }
            if (request.kind() == Codec.QUERY && current[0] == TxnKind.OPTIMISTIC) {
                return frames(error(ErrorCode.CONFLICT));
            }
            return request.kind() == Codec.QUERY ? frames(rows(false)) : frames(ok());
        }))) {
            List<TxnKind> kinds = new ArrayList<>();
            db.transaction(t -> {
                kinds.add(t.kind);
                t.query(BY_KEY);
                return t.query(BY_KEY);
            });
            assertEquals(List.of(TxnKind.OPTIMISTIC, TxnKind.OPTIMISTIC, TxnKind.EXCLUSIVE), kinds);
            assertEquals(2, db.pool.conflicts.get(), "the first run's conflict is counted");
            // An error of the work's own is not a conflict, even after one.
            List<TxnKind> again = new ArrayList<>();
            assertThrows(IllegalStateException.class, () -> db.transaction(t -> {
                again.add(t.kind);
                throw new IllegalStateException("the work's own");
            }));
            assertEquals(List.of(TxnKind.OPTIMISTIC), again);
        }
        // An error that is not a conflict is thrown at once, from the work or the commit.
        try (Client db = Client.connect(new Config("", 0).withDatabase("shop"), () -> new Recorder(sent, request ->
                request.kind() == Codec.COMMIT ? frames(error(ErrorCode.IO)) : frames(rows(false))))) {
            List<TxnKind> kinds = new ArrayList<>();
            assertEquals(ErrorCode.IO, assertThrows(DbException.class, () -> db.transaction(t -> {
                kinds.add(t.kind);
                return t.query(BY_KEY);
            })).code());
            assertEquals(List.of(TxnKind.OPTIMISTIC), kinds);
        }
    }

    static final Supplier<Codec.Writer> ROWS = () -> rows(false);
    static final Supplier<Codec.Writer> CONFLICT = () -> error(ErrorCode.CONFLICT);

    /**
     * A sharded database played by the test. A transaction that is the only
     * writer is refused as one that came to a second shard: at its second
     * statement, or with {@code atCommit} at its commit. Any other is
     * answered its second statement with what {@code statement} gives, and
     * its commit with what {@code commit} gives.
     */
    static Function<Sent, byte[]> sharded(boolean atCommit, Supplier<Codec.Writer> statement, Supplier<Codec.Writer> commit) {
        TxnKind[] current = {null};
        return request -> {
            boolean alone = current[0] == TxnKind.EXCLUSIVE;
            switch (request.kind()) {
                case Codec.BEGIN_WITH:
                    current[0] = begins(request);
                    return frames(rows(false));
                case Codec.QUERY:
                    return frames(!alone ? statement.get() : atCommit ? rows(false) : error(ErrorCode.SEVERAL_SHARDS));
                case Codec.COMMIT:
                    return frames(alone ? error(ErrorCode.SEVERAL_SHARDS) : commit.get());
                default:
                    return frames(ok());
            }
        };
    }

    @Test
    void workRefusedASecondShardAsTheOnlyWriterIsRunBesideTheOthersAgain() {
        List<Sent> sent = new ArrayList<>();
        List<TxnKind> kinds = new ArrayList<>();
        Function<Transaction, Rows> work = t -> {
            kinds.add(t.kind);
            t.query(BY_KEY);
            return t.query(BY_KEY);
        };
        TxnKind o = TxnKind.OPTIMISTIC;
        TxnKind e = TxnKind.EXCLUSIVE;
        Config config = new Config("", 0).withDatabase("shop");
        Config atOnce = config.withOptimisticRuns(0);

        // Every run beside the others conflicts, at its commit or at a
        // statement: 24 runs in all, the one as the only writer among them,
        // and then the last conflict.
        for (Function<Sent, byte[]> conflicting : List.of(sharded(false, ROWS, CONFLICT), sharded(false, CONFLICT, ConnTest::ok))) {
            kinds.clear();
            try (Client db = Client.connect(config, () -> new Recorder(sent, conflicting))) {
                assertEquals(ErrorCode.CONFLICT, assertThrows(DbException.class, () -> db.transaction(work)).code());
                List<TxnKind> expected = new ArrayList<>(Collections.nCopies(24, o));
                expected.set(2, e);
                assertEquals(expected, kinds);
                assertEquals(2, db.pool.conflicts.get(), "the first run's conflict is counted, and no other");
                assertEquals(1, db.pool.idle().size());
            }
        }
        // More runs beside the others than that, asked for and made before
        // the work proved to be for several shards, leave none to make.
        kinds.clear();
        try (Client db = Client.connect(config.withOptimisticRuns(30), () -> new Recorder(sent, sharded(false, ROWS, CONFLICT)))) {
            assertEquals(ErrorCode.CONFLICT, assertThrows(DbException.class, () -> db.transaction(work)).code());
            List<TxnKind> expected = new ArrayList<>(Collections.nCopies(30, o));
            expected.add(e);
            assertEquals(expected, kinds);
        }

        // Refused at once, it is run beside the others and commits. The
        // refusal is no conflict of a first run, and the commit no first
        // run's either.
        kinds.clear();
        sent.clear();
        try (Client db = Client.connect(atOnce, () -> new Recorder(sent, sharded(false, ROWS, ConnTest::ok)))) {
            db.pool.noteFirstRun(true, 1);
            assertEquals(0, db.transaction(work).size());
            assertEquals(List.of(e, o), kinds);
            assertEquals(List.of(Codec.BEGIN_WITH, Codec.QUERY, Codec.ROLLBACK, Codec.BEGIN_WITH, Codec.QUERY, Codec.COMMIT),
                    sent.stream().map(Sent::kind).toList());
            assertEquals(2, db.pool.conflicts.get());

            // Whatever the work throws for it.
            kinds.clear();
            assertEquals(0, db.transaction(t -> {
                try {
                    return work.apply(t);
                } catch (DbException refused) {
                    throw new IllegalStateException(refused);
                }
            }).size());
            assertEquals(List.of(e, o), kinds);

            // A transaction asked to be the only writer is that or nothing.
            kinds.clear();
            assertEquals(ErrorCode.SEVERAL_SHARDS, assertThrows(DbException.class, () -> db.exclusive(work)).code());
            assertEquals(List.of(e), kinds);
        }
        // Refused at its commit, the same.
        kinds.clear();
        try (Client db = Client.connect(atOnce, () -> new Recorder(sent, sharded(true, ROWS, ConnTest::ok)))) {
            assertEquals(0, db.transaction(work).size());
            assertEquals(List.of(e, o), kinds);
        }
        // An error that is not a conflict ends it there, as before the refusal.
        kinds.clear();
        try (Client db = Client.connect(atOnce, () -> new Recorder(sent, sharded(false, ROWS, () -> error(ErrorCode.IO))))) {
            assertEquals(ErrorCode.IO, assertThrows(DbException.class, () -> db.transaction(work)).code());
            assertEquals(List.of(e, o), kinds);
        }
    }

    // ------------------------------------------------- moving a database

    static Codec.Writer chunk(String bytes) {
        Codec.Writer w = new Codec.Writer();
        w.u8(Codec.R_CHUNK);
        w.blob(bytes.getBytes(java.nio.charset.StandardCharsets.UTF_8));
        return w;
    }

    static Codec.Writer names(String... names) {
        Codec.Writer w = new Codec.Writer();
        w.u8(Codec.R_NAMES);
        w.texts(List.of(names));
        return w;
    }

    /** What each side of a move answers, by request; a missing answer is a connection that stops answering. */
    record Move(byte[] dump, byte[] restore, byte[] drop) {}

    static final int HOLD = 100 + Codec.HOLD, DUMP = 100 + Codec.DUMP, DROP = 100 + Codec.DROP_DATABASE,
            LIST = 100 + Codec.LIST_DATABASES, BEGIN = 100 + Codec.RESTORE_BEGIN, CHUNK = 100 + Codec.RESTORE_CHUNK,
            END = 100 + Codec.RESTORE_END;

    /** Moves "shop" between two scripted servers, and says what each was asked. */
    static String move(Move answers, List<Integer> source, List<Integer> destination) {
        List<Sent> from = new ArrayList<>();
        List<Sent> to = new ArrayList<>();
        Config config = new Config("", 0).withPoolSize(2);
        try (Client src = Client.connect(config, () -> new Recorder(from, request -> switch (request.kind()) {
            case HOLD -> frames(ok());
            case DUMP -> answers.dump();
            case DROP -> answers.drop();
            default -> frames(error(ErrorCode.INVALID_REQUEST));
        })); Client dst = Client.connect(config, () -> new Recorder(to, request -> switch (request.kind()) {
            case LIST -> frames(names("other"));
            case BEGIN, CHUNK -> frames(ok());
            case END -> answers.restore();
            case DROP -> frames(ok());
            default -> frames(error(ErrorCode.INVALID_REQUEST));
        }))) {
            try {
                return "moved " + Client.moveDatabase(src, dst, "shop");
            } catch (DbException e) {
                return e.code() + ": " + e.message();
            } finally {
                from.forEach(sent -> source.add(sent.kind()));
                to.forEach(sent -> destination.add(sent.kind()));
            }
        }
    }

    @Test
    void aMoveThatFailsLeavesTheDatabaseWhereItWasAndNothingAtTheDestination() {
        byte[] dumped = frames(chunk("dump"), chunk("ed"), ok());
        List<Integer> source = new ArrayList<>();
        List<Integer> destination = new ArrayList<>();

        assertEquals("moved 6", move(new Move(dumped, frames(ok()), frames(ok())), source, destination));
        assertEquals(List.of(HOLD, DUMP, DROP), source);
        assertEquals(List.of(LIST, BEGIN, CHUNK, END), destination);

        source.clear();
        destination.clear();
        assertEquals("IO: database \"shop\" was not moved: the destination did not take it: as the test says",
                move(new Move(dumped, frames(error(ErrorCode.IO)), frames(ok())), source, destination));
        assertEquals(List.of(HOLD, DUMP), source, "the source keeps it");

        // Its end sent and no answer: whether the destination put it in
        // place is not known, and nothing is dropped on either side.
        source.clear();
        destination.clear();
        String cut = move(new Move(dumped, null, frames(ok())), source, destination);
        assertTrue(cut.startsWith("CONNECTION: database \"shop\" was not moved: the connection to the destination was lost ("),
                cut);
        assertTrue(cut.endsWith("); it takes writes again here; if the destination now has \"shop\" (`database list` there), "
                + "drop it there"), cut);
        assertEquals(List.of(HOLD, DUMP), source, "the source keeps it");
        assertEquals(END, destination.get(destination.size() - 1), "what the destination has is left alone");

        source.clear();
        destination.clear();
        assertEquals("IO: database \"shop\" was not moved: the source did not give it whole: as the test says",
                move(new Move(frames(chunk("dump"), error(ErrorCode.IO)), frames(ok()), frames(ok())), source, destination));
        assertEquals(List.of(HOLD, DUMP), source);
        assertEquals(DROP, destination.get(destination.size() - 1), "what the destination loaded is dropped");

        source.clear();
        destination.clear();
        assertEquals("ACCESS_DENIED: database \"shop\" was not moved: the source would not drop it (as the test says); "
                + "it takes writes again, and the copy at the destination was removed",
                move(new Move(dumped, frames(ok()), frames(error(ErrorCode.ACCESS_DENIED))), source, destination));
        assertEquals(List.of(HOLD, DUMP, DROP), source);
        assertEquals(DROP, destination.get(destination.size() - 1));

        source.clear();
        destination.clear();
        String lost = move(new Move(dumped, frames(ok()), null), source, destination);
        assertTrue(lost.startsWith("CONNECTION: database \"shop\" was copied to the destination, and the connection to the "
                + "source was lost as it was asked to drop it: "), lost);
        assertTrue(lost.endsWith("drop the copy at the destination"), lost);
        assertEquals(END, destination.get(destination.size() - 1), "the copy is left alone");
    }

    // ------------------------------------------------- a Unix domain socket

    @Test
    void aUnixDomainSocketThatDoesNotAnswerInTimeIsGivenUp() throws IOException {
        Path dir = Files.createTempDirectory("database-java-socket-");
        Path path = dir.resolve("silent.sock");
        try (ServerSocketChannel listener = ServerSocketChannel.open(StandardProtocolFamily.UNIX)) {
            listener.bind(UnixDomainSocketAddress.of(path));
            Config config = new Config("nowhere.invalid", 1).withSocket(path.toString())
                    .withConnectTimeout(Duration.ofMillis(200));
            List<SocketChannel> accepted = new ArrayList<>();
            Thread acceptor = new Thread(() -> {
                try {
                    accepted.add(listener.accept());
                } catch (IOException e) {
                    // Closed with the test.
                }
            });
            acceptor.start();
            DbException silent = assertThrows(DbException.class, () -> Client.connect(config));
            assertEquals(ErrorCode.CONNECTION, silent.code());
            assertTrue(silent.message().contains("no answer in time"), silent.message());
            for (SocketChannel channel : accepted) {
                channel.close();
            }
        } finally {
            TestServer.remove(dir);
        }
        DbException absent = assertThrows(DbException.class, () -> Client.connect(new Config("h").withSocket(path.toString())));
        assertEquals(ErrorCode.CONNECTION, absent.code());
        assertTrue(absent.message().startsWith("cannot reach the database at " + path), absent.message());
    }
}
