package io.github.hoiekim.database.client;

import io.github.hoiekim.database.client.Ast.ExprNode;
import io.github.hoiekim.database.client.Ast.IndexKey;
import io.github.hoiekim.database.client.Ast.IndexSpec;
import io.github.hoiekim.database.client.Ast.TextField;
import java.util.List;
import java.util.Objects;

/**
 * An index: ordered keys, or full text. Immutable: a method returns a new
 * one.
 */
public final class IndexDef {
    private final IndexSpec spec;

    public IndexDef(String name) {
        this(new IndexSpec(name, List.of(), false, null, null, List.of()));
    }

    /** An index made of its plain data. */
    public IndexDef(IndexSpec spec) {
        this.spec = Objects.requireNonNull(spec);
    }

    /** The plain data the wire carries. */
    public IndexSpec spec() {
        return spec;
    }

    @Override
    public boolean equals(Object other) {
        return other instanceof IndexDef i && i.spec.equals(spec);
    }

    @Override
    public int hashCode() {
        return spec.hashCode();
    }

    @Override
    public String toString() {
        return "IndexDef(" + spec + ")";
    }

    private IndexDef key(ExprNode expr, boolean desc, boolean each) {
        return new IndexDef(new IndexSpec(spec.name(), Query.plus(spec.keys(), new IndexKey(expr, desc, each)),
                spec.unique(), spec.filter(), spec.textConfig(), spec.textFields()));
    }

    /** Adds plain columns as keys, ascending. */
    public IndexDef on(List<String> columns) {
        IndexDef out = this;
        for (String column : columns) {
            out = out.key(Expr.col(column).node(), false, false);
        }
        return out;
    }

    /** Adds an expression as a key. */
    public IndexDef onExpr(Object expr) {
        return key(Expr.node(expr), false, false);
    }

    /** Adds a column as a key, descending. */
    public IndexDef onDesc(String column) {
        return key(Expr.col(column).node(), true, false);
    }

    /** Adds a list-valued expression as a key, indexing the row once under each distinct item. */
    public IndexDef onEach(Object expr) {
        return key(Expr.node(expr), false, true);
    }

    public IndexDef unique() {
        return new IndexDef(new IndexSpec(spec.name(), spec.keys(), true, spec.filter(), spec.textConfig(), spec.textFields()));
    }

    /** Makes the index partial: only rows for which this is true. */
    public IndexDef filter(Object condition) {
        return new IndexDef(new IndexSpec(spec.name(), spec.keys(), spec.unique(), Expr.node(condition),
                spec.textConfig(), spec.textFields()));
    }

    /** One text a full-text index reads, with the weight a match in it counts for. */
    public static TextField field(Object expr, double weight) {
        return new TextField(Expr.node(expr), weight);
    }

    /**
     * Makes this a full-text index over the given text expressions, each
     * with the weight a match in it counts for:
     * {@code fullText(TextConfig.ENGLISH, List.of(field(col("subject"), 2.0), field(col("body"), 1.0)))}.
     */
    public IndexDef fullText(TextConfig config, List<TextField> fields) {
        return new IndexDef(new IndexSpec(spec.name(), spec.keys(), spec.unique(), spec.filter(),
                Objects.requireNonNull(config), fields));
    }
}
