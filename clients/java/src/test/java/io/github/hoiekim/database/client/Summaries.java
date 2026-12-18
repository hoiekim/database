package io.github.hoiekim.database.client;

import static io.github.hoiekim.database.client.Expr.col;
import static io.github.hoiekim.database.client.Expr.count;
import static io.github.hoiekim.database.client.Expr.max;
import static io.github.hoiekim.database.client.Expr.min;
import static io.github.hoiekim.database.client.Expr.sum;
import static io.github.hoiekim.database.client.IndexDef.total;

import java.util.List;

/**
 * The summary index of the golden vector
 * {@code request.ddl.create_index.summary}, built with this client's
 * builders as {@code protocol/tests/vectors.rs} builds it with the Rust
 * ones ({@code orders_by_tag}). {@link BuildersTest} holds it to the
 * vector's bytes, and {@link IntegrationTest} makes it on a server and
 * reads it back, so that what this client makes is what the Rust client
 * makes.
 */
final class Summaries {
    private Summaries() {}

    static IndexDef ordersByTag() {
        return new IndexDef("orders_by_tag")
                .on(List.of("customer"))
                .onEach(col("tags"))
                .filter(col("amount").ge(0))
                .summary(List.of("customer", "tag"), List.of(
                        total("count", count()),
                        total("unpaid", count().filter(col("paid").eq(false))),
                        total("total", sum(col("amount"))),
                        total("least", min(col("amount"))),
                        total("most", max(col("amount")))));
    }
}
