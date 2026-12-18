package io.github.hoiekim.database.client;

import io.github.hoiekim.database.client.Ast.OrderSpec;
import java.util.Objects;

/** One key of an {@link Query#orderBy}: {@code col("date").desc().nullsLast()}. */
public final class Order {
    private final OrderSpec spec;

    /** An order made of its plain data. */
    public Order(OrderSpec spec) {
        this.spec = Objects.requireNonNull(spec);
    }

    /** The plain data the wire carries. */
    public OrderSpec spec() {
        return spec;
    }

    public Order nullsLast() {
        return new Order(new OrderSpec(spec.expr(), spec.desc(), true));
    }

    public Order nullsFirst() {
        return new Order(new OrderSpec(spec.expr(), spec.desc(), false));
    }

    static OrderSpec of(Object value) {
        if (value instanceof Order o) {
            return o.spec;
        }
        if (value instanceof OrderSpec s) {
            return s;
        }
        return new OrderSpec(Expr.node(value), false, null);
    }

    @Override
    public boolean equals(Object other) {
        return other instanceof Order o && o.spec.equals(spec);
    }

    @Override
    public int hashCode() {
        return spec.hashCode();
    }

    @Override
    public String toString() {
        return "Order(" + spec + ")";
    }
}
