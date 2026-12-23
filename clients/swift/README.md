# The Swift client

A synchronous client for the database server, on Foundation, the
system's sockets and the system's TLS alone: no dependency to fetch,
nothing compiled but Swift. Swift 5.9 or later, on Linux and macOS. On
Linux, building it needs OpenSSL's headers (the package `libssl-dev`, or
`openssl-devel`), which TLS is made with; on macOS TLS is Apple's
Network framework, and nothing is needed.

```swift
// Package.swift
dependencies: [
    .package(url: "https://github.com/hoiekim/database", from: "0.2.0"),
],
targets: [
    .target(name: "App", dependencies: [
        .product(name: "HoieDatabaseClient", package: "database"),
    ]),
]
```

Each release of the repository is tagged with its bare version, as
SwiftPM looks for.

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
usually said in SQL are said here. `Query.table`, `Update.table` and
`Delete.from` return a `TableQuery`, `TableUpdate` or `TableDelete`
that will not compile until an access method (`key`, `range`, `index`,
`search`, `ancestors`, `descendants`, `whole`, or `planned`) is chosen;
when adding this client to an application, also add the recommended
review rule in `docs/CLIENT.md` ("Preventing accidental full-table
scans") to flag `.whole()`, `.planned()`, and unbounded
`KeyRange.all()` on large tables. The bytes on the wire are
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
- **It greets the server with protocol version 11** (`protocolVersion`),
  so it needs a server that speaks it: one released with sharded databases
  (`docs/CLIENT.md`, "A sharded database") or since. An older server refuses the
  greeting with `.protocolMismatch`, which `connect` throws; the client
  does not fall back to an older version. Upgrade the server first: a
  server answers every older client as before.
- **A prepared statement is a `Prepared`**, made from any statement:
  `Prepared(Query.table("t").key([param(0)]))`, run with
  `db.execute(prepared, [5])`. The values are `[any ValueConvertible]`,
  so they may be of different types without being made `Value`s first.
- **Rights are a `Rights` value**, combined with `|` or written as a
  list: `.read`, `[.insert, .update]`, `.write`, `.all`.
  `Rights.parse("read, insert")` reads them by name.
- **`moveDatabase(_:from:to:)` is a function of its own**, as in the
  Rust client, and needs no feature to be turned on: it works with any
  source server built with `cluster`.
- **A transaction of a sharded database goes through the server the
  client is connected to**, which sends each of its statements on: one
  round trip more inside the cluster, where the Rust client runs it on
  the shards itself. Outside a transaction a statement for one shard
  goes straight to it, as with the Rust client: told by the server's
  greeting that the database is sharded, the client reads its shard map
  (and its tables) once, and sends a query, insert, update, delete,
  prepared statement or batch whose rows are all one shard's by their
  shard key to that shard, as the database `shop--<n>` with the same
  password, role, options and TLS; one that reads only reference tables
  to any shard; and everything else to the server it is connected to.
  A statement names its rows' shard by key ranges that fix the shard
  key, by the rows it inserts, or, for a query of no way in (`planned`),
  by a filter of `and`ed comparisons of its own columns with values of
  their own types, one of which is the shard key `eq` one value. A
  shard that refuses a statement with `.wrongShard` (the shards changed
  since the map was read) has the client read the map again and send
  the statement to the database itself, that once.
- **TLS is the system's**: OpenSSL on Linux, the Network framework on
  macOS (see "TLS" below).
- **`serial(work)` begins a serial transaction** on a directory held in
  the application's process (below), and is `exclusive` over a server
  (`docs/CLIENT.md`).
- **Calls block.** A `Client` may be shared between threads; it keeps a
  pool of connections (8 by default, `?pool=n` in the URL). A
  transaction is used by one thread at a time.
- **A transaction is an object** with `commit()` and `rollback()`; one
  that is dropped without either closes its connection, which rolls it
  back. `db.exclusive { tx in ... }` and `db.read { tx in ... }` commit
  when the closure returns and roll back when it throws.
  `db.transaction { tx in ... }` is the one that runs the closure again
  after a conflict, as in the Rust client: twice beside other writers
  (`optimisticRuns` in the `Config`, `?optimistic_runs=n` in the URL),
  then as the database's only writer. These three begin the transaction
  with its first statement, in one request; `begin()`,
  `beginOptimistic()` and `beginRead()` begin it at once.

```swift
let tx = try db.begin()               // exclusive; beginOptimistic(), beginRead()
_ = try tx.insert(Insert.into("audit").set("action", "user.create"))
try tx.commit()

let held = try db.lock("shop.migrate")  // a named lock, held until unlock()
defer { try? held.unlock() }
try migrate(db)
```

## Prepared statements, batches and explain

```swift
// Once, when the application starts.
let byToken = Prepared(Query.table("sessions").index("sessions_token", KeyRange.eq([param(0)])))
let touch = Prepared(Update.table("sessions").key([param(0)]).set("seen", now()).set("ip", param(1)))

// For each request.
let session = try db.execute(byToken, [hash]).opt()
_ = try db.execute(touch, [id, ip])

// A transaction sent whole: every statement or none, in one round trip.
let results = try db.batch(Batch()
    .add(Update.table("accounts").key([from]).filter(col("balance").ge(amount)).set("balance", col("balance").sub(amount)))
    .expect(1)
    .add(Update.table("accounts").key([to]).set("balance", col("balance").add(amount)))
    .expect(1)
    .addPrepared(touch, [id, ip]))

// What a query made the server read, and by which way in.
let cost = try db.explain(Query.table("mails").planned().filter(col("subject").eq("hello")).limit(50))
print(cost.rowsRead, cost.rowsReturned, cost.took, cost.way)
let whole = try db.query(Query.table("mails").whole())   // the whole table, in key order
```

A statement is sent to the server once per connection, then only its
number and the values; one the server let go of is sent again, which
the caller does not see. A batch that does not meet an `expect` throws
`DbError` with code `.unmet`, and nothing of it took effect.
`explainPrepared(prepared, [values])` explains a prepared query, and a
transaction has `execute` and `explain` too.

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

```swift
let db = try Client.connect("database://shop:secret@db.example.com?tls=on")              // the system's authorities
let own = try Client.connect("database://shop:secret@10.0.0.5?tls_ca=%2Fetc%2Fdb%2Fca.pem&tls_name=db.internal")
let pinned = try Client.connect("database://shop:secret@10.0.0.5?tls_cert=%2Fetc%2Fdb%2Fserver.pem")
// or config.tls = Tls(), Tls.authority(path, name: ..), Tls.certificate(path)
```

The rules are the other clients': the server is verified before the
greeting, which carries the password, is sent; only TLS 1.3 is spoken;
and a connection that cannot be verified fails with `.connection`, never
going on in the clear. `tls=on` takes the authorities the system trusts,
`tls_ca` those of that PEM file and no other (an intermediate
authority's as well as a root's; the server's own certificate, unless it
is its own issuer, named so and signed by its own key, is none, and
beside them is passed over; as its own issuer it is refused where it
constrains names, which the Rust client refuses only where its
names fall outside them), `tls_name`
the name the certificate must be for when it is not the host, and
`tls_cert` exactly the first certificate of that file, whatever it is
for. With `tls=on` and `tls_ca` alike, on Linux as on macOS, the chain
the system's TLS verified is then held to the rules of the Rust client
that the system's TLS does not hold: the server's certificate and each
authority between it and the one the chain ends at are of version 3,
list serving TLS itself where they say what they are for (Server Gated
Cryptography is not that), are critical in no extension the Rust
client does not read, and are signed with ECDSA (SHA-256 or SHA-384),
Ed25519, or RSA (PKCS #1 v1.5 or PSS, SHA-256 to SHA-512); every key of
the chain is EC on P-256 or P-384 (its point uncompressed), Ed25519, or
RSA of 2048 to 8192 bits (its exponent odd, from 3 to 2^33 - 1, both
numbers written as DER writes a positive integer), and none of the keys
the Rust client distrusts; the server's certificate is no authority's,
while each between says it is one; and no more than six authorities
stand between the two. A file
that cannot be read, or holds no certificate, is told as that before
anything is sent.
TLS and `socket` together are refused.

On Linux the TLS is the system's OpenSSL (1.1.1 or later), and the
authorities the system trusts are those of the first of the usual bundle
files there is, or of `SSL_CERT_FILE`. The certificate is read there as
the other clients read it: it is for the names and addresses it lists,
never for its subject's common name, a wildcard standing for the whole
leftmost label only. On macOS it is the Network framework, and the
system's keychains. There `tls=on` is held to the system's own rules for
a TLS server's certificate; with `tls_ca` the chain is verified to the
file's authorities, and the names of the server's certificate are read
as the other clients read them, so a private authority's certificate need not
follow the system's added rules (such as no more than 825 days between
its dates). There a certificate of the file that names itself as its
issuer is taken as signed by its own key only where that signature is
ECDSA or RSA (PKCS #1 v1.5) with SHA-256, SHA-384 or SHA-512; signed any
other way, it is refused.

The connect timeout holds for the Unix domain socket too: a server too
busy to take the connection is waited for until then (on Linux; macOS
refuses the connection at once).

## On the same host

`?socket=/run/database/database.sock` (`Config.socket`) connects through
the server's Unix domain socket (its `DATABASE_SOCKET`) instead of TCP;
the host and port are then not used.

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
and `restore(replace:from:)`; `base`, `archive` and
`recover(from:to:target:replace:password:)` for a server with an
archive (`docs/OPERATIONS.md`, "Restoring to a moment"); `hold`, which
`moveDatabase(_:from:to:)` uses; and `attach`, `detach`,
`createShardedDatabase(_:password:shards:)` and
`shardDatabase(_:shards:tables:)` for a server
of a cluster. All but `checkpoint`, `check`, `stats` and a dump of the
connection's own database need the administrator's password (`Client.connect("database://<admin password>@host")`). A dump
is handed to a closure piece by piece, and a restore reads pieces from
one until it gives an empty piece:

```swift
let admin = try Client.connect("database://<admin password>@database:5454")

let out = FileHandle(forWritingAtPath: "shop.dump")!
_ = try admin.admin.dump(databases: ["shop"]) { piece in out.write(Data(piece)) }

let input = FileHandle(forReadingAtPath: "shop.dump")!
try admin.admin.restore(replace: true) { [UInt8](input.readData(ofLength: 1 << 20)) }

// The database as it stood at a moment, from the archive.
_ = try admin.admin.recover(from: "shop", to: .time(before), target: "shop_then", password: "<password>")

// To another server, with everything it holds.
let other = try Client.connect("database://<admin password>@database-2:5454")
_ = try moveDatabase("shop", from: admin, to: other)
```

A sharded database (`docs/CLIENT.md`, "A sharded database") is made on
a cluster and is one database to the client that connects to it by its
name. `createTable` is refused there: a table is made with
`createShardedTable(_:key:)`, its `key` the first columns of its primary
key, or with `createReferenceTable(_:)`. A `key` that is empty, or is
not the first columns of the primary key, throws `DbError` with code
`.invalidRequest` before anything is sent. The other requests are the
same. `transaction` may write on several shards and commits on all of
them or on none: where it has gone over to a run as the only writer,
which is refused there, it runs beside the other writers again, up to
24 runs in all, and then throws the last conflict. `exclusive` and
`begin` are on one shard, and a statement of theirs for a second shard
is refused with `.severalShards`.

```swift
try admin.admin.createShardedDatabase("shop", password: "<password>", shards: 16)   // a power of two, from 1 to 1024
let shop = try Client.connect("database://shop:<password>@router:5454")
try shop.createShardedTable(orders, key: ["customer"])   // split by the first column of its primary key
try shop.createReferenceTable(items)                     // copied whole into every shard
```

`shardDatabase(_:shards:tables:)` makes a database sharded where it is,
of at least `shards` shards, with nothing copied and writes refused
only for moments. Of one that is not sharded, `tables` names each of
its tables with the columns it is split by, the first of its primary
key, or none for a reference table, as in
`[("accounts", ["id"]), ("items", [])]`; of one that is sharded
already, `tables` is empty, and its shards are split until there are
`shards`.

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

Roles are made and granted by a client that is not one (the database's
password, or the administrator's on that database):

```swift
let roles = db.roles
try roles.create("reporting", password: "<password>")
try roles.grantEverywhere("reporting", .read)            // every table, those made later too
try roles.create("intake", password: "<password>")
try roles.grant("intake", [.insert], on: "events")       // one table
try roles.revoke("intake", .insert, on: "events")
try roles.setPassword("intake", password: "<another>")
try roles.drop("intake")
for held in try roles.list() { print(held.role, held.table ?? "every table", held.rights) }
```

## In the application's process

The product `HoieDatabase` of the same package holds the database in
the application's own process and gives this client of it
(`bindings/swift` in the repository). It does so with
`Client.connect(config, connector:)`: the connector opens a `Transport`
for each of the client's connections, which answers the frames the
client writes as a server would, and the address in `config` is not
used.

Held so, `serial(work)` begins a serial transaction (`docs/CLIENT.md`);
over a server it is `exclusive`.

## Tests

```sh
cargo build -p hoie-database --features tls,cluster   # the integration tests start target/debug/database, and ask TLS of it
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
- `WithoutServerTests.swift`: the bytes `docs/PROTOCOL.md` gives for
  the requests of versions 3 to 7 and of version 11, and, through a
  transport that answers as a script says, which requests the client
  sends: prepared
  statements held back and sent again (and sent whole each time through
  a transport, which keeps none), transactions begun with their
  first statement, the runs `transaction` makes beside other writers as
  conflicts come and go (at the commit, or inside the work) and after a
  run as the only writer that was refused a second shard,
  batches, and the tables of a sharded database, none of them where
  the shard key is not the first columns of the primary key. Also,
  without a server: what the client reads from a
  server's certificate and the authorities above it, which certificates
  of `tls_ca` issued themselves, and, on Linux, a Unix domain socket whose queue
  is full, waited for until the connect timeout.
- `ShardsTests.swift`: the hash of a shard key and the shard map as
  `docs/PROTOCOL.md` gives them, which shard each kind of statement is
  for, and, through a transport that plays a sharded database, that a
  statement for one shard is sent on a connection to that shard, and
  that one refused with `.wrongShard` is sent to the database itself
  once the map is read again.
- `IntegrationTests.swift` and `ServerFeatureTests.swift`: every kind of
  request against a real server, connecting as a role, the archive,
  holding and moving a database (skipped where the server was built
  without `cluster`), a cluster of one server and a sharded database on
  it, whose statements for one shard go straight to it, the Unix domain
  socket,
  and TLS with the certificates of `protocol/fixtures/tls` and with
  certificates the `openssl` command makes for the test (that test is
  skipped where there is no `openssl`). Skipped if
  no server binary is found; `DATABASE_BIN` names one, and one it names
  that is not there fails the tests.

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
