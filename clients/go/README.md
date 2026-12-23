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
are said here. `QueryTable`, `UpdateTable` and `DeleteFrom` return a
`TableQuery`, `TableUpdate` or `TableDelete` that will not compile
until an access method (`Key`, `Range`, `Index`, `Search`, `Ancestors`,
`Descendants`, `Whole`, or `Planned`) is chosen; when adding this
client to an application, also add the recommended review rule in
`docs/CLIENT.md` ("Preventing accidental full-table scans") to flag
`Whole()`, `Planned()`, and unbounded `All()` ranges on large tables.
The bytes on the wire are `docs/PROTOCOL.md`. The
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
- **It greets the server with protocol version 11** (`ProtocolVersion`),
  so it needs a server that speaks it: one released with sharded databases
  (`docs/CLIENT.md`, "A sharded database") or since. An older server refuses the
  greeting with `CodeProtocolMismatch`, which `Connect` returns; the
  client does not fall back to an older version. Upgrade the server
  first: a server answers every older client as before.
- **A transaction of a sharded database goes through the server the
  client is connected to,** which sends each of its statements on to its
  shard: one round trip more inside the cluster, where the Rust client
  begins the transaction on each shard itself. A statement outside a
  transaction that is for one shard goes straight to that shard, as in
  the Rust client (below). Nothing else differs (`docs/CLIENT.md`, "A
  sharded database").
- `Serial(ctx, work)` begins a serial transaction on a directory held
  in the application's process, and is `Exclusive` over a server
  (`docs/CLIENT.md`).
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
  the pool until `Commit` or `Rollback`, and exists on the server when
  the call returns. `Transaction(ctx, work)` commits if `work` returns
  nil and rolls back if it returns an error or panics, and is the one
  that runs `work` again after a conflict, as in the Rust client: up to
  `Config.OptimisticRuns` times beside other writers (2 unless set,
  `?optimistic_runs=n` in the URL, 0 to take the write lock from the
  start), then as the database's only writer; and while more than a
  third of the client's transactions conflict on their first run, one
  that conflicts goes to the lock at once, and only one in eight is
  run beside the others first (`docs/CLIENT.md`, "Transactions").
  `Exclusive` and `Read` run `work` once. `Transaction`, `Exclusive`
  and `Read` send nothing until `work` runs a statement, and the begin
  travels with that statement in one request; one that runs none costs
  nothing. The zero value of `OptimisticRuns` in a `Config` built by
  hand is 0: `NewConfig` and `ParseURL` give the default.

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

## Prepared statements, batches and explain

```go
byToken := database.NewPrepared(database.QueryTable("sessions").Key(database.Param(0)))
session, err := db.Execute(ctx, byToken, token) // sent whole the first time, by its number after

results, err := db.Batch(ctx, database.NewBatch().
	Add(database.UpdateTable("accounts").Key(1).Set("balance", database.Col("balance").Sub(10)).Filter(database.Col("balance").Ge(10))).
	Expect(1). // or nothing of the batch takes effect: CodeUnmet
	Add(database.UpdateTable("accounts").Key(2).Set("balance", database.Col("balance").Add(10))).
	AddPrepared(logTransfer, 1, 2, 10))

cost, err := db.Explain(ctx, database.QueryTable("mails").Planned().Filter(database.Col("user_id").Eq(user)).Limit(50))
fmt.Println(cost.IndexEntries, cost.RowsRead, cost.RowsReturned, cost.Took, cost.Way)
```

- A `Prepared` is made of a `Query`, an `Insert`, an `Update` or a
  `Delete` (each a `Statement`), with `Param(n)` where a value is given
  each time it runs. `Execute` runs it, on a client or in a
  transaction; `ExplainPrepared` explains it with the values given.
  Each connection remembers which statements the server keeps for it
  and sends those by their number; one the server let go of meanwhile
  is sent again whole by the client itself, so `CodeNotPrepared` is
  never seen. The database held in the application's own process (a
  `Connector`) keeps no statements: each run hands it the statement
  whole.
- A `Batch` is a value, as the builders are: `Add`, `AddPrepared` and
  `Expect` return a new batch. `db.Batch` sends it as one transaction
  in one request and returns one `*Rows` for each statement; an empty
  batch sends nothing.
- `Explain` takes a query only. `Way` says how the query reached its
  rows, and `, chosen` where it named none and the server chose.
  `Query.Whole()` asks for every row of the table, whatever the filter.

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
| `tls_cert=<file>` | `&TLS{Cert: ...}` | the server's certificate must be exactly the first one in that PEM file, whoever signed it and whatever name it carries: for a server whose certificate signs itself |
| `tls_name=<name>` | `&TLS{Name: ...}` | the name or address the certificate must be for, where that is not the host |
| `tls=off` | `nil` | in the clear: the default |

`tls_ca`, `tls_cert` and `tls_name` turn TLS on by themselves; `tls=off`
beside any of them, and `tls_ca` beside `tls_cert`, are invalid URLs.
A client that asks for TLS always verifies the certificate (and, but
for `tls_cert`, the name it is for): there is no setting that encrypts
without verifying, and no falling back to a connection in the clear. A
server that cannot be verified, or that serves no TLS, is an error of
code `CodeConnection` before the password is sent. Only TLS 1.3 is
spoken.

The files and names are read as the Rust client reads them, with
`tls=on` as with `tls_ca` but in one thing: a server's certificate that
did not issue itself, put among the system's authorities beside the one
that issued it, is refused under `tls=on` (Go looks no further than a
certificate the authorities hold) where `tls_ca` takes it; remove it
from them, or give its authority as `tls_ca`. Each certificate of a
`tls_ca` file (or of the system's authorities) is taken as the issuer of
one in the chain the server sends, so an intermediate authority alone
will do, and the server's own certificate will not unless it is its own
issuer (named as its own issuer and signed with its own key), and even
then it is asked all that the server's certificate is. The name is
looked for only among the certificate's DNS names and addresses, never
its common name, and a `*` stands for one whole leftmost label
(`*.example.com`, never `d*.example.com`). A certificate that says what
it may be used for, the server's own or one above it but the authority
given, must name serverAuth itself: one for any use
(anyExtendedKeyUsage), for Server Gated Cryptography, or whose list
names no use, will not do. The names an authority may vouch for
(nameConstraints) are kept, the given authority's as an intermediate's;
a server's certificate that is its own authority and carries them is
refused, as Go would not hold it to them. The server's certificate may
not be an authority's (CA:TRUE), and it and each one above it but the
authority given must be of version 3, carry no extension marked critical
but keyUsage, subjectAltName, basicConstraints, nameConstraints,
cRLDistributionPoints and extendedKeyUsage, and be signed with RSA
(PKCS#1 or PSS) with SHA-256, 384 or 512, ECDSA with SHA-256 or 384, or
Ed25519, by a key, the authority's too, that is RSA of 2048 to 8192 bits
with an odd exponent of 3 to 2^33-1 (each integer written in the fewest
bytes, never negative), P-256 or P-384 (its point written in full), or
Ed25519; and at most six authorities may stand between it and the one
given. A chain in which any certificate, the authority given included,
has one of the keys webpki distrusts (those of eMudhra's G3
authorities) is refused. Of a PEM file only its certificates are read, so one
that holds a key as well will do; one with none is an error of code
`CodeConnection`. So is an empty name (no host, or the URL's host `[]`,
and no `tls_name`), with any of the TLS settings, before anything is
dialed.

An application on the server's own host can connect through the
server's Unix domain socket (its `DATABASE_SOCKET`) instead of TCP:
`?socket=/run/database/database.sock` in the URL, or `Config.Socket`.
The host and port are then not used. A socket never leaves the host and
is not encrypted, so a socket and TLS together are refused.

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

On a server with an archive (`DATABASE_ARCHIVE`, `docs/OPERATIONS.md`),
`Base(ctx, databases...)` writes a copy of each named database's data
file to it, `Archive(ctx, history, commits)` reports what it holds (with
each commit's position where `commits` is set), and `Recover(ctx, from,
moment, target, replace, password)` makes `target` what the history
`from` held at a moment: `MomentEnd()` (the zero `Moment` too),
`MomentTime(timestamp)` or `MomentPosition(generation, offset)`, as
`Archive` lists them.

`database.MoveDatabase(ctx, source, destination, name)` moves a
database between two servers that share nothing, given a client on each
with its administrator's password, and returns the bytes moved. It
leaves the database on the source, and nothing at the destination, if
anything fails before the destination has been sent the end of the
restore. After that, a lost connection to either server is reported as
not known, with what to look at, and a move cut off may leave it on
both, the source's then taking writes again and being the one to keep.
`Admin().Hold(ctx, name)` is its first step by itself, a `*Held` whose
`Release` lets the database take writes again. `Attach(ctx, name,
force)` and `Detach(ctx, name)` ask a server of a cluster to have a
database or to let it go. A server built without its `cluster` feature
refuses all three, and one that is not one of a cluster refuses the
last two, with `CodeInvalidRequest`.

`Admin().CreateShardedDatabase(ctx, name, password, shards)` asks a
server of a cluster for a sharded database of `shards` shards, a power
of two from 1 to 1024, and `CreateShardedDatabaseIfNotExists` for one
unless the name is taken (`docs/CLIENT.md`, "A sharded database"). A
client connects to it by its name, as to any database, and makes each
table saying how it is split:

```go
err := admin.Admin().CreateShardedDatabase(ctx, "shop", "<password>", 16)
db, err := database.Connect(ctx, "database://shop:<password>@router:5454")
err = db.CreateShardedTable(ctx, orders, "customer") // split by the first column of its primary key, or by the first several
err = db.CreateReferenceTable(ctx, items)            // copied whole into every shard
```

`CreateTable` is refused there with `CodeInvalidRequest`. So is
`CreateShardedTable`, before anything is sent, with no column or with
columns that are not the first of the table's primary key. A database
that is not sharded refuses `CreateShardedTable` and
`CreateReferenceTable` with the same code, and a server that is not one
of a cluster `CreateShardedDatabase`.

Where the server's greeting says the database is sharded, the client
reads its shard map once, with the tables, and from then on sends a
statement outside a transaction (`Query`, `Insert`, `Update`, `Delete`,
`Execute` or `Batch`) that names the shard key of every row it is for,
all in one shard, straight to that shard: shard `n` of `shop` as the
database `shop--<n>`, with the client's password, role, options and TLS,
on connections of its own opened when first needed. It then costs what
it costs on any database. A query that names no way in (`Planned`), or
the rows of an update or a delete, counts as naming its shard key too
where its filter is conditions joined by `And` alone, each comparing a
column of its table with a value of the column's own type (or `IsNull`),
and one says each column of the shard key `Eq` one value: such a filter
fails on no row, so leaving out the other shards' rows changes nothing.
A statement that reads only reference tables goes to any shard. Everything else, every transaction included, goes
through the server the client is connected to, which sends it on. A
value given for the shard key counts only if it is of its column's own
type (an `int64`, or another Go integer, for an int column, never `"1"`
or `1.0`); a statement given another goes to the database itself. A
shard that says the map is old (`CodeWrongShard`) has run nothing: the
client reads the map again and sends the statement to the database
itself that once. Any other error is the caller's, as on any
connection, and nothing is sent twice.

On a sharded database `Begin` and `Exclusive` are the only writer of
one shard, and a statement of theirs for a second is refused with
`CodeSeveralShards`. `Transaction` may write on several: where it has
gone over to running `work` as the only writer and is refused so, it
runs it beside the other writers again, up to 24 runs in all, and then
returns the last `CodeConflict`.

`Admin().ShardDatabase(ctx, name, shards, tables...)` makes a database
sharded where it is, of at least `shards` shards, with nothing copied
and writes refused only for moments (`docs/SCALING.md`, section 7). Of
a database that is not sharded, each `ShardKey` of `tables` names one
of its tables with the columns it is split by, the first of its
primary key, or none for a reference table; a table that may not be
that is refused by name, and nothing is changed. Of a sharded
database, `tables` is left out, and shards are split until there are
`shards`:

```go
accounts := database.ShardKey{Table: "accounts", Columns: []string{"id"}} // split by its column id
items := database.ShardKey{Table: "items"}                                 // a reference table
err := admin.Admin().ShardDatabase(ctx, "shop", 4, accounts, items)
err = admin.Admin().ShardDatabase(ctx, "shop", 8) // sharded already: its shards split until there are 8
```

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

Roles are made and granted by the database's own password (or the
administrator's, connected to the database), with `db.Roles()`:

```go
roles := db.Roles()
err := roles.Create(ctx, "reader", "<role password>")           // or CreateIfNotExists
err = roles.Grant(ctx, "reader", database.RightsRead, "orders") // or GrantEverywhere(ctx, role, rights)
err = roles.Revoke(ctx, "reader", database.RightsRead, "orders") // or RevokeEverywhere
err = roles.SetPassword(ctx, "reader", "<new password>")
listed, err := roles.List(ctx) // []RoleRights: Role, Table ("" for every table), Rights
err = roles.Drop(ctx, "reader")                                  // or DropIfExists
```

`Rights` are `RightsRead`, `RightsInsert`, `RightsUpdate`,
`RightsDelete` and `RightsSchema`, joined with `|`; `RightsWrite` is the
middle three and `RightsAll` every one. `ParseRights("read, insert")`
reads their names. A `Rights` with a bit that is no right is refused
before anything is sent, as a request the server would not read is (see
"Errors"). The server's command
line (`database role create|grant|revoke|drop ...`) changes the same
roles.

## In the application's process

The module `github.com/hoiekim/database/bindings/go` holds the database
in the application's own process and gives this client of it
(`bindings/go` in the repository). It does so with `Config.Connector`:
the connector opens a `Transport` for each of the client's connections,
which answers the frames the client writes as a server would, and the
address in the configuration is not used.

## Tests

```sh
cargo build -p hoie-database --features tls,cluster   # the integration tests start target/debug/database, and ask TLS of it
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
- `prepared_test.go`: the requests of versions 3 to 9 and of version 11
  set beside the bytes `docs/PROTOCOL.md` gives, and what the client
  does with the answers of a server played by the test: which prepared
  statements go by their number, what is sent again after
  `CodeNotPrepared`, how a transaction begins with its first statement,
  how the client counts conflicts, that a shard key it refuses is not
  sent, and how `Transaction` goes on when its work is refused a second
  shard.
- `shards_test.go`: the hash of a shard key, byte for byte as
  `docs/PROTOCOL.md` gives it, the shard map read, the shard each kind
  of statement goes to, and what a played server whose database is
  sharded is sent: a statement for one shard on a connection to it, and
  after `CodeWrongShard` the map again and the statement to the
  database.
- `integration_test.go`: every kind of request against a real server, in
  the clear and under TLS with the certificates of
  `protocol/fixtures/tls`, through its Unix domain socket, with an
  archive, and connecting as a role. The tests of holding, moving,
  attaching and detaching a database, and of a sharded database (among
  them that a statement for one shard reaches it straight), are
  skipped where the server was built without its `cluster` feature. Most of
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
