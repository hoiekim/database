# The TypeScript client

A client for the database server on Node's standard library alone
(`node:net`, `node:tls`): no runtime dependency. Node 20 or later; an ES module.

```sh
npm install @hoie/database-client
```

```ts
import { Client, ColumnDef, IndexDef, KeyRange, Query, TableDef, Type, Update, col, count } from "@hoie/database-client";

const db = await Client.connect("database://shop:secret@database:5454");

await db.createTableIfNotExists(
  new TableDef("mails")
    .column(new ColumnDef("mail_id", Type.Uuid).defaultRandomUuid())
    .column(new ColumnDef("user_id", Type.Uuid))
    .column(new ColumnDef("subject", Type.Text).default(""))
    .column(new ColumnDef("date", Type.Timestamp).defaultNow())
    .column(new ColumnDef("read", Type.Bool).default(false))
    .primaryKey(["mail_id"])
    .index(new IndexDef("mails_user_date").on(["user_id"]).onDesc("date").on(["mail_id"])),
);

// The newest 50 mails of a user: 50 index entries read, 50 rows fetched.
const page = await db.query(Query.table("mails").index("mails_user_date", KeyRange.eq([userId])).limit(50));
for (const mail of page) console.log(mail.get("subject"), String(mail.get("date")));

// Several statements as one, as if nothing else wrote while it ran.
const unread = await db.transaction(async (tx) => {
  const row = await tx.queryOne(
    Query.table("mails").index("mails_user_date", KeyRange.eq([userId])).select("n", count().filter(col("read").eq(false))),
  );
  await tx.update(Update.table("users").key([userId]).set("unread", row.int("n")));
  return row.int("n");
});

db.close();
```

The vocabulary is the Rust client's, name for name in camelCase:
`docs/CLIENT.md` describes what each piece means and how the things
usually said in SQL are said here. `Query.table`, `Update.table` and
`Delete.from` return a `TableQuery`, `TableUpdate` or `TableDelete`
that will not type-check until an access method (`key`, `range`,
`index`, `search`, `ancestors`, `descendants`, `whole`, or `planned`)
is chosen; when adding this client to an application, also add the
recommended review rule in `docs/CLIENT.md` ("Preventing accidental
full-table scans") to flag `.whole()`, `.planned()`, and unbounded
`KeyRange.all()` on large tables. The bytes on the wire are
`docs/PROTOCOL.md`.

## What differs from the Rust client

- **Names are camelCase:** `orderBy`, `groupBy`, `leftJoin`, `isNull`,
  `inList`, `onConflictUpdate`, `returningAll`, `defaultRandomUuid`,
  `foreignKeyTo`, and so on. Where a name is taken by the language:
  `cases(..)` for `case`, `NULL` for `null()`, `KeyRange.of(lower,
  upper)` for `KeyRange::new`, `depth()` and `rank()` for `Expr::Depth`
  and `Expr::Rank`.
- **No operators:** arithmetic is `add`, `sub`, `mul`, `div`, `mod`,
  `neg`; `now().sub(minutes(5))`.
- **Enumerations are strings:** `call("lower", [..])`, `"cascade"`,
  `"english"`, `"set_null"`. TypeScript checks them.
- **Builders do not change:** each method returns a new builder, so a
  query kept in a variable can be narrowed twice. A builder's `.spec`
  (`.node` for an expression) is the plain data the wire carries, typed
  in `ast`; `describe()` returns those.
- **A transaction must be ended.** JavaScript has no destructor to roll
  one back when it is forgotten, and until it ends it occupies one of
  the pool's connections (8 by default, `?pool=n` in the URL).
  `db.transaction(work)`, `db.exclusive(work)` and `db.read(work)` end
  theirs whatever `work` does; `db.begin()`, `db.beginOptimistic()` and
  `db.beginRead()` hand the transaction to the caller, who calls
  `commit()` or `rollback()`. The same goes for a `LockGuard` and
  `unlock()`, and for the `Held` of `db.admin.hold(name)` and
  `release()` or `dropDatabase()`.
- **`db.transaction(work)` may call `work` more than once,** as in the
  Rust client: see "Transactions".
- **Times are seconds,** in a `number`, where the Rust client has a
  `Duration`: the settings `statementTimeout`, `lockWait` and
  `connectTimeout`, and the `took` of `db.explain(..)`.
- **`Prepared` and `Batch` take builders:** a `Query`, `Insert`,
  `Update` or `Delete`, as the Rust client's `Statement` does. A
  builder's `.spec` alone does not say which of the four it is, and is
  refused.
- **It greets the server with protocol version 11** (`PROTOCOL_VERSION`),
  so it needs a server that speaks it: one released with sharded databases
  (`docs/CLIENT.md`, "A sharded database") or since. An older server refuses the
  greeting with `ProtocolMismatch`, which `connect` rejects with; the
  client does not fall back to an older version. Upgrade the server
  first: a server answers every older client as before.
- **A transaction of a sharded database goes through the server the
  client is connected to,** which sends each of its statements on to its
  shard: one round trip more inside the cluster. The Rust client begins
  it on the shards themselves. A statement outside a transaction is sent
  to its shard as the Rust client sends it (see "Administration").
- `serial(work)` begins a serial transaction on a directory held in
  the application's process, and is `exclusive` over a server
  (`docs/CLIENT.md`).

## Prepared statements

A statement run often is prepared once, with `param(n)` where its
values go, and run with a value for each:

```ts
import { Batch, KeyRange, Prepared, Query, Update, col, param } from "@hoie/database-client";

const byToken = new Prepared(Query.table("sessions").index("sessions_token", KeyRange.eq([param(0)])));
const session = (await db.execute(byToken, [tokenHash])).opt();
```

Each connection sends the statement once, and after that its number
and the values alone. It belongs to no client or connection: build it
once, when the application starts, and use it with any client, in a
transaction or not. A connection whose server has let go of it (the
server keeps 256 a connection) is told so and sends it again, without
the caller seeing. The values are a list, `[value]` for one; `param(n)`
takes a number from 0 to 2^32 - 1.

## Transactions

`db.transaction(work)`, `db.exclusive(work)` and `db.read(work)` begin
the transaction on the server with its first statement, in the same
request: until then it has sent nothing and holds nothing, and one that
runs no statement sends nothing at all. What it sees of the database is
as of that statement. `db.begin()`, `db.beginOptimistic()` and
`db.beginRead()` begin theirs at once.

`db.transaction(work)` runs `work` first beside other writers, and runs
it again when another writer's commit changed what it read: as many
runs beside the others as `optimisticRuns` says (`?optimistic_runs=n`,
2 unless set), then as the database's only writer, which cannot
conflict. While more than a third of the client's transactions conflict
on their first run, one that conflicts goes straight to the write lock,
and only one transaction in eight is run beside the others at all, to
notice when the conflicts are over. `optimisticRuns: 0` runs every
transaction as the only writer. `work` should do nothing but talk to the
database through the transaction it is given; `exclusive` runs once.

## Batches

Statements that need nothing from each other's answers run as one
transaction in one request:

```ts
const [debit, credit] = await db.batch(
  new Batch()
    .add(Update.table("accounts").key([from]).filter(col("balance").ge(amount)).set("balance", col("balance").sub(amount)))
    .expect(1)
    .add(Update.table("accounts").key([to]).set("balance", col("balance").add(amount)))
    .expect(1)
    .addPrepared(record, [from, to, amount]),
);
```

All take effect or none does, and they are on disk when it resolves;
the result is each statement's `Rows`. `expect(n)` says how many rows
the statement before it must affect (a query: return): any other number
stops the batch with `ErrorCode.Unmet`, and nothing of it takes effect.
A `Batch`, like a builder, is not changed by what is built from it.

## Explain

`db.explain(query)`, or `db.explainPrepared(prepared, values)`, runs a
query and says what it made the server read instead of giving its rows:
`indexEntries`, `rowsRead`, `rowsReturned`, `took` (seconds) and `way`,
the way into each table, such as `"mails" by index "mails_user_date",
chosen`. `Query.table(t).whole()` asks for the whole table in key order
as the way in, where the server would otherwise choose one from the
filter.

## Summary indexes

A summary index keeps totals per group as rows change, so a grouped
aggregate costs its groups, not its rows (`docs/CLIENT.md`, "Summary
indexes"). It is made as the Rust client makes it: `on`, `onEach` and
`filter`, then `summary(names, totals)`, each total a `[name, aggregate]`
of `count()`, `count().filter(..)`, `sum(x)`, `min(x)` or `max(x)`:

```ts
import { IndexDef, KeyRange, Query, col, count, max, sum } from "@hoie/database-client";

const byCustomer = new IndexDef("orders_by_customer")
  .on(["customer"])
  .onEach(col("tags"))
  .filter(col("amount").ge(0))
  .summary(["customer", "tag"], [
    ["count", count()],
    ["unpaid", count().filter(col("paid").eq(false))],
    ["total", sum(col("amount"))],
    ["latest", max(col("placed"))],
  ]);
await db.createIndex("orders", byCustomer);      // or in the table: new TableDef("orders")...index(byCustomer)

// One row per group: customer, tag, count, unpaid, total, latest.
const groups = await db.query(Query.table("orders").index("orders_by_customer", KeyRange.eq(["ann"])));
```

`describe()` gives a summary index with `index.kind === "summary"`, its
`names` and its `totals`.

## Values

| Database | Written as | Read as |
|---|---|---|
| NULL | `null` | `null` |
| bool | `boolean` | `boolean` |
| int (64-bit) | a `bigint`, or a `number` that is a safe integer | a `number` if it is a safe integer, else a `bigint` |
| float | any other `number`, or `float(x)` | `number` |
| decimal | `Decimal` | `Decimal` |
| text | `string` | `string` |
| bytes | `Uint8Array` (a `Buffer` is one) | `Uint8Array` |
| uuid | `Uuid` | `Uuid` |
| timestamp | `Timestamp`, or a `Date` | `Timestamp` |
| date | `CalendarDate` | `CalendarDate` |
| json | a plain object, or `json(value)` | the parsed value |
| list | an array | an array |

**Integers.** The database's integers are 64-bit, and a JavaScript
number holds integers exactly only up to 2^53. The rule is stated once:
a `number` is written as an int exactly when `Number.isSafeInteger` says
so, and as a float otherwise (`float(1)` writes a whole number as a
float); a `bigint` is always an int. An int is read as a `number` when
it is a safe integer and as a `bigint` when it is not. `row.int(name)`
and `row.bigint(name)` read a column as one or the other without the
question; the first throws where a number would be inexact.

**Timestamps** are microseconds since 1970-01-01T00:00:00Z. A `Date`
keeps milliseconds only, so a timestamp read from the server is a
`Timestamp`: handed back as a key or a cursor it is the same instant, to
the microsecond. `timestamp.toDate()` gives the `Date`,
`Timestamp.fromDate(date)` the reverse, and a `Date` may be written
directly.

**Decimals** are exact: `Decimal.parse("12.34")`, `decimal.toString()`,
`decimal.toNumber()`. **Dates** are days: `CalendarDate.parse("2026-03-05")`,
`CalendarDate.fromYmd(2026, 3, 5)`. **Uuids**: `Uuid.parse(text)`,
`String(uuid)`. All four turn into their text in `JSON.stringify`.

**JSON** must be told from text and from lists when written: `"x"` is
text and `[1, 2]` is a list, so a JSON string or array is written
`json("x")` or `json([1, 2])`. A plain object can only be JSON and needs
no wrapper. It is read with `JSON.parse`, so an integer inside JSON
beyond 2^53 loses precision as it does anywhere in JavaScript. The
server stores object keys by length, then by bytes, but a JavaScript
object lists keys that look like array indices first, in numeric order:
`{"2":1,"b":2,"10":3}` comes back with the keys `2`, `10`, `b`. Where
the stored order matters, read the column as text,
`col("detail").cast(Type.Text)`, which gives the JSON as stored.

## TLS

Without a setting a connection is in the clear, the password included,
which is right only on a network nobody else can listen on; a server
started with a certificate refuses such a connection unless it was told
`DATABASE_TLS=optional`. The settings go in the URL, or in the `tls` of
a `Config`:

```ts
// The server's certificate must be signed by an authority in this file, and by no other.
await Client.connect("database://shop:secret@database:5454?tls_ca=%2Fetc%2Fdatabase%2Fca.pem");
// Reached by an address, or by a name the certificate does not carry.
await Client.connect({ ...config("10.0.0.5", 5454, "shop", "secret"), tls: { ca: "/etc/database/ca.pem", name: "database.example.com" } });
// Signed by a public authority.
await Client.connect("database://shop:secret@database.example.com?tls=on");
```

| URL | `Config.tls` | |
|---|---|---|
| `tls=on` | `{}` | TLS, the server verified against the authorities Node trusts: its own list, with what `NODE_EXTRA_CA_CERTS` adds |
| `tls_ca=<file>` | `{ ca }` | verified against the authorities in that PEM file, and no other |
| `tls_cert=<file>` | `{ cert }` | the server is whoever presents exactly the first certificate in that PEM file and holds its key: no authority, name or date is asked. For a server with a certificate of its own making |
| `tls_name=<name>` | `{ name }` | the name or address the certificate must be for, where that is not the host |
| `tls=off` | absent | in the clear: the default |

`tls_ca`, `tls_cert` and `tls_name` turn TLS on by themselves, and
`tls=off` beside any of them is an invalid URL; so are `tls_ca` and
`tls_cert` together. A client that asks for TLS always verifies the
server: there is no setting that encrypts without verifying, and no
falling back to a connection in the clear. A server that cannot be
verified, or that serves no TLS, rejects with a `DbError` of code
`Connection` before the password is sent. Only TLS 1.3 is spoken.

Certificates are read as the Rust client reads them. Each certificate in
the `tls_ca` file is an authority by itself, as the issuer of one in the
server's chain: an intermediate alone is enough, but the server's own
certificate is none unless it signed itself (its issuer is its subject,
and its own key made its signature), and even then it is asked what
follows. An intermediate alone as `tls_ca` needs Node 20.18 or 22.9 and
later; an older Node refuses it. With `tls_ca` and with `tls=on` alike,
each certificate below the authority (and the server's own, where it is
its own authority) is of version 3 and within its dates; where it names
the uses of its key, serving itself is one of them (any use is not, nor
is Server Gated Cryptography); it is signed with RSA and SHA-256, -384
or -512 (RSA-PSS too), ECDSA and SHA-256 or SHA-384, or Ed25519; it
marks no extension critical but keyUsage, subjectAltName,
basicConstraints, nameConstraints, cRLDistributionPoints and
extendedKeyUsage; the server's own is no authority's by its
basicConstraints, whatever the uses of its key, and every one above it
is one, within the path length it allows, and at most six of them stand
between the server's own and the authority. The authority itself is
asked only its key: every key of the chain, the authority's included,
is RSA of 2048 to 8192 bits with an odd exponent of 3 to 2^33-1, both
written as DER writes them (no needless leading zero), EC on P-256 or
P-384 with its point uncompressed, or Ed25519, and none is one of the
eMudhra keys webpki distrusts.
The names an authority or an intermediate is constrained to are kept;
the server's own certificate that is its own authority and constrains
names is refused, since Node would not hold it to them. The name
(`tls_name`, or the host) must be one of the certificate's
subjectAltName names or addresses, never its common name, and a `*`
matches one whole leftmost label (`*.example.com`, never
`d*.example.com`). Only the CERTIFICATE blocks of a `tls_ca` or
`tls_cert` file are read, so it may hold the key too. With no name at
all (no host, a host of `[]`, or `tls: { name: "" }`), TLS cannot be set
up: that is a `Connection` error before anything is dialed, after the
files are read, as in the Rust client.

## A Unix domain socket

A client on the server's own host can connect through the socket the
server listens on (its `DATABASE_SOCKET`), which spares each request
the trip through the network stack:

```ts
await Client.connect("database://shop:secret@localhost?socket=%2Frun%2Fdatabase%2Fdatabase.sock");
// or { ...config("localhost", 5454, "shop", "secret"), socket: "/run/database/database.sock" }
```

The host and port are then not used. A socket is not encrypted, and
TLS beside it is refused with `InvalidRequest`. Windows has none: there
a socket is refused with `Connection`.

## Errors

Everything the server refuses rejects with a `DbError`: `code` (an
`ErrorCode`), `codeName`, `message`, and for the constraint errors
`constraint` and `table`. A value JavaScript holds that the database has
no kind for throws `TypeError` or `RangeError` when the request is
built, before anything is sent.

```ts
try {
  await db.insert(Insert.into("users").set("email", email));
} catch (e) {
  if (e instanceof DbError && e.violates("users_email")) { /* taken */ } else throw e;
}
```

A request answered `Unavailable` was not carried out, and its
connection is not kept: the database it was opened on was dropped,
restored over or moved to another server. The next request opens a new
connection to the same host, which in a cluster is the router and
finds the database where it now is (`docs/OPERATIONS.md`, "A
cluster").

## Administration

`db.admin` has `createDatabase`, `dropDatabase`, `setPassword`,
`listDatabases`, `checkpoint`, `check`, `stats`, `dump(write)` and
`restore(source, replace)`; all but `checkpoint`, `check`, `stats` and a
dump of the connection's own database need the administrator's password
(`Client.connect("database://<admin password>@host")`).

With an archive (the server's `DATABASE_ARCHIVE`):
`base(databases)` writes a base of the named databases, or of all of
them; `archive(history, commits)` reports what the archive holds of a
history, with every commit's position and time when `commits`; and
`recover(from, moment, target, replace, password)` makes `target` what
`from` held at a moment: `Moment.End`, `Moment.time(timestamp or date)`
or `Moment.position(generation, offset)` as `archive` lists them.

Between servers built with `cluster`: `hold(name)` holds a database for
a move, so that it takes no write until the `Held` it gives is released
or drops the database; `moveDatabase(source, destination, name)` moves
a database with everything it holds from one server to another, the two
clients having each server's administrator's password, and leaves it on
the source, and nothing at the destination, if anything fails before the
destination has been sent the end of the restore. After that, a lost
connection to either server is reported as not known, with what to look
at, and a move cut off may leave it on both, the source's then taking
writes again and being the one to keep. In a cluster, `attach(name, force)` and
`detach(name)` ask a server to take a database or to let it go.

In a cluster too, `createShardedDatabase(name, password, shards)` makes
a sharded database (`docs/CLIENT.md`, "A sharded database"), and
`createShardedDatabaseIfNotExists` leaves one of that name as it is. A
client of that database makes its tables with the two requests that say
how a table is split, where `createTable` is refused:

```ts
const admin = await Client.connect("database://<admin password>@database:5454");
await admin.admin.createShardedDatabase("shop", "secret", 16);   // 16 shards: a power of two, from 1 to 1024
const db = await Client.connect("database://shop:secret@database:5454");
await db.createShardedTable(orders, ["customer"]);               // split by the first column of its primary key, or the first several
await db.createReferenceTable(items);                            // copied whole into every shard
```

A shard key that is not the first columns of the table's primary key
rejects with `InvalidRequest` before anything is sent. The two are
requests of a `Client`: the tables of a sharded database are changed
outside a transaction. Every other request is the one any database is
sent, and `docs/CLIENT.md` says what a sharded database answers
differently. A transaction that is the only writer is on one shard:
`db.exclusive(work)` and `db.begin()` reject a statement for a second
shard with `SeveralShards`. `db.transaction(work)` may write on several
shards: when its run as the only writer (see "Transactions") is refused
so, it runs `work` beside the other writers again for as long as it
conflicts, up to 24 runs in all, and then rejects with the last
`Conflict`.

A client whose server says in its greeting that the database is sharded
reads the database's shard map and tables with its first statement, and
from then on sends a statement outside a transaction (a query, insert,
update or delete, a prepared one, or a batch) that is for one shard by
its shard key straight to that shard: as the database `<name>--<n>`,
with the same password or role, settings and TLS, on connections of its
own. A query that names no way in (`planned()`) is for one shard too
where its filter gives each column of the shard key one value (`eq` or
`isNotDistinctFrom`) and holds nothing but comparisons of the table's
own columns with values of their types, and `isNull`, joined by `and`. A
statement that reads only reference tables goes to any shard, and
everything else to the database itself, as does every statement of a
transaction. A shard key counts only as values of its columns' own
types: `1` for an int column, never `float(1)` or `"1"`. A shard that
answers `WrongShard` (its shards were split since the map was read) has
run nothing: the map is read again, and the statement goes to the
database itself that once. A database that is not sharded is asked for
nothing more.

`shardDatabase(name, shards, tables)` makes a database sharded where it
is, of at least `shards` shards, with nothing copied and writes refused
only for moments (`docs/SCALING.md`, section 7). Of a database that is
not sharded, `tables` names each of its tables with the columns it is
split by, the first of its primary key, or none for a reference table;
a table that may not be that is refused by name, and nothing is
changed. Of a sharded database, `tables` is left out, and shards are
split until there are `shards`:

```ts
await admin.admin.shardDatabase("shop", 4, [["accounts", ["id"]], ["items", []]]);   // accounts split by id, items a reference table
await admin.admin.shardDatabase("shop", 8);                                         // sharded already: its shards split until there are 8
```

## Roles

A role of a database has a password of its own and rights on tables:
read, insert, update, delete, schema. A client connects as one by naming
it, with the role's password where the database's would be:

```ts
const db = await Client.connect("database://shop:<role password>@database:5454?role=reader");
// or, with a Config: { ...config("database", 5454, "shop", "<role password>"), role: "reader" }
```

A wrong password, the database's own password with a role named, and a
role that is not there are all refused at `connect` with `AccessDenied`.
A statement that needs a right the role lacks rejects with a `DbError`
of the same code, whose message names the role and the table: `role
"reader" may not read table "orders"`. A revoke binds the next statement
of a client that is already connected.

A client with the database's own password makes and grants the roles,
through `db.roles`:

```ts
import { Rights } from "@hoie/database-client";

await db.roles.create("reader", "<role password>");      // or createIfNotExists
await db.roles.grant("reader", Rights.READ, "orders");
await db.roles.grantEverywhere("reporting", Rights.READ); // every table, those made later too
await db.roles.revoke("reader", Rights.READ, "orders");   // revokeEverywhere for every table
await db.roles.setPassword("reader", "<new password>");
await db.roles.drop("reader");                           // or dropIfExists
const listed = await db.roles.list();                    // [{ role, table, rights }], table null for every table
```

`Rights` are bits combined with `|`: `READ`, `INSERT`, `UPDATE`,
`DELETE`, `SCHEMA`, with `WRITE` the middle three and `ALL` every one; a
bit that is no right throws `RangeError` before anything is sent.

## In the application's process

The package `@hoie/database` holds the database in the application's own process
and gives this client of it (`bindings/node` in the repository). It
does so with `Client.connect(config, connector)`: the connector opens a
`Transport` for each of the client's connections, which answers the
frames the client writes as a server would, and the address in
`config` is not used. `@hoie/database-wasm` does the same, under Node or
in a browser's page.

In a browser the client loads with no Node module (a bundler takes it
by the `browser` condition of its `#socket` import), and connects only
by a connector: a page has no sockets, and a connection to a server is
refused. That is the platform's limit, and so are two settings, which
are refused there with `Connection`: `socket`, since a page has no Unix
domain sockets either, and `tls_cert`, since a page reads no file by its
path.

## Tests

```sh
cargo build -p hoie-database --features tls,cluster   # the integration tests start target/debug/database: TLS, a hold, a move and a cluster
cd clients/typescript
npm ci
npm test
```

- `test/vectors.test.ts`: every message of
  `protocol/fixtures/vectors.json` (the golden vectors, kept by the Rust
  crate's own tests) encodes to the same bytes here, and every response
  in it decodes to what it describes.
- `test/builders.test.ts`: the builders say what the Rust builders say.
  Among them the summary index of `test/summary.ts`, which is the golden
  vector `request.ddl.create_index.summary`: `integration.test.ts` makes
  it on a server, describes it back as sent, and reads its totals after
  inserts, updates and deletes.
- `test/requests.test.ts`: the requests the golden vectors do not hold
  (prepared statements, a transaction's first statement, batches,
  explain, roles, the archive, a move, a sharded database and its
  tables), byte by byte: against the
  example `docs/PROTOCOL.md` gives where it gives one, and otherwise
  against bytes written out from the layout its tables give; what the
  builders refuse, and what a browser refuses.
- `test/shards.test.ts`: the hash of a shard key against the vectors of
  `docs/PROTOCOL.md`, the shard map read from its text, where each
  statement is sent by it, and a client over a transport that answers
  as a sharded database and its shards.
- `test/values.test.ts`: JavaScript values, URLs and rows, without a server.
- `test/integration.test.ts`: every kind of request against a real
  server, in the clear, under TLS with the certificates of
  `protocol/fixtures/tls`, and through a Unix domain socket; roles made
  and connected as; a server with an archive, a database held and moved
  between two servers, a cluster of two, and a sharded database on a
  cluster of one. Skipped if
  no server binary is found; `DATABASE_BIN` names one. With
  `DATABASE_TEST_EMBEDDED=1` the same tests run against a directory held
  in the test's process by the package `@hoie/database`, built in `bindings/node`,
  but for those about what only a server has; with `=wasm` by
  `@hoie/database-wasm` under Node's WASI, and with `=wasm-browser` by the
  same as a browser's page runs it, in a worker on its own WASI, run
  under Node.
