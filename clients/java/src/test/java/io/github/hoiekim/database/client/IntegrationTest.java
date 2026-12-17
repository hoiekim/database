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
import java.math.BigDecimal;
import java.math.BigInteger;
import java.net.InetSocketAddress;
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
            code(ErrorCode.NOT_FOUND, () -> db.query(Query.table("orders")));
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

            Rows rows = db.query(Query.table("things"));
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
            Rows found = db.query(Query.table("things").filter(col("at").eq(at)).select("id", col("id")));
            assertEquals(List.of(1L), found.column());
            found = db.query(Query.table("things").filter(col("money").gt(new BigDecimal("5.001"))).select("id", col("id")));
            assertEquals(List.of(1L), found.column());
            found = db.query(Query.table("things").filter(col("doc").jsonText(List.of("a", 3, "k")).eq("v"))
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
                    Query.table("users").select("name", concat(col("name"), "2")).select("age", col("age"))));
            assertEquals(3, copied.affected());

            // Compare-and-swap: the count is the answer.
            Update swap = Update.table("users").key(List.of(1)).filter(col("age").eq(0)).set("age", col("age").add(1))
                    .returning(List.of("age")).returningExpr("was", old("age"));
            assertEquals(map("age", 1L, "was", 0L), db.update(swap).one().asMap());
            assertEquals(0, db.update(swap).affected());
            Rows raised = db.update(Update.table("users").filter(col("age").ge(30)).set("age", col("age").add(100)));
            assertEquals(4, raised.affected());

            Rows gone = db.delete(Delete.from("users").key(List.of(3)).returning(List.of("name")));
            assertEquals("cy", gone.one().get("name"));
            assertEquals(Optional.empty(), db.get("users", List.of(3)));
            assertEquals(3, db.delete(Delete.from("users").filter(col("name").like("%2"))).affected());
            assertEquals(List.of("ann", "bob"), db.query(Query.table("users")).column("name"));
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
                    .alias("u")
                    .leftJoin(Query.table("orders").alias("o").index("orders_user_day", KeyRange.eq(List.of(col("u.id"))))
                            .limit(1))
                    .select("name", col("u.name"))
                    .select("latest", col("o.day"))
                    .select("orders", scalar(ofUser.select("n", count())))
                    .select("any", exists(ofUser)));
            assertEquals(map("name", "ann", "latest", LocalDate.of(2026, 1, 10), "orders", 10L, "any", true),
                    counted.maps().get(0));
            assertEquals(map("name", "dee", "latest", null, "orders", 0L, "any", false), counted.maps().get(3));

            Rows paged = db.query(Query.table("orders").filter(col("paid")).orderBy(col("amount").desc())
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
            code(ErrorCode.INVALID_REQUEST, () -> db.queryOne(Query.table("users")));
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
            Rows rows = db.query(Query.table("big"));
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
            conn.send(new Request(Codec.QUERY, Query.table("big").spec()));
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
            code(ErrorCode.TYPE_MISMATCH, () -> db.query(Query.table("users").filter(col("name").eq(5))));
            code(ErrorCode.NOT_FOUND, () -> db.query(Query.table("nothing")));
            code(ErrorCode.NOT_FOUND, () -> db.query(Query.table("users").index("no_such_index", KeyRange.all())));
            code(ErrorCode.ARITHMETIC, () -> db.query(Query.row().select("x", val(1).div(0))));
            code(ErrorCode.OUT_OF_RANGE, () -> db.insert(Insert.into("orders").set("user_id", 1)
                    .set("day", LocalDate.of(2026, 1, 1)).set("amount", new BigDecimal("1e14"))));
            // An error is an answer: the connection carries on, and nothing was written.
            assertEquals(List.of("ann"), db.query(Query.table("users")).column("name"));
            // A delete takes its children with it, as the foreign key says.
            db.insert(Insert.into("orders").set("user_id", 1).set("day", LocalDate.of(2026, 1, 1)).set("amount", 1));
            assertEquals(1, db.delete(Delete.from("users").key(List.of(1))).affected());
            assertEquals(0, db.query(Query.table("orders")).size());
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
            code(ErrorCode.TRANSACTION_ABORTED, () -> committed.query(Query.table("accounts")));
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
            code(ErrorCode.TRANSACTION_ABORTED, () -> tx.query(Query.table("accounts")));
            tx.rollbackTo("before");
            tx.update(Update.table("accounts").key(List.of(2)).set("balance", 20));
            tx.savepoint("again");
            tx.update(Update.table("accounts").key(List.of(2)).set("balance", 0));
            tx.rollbackTo("again");
            tx.release("again");
            tx.commit();
            assertEquals(List.of(10L, 20L), List.of(balance(1), balance(2)));

            Transaction failed = db.begin();
            code(ErrorCode.NOT_FOUND, () -> failed.query(Query.table("nothing")));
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
                    db.query(Query.table("accounts").filter(col("id").ge(10))).column("id"));
        }

        @Test
        void aReadingTransactionSeesOneMoment() throws InterruptedException {
            try (Transaction tx = db.beginRead()) {
                assertEquals(100, balance(1, tx));
                db.update(Update.table("accounts").key(List.of(1)).set("balance", 7));
                db.insert(Insert.into("accounts").set("id", 3).set("balance", 1));
                assertEquals(100, balance(1, tx));
                assertEquals(2, tx.query(Query.table("accounts")).size());
                code(ErrorCode.INVALID_REQUEST, () -> tx.update(Update.table("accounts").key(List.of(1)).set("balance", 0)));
                long moment = tx.nowMicros();
                Thread.sleep(10);
                assertEquals(moment, tx.nowMicros());
            }
            assertEquals(7, balance(1));
            long total = db.read(t -> t.query(Query.table("accounts")).column("balance").stream()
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
            Query slow = Query.table("big").filter(never).select("n", count());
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
            code(ErrorCode.TIMEOUT, () -> hurried.update(Update.table("big").filter(never.not()).set("text", "x")));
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
            code(ErrorCode.UNAVAILABLE, () -> db.query(Query.table("users")));
            Client restored = later(Client.connect(server.config(name)));
            assertEquals(List.of("ann", "bob"), restored.query(Query.table("users")).column("name"));
            byte[] half = Arrays.copyOf(dumped, dumped.length / 2);
            code(ErrorCode.INVALID_REQUEST, () -> admin.restore(new ByteArrayInputStream(half), true));
            assertEquals(List.of("ann", "bob"), restored.query(Query.table("users")).column("name"));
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
            server().role("reader-password", "create", name, "reader");
            server().role("", "grant", name, "reader", "read", "users");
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
            assertEquals(List.of("ann"), reader.query(Query.table("users").columns(List.of("name"))).column());
            Client byUrl = later(Client.connect(url("reader-password", "role=reader")));
            assertEquals(1, byUrl.query(Query.table("users")).size());

            // R-A2: no statement reads or changes a table without the right,
            // and the refusal names the role.
            DbException read = code(ErrorCode.ACCESS_DENIED, () -> reader.query(Query.table("orders")));
            assertTrue(read.message().contains("role \"reader\""), read::message);
            assertTrue(read.message().contains("\"orders\""), read::message);
            List<Executable> writes = List.of(
                    () -> reader.insert(Insert.into("users").set("name", "bob")),
                    () -> reader.update(Update.table("users").filter(col("name").eq("ann")).set("age", 1)),
                    () -> reader.delete(Delete.from("users").filter(col("name").eq("ann"))),
                    () -> reader.dropTable("users"));
            for (Executable write : writes) {
                DbException refused = code(ErrorCode.ACCESS_DENIED, write);
                assertTrue(refused.message().contains("role \"reader\""), refused::message);
            }
            // The role is still served after a refusal, and nothing was changed.
            assertEquals(List.of(map("name", "ann", "age", 0L)),
                    reader.query(Query.table("users").columns(List.of("name", "age"))).maps());

            // The database's own password does beside the role what it always did.
            db.insert(Insert.into("users").set("name", "bob"));
            assertEquals(0, db.query(Query.table("orders")).size());
            assertEquals(List.of("ann", "bob"),
                    reader.query(Query.table("users").columns(List.of("name")).orderBy(col("name"))).column());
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
            server().role("", "drop", name, "reader");
            code(ErrorCode.ACCESS_DENIED, () -> Client.connect(config("reader", "reader-password")));
        }

        @Test
        void aRevokeBindsTheNextStatementOfARoleAlreadyConnected() {
            Client reader = asRole("reader", "reader-password");
            assertEquals(1, reader.query(Query.table("users")).size());
            // R-A4: the revoke is answered when the command returns, and the
            // read that begins after it goes over the connection made before it.
            server().role("", "revoke", name, "reader", "read", "users");
            DbException refused = code(ErrorCode.ACCESS_DENIED, () -> reader.query(Query.table("users")));
            assertTrue(refused.message().contains("role \"reader\""), refused::message);
            server().role("", "grant", name, "reader", "read");
            assertEquals(1, reader.query(Query.table("users")).size());
            assertEquals(0, reader.query(Query.table("orders")).size());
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
            assertEquals(List.of(1L), db.query(Query.table("t")).column());
            // A connection that has sat idle is tried with a ping first, so
            // its caller sees nothing of the restart.
            own.restart();
            for (Conn conn : db.pool.idle()) {
                conn.lastUsed -= Pool.IDLE_CHECK_NANOS * 3;
            }
            assertEquals(List.of(1L), db.query(Query.table("t")).column());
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
            assertEquals(ErrorCode.UNAVAILABLE, assertThrows(DbException.class, () -> db.query(Query.table("t"))).code());
            db.createTable(table);
            db.insert(Insert.into("t").set("id", 2));
            assertEquals(List.of(2L), db.query(Query.table("t")).column());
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
            Rows rows = db.query(Query.table("notes"));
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
            conn.send(new Request(Codec.QUERY, Query.table("notes").spec()));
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
            assertEquals(List.of(1L, 2L), secured.query(Query.table("notes")).column());
            assertEquals(List.of(1L, 2L), clear.query(Query.table("notes")).column());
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
            DbException empty = refused(ErrorCode.CONNECTION,
                    url(required, "localhost", "tls_ca=" + quote(TestServer.fixture("server.key"))));
            assertTrue(empty.message().matches("TLS cannot be set up: .*server\\.key: .+"), empty::message);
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
}
