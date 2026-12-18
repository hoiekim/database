package io.github.hoiekim.database.client;

import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/**
 * One row of a result: its values in order, also read by column name
 * ({@code row.get("name")}). Values are of the kinds the README's Values
 * section lists; NULL is null.
 */
public final class Row {
    private final List<String> columns;
    private final List<Object> values;

    Row(List<String> columns, List<Object> values) {
        this.columns = columns;
        this.values = Collections.unmodifiableList(values);
    }

    /** The names of the columns, in order. */
    public List<String> columns() {
        return columns;
    }

    /** The values, in the order of the columns. */
    public List<Object> values() {
        return values;
    }

    public int size() {
        return values.size();
    }

    /** The value of the column at this position, from 0. */
    public Object get(int index) {
        return values.get(index);
    }

    /**
     * The value of the named column.
     *
     * @throws IllegalArgumentException if the result has no such column
     */
    public Object get(String name) {
        int index = columns.indexOf(name);
        if (index < 0) {
            throw new IllegalArgumentException("no column '" + name + "' in the result");
        }
        return values.get(index);
    }

    /**
     * The value of the named column as the given class: {@code row.get("n", Long.class)}.
     *
     * @throws ClassCastException if the value is of another kind
     */
    public <T> T get(String name, Class<T> type) {
        return type.cast(get(name));
    }

    /** The named column's value, or {@code fallback} if the result has no such column. */
    public Object getOr(String name, Object fallback) {
        return columns.contains(name) ? get(name) : fallback;
    }

    /** An integer column's value, or null for NULL. */
    public Long getLong(String name) {
        return get(name, Long.class);
    }

    /** A text column's value, or null for NULL. */
    public String getString(String name) {
        return get(name, String.class);
    }

    /** The row as a map from column name to value, in the order of the columns. */
    public Map<String, Object> asMap() {
        Map<String, Object> out = new LinkedHashMap<>();
        for (int i = 0; i < columns.size(); i++) {
            out.put(columns.get(i), values.get(i));
        }
        return out;
    }

    @Override
    public boolean equals(Object other) {
        return other instanceof Row r && r.columns.equals(columns) && r.values.equals(values);
    }

    @Override
    public int hashCode() {
        return 31 * columns.hashCode() + values.hashCode();
    }

    @Override
    public String toString() {
        return "Row(" + asMap() + ")";
    }
}
