# The Go client

A client for the database server, on the standard library alone: no
dependency to fetch, no cgo. Go 1.22 or later.

```sh
go get github.com/hoiekim/database/clients/go
```

```go
import database "github.com/hoiekim/database/clients/go"

ctx := context.Background()
db, err := database.Connect(ctx, "database://shop:secret@database:5454")
if err != nil {
	return err
}
defer db.Close()

err = db.CreateTableIfNotExists(ctx, database.NewTable("mails").
	Column(database.NewColumn("mail_id", database.TypeUUID).DefaultRandomUUID()).
	Column(database.NewColumn("user_id", database.TypeUUID)).
	Column(database.NewColumn("subject", database.TypeText).Default("")).
	Column(database.NewColumn("date", database.TypeTimestamp).DefaultNow()).
	Column(database.NewColumn("read", database.TypeBool).Default(false)).
	PrimaryKey("mail_id").
	Index(database.NewIndex("mails_user_date").On("user_id").OnDesc("date").On("mail_id")))

// The newest 50 mails of a user: 50 index entries read, 50 rows fetched.
page, err := db.Query(ctx, database.QueryTable("mails").Index("mails_user_date", database.KeyEq(userID)).Limit(50))
if err != nil {
	return err
}
for _, mail := range page.All() {
	fmt.Println(mail.Get("subject"), mail.Get("date"))
}

// Several statements as one, as if nothing else wrote while it ran.
var unread int64
err = db.Transaction(ctx, func(tx *database.Transaction) error {
	row, err := tx.QueryOne(ctx, database.QueryTable("mails").
		Index("mails_user_date", database.KeyEq(userID)).
		Select("n", database.Count().Filter(database.Col("read").Eq(false))))
	if err != nil {
		return err
	}
	unread = row.Get("n").(int64)
	_, err = tx.Update(ctx, database.UpdateTable("users").Key(userID).Set("unread", unread))
	return err
})
```

The vocabulary is the Rust client's, in Go's spelling: `docs/CLIENT.md`
describes what each piece means and how the things usually said in SQL
are said here. The bytes on the wire are `docs/PROTOCOL.md`. The
package `ast` holds what the builders build, as plain data: what a
query, a table or an expression is on the wire.

## What differs from the Rust client

- **Names are Go's:** exported, and a constructor is a function named
  for what it makes: `NewTable("t")`, `NewColumn("c", TypeInt)`,
  `NewIndex("i")`, `QueryTable("t")`, `QueryRow()`, `InsertInto("t")`,
  `UpdateTable("t")`, `DeleteFrom("t")`. `KeyRange::eq` and its kin are
  `KeyEq`, `KeyIs`, `KeyWithin`, `AllKeys` and `NewKeyRange`; the types
  are `TypeInt` and the rest, `ListType(t)` and `DecimalType(p, s)`.
  `and`, `or` and `not` of a list of conditions are `All(...)`,
  `Any(...)` and `Expr.Not()`. `Expr.Depth` and `Expr.Rank` are
  `Depth()` and `Rank()`.
- **Arithmetic is methods:** Go has no operators to give expressions, so
  `col("a") + 1` is `Col("a").Add(1)`, with `Sub`, `Mul`, `Div`, `Mod`
  and `Neg`.
- **Builders are values:** each method returns a new builder and leaves
  the one it was called on as it was, so a query kept in a variable can
  be narrowed twice.
- **It greets the server with protocol version 10** (`ProtocolVersion`),
  so it needs a server that speaks it: one released with summary indexes
  (`docs/CLIENT.md`, "Summary indexes") or since. An older server refuses the
  greeting with `CodeProtocolMismatch`, which `Connect` returns; the
  client does not fall back to an older version. Upgrade the server
  first: a server answers every older client as before.
- It sends none of the requests versions 3 to 9 added: no prepared
  statements or `param(n)`, no transaction that begins with its first
  statement in one request, no batches, no `explain`, none of the
  requests about roles, no `whole()` access (version 7), and none of
  the admin requests `base`, `archive`, `recover`, `hold`, `attach` and
  `detach` (versions 8 and 9). Held in the application's
  process, it has no `serial(work)` transaction (`docs/CLIENT.md`), which
  the Rust client takes from the process and not from a request. It does set and read a column's
  `KeepStart(bytes)` (`docs/CLIENT.md`, "Tables"), and makes and
  describes summary indexes (below).
- **Every call takes a `context.Context`.** A call waits until its
  context is done and no longer: the waits for a connection of the pool,
  for a connection to open and for an answer all end with it. A
  connection whose answer was not waited for is closed, and the server
  undoes what it held, so a transaction that a canceled context left
  midway is rolled back. The client's own limits (`ConnectTimeout`,
  `StatementTimeout`, `LockWait`) hold beside the context's.
- **A `Client` may be shared between goroutines;** it keeps a pool of
  connections (8 by default, `?pool=n` in the URL). A `Transaction` is
  used by one goroutine at a time.
- **A transaction is ended by its caller:** one begun with `Begin`
  (exclusive), `BeginOptimistic` or `BeginRead` holds a connection of
  the pool until `Commit` or `Rollback`. `Transaction(ctx, work)`
  commits if `work` returns nil and rolls back if it returns an error or
  panics, and is the one that runs `work` again after a conflict, as in
  the Rust client: twice beside other writers, then as the database's
  only writer. `Exclusive` and `Read` run `work` once.

```go
err := db.Exclusive(ctx, func(tx *database.Transaction) error {
	_, err := tx.Insert(ctx, database.InsertInto("audit").Set("action", "user.create"))
	return err
})

guard, err := db.Lock(ctx, "shop.migrate") // a named lock, held until Unlock
if err != nil {
	return err
}
defer guard.Unlock(ctx)
migrate(db)
```

## Summary indexes

A summary index keeps totals per group as rows change, so a grouped
aggregate costs its groups, not its rows (`docs/CLIENT.md`, "Summary
indexes"). It is made as the Rust client makes it: `On`, `OnEach` and
`Filter`, then `Summary(names, totals...)`, each total a
`Total(name, aggregate)` of `Count()`, `Count().Filter(..)`, `Sum(x)`,
`Min(x)` or `Max(x)`:

```go
byCustomer := database.NewIndex("orders_by_customer").
	On("customer").
	OnEach(database.Col("tags")).
	Filter(database.Col("amount").Ge(0)).
	Summary([]string{"customer", "tag"},
		database.Total("count", database.Count()),
		database.Total("unpaid", database.Count().Filter(database.Col("paid").Eq(false))),
		database.Total("total", database.Sum(database.Col("amount"))),
		database.Total("latest", database.Max(database.Col("placed"))))
err := db.CreateIndex(ctx, "orders", byCustomer) // or in the table: database.NewTable("orders")...Index(byCustomer)

// One row per group: customer, tag, count, unpaid, total, latest.
groups, err := db.Query(ctx, database.QueryTable("orders").Index("orders_by_customer", database.KeyEq("ann")))
```

`Describe` gives a summary index with its `Summary` set: its `Names`
and its `Totals`.

## Values

| Database | Go |
|---|---|
| NULL | `nil`, or a nil pointer |
| bool | `bool` |
| int (64-bit) | read: `int64`. Written: any integer type, or a `*big.Int`; one that does not fit 64 signed bits is refused |
| float | `float64` (`float32` is accepted) |
| decimal | `Decimal`, exact; at most 30 digits after the point |
| text | `string`, which must be UTF-8 |
| bytes | `[]byte` |
| uuid | `UUID` |
| timestamp | read: `time.Time` in UTC. Written: `time.Time`, or `Timestamp` |
| date | `Date` |
| json | read: `JSON`, the text the server stores. Written: `JSON`, or a map with string keys |
| list | read: `[]any`. Written: a slice or an array of any of these |

A pointer to any of these is written as what it points to. A value Go
holds that the database has no kind for, such as a struct, a channel or
a `time.Duration` (`Span(d)` is the expression for one), is refused
before anything is sent.

**Decimals** are `Decimal` values: `ParseDecimal("12.34")`,
`NewDecimal(1234, 2)` (the digits and how many of them are after the
point) and `DecimalFromBig`. A decimal keeps its scale: 5 read from a
column of scale 2 is `5.00`. `Rat` and `Cmp` compare them by value.

**Timestamps** are microseconds since 1970-01-01T00:00:00Z. A
`time.Time` written may be in any zone and is converted exactly, but
for the nanoseconds below a microsecond, which are dropped (towards the
past); one more than about 292,000 years from 1970 is refused.
`Timestamp(micros)` writes the microseconds as they are.

**Dates** are days since 1970-01-01, `Date(days)`: `NewDate(2026,
time.March, 5)`, or `DateOf(t)` for the day `t` falls on in its own
zone.

**JSON** must be told from text and from lists when written: `"x"` is
text and `[]int{1, 2}` is a list, so a JSON string or array is written
`JSON("\"x\"")`, or `JSONOf(value)`, which is what `encoding/json` makes
of any value. A map with string keys can only be JSON and needs no
wrapper. JSON comes back as the text the server keeps: compact, with
object keys ordered by length, then by bytes; `Decode` parses it. The
server keeps an integer inside JSON exactly from -2^63 to 2^64-1 and
reads a larger one as a float, so one beyond that is refused; written
as a float, with a point or an exponent, it is kept as a float.

## TLS

Without a setting a connection is in the clear, the password included,
which is right only on a network nobody else can listen on; a server
started with a certificate refuses such a connection unless it was told
`DATABASE_TLS=optional`. The settings go in the URL, or in the `TLS` of
a `Config`:

```go
// The server's certificate must be signed by an authority in this file, and by no other.
db, err := database.Connect(ctx, "database://shop:secret@database:5454?tls_ca=%2Fetc%2Fdatabase%2Fca.pem")
// Reached by an address, or by a name the certificate does not carry.
config := database.NewConfig("10.0.0.5", 5454, "shop", "secret")
config.TLS = &database.TLS{CA: "/etc/database/ca.pem", Name: "database.example.com"}
db, err = database.ConnectConfig(ctx, config)
// Signed by a public authority.
db, err = database.Connect(ctx, "database://shop:secret@database.example.com?tls=on")
```

| URL | `Config.TLS` | |
|---|---|---|
| `tls=on` | `&TLS{}` | TLS, the server verified against the system's certificate authorities |
| `tls_ca=<file>` | `&TLS{CA: ...}` | verified against the authorities in that PEM file, and no other |
| `tls_name=<name>` | `&TLS{Name: ...}` | the name or address the certificate must be for, where that is not the host |
| `tls=off` | `nil` | in the clear: the default |

`tls_ca` and `tls_name` turn TLS on by themselves, and `tls=off` beside
either is an invalid URL. A client that asks for TLS always verifies the
certificate and the name it is for: there is no setting that encrypts
without verifying, and no falling back to a connection in the clear. A
server that cannot be verified, or that serves no TLS, is an error of
code `CodeConnection` before the password is sent. Only TLS 1.3 is
spoken. The Rust client's `tls_cert`, which takes one exact certificate
for the server's, is not here.

## Errors

Everything the server refuses is a `*DbError`, with `Code` (an
`ErrorCode`), `Message`, and for the constraint errors `Constraint` and
`Table`; a connection that could not be opened, or was lost, is one of
code `CodeConnection`. A value the database has no kind for, or a
request the server would not read (one nested deeper than it reads, or
a number wider than its field), is an error that is not a `*DbError`,
returned before anything is sent.

```go
_, err := db.Insert(ctx, database.InsertInto("users").Set("email", email))
var e *database.DbError
if errors.As(err, &e) && e.Violates("users_email") {
	...
}
```

A request answered `CodeUnavailable` was not carried out, and its
connection is not kept: the database it was opened on was dropped,
restored over or moved to another server. The next request opens a new
connection to the same host, which in a cluster is the router and
finds the database where it now is (`docs/OPERATIONS.md`, "A
cluster").

## Administration

`db.Admin()` has `CreateDatabase`, `DropDatabase`, `SetPassword`,
`ListDatabases`, `Checkpoint`, `Check`, `Stats`, `Dump(ctx, out,
databases...)` and `Restore(ctx, source, replace)`; all but
`Checkpoint`, `Check`, `Stats` and a dump of the connection's own
database need the administrator's password
(`database.Connect(ctx, "database://<admin password>@host")`).

## Roles

A role of a database has a password of its own and rights on tables:
read, insert, update, delete, schema. A client connects as one by naming
it, with the role's password where the database's would be:

```go
db, err := database.Connect(ctx, "database://shop:<role password>@database:5454?role=reader")
// or, with a Config: config.Role = "reader", with the role's password as config.Password
```

A wrong password, the database's own password with a role named, and a
role that is not there are all refused at `Connect` with
`CodeAccessDenied`. A statement that needs a right the role lacks is a
`*DbError` with the same code, and a message that names the role and
the table: `role "reader" may not read table "orders"`. A revoke binds
the next statement of a client that is already connected.

This client cannot make a role or grant it anything: it does not send
those requests. Roles are made and
granted with the Rust client or on the server's command line (`database
role create|grant|revoke|drop ...`).

## In the application's process

The module `github.com/hoiekim/database/bindings/go` holds the database
in the application's own process and gives this client of it
(`bindings/go` in the repository). It does so with `Config.Connector`:
the connector opens a `Transport` for each of the client's connections,
which answers the frames the client writes as a server would, and the
address in the configuration is not used.

## Tests

```sh
cargo build -p hoie-database --features tls   # the integration tests start target/debug/database, and ask TLS of it
cd clients/go
go vet ./... && go test ./...
```

- `vectors_test.go`: every message of `protocol/fixtures/vectors.json`
  (the golden vectors, kept by the Rust crate's own tests) encodes to
  the same bytes here, every response in it decodes to what it
  describes, and damaged frames are errors, never a crash.
- `builders_test.go`: the builders say what the Rust builders say.
  Among them the summary index `databasetest.OrdersByTag`, which is the
  golden vector `request.ddl.create_index.summary`: the integration
  tests make it on a server, describe it back as sent, and read its
  totals after inserts, updates and deletes.
- `values_test.go`: Go values, URLs and rows, without a server.
- `integration_test.go`: every kind of request against a real server, in
  the clear and under TLS with the certificates of
  `protocol/fixtures/tls`, and connecting as a role (the roles themselves
  are made with the server binary's `database role` commands). Most of
  the tests are in the package `databasetest`, which runs them against
  any `Harness`; those here look inside the client at the frames it
  reads. Skipped if no server binary is found; `DATABASE_BIN` names one,
  and the tests fail if it is not there.

The package `databasetest` runs the same tests against the database
held in the test's process too, but for those about what only a server
has: `go test ./...` in `bindings/go` does, and needs no server. Go
cannot build a cgo module into this one's tests without making the
client depend on it, so with `DATABASE_TEST_EMBEDDED=1` the integration
tests here are skipped, with a message that says where they run
instead.
