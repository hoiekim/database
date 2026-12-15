"""The summary index of the golden vector ``request.ddl.create_index.summary``,
built with this client's builders as ``protocol/tests/vectors.rs`` builds
it with the Rust ones (``orders_by_tag``). ``test_builders`` holds it to the
vector's bytes, and ``test_integration`` makes it on a server and reads it
back, so that what this client makes is what the Rust client makes."""

from __future__ import annotations

from hoie_database_client import IndexDef, col, count, max_, min_, sum_


def orders_by_tag() -> IndexDef:
    return (
        IndexDef("orders_by_tag")
        .on(["customer"])
        .on_each(col("tags"))
        .filter(col("amount").ge(0))
        .summary(
            ["customer", "tag"],
            [
                ("count", count()),
                ("unpaid", count().filter(col("paid").eq(False))),
                ("total", sum_(col("amount"))),
                ("least", min_(col("amount"))),
                ("most", max_(col("amount"))),
            ],
        )
    )
