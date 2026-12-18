package io.github.hoiekim.database.client;

import java.util.AbstractList;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.OptionalLong;

/** The rows a statement returned, and how many rows it touched. */
public final class Rows extends AbstractList<Row> {
    private final List<String> columns;
    private final long affected;
    private final Long total;
    private final List<Row> rows;

    Rows(Response.RowSet set) {
        this.columns = List.copyOf(set.columns);
        this.affected = set.affected;
        this.total = set.total;
        List<Row> rows = new ArrayList<>(set.rows.size());
        for (List<Object> values : set.rows) {
            rows.add(new Row(columns, values));
        }
        this.rows = rows;
    }

    /** The names of the columns, in order. */
    public List<String> columns() {
        return columns;
    }

    /**
     * Rows a write inserted, updated or deleted, whether or not it returned
     * them; rows a read returned.
     */
    public long affected() {
        return affected;
    }

    /** For a query built {@link Query#withTotal()}: how many rows there are before offset and limit. */
    public OptionalLong total() {
        return total == null ? OptionalLong.empty() : OptionalLong.of(total);
    }

    @Override
    public Row get(int index) {
        return rows.get(index);
    }

    @Override
    public int size() {
        return rows.size();
    }

    /** The first row, if there is one. */
    public Optional<Row> first() {
        return rows.isEmpty() ? Optional.empty() : Optional.of(rows.get(0));
    }

    /** The first row, if there is one: the Rust client's name for {@link #first()}. */
    public Optional<Row> opt() {
        return first();
    }

    /**
     * The only row.
     *
     * @throws DbException with {@link ErrorCode#NOT_FOUND} if there is none,
     *     or {@link ErrorCode#INVALID_REQUEST} if there are several
     */
    public Row one() {
        if (rows.size() == 1) {
            return rows.get(0);
        }
        if (rows.isEmpty()) {
            throw new DbException(ErrorCode.NOT_FOUND, "expected one row, got none");
        }
        throw new DbException(ErrorCode.INVALID_REQUEST, "expected one row, got several");
    }

    /** The first column of every row. */
    public List<Object> column() {
        return column(0);
    }

    /** One column of every row, by position from 0. */
    public List<Object> column(int index) {
        List<Object> out = new ArrayList<>(rows.size());
        for (Row row : rows) {
            out.add(row.get(index));
        }
        return out;
    }

    /** One column of every row, by name. */
    public List<Object> column(String name) {
        List<Object> out = new ArrayList<>(rows.size());
        for (Row row : rows) {
            out.add(row.get(name));
        }
        return out;
    }

    /** Every row as a map from column name to value. */
    public List<Map<String, Object>> maps() {
        List<Map<String, Object>> out = new ArrayList<>(rows.size());
        for (Row row : rows) {
            out.add(row.asMap());
        }
        return out;
    }

    @Override
    public String toString() {
        return "Rows(affected=" + affected + ", total=" + total + ", rows=" + rows + ")";
    }
}
