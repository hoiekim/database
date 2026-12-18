package io.github.hoiekim.database.client;

import io.github.hoiekim.database.client.Ast.ExprNode;
import io.github.hoiekim.database.client.Ast.IndexKey;
import io.github.hoiekim.database.client.Ast.IndexSpec;
import io.github.hoiekim.database.client.Ast.Summary;
import io.github.hoiekim.database.client.Ast.TextField;
import io.github.hoiekim.database.client.Ast.Total;
import java.util.List;
import java.util.Objects;

/**
 * An index: ordered keys, full text, or a summary. Immutable: a method
 * returns a new one.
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
                spec.unique(), spec.filter(), spec.textConfig(), spec.textFields(), spec.summary()));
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
        return new IndexDef(new IndexSpec(spec.name(), spec.keys(), true, spec.filter(), spec.textConfig(), spec.textFields(),
                spec.summary()));
    }

    /** Makes the index partial: only rows for which this is true. */
    public IndexDef filter(Object condition) {
        return new IndexDef(new IndexSpec(spec.name(), spec.keys(), spec.unique(), Expr.node(condition),
                spec.textConfig(), spec.textFields(), spec.summary()));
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

    /** A total a summary index keeps for each group, read under {@code name}. */
    public static Total total(String name, Object aggregate) {
        return new Total(name, Expr.node(aggregate));
    }

    /**
     * Makes this a summary index: one entry per distinct value of its keys
     * (a group), holding {@code totals} of the rows under it that pass its
     * filter, kept by every write. A query that names it reads one row per
     * group, whose columns are the keys under {@code names}, then each
     * total under its own name. A total is {@code count()},
     * {@code count(x)}, {@code sum(x)}, {@code min(x)} or {@code max(x)},
     * each with an optional {@code .filter(..)}:
     * {@code on(List.of("customer")).summary(List.of("customer"), List.of(total("count", count()),
     * total("unpaid", count().filter(col("paid").eq(false))), total("total", sum(col("amount")))))}.
     */
    public IndexDef summary(List<String> names, List<Total> totals) {
        return new IndexDef(new IndexSpec(spec.name(), spec.keys(), spec.unique(), spec.filter(), null, List.of(),
                new Summary(names, totals)));
    }
}
