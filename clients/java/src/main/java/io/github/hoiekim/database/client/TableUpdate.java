package io.github.hoiekim.database.client;

import java.util.List;
import java.util.Objects;

/**
 * A table named by {@link Update#table} before a way in is chosen.
 *
 * <p>Cannot be assigned or executed until an access method is selected
 * ({@code key}, {@code keys}, {@code range}, {@code index},
 * {@code indexRanges}, {@code whole}, or {@code planned}).
 */
public final class TableUpdate {
    private final String table;
    private final String alias;

    TableUpdate(String table, String alias) {
        this.table = Objects.requireNonNull(table);
        this.alias = alias;
    }

    public TableUpdate alias(String alias) {
        return new TableUpdate(table, alias);
    }

    private TableQuery tableQuery() {
        return new TableQuery(table, alias);
    }

    public Update key(List<?> key) {
        return Update.rows(tableQuery().key(key));
    }

    public Update keys(List<? extends List<?>> keys) {
        return Update.rows(tableQuery().keys(keys));
    }

    public Update range(KeyRange range) {
        return Update.rows(tableQuery().range(range));
    }

    public Update index(String index, KeyRange range) {
        return Update.rows(tableQuery().index(index, range));
    }

    public Update indexRanges(String index, List<KeyRange> ranges) {
        return Update.rows(tableQuery().indexRanges(index, ranges));
    }

    public Update whole() {
        return Update.rows(tableQuery().whole());
    }

    public Update planned() {
        return Update.rows(tableQuery().planned());
    }

    @Override
    public boolean equals(Object other) {
        return other instanceof TableUpdate u && u.table.equals(table) && Objects.equals(u.alias, alias);
    }

    @Override
    public int hashCode() {
        return Objects.hash(table, alias);
    }

    @Override
    public String toString() {
        return alias == null ? "TableUpdate(" + table + ")" : "TableUpdate(" + table + " AS " + alias + ")";
    }
}
