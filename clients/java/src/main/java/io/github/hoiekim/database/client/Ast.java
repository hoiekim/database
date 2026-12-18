package io.github.hoiekim.database.client;

import java.math.BigInteger;
import java.util.Arrays;
import java.util.List;
import java.util.Objects;

/**
 * Requests as plain data: what the builders make and the codec writes.
 *
 * <p>Each record here is one structure of {@code docs/PROTOCOL.md}, field
 * for field. The fluent builders ({@link Query}, {@link Insert},
 * {@link Expr#col} and the rest) produce these; {@link Db#describe()}
 * returns them. They hold no behaviour. Their lists cannot be changed.
 */
public final class Ast {
    private Ast() {}

    // ------------------------------------------------------------ expressions

    /** An expression as the wire carries it. */
    public sealed interface ExprNode
            permits Lit, Column, Excluded, Old, Depth, Rank, Not, And, Or, Cmp, IsNull, In, Like, Arith, Neg, Call, Case,
                    Cast, ListOf, Agg, Subquery, Param {}

    /**
     * A constant. The value is any of the kinds {@link Expr#val} takes; it
     * is checked when the request is written.
     */
    public record Lit(Object value) implements ExprNode {
        /**
         * Equal when the values are the same on the wire: an {@code Integer}
         * and a {@code Long} of one number are one INT, and byte arrays and
         * lists compare by what they hold.
         */
        @Override
        public boolean equals(Object other) {
            return other instanceof Lit lit && sameValue(value, lit.value);
        }

        @Override
        public int hashCode() {
            return hash(value);
        }

        @Override
        public String toString() {
            return "Lit[" + (value instanceof byte[] bytes ? Arrays.toString(bytes) : String.valueOf(value)) + "]";
        }

        private static BigInteger integer(Object value) {
            if (value instanceof Long || value instanceof Integer || value instanceof Short || value instanceof Byte) {
                return BigInteger.valueOf(((Number) value).longValue());
            }
            return value instanceof BigInteger big ? big : null;
        }

        private static boolean sameValue(Object a, Object b) {
            if (a instanceof byte[] x && b instanceof byte[] y) {
                return Arrays.equals(x, y);
            }
            if (a instanceof List<?> x && b instanceof List<?> y) {
                if (x.size() != y.size()) {
                    return false;
                }
                for (int i = 0; i < x.size(); i++) {
                    if (!sameValue(x.get(i), y.get(i))) {
                        return false;
                    }
                }
                return true;
            }
            BigInteger x = integer(a);
            BigInteger y = integer(b);
            if (x != null || y != null) {
                return Objects.equals(x, y);
            }
            return Objects.equals(a, b);
        }

        private static int hash(Object value) {
            if (value instanceof byte[] bytes) {
                return Arrays.hashCode(bytes);
            }
            if (value instanceof List<?> list) {
                int h = 1;
                for (Object item : list) {
                    h = 31 * h + hash(item);
                }
                return h;
            }
            BigInteger number = integer(value);
            return number != null ? number.hashCode() : Objects.hashCode(value);
        }
    }

    /** A column, of the named table or alias when {@code table} is not null. */
    public record Column(String table, String name) implements ExprNode {
        public Column {
            Objects.requireNonNull(name);
        }
    }

    /** In an upsert's update: the value the insert proposed for a column. */
    public record Excluded(String name) implements ExprNode {
        public Excluded {
            Objects.requireNonNull(name);
        }
    }

    /** In an update's returning: a column as it was before the update. */
    public record Old(String name) implements ExprNode {
        public Old {
            Objects.requireNonNull(name);
        }
    }

    /** In a tree walk: how many steps from a start row. */
    public record Depth() implements ExprNode {}

    /** In a full-text search: how well the row matches. */
    public record Rank() implements ExprNode {}

    /**
     * In a prepared statement: the {@code n}th value it is run with,
     * counting from 0. {@code n} must fit 32 bits unsigned.
     */
    public record Param(long n) implements ExprNode {
        public Param {
            if (n < 0 || n > 0xFFFF_FFFFL) {
                throw new IllegalArgumentException("a parameter's number must be a whole number from 0 to " + 0xFFFF_FFFFL
                        + ": " + n);
            }
        }
    }

    public record Not(ExprNode expr) implements ExprNode {
        public Not {
            Objects.requireNonNull(expr);
        }
    }

    public record And(List<ExprNode> parts) implements ExprNode {
        public And {
            parts = List.copyOf(parts);
        }
    }

    public record Or(List<ExprNode> parts) implements ExprNode {
        public Or {
            parts = List.copyOf(parts);
        }
    }

    public record Cmp(CmpOp op, ExprNode left, ExprNode right) implements ExprNode {
        public Cmp {
            Objects.requireNonNull(op);
            Objects.requireNonNull(left);
            Objects.requireNonNull(right);
        }
    }

    public record IsNull(ExprNode expr, boolean negated) implements ExprNode {
        public IsNull {
            Objects.requireNonNull(expr);
        }
    }

    public record In(ExprNode expr, ExprNode list, boolean negated) implements ExprNode {
        public In {
            Objects.requireNonNull(expr);
            Objects.requireNonNull(list);
        }
    }

    public record Like(ExprNode expr, ExprNode pattern, boolean caseInsensitive, boolean negated) implements ExprNode {
        public Like {
            Objects.requireNonNull(expr);
            Objects.requireNonNull(pattern);
        }
    }

    public record Arith(ArithOp op, ExprNode left, ExprNode right) implements ExprNode {
        public Arith {
            Objects.requireNonNull(op);
            Objects.requireNonNull(left);
            Objects.requireNonNull(right);
        }
    }

    public record Neg(ExprNode expr) implements ExprNode {
        public Neg {
            Objects.requireNonNull(expr);
        }
    }

    public record Call(Func func, List<ExprNode> args) implements ExprNode {
        public Call {
            Objects.requireNonNull(func);
            args = List.copyOf(args);
        }
    }

    /** One branch of a {@link Case}: the value given when the condition holds. */
    public record Branch(ExprNode when, ExprNode then) {
        public Branch {
            Objects.requireNonNull(when);
            Objects.requireNonNull(then);
        }
    }

    /** The first branch whose condition holds; else {@code otherwise}, or NULL when that is null. */
    public record Case(List<Branch> branches, ExprNode otherwise) implements ExprNode {
        public Case {
            branches = List.copyOf(branches);
        }
    }

    /** A conversion; a lenient one gives NULL where a strict one fails. */
    public record Cast(ExprNode expr, Type to, boolean lenient) implements ExprNode {
        public Cast {
            Objects.requireNonNull(expr);
            Objects.requireNonNull(to);
        }
    }

    /** A list made of expressions' values. */
    public record ListOf(List<ExprNode> items) implements ExprNode {
        public ListOf {
            items = List.copyOf(items);
        }
    }

    /** An aggregate; {@code arg} and {@code filter} may be null. */
    public record Agg(AggFunc func, ExprNode arg, ExprNode filter, boolean distinct) implements ExprNode {
        public Agg {
            Objects.requireNonNull(func);
        }
    }

    public record Subquery(QuerySpec query, SubqueryKind kind) implements ExprNode {
        public Subquery {
            Objects.requireNonNull(query);
            Objects.requireNonNull(kind);
        }
    }

    // ---------------------------------------------------------------- queries

    /** A named expression a query or a write returns. */
    public record Select(String name, ExprNode expr) {
        public Select {
            Objects.requireNonNull(name);
            Objects.requireNonNull(expr);
        }
    }

    /**
     * One key of an order. {@code nullsLast} is null for the default: NULLs
     * last ascending and first descending.
     */
    public record OrderSpec(ExprNode expr, boolean desc, Boolean nullsLast) {
        public OrderSpec {
            Objects.requireNonNull(expr);
        }
    }

    /** One end of a key range: a prefix of the key. */
    public record BoundSpec(Kind kind, List<ExprNode> values) {
        /** Whether a bound is open, or includes or excludes its prefix. */
        public enum Kind {
            UNBOUNDED, INCLUDED, EXCLUDED
        }

        public BoundSpec {
            Objects.requireNonNull(kind);
            values = List.copyOf(values);
        }
    }

    public record KeyRangeSpec(BoundSpec lower, BoundSpec upper, boolean nulls) {
        public KeyRangeSpec {
            Objects.requireNonNull(lower);
            Objects.requireNonNull(upper);
        }
    }

    /** How a query reaches its table's rows. */
    public sealed interface Access permits Primary, Index, Walk, Search, Whole {}

    /** Ranges of the primary key. */
    public record Primary(List<KeyRangeSpec> ranges, boolean reverse) implements Access {
        public Primary {
            ranges = List.copyOf(ranges);
        }
    }

    /** Ranges of one index. */
    public record Index(String index, List<KeyRangeSpec> ranges, boolean reverse) implements Access {
        public Index {
            Objects.requireNonNull(index);
            ranges = List.copyOf(ranges);
        }
    }

    /**
     * A walk of a tree from the start rows. {@code index}, {@code prune} and
     * {@code stop} may be null; {@code maxDepth} must fit 32 bits unsigned,
     * which is checked when it is written.
     */
    public record Walk(List<List<ExprNode>> start, String parent, Direction direction, String index, ExprNode prune,
            ExprNode stop, long maxDepth) implements Access {
        public Walk {
            start = start.stream().<List<ExprNode>>map(List::copyOf).toList();
            Objects.requireNonNull(parent);
            Objects.requireNonNull(direction);
        }
    }

    /**
     * Every row, read from the table itself in primary key order, whatever
     * the filter: the server chooses no other way in.
     */
    public record Whole() implements Access {}

    /** A full-text search of one index. */
    public record Search(String index, List<ExprNode> prefix, ExprNode query, boolean matchPrefix) implements Access {
        public Search {
            Objects.requireNonNull(index);
            prefix = List.copyOf(prefix);
            Objects.requireNonNull(query);
        }
    }

    public record JoinSpec(JoinKind kind, QuerySpec query) {
        public JoinSpec {
            Objects.requireNonNull(kind);
            Objects.requireNonNull(query);
        }
    }

    /**
     * A read. {@code alias}, {@code unnest}, {@code filter}, {@code having}
     * and {@code limit} may be null. {@code offset} and {@code limit} must
     * not be negative, which is checked when they are written.
     */
    public record QuerySpec(String table, String alias, Access access, List<JoinSpec> joins, Select unnest,
            ExprNode filter, List<ExprNode> groupBy, ExprNode having, List<OrderSpec> orderBy, long offset, Long limit,
            List<Select> select, boolean distinct, boolean withTotal) {
        static final List<KeyRangeSpec> EVERY_ROW = List.of(new KeyRangeSpec(
                new BoundSpec(BoundSpec.Kind.UNBOUNDED, List.of()), new BoundSpec(BoundSpec.Kind.UNBOUNDED, List.of()),
                false));

        public QuerySpec {
            Objects.requireNonNull(table);
            Objects.requireNonNull(access);
            joins = List.copyOf(joins);
            groupBy = List.copyOf(groupBy);
            orderBy = List.copyOf(orderBy);
            select = List.copyOf(select);
        }

        /** Every row of a table, in primary key order. */
        public static QuerySpec of(String table) {
            return new QuerySpec(table, null, new Primary(EVERY_ROW, false), List.of(), null, null, List.of(), null,
                    List.of(), 0, null, List.of(), false, false);
        }

        QuerySpec withAlias(String v) {
            return new QuerySpec(table, v, access, joins, unnest, filter, groupBy, having, orderBy, offset, limit, select, distinct, withTotal);
        }

        QuerySpec withAccess(Access v) {
            return new QuerySpec(table, alias, v, joins, unnest, filter, groupBy, having, orderBy, offset, limit, select, distinct, withTotal);
        }

        QuerySpec withJoins(List<JoinSpec> v) {
            return new QuerySpec(table, alias, access, v, unnest, filter, groupBy, having, orderBy, offset, limit, select, distinct, withTotal);
        }

        QuerySpec withUnnest(Select v) {
            return new QuerySpec(table, alias, access, joins, v, filter, groupBy, having, orderBy, offset, limit, select, distinct, withTotal);
        }

        QuerySpec withFilter(ExprNode v) {
            return new QuerySpec(table, alias, access, joins, unnest, v, groupBy, having, orderBy, offset, limit, select, distinct, withTotal);
        }

        QuerySpec withGroupBy(List<ExprNode> v) {
            return new QuerySpec(table, alias, access, joins, unnest, filter, v, having, orderBy, offset, limit, select, distinct, withTotal);
        }

        QuerySpec withHaving(ExprNode v) {
            return new QuerySpec(table, alias, access, joins, unnest, filter, groupBy, v, orderBy, offset, limit, select, distinct, withTotal);
        }

        QuerySpec withOrderBy(List<OrderSpec> v) {
            return new QuerySpec(table, alias, access, joins, unnest, filter, groupBy, having, v, offset, limit, select, distinct, withTotal);
        }

        QuerySpec withOffset(long v) {
            return new QuerySpec(table, alias, access, joins, unnest, filter, groupBy, having, orderBy, v, limit, select, distinct, withTotal);
        }

        QuerySpec withLimit(Long v) {
            return new QuerySpec(table, alias, access, joins, unnest, filter, groupBy, having, orderBy, offset, v, select, distinct, withTotal);
        }

        QuerySpec withSelect(List<Select> v) {
            return new QuerySpec(table, alias, access, joins, unnest, filter, groupBy, having, orderBy, offset, limit, v, distinct, withTotal);
        }

        QuerySpec withDistinct(boolean v) {
            return new QuerySpec(table, alias, access, joins, unnest, filter, groupBy, having, orderBy, offset, limit, select, v, withTotal);
        }

        QuerySpec withWithTotal(boolean v) {
            return new QuerySpec(table, alias, access, joins, unnest, filter, groupBy, having, orderBy, offset, limit, select, distinct, v);
        }
    }

    // ----------------------------------------------------------------- writes

    public record Assign(String column, ExprNode value) {
        public Assign {
            Objects.requireNonNull(column);
            Objects.requireNonNull(value);
        }
    }

    /**
     * What an insert does with a row that breaks a unique index: fail, skip
     * it (on any index when {@code target} is null, else on that one), or
     * update the existing row through the index named by {@code target}.
     */
    public record OnConflictSpec(Kind kind, String target, List<Assign> set, ExprNode filter) {
        public enum Kind {
            FAIL, SKIP, UPDATE
        }

        static final OnConflictSpec FAIL_ON_CONFLICT = new OnConflictSpec(Kind.FAIL, null, List.of(), null);

        public OnConflictSpec {
            Objects.requireNonNull(kind);
            set = List.copyOf(set);
        }
    }

    /**
     * An insert of {@code rows}, or of the rows of {@code query} when that
     * is not null.
     */
    public record InsertSpec(String table, List<String> columns, List<List<ExprNode>> rows, QuerySpec query,
            OnConflictSpec onConflict, List<Select> returning) {
        public InsertSpec {
            Objects.requireNonNull(table);
            columns = List.copyOf(columns);
            rows = rows.stream().<List<ExprNode>>map(List::copyOf).toList();
            Objects.requireNonNull(onConflict);
            returning = List.copyOf(returning);
        }
    }

    public record UpdateSpec(QuerySpec rows, List<Assign> set, List<Select> returning) {
        public UpdateSpec {
            Objects.requireNonNull(rows);
            set = List.copyOf(set);
            returning = List.copyOf(returning);
        }
    }

    public record DeleteSpec(QuerySpec rows, List<Select> returning) {
        public DeleteSpec {
            Objects.requireNonNull(rows);
            returning = List.copyOf(returning);
        }
    }

    // ----------------------------------------------------------------- schema

    /**
     * A column; {@code defaultValue} is null for none. {@code keepStart} is
     * how many bytes of the start of a large text or bytes value the row
     * keeps, 0 for none.
     */
    public record ColumnSpec(String name, Type type, boolean nullable, ExprNode defaultValue, boolean autoIncrement,
            long keepStart) {
        public ColumnSpec {
            Objects.requireNonNull(name);
            Objects.requireNonNull(type);
        }

        /** A column that keeps no start of its values in the row. */
        public ColumnSpec(String name, Type type, boolean nullable, ExprNode defaultValue, boolean autoIncrement) {
            this(name, type, nullable, defaultValue, autoIncrement, 0);
        }
    }

    /**
     * One key of an index. {@code each} indexes the row once under each
     * distinct item of a list.
     */
    public record IndexKey(ExprNode expr, boolean desc, boolean each) {
        public IndexKey {
            Objects.requireNonNull(expr);
        }
    }

    /** A text a full-text index reads, with the weight a match in it counts for. */
    public record TextField(ExprNode expr, double weight) {
        public TextField {
            Objects.requireNonNull(expr);
        }
    }

    /**
     * A total a summary index keeps for each group: an aggregate,
     * {@code count()}, {@code count(x)}, {@code sum(x)}, {@code min(x)} or
     * {@code max(x)}, with or without a filter.
     */
    public record Total(String name, ExprNode expr) {
        public Total {
            Objects.requireNonNull(name);
            Objects.requireNonNull(expr);
        }
    }

    /**
     * What makes an index a summary one: the names its keys are read under,
     * and the totals it keeps for each group.
     */
    public record Summary(List<String> names, List<Total> totals) {
        public Summary {
            names = List.copyOf(names);
            totals = List.copyOf(totals);
        }
    }

    /**
     * An index. {@code filter} may be null. {@code textConfig} and
     * {@code summary} are null for an ordered index; with a
     * {@code textConfig} the index is a full-text one over
     * {@code textFields}, and with a {@code summary} a summary one.
     */
    public record IndexSpec(String name, List<IndexKey> keys, boolean unique, ExprNode filter, TextConfig textConfig,
            List<TextField> textFields, Summary summary) {
        public IndexSpec {
            Objects.requireNonNull(name);
            keys = List.copyOf(keys);
            textFields = List.copyOf(textFields);
            if (textConfig != null && summary != null) {
                throw new IllegalArgumentException("an index is full text or a summary, not both");
            }
        }

        /** An ordered or a full-text index. */
        public IndexSpec(String name, List<IndexKey> keys, boolean unique, ExprNode filter, TextConfig textConfig,
                List<TextField> textFields) {
            this(name, keys, unique, filter, textConfig, textFields, null);
        }
    }

    /** A foreign key; empty {@code refColumns} names the parent's primary key. */
    public record ForeignKey(String name, List<String> columns, String refTable, List<String> refColumns,
            OnDelete onDelete) {
        public ForeignKey {
            Objects.requireNonNull(name);
            columns = List.copyOf(columns);
            Objects.requireNonNull(refTable);
            refColumns = List.copyOf(refColumns);
            Objects.requireNonNull(onDelete);
        }
    }

    public record Check(String name, ExprNode expr) {
        public Check {
            Objects.requireNonNull(name);
            Objects.requireNonNull(expr);
        }
    }

    /** A table. {@code isVolatile} marks one whose rows need not survive a restart. */
    public record TableSpec(String name, List<ColumnSpec> columns, List<String> primaryKey, List<IndexSpec> indexes,
            List<ForeignKey> foreignKeys, List<Check> checks, boolean isVolatile) {
        public TableSpec {
            Objects.requireNonNull(name);
            columns = List.copyOf(columns);
            primaryKey = List.copyOf(primaryKey);
            indexes = List.copyOf(indexes);
            foreignKeys = List.copyOf(foreignKeys);
            checks = List.copyOf(checks);
        }

        /** The column of that name, or null. */
        public ColumnSpec column(String name) {
            for (ColumnSpec c : columns) {
                if (c.name().equals(name)) {
                    return c;
                }
            }
            return null;
        }

        /** The index of that name, or null. */
        public IndexSpec index(String name) {
            for (IndexSpec i : indexes) {
                if (i.name().equals(name)) {
                    return i;
                }
            }
            return null;
        }
    }
}
