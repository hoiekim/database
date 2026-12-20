package io.github.hoiekim.database.client;

import static io.github.hoiekim.database.client.Expr.NULL;
import static io.github.hoiekim.database.client.Expr.all;
import static io.github.hoiekim.database.client.Expr.any;
import static io.github.hoiekim.database.client.Expr.branch;
import static io.github.hoiekim.database.client.Expr.call;
import static io.github.hoiekim.database.client.Expr.cases;
import static io.github.hoiekim.database.client.Expr.col;
import static io.github.hoiekim.database.client.Expr.count;
import static io.github.hoiekim.database.client.Expr.days;
import static io.github.hoiekim.database.client.Expr.depth;
import static io.github.hoiekim.database.client.Expr.excluded;
import static io.github.hoiekim.database.client.Expr.exists;
import static io.github.hoiekim.database.client.Expr.likeEscape;
import static io.github.hoiekim.database.client.Expr.list;
import static io.github.hoiekim.database.client.Expr.listOf;
import static io.github.hoiekim.database.client.Expr.max;
import static io.github.hoiekim.database.client.Expr.min;
import static io.github.hoiekim.database.client.Expr.minutes;
import static io.github.hoiekim.database.client.Expr.now;
import static io.github.hoiekim.database.client.Expr.old;
import static io.github.hoiekim.database.client.Expr.rank;
import static io.github.hoiekim.database.client.Expr.scalar;
import static io.github.hoiekim.database.client.Expr.seconds;
import static io.github.hoiekim.database.client.Expr.sum;
import static io.github.hoiekim.database.client.Expr.val;
import static io.github.hoiekim.database.client.Expr.when;
import static io.github.hoiekim.database.client.IndexDef.field;
import static io.github.hoiekim.database.client.IndexDef.total;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertInstanceOf;
import static org.junit.jupiter.api.Assertions.assertNotEquals;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;

import java.math.BigInteger;
import java.util.Arrays;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.UUID;
import org.junit.jupiter.api.Test;

/**
 * The builders say what the Rust client's builders say.
 *
 * <p>Each request here is written with this client's builders the way
 * {@code protocol/tests/vectors.rs} writes it with the Rust ones, and must
 * come out as the same bytes: so
 * {@code Query.table(..).planned().filter(..).filter(..)}, {@code KeyRange.within},
 * {@code returning} and the rest mean the same in both.
 */
class BuildersTest {
    private static final Map<String, Map<String, Object>> VECTORS = new HashMap<>();

    static {
        for (Map<String, Object> v : Describe.vectors()) {
            VECTORS.put((String) v.get("name"), v);
        }
    }

    private static final UUID ONE = new UUID(0x0101010101010101L, 0x0101010101010101L);

    static Query sampleQuery() {
        return Query.table("mails")
                .alias("m")
                .index("mails_user_date", KeyRange.within(List.of(ONE), Bound.UNBOUNDED, Bound.excluded(List.of(5))))
                .reverse()
                .join(Query.table("map").alias("x").key(List.of(col("m.user_id"), "INBOX", col("m.mail_id"))))
                .leftJoin(Query.table("users").alias("u").key(List.of(col("m.user_id"))).limit(1))
                .each("address", col("to").jsonPluck("address"))
                .filter(col("expunged").eq(false).and(col("subject").ilike("%hi%")).and(col("cc").isNull().not()))
                .filter(any(List.of(col("a").inList(List.of(1, 2)), exists(Query.table("t").key(List.of(col("m.id")))))))
                .groupBy(List.of(col("user_id")))
                .having(count().gt(1))
                .orderBy(col("date").desc().nullsLast())
                .orderBy(max(col("date")).filter(col("read").eq(false)))
                .offset(3)
                .limit(10)
                .select("n", count().distinct())
                .select("score", when(col("x").gt(1), col("x").mul(2).add(1), NULL).cast(Type.FLOAT))
                .select("j", col("doc").jsonText(List.of("a", 0)))
                .select("s", scalar(Query.table("t").planned().select("m", max(col("v")))))
                .distinct()
                .withTotal();
    }

    static TableDef sampleTable() {
        return new TableDef("users")
                .column(new ColumnDef("id", Type.UUID).defaultRandomUuid())
                .column(new ColumnDef("email", Type.TEXT).nullable())
                .column(new ColumnDef("n", Type.INT).autoIncrement())
                .column(new ColumnDef("amount", Type.decimal(15, 2)).defaultValue(0))
                .column(new ColumnDef("ratio", Type.DECIMAL).nullable())
                .column(new ColumnDef("tags", Type.list(Type.TEXT)).defaultValue(List.of()))
                .column(new ColumnDef("grid", Type.list(Type.list(Type.INT))).nullable())
                .column(new ColumnDef("at", Type.TIMESTAMP).defaultNow())
                .column(new ColumnDef("day", Type.DATE).nullable())
                .column(new ColumnDef("flag", Type.BOOL).defaultValue(false))
                .column(new ColumnDef("score", Type.FLOAT).defaultValue(1.5))
                .column(new ColumnDef("blob", Type.BYTES).nullable())
                .column(new ColumnDef("doc", Type.JSON).nullable())
                .column(new ColumnDef("account", Type.UUID).nullable())
                .column(new ColumnDef("body", Type.TEXT).nullable().keepStart(256))
                .column(new ColumnDef("note", Type.BYTES).keepStart(1024).defaultValue(new byte[0]))
                .primaryKey(List.of("id"))
                .unique("users_n", List.of("n"))
                .index(new IndexDef("users_email").onExpr(col("email").lower()).unique().filter(col("email").isNotNull()))
                .index(new IndexDef("users_tags").on(List.of("id")).onEach(col("tags")).onDesc("at"))
                .index(new IndexDef("users_text").on(List.of("id")).fullText(TextConfig.ENGLISH,
                        List.of(field(col("email"), 1.0), field(col("doc").jsonText(List.of("bio")), 0.4))))
                .index(new IndexDef("users_words").fullText(TextConfig.SIMPLE, List.of(field(col("email"), 1.0))))
                .index(new IndexDef("users_totals").summary(List.of(), List.of(total("count", count()))))
                .index(new IndexDef("users_by_tag")
                        .on(List.of("account"))
                        .onEach(col("tags"))
                        .filter(col("flag").eq(false))
                        .summary(List.of("account", "tag"), List.of(
                                total("count", count().filter(col("email").isNotNull())),
                                total("amount", sum(col("amount"))),
                                total("first", min(col("n"))),
                                total("last", max(col("at"))))))
                .foreignKey(List.of("id"), "accounts", OnDelete.CASCADE)
                .foreignKey(List.of("account"), "accounts", OnDelete.SET_NULL)
                .foreignKeyTo(List.of("email"), "addresses", List.of("address"), OnDelete.RESTRICT)
                .check("positive", col("n").ge(0))
                .volatileTable();
    }

    private static void same(String name, int kind, Object... args) {
        Map<String, Object> vector = VECTORS.get("request." + name);
        byte[] encoded = Codec.encodeRequest(new Request(kind, args), Long.parseUnsignedLong((String) vector.get("timeout_ms")));
        assertEquals(vector.get("hex"), Describe.hex(encoded), name);
    }

    private static void query(String name, Query query) {
        same("query." + name, Codec.QUERY, query.spec());
    }

    @Test
    void queries() {
        query("table", Query.table("mails").planned());
        query("key", Query.table("mails").key(List.of(7)));
        query("keys", Query.table("mails").keys(List.of(List.of(1, "a"), List.of(2, "b"))));
        query("range", Query.table("mails").range(KeyRange.of(Bound.excluded(List.of(10)), Bound.UNBOUNDED)).limit(50));
        query("index", Query.table("mails").index("mails_user_date", KeyRange.eq(List.of(ONE))).limit(50));
        query("index_ranges", Query.table("mails").indexRanges("mails_user_date", List.of(KeyRange.eq(List.of(1)),
                KeyRange.is(Arrays.asList((Object) null)), KeyRange.all(),
                KeyRange.of(Bound.included(List.of(1, 2)), Bound.excluded(List.of(3))).nulls())));
        query("sample", sampleQuery());
        query("row", Query.row().select("taken", exists(Query.table("t").key(List.of(1)))).select("at", now()));
        query("columns", Query.table("mails").alias("m").planned().columns(List.of("m.subject", "date")));
        query("ancestors", Query.table("pages").ancestors(List.of(List.of(9)), "parent_id"));
        query("descendants", Query.table("pages")
                .descendants(List.of(List.of(1), List.of(2)), "parent_id", "pages_parent")
                .prune(col("deleted_at").isNull())
                .stopAt(col("id").eq(9))
                .maxDepth(5)
                .select("d", depth()));
        query("search", Query.table("mails").search("mails_search", List.of(1), "hello world").matchPrefix().orderBy(rank().desc()));
        query("order", Query.table("t").planned().orderBy(col("a")).orderBy(col("b").desc()).orderBy(col("c").asc().nullsFirst())
                .orderBy(col("d").desc().nullsLast()));
    }

    @Test
    void everyExpression() {
        query("every_expression", Query.table("t").planned()
                .select("value", val("x"))
                .select("column", col("a"))
                .select("qualified", col("t.a"))
                .select("excluded", excluded("a"))
                .select("old", old("a"))
                .select("depth", depth())
                .select("rank", rank())
                .select("not", col("a").not())
                .select("and", all(List.of()))
                .select("or", any(List.of(col("a"), col("b"), col("c"))))
                .select("is_null", col("a").isNull())
                .select("is_not_null", col("a").isNotNull())
                .select("in", col("a").inList(List.of("x", "y")))
                .select("not_in", col("a").notInList(listOf(Query.table("u").planned().columns(List.of("a")))))
                .select("like", col("a").like("a\\%%"))
                .select("not_like", col("a").notLike("_"))
                .select("ilike", col("a").ilike("%A%"))
                .select("neg", col("a").neg())
                .select("case", cases(List.of(branch(col("a").gt(1), "many"), branch(col("a").eq(1), "one")), null))
                .select("when", when(col("a").isNull(), 0, col("a")))
                .select("cast", col("a").cast(Type.decimal(15, 2)))
                .select("try_cast", col("a").tryCast(Type.list(Type.UUID)))
                .select("list", list(col("a"), 1).lt(list(2, 3)))
                .select("count", count())
                .select("count_distinct", count().distinct().filter(col("a").gt(0)))
                .select("scalar", scalar(Query.table("u").key(List.of(col("t.a"))).columns(List.of("b"))))
                .select("exists", exists(Query.table("u").key(List.of(col("t.a")))))
                .select("between", col("a").between(1, 9))
                .select("span", now().sub(minutes(5))));
    }

    @Test
    @SuppressWarnings("unchecked")
    void everyFunctionAndOperator() {
        Query every = Query.row();
        Map<String, Object> tables = (Map<String, Object>) Describe.load().get("tables");
        for (Map.Entry<String, Object> f : ((Map<String, Object>) tables.get("functions")).entrySet()) {
            every = every.select(f.getKey(), call(Func.fromWire(((Long) f.getValue()).intValue()), List.of(col("a"))));
        }
        query("every_function", every);
        every = Query.table("t").planned();
        for (CmpOp op : CmpOp.values()) {
            every = every.select(op.name().toLowerCase(), new Expr(new Ast.Cmp(op, col("a").node(), val(1).node())));
        }
        for (ArithOp op : ArithOp.values()) {
            every = every.select(op.name().toLowerCase(), new Expr(new Ast.Arith(op, col("a").node(), val(2).node())));
        }
        for (AggFunc func : AggFunc.values()) {
            every = every.select(func.name().toLowerCase(), new Expr(new Ast.Agg(func, col("a").node(), null, false)));
        }
        query("every_operator", every);
    }

    @Test
    void spansAndEscapes() {
        assertEquals(new Ast.Lit(1_500_000L), seconds(1.5).node());
        assertEquals(new Ast.Lit(-1L), seconds(-0.0000005).node());
        assertEquals(new Ast.Lit(86_400_000_000L), days(1).node());
        assertEquals("50\\%\\_\\\\", likeEscape("50%_\\"));
        // A path is a list of its steps.
        assertEquals(new Ast.Call(Func.JSON_GET, List.of(col("d").node(), new Ast.Lit("device"))),
                col("d").json(List.of("device")).node());
        // A query is not a value: it is asked for as one through scalar,
        // exists or listOf.
        assertThrows(IllegalArgumentException.class, () -> col("a").eq(Query.table("t").planned()));
        assertThrows(IllegalArgumentException.class, () -> val(col("a")));
    }

    @Test
    void aNumberPastItsFieldsWidthIsRefused() {
        Query walk = Query.table("t").ancestors(List.of(List.of(1)), "parent");
        for (long depth : new long[] {-1, 1L << 32}) {
            assertThrows(IllegalArgumentException.class,
                    () -> Codec.encodeRequest(new Request(Codec.QUERY, walk.maxDepth(depth).spec()), 0));
        }
        Codec.encodeRequest(new Request(Codec.QUERY, walk.maxDepth((1L << 32) - 1).spec()), 0);
        assertThrows(IllegalArgumentException.class, () -> Codec.encodeRequest(
                new Request(Codec.QUERY, Query.table("t").planned().select("x", col("a").cast(Type.decimal(300, 2))).spec()), 0));
        assertThrows(IllegalArgumentException.class, () -> Codec.encodeRequest(
                new Request(Codec.QUERY, Query.table("t").planned().offset(-1).spec()), 0));
        assertThrows(IllegalArgumentException.class, () -> Codec.encodeRequest(
                new Request(Codec.QUERY, Query.table("t").planned().limit(-1).spec()), 0));
        assertThrows(IllegalArgumentException.class, () -> col("a").add(seconds(1e13)));
        assertThrows(IllegalArgumentException.class, () -> col("a").add(days(110_000_000)));
        assertThrows(IllegalArgumentException.class, () -> seconds(Double.NaN));
        for (long bytes : new long[] {-1, 1L << 32}) {
            assertThrows(IllegalArgumentException.class, () -> Codec.encodeRequest(new Request(Codec.DDL,
                    Codec.ADD_COLUMN, "t", new ColumnDef("c", Type.TEXT).keepStart(bytes).spec(), false), 0));
        }
    }

    @Test
    void writes() {
        same("insert.upsert", Codec.INSERT, Insert.into("t")
                .columns(List.of("a", "b"))
                .values(List.of(1, now().add(seconds(5))))
                .values(Arrays.asList(2, null))
                .onConflictUpdate(Query.PRIMARY)
                .update("b", excluded("b"))
                .updateExcluded(List.of("a"))
                .updateWhere(col("b").lt(excluded("b")))
                .returning(List.of("a"))
                .returningExpr("old_b", old("b"))
                .spec());
        same("insert.set", Codec.INSERT,
                Insert.into("users").set("username", "ann").set("age", 30).returning(List.of("id", "created")).spec());
        same("insert.from_query", Codec.INSERT, Insert.into("t").columns(List.of("a"))
                .fromQuery(Query.table("s").planned().columns(List.of("a"))).onConflictDoNothing().spec());
        same("insert.do_nothing_on", Codec.INSERT, Insert.into("t").set("a", 1).onConflictDoNothingOn("t_a").returningAll().spec());
        same("insert.empty", Codec.INSERT, Insert.into("t").spec());
        same("update.rows", Codec.UPDATE, Update.rows(sampleQuery()).set("hits", col("hits").add(1)).returning(List.of("hits"))
                .returningExpr("was", old("hits")).spec());
        same("update.key", Codec.UPDATE, Update.table("auth_codes").key(List.of(new byte[] {1, 2, 3}))
                .filter(col("used_at").isNull()).set("used_at", now()).returning(List.of("m.client_id")).spec());
        same("delete.index", Codec.DELETE, Delete.from("t").index("t_a", KeyRange.eq(List.of(1))).filter(col("b").lt(now()))
                .returning(List.of("a")).spec());
        same("delete.key", Codec.DELETE, Delete.from("access").key(List.of("u", "svc")).returningAll().spec());
    }

    @Test
    void aBuilderIsNotChangedByWhatIsBuiltFromIt() {
        Query base = Query.table("t").planned().filter(col("a").eq(1));
        Query narrowed = base.filter(col("b").eq(2)).limit(1);
        assertNull(base.spec().limit());
        assertInstanceOf(Ast.Cmp.class, base.spec().filter());
        assertInstanceOf(Ast.And.class, narrowed.spec().filter());
        Insert insert = Insert.into("t").set("a", 1);
        insert.set("b", 2);
        assertEquals(List.of("a"), insert.spec().columns());
    }

    @Test
    void literalsAreEqualWhenTheyAreTheSameOnTheWire() {
        // An Integer and a Long of one number are one INT: a definition read
        // back from the server, whose numbers are Longs, equals the one sent.
        assertEquals(new Ast.Lit(0), new Ast.Lit(0L));
        assertEquals(new Ast.Lit(0).hashCode(), new Ast.Lit(0L).hashCode());
        assertEquals(new Ast.Lit(List.of(1, List.of((short) 2))), new Ast.Lit(List.of(1L, List.of(BigInteger.TWO))));
        assertEquals(new Ast.Lit(new byte[] {1, 2}), new Ast.Lit(new byte[] {1, 2}));
        assertNotEquals(new Ast.Lit(1), new Ast.Lit(1.0));
        assertNotEquals(new Ast.Lit(1), new Ast.Lit("1"));
        assertEquals(new TableDef("t").column(new ColumnDef("a", Type.INT).defaultValue(5)),
                new TableDef("t").column(new ColumnDef("a", Type.INT).defaultValue(5L)));
    }

    @Test
    void schema() {
        same("ddl.create_table", Codec.DDL, Codec.CREATE_TABLE, sampleTable().spec(), true);
        same("ddl.create_table.small", Codec.DDL, Codec.CREATE_TABLE,
                new TableDef("t").column(new ColumnDef("a", Type.INT)).primaryKey(List.of("a")).spec(), false);
        same("ddl.add_column", Codec.DDL, Codec.ADD_COLUMN, "t", new ColumnDef("c", Type.JSON).nullable().spec(), true);
        same("ddl.create_index", Codec.DDL, Codec.CREATE_INDEX, "t", new IndexDef("i").on(List.of("a")).spec(), false);
        same("ddl.create_index.summary", Codec.DDL, Codec.CREATE_INDEX, "orders", Summaries.ordersByTag().spec(), true);
        same("ddl.add_column.keep_start", Codec.DDL, Codec.ADD_COLUMN, "t",
                new ColumnDef("body", Type.TEXT).nullable().keepStart(200).spec(), false);
    }
}
