package io.github.hoiekim.database.client;

import io.github.hoiekim.database.client.Ast.ExprNode;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Objects;

/**
 * An expression: what a filter tests, what an update assigns, what a query
 * returns. NULL behaves as in SQL.
 *
 * <p>The static methods here are the free functions of the Rust client's
 * vocabulary, meant to be imported with
 * {@code import static io.github.hoiekim.database.client.Expr.*}:
 * {@code col("date").gt(val(day))}, {@code count()}, {@code now()}. Where a
 * method takes {@code Object}, an {@code Expr} is used as it is and
 * anything else as a constant: {@code col("n").add(1)}.
 *
 * <p>An expression is immutable: a method returns a new one.
 */
public final class Expr {
    private final ExprNode node;

    /** An expression made of its plain data. */
    public Expr(ExprNode node) {
        this.node = Objects.requireNonNull(node);
    }

    /** The plain data the wire carries. */
    public ExprNode node() {
        return node;
    }

    @Override
    public boolean equals(Object other) {
        return other instanceof Expr e && e.node.equals(node);
    }

    @Override
    public int hashCode() {
        return node.hashCode();
    }

    @Override
    public String toString() {
        return "Expr(" + node + ")";
    }

    // ------------------------------------------------------------ conversions

    /**
     * The expression a value stands for: an {@code Expr} or an
     * {@link ExprNode} as it is, anything else as a constant.
     */
    static ExprNode node(Object value) {
        if (value instanceof Expr e) {
            return e.node;
        }
        if (value instanceof ExprNode n) {
            return n;
        }
        if (value instanceof Query || value instanceof Order || value instanceof KeyRange || value instanceof Insert
                || value instanceof Update || value instanceof Delete) {
            throw new IllegalArgumentException("a " + value.getClass().getSimpleName()
                    + " is not a value; wrap a query in scalar(), exists() or listOf()");
        }
        return new Ast.Lit(value);
    }

    static List<ExprNode> nodes(List<?> values) {
        List<ExprNode> out = new ArrayList<>(values.size());
        for (Object v : values) {
            out.add(node(v));
        }
        return out;
    }

    // ------------------------------------------------------------ comparisons

    private Expr cmp(CmpOp op, Object other) {
        return new Expr(new Ast.Cmp(op, node, node(other)));
    }

    public Expr eq(Object other) {
        return cmp(CmpOp.EQ, other);
    }

    public Expr ne(Object other) {
        return cmp(CmpOp.NE, other);
    }

    public Expr lt(Object other) {
        return cmp(CmpOp.LT, other);
    }

    public Expr le(Object other) {
        return cmp(CmpOp.LE, other);
    }

    public Expr gt(Object other) {
        return cmp(CmpOp.GT, other);
    }

    public Expr ge(Object other) {
        return cmp(CmpOp.GE, other);
    }

    /** Not equal, counting NULL as a value. Never NULL. */
    public Expr isDistinctFrom(Object other) {
        return cmp(CmpOp.IS_DISTINCT_FROM, other);
    }

    /** Equal, counting NULL as a value. Never NULL. */
    public Expr isNotDistinctFrom(Object other) {
        return cmp(CmpOp.IS_NOT_DISTINCT_FROM, other);
    }

    public Expr isNull() {
        return new Expr(new Ast.IsNull(node, false));
    }

    public Expr isNotNull() {
        return new Expr(new Ast.IsNull(node, true));
    }

    /** True unless the value is true: NULL counts as false. */
    public Expr isNotTrue() {
        return isDistinctFrom(true);
    }

    /** Both this and the other. Called on an {@code and}, adds a part to it. */
    public Expr and(Object other) {
        List<ExprNode> parts = new ArrayList<>();
        if (node instanceof Ast.And a) {
            parts.addAll(a.parts());
        } else {
            parts.add(node);
        }
        parts.add(node(other));
        return new Expr(new Ast.And(parts));
    }

    /** Either this or the other. Called on an {@code or}, adds a part to it. */
    public Expr or(Object other) {
        List<ExprNode> parts = new ArrayList<>();
        if (node instanceof Ast.Or o) {
            parts.addAll(o.parts());
        } else {
            parts.add(node);
        }
        parts.add(node(other));
        return new Expr(new Ast.Or(parts));
    }

    public Expr not() {
        return new Expr(new Ast.Not(node));
    }

    /** {@code low <= this AND this <= high}. */
    public Expr between(Object low, Object high) {
        return new Expr(new Ast.And(List.of(ge(low).node, le(high).node)));
    }

    /**
     * Whether the value equals an item of the list: a Java {@code List}, a
     * list column, or {@code listOf(query)}.
     */
    public Expr inList(Object items) {
        return new Expr(new Ast.In(node, node(items), false));
    }

    public Expr notInList(Object items) {
        return new Expr(new Ast.In(node, node(items), true));
    }

    /**
     * SQL {@code LIKE}: {@code %} matches any run of characters, {@code _}
     * any one, and a backslash makes the next character literal.
     */
    public Expr like(Object pattern) {
        return new Expr(new Ast.Like(node, node(pattern), false, false));
    }

    public Expr notLike(Object pattern) {
        return new Expr(new Ast.Like(node, node(pattern), false, true));
    }

    /** {@code LIKE} without regard to case. */
    public Expr ilike(Object pattern) {
        return new Expr(new Ast.Like(node, node(pattern), true, false));
    }

    // ------------------------------------------------------------- arithmetic

    private Expr arith(ArithOp op, Object other) {
        return new Expr(new Ast.Arith(op, node, node(other)));
    }

    public Expr add(Object other) {
        return arith(ArithOp.ADD, other);
    }

    public Expr sub(Object other) {
        return arith(ArithOp.SUB, other);
    }

    public Expr mul(Object other) {
        return arith(ArithOp.MUL, other);
    }

    public Expr div(Object other) {
        return arith(ArithOp.DIV, other);
    }

    public Expr mod(Object other) {
        return arith(ArithOp.MOD, other);
    }

    public Expr neg() {
        return new Expr(new Ast.Neg(node));
    }

    // ------------------------------------------------ conversions and functions

    public Expr cast(Type to) {
        return new Expr(new Ast.Cast(node, to, false));
    }

    /** Converts, giving NULL where {@link #cast} would fail. */
    public Expr tryCast(Type to) {
        return new Expr(new Ast.Cast(node, to, true));
    }

    private Expr apply(Func func, Object... others) {
        List<ExprNode> args = new ArrayList<>();
        args.add(node);
        for (Object o : others) {
            args.add(node(o));
        }
        return new Expr(new Ast.Call(func, args));
    }

    public Expr lower() {
        return apply(Func.LOWER);
    }

    public Expr upper() {
        return apply(Func.UPPER);
    }

    /** Length in characters. */
    public Expr length() {
        return apply(Func.LENGTH);
    }

    /** Length in bytes. Does not load a large value. */
    public Expr octetLength() {
        return apply(Func.OCTET_LENGTH);
    }

    public Expr trim() {
        return apply(Func.TRIM);
    }

    /** The first {@code chars} characters. */
    public Expr left(Object chars) {
        return apply(Func.LEFT, chars);
    }

    /** Counting characters from 1. */
    public Expr substr(Object start, Object length) {
        return apply(Func.SUBSTR, start, length);
    }

    /** Counting bytes from 1; gives bytes. */
    public Expr substrBytes(Object start, Object length) {
        return apply(Func.SUBSTR_BYTES, start, length);
    }

    public Expr strpos(Object needle) {
        return apply(Func.STRPOS, needle);
    }

    /** This value, or {@code fallback} where it is NULL. */
    public Expr orElse(Object fallback) {
        return apply(Func.COALESCE, fallback);
    }

    /** A member of a JSON value: {@code col("detail").json(List.of("device", "name"))}. */
    public Expr json(List<?> path) {
        List<ExprNode> args = new ArrayList<>();
        args.add(node);
        args.addAll(nodes(path));
        return new Expr(new Ast.Call(Func.JSON_GET, args));
    }

    /** The same member as text. */
    public Expr jsonText(List<?> path) {
        List<ExprNode> args = new ArrayList<>();
        args.add(node);
        args.addAll(nodes(path));
        return new Expr(new Ast.Call(Func.JSON_GET_TEXT, args));
    }

    public Expr jsonContains(Object other) {
        return apply(Func.JSON_CONTAINS, other);
    }

    public Expr jsonHasKey(Object key) {
        return apply(Func.JSON_HAS_KEY, key);
    }

    public Expr jsonHasAny(Object keys) {
        return apply(Func.JSON_HAS_ANY, keys);
    }

    public Expr jsonHasAll(Object keys) {
        return apply(Func.JSON_HAS_ALL, keys);
    }

    public Expr jsonMerge(Object other) {
        return apply(Func.JSON_MERGE, other);
    }

    public Expr jsonLen() {
        return apply(Func.JSON_LEN);
    }

    public Expr jsonPluck(String key) {
        return apply(Func.JSON_PLUCK, key);
    }

    /** A JSON array's items as a list of text. */
    public Expr jsonTexts() {
        return apply(Func.JSON_TEXTS);
    }

    public Expr listOverlaps(Object other) {
        return apply(Func.LIST_OVERLAPS, other);
    }

    public Expr listConcat(Object other) {
        return apply(Func.LIST_CONCAT, other);
    }

    // ------------------------------------------------------------- aggregates

    /** An aggregate over only the rows where the condition is true. On anything else, no change. */
    public Expr filter(Object condition) {
        if (node instanceof Ast.Agg a) {
            return new Expr(new Ast.Agg(a.func(), a.arg(), node(condition), a.distinct()));
        }
        return this;
    }

    /** An aggregate over each distinct value once. On anything else, no change. */
    public Expr distinct() {
        if (node instanceof Ast.Agg a) {
            return new Expr(new Ast.Agg(a.func(), a.arg(), a.filter(), true));
        }
        return this;
    }

    // --------------------------------------------------------------- ordering

    /** For {@link Query#orderBy}: this expression, descending. */
    public Order desc() {
        return new Order(new Ast.OrderSpec(node, true, null));
    }

    public Order asc() {
        return new Order(new Ast.OrderSpec(node, false, null));
    }

    // --------------------------------------------------------- free functions

    /** SQL's NULL. */
    public static final Expr NULL = new Expr(new Ast.Lit(null));

    /** A column: {@code col("name")}, or {@code col("m.name")} for the table named {@code m}. */
    public static Expr col(String name) {
        int dot = name.indexOf('.');
        return new Expr(dot < 0 ? new Ast.Column(null, name) : new Ast.Column(name.substring(0, dot), name.substring(dot + 1)));
    }

    /**
     * A constant. Any Java value the database has a kind for; the README's
     * Values section lists them. It is checked when the request is written.
     */
    public static Expr val(Object value) {
        if (value instanceof Expr || value instanceof ExprNode) {
            throw new IllegalArgumentException("val() takes a plain value, not an expression");
        }
        return new Expr(new Ast.Lit(value));
    }

    /**
     * The server's clock when the transaction began, or for a statement
     * outside one, when the statement began.
     */
    public static Expr now() {
        return new Expr(new Ast.Call(Func.NOW, List.of()));
    }

    /** In an upsert's update: the value the insert proposed for a column. */
    public static Expr excluded(String column) {
        return new Expr(new Ast.Excluded(column));
    }

    /** In an update's returning: a column as it was before the update. */
    public static Expr old(String column) {
        return new Expr(new Ast.Old(column));
    }

    /** In a tree walk: how many steps from a start row. */
    public static Expr depth() {
        return new Expr(new Ast.Depth());
    }

    /**
     * In a prepared statement: the {@code n}th value it is run with,
     * counting from 0. The statement is then sent once and run many times
     * with different values, as SQL's {@code $1} is: see {@link Prepared}.
     *
     * @throws IllegalArgumentException if {@code n} is negative or does not
     *     fit 32 bits
     */
    public static Expr param(long n) {
        return new Expr(new Ast.Param(n));
    }

    /** In a full-text search: how well the row matches. */
    public static Expr rank() {
        return new Expr(new Ast.Rank());
    }

    /** A function the vocabulary has no method for, with its arguments in order. */
    public static Expr call(Func func, List<?> args) {
        return new Expr(new Ast.Call(func, nodes(args)));
    }

    /** True when every part is. An empty list is true. */
    public static Expr all(List<?> parts) {
        return new Expr(new Ast.And(nodes(parts)));
    }

    /** True when any part is. An empty list is false. */
    public static Expr any(List<?> parts) {
        return new Expr(new Ast.Or(nodes(parts)));
    }

    public static Expr coalesce(Object... args) {
        return call(Func.COALESCE, Arrays.asList(args));
    }

    public static Expr least(Object... args) {
        return call(Func.LEAST, Arrays.asList(args));
    }

    public static Expr greatest(Object... args) {
        return call(Func.GREATEST, Arrays.asList(args));
    }

    public static Expr concat(Object... args) {
        return call(Func.CONCAT, Arrays.asList(args));
    }

    /**
     * A list of expressions' values: {@code list(col("date"), col("id")).lt(list(d, id))}
     * is SQL's {@code (date, id) < ($1, $2)}.
     */
    public static Expr list(Object... items) {
        return new Expr(new Ast.ListOf(nodes(Arrays.asList(items))));
    }

    /** One branch of {@link #cases}: {@code value} when {@code condition} holds. */
    public static Ast.Branch branch(Object condition, Object value) {
        return new Ast.Branch(node(condition), node(value));
    }

    /**
     * {@code CASE WHEN condition THEN value ... ELSE otherwise END}. With
     * {@code otherwise} null, NULL where no branch holds. Named so as
     * {@code case} is taken by the language.
     */
    public static Expr cases(List<Ast.Branch> branches, Object otherwise) {
        return new Expr(new Ast.Case(branches, otherwise == null ? null : node(otherwise)));
    }

    /** {@code then} if the condition is true, else {@code otherwise}. */
    public static Expr when(Object condition, Object then, Object otherwise) {
        return new Expr(new Ast.Case(List.of(branch(condition, then)), node(otherwise)));
    }

    /** The count of rows. */
    public static Expr count() {
        return new Expr(new Ast.Agg(AggFunc.COUNT, null, null, false));
    }

    private static Expr agg(AggFunc func, Object arg) {
        return new Expr(new Ast.Agg(func, node(arg), null, false));
    }

    public static Expr sum(Object arg) {
        return agg(AggFunc.SUM, arg);
    }

    public static Expr min(Object arg) {
        return agg(AggFunc.MIN, arg);
    }

    public static Expr max(Object arg) {
        return agg(AggFunc.MAX, arg);
    }

    public static Expr avg(Object arg) {
        return agg(AggFunc.AVG, arg);
    }

    /** The values as a list, in the order the rows were read. */
    public static Expr collect(Object arg) {
        return agg(AggFunc.COLLECT, arg);
    }

    /** True when the value is true for any row. */
    public static Expr boolOr(Object arg) {
        return agg(AggFunc.BOOL_OR, arg);
    }

    /** True when the value is true for every row. */
    public static Expr boolAnd(Object arg) {
        return agg(AggFunc.BOOL_AND, arg);
    }

    /** The first column of a query's first row, or NULL. */
    public static Expr scalar(Query query) {
        return new Expr(new Ast.Subquery(query.spec(), SubqueryKind.SCALAR));
    }

    /** Whether a query has any row. */
    public static Expr exists(Query query) {
        return new Expr(new Ast.Subquery(query.spec(), SubqueryKind.EXISTS));
    }

    /** The first column of each of a query's rows, as a list. */
    public static Expr listOf(Query query) {
        return new Expr(new Ast.Subquery(query.spec(), SubqueryKind.LIST));
    }

    /**
     * A span of time in microseconds, to add to a timestamp:
     * {@code now().add(seconds(60))}.
     *
     * @throws IllegalArgumentException if the span does not fit 64 bits of microseconds
     */
    public static Expr seconds(long n) {
        try {
            return new Expr(new Ast.Lit(Math.multiplyExact(n, 1_000_000L)));
        } catch (ArithmeticException e) {
            throw new IllegalArgumentException(n + " seconds do not fit 64 bits of microseconds");
        }
    }

    /**
     * A span of time in microseconds, rounded to the nearest, half away
     * from zero.
     *
     * @throws IllegalArgumentException if the span is not a number or does
     *     not fit 64 bits of microseconds
     */
    public static Expr seconds(double n) {
        double micros = n * 1_000_000.0;
        double rounded = Math.copySign(Math.floor(Math.abs(micros) + 0.5), micros);
        if (Double.isNaN(rounded) || rounded < -0x1p63 || rounded >= 0x1p63) {
            throw new IllegalArgumentException(n + " seconds do not fit 64 bits of microseconds");
        }
        return new Expr(new Ast.Lit((long) rounded));
    }

    public static Expr minutes(long n) {
        return seconds(scaled(n, 60));
    }

    public static Expr hours(long n) {
        return seconds(scaled(n, 3600));
    }

    public static Expr days(long n) {
        return seconds(scaled(n, 86_400));
    }

    private static long scaled(long n, long by) {
        try {
            return Math.multiplyExact(n, by);
        } catch (ArithmeticException e) {
            throw new IllegalArgumentException(n + " times " + by + " seconds do not fit 64 bits of microseconds");
        }
    }

    /** Escapes {@code %}, {@code _} and backslash so the text matches only itself in a {@link #like}. */
    public static String likeEscape(String text) {
        StringBuilder out = new StringBuilder();
        for (int i = 0; i < text.length(); i++) {
            char c = text.charAt(i);
            if (c == '%' || c == '_' || c == '\\') {
                out.append('\\');
            }
            out.append(c);
        }
        return out.toString();
    }
}
