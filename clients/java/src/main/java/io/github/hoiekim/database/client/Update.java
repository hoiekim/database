package io.github.hoiekim.database.client;

import io.github.hoiekim.database.client.Ast.Assign;
import io.github.hoiekim.database.client.Ast.QuerySpec;
import io.github.hoiekim.database.client.Ast.Select;
import io.github.hoiekim.database.client.Ast.UpdateSpec;
import java.util.ArrayList;
import java.util.List;
import java.util.Objects;

/**
 * Changes the rows a query finds. The query's table is the one updated;
 * its joins only help choose rows and supply values. Immutable: a method
 * returns a new one.
 */
public final class Update implements Statement {
    private final UpdateSpec spec;

    /** An update made of its plain data. */
    public Update(UpdateSpec spec) {
        this.spec = Objects.requireNonNull(spec);
    }

    /** The plain data the wire carries. */
    public UpdateSpec spec() {
        return spec;
    }

    @Override
    public boolean equals(Object other) {
        return other instanceof Update u && u.spec.equals(spec);
    }

    @Override
    public int hashCode() {
        return spec.hashCode();
    }

    @Override
    public String toString() {
        return "Update(" + spec + ")";
    }

    private Update rows(QuerySpec rows) {
        return new Update(new UpdateSpec(rows, spec.set(), spec.returning()));
    }

    /** The rows a query finds. */
    public static Update rows(Query rows) {
        return new Update(new UpdateSpec(rows.spec(), List.of(), List.of()));
    }

    /**
     * Starts an update against {@code name}. Choose a way in ({@code key},
     * {@code keys}, {@code range}, {@code index}, {@code indexRanges},
     * {@code whole}, or {@code planned}) to obtain an {@link Update}.
     */
    public static TableUpdate table(String name) {
        return new TableUpdate(name, null);
    }

    public Update key(List<?> key) {
        return rows(new Query(spec.rows()).key(key).spec());
    }

    public Update range(KeyRange range) {
        return rows(new Query(spec.rows()).range(range).spec());
    }

    public Update index(String index, KeyRange range) {
        return rows(new Query(spec.rows()).index(index, range).spec());
    }

    public Update filter(Object condition) {
        return rows(new Query(spec.rows()).filter(condition).spec());
    }

    public Update set(String column, Object value) {
        return new Update(new UpdateSpec(spec.rows(), Query.plus(spec.set(), new Assign(column, Expr.node(value))),
                spec.returning()));
    }

    /** Returns these columns of each row updated, as they are after the update, named by their last part. */
    public Update returning(List<String> columns) {
        List<Select> all = new ArrayList<>(spec.returning());
        all.addAll(Query.selectColumns(columns, true));
        return new Update(new UpdateSpec(spec.rows(), spec.set(), all));
    }

    public Update returningExpr(String name, Object expr) {
        return new Update(new UpdateSpec(spec.rows(), spec.set(),
                Query.plus(spec.returning(), new Select(name, Expr.node(expr)))));
    }

    public Update returningAll() {
        return new Update(new UpdateSpec(spec.rows(), spec.set(), Query.ALL_COLUMNS));
    }
}
