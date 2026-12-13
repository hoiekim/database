package io.github.hoiekim.database.client;

import io.github.hoiekim.database.client.Ast.BoundSpec;
import java.util.List;

/** One end of a key range: a prefix of the key. */
public final class Bound {
    private Bound() {}

    /** No end: the range goes on as far as the keys do. */
    public static final BoundSpec UNBOUNDED = new BoundSpec(BoundSpec.Kind.UNBOUNDED, List.of());

    /** Keys from (or up to) this prefix, those starting with it included. */
    public static BoundSpec included(List<?> values) {
        return new BoundSpec(BoundSpec.Kind.INCLUDED, Expr.nodes(values));
    }

    /** Keys after (or before) this prefix, those starting with it excluded. */
    public static BoundSpec excluded(List<?> values) {
        return new BoundSpec(BoundSpec.Kind.EXCLUDED, Expr.nodes(values));
    }
}
