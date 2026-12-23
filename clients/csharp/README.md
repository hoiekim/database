# The C# client

A client for the database server on .NET's own libraries alone
(`System.Net.Sockets`, `System.Net.Security`): no package dependency.
.NET 8 or later.

```sh
dotnet add package Hoie.Database.Client
```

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
usually said in SQL are said here. `Query.Table`, `Update.Table` and
`Delete.From` return a `TableQuery`, `TableUpdate` or `TableDelete`
that will not compile until an access method (`Key`, `Range`, `Index`,
`Search`, `Ancestors`, `Descendants`, `Whole`, or `Planned`) is chosen;
when adding this client to an application, also add the recommended
review rule in `docs/CLIENT.md` ("Preventing accidental full-table
scans") to flag `.Whole()`, `.Planned()`, and unbounded
`KeyRange.All()` on large tables. The bytes on the wire are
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
  writer (below, "Transactions").
- **Where the Rust client has a free function or a feature:**
  `move_database` is `Admin.MoveDatabaseAsync(source, destination,
  name)`, there with no feature to turn on. `Rights` is a struct whose
  values combine with `|` (`Rights.Read | Rights.Insert`), and a
  `Moment` is `Moment.Latest`, `Moment.At(timestamp)`, `new
  Moment.Time(micros)` or `new Moment.Position(generation, offset)`.
- **The type `Client` shares its name with its namespace.** Code in a
  namespace of its own needs nothing, but code inside a namespace that
  begins `Hoie.Database` reads `Client` as the namespace; there,
  `using DbClient = Hoie.Database.Client.Client;` names the type.
- **It greets the server with protocol version 11** (`Protocol.Version`),
  so it needs a server that speaks it: one released with sharded databases
  (`docs/CLIENT.md`, "A sharded database") or since. An older server refuses the
  greeting with `ProtocolMismatch`, which `ConnectAsync` throws; the
  client does not fall back to an older version. Upgrade the server
  first: a server answers every older client as before.
- **A transaction of a sharded database goes through one server.**
  Outside a transaction a statement for one shard goes straight to it,
  as with the Rust client: told by the server's greeting that the
  database is sharded, the client reads its shard map (and its tables)
  once, and sends a query, insert, update, delete, prepared statement or
  batch whose rows are all one shard's by their shard key to that
  shard, as the database `shop--<n>` with the same password, role,
  options and TLS; one that reads only reference tables to any shard;
  and everything else to the server it is connected to. A statement
  names its rows' shard by key ranges that fix the shard key, by the
  rows it inserts, or, for a query of no way in (`Planned`), by a filter
  of `and`ed comparisons of its own columns with values of their own
  types, one of which is the shard key `Eq` one value. A shard that
  refuses a statement with `ErrorCode.WrongShard` (the shards changed
  since the map was read) has the client read the map again and send
  the statement to the database itself, that once, so no caller is
  told that code. A transaction, though, goes through the server the
  client is connected to, which sends each of its statements on: one
  round trip more inside the cluster, where the Rust client runs it on
  the shards itself.

`SerialAsync(work)` begins a serial transaction on a directory held in
the application's process (below), and is `ExclusiveAsync` over a
server (`docs/CLIENT.md`).

## Fewer requests

A statement that runs often is built once, with `Param(n)` where its
values go, and run with `ExecuteAsync` (`docs/CLIENT.md`, "Prepared
statements"):

```cs
// Once, when the application starts.
static readonly Prepared ByToken = new(
    Query.Table("sessions").Index("sessions_token_hash_key", KeyRange.Eq([Param(0)])).Select("user_id", Col("user_id")));

// For each request.
Row? session = (await db.ExecuteAsync(ByToken, [hash])).Opt();
```

Each connection sends the statement whole once, and its number after
that; where the server has since let it go, the request is sent again
whole, which the caller does not see. The database held in the
application's process (`Hoie.Database`) keeps none, so there each
request brings the statement whole. A `Prepared` belongs to no
client or connection; `tx.ExecuteAsync(..)` runs it in a transaction and
`Batch.AddPrepared(..)` in a batch. Its values are turned into the
wire's form when it is run, so one the database has no kind for throws
`ArgumentException` there, and `Param(n)` refuses an `n` below zero or
past what the wire carries.

A transaction begins on the server with its first statement: the two
travel as one request, and a work that sends no statement sends
nothing. For statements that need nothing from each other's answers,
`BatchAsync` sends a whole transaction as one request:

```cs
var transfer = new Batch()
    .Add(Update.Table("accounts").Key([from]).Filter(Col("balance").Ge(amount)).Set("balance", Col("balance").Sub(amount)))
    .Expect(1) // the statement just added must change one row, or nothing of the batch takes effect (Unmet)
    .Add(Update.Table("accounts").Key([to]).Set("balance", Col("balance").Add(amount)))
    .Expect(1);
IReadOnlyList<Rows> answers = await db.BatchAsync(transfer);
```

A `Batch` is immutable like the other builders; an empty one sends
nothing.

## Transactions

`TransactionAsync(work)` runs `work` beside the other writers first, as
many times as `Config.OptimisticRuns` says (2 unless set; `?optimistic_runs=n`
in the URL, 0 to go straight to the write lock) and, if every such run
conflicted, once more as the database's only writer. While more than a
third of a client's transactions conflict on their first run, one that
conflicts goes straight to the write lock instead of a second run, and
only one transaction in eight is run beside the others at all, enough
to notice when the conflicts are over (`docs/CLIENT.md`,
"Transactions"). On a sharded database a `work` that spans shards is
refused the run as the only writer, and goes back to runs beside the
others (below, "Administration").

## What a query read

`ExplainAsync(query)` runs a query and answers what it made the server
read in place of its rows: `IndexEntries`, `RowsRead`, `RowsReturned`,
`Took`, and `Way`, the way into each table, such as `"mails" by index
"mails_user_date", chosen` (`docs/CLIENT.md`, "What a query costs").
`ExplainPreparedAsync(prepared, values)` does the same for a prepared
query. `Query.Whole()` asks for the whole table to be read, where the
server would otherwise choose a range of its own.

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
| `tls_cert=<file>` | `new Tls(Cert: file)` | exactly the certificate in that PEM file, byte for byte, whoever signed it and whatever names and dates it carries |
| `tls_name=<name>` | `new Tls(Name: name)` | the name or address the certificate must be for, where that is not the host |
| `tls=off` | `null` | in the clear: the default |

`tls_ca`, `tls_cert` and `tls_name` turn TLS on by themselves, and
`tls=off` beside any of them is an invalid URL; `tls_ca` and `tls_cert`
are two ways to trust the server, and a URL or a `Tls` takes one of them.
With `tls_cert` no name is compared. In every mode the name (`tls_name`,
or else the host) must be one a certificate could be for, an address or
a DNS name: an empty one, or any other, is a `Connection` error before
anything is dialed, as the Rust client has it.
Files and names are read as the Rust client reads them: only the
`CERTIFICATE` blocks of a PEM file count (a key beside them is passed
over); each certificate of `tls_ca` is trusted as the issuer of one in
the server's chain, so an intermediate authority alone will do, and the
server's own certificate only if it signed itself with its own key, its
dates and its extendedKeyUsage still asked; the server's certificate and
each intermediate, where they say what they are for, must say serverAuth
itself (Server Gated Cryptography does not count); the authorities'
nameConstraints are kept; no more than six intermediates stand between
the server's certificate and its authority; each certificate below the
authority (and the server's own alone in the file) must be version 3,
signed with an algorithm the Rust client takes (ECDSA with SHA-256 or
SHA-384, Ed25519, RSA-PSS or PKCS#1 with SHA-256, SHA-384 or SHA-512) by
a key it takes (RSA of 2048 to 8192 bits whose exponent is odd, from 3 to
2^33-1; a P-256 or P-384 point written uncompressed; or Ed25519), say it
is an authority if and only if it is one, and mark no extension critical
that webpki does not know; no certificate of the chain, the authority
included, may have a key webpki distrusts (eMudhra's G3 intermediates);
and the name is
looked for among the certificate's subjectAltName names and addresses
alone, never its common name, without regard to case, with `*` only as
a whole leftmost label standing for exactly one. Two kinds of certificate are
refused where the Rust client may take them: the server's own alone in
`tls_ca` when it carries nameConstraints (webpki holds it to them, the
system's verifier does not) or is signed with Ed25519 (which .NET cannot
check). A client that asks for TLS always verifies the
certificate and the name it is for: there is no setting that encrypts
without verifying, and no falling back to a connection in the clear. A
server that cannot be verified, or that serves no TLS, throws a
`DbException` of code `Connection` before the password is sent. Only
TLS 1.3 is spoken.

An application on the server's own host can connect through the
server's Unix domain socket instead: `?socket=/run/database/database.sock`
(the server's `DATABASE_SOCKET`), or `Config.Socket`. The host and port
are then not used. A socket is never encrypted, so a URL that asks for
it and for TLS is invalid, and a `Config` that does is refused with
`InvalidRequest` before anything is connected to. A path that nothing
listens on, or that the system cannot take (empty, or longer than it
allows), throws a `DbException` of code `Connection` that names it.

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

With a server that keeps an archive (`DATABASE_ARCHIVE`,
`docs/OPERATIONS.md`): `BaseAsync(databases)` writes a base to it,
`ArchiveAsync(history, commits)` reports what it holds, with a line for
every commit and its position when asked, and `RecoverAsync(from,
moment, target, replace, password)` makes a database what a history
held at a `Moment`.

`Admin.MoveDatabaseAsync(source, destination, name)` moves a database
between two servers, given a client on each with its administrator's
password: the database takes no write from the start, its dump is
passed to the destination one piece at a time, and it is dropped from
the source only once the destination has all of it. A move that fails,
or is cut off, before the destination has been sent the end of the
restore leaves it where it was, taking writes again, and nothing at the
destination. The outcomes that are not one of those two come after
that, and each throws a `Connection` error that says so and what to look
at, with nothing removed: the connection to the source lost as it is
asked to drop the database (whether it did is not known), and the
connection to the destination lost once it has been sent the end of the
restore (whether the destination put the database in place is not
known; a connection to the destination lost before then is told the
same way). A move cut off once the destination has been sent that end
(its process or the source killed) may leave the database on both; the
source's then takes writes again and is the one to keep. Its `CancellationToken` stops it, as a
failure does, until the last bytes of the dump and the end of the
restore are sent to the destination: they are sent only once the source
has given all of it, and only if the token has not been cancelled by
then. A server cut off before the end keeps nothing (and a server up to
0.1.8, which put a whole dump in place when its connection closed, is
never sent the whole dump before then). From then on the move ends as
if it had not been cancelled. A restore takes its token the same way:
one cancelled or cut off before its last bytes and its end are sent
loads nothing, and from then on it ends as the server answers.
`HoldAsync(name)`
is its first step by itself: it returns a `Held`, and the database
takes writes again when that is released or disposed. In a cluster, `AttachAsync(name, force)` and
`DetachAsync(name)` ask a server to have a database or to let it go.

A cluster can hold a sharded database: one database, at one URL, whose
tables are split over several servers (`docs/CLIENT.md`, "A sharded
database"). `CreateShardedDatabaseAsync(name, password, shards)` makes
one of `shards` shards, a power of two from 1 to 1024, and
`CreateShardedDatabaseIfNotExistsAsync` makes it unless it exists.
`ShardDatabaseAsync(name, shards, tables)` makes a database sharded
where it is, of at least `shards` shards, with nothing copied and writes
refused only for moments: of one that is not sharded, `tables` names
each of its tables with the columns it is split by, the first of its
primary key, or none for a reference table; of one that is sharded
already, `tables` is empty, and its shards are split until there are
`shards`. A client connects to it by its name, as to any database, and
makes each table by saying how it is split; `CreateTableAsync` is
refused there.

```cs
// admin: a client with the administrator's password. orders, items: each a TableDef.
await admin.Admin.CreateShardedDatabaseAsync("shop", "<password>", 16);
await using var shop = await Client.ConnectAsync("database://shop:<password>@router:5454");
await shop.CreateShardedTableAsync(orders, ["customer"]); // split by the first column of its primary key
await shop.CreateReferenceTableAsync(items);              // copied whole into every shard
```

The columns given to `CreateShardedTableAsync` are the table's shard
key, the first column of its primary key or the first several: rows
that agree on them are in one shard. Columns that are not the first of
the primary key, or none, throw a `DbException` of code `InvalidRequest`
before anything is sent. It and `CreateReferenceTableAsync` are requests
of a `Client` alone: a `Transaction` has neither. The other requests
are those of any database. A transaction that runs beside the other
writers (`TransactionAsync`, `BeginOptimisticAsync`) may write on
several shards, and commits on all of them or on none. One that is the
only writer (`ExclusiveAsync`, `BeginAsync`) is on one shard, and a
statement of it for a second shard is refused with `SeveralShards`.
Where `TransactionAsync` has gone over to a run as the only writer and
is refused so, it runs `work` beside the others again, after each
conflict, up to 24 runs in all, and then throws the last `Conflict`.
What a table of a sharded database cannot have, and what such a
database does not do, is in `docs/CLIENT.md`.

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

`db.Roles`, on a client with the database's own password or the
administrator's, makes and changes them:

```cs
await db.Roles.CreateAsync("reader", "<role password>");      // or CreateIfNotExistsAsync
await db.Roles.GrantAsync("reader", Rights.Read, "orders");     // on one table
await db.Roles.GrantEverywhereAsync("reporting", Rights.Read | Rights.Schema);
await db.Roles.RevokeAsync("reader", Rights.Read, "orders");    // RevokeEverywhereAsync for every table
await db.Roles.SetPasswordAsync("reader", "<new password>");
IReadOnlyList<RoleRights> roles = await db.Roles.ListAsync();  // role, table (null: every table), rights
await db.Roles.DropAsync("reader");                             // or DropIfExistsAsync
```

`Rights.Parse("read, insert")` reads rights from their names, with
`write` for insert, update and delete and `all` for every one.

## In the application's process

The package `Hoie.Database` holds the database in the application's own
process and gives this client of it (`bindings/csharp` in the
repository). It does so with `Client.ConnectAsync(config, connector)`:
the connector opens an `ITransport` for each of the client's
connections, which answers the frames the client writes as a server
would, and the address in `config` is not used.

## Tests

```sh
cargo build -p hoie-database --features tls,cluster   # the integration tests start target/debug/database, and ask TLS and holds of it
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
- `StatementsTests.cs`: the requests of versions 3 to 9 and of version
  11 byte for byte as `docs/PROTOCOL.md` writes them, the answer to
  `explain`, rights, the last error codes this client knows and the
  number past them, and what the builders refuse before anything is sent.
- `PoolTests.cs`: what goes over a connection, against a transport that
  answers as the test says: a prepared statement sent whole once and by
  its number after, sent again when the server has let it go, a
  transaction begun with its first statement, a batch answered statement
  by statement, each way a run of `TransactionAsync` can end (a run as
  the only writer refused with `SeveralShards` among them, which goes
  back to runs beside the others, 24 in all), and what the tables of a
  sharded database are asked for with, where a shard key that is not the
  first columns of the primary key sends nothing.
- `RequestsTests.cs`: the same against a real server, as
  `server/tests/requests.rs` proves it of the Rust client, with
  `explain`, roles, the contention rule read off the server's own
  counters, and a Unix domain socket. Held in the application's process,
  a prepared query is run where it is asked and kept by no connection,
  so there the tests of a statement too large to keep are left out.
- `ShardsTests.cs`: the hash of a shard key and the shard map as
  `docs/PROTOCOL.md` gives them, which shard each kind of statement is
  for, and, against a transport that stands in for the servers, that a
  statement for one shard is sent on a connection to that shard, and
  that one refused with `WrongShard` is sent to the database itself
  once the map is read again.
- `ServersTests.cs`: servers of their own for the archive (base,
  archive, recover), a hold and a move between two servers (one of them
  cancelled once the copy is whole, its drop held by a proxy until
  then, and one whose connection to the destination a forwarder cuts
  during the restore), a cluster's attach and detach, and a sharded
  database on a cluster of one server: its tables, a query answered by
  both shards, a transaction that writes on both, beside the other
  writers and from a client that would run it as the only writer, and
  statements of four shards each sent straight to its shard.
- `IntegrationTests.cs`: every kind of request against a real server, in
  the clear and under TLS with the certificates of
  `protocol/fixtures/tls` (an intermediate authority, a certificate
  named only by its common name, a partial wildcard), and connecting as
  a role. `WebpkiRulesTests.cs`: webpki's rules for a chain (whose
  certificate is an authority, what each is for, nameConstraints,
  signatures and keys, basicConstraints, versions, critical extensions,
  how many intermediates), each against a server serving certificates
  the test makes (with openssl, for Ed25519 keys).
  `Server.cs` starts each server on a port of its own. The
  server is `target/debug/database`, or the file `DATABASE_BIN` names;
  without the first these tests are skipped, and they fail if
  `DATABASE_BIN` names a file that is not there. With
  `DATABASE_TEST_EMBEDDED=1` the same tests run against a directory held
  in the test's process by the package `Hoie.Database`, but for those
  about what only a server has. That needs its native library, built in
  `bindings` with `cargo build -r -p hoie-database-c`.
