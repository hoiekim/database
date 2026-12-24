# Using the client

`hoie-database-client`, the Rust client, is how an application talks to the server.
There is no SQL: a table, a query and a write are Rust values the
application builds, and the server carries them out as written. This
file is the contract: what each piece means, and how the things usually
said in SQL are said here.

The examples are Rust. The clients for TypeScript (`clients/typescript`),
Python (`clients/python`), Go (`clients/go`), Java (`clients/java`), C#
(`clients/csharp`), C++ (`clients/cpp`) and Swift (`clients/swift`) have
the same vocabulary under the same names, in each language's spelling,
and everything this file says of what a request means holds for them:
it is the server that gives a request its meaning. Each client's README
lists where it differs (how a 64-bit integer or a timestamp is held,
which names the language had taken). The bytes they all send are
`PROTOCOL.md`.

```rust
use hoie_database_client::*;

let db = Client::connect_url("database://shop:secret@database:5454").await?;
```

A `Client` is a handle on a pool of connections (8 by default, `?pool=n`
in the URL). Clone it freely. Everything that reads or writes is a method
of the `Db` trait, which `Client` and `Transaction` both implement, so a
function can take `db: &impl Db` and run either way.

`Client::connect` and `Client::connect_url` open one connection and ping
the server before returning. Where a service needs to start and answer
health checks while the database is temporarily unreachable, `Client::lazy`
and `Client::lazy_url` (in TypeScript and Python, `Client.lazy`) parse and
hold the configuration without opening a connection; the first request
connects.

The pool looks after its connections by itself. One that sat idle is
tried before it is used, so a server restart is not seen; and one that
was answered `Unavailable` is not kept, since the database it was
opened on is no longer there to be used through it: dropped, restored
over, or moved to another server. That request fails, and the next has
a new connection to the same host, which in a cluster is the router,
and leads to wherever the database now is (`OPERATIONS.md`, "A
cluster"). A write that fails with `Unavailable` was not made, and
can be made again.

An application on the server's own host can connect through the
server's Unix domain socket instead of TCP, which saves every request
its trip through the network stack (a little on Linux, a good deal on
macOS): add `?socket=/run/database/database.sock` (the server's
`DATABASE_SOCKET`) to the URL. The host and port are then not used.

An application can also hold the database itself, with no server at
all, as it would hold SQLite. That is the `hoie-database` crate, which has this
client in it as well:

```rust
use hoie_database::*;

let here = Embedded::open("./data").await?;   // the directory a server would be given
let db = here.database("shop").await?;        // a `Client`, as above; created if it is not there
```

The client is the same client, and everything this file says of it
holds: the same statements, transactions and batches, the same answers,
a commit on disk before it is answered. What changes is what a request
costs. Nothing is encoded and nothing crosses a socket; a query on its
own is answered on the calling thread before the call returns, in a few
microseconds where a round trip to a server on the same machine is
some forty (`PERFORMANCE.md`, "The SQLite family"). What it gives up is
what only a server has: other processes cannot reach the database while
this one holds its directory (one process at a time, as with two
servers); there are no passwords and no roles to connect as, since
whoever holds the directory is its administrator; a transaction left
open is never timed out; a dump is taken by `database dump` against
a server on the directory, not through this client. The process's
allocator stays the application's: the server's, which keeps database
pages apart from everything else, is made its own with
`#[global_allocator] static A: hoie_database::memory::Allocator = hoie_database::memory::Allocator;`. The same directory
can be served by a server afterwards, and held again after that.
`here.admin()` is a client on no database, for creating, dropping and
listing them; `here.close().await` writes a last checkpoint. It runs on
the application's Tokio runtime, of any number of threads or of one.

An application in Node or in Python holds the directory the same way,
with `@hoie/database` from npm or `hoie-database` from PyPI, around the TypeScript or
Python client. What a request means, and what is given up for having
no server, are as above. What a request costs is not: it is still
encoded into the frames a server is sent, and a native module in the
process answers them, on a Tokio runtime of its own.

```ts
import { open } from "@hoie/database";

const here = await open("./data");
const db = await here.database("shop");   // a `Client` of @hoie/database-client
```

```python
import hoie_database

here = hoie_database.open("./data")
db = here.database("shop")                 # a `Client` of hoie_database_client
```

`here.admin()` and `here.close()` are as in Rust; `close` also closes
the clients made from the directory. `open` takes a server's settings
as well (`OPERATIONS.md`, "The server": the page cache, sync, the lock
wait, the slow-statement log, the planner and the archive), and the
clients made from the directory have serial transactions (`serial`,
below). `bindings/node` and `bindings/python` have the rest.

The other languages hold it the same way, each around its own client:
Java with its own native module (`bindings/java`), and Go, C#, C++ and
Swift with one C library (`bindings/c`) that answers the frames as the
native modules do (`bindings/go`, `bindings/csharp`, `bindings/cpp`,
`bindings/swift`). For Node on a platform `@hoie/database` has no module
for, `@hoie/database-wasm` is the same built for WebAssembly
(`bindings/wasm`): it runs on the application's own thread, and does not
lock the directory against another process or thread. In a browser's
page, the same package holds a directory in a worker, kept in the site's
origin private file system and held against the site's other pages;
it opens with the same settings but an archive, which it has no
directory for, and restores a dump as a server does.

An application on another host connects under TLS, to a server that
was given a certificate (`OPERATIONS.md`, "TLS"). The settings say how
the client knows the server, and each turns TLS on:

```text
database://shop:<password>@db.example.com?tls=on                  the system's certificate authorities
database://shop:<password>@db.example.com?tls_ca=/etc/shop/ca.pem  the authorities in this file, and no other
database://shop:<password>@10.0.0.5?tls_ca=..&tls_name=db.example.com   the name the certificate is for, where the host is not it
database://shop:<password>@db?tls_cert=/etc/shop/server.pem        exactly this certificate, whatever its name and dates
```

In code it is `Config::tls`: `Tls::system()`, `Tls::authority(path)`,
`Tls::certificate(path)`, each with `.name(..)`. The Rust client is
built with TLS by its `tls` feature (`hoie-database-client = { version = "0.1", features =
["tls"] }`); built without, it refuses these settings when it connects,
and does not connect in the clear in their place. Three things hold for
every one of them:

- **The server is verified before the greeting is sent**, so the
  password goes to nobody else. There is no setting that encrypts
  without verifying.
- **A client asked for TLS never talks in the clear instead.** If the
  handshake fails, or the server serves no TLS, connecting fails with
  `ErrorCode::Connection`.
- **Without any of these settings a client talks in the clear**, as it
  always has, and a server that requires TLS refuses it with
  `AccessDenied` and says why. The password has crossed the network by
  then: turn TLS on in every client before the network is one that
  others can listen on.

The system's authorities are the file named by `SSL_CERT_FILE`, or the
first that exists of the places Debian, Fedora, openSUSE, Alpine, macOS
and FreeBSD keep theirs. The authorities are read when the client opens
its first connection; a client made later reads them again. TLS and
`socket=` together are refused: a Unix domain socket never leaves the
host and is not encrypted. The Rust, TypeScript, Python, Go, Java, C#,
Swift and C++ clients take all four settings. With `tls=on` the Go
client trusts the system's authorities as Go reads them, once for the
process (on macOS, through the system's own verifier), and the
TypeScript, Python, Java, C# and C++ clients each trust what their
language does: Node its own list of authorities and
`NODE_EXTRA_CA_CERTS`, the JVM its trusted authorities, and the others
the system's. The Swift client works through the system's own TLS:
OpenSSL on Linux (building it needs OpenSSL's headers), where `tls=on`
trusts the authorities found as above, and Apple's Network framework on
macOS, where it trusts those the system's keychains do.

## Tables

```rust
db.create_table_if_not_exists(
    TableDef::new("mails")
        .column(ColumnDef::new("mail_id", Type::Uuid).default_random_uuid())
        .column(ColumnDef::new("user_id", Type::Uuid))
        .column(ColumnDef::new("message_id", Type::Text))
        .column(ColumnDef::new("subject", Type::Text).default(""))
        .column(ColumnDef::new("date", Type::Timestamp).default_now())
        .column(ColumnDef::new("to_address", Type::Json).nullable())
        .column(ColumnDef::new("read", Type::Bool).default(false))
        .column(ColumnDef::new("amount", Type::decimal(15, 2)).nullable())
        .primary_key(["mail_id"])
        .unique("mails_user_message", ["user_id", "message_id"])
        .index(IndexDef::new("mails_user_date").on(["user_id"]).on_desc("date").on(["mail_id"]))
        .index(IndexDef::new("mails_recipient").on(["user_id"]).on_each(col("to_address").json_pluck("address")))
        .foreign_key(["user_id"], "users", OnDelete::Cascade)
        .check("subject_length", col("subject").length().le(998)),
).await?;
```

- Every table has a primary key. A column cannot be NULL unless it is
  `.nullable()`.
- Types: `Bool`, `Int` (64-bit), `Float`, `Type::decimal(p, s)` or
  `Decimal(None)`, `Text`, `Bytes`, `Uuid`, `Timestamp` (microseconds,
  UTC), `Date`, `Json`, `Type::list(..)`.
- From Postgres: `varchar(n)` is `Text` with a `check` on its length;
  `timestamptz` is `Timestamp`; `numeric(p,s)` is `Type::decimal(p, s)`;
  `jsonb` is `Json`; `text[]` is `Type::list(Type::Text)`; `bytea` is
  `Bytes`; `inet` is `Text`; `bigserial` is `Int` with `.auto_increment()`.
- A default is evaluated per inserted row: a constant, `default_now()`,
  `default_random_uuid()`, or any expression of constants.
- `auto_increment()` numbers rows from 1. An insert may give the number
  itself; later rows continue above the highest number ever stored. A
  number given to an insert that fails or is rolled back may be left
  unused.
- An index key is a column or an expression (`on_expr(col("email").lower())`).
  `on_desc` stores that key descending. `on_each(list_expr)` indexes the
  row once under each distinct item of the list. `.unique()` forbids two
  rows with the same keys; rows where a key is NULL are exempt, as in SQL.
  `.filter(expr)` indexes only the rows where the expression is true.
  `.summary(names, totals)` makes the index keep totals per group in
  place of an entry per row: see "Summary indexes" below.
- A text written to a `Uuid`, `Timestamp`, `Date` or decimal column is
  parsed, and refused with `TypeMismatch` if it is not one. Any other
  wrong type is refused the same way. A decimal is rounded to the
  column's scale; one too large is `OutOfRange`.
- JSON is stored whole. Object keys come back ordered by length, then by
  bytes, as Postgres' `jsonb` returns them. In the Rust client a JSON
  value is `Json`, the protocol's own and not `serde_json::Value`: built
  with `json!`, read with the same methods (`get`, `as_str`, `as_i64`,
  `as_object` and so on). With the client's `serde_json` feature a
  `serde_json::Value` is taken where a value is, a JSON column can be read
  as one, and each kind converts to the other with `From`.
- `volatile()` marks a table whose rows need not survive a restart
  (Postgres' `UNLOGGED`): its writes are cheaper, and it is empty after
  the server starts.
- `keep_start(bytes)`, on a text or bytes column, keeps the first bytes
  of a large value in its row. A value too large for its row (about two
  kilobytes, less with a long key) is stored outside it, and reading any
  part of it is a second lookup. With `keep_start(256)`,
  `col("text").left(200)`, and any `substr` or `substr_bytes` that ends
  within those bytes, are answered from the row whenever the 256 bytes
  hold all they ask for: a page of fifty mails with a preview of each
  reads fifty rows and no body. Nothing else
  changes: every read gives what it gave, the value is stored whole as
  before, and a longer prefix is looked up as before. The row grows by
  what is kept, which every read of the row then carries, so keep what
  the previews show and no more; 1,024 bytes at most. A text is cut
  after a whole character, so a start of 256 bytes holds between 64 and
  256 characters. Where a row has no room for all of it (a long key,
  many other columns) less is kept, or nothing. The setting is given
  when the column is created (`create_table` or `add_column`): a table
  that exists already keeps its columns as they are, and
  `create_table_if_not_exists` does not change them. A client from
  before the setting existed is described such a table without it, and
  reads and writes the table as any other. A server from before it
  refuses the database and a dump of it (`OPERATIONS.md`).
- `describe()` returns every table as the server holds it. `add_column`
  adds a column to a table with rows; they read its default. Schema
  changes can run inside a transaction and roll back with it.
- The primary key's columns cannot be changed by an update: delete the
  row and insert it again.
- `foreign_key(cols, table, on_delete)` points at the other table's
  primary key; `foreign_key_to(cols, table, their_cols, on_delete)` at
  the columns of one of its unique indexes. A key that rows point at
  cannot be changed while they do, and a table whose rows survive a
  restart cannot point at a `volatile()` one.
- JSON may nest 100 levels deep, whether it comes from the client or is
  built by an expression.

## Reading

A query names one way into the table and reads rows in that order.
`Query::table`, `Update::table` and `Delete::from` return a
`TableQuery`, `TableUpdate` or `TableDelete` that cannot be filtered,
assigned or executed until a way in is chosen — turning a forgotten
index into a compile-time error in every typed client:

```rust
Query::table("mails").key([mail_id])                    // one row by primary key
Query::table("mails").keys(ids.iter().map(|id| [*id]))  // several, in the order given
Query::table("mails").range(KeyRange::new(Bound::excluded([cursor]), Bound::Unbounded))
Query::table("mails").index("mails_user_date", KeyRange::eq([user_id]))
Query::table("mails").index("mails_user_date", KeyRange::eq([user_id])).reverse()
Query::table("mails").whole()                           // explicit full-table scan, by primary key
Query::table("mails").planned()                         // leave the way in to the server (below)
```

A `KeyRange` is two bounds, each a prefix of the key. On an index over
`(user_id, date, mail_id)`:

- `KeyRange::eq([u])` is every entry of user `u`;
- `KeyRange::eq([u, d, id])` is one entry;
- `KeyRange::within([u], Bound::excluded([d]), Bound::Unbounded)` is the
  entries of `u` that sort after every entry with date `d`;
- `Bound::Excluded([u, d, id])` as the lower bound starts just after that
  entry: the cursor of a keyset page. (For a descending key, "after"
  means a smaller value.)

**A NULL in a bound finds nothing**, as `key = NULL` is never true in
SQL: `KeyRange::eq([session_id])` with a missing id is an empty range,
not the rows whose id is missing, and a join on a missing key matches no
row. To read the rows whose key *is* NULL, say so: `KeyRange::is([..])`
is `IS NOT DISTINCT FROM` for each value (with a literal NULL, `IS
NULL`), and `.nulls()` does the same for any range. NULL keys sort after
all others, and a range with no upper bound runs through them.

**A way in that is named is exactly what runs.** `filter` is applied to
the rows the range gives, whatever it mentions, and a query that names
an index reads that index however the filter could have been served
better. A text in a range bound or compared with a uuid, timestamp,
date or decimal is read as one, as in SQL.

**A query marked `.planned()` has a way in chosen for it**, each time it
runs. `Query::table("users").planned().filter(col("email").eq(x))` reads the
index on `email` if there is one, and the whole table if not. The
choice never changes what the query answers: the same rows, in the same
order, or the same error, as reading every row and filtering (R-Q23).
It is made by a few rules over the filter as written, with no
statistics behind them, so it can be read off the query and the
table's definition:

- The filter is taken apart at its top-level `and`s. A key (the primary
  key or an ordered index) is used by its leading parts: equality on
  each from the first (`=`, `in` over values, `is null`), then
  optionally a range (`<`, `<=`, `>`, `>=`) on the next.
- What a part is compared with must be the same for every row: a
  value, a `param`, `now()`, a column of an enclosing query, or an
  expression of those. It must be of the part's own kind (or a text
  that reads as a uuid, timestamp, date or decimal, as everywhere). An
  integer compared with a decimal column compares, and is not a range.
- A key part is a plain column, or an index's expression written the
  same way (`col("email").lower()`), of a kind other than float, JSON
  or list. A partial index is used only if the filter repeats its
  condition as the index has it.
- **Every condition of the filter must be one that cannot fail on any
  row**: comparisons between kinds that compare, `and`/`or`/`not`, `is
  null`, `in`, `like`, `lower`/`upper`/`trim`/`left`/`length`,
  `try_cast`. Arithmetic on a column, a strict `cast`, a JSON function
  or a subquery in the filter leaves the query on the whole table,
  because that read would have evaluated them on rows a range skips,
  and their error is the query's answer. The same goes for its joins:
  each must be a plain lookup.
- `or` at the top of a filter, an `on_each` index and a query with
  `each` are left alone. Full-text search has its own way in.
- Of two keys that fit: one whose whole unique key is bound, then the
  one with more parts bound by equality, then a range from both sides
  before one, then the primary key, then the index defined first.
- **A sorted page.** With `order_by`, a `limit` and no `with_total`, a
  key whose parts after the equalities are the sort columns, in the
  key's directions (or all reversed), is read in its own order and the
  read stops when the page is full (R-Q24):
  `Query::table("mails").planned().filter(col("user_id").eq(u)).order_by(col("date").desc()).limit(50)`
  reads 50 rows through an index on `(user_id, date desc, mail_id)`.
  Rows that tie on the sort keys must come as the sort would leave
  them, in primary key order, so the index's remaining parts must lead
  with the primary key. No join, no `distinct`, nothing selected that
  could fail. A key that binds fewer parts by equality than another is
  not read for its order.
- The inner side of a `join` and a subquery are queries of their own,
  chosen for each time they run: `join(Query::table("users").planned().filter(col("users.id").eq(col("s.user_id"))))`
  is a lookup by primary key per row.
- `Update` and `Delete` find their rows the same way, by range; what
  they change is the same (R-W14).

`whole()` is the whole table on purpose: it is never chosen for. A
server started with `DATABASE_PLAN=off` chooses for nobody. When the
rules do not give the way wanted, name it: a named way in is the
contract, and `.planned()` is an explicit opt-in for queries nobody
tuned. `docs/DESIGN.md`, "Choosing a way in", says why each rule is
safe.

### Preventing accidental full-table scans

Because `Query::table`, `Update::table` and `Delete::from` require an
access method before a statement compiles, a missing index cannot slip
through silently. Three explicit escape hatches remain — `.whole()`,
`.planned()`, and unbounded ranges (`KeyRange::all()` or an empty
prefix) — and applications that grow large tables should add a code
review rule when first adopting a client:

- **Forbid `.whole()`, `.planned()`, and unbounded `KeyRange::all()` on
  unbounded/large tables** (such as messages, transactions, documents,
  or events). Every query on those tables must name a primary key, a
  bounded index range, a full-text search, or a tree walk.
- **Use a summary index** (`IndexDef::summary(...)`) for counts, sums,
  or min/max aggregates instead of scanning a table or an entire user's
  partition on every request.
- **Require justification for `.whole()` on small tables** (such as
  users, domains, or configuration tables), and prefer a thin runtime
  statement guard in the application's database wrapper if a specific
  table must never be scanned whole even by opt-in.

When adding a `hoie-database` client to a new application, copy this
rule into the repository's reviewer instructions (e.g.
`docs/agents/<app>-reviewer.md` or `CONTRIBUTING.md`) in the same commit
so both humans and automated reviewers enforce it from day one.

The steps, in order: the range's rows; `join`s; `each`; `filter`;
grouping and `having`; `order_by`; `offset` and `limit`; `select`.

- **Without `order_by`, rows come in key order and `limit` stops the
  read early.** With it, the server reads the whole range, sorts, then
  cuts: leave it out when the index's order is the one wanted. (A query
  that names no way in may be read in an index's order instead: "a
  sorted page" above.)
- `select("name", expr)` and `columns([..])` choose what comes back;
  without them, every column of the query's own table. NULLs sort last
  ascending and first descending unless `.nulls_last()`/`.nulls_first()`.
  `order_by` may name a selected item.
- `with_total()` also counts the rows before `offset` and `limit`
  (`Rows::total`).
- `Query::row()` is one row of no table, for what SQL writes as a
  `SELECT` without `FROM`:
  `Query::row().select("taken", exists(..)).select("at", now())`.

### What a query costs

What can be wrong with a query is that it reads far more than it
returns: a named range that takes in too much, or no way in named and
nothing the server could choose. `explain` says how much was read and
by which way in:

```rust
let cost = db.explain(Query::table("mails").planned().filter(col("subject").eq("hello")).limit(50)).await?;
// Explained { index_entries: 0, rows_read: 98_112, rows_returned: 50, took: 71ms,
//             way: "\"mails\" by the whole table, chosen" }
let cost = db.explain(Query::table("mails").planned().filter(col("user_id").eq(user)).limit(50)).await?;
// Explained { index_entries: 5_000, rows_read: 50, rows_returned: 50, took: 1ms,
//             way: "\"mails\" by index \"mails_user_date\", chosen" }
let cost = db.explain(Query::table("mails").index("mails_user_date", KeyRange::eq([user])).limit(50)).await?;
// Explained { index_entries: 50, rows_read: 50, rows_returned: 50, took: 240µs,
//             way: "\"mails\" by index \"mails_user_date\"" }
```

- `way` names the way into each table: the query's own first, if it
  named one, then each the server chose, marked `chosen`, for the query
  and for its joins and subqueries. `the whole table, chosen` means no
  rule gave a range: the filter has no index, or holds something that
  could fail on a row (above).
- A chosen range of an index gives its rows in primary key order, as
  the whole table would: its entries are read first, all of them, and
  then the rows, which is why the second query above read 5,000 entries
  for 50 rows where the named range read 50. A range that turns out to
  hold more than a quarter of the table is given up for the whole
  table, and `explain` then shows the entries read before it was.
- `rows_read` counts every row read from a table: in key order, through
  an index, and by joins and subqueries. `index_entries` counts the
  entries read from indexes, and a search's hits. A query that names a
  summary index reads a group for each entry and no rows, and its way
  says `by summary index "name"` (see "Summary indexes").
- A query is healthy when what it reads is close to what it returns (or,
  for an aggregate, to what it has to count). `rows_read` near the size
  of the table means a filter doing an index's work; `index_entries` far
  above `rows_returned` means a range wider than the filter after it;
  and `order_by` on a named range reads the whole range before `limit`
  cuts, where an index in that order would stop early.
- Explaining runs the query, in a transaction if called on one, and
  returns no rows. Only a query can be explained: a write would take
  effect. `explain_prepared(&prepared, [values])` explains a prepared
  one.
- The server can also say so unasked: with `DATABASE_SLOW_MS` set it
  logs every statement that takes that long, writes included, with the
  same figures and the ways in it chose (`OPERATIONS.md`). That is
  where an update's or a delete's way in is seen.

### Expressions

`col("name")`, `val(x)` (or any Rust value where an expression is
expected), then methods: `eq ne lt le gt ge`, `is_null`, `is_not_null`,
`is_distinct_from`, `and`, `or`, `not`, `in_list`, `like`, `ilike`,
`between`, arithmetic operators, `lower`, `length`, `left`, `substr`,
`json`, `json_text`, `json_contains`, `cast`, `try_cast`, and so on; free
functions `all`, `any`, `coalesce`, `least`, `greatest`, `concat`, `when`,
`case`, `now`, `seconds`/`minutes`/`hours`/`days`, `list`, `call(Func::X, ..)`.
`hoie_database_client::expr` documents each.

- NULL is SQL's: a comparison with NULL is NULL, and a filter keeps a row
  only when its condition is true. `is_distinct_from` treats NULL as a
  value.
- Comparing values of different kinds (text with a number) is a
  `TypeMismatch` error, not "no rows". Numbers of different kinds compare
  by value. Text compares by its bytes; use `lower()` on both sides for
  case-insensitive order or equality.
- `now()` is the server's clock, fixed when the transaction begins (for a
  lone statement, when it begins). A timestamp plus or minus an integer
  is a timestamp that many microseconds away: `now() - minutes(5)`. Two
  timestamps subtracted give microseconds.
- `list([a, b]).lt(list([x, y]))` compares like SQL's `(a, b) < (x, y)`.
- `like` patterns use `%`, `_` and backslash as in SQL; `like_escape`
  makes user text literal.

### Joins and subqueries

A join is another query, run once for each row so far. It finds its rows
by a key built from that row:

```rust
Query::table("sessions").alias("s")
    .index("sessions_token_hash_key", KeyRange::eq([hash]))
    .join(Query::table("users").alias("u").key([col("s.user_id")]).filter(col("u.disabled_at").is_null()))
    .filter(col("s.expires_at").gt(now()))
    .select("id", col("s.id"))
    .select("username", col("u.username"))
```

`join` drops rows with no match; `left_join` keeps them with NULLs. The
joined query's own `filter` is the join condition; the outer `filter`
runs after all joins. Joined columns must be selected by name
(`col("u.username")`); a bare `col("x")` means the innermost table that
has `x`. With a `limit`, a join gives the first matches per row.

`scalar(query)`, `exists(query)` and `list_of(query)` put a query inside
an expression, anywhere one is allowed: a filter, a selected value, a sort
key, an inserted value, an update. They may read the enclosing row's
columns the same way.

### Aggregates

```rust
Query::table("access").index("access_service", KeyRange::eq([service]))
    .group_by([col("role")])
    .select("role", col("role"))
    .select("n", count())
    .select("recent", count().filter(col("granted_at").gt(now() - days(7))))
    .order_by(col("role"))
```

`count()`, `sum`, `min`, `max`, `avg`, `collect`, each with `.filter(..)`
and `.distinct()`. With an aggregate and no `group_by`, the whole result
is one group and always one row. `having` filters groups; `order_by` may
use aggregates or selected names. `distinct()` drops repeated result
rows.

`each("address", list_expr)` repeats a row once per distinct item of a
list computed from it, with the item as the column `address`: group by it
to count rows per item.

### Summary indexes

A grouped aggregate over a range reads every row of the range, every
time. Where an application asks for the same totals often (a user's
mail counted per address, on every account list), the database can
keep them instead, as rows change, in a **summary index**:

```rust
let recipients = col("to_address").json_pluck("address").list_concat(col("cc_address").json_pluck("address"));
db.create_index("mails", IndexDef::new("mails_accounts")
    .on(["user_id"])
    .on_each(recipients)
    .filter(col("expunged").eq(false).and(col("is_spam").eq(false)))
    .summary(["user_id", "address"], [
        ("count", count()),
        ("unread", count().filter(col("read").eq(false))),
        ("latest", max(col("date"))),
    ])).await?;

// One row per address of the user's: user_id, address, count, unread, latest.
let accounts = db.query(Query::table("mails")
    .index("mails_accounts", KeyRange::eq([user]))
    .filter(col("address").like("%@example.com"))
    .order_by(col("latest").desc())).await?;
```

- The index keeps one entry per **group**, a distinct value of its keys,
  holding what this query would give for it:
  `Query::table(t).whole().filter(<the index's filter>).each(..).group_by(<its keys>)`
  with the totals selected. An `on_each` key counts a row once under
  each distinct item of its list, as `each` does. Every write keeps it,
  in the transaction that changes the rows, so a read sees exactly the
  rows of its own moment, whichever server or process wrote them.
- A query reads it by naming it with `index`, as any index, with a
  range of its keys' leading values. It gives **one row per group**, in
  the order of the keys, and the columns are the keys under `names`,
  then each total under its own name. `filter`, `order_by`, `limit`,
  `select`, joins and even `group_by` apply to those rows as to any
  table's. With no keys there is one group, of every row, while the
  table has any: a summary of an empty table has no rows, where a
  grouped query with no keys gives one.
- **A read costs its groups, not their rows**: `explain` counts an
  entry per group and no rows, and names the way as
  `"mails" by summary index "mails_accounts"`. The account list of a
  user with 14,914 mails read 1,876 groups in 6 ms of the server's
  time, where the same totals over the rows read 14,914 entries and
  14,914 rows in about 103 ms (`PERFORMANCE.md`, "One user's account
  list"). A minimum or a maximum is read from the first of its group's
  members, a seek each, and from that member's row where the value is
  longer than 64 bytes: `explain` counts those rows.
- **Totals** are `count()`, `count(x)` (built as an `Agg` with an
  argument), `sum(x)`, `min(x)` and `max(x)`, each with an optional
  `.filter(..)`. A sum takes integers and decimals: a float in a sum is
  refused at the write with `TypeMismatch`, because a sum of floats
  depends on the order it is added in, and the index could not stay
  exact as rows come and go. A minimum or a maximum takes values of one
  kind (numbers that are exact count as one), not JSON, lists or NaN.
  `avg` is a sum and a count, divided; `distinct` is not kept.
- What a summary index reads (its keys, filter and totals) is held to
  what any index may read: the row's own columns, no clock, no
  subquery. An expression that fails on a row (a sum of a float, a
  JSON function on the wrong kind) fails the write that makes that row.
- Groups are told apart as an index's keys are: a key that is a column
  has the column's type, and an expression key that gives an integer
  for one row and an equal decimal for another makes two groups, where
  `group_by` would make one. Values that are one key (a decimal 1.50
  and 1.5, a float -0.0 and 0.0) are one group, which shows the value of
  the first row counted in it, even after that row has gone.
- Ties: two groups whose sort keys are equal come in the summary's key
  order, where over rows they come in the order the rows were met. Name
  a second sort key where the order matters.
- **Sizes**: whether a group fits is decided once, by its keys and the
  index's totals, at the write that would make the group: one that
  would not fit is refused then with `KeyTooLong`, and once made no
  write to it is refused for its size, however many rows or scales
  come. A summary with no keys always fits. For a lone text key of n
  bytes (128 or more), a group fits while n <= (2,020 - T) / 2, where T
  is 10 for each count, 37 for each sum and 11 for each minimum or
  maximum: about 1,000 bytes, less 5 for each count, minimum or maximum
  and 19 for each sum (989 for three counts and a maximum). Each other
  key takes about its own length from that, being held twice too: a
  uuid 17 bytes, an integer 5 to 10. The account list above, keyed by a
  uuid user and an address with two counts and a maximum, takes
  addresses of up to 977 bytes; the benchmark's (`bench/src/accounts.rs`),
  with a third count, up to 972. A member, which holds its group's keys, its value and the
  row's primary key, is held to the 1,900 bytes of any key, and a write
  that brings a longer one is refused with `KeyTooLong` too.
- What it costs is on the write: each row written changes the entries
  of the groups it counts in, and keeps a member per minimum or maximum.
  A durable change of a mail's read flag, with the account summary,
  took 169 to 172 µs where it took 125 to 133 µs without, 20 to 35 µs
  more of the server's CPU; an insert, mostly its sync, 40 to 60 µs
  more CPU.
- Nothing chooses a summary index for a query that names no index, and
  an `update` or `delete` cannot find its rows through one: its rows are
  groups. A unique summary index is refused.
- A summary index is new in protocol version 10. A client of an older
  version is described the table without it, and can still read it by
  name; a server from before it refuses a database that has one.

### Trees

For a table whose rows point at their parent's primary key:

```rust
Query::table("pages").ancestors([[page_id]], "parent_id")           // the page, its parent, ...
Query::table("pages").descendants([[page_id]], "parent_id", "pages_parent")
    .prune(col("deleted_at").is_null())      // skip trashed pages and everything under them
    .stop_at(col("id").eq(root))             // reach this row, go no further
    .select("id", col("id")).select("depth", Expr::Depth)
```

Rows come breadth first: the start rows (depth 0), then depth 1, and so
on; each row once. `descendants` needs an index whose first key is the
parent column, and reads children in that index's order.

### Full-text search

```rust
IndexDef::new("mails_search").on(["user_id"])
    .full_text(TextConfig::English, [(col("subject"), 1.0), (col("text"), 0.4)])

Query::table("mails").search("mails_search", [user_id], "invoice overdue")
    .filter(col("expunged").eq(false))
    .select("mail_id", col("mail_id"))
    .select("rank", Expr::Rank)
    .select("excerpt", call(Func::Headline, [col("text"), val("invoice overdue"), val("english"), val("<em>"), val("</em>"), val(50), val(10)]))
    .order_by(Expr::Rank.desc())
    .limit(1000)
```

A row matches when its indexed text holds every word of the query.
`TextConfig::Simple` cuts text into lower-cased runs of letters and
digits; `English` also drops common words and endings, so `invoices`
finds `invoice`. `.match_prefix()` lets each query word match longer
words. `Expr::Rank` grows with the number of matches, weighted by field.
`Func::Matches` and `Func::MatchRank` do the same on any text without an
index.

The values given to `search` are the index's leading keys (`on([..])`),
all of them: a search is always within one user's mails, one space's
pages. An index with no leading keys searches the whole table. Hits come
in primary key order unless ordered; the index is current as of every
commit, with no separate refresh.

## Writing

```rust
// Insert, taking defaults, getting the stored row back.
let row = db.insert(Insert::into("users").set("username", "ann").returning(["id", "created"])).await?.one()?;

// Several rows.
db.insert(Insert::into("words").columns(["user_id", "word", "n"]).values([u, "a".into(), 1.into()]).values(..)).await?;

// Upsert.
db.insert(
    Insert::into("throttle").set("key", key).set("window_start", now()).set("hits", 1)
        .on_conflict_update(PRIMARY)
        .update("hits", when(col("window_start").le(now() - seconds(60)), 1, col("hits") + 1))
        .update("window_start", when(col("window_start").le(now() - seconds(60)), now(), col("window_start")))
        .returning(["hits"]),
).await?;

// Compare-and-swap: the count is the answer.
let redeemed = db.update(
    Update::table("auth_codes").key([hash]).filter(col("used_at").is_null()).set("used_at", now()).returning(["client_id"]),
).await?;

// Delete, cascading, returning what was there.
db.delete(Delete::from("access").key([user, service]).returning(["role"])).await?;
```

- `Rows::affected()` is the number of rows inserted, updated or deleted.
- `returning([..])` names the columns to get back; `returning_all()` is
  SQL's `RETURNING *`; `returning_expr(name, expr)` computes one.
- **Insert.** Columns left out take their defaults. `from_query` inserts
  another query's rows. `on_conflict_do_nothing()` skips a row that
  breaks any unique index (`_on(index)`: only that one); skipped rows are
  not counted or returned. `on_conflict_update(index)` updates the
  existing row instead: `update(..)` expressions read its columns, and
  `excluded("c")` the proposed value; `update_where(cond)` declines the
  update when the condition fails for the existing row, and then nothing
  is counted or returned. The primary key's index is named `PRIMARY`.
  As in Postgres, the proposed row must be a valid row whether or not it
  ends up stored: NOT NULL and checks are tested before the conflict is
  looked for. A row that collides on the named index is handled there
  even if it also collides on another; one that collides only on another
  unique index is a `UniqueViolation`.
- **Update.** `Update::table(t)` plus `key`/`index`/`filter`, or
  `Update::rows(query)` for anything a query can express: joins, a tree,
  `order_by` and `limit` (the first n in that order). Every `set` reads
  the row as it was before the statement. `returning` reads the new row,
  `old("c")` the previous value, and joined columns by their table name.
  A row matched through several joined rows is updated once.
- **Delete.** The same shapes. `returning` reads the row before it goes.
  Children go with it or are set to NULL as their foreign keys say; a
  `Restrict` child makes the delete fail. `affected` counts the table's
  own rows.
- One statement is atomic: all of its rows, or an error and none.

Errors are `DbError { code, message, constraint, table }`:

| `ErrorCode` | When |
|---|---|
| `UniqueViolation` | A unique index or the primary key has the key already. `constraint` is the index's name (`PRIMARY` for the primary key); `err.violates("users_email")` tests it |
| `KeyTooLong` | A primary key or index key over 1,900 bytes |
| `ForeignKeyViolation` | The parent is missing, or a `Restrict` child exists |
| `NotNullViolation`, `CheckViolation` | `constraint` names the column or the check |
| `TypeMismatch`, `OutOfRange`, `Arithmetic` | A value of the wrong kind; a number too large; division by zero |
| `NotFound`, `AlreadyExists`, `InvalidRequest` | No such table, column or index; one already there; a request that makes no sense |
| `LockTimeout`, `Timeout` | Waited too long for the write lock; the statement ran too long |
| `TransactionAborted` | The transaction already failed or ended |
| `Conflict` | An optimistic transaction was told something that a commit made beside it has since changed. Nothing of it took effect; `db.transaction(..)` runs it again by itself |
| `Unmet` | A statement of a batch did not affect the number of rows the batch said it must (`Batch::expect`). Nothing of the batch took effect |
| `Connection` | The connection broke; whether the statement took effect is unknown |

## Prepared statements

A statement that runs often is built once, with `param(n)` where its
values go, and run with `execute`:

```rust
// Once, when the application starts.
let by_token = Prepared::new(
    Query::table("sessions").alias("s")
        .index("sessions_token_hash_key", KeyRange::eq([param(0)]))
        .join(Query::table("users").alias("u").key([col("s.user_id")]))
        .filter(col("s.expires_at").gt(now()))
        .select("username", col("u.username")),
);
let touch = Prepared::new(Update::table("sessions").key([param(0)]).set("seen", now()).set("ip", param(1)));

// For each request.
let user = db.execute(&by_token, [hash]).await?.opt();
db.execute(&touch, [Value::from(id), Value::from(ip)]).await?;
```

- A `Prepared` is a query, an insert, an update or a delete. Each
  connection sends it to the server once; the server keeps it as it was
  decoded, and after that only its number and the values travel. That is
  a good part of what a small request costs on both sides (`PERFORMANCE.md`
  has the figures), so prepare whatever an application runs for every
  request.
- `param(n)` is the `n`th value given to `execute`, counting from 0, and
  may stand wherever an expression may: a key, a bound, a filter, an
  assigned or inserted value. The values are of one type per call
  (`[a, b]`); give `Value`s to mix types.
- It belongs to no client, connection or transaction: clone it, share
  it, keep it in a `static`. `tx.execute(..)` runs it inside a
  transaction, `Batch::add_prepared` in a batch.
- A value is checked as it would be if it were written into the
  statement: the wrong type is `TypeMismatch`, too few values
  `InvalidRequest`.
- A connection keeps 256 statements, of up to 64 kB each as sent and a
  megabyte together. Past that the one used longest ago makes way and
  is sent again when next used, which the caller does not see. A
  statement built anew for every call is never worth preparing, and one
  larger than 64 kB is refused: send it as it is.

## Transactions

```rust
let balance: Decimal = db.transaction(|tx| async move {
    let row = tx.query_one(Query::table("accounts").key([id])).await?;
    let balance: Decimal = row.get("balance")?;
    tx.update(Update::table("accounts").key([id]).set("balance", col("balance") - amount)).await?;
    tx.insert(Insert::into("ledger").set("account", id).set("amount", amount)).await?;
    Ok::<_, DbError>(balance)
}).await?;
```

Dropping a transaction rolls it back.

- **`db.transaction(work)` runs beside other writers, and may run `work`
  again.** The work runs on a copy of the database that only it sees, so
  nothing waits for it while it waits for its own answers. When it
  commits, the server checks that no commit made meanwhile changed
  anything the work was told: a row it read, a count, a "no such row",
  an insert that succeeded. If none did, it commits; the result is as
  if it had run alone at that moment. If one did, nothing of that run
  takes effect and `work` is called again: once more the same way, and
  after that as the database's only writer, where nothing can get in
  its way. So there is still no `FOR UPDATE`, no `FOR SHARE`, no `SKIP
  LOCKED`, no deadlock and no error to retry by hand: read, decide,
  write. What `work` must not do is anything but talk to the database
  through `tx`: whatever else it does (a message sent, a counter kept in
  memory) is done once per run.
- **A transaction begins with its first statement.** `transaction`,
  `exclusive` and `read` send nothing until `work` runs a statement,
  and the begin travels with that statement: what the transaction sees
  of the database is as of then, and one that runs no statement costs
  nothing. (`begin()`, `begin_optimistic()` and `begin_read()` begin at
  once: the transaction exists when they return.)
- **Where conflicts are the rule, a transaction goes straight to the
  write lock.** How many runs beside other writers it gets is
  `optimistic_runs`, 2 unless set (`?optimistic_runs=1` in the URL, or
  0 to take the lock from the start). And while more than a third of a
  client's transactions conflict on their first run, as when many of
  them change the same row, a second run would mostly conflict again:
  one that conflicts then becomes the only writer at once. Nor is the
  first run worth making for all of them then: only one transaction in
  eight still runs beside the others first, which is enough for the
  client to notice when the conflicts are over, and the rest take the
  lock from the start.
- **`db.exclusive(work)`, or `db.begin()`, has the database to itself.**
  It waits for any other writer to finish, then holds the write lock
  until it ends; what it reads is the latest committed state and cannot
  change under it. `work` runs exactly once. The price: every other
  writer waits for it, the time it spends waiting for its own answers
  included, so keep it short and never wait on anything else inside
  one. A writer that waits longer than `lock_wait` (30 s) gets
  `LockTimeout`.
- **`db.serial(work)` is for transactions that queue for the same
  rows, where the database is held in the application's process.** It
  has the database to itself and runs `work` once, as `exclusive` does.
  But an exclusive transaction shows `work` only what is on disk, so
  each waits for the sync of the one before it, and a queue of them
  moves at one sync apiece. A serial one reads the newest commit as it
  stands, and its caller is told nothing until all of that is on disk:
  not the value `work` returned, not its error, not that it was rolled
  back. The transactions then follow each other as fast as they run and
  share the syncs. The price is the rule `transaction` already has, for
  another reason: `work` must do nothing but talk to the database
  through `tx`. What it read may rest on a commit that a crash in the
  next moment takes back, so anything else it did with it (a message
  sent, a line logged) could be about a database that never was. What
  the call returns is as safe to act on as any commit; and if the disk
  fails before what `work` read has reached it, the call fails with
  the disk's error, whatever `work` returned. Over a connection to a
  server, `serial` is `exclusive`.
- **`db.begin_optimistic()`** is what `transaction` begins: `commit()`
  can then fail with `Conflict` (and `tx.conflicted()` says so after a
  statement did), for a caller that would rather decide for itself what
  to do then.
- **Only what a transaction was told can conflict.** `set("n", col("n")
  + 1)` without `returning` was told nothing of `n`, and is applied to
  the row as it stands at the commit. Reading `n` and then setting it to
  what was read plus one conflicts if another commit changed `n` in
  between, as it must.
- **Numbers and random ids are kept.** An `auto_increment` number or a
  `default_random_uuid()` value a statement returned is the one stored,
  however the transaction commits, and `now()` reads the same
  throughout.
- **Large work takes the write lock when it comes.** A statement that
  inserts more than eight rows, updates or deletes other than by key, or
  changes the schema, and a transaction grown past about a megabyte,
  are not worth doing twice: before one runs, an optimistic transaction
  becomes the database's writer (its earlier answers are checked then,
  and a conflict fails that statement) and carries on as an exclusive
  one.
- **Readers never wait and never block.** A lone query, or `begin_read()`
  / `db.read(..)` for several queries that must see one moment, reads a
  snapshot.
- **A commit is durable and visible to every connection when `commit()`
  returns.** A lone statement likewise when its call returns.
- After a statement fails inside a transaction, the transaction can only
  be rolled back (a later statement or `commit` answers
  `TransactionAborted`), unless a savepoint was taken first:
  `tx.savepoint("s")`, then on failure `tx.rollback_to("s")` and carry
  on. `tx.release("s")` forgets it.

### A transaction in one request

A transaction whose statements need nothing from each other's answers
can be sent whole:

```rust
let results = db.batch(
    Batch::new()
        .add(Update::table("accounts").key([from]).filter(col("balance").ge(amount)).set("balance", col("balance") - amount))
        .expect(1)
        .add(Update::table("accounts").key([to]).set("balance", col("balance") + amount))
        .expect(1)
        .add(Insert::into("ledger").set("from_id", from).set("to_id", to).set("amount", amount).returning(["id"])),
).await?;
let entry: i64 = results[2].first().unwrap().get("id")?;
```

- The statements run in order as one transaction: all of them take
  effect or none does, nothing else is written between them, each sees
  what those before it did, and they are on disk when `batch` returns.
  The result is one `Rows` per statement.
- It is one round trip where `transaction` makes one per statement, and
  it runs once, as the database's only writer for the moment it takes:
  there is nothing to check at a commit and nothing to run again. The
  same transfer as a `transaction` is six requests.
- **`expect(n)`** makes the statement before it a condition of the rest:
  if it does not affect exactly `n` rows (a query: return `n` rows), the
  batch ends there with `ErrorCode::Unmet` and nothing of it remains.
  That covers what a transaction usually reads for: "only if the
  account holds enough", "only if this row is still there". A decision
  that needs a value in the application is still a `transaction`.
- A statement that fails ends the batch the same way, with the error it
  would give alone; the message says which statement it was.
- `add_prepared(&prepared, [values])` adds a prepared statement.
- A batch of queries alone reads one moment of the database, like
  `db.read(..)`, and holds nobody up.
- A batch holds queries, inserts, updates and deletes. A schema change
  goes in a `transaction` or `exclusive`.

## Roles

A client that connects with a database's own password may do anything
in it. One that connects as a **role** may do what the role was granted:

```rust
let reporting = Client::connect_url("database://shop:<password>@database?role=reporting").await?;
// or: config.role = Some("reporting".into()), with the role's password
```

Roles are made and granted by a client that is not one (the database's
password, or the administrator's on that database):

```rust
let roles = db.roles();
roles.create("reporting", "<password>").await?;
roles.grant_everywhere("reporting", Rights::READ).await?;      // every table, those made later too
roles.create("intake", "<password>").await?;
roles.grant("intake", Rights::INSERT, "events").await?;         // one table
roles.revoke("intake", Rights::INSERT, "events").await?;
roles.revoke_everywhere("reporting", Rights::READ).await?;
roles.set_password("intake", "<another>").await?;
roles.drop("intake").await?;
for held in roles.list().await? { /* held.role, held.table, held.rights */ }
```

| Right | Allows, on a table |
|---|---|
| `Rights::READ` | being told what its rows hold: a query, a join, a subquery, `returning`, the rows an update or a delete picks, whether a key that a row points at is there |
| `Rights::INSERT` | adding rows. With this alone a role files rows it can neither read back nor change |
| `Rights::UPDATE` | changing rows; it needs `READ` too, since the rows are found by a query |
| `Rights::DELETE` | removing rows; it needs `READ` too. Apart from `UPDATE`, because a table that may be corrected is often one that may not be emptied |
| `Rights::SCHEMA` | adding and dropping its columns and indexes, and dropping it. Held on every table, it is also the right to create tables |

`Rights::WRITE` is the middle three, `Rights::ALL` every one, and
rights combine with `|`. There is no right to grant rights.

What to expect:

- **A statement the role has no right to fails with
  `ErrorCode::AccessDenied`**, and the message says what was missing:
  `role "intake" may not read table "events"`. It says the same of a
  table that does not exist. In a transaction it counts as any failed
  statement does.
- **Every table a statement comes to is asked about**, not only the
  one it names: a joined table and a subquery's need `READ`; an upsert
  that updates needs `INSERT`, `UPDATE` and `READ`; a row with a
  foreign key needs `READ` on the table it points at; a delete needs,
  in each table that points at its own, `DELETE` where rows go with it,
  `UPDATE` where their pointers are cleared, `READ` where they forbid
  it. `PROTOCOL.md`, "Roles", has the whole list.
- **A revoke binds at once.** When `revoke` returns, no statement
  that begins on any connection runs by the right, a prepared one
  included. A role's reading or optimistic transaction that was open is
  ended: its next statement fails with `AccessDenied`, and the
  transaction is begun again.
- **`describe` shows a role the tables it holds a right on.** A role
  takes named locks only if it holds some right beyond `READ`, and no
  administrative request is answered to it.

The TypeScript and Python clients connect as a role in the same way
(`role` in their configuration, `?role=`), and both have `roles` too,
as `db.roles`.

## Named locks

```rust
let guard = db.lock("shop.migrate").await?;      // waits
if let Some(guard) = db.try_lock("shop.maintenance").await? { .. }
guard.unlock().await?;
```

For work only one process should do, across transactions: migrations,
maintenance. The lock is held until `unlock`, or until the guard is
dropped or the process dies. It occupies one pooled connection.

## From SQL

| SQL | Here |
|---|---|
| `WHERE lower(email) = lower($1)` | an index `on_expr(col("email").lower())`, read with `KeyRange::eq([email.to_lowercase()])` |
| `WHERE id > $1 ORDER BY id LIMIT $2` | `.range(KeyRange::new(Bound::excluded([cursor]), Bound::Unbounded)).limit(n)` |
| any `WHERE` left to the planner | `.filter(..)` with no way in named: the server reads a range of a key where the filter is one ("Reading"), and `explain` says which |
| `WHERE (date, id) < ($1, $2) ORDER BY date DESC, id DESC` | an index on `(.., date, id)` read `.reverse()` with upper bound `Bound::excluded([.., date, id])` |
| `col = ANY($1)` on a key | `.keys(..)` or `.index_ranges(name, values.map(KeyRange::eq))` |
| `col = ANY($1)` elsewhere | `.filter(col("c").in_list(values))` |
| `WHERE parent_id IS NULL` on an index | `KeyRange::is([.., Value::Null])` |
| `WHERE k IS NOT DISTINCT FROM $1` | `KeyRange::is([k])` |
| `SELECT EXISTS(..)`, `SELECT now()` | `Query::row().select(..)` |
| `RETURNING *` | `.returning_all()` |
| `jsonb_array_elements_text(a)` | `col("a").json_texts()`, a list: `in_list`, `each` |
| `a OR b` over two different indexes | two queries (in `db.read(..)` for one moment), merged by the caller |
| `UNION` | two queries, merged by the caller |
| `SELECT count(*) FILTER (WHERE ..)` | `count().filter(..)` |
| `SELECT ... FOR UPDATE` then `UPDATE` | the same two statements in `db.transaction(..)`: a row read and since changed by another commit is caught at the commit, and the work is run again |
| `UPDATE .. WHERE id IN (SELECT .. ORDER BY .. LIMIT n FOR UPDATE SKIP LOCKED) RETURNING` | `Update::rows(Query::table(..).index(..).filter(..).limit(n)).set(..).returning(..)` |
| `INSERT .. ON CONFLICT (k) DO UPDATE SET n = t.n + 1 RETURNING n` | `.on_conflict_update(index).update("n", col("n") + 1).returning(["n"])` |
| `pg_advisory_lock(k)` (session) | `db.lock(name)` |
| `pg_advisory_xact_lock(k)` | nothing: a transaction's result is as if it had run alone; `db.exclusive(..)` to hold the database while it runs |
| `PREPARE` / a driver's statement cache, `$1` | `Prepared::new(statement)` with `param(0)`, run with `db.execute(&prepared, [values])` |
| `BEGIN; UPDATE ..; UPDATE ..; INSERT ..; COMMIT` sent as one string, or a pipeline | `db.batch(Batch::new().add(..).add(..))` |
| `UPDATE .. WHERE balance >= $1` and checking the row count before going on | `.filter(..)` on the update and `.expect(1)` after it in a batch |
| `a @> '[{"address": "x"}]'` | an `on_each(col("a").json_pluck("address"))` index, read with `KeyRange::eq([.., "x"])`; or `col("a").json_contains(json)` as a filter |
| `WITH RECURSIVE` over `parent_id` | `ancestors` / `descendants` |
| `to_tsvector` / `@@` / `ts_rank` / `ts_headline` | a full-text index, `search`, `Expr::Rank`, `Func::Headline` |
| a stored function | a Rust function that returns an `Expr` |

## Several servers

A client is given one host and talks to one server. In a cluster
(`OPERATIONS.md`, "A cluster") that host is the cluster's router, and
nothing in the client knows there is more than one server behind it.
Under TLS the router has to be told which database a connection is
for before it can read the greeting, and reads it from the name the
client asks the server to prove: give `tls_name=db-<database>.<the
cluster's domain>` beside `tls_ca`.

A database that nobody was using is restored on a server by its first
connection, which waits for that: `connect_timeout` should allow for
it. No query and no transaction reaches two databases, on one server
or on two.

With the client's `cluster` feature: `move_database(&source,
&destination, name)` moves a database between two servers that share
nothing, given a client on each with its administrator's password,
and is what `database move` runs; `admin().hold(name)` is its first
step by itself; `admin().attach(name, force)` and
`admin().detach(name)` ask a server of a cluster to have a database
or to let it go. The TypeScript, Python, Go, Java, C#, Swift and C++
clients have the same, with no feature to turn on: `moveDatabase(source,
destination, name)` in TypeScript, `Client.moveDatabase(source,
destination, name)` in Java, `Admin.MoveDatabaseAsync(source,
destination, name)` in C#, `moveDatabase(name, from: source, to:
destination)` in Swift, `database.MoveDatabase(ctx, source,
destination, name)` in Go and `move_database(source, destination,
name)` in Python and C++, and `hold`, `attach` and `detach` on
`db.admin` (on `db.admin()` in Java, `HoldAsync`, `AttachAsync` and
`DetachAsync` on `db.Admin` in C#, in Go `Admin().Hold(ctx, name)`,
`Admin().Attach(ctx, name, force)` and `Admin().Detach(ctx, name)`, and
on its `Admin` in C++); the server is still to be built with its
`cluster` feature.

## A sharded database

A cluster can hold one database on several servers: a **sharded
database**, whose tables are split into **shards** by a key
(`SCALING.md`). To an application it is one database, at one URL, with
the same requests; what differs is said here. The server is built with
its `cluster` feature, and so is the Rust client for the four requests
below; the other clients have them with no feature to turn on.

```rust
admin.admin().create_sharded_database("shop", "password", 16).await?;   // 16 shards: a power of two, from 1 to 1024
let db = Client::connect_url("database://shop:password@router/shop").await?;
db.create_sharded_table(orders, ["customer"]).await?;   // split by the first column of its primary key
db.create_reference_table(items).await?;                // copied whole into every shard

// Or a database that is not sharded, made sharded where it is, with no dump:
// each of its tables split by the first columns of its primary key, or a
// reference table; then its shards split until it has four.
admin.admin().shard_database("shop", 4, &[("orders", &["customer"]), ("items", &[])]).await?;
```

- **A table says how it is split when it is made.** Its **shard key**
  is the first column of its primary key, or the first several: rows
  with the same shard key are in the same shard. A **reference table**
  is in every shard whole: for what is small, seldom written and read
  beside everything else. `create_table` is refused on a sharded
  database, and the other changes to tables are the same requests.
- **What a table of a sharded database cannot have:** `volatile`; a
  shard key column that is `auto_increment` or of a type other than
  bool, int, text, bytes, uuid, timestamp or date; an `auto_increment`
  column in a reference table; a unique index that does not begin with
  the shard key; a foreign key to a table that is neither a reference
  table nor split by the same key, with the key among the foreign key's
  first columns. An `auto_increment` column of a table that is split
  gives numbers that are unique across the database and not in the
  order the rows were made.
- **A statement that names its shard key costs what it costs on any
  database.** That is a statement by primary key, or by an index that
  begins with the shard key, whose ranges fix the shard key to one
  value; a `planned` one with no join whose filter says `eq` one value
  for each column of the shard key, and otherwise only compares columns
  of its own table with values (`eq`, `ne`, `lt`, `is_null` and the
  like, joined by `and`); and an insert that gives it. Give the key,
  and the values compared with, as values of the columns' own types: an
  int for an int column. A statement by keys of several shards is
  answered by those shards alone.
- **A query that names no shard key is answered by every shard**, and
  its `order_by`, `distinct`, `limit` and `offset` hold over all of
  them. It may join a reference table, or a table split by the same key
  on that key.
- **A query in an expression may read every shard.** One that reads
  nothing of the query it is in (`list_of`, `scalar` or `exists` of a
  query of its own) is answered over all the shards first. So is one
  that finds its rows by values the outer query gives it, each with
  `eq` in its filter or at the front of its key range, if it is an
  `exists`, or a `scalar` of an aggregate without `group_by`: "each
  line under the average of its item", "customers with no order". Any
  other that reads rows of another shard is refused
  (`InvalidRequest`), and so is one in a transaction or in a write.
  Such a query finds each shard at one commit throughout; in a batch
  of queries, all of the shards at the batch's one moment. The keys asked
  for, and what each came to, are held in the memory of the server
  asked, up to `DATABASE_STEPS_MB`: a query that would hold more is
  refused with a message that says so. Conditions of the outer query's
  own leave fewer keys to ask for. A batch of such queries may be
  refused with `Conflict` while the shards are written to without a pause:
  send it again.
- **A query over the rows of a query** is `each` over a `list_of` of
  it, here as on one database:
  `Query::row().each("total", list_of(totals)).select("most", max(col("total")))`.
  `each` gives each distinct item once: where equal rows are to count
  more than once, select a value that tells them apart as well, as
  `JsonArray` of the group's key and its total does. Often no such query is needed:
  `group_by` takes a `scalar` of a query as it takes any expression,
  which groups customers by how many orders each has.
- **Counting and grouping are over all the shards too.** `count`,
  `sum`, `min`, `max`, `avg`, `collect` and the two that say whether
  any or all are true give what they would give of one database with
  all the rows; `group_by`, `having`, `order_by`, `limit` and
  `with_total` apply to the groups of all the shards together. A list
  made by `collect` holds every shard's values, one shard's after
  another's. One aggregate is refused (`InvalidRequest`): one over
  `distinct` values, since a value two shards hold would be counted by
  both. Group by the value and count the groups instead, or give the
  shard key.
- **Writes on several shards happen on all of them or on none**: an
  update or delete that names no shard key, an insert whose rows fall
  in several shards, a batch, and every write to a reference table. A
  batch's `expect` counts the rows of all shards together, and the
  queries of one batch read every shard as of one moment, holding up no
  write: a batch of queries, of one query if need be, is how to read a
  sharded database at one moment. A query on its own reads each shard
  as of its newest commit, and may find a write across shards on one
  shard and not yet on another.
- **Transactions are the same requests.** `transaction` may read and
  write on several shards, and commits on all of them or on none, with
  a `Conflict` to run it again if what it read on any of them has
  changed. Each statement inside one names its shard key, or reads only
  reference tables. `exclusive` and `begin` are on one shard: a
  statement of theirs for a second shard is refused (`SeveralShards`).
  Where `transaction` has gone over to an exclusive run after
  conflicts and is refused so, it runs optimistically again, up to 24
  runs in all, and then gives the last `Conflict`; a run that came to
  several shards and conflicted is never followed by an exclusive one,
  but by those runs. A reading
  transaction reads each shard as it was when it first came to it, so
  what it reads on two shards may be of two moments. A savepoint
  stands on every shard the transaction comes to.
- **Not on a sharded database:** named locks, and `dump`, `restore`,
  `base` and `recover` of the database as a whole (each shard is a
  database named `shop--0`, `shop--1` and so on, and is dumped as one).

Every client reads the database's shard map once a server tells it
the database is sharded, and sends each statement that is for one shard
straight to it, by the rules above, so such a statement makes one round
trip, as on any database; what reads only reference tables goes to the
shards in turn, and anything else to the server it is connected to,
which sends it on. A shard that has been split since says so, and the
client reads the map again and sends that statement the long way once.
Every client begins a transaction on each shard it comes to, and sends
each statement of it straight to its shard, so a statement inside a
transaction is one round trip as well. The beginning on a shard goes
with the transaction's first statement there, in the same round trip,
unless savepoints stand, which the shard is given first, or the
transaction only reads, when the shard is begun on its own. An
optimistic transaction's beginning on a shard also gives it the ticket
its part will be sealed under. One that stayed on one shard commits
there; one that came to several seals its part on each and is committed
by the server it is connected to, all in one round trip: the seals and
the commit that names their tickets go at once, and a shard that is
brought the commit first waits for its seal. A rollback, and a
savepoint, go to every shard at once too. A shard that
has been split since the transaction began says so, and the transaction
conflicts, to be run again by the map as it is now. A shard whose server
let it go since the client last used it (a move does) closed the
connections kept to it: the transaction's beginning there, refused so
with `Connection`, is sent once more on a new connection, which finds
the shard where it is now; what went with it was undone with the
connection. The
other clients' names for the
four requests: `createShardedDatabase`, `createShardedTable`,
`createReferenceTable` and `shardDatabase` in TypeScript, Java and
Swift, `CreateShardedDatabase`, `CreateShardedTable`,
`CreateReferenceTable` and `ShardDatabase` in Go (`...Async` in C#),
and the Rust names in Python and C++.

## Not here

Things Postgres has that this does not, so that nobody goes looking:
regular expressions (`like`, `try_cast` and the text functions cover the
common matches); collations (text orders by bytes); `UNION`; window
functions other than `with_total`; adding a foreign key or a check to a
table that exists (declare them at creation); changing a column's type;
cancelling another connection's statement (each request has its own
deadline, `statement_timeout`); a query, a join or a transaction over
two databases, whether or not one server has both.
