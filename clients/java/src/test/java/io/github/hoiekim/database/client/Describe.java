package io.github.hoiekim.database.client;

import io.github.hoiekim.database.client.Ast.Access;
import io.github.hoiekim.database.client.Ast.Assign;
import io.github.hoiekim.database.client.Ast.BoundSpec;
import io.github.hoiekim.database.client.Ast.Branch;
import io.github.hoiekim.database.client.Ast.ColumnSpec;
import io.github.hoiekim.database.client.Ast.DeleteSpec;
import io.github.hoiekim.database.client.Ast.ExprNode;
import io.github.hoiekim.database.client.Ast.IndexSpec;
import io.github.hoiekim.database.client.Ast.InsertSpec;
import io.github.hoiekim.database.client.Ast.KeyRangeSpec;
import io.github.hoiekim.database.client.Ast.OnConflictSpec;
import io.github.hoiekim.database.client.Ast.QuerySpec;
import io.github.hoiekim.database.client.Ast.Select;
import io.github.hoiekim.database.client.Ast.TableSpec;
import io.github.hoiekim.database.client.Ast.UpdateSpec;
import java.io.IOException;
import java.math.BigDecimal;
import java.math.BigInteger;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Instant;
import java.time.LocalDate;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HexFormat;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.UUID;
import java.util.function.Function;

/**
 * Between the golden vectors' JSON descriptions and this client's objects.
 *
 * <p>{@code protocol/fixtures/vectors.json} describes each message in JSON
 * (the form {@code protocol/tests/vectors.rs} writes). {@code *From} builds
 * this client's object from a description, to be encoded and compared with
 * the vector's bytes; {@code *To} describes an object this client decoded,
 * to be compared with the vector's description.
 */
@SuppressWarnings("unchecked")
final class Describe {
    private Describe() {}

    static final Path FIXTURES = Path.of("..", "..", "protocol", "fixtures", "vectors.json");

    static Map<String, Object> load() {
        try {
            return (Map<String, Object>) TestJson.parse(Files.readString(FIXTURES, StandardCharsets.UTF_8));
        } catch (IOException e) {
            throw new IllegalStateException("cannot read " + FIXTURES.toAbsolutePath(), e);
        }
    }

    static List<Map<String, Object>> vectors() {
        return (List<Map<String, Object>>) load().get("vectors");
    }

    static byte[] hex(String text) {
        return HexFormat.of().parseHex(text);
    }

    static String hex(byte[] bytes) {
        return HexFormat.of().formatHex(bytes);
    }

    static Map<String, Object> map(Object... pairs) {
        Map<String, Object> out = new LinkedHashMap<>();
        for (int i = 0; i < pairs.length; i += 2) {
            out.put((String) pairs[i], pairs[i + 1]);
        }
        return out;
    }

    private static Map<String, Object> m(Object o) {
        return (Map<String, Object>) o;
    }

    private static List<Object> l(Object o) {
        return (List<Object>) o;
    }

    private static <T> List<T> each(Object items, Function<Object, T> f) {
        List<T> out = new ArrayList<>();
        for (Object item : l(items)) {
            out.add(f.apply(item));
        }
        return out;
    }

    private static <T> List<Object> eachTo(List<T> items, Function<T, Object> f) {
        List<Object> out = new ArrayList<>();
        for (T item : items) {
            out.add(f.apply(item));
        }
        return out;
    }

    private static String lower(Enum<?> e) {
        return e.name().toLowerCase(Locale.ROOT);
    }

    private static <E extends Enum<E>> E upper(Class<E> kind, Object name) {
        return Enum.valueOf(kind, ((String) name).toUpperCase(Locale.ROOT));
    }

    static double floatFrom(String bits) {
        return ByteBuffer.wrap(hex(bits)).getDouble();
    }

    static String floatTo(double number) {
        return hex(ByteBuffer.allocate(8).putDouble(number).array());
    }

    // ----------------------------------------------------------------- values

    static Object valueFrom(Object o) {
        Map<String, Object> d = m(o);
        switch ((String) d.get("kind")) {
            case "null":
                return null;
            case "bool":
            case "text":
                return d.get("value");
            case "int":
                return Long.parseLong((String) d.get("value"));
            case "float":
                return floatFrom((String) d.get("bits"));
            case "decimal":
                return new BigDecimal(new BigInteger((String) d.get("mantissa")), ((Long) d.get("scale")).intValue());
            case "bytes":
                return hex((String) d.get("hex"));
            case "uuid": {
                ByteBuffer b = ByteBuffer.wrap(hex((String) d.get("hex")));
                return new UUID(b.getLong(), b.getLong());
            }
            case "timestamp":
                return Codec.instant(Long.parseLong((String) d.get("micros")));
            case "date":
                return LocalDate.ofEpochDay((Long) d.get("days"));
            case "json":
                return Json.parse((String) d.get("text"));
            case "list":
                return each(d.get("items"), Describe::valueFrom);
            default:
                throw new IllegalArgumentException("a value of kind " + d.get("kind"));
        }
    }

    /** Describes a value decoded exactly. */
    static Object valueTo(Object v) {
        if (v == null) {
            return map("kind", "null");
        }
        if (v instanceof Boolean b) {
            return map("kind", "bool", "value", b);
        }
        if (v instanceof Long n) {
            return map("kind", "int", "value", n.toString());
        }
        if (v instanceof Double f) {
            return map("kind", "float", "bits", floatTo(f));
        }
        if (v instanceof BigDecimal d) {
            BigDecimal exact = Codec.decimalParts(d);
            return map("kind", "decimal", "mantissa", exact.unscaledValue().toString(), "scale", (long) exact.scale());
        }
        if (v instanceof String s) {
            return map("kind", "text", "value", s);
        }
        if (v instanceof byte[] b) {
            return map("kind", "bytes", "hex", hex(b));
        }
        if (v instanceof UUID u) {
            return map("kind", "uuid", "hex", u.toString().replace("-", ""));
        }
        if (v instanceof Instant i) {
            return map("kind", "timestamp", "micros", Long.toString(Codec.micros(i)));
        }
        if (v instanceof LocalDate day) {
            return map("kind", "date", "days", day.toEpochDay());
        }
        if (v instanceof Json j) {
            return map("kind", "json", "text", j.text());
        }
        if (v instanceof List<?> items) {
            return map("kind", "list", "items", eachTo((List<Object>) items, Describe::valueTo));
        }
        throw new IllegalArgumentException("not a value read exactly: " + v);
    }

    private static final List<String> TYPE_KINDS = Arrays.asList(null, "bool", "int", "float", null, "text", "bytes",
            "uuid", "timestamp", "date", "json");

    static Type typeFrom(Object o) {
        Map<String, Object> d = m(o);
        String kind = (String) d.get("kind");
        if (kind.equals("list")) {
            return Type.list(typeFrom(d.get("of")));
        }
        if (kind.equals("decimal")) {
            return d.get("precision") == null
                    ? Type.DECIMAL
                    : Type.decimal(((Long) d.get("precision")).intValue(), ((Long) d.get("scale")).intValue());
        }
        return Type.plain(TYPE_KINDS.indexOf(kind));
    }

    static Object typeTo(Type t) {
        if (t.tag() == 11) {
            return map("kind", "list", "of", typeTo(t.of()));
        }
        if (t.tag() == 4) {
            return map("kind", "decimal", "precision", null, "scale", null);
        }
        if (t.tag() == 12) {
            return map("kind", "decimal", "precision", (long) t.precision(), "scale", (long) t.scale());
        }
        return map("kind", TYPE_KINDS.get(t.tag()));
    }

    // ------------------------------------------------------------ expressions

    static ExprNode optExprFrom(Object d) {
        return d == null ? null : exprFrom(d);
    }

    static Object optExprTo(ExprNode e) {
        return e == null ? null : exprTo(e);
    }

    static List<ExprNode> exprsFrom(Object items) {
        return each(items, Describe::exprFrom);
    }

    static List<Object> exprsTo(List<ExprNode> items) {
        return eachTo(items, Describe::exprTo);
    }

    static ExprNode exprFrom(Object o) {
        Map<String, Object> d = m(o);
        switch ((String) d.get("kind")) {
            case "value":
                return new Ast.Lit(valueFrom(d.get("value")));
            case "column":
                return new Ast.Column((String) d.get("table"), (String) d.get("name"));
            case "excluded":
                return new Ast.Excluded((String) d.get("name"));
            case "old":
                return new Ast.Old((String) d.get("name"));
            case "depth":
                return new Ast.Depth();
            case "rank":
                return new Ast.Rank();
            case "not":
                return new Ast.Not(exprFrom(d.get("expr")));
            case "and":
                return new Ast.And(exprsFrom(d.get("parts")));
            case "or":
                return new Ast.Or(exprsFrom(d.get("parts")));
            case "cmp":
                return new Ast.Cmp(upper(CmpOp.class, d.get("op")), exprFrom(d.get("left")), exprFrom(d.get("right")));
            case "is_null":
                return new Ast.IsNull(exprFrom(d.get("expr")), (Boolean) d.get("negated"));
            case "in":
                return new Ast.In(exprFrom(d.get("expr")), exprFrom(d.get("list")), (Boolean) d.get("negated"));
            case "like":
                return new Ast.Like(exprFrom(d.get("expr")), exprFrom(d.get("pattern")), (Boolean) d.get("case_insensitive"),
                        (Boolean) d.get("negated"));
            case "arith":
                return new Ast.Arith(upper(ArithOp.class, d.get("op")), exprFrom(d.get("left")), exprFrom(d.get("right")));
            case "neg":
                return new Ast.Neg(exprFrom(d.get("expr")));
            case "call":
                return new Ast.Call(upper(Func.class, d.get("func")), exprsFrom(d.get("args")));
            case "case":
                return new Ast.Case(each(d.get("branches"), b -> new Branch(exprFrom(m(b).get("when")), exprFrom(m(b).get("then")))),
                        optExprFrom(d.get("otherwise")));
            case "cast":
                return new Ast.Cast(exprFrom(d.get("expr")), typeFrom(d.get("to")), (Boolean) d.get("lenient"));
            case "list":
                return new Ast.ListOf(exprsFrom(d.get("items")));
            case "agg":
                return new Ast.Agg(upper(AggFunc.class, d.get("func")), optExprFrom(d.get("arg")), optExprFrom(d.get("filter")),
                        (Boolean) d.get("distinct"));
            case "subquery":
                return new Ast.Subquery(queryFrom(d.get("query")), upper(SubqueryKind.class, d.get("subquery")));
            default:
                throw new IllegalArgumentException("an expression of kind " + d.get("kind"));
        }
    }

    static Object exprTo(ExprNode e) {
        if (e instanceof Ast.Lit x) {
            return map("kind", "value", "value", valueTo(x.value()));
        }
        if (e instanceof Ast.Column x) {
            return map("kind", "column", "table", x.table(), "name", x.name());
        }
        if (e instanceof Ast.Excluded x) {
            return map("kind", "excluded", "name", x.name());
        }
        if (e instanceof Ast.Old x) {
            return map("kind", "old", "name", x.name());
        }
        if (e instanceof Ast.Depth) {
            return map("kind", "depth");
        }
        if (e instanceof Ast.Rank) {
            return map("kind", "rank");
        }
        if (e instanceof Ast.Not x) {
            return map("kind", "not", "expr", exprTo(x.expr()));
        }
        if (e instanceof Ast.And x) {
            return map("kind", "and", "parts", exprsTo(x.parts()));
        }
        if (e instanceof Ast.Or x) {
            return map("kind", "or", "parts", exprsTo(x.parts()));
        }
        if (e instanceof Ast.Cmp x) {
            return map("kind", "cmp", "op", lower(x.op()), "left", exprTo(x.left()), "right", exprTo(x.right()));
        }
        if (e instanceof Ast.IsNull x) {
            return map("kind", "is_null", "expr", exprTo(x.expr()), "negated", x.negated());
        }
        if (e instanceof Ast.In x) {
            return map("kind", "in", "expr", exprTo(x.expr()), "list", exprTo(x.list()), "negated", x.negated());
        }
        if (e instanceof Ast.Like x) {
            return map("kind", "like", "expr", exprTo(x.expr()), "pattern", exprTo(x.pattern()), "case_insensitive",
                    x.caseInsensitive(), "negated", x.negated());
        }
        if (e instanceof Ast.Arith x) {
            return map("kind", "arith", "op", lower(x.op()), "left", exprTo(x.left()), "right", exprTo(x.right()));
        }
        if (e instanceof Ast.Neg x) {
            return map("kind", "neg", "expr", exprTo(x.expr()));
        }
        if (e instanceof Ast.Call x) {
            return map("kind", "call", "func", lower(x.func()), "args", exprsTo(x.args()));
        }
        if (e instanceof Ast.Case x) {
            return map("kind", "case", "branches",
                    eachTo(x.branches(), b -> map("when", exprTo(b.when()), "then", exprTo(b.then()))), "otherwise",
                    optExprTo(x.otherwise()));
        }
        if (e instanceof Ast.Cast x) {
            return map("kind", "cast", "expr", exprTo(x.expr()), "to", typeTo(x.to()), "lenient", x.lenient());
        }
        if (e instanceof Ast.ListOf x) {
            return map("kind", "list", "items", exprsTo(x.items()));
        }
        if (e instanceof Ast.Agg x) {
            return map("kind", "agg", "func", lower(x.func()), "arg", optExprTo(x.arg()), "filter", optExprTo(x.filter()),
                    "distinct", x.distinct());
        }
        Ast.Subquery x = (Ast.Subquery) e;
        return map("kind", "subquery", "subquery", lower(x.kind()), "query", queryTo(x.query()));
    }

    // ---------------------------------------------------------------- queries

    private static final List<String> BOUNDS = List.of("unbounded", "included", "excluded");

    static Select selectFrom(Object o) {
        return new Select((String) m(o).get("name"), exprFrom(m(o).get("expr")));
    }

    static Object selectTo(Select s) {
        return map("name", s.name(), "expr", exprTo(s.expr()));
    }

    static BoundSpec boundFrom(Object o) {
        Map<String, Object> d = m(o);
        return new BoundSpec(BoundSpec.Kind.values()[BOUNDS.indexOf(d.get("kind"))],
                exprsFrom(d.getOrDefault("values", List.of())));
    }

    static Object boundTo(BoundSpec b) {
        if (b.kind() == BoundSpec.Kind.UNBOUNDED) {
            return map("kind", "unbounded");
        }
        return map("kind", BOUNDS.get(b.kind().ordinal()), "values", exprsTo(b.values()));
    }

    static List<KeyRangeSpec> rangesFrom(Object items) {
        return each(items, r -> new KeyRangeSpec(boundFrom(m(r).get("lower")), boundFrom(m(r).get("upper")),
                (Boolean) m(r).get("nulls")));
    }

    static List<Object> rangesTo(List<KeyRangeSpec> items) {
        return eachTo(items, r -> map("lower", boundTo(r.lower()), "upper", boundTo(r.upper()), "nulls", r.nulls()));
    }

    static Access accessFrom(Object o) {
        Map<String, Object> d = m(o);
        switch ((String) d.get("kind")) {
            case "primary":
                return new Ast.Primary(rangesFrom(d.get("ranges")), (Boolean) d.get("reverse"));
            case "index":
                return new Ast.Index((String) d.get("index"), rangesFrom(d.get("ranges")), (Boolean) d.get("reverse"));
            case "walk":
                return new Ast.Walk(each(d.get("start"), Describe::exprsFrom), (String) d.get("parent"),
                        upper(Direction.class, d.get("direction")), (String) d.get("index"), optExprFrom(d.get("prune")),
                        optExprFrom(d.get("stop")), (Long) d.get("max_depth"));
            case "search":
                return new Ast.Search((String) d.get("index"), exprsFrom(d.get("prefix")), exprFrom(d.get("query")),
                        (Boolean) d.get("match_prefix"));
            default:
                throw new IllegalArgumentException("access of kind " + d.get("kind"));
        }
    }

    static Object accessTo(Access a) {
        if (a instanceof Ast.Primary p) {
            return map("kind", "primary", "ranges", rangesTo(p.ranges()), "reverse", p.reverse());
        }
        if (a instanceof Ast.Index i) {
            return map("kind", "index", "index", i.index(), "ranges", rangesTo(i.ranges()), "reverse", i.reverse());
        }
        if (a instanceof Ast.Walk w) {
            return map("kind", "walk", "start", eachTo(w.start(), Describe::exprsTo), "parent", w.parent(), "direction",
                    lower(w.direction()), "index", w.index(), "prune", optExprTo(w.prune()), "stop", optExprTo(w.stop()),
                    "max_depth", w.maxDepth());
        }
        Ast.Search s = (Ast.Search) a;
        return map("kind", "search", "index", s.index(), "prefix", exprsTo(s.prefix()), "query", exprTo(s.query()),
                "match_prefix", s.matchPrefix());
    }

    static QuerySpec queryFrom(Object o) {
        Map<String, Object> d = m(o);
        return new QuerySpec((String) d.get("table"), (String) d.get("alias"), accessFrom(d.get("access")),
                each(d.get("joins"), j -> new Ast.JoinSpec(upper(JoinKind.class, m(j).get("kind")), queryFrom(m(j).get("query")))),
                d.get("unnest") == null ? null : selectFrom(d.get("unnest")), optExprFrom(d.get("filter")),
                exprsFrom(d.get("group_by")), optExprFrom(d.get("having")),
                each(d.get("order_by"), x -> new Ast.OrderSpec(exprFrom(m(x).get("expr")), (Boolean) m(x).get("desc"),
                        (Boolean) m(x).get("nulls_last"))),
                Long.parseLong((String) d.get("offset")), d.get("limit") == null ? null : Long.parseLong((String) d.get("limit")),
                each(d.get("select"), Describe::selectFrom), (Boolean) d.get("distinct"), (Boolean) d.get("with_total"));
    }

    static Object queryTo(QuerySpec q) {
        return map("table", q.table(), "alias", q.alias(), "access", accessTo(q.access()), "joins",
                eachTo(q.joins(), j -> map("kind", lower(j.kind()), "query", queryTo(j.query()))), "unnest",
                q.unnest() == null ? null : selectTo(q.unnest()), "filter", optExprTo(q.filter()), "group_by",
                exprsTo(q.groupBy()), "having", optExprTo(q.having()), "order_by",
                eachTo(q.orderBy(), x -> map("expr", exprTo(x.expr()), "desc", x.desc(), "nulls_last", x.nullsLast())),
                "offset", Long.toString(q.offset()), "limit", q.limit() == null ? null : q.limit().toString(), "select",
                eachTo(q.select(), Describe::selectTo), "distinct", q.distinct(), "with_total", q.withTotal());
    }

    static List<Assign> assignsFrom(Object items) {
        return each(items, a -> new Assign((String) m(a).get("column"), exprFrom(m(a).get("value"))));
    }

    private static final List<String> CONFLICTS = List.of("error", "do_nothing", "do_update");

    static InsertSpec insertFrom(Object o) {
        Map<String, Object> d = m(o);
        Map<String, Object> source = m(d.get("source"));
        Map<String, Object> conflict = m(d.get("on_conflict"));
        boolean values = source.get("kind").equals("values");
        OnConflictSpec onConflict = new OnConflictSpec(
                OnConflictSpec.Kind.values()[CONFLICTS.indexOf(conflict.get("kind"))], (String) conflict.get("target"),
                assignsFrom(conflict.getOrDefault("set", List.of())), optExprFrom(conflict.get("filter")));
        return new InsertSpec((String) d.get("table"), each(d.get("columns"), c -> (String) c),
                values ? each(source.get("rows"), Describe::exprsFrom) : List.of(),
                values ? null : queryFrom(source.get("query")), onConflict, each(d.get("returning"), Describe::selectFrom));
    }

    static UpdateSpec updateFrom(Object o) {
        Map<String, Object> d = m(o);
        return new UpdateSpec(queryFrom(d.get("rows")), assignsFrom(d.get("set")), each(d.get("returning"), Describe::selectFrom));
    }

    static DeleteSpec deleteFrom(Object o) {
        Map<String, Object> d = m(o);
        return new DeleteSpec(queryFrom(d.get("rows")), each(d.get("returning"), Describe::selectFrom));
    }

    // ----------------------------------------------------------------- schema

    static ColumnSpec columnFrom(Object o) {
        Map<String, Object> d = m(o);
        return new ColumnSpec((String) d.get("name"), typeFrom(d.get("type")), (Boolean) d.get("nullable"),
                optExprFrom(d.get("default")), (Boolean) d.get("auto_increment"), (Long) d.get("keep_start"));
    }

    static Object columnTo(ColumnSpec c) {
        return map("name", c.name(), "type", typeTo(c.type()), "nullable", c.nullable(), "default",
                optExprTo(c.defaultValue()), "auto_increment", c.autoIncrement(), "keep_start", c.keepStart());
    }

    static IndexSpec indexFrom(Object o) {
        Map<String, Object> d = m(o);
        Map<String, Object> kind = m(d.get("index"));
        boolean fullText = kind.get("kind").equals("full_text");
        boolean summary = kind.get("kind").equals("summary");
        return new IndexSpec((String) d.get("name"),
                each(d.get("keys"), k -> new Ast.IndexKey(exprFrom(m(k).get("expr")), (Boolean) m(k).get("desc"), (Boolean) m(k).get("each"))),
                (Boolean) d.get("unique"), optExprFrom(d.get("filter")),
                fullText ? upper(TextConfig.class, kind.get("config")) : null,
                fullText ? each(kind.get("fields"), f -> new Ast.TextField(exprFrom(m(f).get("expr")), floatFrom((String) m(f).get("weight_bits")))) : List.of(),
                summary ? new Ast.Summary(each(kind.get("names"), n -> (String) n),
                        each(kind.get("totals"), t -> new Ast.Total((String) m(t).get("name"), exprFrom(m(t).get("expr"))))) : null);
    }

    static Object indexTo(IndexSpec i) {
        Object kind = i.summary() != null
                ? map("kind", "summary", "names", new ArrayList<Object>(i.summary().names()), "totals",
                        eachTo(i.summary().totals(), t -> map("name", t.name(), "expr", exprTo(t.expr()))))
                : i.textConfig() == null
                ? map("kind", "ordered")
                : map("kind", "full_text", "config", lower(i.textConfig()), "fields",
                        eachTo(i.textFields(), f -> map("expr", exprTo(f.expr()), "weight_bits", floatTo(f.weight()))));
        return map("name", i.name(), "keys",
                eachTo(i.keys(), k -> map("expr", exprTo(k.expr()), "desc", k.desc(), "each", k.each())), "unique",
                i.unique(), "filter", optExprTo(i.filter()), "index", kind);
    }

    static TableSpec tableFrom(Object o) {
        Map<String, Object> d = m(o);
        return new TableSpec((String) d.get("name"), each(d.get("columns"), Describe::columnFrom),
                each(d.get("primary_key"), c -> (String) c), each(d.get("indexes"), Describe::indexFrom),
                each(d.get("foreign_keys"), f -> new Ast.ForeignKey((String) m(f).get("name"), each(m(f).get("columns"), c -> (String) c),
                        (String) m(f).get("ref_table"), each(m(f).get("ref_columns"), c -> (String) c),
                        upper(OnDelete.class, m(f).get("on_delete")))),
                each(d.get("checks"), c -> new Ast.Check((String) m(c).get("name"), exprFrom(m(c).get("expr")))),
                (Boolean) d.get("volatile"));
    }

    static Object tableTo(TableSpec t) {
        return map("name", t.name(), "columns", eachTo(t.columns(), Describe::columnTo), "primary_key",
                new ArrayList<Object>(t.primaryKey()), "indexes", eachTo(t.indexes(), Describe::indexTo), "foreign_keys",
                eachTo(t.foreignKeys(), f -> map("name", f.name(), "columns", new ArrayList<Object>(f.columns()), "ref_table",
                        f.refTable(), "ref_columns", new ArrayList<Object>(f.refColumns()), "on_delete", lower(f.onDelete()))),
                "checks", eachTo(t.checks(), c -> map("name", c.name(), "expr", exprTo(c.expr()))), "volatile", t.isVolatile());
    }

    // --------------------------------------------------------------- messages

    static Request requestFrom(Object o) {
        Map<String, Object> d = m(o);
        switch ((String) d.get("kind")) {
            case "hello":
                return new Request(Codec.HELLO, d.get("version"), d.get("database"), d.get("password"), d.get("client"));
            case "ping":
                return new Request(Codec.PING);
            case "begin":
                return new Request(Codec.BEGIN, upper(TxnKind.class, d.get("txn")), Long.parseLong((String) d.get("lock_wait_ms")));
            case "commit":
                return new Request(Codec.COMMIT);
            case "rollback":
                return new Request(Codec.ROLLBACK);
            case "savepoint":
                return new Request(Codec.SAVEPOINT, d.get("name"));
            case "rollback_to":
                return new Request(Codec.ROLLBACK_TO, d.get("name"));
            case "release":
                return new Request(Codec.RELEASE, d.get("name"));
            case "query":
                return new Request(Codec.QUERY, queryFrom(d.get("query")));
            case "insert":
                return new Request(Codec.INSERT, insertFrom(d.get("insert")));
            case "update":
                return new Request(Codec.UPDATE, updateFrom(d.get("update")));
            case "delete":
                return new Request(Codec.DELETE, deleteFrom(d.get("delete")));
            case "describe":
                return new Request(Codec.DESCRIBE);
            case "lock":
                return new Request(Codec.LOCK, d.get("name"), Long.parseLong((String) d.get("wait_ms")));
            case "unlock":
                return new Request(Codec.UNLOCK, d.get("name"));
            case "now":
                return new Request(Codec.NOW);
            case "ddl":
                return new Request(Codec.DDL, ddlFrom(m(d.get("ddl"))));
            case "admin":
                return new Request(Codec.ADMIN, adminFrom(m(d.get("admin"))));
            case "batch": {
                List<Batch.Item> items = new ArrayList<>();
                for (Object item : (List<?>) d.get("items")) {
                    Map<String, Object> i = m(item);
                    items.add(new Batch.Item(requestFrom(i.get("statement")), i.get("expect") == null ? null : Long.parseLong((String) i.get("expect"))));
                }
                return new Request(Codec.BATCH, items);
            }
            case "moment":
                return new Request(Codec.SHARD, Codec.SHARD_MOMENT, requestFrom(d.get("request")));
            default:
                throw new IllegalArgumentException("a request of kind " + d.get("kind"));
        }
    }

    private static Object[] ddlFrom(Map<String, Object> d) {
        switch ((String) d.get("kind")) {
            case "create_table":
                return new Object[] {Codec.CREATE_TABLE, tableFrom(d.get("def")), d.get("if_not_exists")};
            case "drop_table":
                return new Object[] {Codec.DROP_TABLE, d.get("name"), d.get("if_exists")};
            case "add_column":
                return new Object[] {Codec.ADD_COLUMN, d.get("table"), columnFrom(d.get("column")), d.get("if_not_exists")};
            case "drop_column":
                return new Object[] {Codec.DROP_COLUMN, d.get("table"), d.get("column"), d.get("if_exists")};
            case "create_index":
                return new Object[] {Codec.CREATE_INDEX, d.get("table"), indexFrom(d.get("index")), d.get("if_not_exists")};
            case "drop_index":
                return new Object[] {Codec.DROP_INDEX, d.get("table"), d.get("index"), d.get("if_exists")};
            default:
                throw new IllegalArgumentException("a schema change of kind " + d.get("kind"));
        }
    }

    private static Object[] adminFrom(Map<String, Object> d) {
        switch ((String) d.get("kind")) {
            case "create_database":
                return new Object[] {Codec.CREATE_DATABASE, d.get("name"), d.get("password"), d.get("if_not_exists")};
            case "drop_database":
                return new Object[] {Codec.DROP_DATABASE, d.get("name"), d.get("if_exists")};
            case "set_password":
                return new Object[] {Codec.SET_PASSWORD, d.get("name"), d.get("password")};
            case "dump":
                return new Object[] {Codec.DUMP, each(d.get("databases"), x -> (String) x)};
            case "restore_begin":
                return new Object[] {Codec.RESTORE_BEGIN, d.get("replace")};
            case "restore_chunk":
                return new Object[] {Codec.RESTORE_CHUNK, hex((String) d.get("hex"))};
            case "list_databases":
                return new Object[] {Codec.LIST_DATABASES};
            case "checkpoint":
                return new Object[] {Codec.CHECKPOINT};
            case "check":
                return new Object[] {Codec.CHECK};
            case "stats":
                return new Object[] {Codec.STATS};
            case "restore_end":
                return new Object[] {Codec.RESTORE_END};
            default:
                throw new IllegalArgumentException("an admin request of kind " + d.get("kind"));
        }
    }

    /** Describes a response decoded exactly. */
    static Object responseTo(Response r, Map<Long, String> errorNames) {
        Object v = r.value;
        switch (r.kind) {
            case Codec.R_OK:
                return map("kind", "ok");
            case Codec.R_HELLO: {
                Object[] hello = (Object[]) v;
                return map("kind", "hello", "version", hello[0], "server", hello[1]);
            }
            case Codec.R_ROWS: {
                Response.RowSet rows = (Response.RowSet) v;
                return map("kind", "rows", "more", r.more, "columns", new ArrayList<Object>(rows.columns), "affected",
                        Long.toString(rows.affected), "total", rows.total == null ? null : rows.total.toString(), "rows",
                        eachTo(rows.rows, row -> eachTo(row, Describe::valueTo)));
            }
            case Codec.R_TABLES:
                return map("kind", "tables", "tables", eachTo((List<TableSpec>) v, Describe::tableTo));
            case Codec.R_FLAG:
                return map("kind", "flag", "value", v);
            case Codec.R_TIME:
                return map("kind", "time", "micros", v.toString());
            case Codec.R_NAMES:
                return map("kind", "names", "names", new ArrayList<Object>((List<String>) v));
            case Codec.R_TEXT:
                return map("kind", "text", "text", v);
            case Codec.R_CHUNK:
                return map("kind", "chunk", "hex", hex((byte[]) v));
            default: {
                DbException e = (DbException) v;
                long code = e.code().wire();
                return map("kind", "error", "code", code, "code_name", errorNames.get(code), "message", e.message(),
                        "constraint", e.constraint(), "table", e.table());
            }
        }
    }
}
