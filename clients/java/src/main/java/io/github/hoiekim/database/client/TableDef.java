package io.github.hoiekim.database.client;

import io.github.hoiekim.database.client.Ast.Check;
import io.github.hoiekim.database.client.Ast.ForeignKey;
import io.github.hoiekim.database.client.Ast.TableSpec;
import java.util.List;
import java.util.Objects;

/** A table to create. Immutable: a method returns a new one. */
public final class TableDef {
    private final TableSpec spec;

    public TableDef(String name) {
        this(new TableSpec(name, List.of(), List.of(), List.of(), List.of(), List.of(), false));
    }

    /** A table made of its plain data. */
    public TableDef(TableSpec spec) {
        this.spec = Objects.requireNonNull(spec);
    }

    /** The plain data the wire carries. */
    public TableSpec spec() {
        return spec;
    }

    @Override
    public boolean equals(Object other) {
        return other instanceof TableDef t && t.spec.equals(spec);
    }

    @Override
    public int hashCode() {
        return spec.hashCode();
    }

    @Override
    public String toString() {
        return "TableDef(" + spec + ")";
    }

    public TableDef column(ColumnDef column) {
        return new TableDef(new TableSpec(spec.name(), Query.plus(spec.columns(), column.spec()), spec.primaryKey(),
                spec.indexes(), spec.foreignKeys(), spec.checks(), spec.isVolatile()));
    }

    public TableDef primaryKey(List<String> columns) {
        return new TableDef(new TableSpec(spec.name(), spec.columns(), columns, spec.indexes(), spec.foreignKeys(),
                spec.checks(), spec.isVolatile()));
    }

    public TableDef index(IndexDef index) {
        return new TableDef(new TableSpec(spec.name(), spec.columns(), spec.primaryKey(),
                Query.plus(spec.indexes(), index.spec()), spec.foreignKeys(), spec.checks(), spec.isVolatile()));
    }

    /** A unique index over plain columns. */
    public TableDef unique(String name, List<String> columns) {
        return index(new IndexDef(name).on(columns).unique());
    }

    /** A foreign key to the parent's primary key, named {@code <table>_<column>_fkey}. */
    public TableDef foreignKey(List<String> columns, String refTable, OnDelete onDelete) {
        return foreignKeyTo(columns, refTable, List.of(), onDelete);
    }

    /**
     * A foreign key to columns other than the primary key: they must be the
     * columns of a unique index of {@code refTable}.
     */
    public TableDef foreignKeyTo(List<String> columns, String refTable, List<String> refColumns, OnDelete onDelete) {
        String name = spec.name() + "_" + String.join("_", columns) + "_fkey";
        ForeignKey key = new ForeignKey(name, columns, refTable, refColumns, onDelete);
        return new TableDef(new TableSpec(spec.name(), spec.columns(), spec.primaryKey(), spec.indexes(),
                Query.plus(spec.foreignKeys(), key), spec.checks(), spec.isVolatile()));
    }

    /** A row is refused when this is false. NULL passes, as in SQL. */
    public TableDef check(String name, Object expr) {
        return new TableDef(new TableSpec(spec.name(), spec.columns(), spec.primaryKey(), spec.indexes(),
                spec.foreignKeys(), Query.plus(spec.checks(), new Check(name, Expr.node(expr))), spec.isVolatile()));
    }

    /**
     * A table whose rows need not survive a crash or a restart. Named
     * {@code volatile} in the Rust client; that word is taken in Java.
     */
    public TableDef volatileTable() {
        return new TableDef(new TableSpec(spec.name(), spec.columns(), spec.primaryKey(), spec.indexes(),
                spec.foreignKeys(), spec.checks(), true));
    }
}
