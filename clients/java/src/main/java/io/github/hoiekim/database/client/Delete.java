package io.github.hoiekim.database.client;

import io.github.hoiekim.database.client.Ast.DeleteSpec;
import io.github.hoiekim.database.client.Ast.QuerySpec;
import io.github.hoiekim.database.client.Ast.Select;
import java.util.ArrayList;
import java.util.List;
import java.util.Objects;

/** Removes the rows a query finds from the query's table. Immutable: a method returns a new one. */
public final class Delete implements Statement {
    private final DeleteSpec spec;

    /** A delete made of its plain data. */
    public Delete(DeleteSpec spec) {
        this.spec = Objects.requireNonNull(spec);
    }

    /** The plain data the wire carries. */
    public DeleteSpec spec() {
        return spec;
    }

    @Override
    public boolean equals(Object other) {
        return other instanceof Delete d && d.spec.equals(spec);
    }

    @Override
    public int hashCode() {
        return spec.hashCode();
    }

    @Override
    public String toString() {
        return "Delete(" + spec + ")";
    }

    private Delete rows(QuerySpec rows) {
        return new Delete(new DeleteSpec(rows, spec.returning()));
    }

    /** The rows a query finds. */
    public static Delete rows(Query rows) {
        return new Delete(new DeleteSpec(rows.spec(), List.of()));
    }

    /**
     * Starts a delete against {@code table}. Choose a way in ({@code key},
     * {@code keys}, {@code range}, {@code index}, {@code indexRanges},
     * {@code whole}, or {@code planned}) to obtain a {@link Delete}.
     */
    public static TableDelete from(String table) {
        return new TableDelete(table, null);
    }

    public Delete key(List<?> key) {
        return rows(new Query(spec.rows()).key(key).spec());
    }

    public Delete range(KeyRange range) {
        return rows(new Query(spec.rows()).range(range).spec());
    }

    public Delete index(String index, KeyRange range) {
        return rows(new Query(spec.rows()).index(index, range).spec());
    }

    public Delete filter(Object condition) {
        return rows(new Query(spec.rows()).filter(condition).spec());
    }

    /** Returns these columns of each row deleted, named as given. */
    public Delete returning(List<String> columns) {
        List<Select> all = new ArrayList<>(spec.returning());
        all.addAll(Query.selectColumns(columns, false));
        return new Delete(new DeleteSpec(spec.rows(), all));
    }

    public Delete returningExpr(String name, Object expr) {
        return new Delete(new DeleteSpec(spec.rows(), Query.plus(spec.returning(), new Select(name, Expr.node(expr)))));
    }

    public Delete returningAll() {
        return new Delete(new DeleteSpec(spec.rows(), Query.ALL_COLUMNS));
    }
}
