# The Java client

A synchronous client for the database server, on the standard library
alone: no dependency to add but this one, nothing native. Java 17 or
later.

```xml
<dependency>
  <groupId>kim.hoie</groupId>
  <artifactId>database-client</artifactId>
  <version>0.2.0</version>
</dependency>
```

```java
import static io.github.hoiekim.database.client.Expr.*;

import io.github.hoiekim.database.client.*;
import java.util.List;

Client db = Client.connect("database://shop:secret@database:5454");

db.createTableIfNotExists(new TableDef("mails")
        .column(new ColumnDef("mail_id", Type.UUID).defaultRandomUuid())
        .column(new ColumnDef("user_id", Type.UUID))
        .column(new ColumnDef("subject", Type.TEXT).defaultValue(""))
        .column(new ColumnDef("date", Type.TIMESTAMP).defaultNow())
        .column(new ColumnDef("read", Type.BOOL).defaultValue(false))
        .primaryKey(List.of("mail_id"))
        .index(new IndexDef("mails_user_date").on(List.of("user_id")).onDesc("date").on(List.of("mail_id"))));

// The newest 50 mails of a user: 50 index entries read, 50 rows fetched.
Rows page = db.query(Query.table("mails").index("mails_user_date", KeyRange.eq(List.of(userId))).limit(50));
for (Row mail : page) {
    System.out.println(mail.get("subject") + " " + mail.get("date"));
}

// Several statements as one, as if nothing else wrote while it ran.
long unread = db.transaction(tx -> {
    long n = tx.queryOne(Query.table("mails").index("mails_user_date", KeyRange.eq(List.of(userId)))
            .select("n", count().filter(col("read").eq(false)))).getLong("n");
    tx.update(Update.table("users").key(List.of(userId)).set("unread", n));
    return n;
});
```

The vocabulary is the Rust client's, name for name: `docs/CLIENT.md`
describes what each piece means and how the things usually said in SQL
are said here. `Query.table`, `Update.table` and `Delete.from` return a
`TableQuery`, `TableUpdate` or `TableDelete` that will not compile
until an access method (`key`, `range`, `index`, `search`, `ancestors`,
`descendants`, `whole`, or `planned`) is chosen; when adding this
client to an application, also add the recommended review rule in
`docs/CLIENT.md` ("Preventing accidental full-table scans") to flag
`.whole()`, `.planned()`, and unbounded `KeyRange.all()` on large
tables. The bytes on the wire are `docs/PROTOCOL.md`.

## What differs from the Rust client

- **Names the language takes are spelled otherwise:** `Expr.NULL`
  (`null()`), `Expr.cases` (`case`), `KeyRange.of` (`KeyRange::new`),
  `ColumnDef.defaultValue` (`default`), `TableDef.volatileTable`
  (`volatile`). The constants `PRIMARY` and `ALL` are `Query.PRIMARY` and
  `Query.ALL`, and `Expr.Depth` and `Expr.Rank` are `depth()` and
  `rank()`. Names are in camel case: `primaryKey`, `onConflictUpdate`,
  `isNotNull`. Constructors are `new`: `new TableDef("t")`,
  `new ColumnDef("c", Type.INT)`, `new IndexDef("i")`.
- **Expressions are built with methods:** `col("a").eq(1).and(col("b").gt(2))`,
  and `add`, `sub`, `mul`, `div`, `mod` and `neg` for the arithmetic Java
  has no operators to overload for. A value where an expression goes
  (`eq(1)`, `set("age", 31)`) is a literal; `val(x)` makes one where an
  `Expr` is needed to call a method on.
- **Builders do not change:** each method returns a new builder, so a
  query kept in a variable can be narrowed twice. So does a `Batch`.
- **What Rust has as free functions, enums and options:**
  `Client.moveDatabase(source, destination, name)` is the static method
  for `move_database`; a `Moment` is `Moment.LATEST` (`Moment::End`),
  `Moment.time(instant)` or `Moment.position(generation, offset)`; the
  fields of `Explained` and `RoleRights` are methods; a missing value
  that Rust has as `None`, such as the table of rights held on every
  table, is `null`.
- **It greets the server with protocol version 11**, so it needs a
  server that speaks it: one released with sharded databases
  (`docs/CLIENT.md`, "A sharded database") or since. An older server refuses the greeting with
  `ProtocolMismatch`, which `connect` (or a lazy client's first request)
  throws as a `DbException` of `ErrorCode.PROTOCOL_MISMATCH`; the client
  does not fall back to an older version. Upgrade the server
  first: a server answers every older client as before.
- **A transaction of a sharded database goes through the server the
  client is connected to**, which sends each of its statements on to its
  shard: one round trip more inside the cluster, where the Rust client
  begins the transaction on each shard itself. A statement outside a
  transaction that is for one shard goes straight to that shard, as in
  the Rust client (below).
- `serial(work)` begins a serial transaction on a directory held in the
  application's process, and is `exclusive` over a server
  (`docs/CLIENT.md`).
- **Values that can only be checked at run time are checked when a
  request is built:** a value the database has no kind for, given to
  `val`, `set`, `Prepared` parameters or a batch, throws
  `IllegalArgumentException` there, before anything is sent, where the
  Rust compiler would have refused it.
- **Calls block.** A `Client` may be shared between threads; it keeps a
  pool of connections (8 by default, `?pool=n` in the URL). A
  transaction is used by one thread at a time.
- **A transaction is `AutoCloseable`:** closing one that was not
  committed rolls it back, so in a try-with-resources block the commit is
  written out and an exception rolls back.

```java
try (Transaction tx = db.begin()) {    // exclusive; beginOptimistic(), beginRead()
    tx.insert(Insert.into("audit").set("action", "user.create"));
    tx.commit();
}

try (LockGuard guard = db.lock("shop.migrate")) {   // a named lock, held until the block ends
    migrate(db);
}
```

A transaction or a lock guard holds a connection of the pool until it
ends: one that is neither ended nor closed keeps its connection, and on
the server its locks, for as long as the client lives.

## Transactions

`db.transaction(work)` runs `work` beside other writers and commits; on
a conflict it runs it again, as in the Rust client: `optimistic_runs`
times beside the others (2 by default; `?optimistic_runs=n` in the URL,
or `Config.withOptimisticRuns(n)`), then once as the database's only
writer, which cannot conflict. With 0 it goes to the lock at once. While
more than a third of the first runs of a client's transactions
conflict, conflicts are the rule: a transaction that conflicts is not
run beside the others a second time, and only one in eight is run
beside them first at all, to notice when they are over. The others wait
for the lock straight away. `db.exclusive(work)` and `db.read(work)`
run `work` once.

These three begin on the server with their first statement, in the
same request (`BeginWith`): a transaction that runs no statement sends
nothing at all, an exclusive one waits for the write lock only once it
has something to do, and a reading one sees what was committed up to
its first statement. A first statement that could not be written was
never sent, and the next one begins the transaction. `db.begin()`,
`beginOptimistic()` and `beginRead()` begin at once.

## Prepared statements and batches

A statement prepared once is sent with its first run on a connection
and by its number after that; the server parses and plans it once.
`Expr.param(n)` is the n-th value given to the run:

```java
Prepared byUser = new Prepared(Query.table("mails")
        .index("mails_user_date", KeyRange.eq(List.of(Expr.param(0)))).limit(50));
Rows page = db.execute(byUser, List.of(userId));
db.execute(byUser, List.of(otherUserId));          // only the number and the value go
tx.execute(byUser, List.of(userId));               // in a transaction too
```

A `Prepared` is shared by every client and connection; each connection
sends the statement the first time it runs it. The server keeps 256
statements a connection: a run the server answers `NOT_PREPARED` is sent
again with its statement, by itself, so this is never thrown. The
database held in the application's own process (a `Connector`, as the
package `kim.hoie:database` makes) keeps no statements: there each run
hands it the statement whole, which costs no more than any other request
does there.

A `Batch` is statements sent in one request and run as one transaction
of their own, which commits only if each succeeds. `expect(n)` after a
statement says how many rows it must change; if it changes another
number, the whole batch is undone and `ErrorCode.UNMET` thrown. Each
statement has its own `Rows`:

```java
List<Rows> results = db.batch(new Batch()
        .add(Update.table("accounts").key(List.of(1)).set("balance", col("balance").sub(30))).expect(1)
        .add(Update.table("accounts").key(List.of(2)).set("balance", col("balance").add(30))).expect(1)
        .addPrepared(byUser, List.of(userId)));
```

A `Batch` does not change: `add` and `expect` return a new one. An
empty batch sends nothing and returns an empty list.

## Explain and the whole table

`db.explain(query)` (and `explainPrepared(prepared, values)`) runs a
query and answers with what it read in place of its rows: an
`Explained` with `indexEntries()`, `rowsRead()`, `rowsReturned()`,
`took()` and `way()`, the way into each table it read, in words. Only a
query is explained; anything else is `INVALID_REQUEST`.

`Query.table("t").whole()` reads every row of the table in primary key
order, on purpose: the server never replaces it with a range of its own
choosing, as it may for a query that names no way in. `reverse()`
leaves it as it is.

```java
Explained cost = db.explain(Query.table("mails").whole().filter(col("read").eq(false)));
// cost.way(): "\"mails\" by the whole table"
```

## Summary indexes

A summary index keeps totals per group as rows change, so a grouped
aggregate costs its groups, not its rows (`docs/CLIENT.md`, "Summary
indexes"). It is made as the Rust client makes it: `on`, `onEach` and
`filter`, then `summary(names, totals)`, each total an
`IndexDef.total(name, aggregate)` of `count()`, `count().filter(..)`,
`sum(x)`, `min(x)` or `max(x)`:

```java
import static io.github.hoiekim.database.client.Expr.*;
import static io.github.hoiekim.database.client.IndexDef.total;

IndexDef byCustomer = new IndexDef("orders_by_customer")
        .on(List.of("customer"))
        .onEach(col("tags"))
        .filter(col("amount").ge(0))
        .summary(List.of("customer", "tag"), List.of(
                total("count", count()),
                total("unpaid", count().filter(col("paid").eq(false))),
                total("total", sum(col("amount"))),
                total("latest", max(col("placed")))));
db.createIndex("orders", byCustomer);      // or in the table: new TableDef("orders")...index(byCustomer)

// One row per group: customer, tag, count, unpaid, total, latest.
Rows groups = db.query(Query.table("orders").index("orders_by_customer", KeyRange.eq(List.of("ann"))));
```

`describe()` gives a summary index with a `summary()` that is not null,
holding its `names()` and its `totals()`.

## Values

| Database | Java |
|---|---|
| NULL | `null` |
| bool | `Boolean` |
| int (64-bit) | `Long`; `Integer`, `Short`, `Byte` and a `BigInteger` that fits 64 bits are accepted |
| float | `Double` (`Float` is accepted) |
| decimal | `BigDecimal`, exact; at most 30 digits after the point |
| text | `String` |
| bytes | `byte[]` |
| uuid | `UUID` |
| timestamp | `Instant` (`OffsetDateTime` and `ZonedDateTime` are accepted) |
| date | `LocalDate` |
| json | read: the parsed value. Written: a `Map`, or `new Json(value)` for anything else |
| list | `List` |

A value is read as the type in the middle of a row's `Object`s, and
`row.get(name, Long.class)`, `row.getLong(name)` and `row.getString(name)`
cast it.

**Timestamps** are microseconds since 1970-01-01T00:00:00Z, and every one
the database holds is an `Instant`. One written is converted exactly, to
the microsecond; a part finer than that is dropped, which moves it to the
microsecond at or before it. A `LocalDateTime` names no moment until it
is given a zone, so it is refused rather than taken to be in some zone.
Every date the database holds is a `LocalDate`.

**JSON** must be told from text and from lists when written: `"x"` is
text and `List.of(1, 2)` is a list, so a JSON string or array is written
`new Json("x")` or `new Json(List.of(1, 2))`. A `Map` can only be JSON
and needs no wrapper. Read back, an object is a `LinkedHashMap` with its
keys in the order the server stores them (by length, then by bytes), an
array an `ArrayList`, a whole number a `Long` (a `BigInteger` beyond it)
and any other number a `Double`. The server keeps an integer inside JSON
exactly from -2^63 to 2^64-1 and reads a larger one as a float, so one
beyond that throws `IllegalArgumentException`; a `Double` writes the
float. Arrays and objects nest at most 100 deep, as on the server.

## TLS

Without a setting a connection is in the clear, the password included,
which is right only on a network nobody else can listen on; a server
started with a certificate refuses such a connection unless it was told
`DATABASE_TLS=optional`. The settings go in the URL, or in the `Tls` of
a `Config`:

```java
// The server's certificate must be signed by an authority in this file, and by no other.
Client.connect("database://shop:secret@database:5454?tls_ca=%2Fetc%2Fdatabase%2Fca.pem");
// Reached by an address, or by a name the certificate does not carry.
Client.connect(new Config("10.0.0.5", 5454).withDatabase("shop").withPassword("secret")
        .withTls(Tls.authority("/etc/database/ca.pem").name("database.example.com")));
// Signed by a public authority.
Client.connect("database://shop:secret@database.example.com?tls=on");
```

| URL | `Config.withTls` | |
|---|---|---|
| `tls=on` | `Tls.system()` | TLS, the server verified against the JVM's trusted authorities |
| `tls_ca=<file>` | `Tls.authority(file)` | verified against the authorities in that PEM file, and no other |
| `tls_name=<name>` | `.name(name)` | the name or address the certificate must be for, where that is not the host |
| `tls_cert=<file>` | `Tls.certificate(file)` | the server must present exactly the first certificate of that PEM file |
| `tls=off` | `null` | in the clear: the default |

`tls_ca`, `tls_cert` and `tls_name` turn TLS on by themselves; `tls=off`
beside any of them, or `tls_ca` beside `tls_cert`, is an invalid URL. A
client that asks for TLS always verifies the certificate: there is no
setting that encrypts without verifying, and no falling back to a
connection in the clear. With `tls_ca` or the system's authorities the
name the certificate is for is verified too, as the Rust client verifies
it: only against the certificate's subjectAltName DNS names and
addresses, never its common name, without regard to case, with `*` only
as a whole leftmost label standing for one label, and never for an
address. Each certificate of a `tls_ca` file, or of the JVM's trusted
authorities, is taken as the issuer of one in the server's chain: an
intermediate authority alone will do, the server's own certificate alone
will not unless it is self-signed. Every certificate below the trusted
authority, the server's own included (a self-signed one is both), is
then asked what the Rust client asks, where the JVM asks less: to be
within its dates and of version 3; to mark critical no extension but
keyUsage, subjectAltName, basicConstraints, nameConstraints,
cRLDistributionPoints and extendedKeyUsage; if it names its uses
(extendedKeyUsage), to name serverAuth itself, not anyExtendedKeyUsage
or Server Gated Cryptography; to be signed with RSA (PKCS#1, or PSS as
the Rust client encodes it) over SHA-256, -384 or -512, ECDSA over
SHA-256 or -384, or Ed25519, by a key, the trusted authority's included,
of RSA of 2048 to 8192 bits with an odd exponent of 3 to 2^33-1 (each
written as a DER INTEGER, with no needless leading zero), EC on
P-256 or P-384 (an uncompressed point), or Ed25519; to be an
authority (basicConstraints CA:TRUE, within the pathLenConstraint of
any intermediate above it) unless it is the server's own, and not to be
one if it is, with at most six authorities between the trusted one and
the server's own;
not to have, nor the trusted authority, a key the Rust client
distrusts (eMudhra's G3 authorities);
and to have names within the nameConstraints of the trusted authority
and of every certificate above it. No certificate is looked up to be
revoked, as the Rust client does not look, unless this Java is told to
with `-Dcom.sun.net.ssl.checkRevocation=true`. Only a
file's `CERTIFICATE` blocks are read, so a private key beside them is
passed over; a file with none is refused. With `tls_cert` nobody's
word is taken for the certificate, and its name and dates are not
looked at: holding the file is knowing the server, as for a server with
a certificate of its own making. A server that cannot be verified, or
that serves no TLS, throws a `DbException` of code `CONNECTION` before
the password is sent. In every mode the name (`tls_name`, or the host)
must be a DNS name or an address, as the Rust client asks: an empty one
(a host of `[]`, or `.name("")`) is a `CONNECTION` error before anything
is dialed. Only TLS 1.3 is spoken.

## A Unix domain socket

A server on the same machine may also listen on a Unix domain socket
(`DATABASE_SOCKET`). `?socket=<path>` in the URL, percent-encoded, or
`Config.withSocket(path)`, connects there instead of to the host and
port, which are then not used:

```java
Client.connect("database://shop:secret@localhost?socket=%2Frun%2Fdatabase%2Fdatabase.sock");
Client.connect(new Config("localhost").withSocket("/run/database/database.sock").withDatabase("shop").withPassword("secret"));
```

A socket is not encrypted, and needs none: TLS beside it is an invalid
URL, and a `Config` with both cannot be made.

## Errors

Everything the server refuses throws `DbException`, an unchecked
exception with `code()` (an `ErrorCode`), `message()`, and for the
constraint errors `constraint()` and `table()`. A value Java holds that
the database has no kind for throws `IllegalArgumentException` before
anything is sent.

```java
try {
    db.insert(Insert.into("users").set("email", email));
} catch (DbException e) {
    if (e.violates("users_email")) {
        // ...
    }
}
```

A request answered `UNAVAILABLE` was not carried out, and its connection
is not kept: the database it was opened on was dropped, restored over or
moved to another server. The next request opens a new connection to the
same host, which in a cluster is the router and finds the database where
it now is (`docs/OPERATIONS.md`, "A cluster").

## Administration

`db.admin()` has `createDatabase`, `dropDatabase`, `setPassword`,
`listDatabases`, `checkpoint`, `check`, `stats`, `dump(out)` and
`restore(source)` (and `restore(source, true)` to replace a database
that is there); all but `checkpoint`, `check`, `stats` and a dump of the
connection's own database need the administrator's password
(`Client.connect("database://<admin password>@host")`). `dump` and
`restore` take an `OutputStream` and an `InputStream`.

A server with an archive (`DATABASE_ARCHIVE`) also answers these, with
the server's report as text:

- `base()`, `base(List.of("shop"))`: takes a base of every database, or
  of those named, into the archive now.
- `archive("shop", commits)`: what the archive holds of a database's
  history, and whether it is whole; with `commits`, each commit with
  its position.
- `recover(from, moment, target, replace, password)`: restores the
  history `from` as it was at `moment` under the name `target`, over a
  database of that name only with `replace`, and with `password` for a
  new one (empty to keep the one it had). A `Moment` is
  `Moment.LATEST`, `Moment.time(instant)` (or `timeMicros`), or
  `Moment.position(generation, offset)` as `archive(name, true)` lists
  them.

A server built with the cluster feature holds and moves databases:

- `hold("shop")` returns a `Held`: until it is released (or closed, or
  its connection lost) the database takes no writes and reads go on.
  `held.dropDatabase()` drops it on the connection that holds it. A
  `Held` keeps one of the client's connections.
- `Client.moveDatabase(source, destination, "shop")` moves a database
  with everything it holds, roles and password included, from one
  server to another: held, copied, and dropped from the source once the
  destination has all of it. Both are clients with each server's
  administrator's password, and the source's pool needs two
  connections. A move that fails, or is cut off, before the destination
  has been sent the end of the restore leaves the database on the
  source, taking writes again, and nothing at the destination. After
  that, a connection to the source lost while it drops the database, or
  to the destination once it has been sent the end of the restore,
  throws an error that says what is not known and what to look at, and
  nothing is removed; a move cut off there (the process or the source
  killed) may leave the database on both, and the source's, which takes
  writes again, is the one to keep.
- On a server of a cluster, `detach("shop")` lets a database go to the
  cluster's archive, and `attach("shop", force)` asks for it; `force`
  takes it from a server that is gone for good, at the price of what it
  committed since its last log file reached the archive.

A cluster also holds sharded databases: one database to the
application, at one URL, whose tables are split between shards
(`docs/CLIENT.md`, "A sharded database").

```java
admin.admin().createShardedDatabase("shop", "<password>", 16);   // 16 shards: a power of two, from 1 to 1024
Client db = Client.connect("database://shop:<password>@router:5454");
db.createShardedTable(orders, List.of("customer"));               // split by the first column of its primary key
db.createReferenceTable(items);                                   // copied whole into every shard
```

- `createShardedDatabase` is asked of a server of the cluster, with the
  administrator's password. `createShardedDatabaseIfNotExists` leaves a
  database of that name as it is.
- `shardDatabase(name, shards, tables)` makes a database sharded where
  it is, of at least `shards` shards, with nothing copied and writes
  refused only for moments (`docs/SCALING.md`, section 7). Of a database
  that is not sharded, each `ShardKey` of `tables` names one of its
  tables with the columns it is split by, the first of its primary key,
  or none for a reference table: `List.of(new ShardKey("accounts",
  List.of("id")), new ShardKey("items", List.of()))`. A table that may
  not be that is refused by name, and nothing is changed. Of a sharded
  database, `shardDatabase(name, shards)` splits shards until there are
  `shards`.
- `createShardedTable(table, keyColumns)` takes the table's shard key:
  the first column of its primary key, or the first several. Other
  columns, or none, throw `DbException` with `ErrorCode.INVALID_REQUEST`
  before anything is sent. The server refuses `createTable` on a sharded
  database. Every other call is the one it is on any database, and
  `docs/CLIENT.md` says what a statement or a transaction may do there.
- `db.transaction(work)` may write on several shards. `exclusive` and
  `begin()` are the only writer of one shard, and a statement of theirs
  for a second is refused with `ErrorCode.SEVERAL_SHARDS`. Where
  `transaction` has gone over to its run as the only writer
  ("Transactions") and is refused so, it runs `work` beside the other
  writers again, up to 24 runs in all, and then throws the last
  conflict.
- Where the server's greeting says the database is sharded, the client
  reads its shard map once, with the tables, and from then on sends a
  statement outside a transaction (`query`, `insert`, `update`,
  `delete`, `execute` or `batch`) that names the shard key of every row
  it is for, all in one shard, straight to that shard: shard `n` of
  `shop` as the database `shop--<n>`, with the client's password, role,
  options and TLS, on connections of its own opened when first needed.
  It then costs what it costs on any database. A query that names no
  way in (`planned()`), or the rows of an update or a delete, counts as
  naming its shard key too where its filter is conditions joined by
  `and` alone, each comparing a column of its table with a value of the
  column's own type (or `isNull()`), and one says each column of the
  shard key `eq` one value: such a filter fails on no row, so leaving
  out the other shards' rows changes nothing. A statement that reads
  only reference tables goes to any shard. Everything else, every
  transaction included, goes through the server the client is connected
  to, which sends it on. A value given for the shard key counts only if
  it is of its column's own type (a `Long` or another integer for an int
  column, never `"1"` or `1.0`); a statement given another goes to the
  database itself. A shard that says the map is old
  (`ErrorCode.WRONG_SHARD`) has run nothing: the client reads the map
  again and sends the statement to the database itself that once. Any
  other error is thrown, as on any connection, and nothing is sent twice.

## Roles

A role of a database has a password of its own and rights on tables:
read, insert, update, delete, schema. A client connects as one by naming
it, with the role's password where the database's would be:

```java
Client db = Client.connect("database://shop:<role password>@database:5454?role=reader");
// or, with a Config:
Client.connect(new Config("database", 5454).withDatabase("shop").withPassword("<role password>").withRole("reader"));
```

A wrong password, the database's own password with a role named, and a
role that is not there are all refused at `connect` with
`ErrorCode.ACCESS_DENIED`. A statement that needs a right the role lacks
throws `DbException` with the same code, and a message that names the
role and the table: `role "reader" may not read table "orders"`. A revoke
binds the next statement of a client that is already connected.

Roles are made and given rights by a client with the database's own
password, through `db.roles()`:

```java
Roles roles = db.roles();
roles.create("reader", "<role password>");          // createIfNotExists leaves one that is there as it is
roles.grant("reader", Rights.READ, "orders");
roles.grant("clerk", Rights.parse("read, insert"), "orders");
roles.grantEverywhere("auditor", Rights.READ);       // every table
roles.revoke("clerk", Rights.INSERT, "orders");       // revokeEverywhere takes back what grantEverywhere gave
roles.setPassword("reader", "<new password>");       // connections already open stay open
roles.drop("clerk");                                 // dropIfExists
List<RoleRights> all = roles.list();                 // role, table (null for every table), rights
```

`Rights` are `READ`, `INSERT`, `UPDATE`, `DELETE` and `SCHEMA`, joined
with `and` (`WRITE` is insert, update and delete; `ALL` is all five), or
read from their names with `Rights.parse`. A role's own client cannot
make or change roles.

## In the application's process

The package `kim.hoie:database` holds the database in the
application's own process and gives this client of it (`bindings/java`
in the repository). It does so with `Client.connect(config, connector)`:
the `Connector` opens a `Transport` for each of the client's
connections, which answers the frames the client writes as a server
would, and the address in `config` is not used.

## Tests

```sh
cargo build -p hoie-database --features tls,cluster   # the integration tests start target/debug/database, and ask TLS and the cluster of it
cd clients/java
mvn verify
```

- `VectorsTest`: every message of `protocol/fixtures/vectors.json` (the
  golden vectors, kept by the Rust crate's own tests) encodes to the same
  bytes here, and every response in it decodes to what it describes.
- `BuildersTest`: the builders say what the Rust builders say. Among
  them the summary index of `Summaries`, which is the golden vector
  `request.ddl.create_index.summary`: `IntegrationTest` makes it on a
  server, describes it back as sent, and reads its totals after inserts,
  updates and deletes.
- `ValuesTest`: Java values, URLs and rows, without a server.
- `NewRequestsTest`: the requests of protocol versions 3 to 11, byte for
  byte as `docs/PROTOCOL.md` gives them, the settings that came with
  them, and, against a transport that answers what each test says,
  prepared statements sent again when the server let them go, the
  retry loop, transactions begun with their first statement, and a
  move that fails at each step.
- `ShardsTest`: the hash of a shard key, byte for byte as
  `docs/PROTOCOL.md` gives it, the shard map read, the shard each kind
  of statement goes to, and what a transport whose database is sharded
  is sent: a statement for one shard on a connection to it, and after
  `WRONG_SHARD` the map again and the statement, whole, to the database.
- `IntegrationTest`: every kind of request against a real server, in the
  clear, under TLS with the certificates of `protocol/fixtures/tls` and
  with ones `Pki` makes as each test runs, by `openssl` (3.x) on the
  `PATH`, and over a Unix domain socket; roles made, granted and connected as; a
  server with an archive; holding, moving, letting go of and asking for
  databases on servers started with a cluster of their own; and a
  sharded database on a server that is a cluster of one, with a statement
  for one shard sent straight to it. Skipped
  if no server binary is found; `DATABASE_BIN` names one, and the tests
  fail if it is not there. A binary built without the cluster feature
  fails the tests of moves, saying so.

With `DATABASE_TEST_EMBEDDED=1` the integration tests run against a
directory held in the test's process by the package
`kim.hoie:database`, but for those about what only a server
has. That package depends on this one, so this one cannot depend on it
back: the tests reach `io.github.hoiekim.database.Embedded` by
reflection, and the Maven profile `embedded`, which the variable turns
on, puts the classes compiled in `bindings/java` and the native library
built in `bindings/target/debug` on the tests' paths.

```sh
mvn install -DskipTests                                    # the package bindings/java depends on
cargo build --manifest-path ../../bindings/Cargo.toml -p hoie-database-java
(cd ../../bindings/java && mvn compile)
DATABASE_TEST_EMBEDDED=1 mvn verify
```
