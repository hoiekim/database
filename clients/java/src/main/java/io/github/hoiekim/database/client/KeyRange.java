package io.github.hoiekim.database.client;

import io.github.hoiekim.database.client.Ast.BoundSpec;
import io.github.hoiekim.database.client.Ast.ExprNode;
import io.github.hoiekim.database.client.Ast.KeyRangeSpec;
import java.util.ArrayList;
import java.util.List;
import java.util.Objects;

/**
 * A span of keys. Each bound is a prefix of the key: with an index on
 * {@code (user_id, date)}, {@code KeyRange.eq(List.of(u))} is every entry of
 * that user.
 *
 * <p>A bound that holds a NULL names no key, so the range is empty; to read
 * the rows whose key is NULL, say so with {@link #is} or {@link #nulls()}.
 */
public final class KeyRange {
    private final KeyRangeSpec spec;

    /** A range made of its plain data. */
    public KeyRange(KeyRangeSpec spec) {
        this.spec = Objects.requireNonNull(spec);
    }

    /** The plain data the wire carries. */
    public KeyRangeSpec spec() {
        return spec;
    }

    /** Every key. */
    public static KeyRange all() {
        return new KeyRange(new KeyRangeSpec(Bound.UNBOUNDED, Bound.UNBOUNDED, false));
    }

    /** Every key that starts with these values. */
    public static KeyRange eq(List<?> prefix) {
        BoundSpec bound = new BoundSpec(BoundSpec.Kind.INCLUDED, Expr.nodes(prefix));
        return new KeyRange(new KeyRangeSpec(bound, bound, false));
    }

    /**
     * Like {@link #eq}, but a NULL among the values finds the keys that are
     * NULL there: SQL's {@code IS NOT DISTINCT FROM}.
     */
    public static KeyRange is(List<?> prefix) {
        return eq(prefix).nulls();
    }

    /** The keys between two bounds. Named {@code new} in the Rust client. */
    public static KeyRange of(BoundSpec lower, BoundSpec upper) {
        return new KeyRange(new KeyRangeSpec(lower, upper, false));
    }

    /** Keys starting with {@code prefix}, whose next part lies between the two bounds. */
    public static KeyRange within(List<?> prefix, BoundSpec lower, BoundSpec upper) {
        List<ExprNode> values = Expr.nodes(prefix);
        return new KeyRange(new KeyRangeSpec(extend(values, lower), extend(values, upper), false));
    }

    private static BoundSpec extend(List<ExprNode> values, BoundSpec bound) {
        if (bound.kind() == BoundSpec.Kind.UNBOUNDED) {
            return values.isEmpty() ? bound : new BoundSpec(BoundSpec.Kind.INCLUDED, values);
        }
        List<ExprNode> all = new ArrayList<>(values);
        all.addAll(bound.values());
        return new BoundSpec(bound.kind(), all);
    }

    /** Makes a NULL in a bound stand for the keys that are NULL, instead of emptying the range. */
    public KeyRange nulls() {
        return new KeyRange(new KeyRangeSpec(spec.lower(), spec.upper(), true));
    }

    @Override
    public boolean equals(Object other) {
        return other instanceof KeyRange k && k.spec.equals(spec);
    }

    @Override
    public int hashCode() {
        return spec.hashCode();
    }

    @Override
    public String toString() {
        return "KeyRange(" + spec + ")";
    }
}
