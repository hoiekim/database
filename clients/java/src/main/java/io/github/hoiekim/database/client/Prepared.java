package io.github.hoiekim.database.client;

import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.Objects;
import java.util.concurrent.atomic.AtomicLong;

/**
 * A statement to run many times with different values, as a prepared
 * statement is in SQL. Where the values go it says {@link Expr#param
 * param(0)}, {@code param(1)}, and so on; {@link Db#execute} then runs it
 * with a value for each.
 *
 * <p>Each connection sends the statement to the server once, which keeps it
 * as it is decoded; after that only its number and the values travel. That
 * is most of what a small request costs either side, so it is worth doing
 * for whatever an application runs often: build each such statement once,
 * when the application starts, and keep it. The database held in the
 * application's own process (a {@link Connector}) keeps no statements:
 * there each run hands it the statement whole, which costs no more than
 * any other request does there.
 *
 * <pre>{@code
 * static final Prepared BY_TOKEN = new Prepared(Query.table("sessions")
 *         .index("sessions_token", KeyRange.eq(List.of(param(0))))
 *         .filter(col("expires_at").gt(now())));
 * ...
 * Optional<Row> session = db.execute(BY_TOKEN, List.of(tokenHash)).opt();
 * }</pre>
 *
 * <p>Immutable, and safe to share between threads. It belongs to no client
 * or connection, and may be used with any, inside a transaction or not.
 */
public final class Prepared {
    private static final AtomicLong NEXT = new AtomicLong(1);

    /** What connections know it by: unlike any other's in this process. */
    private final long id;
    private final Statement statement;
    private final Request request;

    public Prepared(Statement statement) {
        this.statement = Objects.requireNonNull(statement, "statement");
        this.request = request(statement);
        this.id = NEXT.getAndIncrement();
    }

    /** The statement it runs. */
    public Statement statement() {
        return statement;
    }

    /** The request that runs a statement as it is. */
    static Request request(Statement statement) {
        if (statement instanceof Query q) {
            return new Request(Codec.QUERY, q.spec());
        }
        if (statement instanceof Insert i) {
            return new Request(Codec.INSERT, i.spec());
        }
        if (statement instanceof Update u) {
            return new Request(Codec.UPDATE, u.spec());
        }
        return new Request(Codec.DELETE, ((Delete) Objects.requireNonNull(statement, "statement")).spec());
    }

    /**
     * The request that runs it with these values. The statement goes along;
     * a connection that has sent it before leaves it out. The request is
     * new each time, as a connection takes the statement out of it.
     *
     * @throws IllegalArgumentException if a value is one the database has
     *     no value for, as the value of an {@link Expr} would be
     */
    Request run(List<?> params) {
        // A copy, so that a list changed after the call changes nothing sent;
        // a list may hold nulls, which List.copyOf refuses.
        List<Object> values = Collections.unmodifiableList(new ArrayList<>(Objects.requireNonNull(params, "params")));
        Codec.Writer check = new Codec.Writer();
        for (Object value : values) {
            Codec.putValue(check, value);
        }
        return new Request(Codec.PREPARED, id, request, values);
    }

    long id() {
        return id;
    }

    @Override
    public String toString() {
        return "Prepared(" + id + ", " + statement + ")";
    }
}
