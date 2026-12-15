# The Java client

A synchronous client for the database server, on the standard library
alone: no dependency to add but this one, nothing native. Java 17 or
later.

```xml
<dependency>
  <groupId>io.github.hoiekim</groupId>
  <artifactId>database-client</artifactId>
  <version>0.1.8</version>
</dependency>
```

It is not on Maven Central yet. Until it is, install it from this
repository with `mvn install` in `clients/java`.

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
are said here. The bytes on the wire are `docs/PROTOCOL.md`.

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
  query kept in a variable can be narrowed twice.
- **It greets the server with protocol version 10**, so it needs a
  server that speaks it: one released with summary indexes
  (`docs/CLIENT.md`, "Summary indexes") or since. An older server refuses the greeting with
  `ProtocolMismatch`, which `connect` (or a lazy client's first request)
  throws as a `DbException` of `ErrorCode.PROTOCOL_MISMATCH`; the client
  does not fall back to an older version. Upgrade the server
  first: a server answers every older client as before.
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
- **Calls block.** A `Client` may be shared between threads; it keeps a
  pool of connections (8 by default, `?pool=n` in the URL). A
  transaction is used by one thread at a time.
- **A transaction is `AutoCloseable`:** closing one that was not
  committed rolls it back, so in a try-with-resources block the commit is
  written out and an exception rolls back. `db.transaction(work)` is the
  one that runs `work` again after a conflict, as in the Rust client:
  twice beside other writers, then as the database's only writer.
  `db.exclusive(work)` and `db.read(work)` run `work` once.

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
| `tls=off` | `null` | in the clear: the default |

`tls_ca` and `tls_name` turn TLS on by themselves, and `tls=off` beside
either is an invalid URL. A client that asks for TLS always verifies the
certificate and the name it is for: there is no setting that encrypts
without verifying, and no falling back to a connection in the clear. A
server that cannot be verified, or that serves no TLS, throws a
`DbException` of code `CONNECTION` before the password is sent. Only
TLS 1.3 is spoken. The Rust client's `tls_cert`, which takes one exact
certificate for the server's, is not here.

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

This client cannot make a role or grant it anything: it does not send
those requests. Roles are made and
granted with the Rust client or on the server's command line (`database
role create|grant|revoke|drop ...`).

## In the application's process

The package `io.github.hoiekim:database` holds the database in the
application's own process and gives this client of it (`bindings/java`
in the repository). It does so with `Client.connect(config, connector)`:
the `Connector` opens a `Transport` for each of the client's
connections, which answers the frames the client writes as a server
would, and the address in `config` is not used.

## Tests

```sh
cargo build -p hoie-database --features tls   # the integration tests start target/debug/database, and ask TLS of it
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
- `IntegrationTest`: every kind of request against a real server, in the
  clear and under TLS with the certificates of `protocol/fixtures/tls`,
  and connecting as a role (the roles themselves are made with the server
  binary's `database role` commands). Skipped if no server binary is
  found; `DATABASE_BIN` names one, and the tests fail if it is not there.

With `DATABASE_TEST_EMBEDDED=1` the integration tests run against a
directory held in the test's process by the package
`io.github.hoiekim:database`, but for those about what only a server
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
