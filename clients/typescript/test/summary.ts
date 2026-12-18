// The summary index of the golden vector `request.ddl.create_index.summary`,
// built with this client's builders as protocol/tests/vectors.rs builds it
// with the Rust ones (`orders_by_tag`). `builders.test.ts` holds it to the
// vector's bytes, and `integration.test.ts` makes it on a server and reads
// it back, so that what this client makes is what the Rust client makes.

import { IndexDef, col, count, max, min, sum } from "../src/index.js";

export const ordersByTag = (): IndexDef =>
  new IndexDef("orders_by_tag")
    .on(["customer"])
    .onEach(col("tags"))
    .filter(col("amount").ge(0))
    .summary(
      ["customer", "tag"],
      [
        ["count", count()],
        ["unpaid", count().filter(col("paid").eq(false))],
        ["total", sum(col("amount"))],
        ["least", min(col("amount"))],
        ["most", max(col("amount"))],
      ],
    );
