package io.github.hoiekim.database.client;

import io.github.hoiekim.database.client.Ast.ColumnSpec;
import io.github.hoiekim.database.client.Ast.ExprNode;
import java.util.List;
import java.util.Objects;

/**
 * A column that cannot be NULL and has no default, until told otherwise.
 * Immutable: a method returns a new one.
 */
public final class ColumnDef {
    private final ColumnSpec spec;

    public ColumnDef(String name, Type type) {
        this(new ColumnSpec(name, type, false, null, false));
    }

    /** A column made of its plain data. */
    public ColumnDef(ColumnSpec spec) {
        this.spec = Objects.requireNonNull(spec);
    }

    /** The plain data the wire carries. */
    public ColumnSpec spec() {
        return spec;
    }

    @Override
    public boolean equals(Object other) {
        return other instanceof ColumnDef c && c.spec.equals(spec);
    }

    @Override
    public int hashCode() {
        return spec.hashCode();
    }

    @Override
    public String toString() {
        return "ColumnDef(" + spec + ")";
    }

    public ColumnDef nullable() {
        return new ColumnDef(new ColumnSpec(spec.name(), spec.type(), true, spec.defaultValue(), spec.autoIncrement(),
                spec.keepStart()));
    }

    private ColumnDef withDefault(ExprNode value) {
        return new ColumnDef(new ColumnSpec(spec.name(), spec.type(), spec.nullable(), value, spec.autoIncrement(),
                spec.keepStart()));
    }

    /**
     * What an insert that leaves the column out stores: a constant, or an
     * expression evaluated per row. Named {@code default} in the Rust
     * client; that word is taken in Java.
     */
    public ColumnDef defaultValue(Object value) {
        return withDefault(Expr.node(value));
    }

    public ColumnDef defaultExpr(Expr expr) {
        return withDefault(expr.node());
    }

    public ColumnDef defaultNow() {
        return defaultExpr(Expr.now());
    }

    public ColumnDef defaultRandomUuid() {
        return defaultExpr(Expr.call(Func.RANDOM_UUID, List.of()));
    }

    /** An integer column that numbers rows. */
    public ColumnDef autoIncrement() {
        return new ColumnDef(new ColumnSpec(spec.name(), spec.type(), spec.nullable(), spec.defaultValue(), true,
                spec.keepStart()));
    }

    /**
     * Keeps the first {@code bytes} bytes of a large value in its row, for
     * a text or bytes column (at most 1,024): {@code left}, and
     * {@code substr} or {@code substrBytes} from the start, are then
     * answered from the row when what they ask for lies within those bytes.
     * Given when the column is created; the row grows by as much.
     */
    public ColumnDef keepStart(long bytes) {
        return new ColumnDef(new ColumnSpec(spec.name(), spec.type(), spec.nullable(), spec.defaultValue(),
                spec.autoIncrement(), bytes));
    }
}
