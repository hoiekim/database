package io.github.hoiekim.database.client;

import java.util.List;

/**
 * One answer from the server: its tag, what it carries, and for rows
 * whether more frames of the same answer follow.
 */
final class Response {
    final int kind;
    final Object value;
    final boolean more;

    Response(int kind, Object value, boolean more) {
        this.kind = kind;
        this.value = value;
        this.more = more;
    }

    /** Rows as they arrive: one frame's worth, or all of an answer's frames put together. */
    static final class RowSet {
        final List<String> columns;
        final List<List<Object>> rows;
        /** How many rows a write changed. */
        final long affected;
        /** With {@link Query#withTotal()}: the count before offset and limit; else null. */
        final Long total;

        RowSet(List<String> columns, List<List<Object>> rows, long affected, Long total) {
            this.columns = columns;
            this.rows = rows;
            this.affected = affected;
            this.total = total;
        }
    }
}
