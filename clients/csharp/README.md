# The C# client

A client for the database server on .NET's own libraries alone
(`System.Net.Sockets`, `System.Net.Security`): no package dependency.
.NET 8 or later.

```sh
dotnet add package Hoie.Database.Client
```

It is not on NuGet yet. Until it is, build it from this repository
(`dotnet pack`) or reference `src/Hoie.Database.Client` as a project, as
"Tests" below does.

```cs
using Hoie.Database.Client;
using static Hoie.Database.Client.Expr;

await using var db = await Client.ConnectAsync("database://shop:secret@database:5454");

await db.CreateTableIfNotExistsAsync(
    new TableDef("mails")
        .Column(new ColumnDef("mail_id", ColumnType.Uuid).DefaultRandomUuid())
        .Column(new ColumnDef("user_id", ColumnType.Uuid))
        .Column(new ColumnDef("subject", ColumnType.Text).Default(""))
        .Column(new ColumnDef("date", ColumnType.Timestamp).DefaultNow())
        .Column(new ColumnDef("read", ColumnType.Bool).Default(false))
        .PrimaryKey(["mail_id"])
        .Index(new IndexDef("mails_user_date").On(["user_id"]).OnDesc("date").On(["mail_id"])));

// The newest 50 mails of a user: 50 index entries read, 50 rows fetched.
Rows page = await db.QueryAsync(Query.Table("mails").Index("mails_user_date", KeyRange.Eq([userId])).Limit(50));
foreach (Row mail in page)
{
    Console.WriteLine($"{mail["subject"]} {mail["date"]}");
}

// Several statements as one, as if nothing else wrote while it ran.
long unread = await db.TransactionAsync(async tx =>
{
    Row row = await tx.QueryOneAsync(
        Query.Table("mails").Index("mails_user_date", KeyRange.Eq([userId])).Select("n", Count().Filter(Col("read").Eq(false))));
    await tx.UpdateAsync(Update.Table("users").Key([userId]).Set("unread", row["n"]));
    return row.Get<long>("n");
});
```

The vocabulary is the Rust client's, name for name in PascalCase:
`docs/CLIENT.md` describes what each piece means and how the things
usually said in SQL are said here. The bytes on the wire are
`docs/PROTOCOL.md`.

## What differs from the Rust client

- **Names are PascalCase, and every request is `...Async`:** `OrderBy`,
  `GroupBy`, `LeftJoin`, `IsNull`, `InList`, `OnConflictUpdate`,
  `ReturningAll`, `DefaultRandomUuid`, `QueryAsync`, `TransactionAsync`,
  and so on. Each request takes a `CancellationToken` last. Where a
  name is taken by the language or the library: `Cases(..)` for `case`,
  `Expr.Null` for `null()`, `KeyRange.Of(lower, upper)` for
  `KeyRange::new`, `ColumnType` for `Type`, with `ColumnType.DecimalOf(p,
  s)` and `ColumnType.List(item)`, and `Names.Primary` and `Names.All`
  for the names `PRIMARY` and `*`. The requests themselves are records
  in `Hoie.Database.Client.Ast`, where the Rust client's `Ddl` and
  `AdminCommand` requests are `Request.Schema` and `Request.Admin`.
- **No operators:** arithmetic is `Add`, `Sub`, `Mul`, `Div`, `Mod`,
  `Neg`; `Now().Sub(Minutes(5))`.
- **A list is never a string.** Where a builder takes a list (a key, the
  columns of an index, the values of an insert), it takes an
  `IEnumerable<object?>` or an `IEnumerable<string>`, and a string
  given there does not compile, rather than being read as a list of
  characters.
- **Builders do not change:** each method returns a new builder, so a
  query kept in a variable can be narrowed twice. A builder's `Spec`
  (`Node` for an expression) is the plain data the wire carries, typed
  in `Hoie.Database.Client.Ast`; `DescribeAsync()` returns those.
- **A number past its field's width is refused when it is given,** not
  when the request is sent: a limit below zero, a `Seconds(1e13)`, a
  decimal of scale 31 throw `ArgumentOutOfRangeException` at the call
  that took them.
- **Disposing ends.** `Client`, `Transaction` and `LockGuard` are
  `IAsyncDisposable`: a transaction disposed before its commit is
  rolled back, a lock disposed is released, and a client disposed
  closes its connections. Until a transaction or a lock ends it
  occupies one of the pool's connections (8 by default, `?pool=n` in the
  URL). `TransactionAsync(work)`, `ExclusiveAsync(work)` and
  `ReadAsync(work)` end theirs whatever `work` does; `BeginAsync()`,
  `BeginOptimisticAsync()` and `BeginReadAsync()` hand the transaction
  to the caller.
- **`TransactionAsync(work)` may call `work` more than once,** as in the
  Rust client: twice beside other writers, then as the database's only
  writer.
- **The type `Client` shares its name with its namespace.** Code in a
  namespace of its own needs nothing, but code inside a namespace that
  begins `Hoie.Database` reads `Client` as the namespace; there,
  `using DbClient = Hoie.Database.Client.Client;` names the type.
- **It greets the server with protocol version 10** (`Protocol.Version`),
  so it needs a server that speaks it: one released with summary indexes
  (`docs/CLIENT.md`, "Summary indexes") or since. An older server refuses the
  greeting with `ProtocolMismatch`, which `ConnectAsync` throws; the
  client does not fall back to an older version. Upgrade the server
  first: a server answers every older client as before.
- It sends none of the requests versions 3 to 9 added: no prepared
  statements or parameters, no transaction that begins with its first
  statement in one request, no batches, no `explain`, none of the
  requests about roles, no `whole()` access (version 7), and none of
  the admin requests `base`, `archive`, `recover`, `hold`, `attach` and
  `detach` (versions 8 and 9). Held in the application's
  process, it has no `serial(work)` transaction (`docs/CLIENT.md`), which
  the Rust client takes from the process and not from a request. It does set and read a column's
  `KeepStart(bytes)` (`docs/CLIENT.md`, "Tables"), and makes and
  describes summary indexes (below).

## Summary indexes

A summary index keeps totals per group as rows change, so a grouped
aggregate costs its groups, not its rows (`docs/CLIENT.md`, "Summary
indexes"). It is made as the Rust client makes it: `On`, `OnEach` and
`Filter`, then `Summary(names, totals)`, each total a `(name, aggregate)`
of `Count()`, `Count().Filter(..)`, `Sum(x)`, `Min(x)` or `Max(x)`:

```csharp
using static Hoie.Database.Client.Expr;

var byCustomer = new IndexDef("orders_by_customer")
    .On(["customer"])
    .OnEach(Col("tags"))
    .Filter(Col("amount").Ge(0))
    .Summary(
        ["customer", "tag"],
        [
            ("count", Count()),
            ("unpaid", Count().Filter(Col("paid").Eq(false))),
            ("total", Sum(Col("amount"))),
            ("latest", Max(Col("placed"))),
        ]);
await db.CreateIndexAsync("orders", byCustomer); // or in the table: new TableDef("orders")...Index(byCustomer)

// One row per group: customer, tag, count, unpaid, total, latest.
var groups = await db.QueryAsync(Query.Table("orders").Index("orders_by_customer", KeyRange.Eq(["ann"])));
```

`DescribeAsync()` gives a summary index with an `IndexKind.Summary`
kind, which holds its `Names` and its `Totals`.

## Values

| Database | Written as | Read as |
|---|---|---|
| NULL | `null` | `null` |
| bool | `bool` | `bool` |
| int (64-bit) | `long`, or any other integer type whose value a `long` holds | `long` |
| float | `double` or `float` | `double` |
| decimal | `DbDecimal`, or a `decimal` | `DbDecimal` |
| text | `string` or `char` | `string` |
| bytes | `byte[]`, `ReadOnlyMemory<byte>` or `ArraySegment<byte>` | `byte[]` |
| uuid | `Guid` | `Guid` |
| timestamp | `Timestamp`, `DateTime` or `DateTimeOffset` | `Timestamp` |
| date | `CalendarDate` or `DateOnly` | `CalendarDate` |
| json | `Json`, a `JsonElement`, `JsonDocument`, `JsonNode`, or a dictionary | `Json` |
| list | an array or any other `IEnumerable` but a string | `object?[]` |

A value read from a row is an `object?`; `row.Get<long>("n")` reads it
as the type it is, and throws a `DbException` of code `TypeMismatch`
when it is another. A value .NET holds that the database has no kind
for, such as a `ulong` past `long.MaxValue` or a class of the
application's own, throws `ArgumentException` (or
`ArgumentOutOfRangeException`) where it is given, before anything is
sent.

**Integers.** The database's integers are 64-bit, and every integer is
read as a `long`. An integer of another .NET type is written as an int
when a `long` holds it and refused when not; it is never written as a
float.

**Timestamps** are microseconds since 1970-01-01T00:00:00Z. A `DateTime`
keeps ticks of a tenth of a microsecond and a calendar from year 1 to
9999, so a timestamp read from the server is a `Timestamp`: handed back
as a key or a cursor it is the same instant, to the microsecond.
`timestamp.ToDateTime()` gives the .NET type in UTC (an
`ArgumentOutOfRangeException` for an instant beyond its years), and a `DateTime` (taken as UTC unless its kind is `Local`) or a
`DateTimeOffset` may be written directly, cut to its microsecond.

**Decimals** are exact: `DbDecimal.Parse("12.34")`, `decimal.ToString()`,
and a `decimal` converts either way where it holds the value. **Dates**
are days: `CalendarDate.Parse("2026-03-05")`, `CalendarDate.FromYmd(2026,
3, 5)`. **Uuids** are `Guid`s, sent in the order they are printed.

**JSON** must be told from text and from lists when written: `"x"` is
text and `new[] { 1, 2 }` is a list, so a JSON string or array is
written `Json.Of("x")` or `Json.Of(new[] { 1, 2 })`. A dictionary or a
`JsonNode` can only be JSON and needs no wrapper; any other object is
serialized with `Json.Of(value)`. JSON is read as a `Json`, which keeps
the text as the server sent it: `json.Text`, `json.Element` for a
`JsonElement`, and `json.Deserialize<T>()`. The server stores object keys
by length, then by bytes, and the text keeps that order. Text with half
of a surrogate pair is refused when written, in a string and inside
JSON alike, since it is not text the server could store.

## TLS

Without a setting a connection is in the clear, the password included,
which is right only on a network nobody else can listen on; a server
started with a certificate refuses such a connection unless it was told
`DATABASE_TLS=optional`. The settings go in the URL, or in the `Tls` of
a `Config`:

```cs
// The server's certificate must be signed by an authority in this file, and by no other.
await Client.ConnectAsync("database://shop:secret@database:5454?tls_ca=%2Fetc%2Fdatabase%2Fca.pem");
// Reached by an address, or by a name the certificate does not carry.
await Client.ConnectAsync(new Config("10.0.0.5", 5454, "shop", "secret") { Tls = new Tls("/etc/database/ca.pem", "database.example.com") });
// Signed by a public authority.
await Client.ConnectAsync("database://shop:secret@database.example.com?tls=on");
```

| URL | `Config.Tls` | |
|---|---|---|
| `tls=on` | `new Tls()` | TLS, the server verified against the authorities the system trusts |
| `tls_ca=<file>` | `new Tls(Ca: file)` | verified against the authorities in that PEM file, and no other |
| `tls_name=<name>` | `new Tls(Name: name)` | the name or address the certificate must be for, where that is not the host |
| `tls=off` | `null` | in the clear: the default |

`tls_ca` and `tls_name` turn TLS on by themselves, and `tls=off` beside
either is an invalid URL. A client that asks for TLS always verifies the
certificate and the name it is for: there is no setting that encrypts
without verifying, and no falling back to a connection in the clear. A
server that cannot be verified, or that serves no TLS, throws a
`DbException` of code `Connection` before the password is sent. Only
TLS 1.3 is spoken. The Rust client's `tls_cert`, which takes one exact
certificate for the server's, is not here.

## Errors

Everything the server refuses throws a `DbException`: `Code` (an
`ErrorCode`), `Message`, and for the constraint errors `Constraint` and
`Table`. A connection that was lost or never made is the code
`Connection`; an answer this client cannot read is a
`ProtocolException`, a `DbException` of that code too.

```cs
try
{
    await db.InsertAsync(Insert.Into("users").Set("email", email));
}
catch (DbException e) when (e.Violates("users_email"))
{
    // taken
}
```

A request answered `Unavailable` was not carried out, and its
connection is not kept: the database it was opened on was dropped,
restored over or moved to another server. The next request opens a new
connection to the same host, which in a cluster is the router and
finds the database where it now is (`docs/OPERATIONS.md`, "A
cluster"). A pooled connection that has sat idle for 20 seconds is
tried with a ping before it is given a request, so a server that was
restarted meanwhile costs its caller nothing; one that was closed
sooner fails the request it is given, and the next has a new connection.

## Administration

`db.Admin` has `CreateDatabaseAsync`, `DropDatabaseAsync`,
`SetPasswordAsync`, `ListDatabasesAsync`, `CheckpointAsync`,
`CheckAsync`, `StatsAsync`, `DumpAsync` and `RestoreAsync`; all but
`CheckpointAsync`, `CheckAsync`, `StatsAsync` and a dump of the
connection's own database need the administrator's password
(`Client.ConnectAsync("database://<admin password>@host")`). A dump is
written to a `Stream`, or handed piece by piece to a function, and the
next piece is read from the server only once the last is written, so a
slow destination holds the server back rather than filling memory. A
restore reads from a `Stream`, from memory, or from an
`IAsyncEnumerable<ReadOnlyMemory<byte>>`.

## Roles

A role of a database has a password of its own and rights on tables:
read, insert, update, delete, schema. A client connects as one by naming
it, with the role's password where the database's would be:

```cs
var db = await Client.ConnectAsync("database://shop:<role password>@database:5454?role=reader");
// or, with a Config: new Config("database", 5454, "shop", "<role password>") { Role = "reader" }
```

A wrong password, the database's own password with a role named, and a
role that is not there are all refused at `ConnectAsync` with
`AccessDenied`. A statement that needs a right the role lacks throws a
`DbException` of the same code, whose message names the role and the
table: `role "reader" may not read table "orders"`. A revoke binds the
next statement of a client that is already connected.

This client cannot make a role or grant it anything: it does not send
those requests. Roles are made and
granted with the Rust client or on the server's command line (`database
role create|grant|revoke|drop ...`).

## In the application's process

The package `Hoie.Database` holds the database in the application's own
process and gives this client of it (`bindings/csharp` in the
repository). It does so with `Client.ConnectAsync(config, connector)`:
the connector opens an `ITransport` for each of the client's
connections, which answers the frames the client writes as a server
would, and the address in `config` is not used.

## Tests

```sh
cargo build -p hoie-database --features tls   # the integration tests start target/debug/database, and ask TLS of it
cd clients/csharp
dotnet test
```

- `VectorsTests.cs`: every message of `protocol/fixtures/vectors.json`
  (the golden vectors, kept by the Rust crate's own tests) encodes to
  the same bytes here, and every response in it decodes to what it
  describes; a damaged frame is an error, never a crash.
- `BuildersTests.cs`: the builders say what the Rust builders say, and
  refuse a number past its field's width. Among them the summary index of
  `Summary.cs`, which is the golden vector
  `request.ddl.create_index.summary`: `IntegrationTests.cs` makes it on a
  server, describes it back as sent, and reads its totals after inserts,
  updates and deletes.
- `ValuesTests.cs`: .NET values, URLs and rows, without a server.
- `IntegrationTests.cs`: every kind of request against a real server, in
  the clear and under TLS with the certificates of
  `protocol/fixtures/tls`, and connecting as a role (the roles
  themselves are made with the server binary's `database role`
  commands). `Server.cs` starts each server on a port of its own. The
  server is `target/debug/database`, or the file `DATABASE_BIN` names;
  without the first these tests are skipped, and they fail if
  `DATABASE_BIN` names a file that is not there. With
  `DATABASE_TEST_EMBEDDED=1` the same tests run against a directory held
  in the test's process by the package `Hoie.Database`, but for those
  about what only a server has. That needs its native library, built in
  `bindings` with `cargo build -r -p hoie-database-c`.
