package io.github.hoiekim.database.client;

import java.util.List;
import java.util.Objects;

/**
 * A table named by {@link Delete#from} before a way in is chosen.
 *
 * <p>Cannot be filtered or executed until an access method is selected
 * ({@code key}, {@code keys}, {@code range}, {@code index},
 * {@code indexRanges}, {@code whole}, or {@code planned}).
 */
public final class TableDelete {
    private final String table;
    private final String alias;

    TableDelete(String table, String alias) {
        this.table = Objects.requireNonNull(table);
        this.alias = alias;
    }

    public TableDelete alias(String alias) {
        return new TableDelete(table, alias);
    }

    private TableQuery tableQuery() {
        return new TableQuery(table, alias);
    }

    public Delete key(List<?> key) {
        return Delete.rows(tableQuery().key(key));
    }

    public Delete keys(List<? extends List<?>> keys) {
        return Delete.rows(tableQuery().keys(keys));
    }

    public Delete range(KeyRange range) {
        return Delete.rows(tableQuery().range(range));
    }

    public Delete index(String index, KeyRange range) {
        return Delete.rows(tableQuery().index(index, range));
    }

    public Delete indexRanges(String index, List<KeyRange> ranges) {
        return Delete.rows(tableQuery().indexRanges(index, ranges));
    }

    public Delete whole() {
        return Delete.rows(tableQuery().whole());
    }

    public Delete planned() {
        return Delete.rows(tableQuery().planned());
    }

    @Override
    public boolean equals(Object other) {
        return other instanceof TableDelete d && d.table.equals(table) && Objects.equals(d.alias, alias);
    }

    @Override
    public int hashCode() {
        return Objects.hash(table, alias);
    }

    @Override
    public String toString() {
        return alias == null ? "TableDelete(" + table + ")" : "TableDelete(" + table + " AS " + alias + ")";
    }
}
