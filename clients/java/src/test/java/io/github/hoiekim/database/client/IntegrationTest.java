package io.github.hoiekim.database.client;

import static io.github.hoiekim.database.client.Expr.col;
import static io.github.hoiekim.database.client.Expr.collect;
import static io.github.hoiekim.database.client.Expr.concat;
import static io.github.hoiekim.database.client.Expr.count;
import static io.github.hoiekim.database.client.Expr.depth;
import static io.github.hoiekim.database.client.Expr.excluded;
import static io.github.hoiekim.database.client.Expr.exists;
import static io.github.hoiekim.database.client.Expr.max;
import static io.github.hoiekim.database.client.Expr.old;
import static io.github.hoiekim.database.client.Expr.rank;
import static io.github.hoiekim.database.client.Expr.scalar;
import static io.github.hoiekim.database.client.Expr.sum;
import static io.github.hoiekim.database.client.Expr.val;
import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertInstanceOf;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import io.github.hoiekim.database.client.Ast.ForeignKey;
import io.github.hoiekim.database.client.Ast.TableSpec;
import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.math.BigDecimal;
import java.math.BigInteger;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.time.Duration;
import java.time.Instant;
import java.time.LocalDate;
import java.time.LocalDateTime;
import java.time.OffsetDateTime;
import java.time.ZoneOffset;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.Set;
import java.util.UUID;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.function.Function;
import java.util.stream.Collectors;
import java.util.stream.IntStream;
import javax.net.ssl.SSLSocket;
import org.junit.jupiter.api.AfterAll;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Assumptions;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Nested;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.TestInstance;
import org.junit.jupiter.api.function.Executable;
import org.junit.jupiter.api.condition.DisabledIfEnvironmentVariable;

/**
 * This client against a real server: every kind of request, over TCP. Or,
 * with {@code DATABASE_TEST_EMBEDDED} (see {@link TestServer}), against a
 * directory held in this process, but for what only a server has.
 */
class IntegrationTest {
    private static Target target;

    @BeforeAll
    static void startServer() {
        target = TestServer.shared();
        Assumptions.assumeTrue(target != null, "no server binary: run `cargo build -p hoie-database`, or set DATABASE_BIN");
    }

    @AfterAll
    static void stopServer() {
        if (target != null) {
            target.stop();
        }
    }

    /** The shared server, for a test that only a server has. */
    static TestServer server() {
        return (TestServer) target;
    }

    /** Closes what a test opened, newest first, when the test ends. */
    private final List<AutoCloseable> cleanups = new ArrayList<>();

    <T extends AutoCloseable> T later(T closeable) {
        cleanups.add(closeable);
        return closeable;
    }

    @AfterEach
    void cleanUp() throws Exception {
        for (int i = cleanups.size() - 1; i >= 0; i--) {
            cleanups.get(i).close();
        }
        cleanups.clear();
    }

    static DbException code(ErrorCode expected, Executable call) {
        DbException caught = assertThrows(DbException.class, call);
        assertEquals(expected, caught.code(), caught.toString());
        return caught;
    }

    static Map<String, Object> map(Object... pairs) {
        Map<String, Object> made = new LinkedHashMap<>();
        for (int i = 0; i < pairs.length; i += 2) {
            made.put((String) pairs[i], pairs[i + 1]);
        }
        return made;
    }

    static void sameNumber(String expected, Object actual) {
        assertEquals(0, new BigDecimal(expected).compareTo((BigDecimal) actual), () -> expected + " but was " + actual);
    }

    static TableDef users() {
        return new TableDef("users")
                .column(new ColumnDef("id", Type.INT).autoIncrement())
                .column(new ColumnDef("name", Type.TEXT))
                .column(new ColumnDef("email", Type.TEXT).nullable())
                .column(new ColumnDef("age", Type.INT).defaultValue(0))
                .column(new ColumnDef("created", Type.TIMESTAMP).defaultNow())
                .primaryKey(List.of("id"))
                .unique("users_name_key", List.of("name"))
                .index(new IndexDef("users_email").onExpr(col("email").lower()).unique().filter(col("email").isNotNull()))
                .check("age_not_negative", col("age").ge(0));
    }

    static TableDef orders() {
        return new TableDef("orders")
                .column(new ColumnDef("id", Type.UUID).defaultRandomUuid())
                .column(new ColumnDef("user_id", Type.INT))
                .column(new ColumnDef("day", Type.DATE))
                .column(new ColumnDef("amount", Type.decimal(15, 2)))
                .column(new ColumnDef("paid", Type.BOOL).defaultValue(false))
                .primaryKey(List.of("id"))
                .index(new IndexDef("orders_user_day").on(List.of("user_id")).onDesc("day").on(List.of("id")))
                .foreignKey(List.of("user_id"), "users", OnDelete.CASCADE);
    }

    /** Each test gets a database of its own on the shared server. */
    abstract class Case {
        String name;
        Client db;

        @BeforeEach
        void openDatabase() {
            name = "t_" + UUID.randomUUID().toString().replace("-", "").substring(0, 12);
            db = later(target.client(name));
        }
    }

    @Nested
    class Schema extends Case {
        @Test
        void tablesColumnsAndIndexes() {
            db.createTable(users());
            db.createTable(orders());
            code(ErrorCode.ALREADY_EXISTS, () -> db.createTable(users()));
            db.createTableIfNotExists(users());

            // What the server holds is what was sent, read back through the
            // decoders for definitions, expressions and types.
            Map<String, TableSpec> described = db.describe().stream().collect(Collectors.toMap(TableSpec::name, t -> t));
            assertEquals(Set.of("users", "orders"), described.keySet());
            assertEquals(users().spec(), described.get("users"));
            // But for a foreign key to a primary key, whose columns the server
            // has filled in.
            TableSpec sent = orders().spec();
            ForeignKey key = sent.foreignKeys().get(0);
            assertEquals(List.of(), key.refColumns());
            TableSpec stored = new TableSpec(sent.name(), sent.columns(), sent.primaryKey(), sent.indexes(),
                    List.of(new ForeignKey(key.name(), key.columns(), key.refTable(), List.of("id"), key.onDelete())),
                    sent.checks(), sent.isVolatile());
            assertEquals(stored, described.get("orders"));
            assertEquals(Optional.of(stored), db.describeTable("orders"));
            assertEquals(Optional.empty(), db.describeTable("nothing"));

            db.addColumn("users", new ColumnDef("tags", Type.list(Type.TEXT)).defaultValue(List.of("new")));
            db.addColumnIfNotExists("users", new ColumnDef("tags", Type.list(Type.TEXT)));
            db.createIndex("users", new IndexDef("users_tags").onEach(col("tags")));
            db.createIndexIfNotExists("users", new IndexDef("users_tags").onEach(col("tags")));
            db.insert(Insert.into("users").set("name", "ann"));
            Rows tagged = db.query(Query.table("users").index("users_tags", KeyRange.eq(List.of("new"))));
            assertEquals(List.of("ann"), tagged.column("name"));
            TableSpec table = db.describeTable("users").orElseThrow();
            assertEquals(Type.list(Type.TEXT), table.column("tags").type());
            assertTrue(table.index("users_tags") != null);

            db.dropIndex("users", "users_tags");
            db.dropIndexIfExists("users", "users_tags");
            code(ErrorCode.NOT_FOUND, () -> db.dropIndex("users", "users_tags"));
            db.dropColumn("users", "tags");
            db.dropColumnIfExists("users", "tags");
            db.dropTable("orders");
            db.dropTableIfExists("orders");
            code(ErrorCode.NOT_FOUND, () -> db.dropTable("orders"));
            code(ErrorCode.NOT_FOUND, () -> db.query(Query.table("orders").planned()));
        }

        @Test
        void summaryIndexesMadeWithATableAndOnOneDescribedKeptByEveryWrite() {
            // With its table: the index of the golden vector, which the Rust
            // client builds to the same bytes (BuildersTest).
            TableDef table = new TableDef("orders")
                    .column(new ColumnDef("id", Type.INT))
                    .column(new ColumnDef("customer", Type.TEXT))
                    .column(new ColumnDef("tags", Type.list(Type.TEXT)).defaultValue(List.of()))
                    .column(new ColumnDef("amount", Type.INT))
                    .column(new ColumnDef("paid", Type.BOOL).defaultValue(false))
                    .column(new ColumnDef("note", Type.TEXT).nullable().keepStart(64))
                    .primaryKey(List.of("id"))
                    .index(Summaries.ordersByTag());
            db.createTable(table);
            assertEquals(Optional.of(table.spec()), db.describeTable("orders"));

            addOrder(1, "ann", List.of("a", "b"), 10, false);
            addOrder(2, "ann", List.of("a"), 5, true);
            addOrder(3, "bob", List.of("b"), 7, false);
            // Under no tag: in no group of orders_by_tag.
            addOrder(4, "bob", List.of(), 3, false);
            // Left out by the index's filter.
            addOrder(5, "ann", List.of("a"), -1, false);

            // On a table that exists, and has rows: they are counted at once.
            IndexDef byCustomer = new IndexDef("orders_by_customer").on(List.of("customer"))
                    .summary(List.of("customer"), List.of(IndexDef.total("count", count()), IndexDef.total("total", sum(col("amount")))));
            db.createIndex("orders", byCustomer);
            db.createIndexIfNotExists("orders", byCustomer);
            TableSpec described = db.describeTable("orders").orElseThrow();
            assertEquals(List.of(Summaries.ordersByTag().spec(), byCustomer.spec()), described.indexes());
            assertEquals(64L, described.column("note").keepStart());

            assertEquals(List.of(tag("a", 2, 1, 15, 5, 10), tag("b", 1, 1, 10, 10, 10)), groups("orders_by_tag", KeyRange.eq(List.of("ann"))));
            assertEquals(List.of(map("customer", "bob", "tag", "b", "count", 1L, "unpaid", 1L, "total", 7L, "least", 7L, "most", 7L)),
                    groups("orders_by_tag", KeyRange.eq(List.of("bob"))));
            assertEquals(List.of(map("customer", "ann", "count", 3L, "total", 14L), map("customer", "bob", "count", 2L, "total", 10L)),
                    groups("orders_by_customer", KeyRange.all()));

            // An update moves a row between groups and changes its totals.
            db.update(Update.table("orders").key(List.of(2)).set("amount", 20).set("tags", List.of("b")));
            assertEquals(List.of(tag("a", 1, 1, 10, 10, 10), tag("b", 2, 1, 30, 10, 20)), groups("orders_by_tag", KeyRange.eq(List.of("ann"))));
            db.update(Update.table("orders").key(List.of(1)).set("paid", true));
            assertEquals(List.of(tag("a", 1, 0, 10, 10, 10), tag("b", 2, 0, 30, 10, 20)), groups("orders_by_tag", KeyRange.eq(List.of("ann"))));
            // A delete takes a row out, and a group with no rows left goes.
            db.delete(Delete.from("orders").key(List.of(1)));
            assertEquals(List.of(tag("b", 1, 0, 20, 20, 20)), groups("orders_by_tag", KeyRange.eq(List.of("ann"))));
            assertEquals(List.of(map("customer", "ann", "count", 2L, "total", 19L), map("customer", "bob", "count", 2L, "total", 10L)),
                    groups("orders_by_customer", KeyRange.all()));
            // The rows of a summary are filtered and ordered as any table's.
            Rows busiest = db.query(Query.table("orders").index("orders_by_customer", KeyRange.all()).filter(col("total").gt(15))
                    .orderBy(col("total").desc()));
            assertEquals(List.of("ann"), busiest.column("customer"));

            db.dropIndex("orders", "orders_by_customer");
            assertEquals(List.of(Summaries.ordersByTag().spec()), db.describeTable("orders").orElseThrow().indexes());
        }

        private void addOrder(int id, String customer, List<String> tags, int amount, boolean paid) {
            db.insert(Insert.into("orders").set("id", id).set("customer", customer).set("tags", tags).set("amount", amount)
                    .set("paid", paid));
        }

        private List<Map<String, Object>> groups(String index, KeyRange range) {
            return db.query(Query.table("orders").index(index, range)).maps();
        }

        private Map<String, Object> tag(String tag, long count, long unpaid, long total, long least, long most) {
            return map("customer", "ann", "tag", tag, "count", count, "unpaid", unpaid, "total", total, "least", least, "most", most);
        }
    }

    @Nested
    class Values extends Case {
        @Test
        void everyKindOfValueComesBackAsItWent() {
            db.createTable(new TableDef("things")
                    .column(new ColumnDef("id", Type.INT))
                    .column(new ColumnDef("flag", Type.BOOL).nullable())
                    .column(new ColumnDef("n", Type.INT).nullable())
                    .column(new ColumnDef("x", Type.FLOAT).nullable())
                    .column(new ColumnDef("money", Type.decimal(15, 2)).nullable())
                    .column(new ColumnDef("exact", Type.DECIMAL).nullable())
                    .column(new ColumnDef("text", Type.TEXT).nullable())
                    .column(new ColumnDef("blob", Type.BYTES).nullable())
                    .column(new ColumnDef("uid", Type.UUID).nullable())
                    .column(new ColumnDef("at", Type.TIMESTAMP).nullable())
                    .column(new ColumnDef("day", Type.DATE).nullable())
                    .column(new ColumnDef("doc", Type.JSON).nullable())
                    .column(new ColumnDef("tags", Type.list(Type.TEXT)).nullable())
                    .column(new ColumnDef("grid", Type.list(Type.list(Type.INT))).nullable())
                    .primaryKey(List.of("id")));
            List<String> columns = List.of("id", "flag", "n", "x", "money", "exact", "text", "blob", "uid", "at", "day",
                    "doc", "tags", "grid");
            UUID uid = UUID.fromString("6f9619ff-8b86-d011-b42d-00c04fc964ff");
            OffsetDateTime at = OffsetDateTime.of(2026, 3, 5, 12, 20, 30, 123_456_000, ZoneOffset.ofHours(2));
            Map<String, Object> doc = map("b", 1L, "a", Arrays.asList(1L, 2.5, null, Map.of("k", "v")));
            byte[] blob = {0, (byte) 0xff, 7};
            List<Object> first = Arrays.asList(1L, true, Long.MIN_VALUE, 1.5, new BigDecimal("12.34"),
                    new BigDecimal("-0.000001"), "héllo, wörld: 日本語 🚀", blob, uid, at, LocalDate.of(2026, 3, 5), doc,
                    List.of("a", "b"), List.of(List.of(1L, 2L), List.of(), List.of(3L)));
            List<Object> second = Arrays.asList(2L, false, Long.MAX_VALUE, Double.NEGATIVE_INFINITY, new BigDecimal("5"),
                    new BigDecimal("123456789012345678.90"), "", new byte[0], new UUID(0, 0),
                    Instant.parse("1969-12-31T23:59:59.999999Z"), LocalDate.of(1, 1, 1), new Json("just text"), List.of(),
                    null);
            List<Object> third = new ArrayList<>(Collections.nCopies(14, null));
            third.set(0, 3L);
            db.insert(Insert.into("things").columns(columns).values(first).values(second).values(third));

            Rows rows = db.query(Query.table("things").planned());
            assertEquals(columns, rows.columns());
            assertEquals(3, rows.affected());
            Row one = rows.get(0);
            Row two = rows.get(1);
            Row three = rows.get(2);
            assertEquals(first.subList(0, 4), one.values().subList(0, 4));
            assertInstanceOf(Boolean.class, one.get("flag"));
            assertEquals(new BigDecimal("12.34"), one.get("money"));
            sameNumber("-0.000001", one.get("exact"));
            assertEquals(first.get(6), one.get("text"));
            assertArrayEquals(blob, (byte[]) one.get("blob"));
            assertEquals(uid, one.get("uid"));
            // A timestamp is one instant, read back in UTC.
            assertEquals(at.toInstant(), one.get("at"));
            assertEquals(10, ((Instant) one.get("at")).atOffset(ZoneOffset.UTC).getHour());
            assertEquals(LocalDate.of(2026, 3, 5), one.get("day"));
            // JSON comes back parsed, its keys in the stored order.
            assertEquals(doc, one.get("doc"));
            assertEquals(List.of("a", "b"), new ArrayList<>(((Map<?, ?>) one.get("doc")).keySet()));
            assertEquals(List.of("a", "b"), one.get("tags"));
            assertEquals(List.of(List.of(1L, 2L), List.of(), List.of(3L)), one.get("grid"));

            assertEquals(Long.MAX_VALUE, two.get("n"));
            assertEquals(Double.NEGATIVE_INFINITY, two.get("x"));
            // A decimal column keeps its scale: 5 in a (15, 2) column is 5.00.
            assertEquals("5.00", two.get("money").toString());
            assertEquals("123456789012345678.90", two.get("exact").toString());
            assertEquals("", two.get("text"));
            assertArrayEquals(new byte[0], (byte[]) two.get("blob"));
            assertEquals(new UUID(0, 0), two.get("uid"));
            assertEquals(Instant.parse("1969-12-31T23:59:59.999999Z"), two.get("at"));
            assertEquals(LocalDate.of(1, 1, 1), two.get("day"));
            assertEquals("just text", two.get("doc"));
            assertEquals(List.of(), two.get("tags"));
            assertEquals(third, three.values());

            // Values as keys and in expressions.
            assertEquals(uid, db.get("things", List.of(1)).orElseThrow().get("uid"));
            Rows found = db.query(Query.table("things").planned().filter(col("at").eq(at)).select("id", col("id")));
            assertEquals(List.of(1L), found.column());
            found = db.query(Query.table("things").planned().filter(col("money").gt(new BigDecimal("5.001"))).select("id", col("id")));
            assertEquals(List.of(1L), found.column());
            found = db.query(Query.table("things").planned().filter(col("doc").jsonText(List.of("a", 3, "k")).eq("v"))
                    .select("id", col("id")));
            assertEquals(List.of(1L), found.column());

            // Times far from the present are read as they are held.
            Instant far = Codec.instant(-(1L << 62));
            LocalDate early = LocalDate.ofEpochDay(-1_000_000);
            db.update(Update.table("things").key(List.of(3)).set("at", far).set("day", early));
            Row row = db.get("things", List.of(3)).orElseThrow();
            assertEquals(List.of(far, early), List.of(row.get("at"), row.get("day")));
        }

        @Test
        void whatJavaCannotSendIsRefusedBeforeItIsSent() {
            List<Object> unsendable = List.of(BigInteger.ONE.shiftLeft(63), new BigDecimal("1e-31"), new Object(),
                    Set.of(1, 2), LocalDateTime.of(2026, 3, 5, 12, 0));
            for (Object bad : unsendable) {
                assertThrows(IllegalArgumentException.class, () -> db.query(Query.row().select("v", val(bad))),
                        bad::toString);
            }
            // Nothing was sent, so nothing was broken.
            assertEquals(1L, db.queryOne(Query.row().select("v", val(1))).get("v"));
        }
    }

    @Nested
    class Statements extends Case {
        @BeforeEach
        void tables() {
            db.createTable(users());
            db.createTable(orders());
        }

        @Test
        void insertUpsertUpdateDeleteWithReturning() {
            Rows inserted = db.insert(Insert.into("users").set("name", "ann").set("email", "Ann@Example.com")
                    .returning(List.of("id", "created")));
            assertEquals(1, inserted.affected());
            Row ann = inserted.one();
            assertEquals(1L, ann.get("id"));
            Instant created = ann.get("created", Instant.class);
            assertTrue(Duration.between(created, db.now()).abs().compareTo(Duration.ofSeconds(60)) < 0);

            Rows several = db.insert(Insert.into("users").columns(List.of("name", "age")).values(List.of("bob", 30))
                    .values(List.of("cy", 40)).returningAll());
            assertEquals(2, several.affected());
            assertEquals(List.of("id", "name", "email", "age", "created"), several.columns());
            assertEquals(List.of("bob", "cy"), several.column("name"));

            // An upsert on the name: the existing row is updated, the proposed
            // values read through excluded().
            Insert upsert = Insert.into("users")
                    .set("name", "bob")
                    .set("age", 31)
                    .onConflictUpdate("users_name_key")
                    .update("age", excluded("age").add(col("age")))
                    .returning(List.of("id", "age"))
                    .returningExpr("was", old("age"));
            assertEquals(map("id", 2L, "age", 61L, "was", 30L), db.insert(upsert).one().asMap());
            Rows skipped = db.insert(Insert.into("users").set("name", "bob").onConflictDoNothing());
            assertEquals(0, skipped.affected());
            assertEquals(0, skipped.size());
            Rows copied = db.insert(Insert.into("users").columns(List.of("name", "age")).fromQuery(
                    Query.table("users").planned().select("name", concat(col("name"), "2")).select("age", col("age"))));
            assertEquals(3, copied.affected());

            // Compare-and-swap: the count is the answer.
            Update swap = Update.table("users").key(List.of(1)).filter(col("age").eq(0)).set("age", col("age").add(1))
                    .returning(List.of("age")).returningExpr("was", old("age"));
            assertEquals(map("age", 1L, "was", 0L), db.update(swap).one().asMap());
            assertEquals(0, db.update(swap).affected());
            Rows raised = db.update(Update.table("users").planned().filter(col("age").ge(30)).set("age", col("age").add(100)));
            assertEquals(4, raised.affected());

            Rows gone = db.delete(Delete.from("users").key(List.of(3)).returning(List.of("name")));
            assertEquals("cy", gone.one().get("name"));
            assertEquals(Optional.empty(), db.get("users", List.of(3)));
            assertEquals(3, db.delete(Delete.from("users").planned().filter(col("name").like("%2"))).affected());
            assertEquals(List.of("ann", "bob"), db.query(Query.table("users").planned()).column("name"));
        }

        @Test
        void aQueryWithARangeAJoinAFilterAndAggregates() {
            db.insert(Insert.into("users").columns(List.of("name", "age")).values(List.of("ann", 30))
                    .values(List.of("bob", 40)).values(List.of("cy", 50)));
            Insert insert = Insert.into("orders").columns(List.of("user_id", "day", "amount", "paid"));
            for (int user = 1; user <= 3; user++) {
                for (int n = 1; n <= 10; n++) {
                    insert = insert.values(List.of(user, LocalDate.of(2026, 1, n),
                            BigDecimal.valueOf((long) n * user).divide(BigDecimal.valueOf(4)), n % 2 == 0));
                }
            }
            assertEquals(30, db.insert(insert).affected());

            // The newest five of one user, through the index, in its order.
            Rows page = db.query(Query.table("orders").index("orders_user_day", KeyRange.eq(List.of(2))).limit(5)
                    .columns(List.of("day", "amount")));
            assertEquals(days(10, 9, 8, 7, 6), page.column("day"));
            assertEquals(new BigDecimal("5.00"), page.get(0).get("amount"));
            // The next page: the entries after a cursor (on a descending key, earlier days).
            KeyRange cursor = KeyRange.within(List.of(2), Bound.excluded(List.of(LocalDate.of(2026, 1, 6))), Bound.UNBOUNDED);
            assertEquals(days(5, 4),
                    db.query(Query.table("orders").index("orders_user_day", cursor).limit(2)).column("day"));
            Rows backwards = db.query(Query.table("orders").index("orders_user_day", KeyRange.eq(List.of(2))).reverse()
                    .limit(1));
            assertEquals(days(1), backwards.column("day"));

            // Two users' orders joined to their users, filtered, grouped, counted.
            Rows report = db.query(Query.table("orders")
                    .alias("o")
                    .indexRanges("orders_user_day", List.of(KeyRange.eq(List.of(1)), KeyRange.eq(List.of(3))))
                    .join(Query.table("users").alias("u").key(List.of(col("o.user_id"))).filter(col("u.age").ge(30)))
                    .filter(col("o.day").between(LocalDate.of(2026, 1, 3), LocalDate.of(2026, 1, 8)))
                    .groupBy(List.of(col("u.name")))
                    .select("name", col("u.name"))
                    .select("orders", count())
                    .select("paid", count().filter(col("o.paid")))
                    .select("total", sum(col("o.amount")))
                    .select("largest", max(col("o.amount")))
                    .select("days", collect(col("o.day")).distinct())
                    .orderBy(col("name").desc()));
            assertEquals(List.of("name", "orders", "paid", "total", "largest", "days"), report.columns());
            assertEquals(2, report.size());
            Row cy = report.get(0);
            Row ann = report.get(1);
            assertEquals(List.of("cy", 6L, 3L), cy.values().subList(0, 3));
            sameNumber("24.75", cy.get("total"));
            sameNumber("6.00", cy.get("largest"));
            assertEquals(List.of("ann", 6L, 3L), ann.values().subList(0, 3));
            sameNumber("8.25", ann.get("total"));
            sameNumber("2.00", ann.get("largest"));
            List<Object> annDays = new ArrayList<>((List<?>) ann.get("days"));
            annDays.sort((a, b) -> ((LocalDate) a).compareTo((LocalDate) b));
            assertEquals(days(3, 4, 5, 6, 7, 8), annDays);

            // A left join keeps the rows without a match; a subquery reads the enclosing row.
            db.insert(Insert.into("users").set("name", "dee"));
            Query ofUser = Query.table("orders").index("orders_user_day", KeyRange.eq(List.of(col("u.id"))));
            Rows counted = db.query(Query.table("users")
                    .alias("u").planned()
                    .leftJoin(Query.table("orders").alias("o").index("orders_user_day", KeyRange.eq(List.of(col("u.id"))))
                            .limit(1))
                    .select("name", col("u.name"))
                    .select("latest", col("o.day"))
                    .select("orders", scalar(ofUser.select("n", count())))
                    .select("any", exists(ofUser)));
            assertEquals(map("name", "ann", "latest", LocalDate.of(2026, 1, 10), "orders", 10L, "any", true),
                    counted.maps().get(0));
            assertEquals(map("name", "dee", "latest", null, "orders", 0L, "any", false), counted.maps().get(3));

            Rows paged = db.query(Query.table("orders").planned().filter(col("paid")).orderBy(col("amount").desc())
                    .orderBy(col("day")).offset(2).limit(3).withTotal().columns(List.of("amount")));
            assertEquals(3, paged.size());
            assertEquals(3, paged.affected());
            assertEquals(15, paged.total().orElseThrow());
            assertEquals(List.of(new BigDecimal("5.00"), new BigDecimal("4.50"), new BigDecimal("4.00")), paged.column());
            Row row = db.queryOne(Query.row().select("sum", val(1).add(2)).select("text", val("a").upper())
                    .select("list", Expr.list(1, "b")));
            assertEquals(map("sum", 3L, "text", "A", "list", List.of(1L, "b")), row.asMap());
            assertEquals(Optional.empty(), db.queryOpt(Query.table("users").key(List.of(99))));
            code(ErrorCode.NOT_FOUND, () -> db.queryOne(Query.table("users").key(List.of(99))));
            code(ErrorCode.INVALID_REQUEST, () -> db.queryOne(Query.table("users").planned()));
        }

        private List<Object> days(int... days) {
            return Arrays.stream(days).mapToObj(n -> (Object) LocalDate.of(2026, 1, n)).collect(Collectors.toList());
        }

        @Test
        void treesAndFullTextSearch() {
            db.createTable(new TableDef("pages")
                    .column(new ColumnDef("id", Type.INT))
                    .column(new ColumnDef("parent_id", Type.INT).nullable())
                    .column(new ColumnDef("title", Type.TEXT))
                    .primaryKey(List.of("id"))
                    .index(new IndexDef("pages_parent").on(List.of("parent_id", "id")))
                    .index(new IndexDef("pages_search").fullText(TextConfig.ENGLISH, List.of(IndexDef.field(col("title"), 1.0)))));
            db.insert(Insert.into("pages").columns(List.of("id", "parent_id", "title"))
                    .values(Arrays.asList(1, null, "Invoices"))
                    .values(List.of(2, 1, "Overdue invoices"))
                    .values(List.of(3, 1, "Paid"))
                    .values(List.of(4, 2, "An overdue invoice from March"))
                    .values(List.of(5, 4, "Notes")));
            Rows up = db.query(Query.table("pages").ancestors(List.of(List.of(5)), "parent_id").select("id", col("id"))
                    .select("depth", depth()));
            assertEquals(List.of(List.of(5L, 0L), List.of(4L, 1L), List.of(2L, 2L), List.of(1L, 3L)),
                    up.stream().map(Row::values).collect(Collectors.toList()));
            Rows down = db.query(Query.table("pages").descendants(List.of(List.of(1)), "parent_id", "pages_parent")
                    .stopAt(col("id").eq(4)).maxDepth(3).select("id", col("id")));
            assertEquals(List.of(1L, 2L, 3L, 4L), down.column());
            Rows roots = db.query(Query.table("pages").index("pages_parent", KeyRange.is(Collections.singletonList(null))));
            assertEquals(List.of(1L), roots.column("id"));
            assertEquals(0, db.query(Query.table("pages").index("pages_parent", KeyRange.eq(Collections.singletonList(null))))
                    .size());
            Rows hits = db.query(Query.table("pages").search("pages_search", List.of(), "invoice overdue")
                    .select("id", col("id")).select("rank", rank()).orderBy(rank().desc()));
            assertEquals(List.of(2L, 4L), sorted(hits.column("id")));
            for (Row hit : hits) {
                assertTrue(hit.get("rank", Double.class) > 0, hit::toString);
            }
            Rows prefixed = db.query(Query.table("pages").search("pages_search", List.of(), "inv").matchPrefix()
                    .select("id", col("id")));
            assertEquals(List.of(1L, 2L, 4L), sorted(prefixed.column()));
        }

        private List<Long> sorted(List<Object> numbers) {
            return numbers.stream().map(n -> (Long) n).sorted().collect(Collectors.toList());
        }

        @Test
        void aResultLargerThanAFrameArrivesWhole() {
            db.createTable(new TableDef("big").column(new ColumnDef("id", Type.INT)).column(new ColumnDef("body", Type.TEXT))
                    .primaryKey(List.of("id")));
            String body = "0123456789abcdef".repeat(8192); // 128 KiB
            for (int start = 0; start < 48; start += 8) {
                Insert insert = Insert.into("big").columns(List.of("id", "body"));
                for (int n = start; n < start + 8; n++) {
                    insert = insert.values(List.of(n, n + ":" + body));
                }
                db.insert(insert);
            }
            Rows rows = db.query(Query.table("big").planned());
            assertEquals(48, rows.size());
            assertEquals(48, rows.affected());
            for (Row row : rows) {
                assertEquals(row.get("id") + ":" + body, row.get("body"));
            }

            // On the wire it was several frames, all but the last marked so.
            if (TestServer.EMBEDDED) {
                return;
            }
            Conn conn = new Conn(server().config(name), null, null);
            later(conn::close);
            conn.send(new Request(Codec.QUERY, Query.table("big").planned().spec()));
            List<Response> frames = new ArrayList<>();
            while (frames.isEmpty() || frames.get(frames.size() - 1).more) {
                frames.add(conn.receive());
            }
            conn.settle();
            assertTrue(frames.size() > 1);
            int total = 0;
            for (Response frame : frames) {
                assertEquals(Codec.R_ROWS, frame.kind);
                Response.RowSet set = (Response.RowSet) frame.value;
                assertEquals(48, set.affected);
                total += set.rows.size();
            }
            assertEquals(48, total);
        }

        @Test
        void errorsCarryTheirCodeAndWhatWasBroken() {
            db.insert(Insert.into("users").set("name", "ann").set("email", "ann@example.com"));
            DbException duplicate = code(ErrorCode.UNIQUE_VIOLATION, () -> db.insert(Insert.into("users").set("name", "ann")));
            assertEquals("users_name_key", duplicate.constraint());
            assertEquals("users", duplicate.table());
            assertTrue(duplicate.violates("users_name_key") && duplicate.isUniqueViolation());
            assertTrue(duplicate.getMessage().contains("users_name_key"));
            DbException primary = code(ErrorCode.UNIQUE_VIOLATION,
                    () -> db.insert(Insert.into("users").set("id", 1).set("name", "other")));
            assertEquals(Query.PRIMARY, primary.constraint());
            DbException expression = code(ErrorCode.UNIQUE_VIOLATION,
                    () -> db.insert(Insert.into("users").set("name", "ann2").set("email", "ANN@example.com")));
            assertEquals("users_email", expression.constraint());
            DbException missing = code(ErrorCode.NOT_NULL_VIOLATION,
                    () -> db.insert(Insert.into("users").set("email", "x@example.com")));
            assertEquals("name", missing.constraint());
            DbException check = code(ErrorCode.CHECK_VIOLATION,
                    () -> db.insert(Insert.into("users").set("name", "neg").set("age", -1)));
            assertEquals("age_not_negative", check.constraint());
            Insert orphan = Insert.into("orders").set("user_id", 99).set("day", LocalDate.of(2026, 1, 1)).set("amount", 1);
            assertEquals("orders_user_id_fkey", code(ErrorCode.FOREIGN_KEY_VIOLATION, () -> db.insert(orphan)).constraint());
            code(ErrorCode.TYPE_MISMATCH, () -> db.insert(Insert.into("users").set("name", 5)));
            code(ErrorCode.TYPE_MISMATCH, () -> db.query(Query.table("users").planned().filter(col("name").eq(5))));
            code(ErrorCode.NOT_FOUND, () -> db.query(Query.table("nothing").planned()));
            code(ErrorCode.NOT_FOUND, () -> db.query(Query.table("users").index("no_such_index", KeyRange.all())));
            code(ErrorCode.ARITHMETIC, () -> db.query(Query.row().select("x", val(1).div(0))));
            code(ErrorCode.OUT_OF_RANGE, () -> db.insert(Insert.into("orders").set("user_id", 1)
                    .set("day", LocalDate.of(2026, 1, 1)).set("amount", new BigDecimal("1e14"))));
            // An error is an answer: the connection carries on, and nothing was written.
            assertEquals(List.of("ann"), db.query(Query.table("users").planned()).column("name"));
            // A delete takes its children with it, as the foreign key says.
            db.insert(Insert.into("orders").set("user_id", 1).set("day", LocalDate.of(2026, 1, 1)).set("amount", 1));
            assertEquals(1, db.delete(Delete.from("users").key(List.of(1))).affected());
            assertEquals(0, db.query(Query.table("orders").planned()).size());
        }
    }

    @Nested
    class Transactions extends Case {
        @BeforeEach
        void accounts() {
            db.createTable(new TableDef("accounts").column(new ColumnDef("id", Type.INT))
                    .column(new ColumnDef("balance", Type.INT)).primaryKey(List.of("id")));
            db.insert(Insert.into("accounts").columns(List.of("id", "balance")).values(List.of(1, 100))
                    .values(List.of(2, 100)));
        }

        long balance(int account, Db in) {
            return in.get("accounts", List.of(account)).orElseThrow().getLong("balance");
        }

        long balance(int account) {
            return balance(account, db);
        }

        Update bump(int account) {
            return Update.table("accounts").key(List.of(account)).set("balance", col("balance").add(1));
        }

        @Test
        void commitAndRollback() {
            Transaction committed;
            try (Transaction tx = db.begin()) {
                committed = tx;
                tx.update(Update.table("accounts").key(List.of(1)).set("balance", 50));
                assertEquals(50, balance(1, tx));
                // Nobody else sees it until the commit.
                assertEquals(100, balance(1));
                tx.commit();
            }
            assertEquals(50, balance(1));
            assertTrue(committed.isEnded());
            code(ErrorCode.TRANSACTION_ABORTED, () -> committed.query(Query.table("accounts").planned()));
            code(ErrorCode.TRANSACTION_ABORTED, committed::commit);

            // A transaction closed before its commit is rolled back.
            IllegalStateException changedMind = assertThrows(IllegalStateException.class, () -> {
                try (Transaction tx = db.beginOptimistic()) {
                    tx.update(Update.table("accounts").key(List.of(1)).set("balance", 0));
                    throw new IllegalStateException("changed my mind");
                }
            });
            assertEquals("changed my mind", changedMind.getMessage());
            assertEquals(50, balance(1));

            Transaction tx = db.begin();
            tx.update(Update.table("accounts").key(List.of(1)).set("balance", 1));
            tx.rollback();
            assertEquals(50, balance(1));
            long changed = db.exclusive(t -> t.update(Update.table("accounts").key(List.of(1)).set("balance", 60)).affected());
            assertEquals(1, changed);
            assertEquals(60, balance(1));
        }

        /**
         * Against a server {@code serial} is {@code exclusive}; against a
         * directory held in this process ({@code DATABASE_TEST_EMBEDDED}) it
         * begins a serial transaction, and the same holds of it.
         */
        @Test
        void serialRunsItsWorkOnceAloneAndGivesTheCallerItsOutcome() {
            int[] runs = {0};
            long seen = db.serial(tx -> {
                runs[0]++;
                long before = balance(1, tx);
                tx.update(Update.table("accounts").key(List.of(1)).set("balance", before - 30));
                return before;
            });
            assertEquals(List.of(100L, 1), List.of(seen, runs[0]));
            assertEquals(70, balance(1));
            // What work throws is the caller's, and nothing of it is written.
            IllegalStateException refused = assertThrows(IllegalStateException.class, () -> db.serial(tx -> {
                tx.update(Update.table("accounts").key(List.of(1)).set("balance", 0));
                throw new IllegalStateException("insufficient funds");
            }));
            assertEquals("insufficient funds", refused.getMessage());
            assertEquals(70, balance(1));
            // A statement that fails fails the call, and the rest goes with it.
            code(ErrorCode.UNIQUE_VIOLATION, () -> db.serial(tx -> {
                tx.update(Update.table("accounts").key(List.of(2)).set("balance", 0));
                return tx.insert(Insert.into("accounts").set("id", 1).set("balance", 0));
            }));
            assertEquals(100, balance(2));
            // Work that ends the transaction itself: its rollback is kept, and what it throws given.
            IllegalStateException byHand = assertThrows(IllegalStateException.class, () -> db.serial(tx -> {
                tx.update(Update.table("accounts").key(List.of(2)).set("balance", 0));
                tx.rollback();
                throw new IllegalStateException("rolled back by hand");
            }));
            assertEquals("rolled back by hand", byHand.getMessage());
            assertEquals(100, balance(2));
            // The connection it ran on goes back to the pool holding nothing.
            assertEquals(100L, (long) db.exclusive(tx -> balance(2, tx)));
        }

        @Test
        void aFailedStatementEndsTheTransactionUnlessASavepointWasTaken() {
            Transaction tx = db.begin();
            tx.update(Update.table("accounts").key(List.of(1)).set("balance", 10));
            tx.savepoint("before");
            code(ErrorCode.UNIQUE_VIOLATION, () -> tx.insert(Insert.into("accounts").set("id", 1).set("balance", 0)));
            code(ErrorCode.TRANSACTION_ABORTED, () -> tx.query(Query.table("accounts").planned()));
            tx.rollbackTo("before");
            tx.update(Update.table("accounts").key(List.of(2)).set("balance", 20));
            tx.savepoint("again");
            tx.update(Update.table("accounts").key(List.of(2)).set("balance", 0));
            tx.rollbackTo("again");
            tx.release("again");
            tx.commit();
            assertEquals(List.of(10L, 20L), List.of(balance(1), balance(2)));

            Transaction failed = db.begin();
            code(ErrorCode.NOT_FOUND, () -> failed.query(Query.table("nothing").planned()));
            code(ErrorCode.TRANSACTION_ABORTED, failed::commit);
            assertTrue(failed.isEnded());
        }

        @Test
        void aTransactionThatConflictsIsRunAgain() {
            Client other = later(target.client(name));

            // By hand: what this one read was changed by a commit made beside it.
            Transaction tx = db.beginOptimistic();
            long seen = balance(1, tx);
            other.update(bump(1));
            tx.update(Update.table("accounts").key(List.of(1)).set("balance", seen - 30));
            assertFalse(tx.isConflicted());
            code(ErrorCode.CONFLICT, tx::commit);
            assertTrue(tx.isConflicted());
            assertEquals(101, balance(1));

            // transaction() does the running again by itself.
            List<Integer> runs = new ArrayList<>();
            Function<Transaction, Long> transfer = t -> {
                runs.add(runs.size());
                long available = balance(1, t);
                if (runs.size() == 1) {
                    // Another writer gets in between the read and the write.
                    other.update(bump(1));
                }
                t.update(Update.table("accounts").key(List.of(1)).set("balance", available - 30));
                t.update(Update.table("accounts").key(List.of(2)).set("balance", col("balance").add(30)));
                return available;
            };
            assertEquals(102L, db.transaction(transfer));
            assertEquals(List.of(0, 1), runs);
            assertEquals(List.of(72L, 130L), List.of(balance(1), balance(2)));

            // Beaten twice, the third run is the database's only writer: it
            // cannot conflict, and the other writer waits for it.
            runs.clear();
            db.transaction(t -> {
                runs.add(runs.size());
                long available = balance(1, t);
                if (runs.size() <= 2) {
                    other.update(bump(1));
                }
                return t.update(Update.table("accounts").key(List.of(1)).set("balance", available - 1));
            });
            assertEquals(List.of(0, 1, 2), runs);
            assertEquals(73, balance(1));

            // An error of the work's own is not a conflict: it is thrown, once.
            runs.clear();
            assertThrows(IllegalStateException.class, () -> db.transaction(t -> {
                runs.add(1);
                t.update(Update.table("accounts").key(List.of(2)).set("balance", 0));
                throw new IllegalStateException("no");
            }));
            assertEquals(List.of(1), runs);
            assertEquals(130, balance(2));
        }

        @Test
        void aTransactionThatConflictsBeforeItsCommitIsRunAgain() {
            Client other = later(target.client(name));

            // More than eight rows in one insert is more than the server does
            // twice: a transaction asked for it becomes the database's writer
            // there and then, running what it did again on the newest version.
            // If another commit has changed what it read, that fails with
            // CONFLICT at the insert, before any commit.
            Function<Integer, Insert> many = start -> {
                Insert insert = Insert.into("accounts").columns(List.of("id", "balance"));
                for (int id = start; id < start + 9; id++) {
                    insert = insert.values(List.of(id, 0));
                }
                return insert;
            };

            Transaction tx = db.beginOptimistic();
            balance(1, tx);
            other.update(bump(1));
            code(ErrorCode.CONFLICT, () -> tx.insert(many.apply(10)));
            assertTrue(tx.isConflicted());
            code(ErrorCode.CONFLICT, tx::commit);

            // transaction() runs the work again when that happens.
            List<Integer> runs = new ArrayList<>();
            db.transaction(t -> {
                runs.add(runs.size());
                long available = balance(1, t);
                if (runs.size() == 1) {
                    other.update(bump(1));
                }
                t.insert(many.apply(10 * runs.size()));
                return t.update(Update.table("accounts").key(List.of(1)).set("balance", available - 1));
            });
            assertEquals(List.of(0, 1), runs);
            assertEquals(101, balance(1));
            assertEquals(IntStream.range(20, 29).mapToObj(n -> (Object) (long) n).collect(Collectors.toList()),
                    db.query(Query.table("accounts").planned().filter(col("id").ge(10))).column("id"));
        }

        @Test
        void aReadingTransactionSeesOneMoment() throws InterruptedException {
            try (Transaction tx = db.beginRead()) {
                assertEquals(100, balance(1, tx));
                db.update(Update.table("accounts").key(List.of(1)).set("balance", 7));
                db.insert(Insert.into("accounts").set("id", 3).set("balance", 1));
                assertEquals(100, balance(1, tx));
                assertEquals(2, tx.query(Query.table("accounts").planned()).size());
                code(ErrorCode.INVALID_REQUEST, () -> tx.update(Update.table("accounts").key(List.of(1)).set("balance", 0)));
                long moment = tx.nowMicros();
                Thread.sleep(10);
                assertEquals(moment, tx.nowMicros());
            }
            assertEquals(7, balance(1));
            long total = db.read(t -> t.query(Query.table("accounts").planned()).column("balance").stream()
                    .mapToLong(n -> (Long) n).sum());
            assertEquals(108, total);
        }

        @Test
        void manyThreadsShareThePool() throws InterruptedException {
            Client shared = later(target.client(name, c -> c.withPoolSize(3)));
            List<Throwable> errors = Collections.synchronizedList(new ArrayList<>());
            List<Thread> threads = new ArrayList<>();
            for (int i = 0; i < 8; i++) {
                threads.add(new Thread(() -> {
                    try {
                        for (int n = 0; n < 10; n++) {
                            shared.transaction(t -> t.update(Update.table("accounts").key(List.of(2))
                                    .set("balance", balance(2, t) + 1)));
                        }
                    } catch (Throwable e) {
                        errors.add(e);
                    }
                }));
            }
            for (Thread thread : threads) {
                thread.start();
            }
            for (Thread thread : threads) {
                thread.join();
            }
            assertEquals(List.of(), errors);
            assertEquals(180, balance(2));
        }
    }

    @Nested
    class LocksAndTimeouts extends Case {
        @Test
        void aNamedLockIsHeldByOneAtATime() throws InterruptedException {
            Client other = later(target.client(name));
            LockGuard guard = db.tryLock("migrate").orElseThrow();
            assertEquals("migrate", guard.name());
            assertTrue(other.tryLock("migrate").isEmpty());
            other.tryLock("something else").orElseThrow().unlock();

            // The waiting thread notes whether the lock had been let go by
            // the time it got it.
            AtomicBoolean letGo = new AtomicBoolean();
            List<Boolean> gotAfterLetGo = Collections.synchronizedList(new ArrayList<>());
            Thread waiter = new Thread(() -> {
                LockGuard held = other.lock("migrate");
                gotAfterLetGo.add(letGo.get());
                held.unlock();
            });
            waiter.start();
            Thread.sleep(200);
            assertEquals(List.of(), gotAfterLetGo);
            letGo.set(true);
            guard.unlock();
            waiter.join(30_000);
            assertEquals(List.of(true), gotAfterLetGo);
            try (LockGuard again = db.lock("migrate")) {
                assertTrue(other.tryLock("migrate").isEmpty());
                assertEquals("migrate", again.name());
            }
        }

        @Test
        void aStatementPastItsDeadlineIsStopped() {
            db.createTable(new TableDef("big").column(new ColumnDef("id", Type.INT)).column(new ColumnDef("text", Type.TEXT))
                    .primaryKey(List.of("id")));
            String text = "lorem ipsum dolor sit amet ".repeat(40);
            for (int batch = 0; batch < 8; batch++) {
                Insert insert = Insert.into("big").columns(List.of("id", "text"));
                for (int n = 0; n < 500; n++) {
                    insert = insert.values(List.of(batch * 500 + n, text));
                }
                db.insert(insert);
            }
            // Every row is read and matched against a pattern that never matches.
            Expr never = col("text").ilike("%a%b%c%d%e%f%g%h%zzz%");
            Query slow = Query.table("big").planned().filter(never).select("n", count());
            long quickest = Long.MAX_VALUE;
            for (int i = 0; i < 3; i++) {
                long began = System.nanoTime();
                assertEquals(0L, db.queryOne(slow).get("n"));
                quickest = Math.min(quickest, System.nanoTime() - began);
            }
            // The deadline must fall while the statement runs, however fast
            // the machine is.
            Duration hurry = Duration.ofNanos(Math.max(quickest / 8, 1_000_000));
            Client hurried = later(target.client(name, c -> c.withStatementTimeout(hurry)));
            code(ErrorCode.TIMEOUT, () -> hurried.query(slow));
            code(ErrorCode.TIMEOUT, () -> hurried.update(Update.table("big").planned().filter(never.not()).set("text", "x")));
            // The connection is still good, and nothing was changed.
            assertEquals(27 * 40, hurried.get("big", List.of(1)).orElseThrow().getString("text").length());
        }

        @Test
        @DisabledIfEnvironmentVariable(named = "DATABASE_TEST_EMBEDDED", matches = ".+", disabledReason = TestServer.SERVER_ALONE)
        void aConnectionLeftMidAnswerIsNotUsedAgain() {
            Conn conn = new Conn(server().config(name), null, null);
            later(conn::close);
            conn.send(new Request(Codec.PING));
            assertEquals(ErrorCode.CONNECTION, assertThrows(DbException.class, () -> conn.call(new Request(Codec.PING))).code());
        }
    }

    @Nested
    @DisabledIfEnvironmentVariable(named = "DATABASE_TEST_EMBEDDED", matches = ".+", disabledReason = TestServer.SERVER_ALONE)
    class Administration extends Case {
        @Test
        void databasesAndPasswords() {
            TestServer server = server();
            Admin admin = later(server.admin()).admin();
            assertTrue(admin.listDatabases().contains(name));
            String other = name + "_other";
            admin.createDatabase(other, "first");
            code(ErrorCode.ALREADY_EXISTS, () -> admin.createDatabase(other, "first"));
            admin.createDatabaseIfNotExists(other, "ignored");
            String at = "@127.0.0.1:" + server.port;
            Client.connect("database://" + other + ":first" + at).close();
            admin.setPassword(other, "s3cr@t/2");
            code(ErrorCode.ACCESS_DENIED, () -> Client.connect("database://" + other + ":first" + at));
            Client.connect("database://anything:s3cr%40t%2F2" + at + "/" + other + "?pool=1&name=test").close();
            code(ErrorCode.ACCESS_DENIED, () -> Client.connect("database://nothing:" + TestServer.PASSWORD + at));
            // A database's own password does not administer the server.
            code(ErrorCode.ACCESS_DENIED, () -> db.admin().listDatabases());
            code(ErrorCode.ACCESS_DENIED, () -> db.admin().createDatabase("x", "y"));
            admin.dropDatabase(other);
            admin.dropDatabaseIfExists(other);
            code(ErrorCode.NOT_FOUND, () -> admin.dropDatabase(other));
            assertFalse(admin.listDatabases().contains(other));
            DbException unreachable = code(ErrorCode.CONNECTION, () -> Client.connect("database://a:b@127.0.0.1:1"));
            assertTrue(unreachable.message().contains("127.0.0.1:1"), unreachable::message);
            // Times longer than a socket's timeout holds, which a URL may ask
            // for, are waited in pieces.
            Client far = later(Client.connect("database://" + TestServer.PASSWORD + at + "/" + name
                    + "?connect_timeout=1e10&statement_timeout=1e10"));
            far.ping();
        }

        @Test
        void aLazyClientConnectsAtItsFirstRequest() {
            TestServer server = server();
            code(ErrorCode.INVALID_REQUEST, () -> Client.lazy("not-a-url"));

            Client unreachable = later(Client.lazy("database://a:b@127.0.0.1:1"));
            code(ErrorCode.CONNECTION, unreachable::ping);

            Client byUrl = later(Client.lazy("database://" + name + ":" + TestServer.PASSWORD + "@127.0.0.1:" + server.port));
            byUrl.createTable(new TableDef("items").column(new ColumnDef("id", Type.INT)).primaryKey(List.of("id")));
            byUrl.insert(Insert.into("items").set("id", 7));

            Client byConfig = later(Client.lazy(server.config(name)));
            assertEquals(7L, byConfig.get("items", List.of(7)).orElseThrow().get("id"));
            byConfig.close();
            byConfig.ping();
        }

        @Test
        void checkCheckpointStatsDumpAndRestore() throws IOException {
            TestServer server = server();
            db.createTable(users());
            db.insert(Insert.into("users").columns(List.of("name", "age")).values(List.of("ann", 30)).values(List.of("bob", 40)));
            db.admin().checkpoint();
            assertTrue(db.admin().check().contains("users"));
            assertTrue(db.admin().stats().contains("optimistic transactions"));

            ByteArrayOutputStream dump = new ByteArrayOutputStream();
            long written = db.admin().dump(dump);
            byte[] dumped = dump.toByteArray();
            assertEquals(dumped.length, written);
            assertTrue(written > 0);

            Admin admin = later(server.admin()).admin();
            db.delete(Delete.from("users").key(List.of(1)));
            code(ErrorCode.ALREADY_EXISTS, () -> admin.restore(new ByteArrayInputStream(dumped)));
            admin.restore(new ByteArrayInputStream(dumped), true);
            // The database was replaced under the old connections: they are
            // told to reconnect, and a new client reads what the dump held.
            code(ErrorCode.UNAVAILABLE, () -> db.query(Query.table("users").planned()));
            Client restored = later(Client.connect(server.config(name)));
            assertEquals(List.of("ann", "bob"), restored.query(Query.table("users").planned()).column("name"));
            byte[] half = Arrays.copyOf(dumped, dumped.length / 2);
            code(ErrorCode.INVALID_REQUEST, () -> admin.restore(new ByteArrayInputStream(half), true));
            assertEquals(List.of("ann", "bob"), restored.query(Query.table("users").planned()).column("name"));
        }
    }

    /** A database with users and orders, and a role {@code reader} that may read users. */
    @Nested
    @DisabledIfEnvironmentVariable(named = "DATABASE_TEST_EMBEDDED", matches = ".+", disabledReason = TestServer.SERVER_ALONE)
    class Roles extends Case {
        @BeforeEach
        void reader() {
            db.createTable(users());
            db.createTable(orders());
            db.insert(Insert.into("users").set("name", "ann"));
            db.roles().create("reader", "reader-password");
            db.roles().grant("reader", Rights.READ, "users");
        }

        Config config(String role, String password) {
            return server().config(name, password).withRole(role).withPoolSize(1);
        }

        Client asRole(String role, String password) {
            return later(Client.connect(config(role, password)));
        }

        String url(String password, String settings) {
            return "database://" + name + ":" + password + "@127.0.0.1:" + server().port + "?" + settings;
        }

        @Test
        void aRoleDoesWhatItWasGrantedAndNothingElse() {
            // R-A1: the role is named in the greeting's database, which this
            // client's protocol version has like every other.
            Client reader = asRole("reader", "reader-password");
            assertEquals(List.of("ann"), reader.query(Query.table("users").planned().columns(List.of("name"))).column());
            Client byUrl = later(Client.connect(url("reader-password", "role=reader")));
            assertEquals(1, byUrl.query(Query.table("users").planned()).size());

            // R-A2: no statement reads or changes a table without the right,
            // and the refusal names the role.
            DbException read = code(ErrorCode.ACCESS_DENIED, () -> reader.query(Query.table("orders").planned()));
            assertTrue(read.message().contains("role \"reader\""), read::message);
            assertTrue(read.message().contains("\"orders\""), read::message);
            List<Executable> writes = List.of(
                    () -> reader.insert(Insert.into("users").set("name", "bob")),
                    () -> reader.update(Update.table("users").planned().filter(col("name").eq("ann")).set("age", 1)),
                    () -> reader.delete(Delete.from("users").planned().filter(col("name").eq("ann"))),
                    () -> reader.dropTable("users"));
            for (Executable write : writes) {
                DbException refused = code(ErrorCode.ACCESS_DENIED, write);
                assertTrue(refused.message().contains("role \"reader\""), refused::message);
            }
            // The role is still served after a refusal, and nothing was changed.
            assertEquals(List.of(map("name", "ann", "age", 0L)),
                    reader.query(Query.table("users").planned().columns(List.of("name", "age"))).maps());

            // The database's own password does beside the role what it always did.
            db.insert(Insert.into("users").set("name", "bob"));
            assertEquals(0, db.query(Query.table("orders").planned()).size());
            assertEquals(List.of("ann", "bob"),
                    reader.query(Query.table("users").planned().columns(List.of("name")).orderBy(col("name"))).column());
        }

        @Test
        void aRoleConnectsWithItsOwnPasswordAndNoOther() {
            // R-A1: the password that opens a role's connection is the role's.
            asRole("reader", "reader-password").close();
            code(ErrorCode.ACCESS_DENIED, () -> Client.connect(config("reader", "not-the-password")));
            code(ErrorCode.ACCESS_DENIED, () -> Client.connect(config("reader", TestServer.PASSWORD)));
            code(ErrorCode.ACCESS_DENIED, () -> Client.connect(config("nobody", "reader-password")));
            code(ErrorCode.ACCESS_DENIED, () -> Client.connect(url(TestServer.PASSWORD, "role=reader")));
            // The role's password is not the database's.
            code(ErrorCode.ACCESS_DENIED, () -> Client.connect(config(null, "reader-password")));
            // A role that was dropped connects no more.
            db.roles().drop("reader");
            code(ErrorCode.ACCESS_DENIED, () -> Client.connect(config("reader", "reader-password")));
        }

        @Test
        void aRevokeBindsTheNextStatementOfARoleAlreadyConnected() {
            Client reader = asRole("reader", "reader-password");
            assertEquals(1, reader.query(Query.table("users").planned()).size());
            // R-A4: the revoke is answered when the call returns, and the
            // read that begins after it goes over the connection made before it.
            db.roles().revoke("reader", Rights.READ, "users");
            DbException refused = code(ErrorCode.ACCESS_DENIED, () -> reader.query(Query.table("users").planned()));
            assertTrue(refused.message().contains("role \"reader\""), refused::message);
            db.roles().grantEverywhere("reader", Rights.READ);
            assertEquals(1, reader.query(Query.table("users").planned()).size());
            assertEquals(0, reader.query(Query.table("orders").planned()).size());
        }

        @Test
        void rolesAreMadeChangedListedAndDroppedByTheClient() {
            io.github.hoiekim.database.client.Roles roles = db.roles();
            code(ErrorCode.ALREADY_EXISTS, () -> roles.create("reader", "again"));
            // Left as it is, password and rights.
            roles.createIfNotExists("reader", "ignored");
            asRole("reader", "reader-password").close();
            roles.create("clerk", "clerk-password");
            roles.grant("clerk", Rights.READ.and(Rights.INSERT), "orders");
            roles.grant("clerk", Rights.parse("read, update"), "users");
            roles.grantEverywhere("clerk", Rights.SCHEMA);
            assertEquals(List.of(
                    new RoleRights("clerk", null, Rights.SCHEMA),
                    new RoleRights("clerk", "orders", Rights.READ.and(Rights.INSERT)),
                    new RoleRights("clerk", "users", Rights.READ.and(Rights.UPDATE)),
                    new RoleRights("reader", null, Rights.NONE),
                    new RoleRights("reader", "users", Rights.READ)), roles.list());

            // What the rights say is what the role may do.
            Client clerk = asRole("clerk", "clerk-password");
            long ann = (Long) clerk.queryOne(Query.table("users").planned()).get("id");
            clerk.update(Update.table("users").key(List.of(ann)).set("age", 40));
            code(ErrorCode.ACCESS_DENIED, () -> clerk.delete(Delete.from("users").key(List.of(ann))));
            clerk.createTable(new TableDef("notes").column(new ColumnDef("id", Type.INT)).primaryKey(List.of("id")));

            // A right held on every table is taken back there, not on one.
            code(ErrorCode.INVALID_REQUEST, () -> roles.revoke("clerk", Rights.SCHEMA, "users"));
            roles.revokeEverywhere("clerk", Rights.SCHEMA.and(Rights.UPDATE));
            code(ErrorCode.ACCESS_DENIED, () -> clerk.update(Update.table("users").key(List.of(ann)).set("age", 41)));
            assertEquals(List.of(
                    new RoleRights("clerk", null, Rights.NONE),
                    new RoleRights("clerk", "orders", Rights.READ.and(Rights.INSERT)),
                    new RoleRights("clerk", "users", Rights.READ)), roles.list().subList(0, 3));

            // A new password opens new connections; the old one opens none.
            roles.setPassword("clerk", "new-password");
            assertEquals(1, clerk.query(Query.table("users").planned()).size(), "a connection already open stays open");
            code(ErrorCode.ACCESS_DENIED, () -> Client.connect(config("clerk", "clerk-password")));
            asRole("clerk", "new-password").close();

            roles.drop("clerk");
            roles.dropIfExists("clerk");
            code(ErrorCode.NOT_FOUND, () -> roles.drop("clerk"));
            assertEquals(List.of("reader", "reader"), roles.list().stream().map(RoleRights::role).toList());
            // A role does not administer roles.
            Client reader = asRole("reader", "reader-password");
            code(ErrorCode.ACCESS_DENIED, () -> reader.roles().create("mine", "pw"));
            code(ErrorCode.ACCESS_DENIED, () -> reader.roles().list());
        }
    }

    @Nested
    @DisabledIfEnvironmentVariable(named = "DATABASE_TEST_EMBEDDED", matches = ".+", disabledReason = TestServer.SERVER_ALONE)
    class Restarts {
        TestServer own() {
            TestServer own = new TestServer(null);
            later(own::stop);
            return own;
        }

        @Test
        void aPooledConnectionFromBeforeARestartIsReplaced() {
            TestServer own = own();
            Client db = later(own.client("kept"));
            db.createTable(new TableDef("t").column(new ColumnDef("id", Type.INT)).primaryKey(List.of("id")));
            db.insert(Insert.into("t").set("id", 1));
            own.restart();
            // The pooled connection is dead, and a client cannot know before
            // it tries: that request fails, and the next has a new connection.
            assertEquals(ErrorCode.CONNECTION, assertThrows(DbException.class, db::ping).code());
            assertEquals(List.of(1L), db.query(Query.table("t").planned()).column());
            // A connection that has sat idle is tried with a ping first, so
            // its caller sees nothing of the restart.
            own.restart();
            for (Conn conn : db.pool.idle()) {
                conn.lastUsed -= Pool.IDLE_CHECK_NANOS * 3;
            }
            assertEquals(List.of(1L), db.query(Query.table("t").planned()).column());
        }

        @Test
        void aClientWhoseDatabaseIsGoneFromTheServerFindsTheOneThatIsThereNext() {
            // What a database moved to another server looks like to a client
            // that goes by its name: the server it was on answers
            // UNAVAILABLE, and the next connection leads to where the
            // database now is.
            TestServer own = own();
            Client db = later(own.client("moved", c -> c.withPoolSize(1)));
            Admin admin = later(own.admin()).admin();
            TableDef table = new TableDef("t").column(new ColumnDef("id", Type.INT)).primaryKey(List.of("id"));
            db.createTable(table);
            db.insert(Insert.into("t").set("id", 1));
            admin.dropDatabase("moved");
            admin.createDatabase("moved", TestServer.PASSWORD);
            // The connection it had is told so once, and is not kept.
            assertEquals(ErrorCode.UNAVAILABLE, assertThrows(DbException.class, () -> db.query(Query.table("t").planned())).code());
            db.createTable(table);
            db.insert(Insert.into("t").set("id", 2));
            assertEquals(List.of(2L), db.query(Query.table("t").planned()).column());
        }
    }

    /**
     * Against a server that serves nothing in the clear, one that serves
     * both, and the shared one, which serves no TLS.
     */
    @Nested
    @TestInstance(TestInstance.Lifecycle.PER_CLASS)
    @DisabledIfEnvironmentVariable(named = "DATABASE_TEST_EMBEDDED", matches = ".+", disabledReason = TestServer.SERVER_ALONE)
    class OverTls {
        TestServer required;
        TestServer optional;
        final String ca = "tls_ca=" + quote(TestServer.fixture("ca.pem"));

        @BeforeAll
        void start() {
            required = new TestServer("required");
            optional = new TestServer("optional");
            required.client("test").close();
            optional.client("test").close();
        }

        @AfterAll
        void stop() {
            if (required != null) {
                required.stop();
            }
            if (optional != null) {
                optional.stop();
            }
        }

        /** Percent-encodes all but the characters a URL never needs encoded. */
        static String quote(String text) {
            StringBuilder out = new StringBuilder();
            for (byte b : text.getBytes(StandardCharsets.UTF_8)) {
                char c = (char) (b & 0xff);
                if (c < 0x80 && (Character.isLetterOrDigit(c) || "-._~".indexOf(c) >= 0)) {
                    out.append(c);
                } else {
                    out.append('%').append(String.format("%02X", b & 0xff));
                }
            }
            return out.toString();
        }

        Client connect(Object target) {
            return later(target instanceof Config config ? Client.connect(config) : Client.connect((String) target));
        }

        DbException refused(ErrorCode expected, Object target) {
            return code(expected, () -> connect(target).close());
        }

        String url(TestServer to, String host, String settings) {
            return "database://test:" + TestServer.PASSWORD + "@" + host + ":" + to.port + "?" + settings;
        }

        // R-O12: everything a connection does, it does under TLS.
        @Test
        void aClientThatVerifiesTheServerRunsItsStatementsUnderTls() {
            Client db = connect(url(required, "localhost", ca));
            db.createTable(new TableDef("notes").column(new ColumnDef("id", Type.INT)).column(new ColumnDef("body", Type.TEXT))
                    .primaryKey(List.of("id")));
            // A result of several frames, each far larger than a TLS record,
            // and requests as large.
            String body = "y".repeat(500_000);
            for (int n = 0; n < 12; n++) {
                db.insert(Insert.into("notes").set("id", n).set("body", n + ":" + body));
            }
            Rows rows = db.query(Query.table("notes").planned());
            assertEquals(12, rows.size());
            for (Row row : rows) {
                assertEquals(row.get("id") + ":" + body, row.get("body"));
            }

            db.transaction(tx -> {
                String kept = tx.queryOne(Query.table("notes").key(List.of(3))).getString("body");
                return tx.update(Update.table("notes").key(List.of(3)).set("body", kept.substring(0, 4) + "!"));
            });
            assertEquals("3:yy!", db.queryOne(Query.table("notes").key(List.of(3))).get("body"));

            Config config = required.config("test");
            Conn conn = new Conn(config, config.tls().context(), null);
            later(conn::close);
            assertTrue(conn.isTls());
            conn.send(new Request(Codec.QUERY, Query.table("notes").planned().spec()));
            List<Response> frames = new ArrayList<>();
            while (frames.isEmpty() || frames.get(frames.size() - 1).more) {
                frames.add(conn.receive());
            }
            conn.settle();
            assertTrue(frames.size() > 1);

            // The certificate carries the loopback address too, and a name
            // the host is not reached by can be given.
            Query three = Query.table("notes").key(List.of(3));
            assertEquals(1, connect(url(required, "127.0.0.1", ca)).query(three).size());
            assertEquals(1, connect(url(required, "127.0.0.1", ca + "&tls_name=database.test")).query(three).size());
            Config byNamedAddress = required.config("test").withHost("localhost")
                    .withTls(Tls.authority(TestServer.fixture("ca.pem")).name("::1"));
            assertEquals(1, connect(byNamedAddress).query(three).size());
        }

        // R-O13: with TLS required, a greeting in the clear is refused
        // whatever password it carries, and the answer says why.
        @Test
        void aServerThatRequiresTlsRefusesAClientInTheClear() {
            for (String password : List.of(TestServer.PASSWORD, "not-the-password")) {
                DbException refused = refused(ErrorCode.ACCESS_DENIED, required.config("test", password, true));
                assertTrue(refused.message().contains("only under TLS"), refused::message);
            }
        }

        // R-O13: where TLS is optional, one port serves both, and both see
        // the same data.
        @Test
        void aServerWhereTlsIsOptionalServesBoth() {
            Client secured = connect(optional.config("test"));
            Client clear = connect(optional.config("test", TestServer.PASSWORD, true));
            secured.createTable(new TableDef("notes").column(new ColumnDef("id", Type.INT)).primaryKey(List.of("id")));
            secured.insert(Insert.into("notes").set("id", 1));
            clear.insert(Insert.into("notes").set("id", 2));
            assertEquals(List.of(1L, 2L), secured.query(Query.table("notes").planned()).column());
            assertEquals(List.of(1L, 2L), clear.query(Query.table("notes").planned()).column());
        }

        // R-O12: a server the client cannot verify is not sent a greeting,
        // also where the server would have served the client in the clear.
        @Test
        void aClientRefusesAServerItCannotVerify() {
            for (TestServer to : List.of(required, optional)) {
                List<String> unverifiable = List.of(
                        // Signed by an authority the client was not given.
                        "tls_ca=" + quote(TestServer.fixture("stranger-ca.pem")),
                        // The system's authorities have not signed it either.
                        "tls=on",
                        // The right authority, for a name the certificate does not carry.
                        ca + "&tls_name=elsewhere.test");
                for (String settings : unverifiable) {
                    DbException refused = refused(ErrorCode.CONNECTION, url(to, "localhost", settings));
                    String expected = "the TLS handshake with the database at localhost:" + to.port + " failed: ";
                    assertTrue(refused.message().startsWith(expected) && refused.message().length() > expected.length(),
                            () -> to.tls + ", " + settings + ": " + refused.message());
                }
            }
            DbException unread = refused(ErrorCode.CONNECTION, url(required, "localhost", "tls_ca=%2Fnowhere%2Fca.pem"));
            assertTrue(unread.message().matches("TLS cannot be set up: /nowhere/ca\\.pem: .+"), unread::message);
            // A file of no certificate, for either setting.
            for (String setting : List.of("tls_ca=", "tls_cert=")) {
                DbException empty = refused(ErrorCode.CONNECTION,
                        url(required, "localhost", setting + quote(TestServer.fixture("server.key"))));
                assertEquals("TLS cannot be set up: " + TestServer.fixture("server.key") + " holds no certificate", empty.message());
            }
        }

        /**
         * A server serving one of the fixtures' other certificates, with its
         * key, where TLS is optional (the helper reaches it in the clear).
         */
        TestServer serving(String name) {
            TestServer server = new TestServer("optional", Map.of("DATABASE_TLS_CERT", TestServer.fixture(name + ".pem"),
                    "DATABASE_TLS_KEY", TestServer.fixture(name + ".key")));
            later(server::stop);
            server.client("test").close();
            return server;
        }

        /** A file of these fixtures' text, one after the other. */
        String joined(String... fixtures) throws IOException {
            java.nio.file.Path file = java.nio.file.Files.createTempFile("database-java-tls-", ".pem");
            later(() -> java.nio.file.Files.deleteIfExists(file));
            StringBuilder text = new StringBuilder();
            for (String fixture : fixtures) {
                text.append(java.nio.file.Files.readString(java.nio.file.Path.of(TestServer.fixture(fixture))));
            }
            java.nio.file.Files.writeString(file, text);
            return file.toString();
        }

        void assertRefused(TestServer to, String host, String settings) {
            DbException refused = refused(ErrorCode.CONNECTION, url(to, host, settings));
            String expected = "the TLS handshake with the database at " + host + ":" + to.port + " failed: ";
            assertTrue(refused.message().startsWith(expected) && refused.message().length() > expected.length(),
                    () -> settings + ": " + refused.message());
        }

        // Rule 17(d): each certificate of tls_ca is taken as the issuer of a
        // certificate of the server's chain, as the Rust client takes it.
        @Test
        void theCertificatesOfAFileAreTakenAsIssuersOfTheServersChain() throws IOException {
            // The server presents its certificate and the intermediate
            // authority that signed it; the intermediate alone will do, and
            // so will the root that signed the intermediate.
            TestServer chained = serving("intermediate");
            for (String authority : List.of("intermediate-ca.pem", "chain-ca.pem")) {
                connect(url(chained, "localhost", "tls_ca=" + quote(TestServer.fixture(authority)))).ping();
                connect(url(chained, "127.0.0.1", "tls_ca=" + quote(TestServer.fixture(authority)))).ping();
            }
            // Another authority will not.
            assertRefused(chained, "localhost", ca);
            // A file of only the server's own certificate is no authority,
            // since that certificate is not its own issuer.
            DbException own = refused(ErrorCode.CONNECTION, url(required, "localhost", "tls_ca=" + quote(TestServer.fixture("server.pem"))));
            assertTrue(own.message().startsWith("the TLS handshake with the database at localhost:" + required.port + " failed: ")
                    && own.message().contains("taken only as the issuer"), own::message);
            // Beside the authority that signed it, it is passed over.
            connect(url(required, "localhost", "tls_ca=" + quote(joined("server.pem", "ca.pem")))).ping();
        }

        // Rule 17(d): the name is looked for only among the certificate's
        // subjectAltName DNS names and addresses, as the Rust client does.
        @Test
        void aCertificateIsForTheNamesOfItsSubjectAltNameAlone() {
            // A certificate whose name is only its common name is for no name.
            TestServer commonName = serving("common-name");
            String chain = "tls_ca=" + quote(TestServer.fixture("chain-ca.pem"));
            assertRefused(commonName, "127.0.0.1", chain + "&tls_name=database.test");
            assertRefused(commonName, "localhost", chain);
            // Holding the certificate itself is knowing the server, whatever its name.
            connect(url(commonName, "127.0.0.1", "tls_cert=" + quote(TestServer.fixture("common-name.pem")) + "&tls_name=database.test"))
                    .ping();
            // A wildcard inside a label stands for nothing.
            TestServer partial = serving("partial-wildcard");
            for (String name : List.of("db.example.test", "d.example.test")) {
                assertRefused(partial, "127.0.0.1", chain + "&tls_name=" + name);
            }
            // Names are matched without regard to case, and an address only
            // against the certificate's addresses.
            connect(url(required, "127.0.0.1", ca + "&tls_name=DataBase.TEST")).ping();
            assertRefused(required, "127.0.0.1", ca + "&tls_name=127.0.0.2");
        }

        // Only a PEM file's CERTIFICATE blocks are read: a private key beside
        // them is passed over, wherever it stands.
        @Test
        void aPemFileWithAKeyBesideItsCertificateIsRead() throws IOException {
            connect(url(required, "localhost", "tls_cert=" + quote(joined("server.pem", "server.key")))).ping();
            connect(url(required, "localhost", "tls_cert=" + quote(joined("server.key", "server.pem")))).ping();
            connect(url(required, "localhost", "tls_ca=" + quote(joined("server.key", "ca.pem")))).ping();
            // The first certificate is the one, after the key.
            assertRefused(required, "localhost", "tls_cert=" + quote(joined("server.key", "stranger.pem", "server.pem")));
        }

        // As the Rust client takes a name: one that is neither a DNS name nor
        // an address is refused before anything is dialed, in every TLS
        // mode; an empty one would leave the JDK to check a name nobody gave.
        @Test
        void aNameNoCertificateCanBeForIsRefusedBeforeDialing() throws IOException {
            try (java.net.ServerSocket listener = new java.net.ServerSocket(0, 50, java.net.InetAddress.getLoopbackAddress())) {
                int port = listener.getLocalPort();
                String serverPem = TestServer.fixture("server.pem");
                String caPem = TestServer.fixture("ca.pem");
                String empty = "TLS cannot be set up: \"\" is not a name a certificate can be for";
                // The host [] is no name: without the brackets, "".
                for (String settings : List.of("tls=on", "tls_ca=" + quote(caPem), "tls_cert=" + quote(serverPem))) {
                    DbException refused = refused(ErrorCode.CONNECTION,
                            "database://test:" + TestServer.PASSWORD + "@[]:" + port + "?" + settings);
                    assertEquals(empty, refused.message(), settings);
                }
                Config local = new Config("127.0.0.1", port).withDatabase("test").withPassword(TestServer.PASSWORD);
                for (Tls tls : List.of(Tls.authority(caPem).name(""), Tls.certificate(serverPem).name(""))) {
                    assertEquals(empty, refused(ErrorCode.CONNECTION, local.withTls(tls)).message());
                }
                // A name that is neither, quoted as Rust quotes it.
                assertEquals("TLS cannot be set up: \"no name\\n\" is not a name a certificate can be for",
                        refused(ErrorCode.CONNECTION, local.withTls(Tls.authority(caPem).name("no name\n"))).message());
                // Nothing came to the listener.
                listener.setSoTimeout(200);
                assertThrows(java.net.SocketTimeoutException.class, listener::accept);
            }
        }

        /** A self-signed certificate and its key, each a PEM file, made by the JDK's keytool. */
        record SelfSigned(String pem, String key) {}

        /**
         * A self-signed RSA certificate for localhost, 127.0.0.1 and
         * database.test, made with keytool's {@code options} added (dates,
         * extendedKeyUsage), with no basicConstraints.
         */
        SelfSigned selfSigned(String... options) throws Exception {
            java.nio.file.Path dir = java.nio.file.Files.createTempDirectory("database-java-self-signed-");
            later(() -> {
                try (java.util.stream.Stream<java.nio.file.Path> files = java.nio.file.Files.list(dir)) {
                    for (java.nio.file.Path file : files.toList()) {
                        java.nio.file.Files.delete(file);
                    }
                }
                java.nio.file.Files.delete(dir);
            });
            java.nio.file.Path store = dir.resolve("self-signed.p12");
            List<String> command = new ArrayList<>(List.of(
                    java.nio.file.Path.of(System.getProperty("java.home"), "bin", "keytool").toString(),
                    "-genkeypair", "-alias", "server", "-keyalg", "RSA", "-keysize", "2048", "-dname", "CN=database.test",
                    "-ext", "san=dns:localhost,dns:database.test,ip:127.0.0.1",
                    "-keystore", store.toString(), "-storetype", "PKCS12", "-storepass", "password", "-keypass", "password"));
            command.addAll(List.of(options));
            Process keytool = new ProcessBuilder(command).redirectErrorStream(true).start();
            String said = new String(keytool.getInputStream().readAllBytes(), StandardCharsets.UTF_8);
            assertEquals(0, keytool.waitFor(), () -> String.join(" ", command) + ": " + said);
            java.security.KeyStore keys = java.security.KeyStore.getInstance("PKCS12");
            try (java.io.InputStream in = java.nio.file.Files.newInputStream(store)) {
                keys.load(in, "password".toCharArray());
            }
            java.util.Base64.Encoder base64 = java.util.Base64.getMimeEncoder(64, "\n".getBytes(StandardCharsets.US_ASCII));
            java.nio.file.Path pem = dir.resolve("server.pem");
            java.nio.file.Path key = dir.resolve("server.key");
            java.nio.file.Files.writeString(pem, "-----BEGIN CERTIFICATE-----\n"
                    + base64.encodeToString(keys.getCertificate("server").getEncoded()) + "\n-----END CERTIFICATE-----\n");
            java.nio.file.Files.writeString(key, "-----BEGIN PRIVATE KEY-----\n"
                    + base64.encodeToString(keys.getKey("server", "password".toCharArray()).getEncoded()) + "\n-----END PRIVATE KEY-----\n");
            return new SelfSigned(pem.toString(), key.toString());
        }

        /** A server serving this certificate, where TLS is optional. */
        TestServer serving(SelfSigned certificate) {
            TestServer server = new TestServer("optional", Map.of("DATABASE_TLS_CERT", certificate.pem(),
                    "DATABASE_TLS_KEY", certificate.key()));
            later(server::stop);
            server.client("test").close();
            return server;
        }

        // A self-signed certificate given as tls_ca is still asked, as the
        // Rust client (webpki) asks the server's certificate whatever vouched
        // for it, to be in its dates and, where it says what it is for, to
        // be for a TLS server; the JVM would trust it as its own anchor and
        // ask neither (docs/OPERATIONS.md: no client connects to an
        // expired certificate).
        @Test
        void aSelfSignedCertificateInTheFileIsAskedItsDatesAndItsUse() throws Exception {
            SelfSigned fine = selfSigned("-ext", "eku=serverAuth,clientAuth");
            connect(url(serving(fine), "localhost", "tls_ca=" + quote(fine.pem()))).ping();
            SelfSigned expired = selfSigned("-startdate", "-10d", "-validity", "1");
            TestServer servingExpired = serving(expired);
            assertRefused(servingExpired, "localhost", "tls_ca=" + quote(expired.pem()));
            assertTrue(refused(ErrorCode.CONNECTION, url(servingExpired, "localhost", "tls_ca=" + quote(expired.pem())))
                    .message().contains("NotAfter"));
            // tls_cert, which looks at no dates, still takes it.
            connect(url(servingExpired, "localhost", "tls_cert=" + quote(expired.pem()))).ping();
            for (String usage : List.of("clientAuth", "anyExtendedKeyUsage")) {
                SelfSigned other = selfSigned("-ext", "eku=" + usage);
                DbException refused = refused(ErrorCode.CONNECTION, url(serving(other), "localhost", "tls_ca=" + quote(other.pem())));
                assertTrue(refused.message().contains("without serverAuth"), () -> usage + ": " + refused.message());
            }
        }

        /**
         * Runs {@code body} with the JVM pointed at a store holding only the
         * certificates of {@code caPem}, which a client's trust manager reads
         * when the client is made: the system's authorities of tls=on.
         */
        void withSystemAuthority(String caPem, Executable body) throws Throwable {
            java.nio.file.Path file = java.nio.file.Files.createTempFile("database-java-truststore-", ".jks");
            later(() -> java.nio.file.Files.deleteIfExists(file));
            java.security.KeyStore store = java.security.KeyStore.getInstance("JKS");
            store.load(null, null);
            try (java.io.InputStream in = java.nio.file.Files.newInputStream(java.nio.file.Path.of(caPem))) {
                int n = 0;
                for (java.security.cert.Certificate certificate : java.security.cert.CertificateFactory.getInstance("X.509")
                        .generateCertificates(in)) {
                    store.setCertificateEntry("ca" + n++, certificate);
                }
            }
            try (java.io.OutputStream out = java.nio.file.Files.newOutputStream(file)) {
                store.store(out, "password".toCharArray());
            }
            Map<String, String> settings = Map.of("javax.net.ssl.trustStore", file.toString(),
                    "javax.net.ssl.trustStoreType", "JKS", "javax.net.ssl.trustStorePassword", "password");
            Map<String, String> kept = new java.util.HashMap<>();
            settings.keySet().forEach(name -> kept.put(name, System.getProperty(name)));
            try {
                settings.forEach(System::setProperty);
                body.execute();
            } finally {
                kept.forEach((name, value) -> {
                    if (value == null) {
                        System.clearProperty(name);
                    } else {
                        System.setProperty(name, value);
                    }
                });
            }
        }

        // tls=on: the system's authorities vouch, and the name is then
        // looked for as with tls_ca.
        @Test
        void theSystemsAuthoritiesAreAskedForTheNameToo() throws Throwable {
            withSystemAuthority(TestServer.fixture("ca.pem"), () -> {
                connect(url(required, "localhost", "tls=on")).ping();
                connect(url(required, "127.0.0.1", "tls=on&tls_name=database.test")).ping();
                assertRefused(required, "localhost", "tls=on&tls_name=elsewhere.test");
                DbException refused = refused(ErrorCode.CONNECTION, url(required, "localhost", "tls=on&tls_name=elsewhere.test"));
                assertTrue(refused.message().contains("is not for elsewhere.test"), refused::message);
            });
            // Back on the JVM's own authorities, which never signed it.
            assertRefused(required, "localhost", "tls=on");
        }

        // No certificate is looked up to be revoked, as the Rust client does
        // not look, unless this Java is told to look, as it is told for its
        // own trust manager: the fixtures say nowhere to look, so a client
        // told to look cannot know and refuses.
        @Test
        void revocationIsLookedUpOnlyWhereThisJavaIsToldTo() {
            String told = System.getProperty("com.sun.net.ssl.checkRevocation");
            try {
                System.setProperty("com.sun.net.ssl.checkRevocation", "true");
                DbException refused = refused(ErrorCode.CONNECTION, url(required, "localhost", ca));
                assertTrue(refused.message().contains("revocation"), refused::message);
            } finally {
                if (told == null) {
                    System.clearProperty("com.sun.net.ssl.checkRevocation");
                } else {
                    System.setProperty("com.sun.net.ssl.checkRevocation", told);
                }
            }
            connect(url(required, "localhost", ca)).ping();
        }

        /** A server serving this certificate and the authorities after it, where TLS is optional. */
        TestServer serving(Pki pki, Pki.Cert certificate, Pki.Cert... chain) throws IOException {
            Pki.Cert[] all = new Pki.Cert[chain.length + 1];
            all[0] = certificate;
            System.arraycopy(chain, 0, all, 1, chain.length);
            TestServer server = new TestServer("optional", Map.of("DATABASE_TLS_CERT", pki.file(all), "DATABASE_TLS_KEY", certificate.key()));
            later(server::stop);
            server.client("test").close();
            return server;
        }

        /** tls_ca of a file of these certificates. */
        String authorities(Pki pki, Pki.Cert... certificates) throws IOException {
            return "tls_ca=" + quote(pki.file(certificates));
        }

        /** Asserts the handshake fails, and says {@code why}. */
        void assertRefused(TestServer to, String host, String settings, String why) {
            assertRefused(to, host, settings);
            DbException refused = refused(ErrorCode.CONNECTION, url(to, host, settings));
            assertTrue(refused.message().contains(why), () -> settings + ": " + refused.message());
        }

        // As webpki takes tls_ca, and the system's authorities of tls=on:
        // the server's own certificate, which is not its own issuer, is no
        // authority, also where the server sends the intermediate that
        // signed it after it, and also where the file holds it issued again
        // (same subject and key); beside the root or the intermediate it is
        // passed over.
        @Test
        void theServersOwnCertificateIsNoAuthorityBesideItsChain() throws Throwable {
            Pki pki = later(new Pki());
            Pki.Cert root = pki.root("/CN=Root");
            Pki.Cert intermediate = pki.authority("/CN=Intermediate", root);
            Pki.Cert leaf = pki.server("/CN=leaf", intermediate);
            TestServer server = serving(pki, leaf, intermediate);
            TestServer alone = serving(pki, leaf);
            assertRefused(server, "localhost", authorities(pki, leaf), "taken only as the issuer");
            assertRefused(server, "localhost", authorities(pki, pki.again(leaf, "/CN=leaf", intermediate)));
            for (TestServer to : List.of(server, alone)) {
                withSystemAuthority(leaf.pem(), () -> assertRefused(to, "localhost", "tls=on", "taken only as the issuer"));
            }
            for (Pki.Cert authority : List.of(root, intermediate)) {
                connect(url(server, "localhost", authorities(pki, leaf, authority))).ping();
                connect(url(server, "localhost", authorities(pki, authority, leaf))).ping();
                withSystemAuthority(pki.file(leaf, authority), () -> connect(url(server, "localhost", "tls=on")).ping());
            }
        }

        // Its own issuer is a certificate that is named so AND signed by its
        // own key: one named so but signed by another key is no authority,
        // whatever key identifiers it carries.
        @Test
        void aCertificateNamedItsOwnIssuerButSignedByAnotherKeyIsNoAuthority() throws IOException {
            Pki pki = later(new Pki());
            Pki.Cert signer = pki.root("/CN=Self");
            List<String[]> identifiers = List.of(
                    new String[] {"subjectKeyIdentifier = none", "authorityKeyIdentifier = none"},
                    new String[] {"subjectKeyIdentifier = hash", "authorityKeyIdentifier = keyid:always"},
                    // With the signer's name and serial number, not its own.
                    new String[] {"subjectKeyIdentifier = hash", "authorityKeyIdentifier = keyid:always,issuer:always"});
            for (String[] extensions : identifiers) {
                Pki.Cert named = pki.server("/CN=Self", signer, extensions);
                assertEquals(named.certificate().getSubjectX500Principal(), named.certificate().getIssuerX500Principal());
                TestServer server = serving(pki, named);
                assertRefused(server, "localhost", authorities(pki, named), "taken only as the issuer");
                // The key that signed it vouches for it.
                connect(url(server, "localhost", authorities(pki, named, signer))).ping();
            }
        }

        // As webpki asks: every certificate below the authority, not only the
        // server's own, has an extendedKeyUsage naming serverAuth if it has
        // one at all; anyExtendedKeyUsage alone, or an empty one, will not
        // do. The authority itself is not asked.
        @Test
        void everyCertificateBelowTheAuthorityIsAskedItsUse() throws Throwable {
            Pki pki = later(new Pki());
            Pki.Cert root = pki.root("/CN=Root");
            for (String usage : List.of("extendedKeyUsage = anyExtendedKeyUsage", "extendedKeyUsage = clientAuth",
                    "2.5.29.37 = DER:30:00")) {
                Pki.Cert intermediate = pki.authority("/CN=Intermediate", root, usage);
                TestServer server = serving(pki, pki.server("/CN=leaf", intermediate), intermediate);
                assertRefused(server, "localhost", authorities(pki, root), "not for a TLS server");
                withSystemAuthority(root.pem(), () -> assertRefused(server, "localhost", "tls=on", "not for a TLS server"));
                if (!usage.startsWith("2.5.29.37")) {
                    connect(url(server, "localhost", authorities(pki, intermediate))).ping();
                }
            }
            // Also where the JVM builds the path itself, from a chain out of order.
            Pki.Cert any = pki.authority("/CN=Intermediate", root, "extendedKeyUsage = anyExtendedKeyUsage");
            Pki.Cert stranger = pki.root("/CN=Stranger");
            assertRefused(serving(pki, pki.server("/CN=leaf", any), stranger, any), "localhost", authorities(pki, root));
            Pki.Cert intermediate = pki.authority("/CN=Intermediate", root, "extendedKeyUsage = serverAuth,clientAuth");
            TestServer server = serving(pki, pki.server("/CN=leaf", intermediate), intermediate);
            connect(url(server, "localhost", authorities(pki, root))).ping();
            connect(url(serving(pki, pki.server("/CN=leaf", intermediate), stranger, intermediate), "localhost", authorities(pki, root)))
                    .ping();
            withSystemAuthority(root.pem(), () -> connect(url(server, "localhost", "tls=on")).ping());
            // The server's own, issued by an authority, is asked the same.
            for (String usage : List.of("extendedKeyUsage = anyExtendedKeyUsage", "2.5.29.37 = DER:30:00")) {
                TestServer leaf = serving(pki, pki.server("/CN=leaf", intermediate, usage), intermediate);
                assertRefused(leaf, "localhost", authorities(pki, root), "not for a TLS server");
            }
        }

        // As webpki enforces them: the nameConstraints of the authority (the
        // tls_ca certificate, or the system's), which the JVM passes over,
        // and of every certificate below it, hold for the names of every
        // certificate further down.
        @Test
        void theNamesOfTheChainAreWithinItsAuthoritiesNameConstraints() throws Throwable {
            Pki pki = later(new Pki());
            String outside = "outside the nameConstraints";
            Pki.Cert narrow = pki.root("/CN=Narrow", "nameConstraints = critical,permitted;DNS:.example.test");
            TestServer local = serving(pki, pki.server("/CN=leaf", narrow));
            for (String host : List.of("localhost", "127.0.0.1")) {
                assertRefused(local, host, authorities(pki, narrow), outside);
            }
            withSystemAuthority(narrow.pem(), () -> assertRefused(local, "localhost", "tls=on", outside));
            TestServer within = serving(pki, pki.server("/CN=db", narrow, "subjectAltName = DNS:db.example.test"));
            connect(url(within, "127.0.0.1", authorities(pki, narrow) + "&tls_name=db.example.test")).ping();
            withSystemAuthority(narrow.pem(), () -> connect(url(within, "127.0.0.1", "tls=on&tls_name=db.example.test")).ping());
            // A self-signed certificate that is its own authority is held to its own.
            Pki.Cert self = pki.server("/CN=leaf", null, "nameConstraints = critical,permitted;DNS:.example.test");
            assertRefused(serving(pki, self), "localhost", authorities(pki, self), outside);
            // Addresses: a name of another form is not held to them.
            Pki.Cert loopback = pki.root("/CN=Loopback", "nameConstraints = critical,permitted;IP:127.0.0.0/255.0.0.0");
            connect(url(serving(pki, pki.server("/CN=leaf", loopback)), "localhost", authorities(pki, loopback))).ping();
            Pki.Cert notHere = pki.root("/CN=NotHere", "nameConstraints = critical,excluded;IP:127.0.0.1/255.255.255.255");
            assertRefused(serving(pki, pki.server("/CN=leaf", notHere)), "localhost", authorities(pki, notHere), outside);
            // webpki reads no directoryName or URI constraint, and so allows
            // no name of the form, even the one allowed, and excludes every
            // one, even one not excluded; every certificate has a
            // directoryName, its subject.
            for (String[] constraint : List.of(new String[] {"permitted", "CN = leaf"}, new String[] {"excluded", "CN = other"})) {
                Pki.Cert directory = pki.root("/CN=Directory", "nameConstraints = critical," + constraint[0] + ";dirName:named",
                        "[named]", constraint[1]);
                assertRefused(serving(pki, pki.server("/CN=leaf", directory)), "localhost", authorities(pki, directory), outside);
            }
            Pki.Cert uri = pki.root("/CN=Uri", "nameConstraints = critical,excluded;URI:.example.test");
            connect(url(serving(pki, pki.server("/CN=leaf", uri)), "localhost", authorities(pki, uri))).ping();
            assertRefused(serving(pki, pki.server("/CN=leaf", uri, "subjectAltName = DNS:localhost,URI:https://db.example.test")),
                    "localhost", authorities(pki, uri), outside);
            // A name of a form webpki does not read is refused where its form
            // is constrained, whatever the constraint; the others are not
            // held to it.
            Pki.Cert email = pki.root("/CN=Email", "nameConstraints = critical,permitted;email:example.test");
            connect(url(serving(pki, pki.server("/CN=leaf", email)), "localhost", authorities(pki, email))).ping();
            assertRefused(serving(pki, pki.server("/CN=leaf", email, "subjectAltName = DNS:localhost,email:db@example.test")),
                    "localhost", authorities(pki, email), "not read");
            // An intermediate's constraints hold below it, also where it is
            // itself the authority.
            Pki.Cert root = pki.root("/CN=Root");
            for (String constraint : List.of("permitted;DNS:example.test", "permitted;dirName:allowed")) {
                Pki.Cert intermediate = pki.authority("/CN=Intermediate", root, "nameConstraints = critical," + constraint,
                        "[allowed]", "CN = leaf");
                TestServer server = serving(pki, pki.server("/CN=leaf", intermediate), intermediate);
                assertRefused(server, "localhost", authorities(pki, root));
                assertRefused(server, "localhost", authorities(pki, intermediate), outside);
            }
        }

        /**
         * A chain the server serves (its certificate first), the one
         * authority given (as tls_ca, and as the system's for tls=on; null
         * for the server's own, self-signed), and what the refusal says,
         * or null where the Rust client takes it.
         */
        record Chain(String what, Pki.Cert authority, List<Pki.Cert> served, String refused) {}

        /** The server's certificate, then the authorities it serves after it. */
        static List<Pki.Cert> concat(Pki.Cert server, List<Pki.Cert> authorities) {
            List<Pki.Cert> all = new java.util.ArrayList<>(List.of(server));
            all.addAll(authorities);
            return all;
        }

        // As webpki asks every certificate below the authority, the server's
        // own included, and a self-signed one that is its own authority
        // (rustls-webpki 0.103 with rustls's ring provider): each row with
        // tls_ca and with tls=on. A refusal of "" is the JVM's own.
        @Test
        void everyCertificateOfTheChainIsAskedWhatWebpkiAsks() throws Throwable {
            Pki pki = later(new Pki());
            Pki rsa = pki.key("RSA", "rsa_keygen_bits:2048");
            Pki.Cert root = pki.root("/CN=Root");
            Pki.Cert rsaRoot = rsa.root("/CN=RSA");
            Pki.Cert p384 = pki.key("EC", "ec_paramgen_curve:P-384").root("/CN=P384");
            Pki.Cert p521 = pki.key("EC", "ec_paramgen_curve:P-521").root("/CN=P521");
            Pki.Cert ed25519 = pki.key("ED25519").root("/CN=Ed25519");
            Pki.Cert rsa1024 = pki.key("RSA", "rsa_keygen_bits:1024").root("/CN=RSA1024");
            Pki.Cert rsa4096 = pki.key("RSA", "rsa_keygen_bits:4096").root("/CN=RSA4096");
            Pki.Cert rsa1024Below = pki.key("RSA", "rsa_keygen_bits:1024").authority("/CN=Intermediate", root);
            String msSgc = "extendedKeyUsage = 1.3.6.1.4.1.311.10.3.3";
            String nsSgc = "extendedKeyUsage = 2.16.840.1.113730.4.1";
            Pki.Cert sgcBelow = pki.authority("/CN=Intermediate", root, msSgc);
            Pki.Cert policiesBelow = pki.authority("/CN=Intermediate", root, "certificatePolicies = critical,1.2.3.4");
            Pki.Cert noAuthority = pki.server("/CN=Intermediate", root, "keyUsage = critical,keyCertSign");
            Pki.Cert version1 = pki.version1().authority("/CN=Intermediate", root);
            // Named as the root, as a root's new key is.
            Pki.Cert rollover = pki.version1().authority("/CN=Root", root);
            Pki.Cert noLonger = pki.authority("/CN=PathLen0", root, "basicConstraints = critical,CA:TRUE,pathlen:0");
            Pki.Cert under = pki.authority("/CN=Intermediate", noLonger);
            // 11: keys as ring reads them (an RSA key of 8200 bits, made once a run).
            Pki.Cert compressed = pki.point("compressed").authority("/CN=Intermediate", root);
            Pki.Cert hybrid = pki.point("hybrid").authority("/CN=Intermediate", root);
            Pki.Cert exponent3 = pki.key("RSA", "rsa_keygen_bits:2048", "rsa_keygen_pubexp:3").root("/CN=Exponent3");
            Pki.Cert exponent2to33plus1 = pki.key("RSA", "rsa_keygen_bits:2048", "rsa_keygen_pubexp:8589934593").root("/CN=Exponent");
            Pki.Cert rsa8200 = pki.key("RSA", "rsa_keygen_bits:8200").root("/CN=RSA8200");
            // 14: an RSA intermediate signed again by the root as it was, and
            // with its exponent (65537) written with a needless leading 0x00.
            Pki.Cert rsaBelow = rsa.authority("/CN=Intermediate", root);
            Pki.Cert resigned = pki.resigned(rsaBelow, rsaBelow.certificate().getPublicKey().getEncoded(), root);
            Pki.Cert needlessZero = pki.resigned(rsaBelow, Pki.needlessZero(rsaBelow.certificate()), root);
            // 12: at most six authorities between the trusted one and the server's certificate.
            List<Pki.Cert> between = new java.util.ArrayList<>();
            for (Pki.Cert above = root; between.size() < 7;) {
                above = pki.authority("/CN=Between" + (between.size() + 1), above);
                between.add(0, above);
            }
            List<Pki.Cert> six = between.subList(1, 7);
            List<Pki.Cert> sixUpward = new java.util.ArrayList<>(six);
            java.util.Collections.reverse(sixUpward);
            Pki.Cert belowSix = pki.server("/CN=leaf", six.get(0));
            Pki.Cert belowSeven = pki.server("/CN=leaf", between.get(0));
            // Guards: the trusted authority itself is not asked its signature or version.
            Pki.Cert sha1Root = rsa.signed("-sha1").root("/CN=SHA1");
            Pki.Cert version1Root = pki.version1().root("/CN=Version1");
            String pss = "rsa_padding_mode:pss";
            String unsigned = "is signed with";
            String unkeyed = "a key the Rust client does not take";
            String critical = "marks critical";
            String noServer = "without serverAuth";
            List<Chain> chains = List.of(
                    // 6b: a self-signed certificate is held to its own nameConstraints.
                    new Chain("self-signed, own nameConstraints", null, List.of(pki.server("/CN=leaf", null,
                            "nameConstraints = critical,permitted;DNS:.example.test")), "outside the nameConstraints"),
                    // 7: Server Gated Cryptography is not serverAuth.
                    new Chain("server's msSGC", root, List.of(pki.server("/CN=leaf", root, msSgc)), noServer),
                    new Chain("server's nsSGC", root, List.of(pki.server("/CN=leaf", root, nsSgc)), noServer),
                    new Chain("intermediate's msSGC", root, List.of(pki.server("/CN=leaf", sgcBelow), sgcBelow), noServer),
                    new Chain("self-signed nsSGC", null, List.of(pki.server("/CN=leaf", null, nsSgc)), noServer),
                    // 8: signatures.
                    new Chain("sha1WithRSA", rsaRoot, List.of(pki.signed("-sha1").server("/CN=leaf", rsaRoot)), unsigned),
                    new Chain("sha224WithRSA", rsaRoot, List.of(pki.signed("-sha224").server("/CN=leaf", rsaRoot)), unsigned),
                    new Chain("md5WithRSA", rsaRoot, List.of(pki.signed("-md5").server("/CN=leaf", rsaRoot)), ""),
                    new Chain("PSS, 20-byte salt", rsaRoot, List.of(pki.signed("-sha256", "-sigopt", pss, "-sigopt", "rsa_pss_saltlen:20")
                            .server("/CN=leaf", rsaRoot)), unsigned),
                    new Chain("PSS, MGF1 of another hash", rsaRoot, List.of(pki.signed("-sha256", "-sigopt", pss, "-sigopt",
                            "rsa_pss_saltlen:digest", "-sigopt", "rsa_mgf1_md:sha384").server("/CN=leaf", rsaRoot)), unsigned),
                    new Chain("ecdsa-with-SHA1", root, List.of(pki.signed("-sha1").server("/CN=leaf", root)), unsigned),
                    new Chain("ecdsa-with-SHA224", root, List.of(pki.signed("-sha224").server("/CN=leaf", root)), unsigned),
                    new Chain("ecdsa-with-SHA512", root, List.of(pki.signed("-sha512").server("/CN=leaf", root)), unsigned),
                    new Chain("self-signed ecdsa-with-SHA1", null, List.of(pki.signed("-sha1").server("/CN=leaf", null)), unsigned),
                    new Chain("sha256WithRSA", rsaRoot, List.of(pki.signed("-sha256").server("/CN=leaf", rsaRoot)), null),
                    new Chain("sha512WithRSA", rsaRoot, List.of(pki.signed("-sha512").server("/CN=leaf", rsaRoot)), null),
                    new Chain("PSS with SHA-256", rsaRoot, List.of(pki.signed("-sha256", "-sigopt", pss, "-sigopt", "rsa_pss_saltlen:digest")
                            .server("/CN=leaf", rsaRoot)), null),
                    new Chain("PSS with SHA-512", rsaRoot, List.of(pki.signed("-sha512", "-sigopt", pss, "-sigopt", "rsa_pss_saltlen:digest")
                            .server("/CN=leaf", rsaRoot)), null),
                    new Chain("P-256 with SHA-384", root, List.of(pki.signed("-sha384").server("/CN=leaf", root)), null),
                    new Chain("P-384 with SHA-256", p384, List.of(pki.signed("-sha256").server("/CN=leaf", p384)), null),
                    new Chain("Ed25519", ed25519, List.of(pki.server("/CN=leaf", ed25519)), null),
                    // 8: keys, the authority's included.
                    new Chain("P-521 authority", p521, List.of(pki.signed("-sha256").server("/CN=leaf", p521)), unkeyed),
                    new Chain("RSA 1024 authority", rsa1024, List.of(pki.signed("-sha256").server("/CN=leaf", rsa1024)), "1024 bits"),
                    new Chain("RSA 1024 intermediate", root, List.of(pki.signed("-sha256").server("/CN=leaf", rsa1024Below), rsa1024Below),
                            "1024 bits"),
                    new Chain("RSA 4096 authority", rsa4096, List.of(pki.signed("-sha256").server("/CN=leaf", rsa4096)), null),
                    // 11: keys as ring reads them. The JVM reads no EC point
                    // but an uncompressed one, as ring takes none other.
                    new Chain("compressed EC point, intermediate", root, List.of(pki.server("/CN=leaf", compressed), compressed), "Invalid EC key"),
                    new Chain("hybrid EC point, intermediate", root, List.of(pki.server("/CN=leaf", hybrid), hybrid), "Invalid EC key"),
                    new Chain("RSA exponent 3 authority", exponent3, List.of(pki.signed("-sha256").server("/CN=leaf", exponent3)), null),
                    new Chain("RSA exponent 2^33+1 authority", exponent2to33plus1, List.of(pki.signed("-sha256")
                            .server("/CN=leaf", exponent2to33plus1)), "exponent 8589934593"),
                    new Chain("RSA 8200 authority", rsa8200, List.of(pki.signed("-sha256").server("/CN=leaf", rsa8200)), "8200 bits"),
                    // 14: integers as ring reads them (the JVM reads this one as 65537).
                    new Chain("RSA intermediate signed again", root, List.of(pki.signed("-sha256").server("/CN=leaf", resigned), resigned),
                            null),
                    new Chain("RSA exponent with a needless 0x00, intermediate", root, List.of(pki.signed("-sha256")
                            .server("/CN=leaf", needlessZero), needlessZero), "exponent as no DER INTEGER"),
                    // 12: path length.
                    new Chain("six intermediates", root, concat(belowSix, six), null),
                    // Out of order, the JVM builds the path itself, where it would count five at most.
                    new Chain("six intermediates, out of order", root, concat(belowSix, sixUpward), null),
                    new Chain("seven intermediates", root, concat(belowSeven, between), "at most 6"),
                    // Guards: the trusted authority is not asked its signature or version.
                    new Chain("authority self-signed with SHA-1", sha1Root, List.of(pki.signed("-sha256").server("/CN=leaf", sha1Root)),
                            null),
                    new Chain("authority of version 1", version1Root, List.of(pki.server("/CN=leaf", version1Root)), null),
                    // 9: basicConstraints and version.
                    new Chain("server's CA:TRUE", root, List.of(pki.server("/CN=leaf", root, "basicConstraints = critical,CA:TRUE")),
                            "an authority's"),
                    new Chain("self-signed CA:TRUE", null, List.of(pki.server("/CN=leaf", null, "basicConstraints = critical,CA:TRUE")),
                            "an authority's"),
                    new Chain("self-signed CA:FALSE", null, List.of(pki.server("/CN=leaf", null, "basicConstraints = CA:FALSE")), null),
                    new Chain("intermediate without CA:TRUE", root, List.of(pki.server("/CN=leaf", noAuthority), noAuthority), ""),
                    new Chain("intermediate of version 1", root, List.of(pki.server("/CN=leaf", version1), version1), ""),
                    new Chain("self-issued intermediate of version 1", root, List.of(pki.server("/CN=leaf", rollover), rollover),
                            "of version 1"),
                    new Chain("below pathlen:0", root, List.of(pki.server("/CN=leaf", under), under, noLonger), ""),
                    new Chain("pathlen:0 authority", noLonger, List.of(pki.server("/CN=leaf", under), under), null),
                    // 10: critical extensions. (The server serves no certificate
                    // of its own of version 1 or with a critical extension
                    // webpki does not read: it reads its own as webpki does.)
                    new Chain("intermediate's critical certificatePolicies", root, List.of(pki.server("/CN=leaf", policiesBelow),
                            policiesBelow), critical),
                    new Chain("server's critical keyUsage, extendedKeyUsage and subjectAltName", root, List.of(pki.server("/CN=leaf", root,
                            "keyUsage = critical,digitalSignature", "extendedKeyUsage = critical,serverAuth",
                            "subjectAltName = critical,DNS:localhost")), null),
                    new Chain("authority's critical certificatePolicies", policiesBelow, List.of(pki.server("/CN=leaf", policiesBelow)),
                            null));
            for (Chain chain : chains) {
                Pki.Cert authority = chain.authority() != null ? chain.authority() : chain.served().get(0);
                TestServer server = serving(pki, chain.served().get(0), chain.served().subList(1, chain.served().size())
                        .toArray(Pki.Cert[]::new));
                Executable check = () -> {
                    for (String settings : List.of(authorities(pki, authority), "tls=on")) {
                        if (chain.refused() == null) {
                            connect(url(server, "localhost", settings)).ping();
                        } else {
                            DbException refused = refused(ErrorCode.CONNECTION, url(server, "localhost", settings));
                            assertTrue(refused.message().startsWith("the TLS handshake with the database at localhost:")
                                    && refused.message().contains(chain.refused()), () -> chain.what() + ", " + settings + ": "
                                            + refused.message());
                        }
                    }
                };
                withSystemAuthority(authority.pem(), () -> {
                    try {
                        check.execute();
                    } catch (AssertionError | RuntimeException e) {
                        throw new AssertionError(chain.what() + ": " + e.getMessage(), e);
                    }
                });
            }
        }

        // tls_cert: the server must present exactly this certificate, whose
        // name is not looked at; no authority's word is taken for another.
        @Test
        void aClientThatTrustsOneCertificateIsServedByTheServerThatHasIt() {
            String exactly = "tls_cert=" + quote(TestServer.fixture("server.pem"));
            Client db = connect(url(required, "localhost", exactly));
            db.ping();
            assertEquals(Tls.certificate(TestServer.fixture("server.pem")), db.config().tls());
            connect(url(optional, "127.0.0.1", exactly + "&tls_name=elsewhere.test")).ping();
            Config byConfig = required.config("test").withTls(Tls.certificate(TestServer.fixture("server.pem")).name("nothing.test"));
            connect(byConfig).ping();
            // Not another certificate, nor the authority that signed this one.
            for (String other : List.of("stranger.pem", "ca.pem")) {
                DbException refused = refused(ErrorCode.CONNECTION, url(required, "localhost", "tls_cert=" + quote(TestServer.fixture(other))));
                String expected = "the TLS handshake with the database at localhost:" + required.port + " failed: ";
                assertTrue(refused.message().startsWith(expected), () -> other + ": " + refused.message());
            }
            DbException unread = refused(ErrorCode.CONNECTION, url(required, "localhost", "tls_cert=%2Fnowhere%2Fserver.pem"));
            assertTrue(unread.message().matches("TLS cannot be set up: /nowhere/server\\.pem: .+"), unread::message);
        }

        // R-O12: a client told to use TLS never talks in the clear instead.
        @Test
        void aClientAskedForTlsDoesNotTalkToAServerThatServesNone() {
            TestServer clearOnly = server();
            DbException refused = refused(ErrorCode.CONNECTION, url(clearOnly, "127.0.0.1", ca));
            String expected = "the TLS handshake with the database at 127.0.0.1:" + clearOnly.port + " failed: ";
            assertTrue(refused.message().startsWith(expected) && refused.message().contains("does not serve TLS"),
                    refused::message);
            // The same client without the setting is served: it was the TLS.
            connect(clearOnly.config("")).ping();
        }

        // R-O12: the server speaks TLS 1.3 and nothing older.
        @Test
        void aPeerLimitedToTls12IsRefused() throws IOException {
            assertThrows(IOException.class, () -> handshake("TLSv1.2"));
            // The same peer without the limit is served: it was the version.
            assertEquals("TLSv1.3", handshake("TLSv1.3"));
        }

        private String handshake(String newest) throws IOException {
            try (SSLSocket socket = (SSLSocket) Tls.authority(TestServer.fixture("ca.pem")).context().getSocketFactory()
                    .createSocket()) {
                socket.connect(new InetSocketAddress("127.0.0.1", required.port), 10_000);
                socket.setSoTimeout(10_000);
                socket.setEnabledProtocols(new String[] {newest});
                socket.startHandshake();
                return socket.getSession().getProtocol();
            }
        }
    }

    // ------------------------------------------------ protocol versions 3 to 10

    /** Statements prepared once and run by their number, and statements sent together. */
    @Nested
    class PreparedAndBatches extends Case {
        @BeforeEach
        void accounts() {
            db.createTable(new TableDef("accounts").column(new ColumnDef("id", Type.INT))
                    .column(new ColumnDef("balance", Type.INT)).primaryKey(List.of("id")));
            db.insert(Insert.into("accounts").columns(List.of("id", "balance")).values(List.of(1, 100))
                    .values(List.of(2, 100)));
        }

        long balance(int account) {
            return db.get("accounts", List.of(account)).orElseThrow().getLong("balance");
        }

        Update move(Object account, Object amount) {
            return Update.table("accounts").key(List.of(account)).set("balance", col("balance").add(amount));
        }

        @Test
        void aPreparedStatementRunsWithTheValuesItIsGiven() {
            Prepared byKey = new Prepared(Query.table("accounts").key(List.of(Expr.param(0))));
            assertEquals(100L, db.execute(byKey, List.of(1)).get(0).get("balance"));
            assertEquals(List.of(2L), db.execute(byKey, List.of(2)).column("id"));
            assertEquals(0, db.execute(byKey, List.of(3)).size());

            Prepared add = new Prepared(Insert.into("accounts").set("id", Expr.param(0)).set("balance", Expr.param(1)));
            db.execute(add, List.of(3, 7));
            Prepared credit = new Prepared(move(Expr.param(0), Expr.param(1)));
            assertEquals(1, db.execute(credit, List.of(3, 5)).affected());
            assertEquals(12, balance(3));
            Prepared remove = new Prepared(Delete.from("accounts").planned().filter(col("balance").lt(Expr.param(0))));
            assertEquals(1, db.execute(remove, List.of(50)).affected());

            // In a transaction, the first statement prepared included, and
            // from another client, which has not seen the statement yet.
            db.transaction(tx -> {
                tx.execute(credit, List.of(1, -10));
                return tx.execute(credit, List.of(2, 10));
            });
            assertEquals(List.of(90L, 110L), db.query(Query.table("accounts").planned()).column("balance"));
            Client other = later(target.client(name));
            assertEquals(110L, other.execute(byKey, List.of(2)).get(0).get("balance"));

            // A value of the wrong kind is refused by the statement, which
            // runs again with the right one.
            code(ErrorCode.TYPE_MISMATCH, () -> db.execute(credit, List.of(1, "ten")));
            db.execute(credit, List.of(1, 10));
            assertEquals(100, balance(1));
            // A parameter with no value given.
            code(ErrorCode.INVALID_REQUEST, () -> db.execute(credit, List.of(1)));
            assertEquals(100, balance(1));
        }

        @Test
        void aStatementTheServerLetGoIsSentAgain() {
            // The server keeps 256 statements a connection; this connection
            // ran more, so the first is gone there, and the client, which
            // still takes it for kept, sends it again when told. (The
            // database held in this process keeps none.)
            Client one = later(target.client(name, c -> c.withPoolSize(1)));
            Prepared first = new Prepared(Query.table("accounts").key(List.of(Expr.param(0))));
            assertEquals(1, one.execute(first, List.of(1)).size());
            for (int n = 0; n < 300; n++) {
                one.execute(new Prepared(Query.table("accounts").key(List.of(Expr.param(0))).limit(n + 1)), List.of(2));
            }
            Conn conn = one.pool.idle().get(0);
            if (TestServer.EMBEDDED) {
                // The database held in this process keeps none: each run
                // brings its statement.
                assertEquals(0, conn.keptStatements(), "nothing taken for kept in the process");
            } else {
                assertTrue(conn.keptStatements() > 256, "the client takes more for kept than the server keeps");
            }
            assertEquals(1, one.execute(first, List.of(1)).size());
            // Once more, by its number alone.
            assertEquals(1, one.execute(first, List.of(2)).size());
            assertEquals(1, one.pool.idle().size(), "the connection is kept");
        }

        @Test
        void aBatchIsOneTransactionWithAResultForEachStatement() {
            Prepared byKey = new Prepared(Query.table("accounts").key(List.of(Expr.param(0))));
            Batch transfer = new Batch().add(move(1, -30)).expect(1).add(move(2, 30)).expect(1)
                    .addPrepared(byKey, List.of(1)).add(Insert.into("accounts").set("id", 3).set("balance", 0));
            List<Rows> results = db.batch(transfer);
            assertEquals(4, results.size());
            assertEquals(List.of(1L, 1L), List.of(results.get(0).affected(), results.get(1).affected()));
            assertEquals(List.of(70L), results.get(2).column("balance"));
            assertEquals(1, results.get(3).affected());
            assertEquals(List.of(70L, 130L, 0L), db.query(Query.table("accounts").planned()).column("balance"));

            // A statement that changes other than the rows it expects undoes
            // the whole batch, and so does one that fails.
            Batch missing = new Batch().add(move(1, -30)).expect(1).add(move(9, 30)).expect(1);
            DbException unmet = code(ErrorCode.UNMET, () -> db.batch(missing));
            assertTrue(unmet.message().startsWith("statement 2 of the batch affected 0 rows where it had to affect 1: "),
                    unmet::message);
            code(ErrorCode.UNIQUE_VIOLATION,
                    () -> db.batch(new Batch().add(move(1, -30)).add(Insert.into("accounts").set("id", 3).set("balance", 1))));
            assertEquals(List.of(70L, 130L, 0L), db.query(Query.table("accounts").planned()).column("balance"));
            assertEquals(List.of(), db.batch(new Batch()));

            // The same batch, run again on this client and then on another
            // that has never seen its prepared statement.
            Batch read = new Batch().addPrepared(byKey, List.of(2)).addPrepared(byKey, List.of(3));
            assertEquals(List.of(130L), db.batch(read).get(0).column("balance"));
            assertEquals(List.of(0L), db.batch(read).get(1).column("balance"));
            Client other = later(target.client(name, c -> c.withPoolSize(1)));
            assertEquals(List.of(130L), other.batch(read).get(0).column("balance"));
        }

        @Test
        void aQueryIsExplainedAndTheWholeTableIsAskedFor() {
            for (int id = 3; id <= 50; id++) {
                db.insert(Insert.into("accounts").set("id", id).set("balance", id));
            }
            Explained byKey = db.explain(Query.table("accounts").key(List.of(7)));
            assertEquals(1, byKey.rowsReturned());
            assertTrue(byKey.rowsRead() <= 1, byKey::toString);
            assertFalse(byKey.way().isEmpty());
            assertFalse(byKey.way().contains("whole table"), byKey::way);

            Query all = Query.table("accounts").whole().filter(col("balance").ge(40));
            Explained whole = db.explain(all);
            assertEquals(50, whole.rowsRead());
            // 40 to 50, and the two of 100.
            assertEquals(13, whole.rowsReturned());
            assertEquals("\"accounts\" by the whole table", whole.way());
            assertFalse(whole.took().isNegative());
            assertEquals(db.query(Query.table("accounts").planned().filter(col("balance").ge(40))), db.query(all));
            // A whole table has no order to reverse.
            assertEquals(db.query(Query.table("accounts").whole()), db.query(Query.table("accounts").whole().reverse()));
            assertEquals(50, db.query(Query.table("accounts").whole()).size());

            Prepared byParam = new Prepared(Query.table("accounts").key(List.of(Expr.param(0))));
            assertEquals(1, db.explainPrepared(byParam, List.of(9)).rowsReturned());
            // Only a query is explained.
            Prepared insert = new Prepared(Insert.into("accounts").set("id", Expr.param(0)));
            code(ErrorCode.INVALID_REQUEST, () -> db.explainPrepared(insert, List.of(99)));
            assertTrue(db.get("accounts", List.of(99)).isEmpty());
        }
    }

    /** Transactions that begin with their first statement, and the retry loop. */
    @Nested
    class Beginnings extends Case {
        @BeforeEach
        void accounts() {
            db.createTable(new TableDef("accounts").column(new ColumnDef("id", Type.INT))
                    .column(new ColumnDef("balance", Type.INT)).primaryKey(List.of("id")));
            db.insert(Insert.into("accounts").set("id", 1).set("balance", 0));
        }

        Update bump() {
            return Update.table("accounts").key(List.of(1)).set("balance", col("balance").add(1));
        }

        long balance() {
            return db.get("accounts", List.of(1)).orElseThrow().getLong("balance");
        }

        @Test
        void aTransactionSeesWhatWasCommittedBeforeItsFirstStatement() {
            Client other = later(target.client(name));
            long seen = db.read(tx -> {
                // Begun on the server only now, after the other's commit.
                other.update(bump());
                return tx.get("accounts", List.of(1)).orElseThrow().getLong("balance");
            });
            assertEquals(1, seen);
            // A transaction begun at once sees what was there when it began.
            try (Transaction tx = db.beginRead()) {
                other.update(bump());
                assertEquals(1, tx.get("accounts", List.of(1)).orElseThrow().getLong("balance"));
            }
        }

        @Test
        void anExclusiveTransactionWaitsForTheLockOnlyWhenItRunsAStatement() {
            Client other = later(target.client(name, c -> c.withLockWait(Duration.ofMillis(200))));
            try (Transaction holder = db.begin()) {
                holder.update(bump());
                // Nothing run, nothing waited for.
                assertEquals("nothing", other.exclusive(tx -> "nothing"));
                code(ErrorCode.LOCK_TIMEOUT, () -> other.exclusive(tx -> tx.query(Query.table("accounts").planned())));
                holder.commit();
            }
            assertEquals(1L, other.<Long>exclusive(tx -> tx.update(bump()).affected()));
            assertEquals(2, balance());
            // A transaction whose first statement could not be written
            // begins with the next one.
            // (The builders refuse a value the database has none for; a
            // request made here without them reaches the encoding with it.)
            Prepared set = new Prepared(Update.table("accounts").key(List.of(1)).set("balance", Expr.param(0)));
            Request unwritable = new Request(Codec.PREPARED, set.id(), Prepared.request(set.statement()), List.of(new Object()));
            assertEquals(3L, db.<Long>exclusive(tx -> {
                assertThrows(IllegalArgumentException.class, () -> tx.call(unwritable));
                tx.update(bump());
                return tx.get("accounts", List.of(1)).orElseThrow().getLong("balance");
            }));
            // And one whose work throws after it is rolled back.
            assertThrows(IllegalStateException.class, () -> db.exclusive(tx -> {
                tx.update(bump());
                throw new IllegalStateException("no");
            }));
            assertEquals(3, balance());
            // A savepoint first begins it too.
            db.exclusive(tx -> {
                tx.savepoint("a");
                tx.update(bump());
                tx.rollbackTo("a");
                return null;
            });
            assertEquals(3, balance());
        }

        /** Runs a transaction that conflicts in each run made beside the others, and says which kinds ran. */
        List<TxnKind> conflicting(Client client, Client other, boolean conflict) {
            List<TxnKind> kinds = new ArrayList<>();
            client.transaction(tx -> {
                kinds.add(tx.kind);
                // What it is told, a commit beside it then changes.
                long seen = tx.get("accounts", List.of(1)).orElseThrow().getLong("balance");
                if (conflict && tx.kind == TxnKind.OPTIMISTIC) {
                    other.update(bump());
                }
                tx.update(Update.table("accounts").key(List.of(1)).set("balance", seen + 1));
                return null;
            });
            return kinds;
        }

        @Test
        void theRetryLoopRunsBesideTheOthersAsOftenAsItIsToldAndThenTakesTheLock() {
            Client other = later(target.client(name));
            TxnKind o = TxnKind.OPTIMISTIC;
            TxnKind e = TxnKind.EXCLUSIVE;
            Client two = later(target.client(name));
            assertEquals(List.of(o, o, e), conflicting(two, other, true));
            assertEquals(List.of(o), conflicting(two, other, false));
            long before = balance();
            conflicting(two, other, false);
            assertEquals(before + 1, balance());
        }

        @Test
        void theRunsBesideTheOthersAreSetByTheConfiguration() {
            Client other = later(target.client(name));
            TxnKind o = TxnKind.OPTIMISTIC;
            TxnKind e = TxnKind.EXCLUSIVE;
            Client one = later(target.client(name, c -> c.withOptimisticRuns(1)));
            assertEquals(List.of(o, e), conflicting(one, other, true));
            Client none = later(target.client(name, c -> c.withOptimisticRuns(0)));
            assertEquals(List.of(e), conflicting(none, other, true));
            assertEquals(List.of(e), conflicting(none, other, false));
            // With none, a transaction holds the write lock from its first
            // statement: another writer that waits briefly for it gives up.
            Client brief = later(target.client(name, c -> c.withLockWait(Duration.ofMillis(200))));
            long before = balance();
            none.transaction(tx -> {
                tx.get("accounts", List.of(1));
                code(ErrorCode.LOCK_TIMEOUT, () -> brief.exclusive(t -> t.update(bump())));
                return null;
            });
            assertEquals(before, balance());
        }

        // The URL is a server's.
        @Test
        @DisabledIfEnvironmentVariable(named = "DATABASE_TEST_EMBEDDED", matches = ".+", disabledReason = TestServer.SERVER_ALONE)
        void theRunsBesideTheOthersAreSetByTheUrl() {
            Client other = later(target.client(name));
            TxnKind o = TxnKind.OPTIMISTIC;
            TxnKind e = TxnKind.EXCLUSIVE;
            Client three = later(Client.connect("database://" + name + ":" + TestServer.PASSWORD + "@127.0.0.1:"
                    + server().port + "?optimistic_runs=3"));
            assertEquals(List.of(o, o, o, e), conflicting(three, other, true));
            Client none = later(Client.connect("database://" + name + ":" + TestServer.PASSWORD + "@127.0.0.1:"
                    + server().port + "?optimistic_runs=0"));
            assertEquals(List.of(e), conflicting(none, other, true));
            assertEquals(List.of(e), conflicting(none, other, false));
        }

        @Test
        void whileConflictsAreTheRuleOnlyOneTransactionInEightRunsBesideTheOthers() {
            Client other = later(target.client(name));
            Client db = later(target.client(name));
            TxnKind o = TxnKind.OPTIMISTIC;
            TxnKind e = TxnKind.EXCLUSIVE;
            List<List<TxnKind>> runs = new ArrayList<>();
            for (int n = 0; n < 12; n++) {
                runs.add(conflicting(db, other, true));
            }
            List<List<TxnKind>> expected = new ArrayList<>();
            // Three first runs that conflict are not yet the rule.
            for (int n = 0; n < 3; n++) {
                expected.add(List.of(o, o, e));
            }
            // The fourth makes it so: no second run beside the others.
            expected.add(List.of(o, e));
            // Then one in eight probes, and the others take the lock at once.
            expected.add(List.of(o, e));
            for (int n = 0; n < 7; n++) {
                expected.add(List.of(e));
            }
            assertEquals(expected, runs);
            // The probe that commits shows the conflicts are over.
            assertEquals(List.of(o), conflicting(db, other, false));
            assertEquals(List.of(o), conflicting(db, other, false));
            assertEquals(List.of(o, o, e), conflicting(db, other, true));
        }
    }

    /** A server's own Unix domain socket, beside its TCP port. */
    @Nested
    @DisabledIfEnvironmentVariable(named = "DATABASE_TEST_EMBEDDED", matches = ".+", disabledReason = TestServer.SERVER_ALONE)
    class OverASocket {
        @Test
        void aClientConnectsOverTheServersSocketAndDoesEverythingThere() {
            TestServer own = new TestServer(null, Map.of("DATABASE_SOCKET", "{dir}/database.sock"));
            later(own::stop);
            String socket = own.dir.resolve("database.sock").toString();
            later(own.client("shop")).createTable(new TableDef("notes").column(new ColumnDef("id", Type.INT))
                    .column(new ColumnDef("body", Type.TEXT)).primaryKey(List.of("id")));
            // The host and port are not used: there is nothing there.
            Config config = new Config("nowhere.invalid", 1).withSocket(socket).withDatabase("shop")
                    .withPassword(TestServer.PASSWORD);
            Client db = later(Client.connect(config));
            // A result of several frames, and requests far larger than a
            // socket's buffer.
            String body = "z".repeat(400_000);
            for (int n = 0; n < 12; n++) {
                db.insert(Insert.into("notes").set("id", n).set("body", n + ":" + body));
            }
            Rows rows = db.query(Query.table("notes").planned());
            assertEquals(12, rows.size());
            for (Row row : rows) {
                assertEquals(row.get("id") + ":" + body, row.get("body"));
            }
            assertEquals(1L, db.<Long>transaction(tx -> tx.update(Update.table("notes").key(List.of(3)).set("body", "short")).affected()));
            Prepared byKey = new Prepared(Query.table("notes").key(List.of(Expr.param(0))));
            assertEquals("short", db.execute(byKey, List.of(3)).get(0).get("body"));

            // By URL, the path percent-encoded.
            Client byUrl = later(Client.connect("database://shop:" + TestServer.PASSWORD + "@localhost?socket="
                    + OverTls.quote(socket)));
            assertEquals(12, byUrl.query(Query.table("notes").planned().columns(List.of("id"))).size());
            // The administrator too.
            Client admin = later(Client.connect("database://" + TestServer.ADMIN_PASSWORD + "@localhost?socket="
                    + OverTls.quote(socket)));
            assertTrue(admin.admin().listDatabases().contains("shop"));
            // The password is checked there as over TCP.
            code(ErrorCode.ACCESS_DENIED, () -> Client.connect(config.withPassword("not-the-password")));

            String missing = own.dir.resolve("nothing.sock").toString();
            DbException absent = code(ErrorCode.CONNECTION, () -> Client.connect(config.withSocket(missing)));
            assertTrue(absent.message().startsWith("cannot reach the database at " + missing + ": "), absent::message);
        }
    }

    /** A server with an archive: its bases, its listing, and what it restores. */
    @Nested
    @DisabledIfEnvironmentVariable(named = "DATABASE_TEST_EMBEDDED", matches = ".+", disabledReason = TestServer.SERVER_ALONE)
    class Archive {
        @Test
        void aDatabaseIsRestoredFromTheArchiveToAMomentOfItsHistory() {
            TestServer own = new TestServer(null, Map.of("DATABASE_ARCHIVE", "{dir}/archive", "DATABASE_ARCHIVE_SECONDS", "1"));
            later(own::stop);
            Client db = later(own.client("shop"));
            Admin admin = later(own.admin()).admin();
            db.createTable(new TableDef("orders").column(new ColumnDef("id", Type.INT)).column(new ColumnDef("item", Type.TEXT))
                    .primaryKey(List.of("id")));
            for (int id = 0; id < 10; id++) {
                db.insert(Insert.into("orders").set("id", id).set("item", "tea"));
            }
            Instant afterTen = db.now();
            admin.checkpoint();
            db.delete(Delete.from("orders").planned().filter(col("id").ge(5)));
            admin.checkpoint();

            // Each commit is listed with its position: the moment before the
            // rows are deleted is the commit before the delete.
            String listed = admin.archive("shop", true);
            List<String> positions = listed.lines().filter(line -> line.contains(" bytes") && !line.contains("base"))
                    .map(line -> line.trim().split("\\s+")[0]).toList();
            assertEquals(12, positions.size(), () -> "the table, ten rows and the delete: " + listed);
            String[] at = positions.get(10).split(":");
            Moment before = Moment.position(Long.parseLong(at[0]), Long.parseLong(at[1]));
            assertTrue(admin.archive("shop", false).contains("whole"), "without the commits, the files and whether they are whole");

            // Only the administrator restores, and not over a database unasked.
            code(ErrorCode.ACCESS_DENIED, () -> db.admin().recover("shop", before, "shop", true, ""));
            code(ErrorCode.ALREADY_EXISTS, () -> admin.recover("shop", before, "shop", false, ""));
            DbException noPassword = code(ErrorCode.INVALID_REQUEST, () -> admin.recover("shop", before, "copy", false, ""));
            assertTrue(noPassword.message().contains("no password yet"), noPassword::message);
            code(ErrorCode.NOT_FOUND, () -> admin.recover("none", before, "copy", false, TestServer.PASSWORD));

            String report = admin.recover("shop", before, "copy", false, TestServer.PASSWORD);
            assertTrue(report.contains("restored from shop."), report);
            assertEquals(10, later(Client.connect(own.config("copy"))).query(Query.table("orders").planned()).size());
            admin.recover("shop", Moment.time(afterTen), "then", false, TestServer.PASSWORD);
            assertEquals(10, later(Client.connect(own.config("then"))).query(Query.table("orders").planned()).size());
            admin.recover("shop", Moment.LATEST, "now", false, TestServer.PASSWORD);
            assertEquals(5, later(Client.connect(own.config("now"))).query(Query.table("orders").planned()).size());
            // Over the database itself: its connections are told.
            admin.recover("shop", before, "shop", true, "");
            code(ErrorCode.UNAVAILABLE, () -> db.query(Query.table("orders").planned()));
            assertEquals(10, db.query(Query.table("orders").planned()).size());

            // A base, of one database and of all.
            assertFalse(admin.base(List.of("shop")).isEmpty());
            assertFalse(admin.base().isEmpty());
            code(ErrorCode.ACCESS_DENIED, () -> db.admin().base());
            code(ErrorCode.ACCESS_DENIED, () -> db.admin().archive("shop", false));

            // A server without an archive says so.
            DbException plain = code(ErrorCode.INVALID_REQUEST, () -> later(server().admin()).admin().base());
            assertTrue(plain.message().contains("DATABASE_ARCHIVE"), plain::message);
        }
    }

    /**
     * Holding a database for a move, moving it, and the servers of a
     * cluster letting it go and asking for it. The server must be built with
     * the cluster feature.
     */
    @Nested
    @DisabledIfEnvironmentVariable(named = "DATABASE_TEST_EMBEDDED", matches = ".+", disabledReason = TestServer.SERVER_ALONE)
    class Moves {
        TestServer own(Map<String, String> settings) {
            TestServer own = new TestServer(null, settings);
            later(own::stop);
            return own;
        }

        Admin admin(TestServer server) {
            return later(server.admin()).admin();
        }

        Held hold(Admin admin, String name) {
            try {
                return admin.hold(name);
            } catch (DbException e) {
                if (e.code() == ErrorCode.INVALID_REQUEST) {
                    throw new AssertionError("the server does not hold databases: build it with the cluster feature "
                            + "(cargo build -p hoie-database --features tls,cluster): " + e.message(), e);
                }
                throw e;
            }
        }

        TableDef events() {
            return new TableDef("events").column(new ColumnDef("id", Type.INT)).primaryKey(List.of("id"));
        }

        List<Object> ids(Client db) {
            return db.query(Query.table("events").planned()).column("id");
        }

        /** Waits until {@code check} passes, which it does once the server has noticed what the test did. */
        void until(Runnable check) {
            long deadline = System.nanoTime() + Duration.ofSeconds(30).toNanos();
            while (true) {
                try {
                    check.run();
                    return;
                } catch (DbException | AssertionError e) {
                    if (System.nanoTime() > deadline) {
                        throw e;
                    }
                }
                try {
                    Thread.sleep(20);
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                    throw new IllegalStateException(e);
                }
            }
        }

        @Test
        void aHeldDatabaseTakesNoWritesUntilItIsLetGo() {
            TestServer server = own(Map.of());
            Client db = later(server.client("shop"));
            db.createTable(events());
            db.insert(Insert.into("events").set("id", 1));
            Held held = hold(admin(server), "shop");
            assertEquals("shop", held.name());
            DbException write = code(ErrorCode.UNAVAILABLE, () -> db.insert(Insert.into("events").set("id", 2)));
            assertFalse(write.message().isEmpty());
            assertEquals(List.of(1L), ids(db), "reads go on");
            // Held once at a time, by the administrator, and only what is there.
            Admin other = admin(server);
            code(ErrorCode.UNAVAILABLE, () -> other.hold("shop"));
            code(ErrorCode.ACCESS_DENIED, () -> db.admin().hold("shop"));
            code(ErrorCode.NOT_FOUND, () -> other.hold("nothing"));

            held.release();
            until(() -> db.insert(Insert.into("events").set("id", 2)));
            assertEquals(List.of(1L, 2L), ids(db));
            code(ErrorCode.INVALID_REQUEST, held::dropDatabase);

            // Dropped on the connection that holds it.
            try (Held again = hold(other, "shop")) {
                again.dropDatabase();
            }
            assertFalse(other.listDatabases().contains("shop"));
        }

        @Test
        void aDatabaseIsMovedToAnotherServerWithEverythingItHolds() {
            TestServer from = own(Map.of());
            TestServer to = own(Map.of());
            Client db = later(from.client("shop"));
            db.createTable(events());
            for (int id = 1; id <= 3; id++) {
                db.insert(Insert.into("events").set("id", id));
            }
            db.roles().create("reader", "reader-password");
            db.roles().grant("reader", Rights.READ, "events");
            Client source = later(Client.connect(from.config("").withPoolSize(2)));
            Client destination = later(to.admin());

            long bytes = Client.moveDatabase(source, destination, "shop");
            assertTrue(bytes > 0);
            assertFalse(source.admin().listDatabases().contains("shop"));
            assertTrue(destination.admin().listDatabases().contains("shop"));
            Client moved = later(Client.connect(to.config("shop")));
            assertEquals(List.of(1L, 2L, 3L), ids(moved));
            moved.insert(Insert.into("events").set("id", 4));
            Client reader = later(Client.connect(to.config("shop", "reader-password").withRole("reader")));
            assertEquals(4, reader.query(Query.table("events").planned()).size());

            // Not over a database of the same name, nor one that is not there:
            // the source's stays as it was, and takes writes.
            Client again = later(from.client("shop"));
            again.createTable(events());
            DbException there = code(ErrorCode.ALREADY_EXISTS, () -> Client.moveDatabase(source, destination, "shop"));
            assertTrue(there.message().contains("nothing was moved"), there::message);
            again.insert(Insert.into("events").set("id", 9));
            code(ErrorCode.NOT_FOUND, () -> Client.moveDatabase(source, destination, "nothing"));
            assertEquals(List.of(1L, 2L, 3L, 4L), ids(moved));
        }

        /**
         * A connection to the destination lost during the restore. The move
         * cannot tell from here whether the restore's end reached the
         * destination, which then put the database in place, so it says what
         * to look at; this one is cut before the end, and the destination has
         * none.
         */
        @Test
        void aMoveWhoseConnectionToTheDestinationIsLostSaysWhatToLookAt() throws IOException {
            TestServer from = own(Map.of());
            TestServer to = own(Map.of());
            Client shop = later(from.client("shop"));
            shop.createTable(events().column(new ColumnDef("body", Type.TEXT).defaultValue("")));
            String body = "x".repeat(4000);
            Insert insert = Insert.into("events").columns(List.of("id", "body"));
            for (int id = 0; id < 100; id++) {
                insert = insert.values(List.of(id, body));
            }
            shop.insert(insert);

            // The destination reached through a forwarder that cuts a
            // connection once it has carried 64 KiB to the server: part way
            // through the dump of 400 KB, and long after the greeting.
            ServerSocket listener = later(new ServerSocket(0, 50, InetAddress.getLoopbackAddress()));
            Thread accepting = new Thread(() -> {
                while (true) {
                    Socket client;
                    try {
                        client = listener.accept();
                    } catch (IOException e) {
                        return; // Closed with the test.
                    }
                    Thread forwarding = new Thread(() -> forwardCutting(client, to.port, 64 << 10), "forwarder");
                    forwarding.setDaemon(true);
                    forwarding.start();
                }
            }, "forwarder-accept");
            accepting.setDaemon(true);
            accepting.start();
            Client source = later(Client.connect(from.config("").withPoolSize(2)));
            Client destination = later(Client.connect(to.config("").withPort(listener.getLocalPort())));

            DbException lost = code(ErrorCode.CONNECTION, () -> Client.moveDatabase(source, destination, "shop"));
            assertTrue(lost.message().startsWith("database \"shop\" was not moved: the connection to the destination was lost ("),
                    lost::message);
            assertTrue(lost.message().endsWith("); it takes writes again here; if the destination now has \"shop\" "
                    + "(`database list` there), drop it there"), lost::message);
            // It is here, taking writes once the source has seen the holding
            // connection close; and cut before its end, the restore kept
            // nothing there.
            long deadline = System.nanoTime() + Duration.ofSeconds(30).toNanos();
            while (true) {
                try {
                    shop.insert(Insert.into("events").set("id", 100));
                    break;
                } catch (DbException e) {
                    assertTrue(e.code() == ErrorCode.UNAVAILABLE && System.nanoTime() < deadline, e::toString);
                }
                try {
                    Thread.sleep(5);
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                    throw new IllegalStateException(e);
                }
            }
            assertEquals(101, ids(shop).size());
            assertTrue(admin(to).listDatabases().isEmpty(), () -> admin(to).listDatabases().toString());
        }

        /**
         * Carries {@code client}'s bytes to the server on {@code port} until
         * it has carried {@code limit} of them, and the server's back all
         * the while; then closes both ways, as a network cut leaves them.
         */
        void forwardCutting(Socket client, int port, int limit) {
            try (client; Socket server = new Socket(InetAddress.getLoopbackAddress(), port)) {
                Thread back = new Thread(() -> {
                    try {
                        server.getInputStream().transferTo(client.getOutputStream());
                    } catch (IOException e) {
                        // Cut, as the test means it to be.
                    }
                }, "forwarder-back");
                back.setDaemon(true);
                back.start();
                InputStream in = client.getInputStream();
                OutputStream out = server.getOutputStream();
                byte[] buf = new byte[8192];
                int carried = 0;
                while (carried < limit) {
                    int n = in.read(buf);
                    if (n < 0) {
                        break;
                    }
                    out.write(buf, 0, n);
                    carried += n;
                }
            } catch (IOException e) {
                // Either side gone: the connection ends here.
            }
        }

        @Test
        void aServerOfAClusterLetsADatabaseGoAndAnotherAsksForIt() throws IOException {
            java.nio.file.Path shared = java.nio.file.Files.createTempDirectory("database-java-cluster-");
            later(() -> TestServer.remove(shared));
            Map<String, String> cluster = Map.of("DATABASE_CLUSTER", shared.resolve("cluster").toString(),
                    "DATABASE_ARCHIVE", shared.resolve("archive").toString(), "DATABASE_NODE", "127.0.0.1:{port}",
                    "DATABASE_IDLE_SECONDS", "0");
            TestServer first = own(cluster);
            TestServer second = own(cluster);
            Admin one = admin(first);
            Admin two = admin(second);
            one.createDatabase("shop", TestServer.PASSWORD);
            Client onFirst = later(Client.connect(first.config("shop")));
            onFirst.createTable(events());
            for (int id = 1; id <= 3; id++) {
                onFirst.insert(Insert.into("events").set("id", id));
            }

            // Let go by the one that has it, and asked for by the other.
            code(ErrorCode.NOT_FOUND, () -> two.detach("shop"));
            one.detach("shop");
            code(ErrorCode.CONNECTION, () -> onFirst.query(Query.table("events").planned()));
            two.attach("shop", false);
            two.attach("shop", false);
            code(ErrorCode.UNAVAILABLE, () -> one.attach("shop", false));
            Client onSecond = later(Client.connect(second.config("shop")));
            assertEquals(List.of(1L, 2L, 3L), ids(onSecond));
            onSecond.insert(Insert.into("events").set("id", 4));
            two.checkpoint();
            onSecond.insert(Insert.into("events").set("id", 5));

            // The server that has it is gone: taken by force, from what the
            // archive has of it.
            second.kill();
            code(ErrorCode.UNAVAILABLE, () -> one.attach("shop", false));
            one.attach("shop", true);
            assertEquals(List.of(1L, 2L, 3L, 4L), ids(later(Client.connect(first.config("shop")))));
        }
    }

    /**
     * A sharded database, on a server that is a cluster of one: the client
     * sends a statement for one shard straight to it, and the rest to the
     * server, which sends each on to its shard. The server must be built
     * with the cluster feature.
     */
    @Nested
    @DisabledIfEnvironmentVariable(named = "DATABASE_TEST_EMBEDDED", matches = ".+", disabledReason = TestServer.SERVER_ALONE)
    class Sharded {
        Update item(long customer, long item) {
            return Update.table("orders").key(List.of(customer, 1)).set("item", item);
        }

        Object itemOf(Client db, long customer) {
            return db.get("orders", List.of(customer, 1)).orElseThrow().get("item");
        }

        @Test
        void aShardedDatabaseIsOneDatabaseToItsClient() {
            TestServer own = new TestServer(null, Map.of("DATABASE_CLUSTER", "{dir}/cluster", "DATABASE_ARCHIVE", "{dir}/archive",
                    "DATABASE_NODE", "127.0.0.1:{port}", "DATABASE_IDLE_SECONDS", "0"));
            later(own::stop);
            Admin admin = later(own.admin()).admin();
            admin.createShardedDatabase("shop", TestServer.PASSWORD, 2);
            code(ErrorCode.ALREADY_EXISTS, () -> admin.createShardedDatabase("shop", TestServer.PASSWORD, 2));
            admin.createShardedDatabaseIfNotExists("shop", TestServer.PASSWORD, 2);
            code(ErrorCode.INVALID_REQUEST, () -> admin.createShardedDatabase("three", TestServer.PASSWORD, 3));
            assertEquals(List.of("shop"), admin.listDatabases(), "listed once, by its own name");

            Client shop = later(Client.connect(own.config("shop")));
            TableDef orders = new TableDef("orders").column(new ColumnDef("customer", Type.INT))
                    .column(new ColumnDef("n", Type.INT)).column(new ColumnDef("item", Type.INT))
                    .primaryKey(List.of("customer", "n"));
            TableDef items = new TableDef("items").column(new ColumnDef("id", Type.INT))
                    .column(new ColumnDef("price", Type.INT)).primaryKey(List.of("id"));
            shop.createShardedTable(orders, List.of("customer"));
            shop.createReferenceTable(items);
            // A table says how it is split, or that it is not.
            code(ErrorCode.INVALID_REQUEST, () -> shop.createTable(new TableDef("plain")
                    .column(new ColumnDef("id", Type.INT)).primaryKey(List.of("id"))));
            assertEquals(Set.of("orders", "items"), shop.describe().stream().map(TableSpec::name).collect(Collectors.toSet()));

            shop.insert(Insert.into("items").set("id", 1).set("price", 10));
            shop.insert(Insert.into("items").set("id", 2).set("price", 20));
            for (long customer = 1; customer <= 20; customer++) {
                shop.insert(Insert.into("orders").set("customer", customer).set("n", 1).set("item", 1));
            }
            // One query, answered by both shards; ordered and cut over the
            // rows of both.
            List<Long> customers = IntStream.rangeClosed(1, 20).mapToObj(Long::valueOf).toList();
            Rows all = shop.query(Query.table("orders").planned());
            assertEquals(20, all.size());
            assertEquals(Set.copyOf(customers), Set.copyOf(all.column("customer")));
            assertEquals(List.of(20L, 19L, 18L, 17L, 16L),
                    shop.query(Query.table("orders").planned().orderBy(col("customer").desc()).limit(5)).column("customer"));
            // Each shard is a database of its own, with its share of the
            // orders and every item: customer 1 is in the first and
            // customer 2 in the second.
            Client first = later(Client.connect(own.config("shop--0")));
            Client second = later(Client.connect(own.config("shop--1")));
            List<Object> inFirst = first.query(Query.table("orders").planned()).column("customer");
            List<Object> inSecond = second.query(Query.table("orders").planned()).column("customer");
            assertTrue(inFirst.contains(1L) && inSecond.contains(2L), () -> inFirst + " and " + inSecond);
            assertEquals(20, inFirst.size() + inSecond.size());
            assertEquals(2, first.query(Query.table("items").planned()).size());
            assertEquals(2, second.query(Query.table("items").planned()).size());

            // A transaction that writes on both shards commits on both.
            assertEquals(2L, shop.<Long>transaction(tx -> tx.update(item(1, 2)).affected() + tx.update(item(2, 2)).affected()));
            assertEquals(List.of(2L, 2L), List.of(itemOf(shop, 1), itemOf(shop, 2)));
            assertEquals(1L, itemOf(shop, 3));
            // One that gives up leaves both as they were.
            IllegalStateException given = assertThrows(IllegalStateException.class, () -> shop.transaction(tx -> {
                tx.update(item(1, 1));
                tx.update(item(2, 1));
                assertEquals(1L, tx.get("orders", List.of(2, 1)).orElseThrow().get("item"), "it reads what it wrote");
                throw new IllegalStateException("given up");
            }));
            assertEquals("given up", given.getMessage());
            assertEquals(List.of(2L, 2L), List.of(itemOf(shop, 1), itemOf(shop, 2)));

            // The only writer is one shard's. A transaction that is told to
            // be that at once is refused its second shard, and goes back to
            // run beside the others; one asked to be nothing else stays
            // refused, and leaves nothing.
            Client atOnce = later(Client.connect(own.config("shop").withOptimisticRuns(0)));
            List<TxnKind> kinds = new ArrayList<>();
            assertEquals(2L, atOnce.<Long>transaction(tx -> {
                kinds.add(tx.kind);
                return tx.update(item(1, 3)).affected() + tx.update(item(2, 3)).affected();
            }));
            assertEquals(List.of(TxnKind.EXCLUSIVE, TxnKind.OPTIMISTIC), kinds);
            assertEquals(List.of(3L, 3L), List.of(itemOf(shop, 1), itemOf(shop, 2)));
            code(ErrorCode.SEVERAL_SHARDS,
                    () -> shop.exclusive(tx -> tx.update(item(1, 4)).affected() + tx.update(item(2, 4)).affected()));
            try (Transaction tx = shop.begin()) {
                tx.update(item(2, 4));
                code(ErrorCode.SEVERAL_SHARDS, () -> tx.update(item(1, 4)));
            }
            assertEquals(List.of(3L, 3L), List.of(itemOf(shop, 1), itemOf(shop, 2)));
            assertEquals(1L, shop.<Long>exclusive(tx -> tx.update(item(2, 4)).affected()), "on one shard it is as on any database");

            admin.dropDatabase("shop");
            assertEquals(List.of(), admin.listDatabases());
        }

        /**
         * A statement for one shard is sent straight to that shard, on a
         * connection of the client's own to it, and reads and writes there
         * what it would through the database; what names no one shard, and
         * a transaction, go through the server.
         */
        @Test
        void aStatementForOneShardGoesStraightToIt() {
            TestServer own = new TestServer(null, Map.of("DATABASE_CLUSTER", "{dir}/cluster", "DATABASE_ARCHIVE", "{dir}/archive",
                    "DATABASE_NODE", "127.0.0.1:{port}", "DATABASE_IDLE_SECONDS", "0"));
            later(own::stop);
            later(own.admin()).admin().createShardedDatabase("shop", TestServer.PASSWORD, 4);
            Client shop = later(Client.connect(own.config("shop")));
            shop.createShardedTable(new TableDef("orders").column(new ColumnDef("customer", Type.INT))
                    .column(new ColumnDef("n", Type.INT)).column(new ColumnDef("item", Type.INT))
                    .primaryKey(List.of("customer", "n")), List.of("customer"));
            shop.createReferenceTable(new TableDef("items").column(new ColumnDef("id", Type.INT))
                    .column(new ColumnDef("price", Type.INT)).primaryKey(List.of("id")));
            shop.insert(Insert.into("items").columns(List.of("id", "price")).values(List.of(1, 5)).values(List.of(2, 7)));

            // Customer 1 is in shard 2 of the four, and customer 2 in shard 1.
            // A query whose filter gives the shard key one value goes to its
            // shard.
            assertEquals(0, shop.query(Query.table("orders").planned().filter(col("customer").eq(1))).size());
            assertEquals(List.of(2), shop.shards.reached());
            for (long customer = 1; customer <= 2; customer++) {
                shop.insert(Insert.into("orders").set("customer", customer).set("n", 1).set("item", customer * 10));
            }
            shop.update(item(1, 11));
            shop.batch(new Batch().add(item(2, 21)).expect(1)
                    .add(Insert.into("orders").set("customer", 2).set("n", 2).set("item", 22)));
            Prepared byKey = new Prepared(Query.table("orders").key(List.of(Expr.param(0), Expr.param(1))));
            assertEquals(List.of(22L), shop.execute(byKey, List.of(2, 2)).column("item"));
            assertEquals(List.of(11L, 21L), List.of(itemOf(shop, 1), itemOf(shop, 2)));
            assertEquals(List.of(1, 2), shop.shards.reached(), "the client reached the shards of the two customers");
            // Each shard holds what was sent to it.
            assertEquals(List.of(2L, 2L), later(Client.connect(own.config("shop--1"))).query(Query.table("orders").planned()).column("customer"));
            assertEquals(List.of(1L), later(Client.connect(own.config("shop--2"))).query(Query.table("orders").planned()).column("customer"));

            // A reference table is read on a shard, and a query of every
            // shard through the database.
            assertEquals(7L, shop.queryOne(Query.table("items").key(List.of(2))).get("price"));
            assertEquals(List.of(0, 1, 2), shop.shards.reached());
            assertEquals(3, shop.query(Query.table("orders").planned()).size());
            assertEquals(List.of(21L, 22L), shop.query(Query.table("orders").planned().filter(col("customer").eq(2))
                    .orderBy(col("n"))).column("item"));
            // A transaction across the two shards, and a delete on one.
            assertEquals(2L, shop.<Long>transaction(tx -> tx.update(item(1, 31)).affected() + tx.update(item(2, 32)).affected()));
            assertEquals(1L, shop.delete(Delete.from("orders").key(List.of(2, 2))).affected());
            assertEquals(List.of(31L, 32L), List.of(itemOf(shop, 1), itemOf(shop, 2)));
            assertTrue(shop.get("orders", List.of(2, 2)).isEmpty());
        }

        /** A forwarder to a server, which counts the requests each database is sent after the greeting. */
        final class Counting implements AutoCloseable {
            final ServerSocket listener;
            final Map<String, Integer> asked = new java.util.concurrent.ConcurrentHashMap<>();

            Counting(int port) throws IOException {
                listener = new ServerSocket(0, 50, InetAddress.getLoopbackAddress());
                Thread accepting = new Thread(() -> {
                    while (true) {
                        Socket client;
                        Socket upstream;
                        try {
                            client = listener.accept();
                            upstream = new Socket(InetAddress.getLoopbackAddress(), port);
                        } catch (IOException e) {
                            return;
                        }
                        Thread back = new Thread(() -> {
                            try (client; upstream) {
                                upstream.getInputStream().transferTo(client.getOutputStream());
                            } catch (IOException e) {
                                // Either side closed.
                            }
                        });
                        back.setDaemon(true);
                        back.start();
                        Thread forth = new Thread(() -> {
                            try (client; upstream) {
                                InputStream in = client.getInputStream();
                                OutputStream out = upstream.getOutputStream();
                                String database = null;
                                while (true) {
                                    byte[] length = in.readNBytes(4);
                                    if (length.length < 4) {
                                        return;
                                    }
                                    int size = (length[0] & 0xff) | (length[1] & 0xff) << 8 | (length[2] & 0xff) << 16 | (length[3] & 0xff) << 24;
                                    byte[] payload = in.readNBytes(size);
                                    if (database == null) {
                                        // The greeting: its timeout_ms, its tag, the version, then the database.
                                        Codec.Reader r = new Codec.Reader(payload, false);
                                        r.varintBits();
                                        r.u8();
                                        r.u32();
                                        database = r.text();
                                    } else {
                                        asked.merge(database, 1, Integer::sum);
                                    }
                                    // In one piece, which a small write after another
                                    // would not be until the first was answered.
                                    byte[] frame = Arrays.copyOf(length, 4 + payload.length);
                                    System.arraycopy(payload, 0, frame, 4, payload.length);
                                    out.write(frame);
                                    out.flush();
                                }
                            } catch (IOException e) {
                                // Either side closed.
                            }
                        });
                        forth.setDaemon(true);
                        forth.start();
                    }
                });
                accepting.setDaemon(true);
                accepting.start();
            }

            List<Integer> of(String... databases) {
                return Arrays.stream(databases).map(d -> asked.getOrDefault(d, 0)).toList();
            }

            @Override
            public void close() throws IOException {
                listener.close();
            }
        }

        /**
         * A transaction of a sharded database is begun on each shard it comes
         * to, and its statements go straight to their shards; it commits on
         * all of them or on none.
         */
        @Test
        void aTransactionsStatementsGoStraightToTheirShardsAndItCommitsOnAllOfThemOrOnNone() throws IOException {
            TestServer own = new TestServer(null, Map.of("DATABASE_CLUSTER", "{dir}/cluster", "DATABASE_ARCHIVE", "{dir}/archive",
                    "DATABASE_NODE", "127.0.0.1:{port}", "DATABASE_IDLE_SECONDS", "0"));
            later(own::stop);
            later(own.admin()).admin().createShardedDatabase("bank", TestServer.PASSWORD, 4);
            Counting forwarder = new Counting(own.port);
            later(() -> {
                try {
                    forwarder.close();
                } catch (IOException e) {
                    throw new IllegalStateException(e);
                }
            });
            Client bank = later(Client.connect(own.config("bank").withPort(forwarder.listener.getLocalPort())));
            bank.createShardedTable(new TableDef("accounts").column(new ColumnDef("id", Type.INT)).column(new ColumnDef("balance", Type.INT))
                    .primaryKey(List.of("id")), List.of("id"));
            bank.createReferenceTable(new TableDef("items").column(new ColumnDef("id", Type.INT)).column(new ColumnDef("price", Type.INT))
                    .primaryKey(List.of("id")));
            bank.insert(Insert.into("items").set("id", 1).set("price", 5));
            // Accounts 1, 2 and 9 are in shards 2, 1 and 0 of the four.
            long here = 1;
            long there = 2;
            long elsewhere = 9;
            for (long id : List.of(here, there, elsewhere)) {
                bank.insert(Insert.into("accounts").set("id", id).set("balance", 100));
            }
            String[] databases = {"bank", "bank--0", "bank--1", "bank--2"};
            java.util.function.BiFunction<Db, Long, Long> balance = (db, id) -> (Long) db.queryOne(Query.table("accounts").key(List.of(id))).get("balance");
            java.util.function.Supplier<List<Long>> balances = () -> List.of(balance.apply(bank, here), balance.apply(bank, there));
            java.util.function.Function<List<Integer>, List<Integer>> since = before -> {
                List<Integer> now = forwarder.of(databases);
                return IntStream.range(0, now.size()).mapToObj(i -> now.get(i) - before.get(i)).toList();
            };
            java.util.function.BiFunction<Long, Object, Update> to = (id, value) -> Update.table("accounts").key(List.of(id)).set("balance", value);

            // Read on two shards, written on two, committed on both. Each
            // shard is sent its statements alone, the first with the
            // transaction's beginning, and its seal; the database, the
            // commit of the two.
            List<Integer> before = forwarder.of(databases);
            long moved = bank.<Long>transaction(tx -> {
                long from = balance.apply(tx, here);
                long into = balance.apply(tx, there);
                long price = (Long) tx.queryOne(Query.table("items").key(List.of(1))).get("price");
                tx.update(to.apply(here, from - price));
                tx.update(to.apply(there, into + price));
                // It reads its own writes on each shard, and one clock on both.
                assertEquals(List.of(95L, 105L), List.of(balance.apply(tx, here), balance.apply(tx, there)));
                Function<Long, Object> clock = id -> tx.queryOne(Query.table("accounts").key(List.of(id)).select("at", Expr.now())).get("at");
                assertEquals(clock.apply(here), clock.apply(there));
                return price;
            });
            // Shard 2: begin with a read, the item, an update, a read, the
            // clock, the seal. Shard 1: begin with a read, an update, a read,
            // the clock, the seal. The database: the commit.
            assertEquals(List.of(1, 0, 5, 6), since.apply(before));
            assertEquals(5L, moved);
            assertEquals(List.of(95L, 105L), balances.get());

            // What it read on one shard is changed by another's commit before
            // it commits: it conflicts as a whole, and its write on the other
            // shard is not made.
            Transaction tx = bank.beginOptimistic();
            long seen = balance.apply(tx, there);
            tx.update(to.apply(here, seen + 1000));
            bank.update(to.apply(there, 0L));
            code(ErrorCode.CONFLICT, tx::commit);
            assertEquals(List.of(95L, 0L), balances.get());
            // Rolled back, it leaves nothing on any shard, and the database
            // itself is asked nothing.
            before = forwarder.of(databases);
            tx = bank.beginOptimistic();
            tx.update(to.apply(here, 1L));
            tx.update(to.apply(there, 1L));
            tx.rollback();
            assertEquals(List.of(0, 0, 2, 2), since.apply(before));
            assertEquals(List.of(95L, 0L), balances.get());
            // A savepoint stands on every shard it comes to, before and after.
            tx = bank.beginOptimistic();
            tx.update(to.apply(here, 96L));
            tx.savepoint("s");
            tx.update(to.apply(here, 1L));
            tx.update(to.apply(there, 1L));
            tx.rollbackTo("s");
            tx.update(to.apply(there, 2L));
            tx.commit();
            assertEquals(List.of(96L, 2L), balances.get());

            // On one shard it is that shard's transaction, of any kind, and
            // the database itself hears nothing of it.
            before = forwarder.of(databases);
            bank.transaction(t -> t.update(to.apply(elsewhere, col("balance").add(val(1)))));
            bank.exclusive(t -> t.update(to.apply(elsewhere, col("balance").add(val(1)))));
            assertEquals(List.of(0, 4, 0, 0), since.apply(before));
            assertEquals(102L, balance.apply(bank, elsewhere));
            // The only writer of one shard is not the only writer of two.
            Transaction alone = bank.begin();
            alone.update(to.apply(here, 7L));
            assertTrue(code(ErrorCode.SEVERAL_SHARDS, () -> alone.update(to.apply(there, 7L))).getMessage().contains("one shard"));
            // Committed regardless, nothing of it takes effect.
            code(ErrorCode.TRANSACTION_ABORTED, alone::commit);
            assertEquals(96L, balance.apply(bank, here));
            // A statement inside a transaction says which shard it is for.
            Transaction keyless = bank.beginOptimistic();
            assertTrue(code(ErrorCode.INVALID_REQUEST,
                    () -> keyless.update(Update.table("accounts").planned().filter(col("balance").gt(val(0))).set("balance", 0)))
                    .getMessage().contains("names the shard key"));
            keyless.rollback();
            // After a statement that failed, only a rollback is left, and a
            // commit commits nothing.
            Transaction failing = bank.beginOptimistic();
            failing.update(to.apply(here, 1L));
            failing.update(to.apply(there, 1L));
            code(ErrorCode.UNIQUE_VIOLATION, () -> failing.insert(Insert.into("accounts").set("id", there).set("balance", 1)));
            code(ErrorCode.TRANSACTION_ABORTED, () -> failing.update(to.apply(here, 2L)));
            code(ErrorCode.TRANSACTION_ABORTED, failing::commit);
            assertEquals(List.of(96L, 2L, 102L), List.of(balance.apply(bank, here), balance.apply(bank, there), balance.apply(bank, elsewhere)));
            // One that only reads reads each shard as it was when it came to
            // it, and a statement of it that is refused leaves it reading.
            Transaction reading = bank.beginRead();
            assertEquals(96L, balance.apply(reading, here));
            bank.update(to.apply(here, 97L));
            assertEquals(96L, balance.apply(reading, here));
            assertThrows(DbException.class, () -> reading.update(to.apply(here, 1L)));
            assertEquals(2L, balance.apply(reading, there));
            reading.commit();
            // No shard was left holding the rows: the next transaction on
            // them commits at once.
            bank.transaction(t -> {
                t.update(to.apply(here, 90L));
                return t.update(to.apply(there, 10L));
            });
            assertEquals(List.of(90L, 10L), balances.get());
        }
    }
}
