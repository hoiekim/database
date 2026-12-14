// The summary index of the golden vector `request.ddl.create_index.summary`,
// built with this client's builders as protocol/tests/vectors.rs builds it
// with the Rust ones (`orders_by_tag`). BuildersTests holds it to the
// vector's bytes, and IntegrationTests makes it on a server and reads it
// back, so that what this client makes is what the Rust client makes.

using static Hoie.Database.Client.Expr;

namespace Hoie.Database.Client.Tests;

internal static class Summary
{
    public static IndexDef OrdersByTag() =>
        new IndexDef("orders_by_tag")
            .On(["customer"])
            .OnEach(Col("tags"))
            .Filter(Col("amount").Ge(0))
            .Summary(
                ["customer", "tag"],
                [
                    ("count", Count()),
                    ("unpaid", Count().Filter(Col("paid").Eq(false))),
                    ("total", Sum(Col("amount"))),
                    ("least", Min(Col("amount"))),
                    ("most", Max(Col("amount"))),
                ]);
}
