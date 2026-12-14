# The Swift client

A synchronous client for the database server, on Foundation and the
system's sockets alone: no dependency to fetch, nothing compiled but
Swift. Swift 5.9 or later, on Linux and macOS.

```swift
// Package.swift
dependencies: [
    .package(url: "https://github.com/hoiekim/database", branch: "main"),
],
targets: [
    .target(name: "App", dependencies: [
        .product(name: "HoieDatabaseClient", package: "database"),
    ]),
]
```

SwiftPM takes a version from a tag that is a bare version, and the
repository has none with `Package.swift` in it yet: until it has,
depend on a branch, or on a revision with `revision:`.

```swift
import HoieDatabaseClient

let db = try Client.connect("database://shop:secret@database:5454")

try db.createTableIfNotExists(
    TableDef("mails")
        .column(ColumnDef("mail_id", .uuid).defaultRandomUuid())
        .column(ColumnDef("user_id", .uuid))
        .column(ColumnDef("subject", .text).defaultValue(""))
        .column(ColumnDef("date", .timestamp).defaultNow())
        .column(ColumnDef("read", .bool).defaultValue(false))
        .primaryKey(["mail_id"])
        .index(IndexDef("mails_user_date").on(["user_id"]).onDesc("date").on(["mail_id"]))
)

// The newest 50 mails of a user: 50 index entries read, 50 rows fetched.
let page = try db.query(Query.table("mails").index("mails_user_date", KeyRange.eq([userId])).limit(50))
for mail in page {
    print(mail["subject"], mail["date"])
}

// Several statements as one, as if nothing else wrote while it ran.
let unread = try db.transaction { tx -> Int64 in
    let n = try tx.queryOne(
        Query.table("mails").index("mails_user_date", KeyRange.eq([userId]))
            .select("n", count().filter(col("read").eq(false)))
    )["n"].intValue ?? 0
    _ = try tx.update(Update.table("users").key([userId]).set("unread", n))
    return n
}
```

The vocabulary is the Rust client's, name for name where Swift allows:
`docs/CLIENT.md` describes what each piece means and how the things
usually said in SQL are said here. The bytes on the wire are
`docs/PROTOCOL.md`.

## What differs from the Rust client

- **Names Swift takes, or that would hide its own, are spelt out:**
  `allOf`, `anyOf` (`all`, `any`), `minOf`, `maxOf` (`min`, `max`),
  `list`, `listOf`, `caseWhen` (`case`), `KeyRange.isNotDistinctFrom`
  (`KeyRange::is`), `Delete.from`, `ColumnDef.defaultValue`
  (`default`). `Expr::Depth` and `Expr::Rank` are `depth()` and `rank()`.
  A decimal type of a precision and a scale is `.numeric(precision:scale:)`;
  `.decimal` is one of neither. Constructors are plain calls:
  `TableDef("t")`, `ColumnDef("c", .int)`, `IndexDef("i")`.
- **Expressions are built with methods:** `col("a").eq(1).and(col("b").gt(2))`.
  `+ - * / %`, prefix `-` and `!` work on expressions. A Swift value
  stands for a constant wherever an expression goes: `col("age").ge(18)`.
- **Builders are values:** each method returns a new builder, so a query
  kept in a variable can be narrowed twice.
- **Widths are types.** A walk's `maxDepth` is a `UInt32`, a decimal
  type's precision and scale are `UInt8`s, an `offset` or `limit` is a
  `UInt64`: a number past its field does not compile. `seconds`,
  `minutes`, `hours` and `days` throw a `ValueError` for a span that 64
  bits of microseconds do not hold.
- **It greets the server with protocol version 10** (`protocolVersion`),
  so it needs a server that speaks it: one released with summary indexes
  (`docs/CLIENT.md`, "Summary indexes") or since. An older server refuses the
  greeting with `.protocolMismatch`, which `connect` throws; the client
  does not fall back to an older version. Upgrade the server first: a
  server answers every older client as before.
- It sends none of the requests versions 3 to 9 added: no prepared
  statements or `param(n)`, no transaction that begins with its first
  statement in one request, no batches, no `explain`, none of the
  requests about roles, no `whole()` access (version 7), and none of
  the admin requests `base`, `archive`, `recover`, `hold`, `attach` and
  `detach` (versions 8 and 9). Held in the application's
  process, it has no `serial(work)` transaction (`docs/CLIENT.md`), which
  the Rust client takes from the process and not from a request. It does set and read a column's
  `keepStart(bytes)` (`docs/CLIENT.md`, "Tables"), and makes and
  describes summary indexes (below).
- **It has no TLS.** Neither Foundation on Linux nor the system's
  sockets give a TLS connection that both platforms share, and this
  client depends on nothing else. A `Config` with `tls` set, or a URL
  with `tls=on`, `tls_ca` or `tls_name`, is refused with a `DbError` of
  code `.connection` before anything is sent, on every platform: the
  password never goes in the clear to a server the client was told to
  reach over TLS. See "TLS" below.
- **Calls block.** A `Client` may be shared between threads; it keeps a
  pool of connections (8 by default, `?pool=n` in the URL). A
  transaction is used by one thread at a time.
- **A transaction is an object** with `commit()` and `rollback()`; one
  that is dropped without either closes its connection, which rolls it
  back. `db.exclusive { tx in ... }` and `db.read { tx in ... }` commit
  when the closure returns and roll back when it throws.
  `db.transaction { tx in ... }` is the one that runs the closure again
  after a conflict, as in the Rust client: twice beside other writers,
  then as the database's only writer.

```swift
let tx = try db.begin()               // exclusive; beginOptimistic(), beginRead()
_ = try tx.insert(Insert.into("audit").set("action", "user.create"))
try tx.commit()

let held = try db.lock("shop.migrate")  // a named lock, held until unlock()
defer { try? held.unlock() }
try migrate(db)
```

## Summary indexes

A summary index keeps totals per group as rows change, so a grouped
aggregate costs its groups, not its rows (`docs/CLIENT.md`, "Summary
indexes"). It is made as the Rust client makes it: `on`, `onEach` and
`filter`, then `summary(names, totals)`, each total a `(name, aggregate)`
of `count()`, `count().filter(..)`, `sum(x)`, `minOf(x)` or `maxOf(x)`:

```swift
let byCustomer = IndexDef("orders_by_customer")
    .on(["customer"])
    .onEach(col("tags"))
    .filter(col("amount").ge(0))
    .summary(["customer", "tag"], [
        ("count", count()),
        ("unpaid", count().filter(col("paid").eq(false))),
        ("total", sum(col("amount"))),
        ("latest", maxOf(col("placed"))),
    ])
try db.createIndex("orders", byCustomer)   // or in the table: TableDef("orders")...index(byCustomer)

// One row per group: customer, tag, count, unpaid, total, latest.
let groups = try db.query(Query.table("orders").index("orders_by_customer", KeyRange.eq(["ann"])))
```

`describe()` gives a summary index with `kind` `.summary(names:totals:)`.

## Values

A value read is a `Value`; a value written is anything that is
`ValueConvertible`, which these are.

| Database | Swift |
|---|---|
| NULL | `Value.null`, `null()`, or a `nil` optional |
| bool | `Bool` |
| int (64-bit) | `Int64`; `Int` and `Int32` are accepted |
| float | `Double` |
| decimal | `DecimalValue`, exact; at most 30 digits after the point |
| text | `String` |
| bytes | `[UInt8]` read; `Data` is accepted |
| uuid | `UUID` |
| timestamp | `Timestamp`: microseconds since 1970 |
| date | `CalendarDate`: days since 1970-01-01 |
| json | `JSON` |
| list | `[Value]` read; an array of any of these is accepted |

`Value` has a reader for each kind (`intValue`, `stringValue`,
`timestampValue`, ...), nil when the value is of another kind or NULL.
A row is read by name, `row["subject"]`, or by place, `row[0]`; a name
the row does not have stops the program, as an index past an array's
end does, and `row.get("subject")` is the optional form.

**Timestamps** are microseconds since 1970-01-01T00:00:00Z, read and
written exactly. `Timestamp(date)` and `timestamp.date` convert to and
from a `Date`, to the precision a `Date`'s `Double` of seconds keeps; a
`Timestamp` prints as RFC 3339 in UTC, as the server does. A
`CalendarDate` is made from a year, a month and a day, and is checked.
Both hold every time and day the database holds, far outside the years
a `Date` is precise for.

**Decimals** are kept as a sign, up to 127 bits of digits and a scale,
and are never rounded: `DecimalValue("12.34")`, or
`DecimalValue(mantissa: 1234, scale: 2)`. Two are equal when their
numbers are (5 and 5.00); `description` keeps the scale, so 5 read from
a column of scale 2 prints `5.00`.

**JSON** is a `JSON` value, so it is never mistaken for text or a list:
`["a": [1, 2.5], "b": .null] as JSON`, or `JSON.parse(text)`. Object
members keep their order, which for what the server sends is the order
it stores: by length, then by bytes. The server keeps an integer inside
JSON exactly from -2^63 to 2^64-1, which is what `JSON`'s `int` and
`uint` hold; a larger one is a `double`.

## TLS

This client has no TLS (see above), so a connection is always in the
clear, the password included. That is right only on a network nobody
else can listen on. A server started with a certificate refuses such a
connection, with `.accessDenied`, unless it was told
`DATABASE_TLS=optional`.

The URL settings `tls=on`, `tls_ca=<file>` and `tls_name=<name>`, and a
`Config`'s `tls`, are read as in the other clients, and an invalid one
is refused as there; a client with any of them set refuses to connect,
with `.connection`, rather than talk in the clear instead. Where TLS is
needed, reach the server through a TLS tunnel on the same machine, or
use a client of the repository that has it.

## Errors

Everything the server refuses throws `DbError`, with `code` (an
`ErrorCode`), `message`, and for the constraint errors `constraint` and
`table`. A connection that fails, or a message from the server this
client cannot read, is a `DbError` of code `.connection`. A value that
cannot be what it was asked to be, such as a decimal with 31 digits
after the point, throws `ValueError` where it is made, before anything
is sent.

```swift
do {
    _ = try db.insert(Insert.into("users").set("email", email))
} catch let error as DbError where error.violates("users_email") {
    ...
}
```

A request answered `.unavailable` was not carried out, and its
connection is not kept: the database it was opened on was dropped,
restored over or moved to another server. The next request opens a new
connection to the same host, which in a cluster is the router and
finds the database where it now is (`docs/OPERATIONS.md`, "A
cluster").

## Administration

`db.admin` has `createDatabase`, `dropDatabase`, `setPassword`,
`listDatabases`, `checkpoint`, `check`, `stats`, `dump(databases:to:)`
and `restore(replace:from:)`; all but `checkpoint`, `check`, `stats`
and a dump of the connection's own database need the administrator's
password (`Client.connect("database://<admin password>@host")`). A dump
is handed to a closure piece by piece, and a restore reads pieces from
one until it gives an empty piece:

```swift
let admin = try Client.connect("database://<admin password>@database:5454")

let out = FileHandle(forWritingAtPath: "shop.dump")!
_ = try admin.admin.dump(databases: ["shop"]) { piece in out.write(Data(piece)) }

let input = FileHandle(forReadingAtPath: "shop.dump")!
try admin.admin.restore(replace: true) { [UInt8](input.readData(ofLength: 1 << 20)) }
```

## Roles

A role of a database has a password of its own and rights on tables:
read, insert, update, delete, schema. A client connects as one by naming
it, with the role's password where the database's would be:

```swift
let db = try Client.connect("database://shop:<role password>@database:5454?role=reader")
// or, with a Config: set config.role = "reader"
```

A wrong password, the database's own password with a role named, and a
role that is not there are all refused at `connect` with
`.accessDenied`. A statement that needs a right the role lacks throws
`DbError` with the same code, and a message that names the role and the
table: `role "reader" may not read table "orders"`. A revoke binds the
next statement of a client that is already connected.

This client cannot make a role or grant it anything: it does not send
those requests. Roles are made and
granted with the Rust client or on the server's command line (`database
role create|grant|revoke|drop ...`).

## In the application's process

The product `HoieDatabase` of the same package holds the database in
the application's own process and gives this client of it
(`bindings/swift` in the repository). It does so with
`Client.connect(config, connector:)`: the connector opens a `Transport`
for each of the client's connections, which answers the frames the
client writes as a server would, and the address in `config` is not
used.

## Tests

```sh
cargo build -p hoie-database --features tls   # the integration tests start target/debug/database, and ask TLS of it
swift test --filter HoieDatabaseClientTests    # from the repository's root, where Package.swift is
```

- `VectorTests.swift`: every message of `protocol/fixtures/vectors.json`
  (the golden vectors, kept by the Rust crate's own tests) encodes to
  the same bytes here, and every response in it decodes to what it
  describes; a response cut short, or with a byte changed, is an error
  and never a crash.
- `BuilderTests.swift`: the builders say what the Rust builders say.
  Among them the summary index of `Summary.swift`, which is the golden
  vector `request.ddl.create_index.summary`: `IntegrationTests.swift`
  makes it on a server, describes it back as sent, and reads its totals
  after inserts, updates and deletes.
- `ValueTests.swift`: Swift values, URLs, rows and the pool, without a
  server.
- `IntegrationTests.swift`: every kind of request against a real
  server, connecting as a role (the roles themselves are made with the
  server binary's `database role` commands), and how servers that serve
  TLS treat this client. Skipped if no server binary is found;
  `DATABASE_BIN` names one, and one it names that is not there fails
  the tests.

With `DATABASE_TEST_EMBEDDED=1` the same tests run against a directory
held in the test's process by `HoieDatabase`, but for those about what
only a server has. The manifest reads the variable: set, it makes the
client's tests depend on `HoieDatabase`, which links the library built
in `bindings/c`; unset, the client's tests build and run without it.
So the variable must be set when the tests are built as well as when
they run, and a build with it is best kept apart from one without
(`--scratch-path`), as SwiftPM does not rebuild when it changes:

```sh
cargo build --release --manifest-path bindings/Cargo.toml -p hoie-database-c
DATABASE_TEST_EMBEDDED=1 swift test --scratch-path .build/embedded \
    -Xlinker -L$PWD/bindings/target/release -Xlinker -rpath -Xlinker $PWD/bindings/target/release
```
