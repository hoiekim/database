package io.github.hoiekim.database.client;

import io.github.hoiekim.database.client.Ast.Assign;
import io.github.hoiekim.database.client.Ast.ExprNode;
import io.github.hoiekim.database.client.Ast.InsertSpec;
import io.github.hoiekim.database.client.Ast.OnConflictSpec;
import io.github.hoiekim.database.client.Ast.QuerySpec;
import io.github.hoiekim.database.client.Ast.Select;
import java.util.ArrayList;
import java.util.List;
import java.util.Objects;

/**
 * An insert: {@code Insert.into("users").set("name", "ann")}. Immutable: a
 * method returns a new one.
 */
public final class Insert implements Statement {
    private final InsertSpec spec;

    /** An insert made of its plain data. */
    public Insert(InsertSpec spec) {
        this.spec = Objects.requireNonNull(spec);
    }

    /** The plain data the wire carries. */
    public InsertSpec spec() {
        return spec;
    }

    @Override
    public boolean equals(Object other) {
        return other instanceof Insert i && i.spec.equals(spec);
    }

    @Override
    public int hashCode() {
        return spec.hashCode();
    }

    @Override
    public String toString() {
        return "Insert(" + spec + ")";
    }

    private Insert with(List<String> columns, List<List<ExprNode>> rows, QuerySpec query, OnConflictSpec onConflict,
            List<Select> returning) {
        return new Insert(new InsertSpec(spec.table(), columns, rows, query, onConflict, returning));
    }

    public static Insert into(String table) {
        return new Insert(new InsertSpec(table, List.of(), List.of(), null, OnConflictSpec.FAIL_ON_CONFLICT, List.of()));
    }

    /** The columns the rows give values for. The rest take their defaults. */
    public Insert columns(List<String> names) {
        return with(names, spec.rows(), spec.query(), spec.onConflict(), spec.returning());
    }

    /** Adds a row, its values in the order of {@link #columns}. */
    public Insert values(List<?> row) {
        if (spec.query() != null) {
            return with(spec.columns(), List.of(Expr.nodes(row)), null, spec.onConflict(), spec.returning());
        }
        return with(spec.columns(), Query.plus(spec.rows(), Expr.nodes(row)), null, spec.onConflict(), spec.returning());
    }

    /** Sets one column of a single-row insert. */
    public Insert set(String column, Object value) {
        List<String> columns = Query.plus(spec.columns(), column);
        if (spec.query() != null) {
            return with(columns, List.of(List.of(Expr.node(value))), null, spec.onConflict(), spec.returning());
        }
        List<List<ExprNode>> rows = new ArrayList<>(spec.rows());
        List<ExprNode> first = rows.isEmpty() ? List.of() : rows.get(0);
        List<ExprNode> row = Query.plus(first, Expr.node(value));
        if (rows.isEmpty()) {
            rows.add(row);
        } else {
            rows.set(0, row);
        }
        return with(columns, rows, null, spec.onConflict(), spec.returning());
    }

    /** One row per row of the query, its columns in order. */
    public Insert fromQuery(Query query) {
        return with(spec.columns(), List.of(), query.spec(), spec.onConflict(), spec.returning());
    }

    /** Skips a row that breaks any unique index. */
    public Insert onConflictDoNothing() {
        return with(spec.columns(), spec.rows(), spec.query(),
                new OnConflictSpec(OnConflictSpec.Kind.SKIP, null, List.of(), null), spec.returning());
    }

    /** Skips a row that conflicts on the named unique index. */
    public Insert onConflictDoNothingOn(String index) {
        return with(spec.columns(), spec.rows(), spec.query(),
                new OnConflictSpec(OnConflictSpec.Kind.SKIP, index, List.of(), null), spec.returning());
    }

    /**
     * On a conflict with the named unique index ({@link Query#PRIMARY} for
     * the primary key), update the existing row instead.
     */
    public Insert onConflictUpdate(String index) {
        return with(spec.columns(), spec.rows(), spec.query(),
                new OnConflictSpec(OnConflictSpec.Kind.UPDATE, index, List.of(), null), spec.returning());
    }

    private Insert conflictUpdate(List<Assign> set, ExprNode filter) {
        OnConflictSpec c = spec.onConflict();
        if (c.kind() != OnConflictSpec.Kind.UPDATE) {
            return this;
        }
        return with(spec.columns(), spec.rows(), spec.query(), new OnConflictSpec(c.kind(), c.target(), set, filter),
                spec.returning());
    }

    /** In the conflict update: assign a column. Without {@link #onConflictUpdate}, no change. */
    public Insert update(String column, Object value) {
        return conflictUpdate(Query.plus(spec.onConflict().set(), new Assign(column, Expr.node(value))),
                spec.onConflict().filter());
    }

    /** In the conflict update: take the proposed values for these columns. Without {@link #onConflictUpdate}, no change. */
    public Insert updateExcluded(List<String> columns) {
        List<Assign> set = new ArrayList<>(spec.onConflict().set());
        for (String c : columns) {
            set.add(new Assign(c, new Ast.Excluded(c)));
        }
        return conflictUpdate(set, spec.onConflict().filter());
    }

    /**
     * In the conflict update: only update when this holds for the existing
     * row. Without {@link #onConflictUpdate}, no change.
     */
    public Insert updateWhere(Object condition) {
        return conflictUpdate(spec.onConflict().set(), Expr.node(condition));
    }

    /** Returns these columns of each row inserted, named as given. */
    public Insert returning(List<String> columns) {
        List<Select> all = new ArrayList<>(spec.returning());
        all.addAll(Query.selectColumns(columns, false));
        return with(spec.columns(), spec.rows(), spec.query(), spec.onConflict(), all);
    }

    public Insert returningExpr(String name, Object expr) {
        return with(spec.columns(), spec.rows(), spec.query(), spec.onConflict(),
                Query.plus(spec.returning(), new Select(name, Expr.node(expr))));
    }

    /** Returns every column of each row, as SQL's {@code RETURNING *}. */
    public Insert returningAll() {
        return with(spec.columns(), spec.rows(), spec.query(), spec.onConflict(), Query.ALL_COLUMNS);
    }
}
