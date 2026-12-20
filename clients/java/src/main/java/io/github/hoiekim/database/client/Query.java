package io.github.hoiekim.database.client;

import io.github.hoiekim.database.client.Ast.Access;
import io.github.hoiekim.database.client.Ast.ExprNode;
import io.github.hoiekim.database.client.Ast.JoinSpec;
import io.github.hoiekim.database.client.Ast.KeyRangeSpec;
import io.github.hoiekim.database.client.Ast.QuerySpec;
import io.github.hoiekim.database.client.Ast.Select;
import java.util.ArrayList;
import java.util.List;
import java.util.Objects;

/**
 * A read as the client states it. A query names its way in (the primary
 * key, one index, a tree walk or a full-text search) and the range of keys
 * to read; the server reads those rows in key order and applies the rest in
 * a fixed sequence: joins, {@code each}, filter, grouping, sort, offset and
 * limit, select. A query that names no way in ({@code Query.table} as it
 * stands) is given a range by the server where its filter is one, and
 * answers the same either way.
 *
 * <p>A query is immutable: a method returns a new one, so a query kept in a
 * variable can be narrowed twice without the two getting in each other's
 * way.
 */
public final class Query implements Statement {
    /**
     * The name of a table's primary key where an index name is asked for:
     * as an upsert's conflict target, or in a unique violation.
     */
    public static final String PRIMARY = "primary";

    /** In a {@code returning}: every column of the row, under its own name. */
    public static final String ALL = "*";

    static final List<Select> ALL_COLUMNS = List.of(new Select(ALL, new Ast.Column(null, ALL)));

    private final QuerySpec spec;

    /** A query made of its plain data. */
    public Query(QuerySpec spec) {
        this.spec = Objects.requireNonNull(spec);
    }

    /** The plain data the wire carries. */
    public QuerySpec spec() {
        return spec;
    }

    @Override
    public boolean equals(Object other) {
        return other instanceof Query q && q.spec.equals(spec);
    }

    @Override
    public int hashCode() {
        return spec.hashCode();
    }

    @Override
    public String toString() {
        return "Query(" + spec + ")";
    }

    static <T> List<T> plus(List<T> list, T item) {
        List<T> out = new ArrayList<>(list);
        out.add(item);
        return out;
    }

    static List<Select> selectColumns(List<String> names, boolean shortNames) {
        List<Select> out = new ArrayList<>();
        for (String name : names) {
            String shown = shortNames ? name.substring(name.lastIndexOf('.') + 1) : name;
            out.add(new Select(shown, Expr.col(name).node()));
        }
        return out;
    }

    /**
     * Starts a query against {@code name}. Choose a way in ({@code key},
     * {@code keys}, {@code range}, {@code index}, {@code indexRanges},
     * {@code ancestors}, {@code descendants}, {@code search}, {@code whole},
     * or {@code planned}) to obtain a {@link Query}.
     */
    public static TableQuery table(String name) {
        return new TableQuery(name, null);
    }

    /** One row of no table, to compute what needs none. */
    public static Query row() {
        return new Query(QuerySpec.of(""));
    }

    public Query alias(String alias) {
        return new Query(spec.withAlias(alias));
    }

    /** The row with this primary key. A key of one column is written {@code List.of(value)}. */
    public Query key(List<?> key) {
        return new Query(spec.withAccess(new Ast.Primary(List.of(KeyRange.eq(key).spec()), false)));
    }

    /** The rows with these primary keys, in the order given. */
    public Query keys(List<? extends List<?>> keys) {
        List<KeyRangeSpec> ranges = new ArrayList<>();
        for (List<?> key : keys) {
            ranges.add(KeyRange.eq(key).spec());
        }
        return new Query(spec.withAccess(new Ast.Primary(ranges, false)));
    }

    /** Rows whose primary key is in the range. */
    public Query range(KeyRange range) {
        return new Query(spec.withAccess(new Ast.Primary(List.of(range.spec()), false)));
    }

    /** Rows through an index, in its order. */
    public Query index(String index, KeyRange range) {
        return new Query(spec.withAccess(new Ast.Index(index, List.of(range.spec()), false)));
    }

    /** Rows through an index, one range after another: {@code IN} over a key. */
    public Query indexRanges(String index, List<KeyRange> ranges) {
        List<KeyRangeSpec> specs = new ArrayList<>();
        for (KeyRange range : ranges) {
            specs.add(range.spec());
        }
        return new Query(spec.withAccess(new Ast.Index(index, specs, false)));
    }

    /**
     * Every row, read from the table itself in primary key order, whatever
     * the filter: the server chooses no other way in. For a query meant to
     * read the whole table, and for comparing a chosen way with it (see
     * {@link Db#explain}).
     */
    public Query whole() {
        return new Query(spec.withAccess(new Ast.Whole()));
    }

    /** Reads the chosen range from its far end. On a walk, a search or {@link #whole()}, no change. */
    public Query reverse() {
        Access access = spec.access();
        if (access instanceof Ast.Primary p) {
            return new Query(spec.withAccess(new Ast.Primary(p.ranges(), true)));
        }
        if (access instanceof Ast.Index i) {
            return new Query(spec.withAccess(new Ast.Index(i.index(), i.ranges(), true)));
        }
        return this;
    }

    private static List<List<ExprNode>> keyNodes(List<? extends List<?>> keys) {
        List<List<ExprNode>> out = new ArrayList<>();
        for (List<?> key : keys) {
            out.add(Expr.nodes(key));
        }
        return out;
    }

    /**
     * The rows above the start rows: each one's parent, grandparent, and so
     * on. {@code parent} is the column holding the parent's primary key.
     */
    public Query ancestors(List<? extends List<?>> start, String parent) {
        return new Query(spec.withAccess(new Ast.Walk(keyNodes(start), parent, Direction.UP, null, null, null, 1000)));
    }

    /** The rows below the start rows. {@code index} is an index whose first key is the {@code parent} column. */
    public Query descendants(List<? extends List<?>> start, String parent, String index) {
        return new Query(spec.withAccess(new Ast.Walk(keyNodes(start), parent, Direction.DOWN, index, null, null, 1000)));
    }

    /**
     * In a walk: do not reach rows for which this is false, nor anything
     * beyond them. On anything but a walk, no change.
     */
    public Query prune(Object keep) {
        if (spec.access() instanceof Ast.Walk w) {
            return new Query(spec.withAccess(new Ast.Walk(w.start(), w.parent(), w.direction(), w.index(), Expr.node(keep), w.stop(), w.maxDepth())));
        }
        return this;
    }

    /** In a walk: reach rows for which this is true, but go no further. On anything but a walk, no change. */
    public Query stopAt(Object condition) {
        if (spec.access() instanceof Ast.Walk w) {
            return new Query(spec.withAccess(new Ast.Walk(w.start(), w.parent(), w.direction(), w.index(), w.prune(), Expr.node(condition), w.maxDepth())));
        }
        return this;
    }

    /**
     * In a walk: how many steps it may take, 1000 unless told; at most
     * {@code 2^32 - 1}, which is checked when the query is written. On
     * anything but a walk, no change.
     */
    public Query maxDepth(long depth) {
        if (spec.access() instanceof Ast.Walk w) {
            return new Query(spec.withAccess(new Ast.Walk(w.start(), w.parent(), w.direction(), w.index(), w.prune(), w.stop(), depth)));
        }
        return this;
    }

    /** Rows whose indexed text holds every word of {@code query}. */
    public Query search(String index, List<?> prefix, Object query) {
        return new Query(spec.withAccess(new Ast.Search(index, Expr.nodes(prefix), Expr.node(query), false)));
    }

    /**
     * In a search: each word of the query also matches longer words that
     * start with it. On anything but a search, no change.
     */
    public Query matchPrefix() {
        if (spec.access() instanceof Ast.Search s) {
            return new Query(spec.withAccess(new Ast.Search(s.index(), s.prefix(), s.query(), true)));
        }
        return this;
    }

    /** Another query, run once per row so far; rows without a match are dropped. */
    public Query join(Query query) {
        return new Query(spec.withJoins(plus(spec.joins(), new JoinSpec(JoinKind.INNER, query.spec))));
    }

    /** The same, keeping rows without a match, with NULLs. */
    public Query leftJoin(Query query) {
        return new Query(spec.withJoins(plus(spec.joins(), new JoinSpec(JoinKind.LEFT, query.spec))));
    }

    /**
     * Sees each row once per distinct item of a list computed from it, the
     * item readable as the column {@code name}: SQL's {@code unnest}.
     */
    public Query each(String name, Object items) {
        return new Query(spec.withUnnest(new Select(name, Expr.node(items))));
    }

    /** Keeps rows for which the condition is true. Called again, both conditions must hold. */
    public Query filter(Object condition) {
        ExprNode existing = spec.filter();
        if (existing == null) {
            return new Query(spec.withFilter(Expr.node(condition)));
        }
        return new Query(spec.withFilter(new Expr(existing).and(condition).node()));
    }

    public Query groupBy(List<?> keys) {
        List<ExprNode> all = new ArrayList<>(spec.groupBy());
        all.addAll(Expr.nodes(keys));
        return new Query(spec.withGroupBy(all));
    }

    public Query having(Object condition) {
        return new Query(spec.withHaving(Expr.node(condition)));
    }

    /** Adds a key to the order: an {@link Order}, or an expression to sort ascending. */
    public Query orderBy(Object order) {
        return new Query(spec.withOrderBy(plus(spec.orderBy(), Order.of(order))));
    }

    /** Skips this many rows. A negative count is refused when the query is written. */
    public Query offset(long n) {
        return new Query(spec.withOffset(n));
    }

    /** Gives at most this many rows. A negative count is refused when the query is written. */
    public Query limit(long n) {
        return new Query(spec.withLimit(n));
    }

    /** Returns these columns of the table instead of all of them. */
    public Query columns(List<String> names) {
        List<Select> all = new ArrayList<>(spec.select());
        all.addAll(selectColumns(names, true));
        return new Query(spec.withSelect(all));
    }

    /** Adds a named expression to what the query returns. */
    public Query select(String name, Object expr) {
        return new Query(spec.withSelect(plus(spec.select(), new Select(name, Expr.node(expr)))));
    }

    public Query distinct() {
        return new Query(spec.withDistinct(true));
    }

    /** Also count the rows the query would give without offset and limit. */
    public Query withTotal() {
        return new Query(spec.withWithTotal(true));
    }
}
