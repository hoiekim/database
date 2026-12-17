package io.github.hoiekim.database.client;

import java.time.Duration;
import java.time.temporal.ChronoUnit;

/**
 * What a query made the server read: the answer of {@link Db#explain}.
 *
 * <p>A query reads the range it names, in order, and filters what that
 * gives; one that names none reads a range the server chose from its
 * filter, or the whole table. What can be wrong with either is that far
 * more is read than the query returns, and these figures say so, with the
 * way in that was taken.
 *
 * @param indexEntries entries read from indexes: those of an ordered
 *     index's range, the children a tree walk found, a search's hits
 * @param rowsRead rows read from tables: in key order, through an index,
 *     and by joins and subqueries
 * @param rowsReturned rows the query returned
 * @param took how long the server took over it
 * @param way the way into each table: the query's own if it named one,
 *     then each the server chose, for the query or for a join or subquery of
 *     it, marked {@code chosen}. For example {@code "mails" by index
 *     "mails_user_date", chosen}, or {@code "mails" by the whole table,
 *     chosen} where nothing fit
 */
public record Explained(long indexEntries, long rowsRead, long rowsReturned, Duration took, String way) {
    /** The columns of the answer, in order. */
    static final String[] COLUMNS = {"index_entries", "rows_read", "rows_returned", "micros", "way"};

    static Explained of(Rows rows) {
        if (rows.size() != 1 || !rows.columns().containsAll(java.util.List.of(COLUMNS))) {
            throw Db.unexpected("explain");
        }
        Row row = rows.get(0);
        long[] figures = new long[4];
        for (int i = 0; i < 4; i++) {
            Object value = row.get(COLUMNS[i]);
            if (!(value instanceof Long n)) {
                throw Db.unexpected("explain");
            }
            figures[i] = Math.max(0, n);
        }
        if (!(row.get(COLUMNS[4]) instanceof String way)) {
            throw Db.unexpected("explain");
        }
        return new Explained(figures[0], figures[1], figures[2], Duration.of(figures[3], ChronoUnit.MICROS), way);
    }
}
