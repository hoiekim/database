package io.github.hoiekim.database.client;

import io.github.hoiekim.database.client.Ast.QuerySpec;
import java.util.List;
import java.util.Objects;

/**
 * A table named by {@link Query#table} before a way in is chosen.
 *
 * <p>Cannot be filtered or executed until an access method is selected
 * ({@code key}, {@code keys}, {@code range}, {@code index},
 * {@code indexRanges}, {@code ancestors}, {@code descendants},
 * {@code search}, {@code whole}, or {@code planned}), preventing accidental
 * unindexed full-table scans at compile time.
 */
public final class TableQuery {
    private final String table;
    private final String alias;

    TableQuery(String table, String alias) {
        this.table = Objects.requireNonNull(table);
        this.alias = alias;
    }

    public TableQuery alias(String alias) {
        return new TableQuery(table, alias);
    }

    /** The row with this primary key. A key of one column is written {@code List.of(value)}. */
    public Query key(List<?> key) {
        return planned().key(key);
    }

    /** The rows with these primary keys, in the order given. */
    public Query keys(List<? extends List<?>> keys) {
        return planned().keys(keys);
    }

    /** Rows whose primary key is in the range. */
    public Query range(KeyRange range) {
        return planned().range(range);
    }

    /** Rows through an index, in its order. */
    public Query index(String index, KeyRange range) {
        return planned().index(index, range);
    }

    /** Rows through an index, one range after another: {@code IN} over a key. */
    public Query indexRanges(String index, List<KeyRange> ranges) {
        return planned().indexRanges(index, ranges);
    }

    /**
     * The rows above the start rows: each one's parent, grandparent, and so
     * on. {@code parent} is the column holding the parent's primary key.
     */
    public Query ancestors(List<? extends List<?>> start, String parent) {
        return planned().ancestors(start, parent);
    }

    /** The rows below the start rows. {@code index} is an index whose first key is the {@code parent} column. */
    public Query descendants(List<? extends List<?>> start, String parent, String index) {
        return planned().descendants(start, parent, index);
    }

    /** Rows whose indexed text holds every word of {@code query}. */
    public Query search(String index, List<?> prefix, Object query) {
        return planned().search(index, prefix, query);
    }

    /**
     * Every row, read from the table itself in primary key order, whatever
     * the filter: the server chooses no other way in.
     */
    public Query whole() {
        return planned().whole();
    }

    /**
     * Leaves the way in to the server, which reads a range of the primary
     * key or of an index where the filter proves the answer is the same,
     * and otherwise scans the whole table.
     */
    public Query planned() {
        QuerySpec spec = QuerySpec.of(table);
        if (alias != null) {
            spec = spec.withAlias(alias);
        }
        return new Query(spec);
    }

    @Override
    public boolean equals(Object other) {
        return other instanceof TableQuery q && q.table.equals(table) && Objects.equals(q.alias, alias);
    }

    @Override
    public int hashCode() {
        return Objects.hash(table, alias);
    }

    @Override
    public String toString() {
        return alias == null ? "TableQuery(" + table + ")" : "TableQuery(" + table + " AS " + alias + ")";
    }
}
