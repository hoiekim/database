package databasetest

import database "github.com/hoiekim/database/clients/go"

// OrdersByTag is the summary index of the golden vector
// request.ddl.create_index.summary, built with this client's builders as
// protocol/tests/vectors.rs builds it with the Rust ones (orders_by_tag).
// A test of the client holds it to the vector's bytes, and the suite
// makes it on a server and reads it back, so that what this client makes
// is what the Rust client makes.
func OrdersByTag() database.IndexDef {
	return database.NewIndex("orders_by_tag").
		On("customer").
		OnEach(database.Col("tags")).
		Filter(database.Col("amount").Ge(0)).
		Summary([]string{"customer", "tag"},
			database.Total("count", database.Count()),
			database.Total("unpaid", database.Count().Filter(database.Col("paid").Eq(false))),
			database.Total("total", database.Sum(database.Col("amount"))),
			database.Total("least", database.Min(database.Col("amount"))),
			database.Total("most", database.Max(database.Col("amount"))))
}
