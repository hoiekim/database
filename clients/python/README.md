# The Python client

A synchronous client for the database server, on the standard library
alone: no dependency to install, nothing compiled. Python 3.9 or later.

```sh
pip install hoie-database-client
```

```python
from hoie_database_client import *

db = Client.connect("database://shop:secret@database:5454")

db.create_table_if_not_exists(
    TableDef("mails")
    .column(ColumnDef("mail_id", Type.UUID).default_random_uuid())
    .column(ColumnDef("user_id", Type.UUID))
    .column(ColumnDef("subject", Type.TEXT).default(""))
    .column(ColumnDef("date", Type.TIMESTAMP).default_now())
    .column(ColumnDef("read", Type.BOOL).default(False))
    .primary_key(["mail_id"])
    .index(IndexDef("mails_user_date").on(["user_id"]).on_desc("date").on(["mail_id"]))
)

# The newest 50 mails of a user: 50 index entries read, 50 rows fetched.
page = db.query(Query.table("mails").index("mails_user_date", KeyRange.eq([user_id])).limit(50))
for mail in page:
    print(mail["subject"], mail["date"])

# Several statements as one, as if nothing else wrote while it ran.
def mark_read(tx: Transaction) -> int:
    unread = tx.query_one(
        Query.table("mails").index("mails_user_date", KeyRange.eq([user_id]))
        .select("n", count().filter(col("read").eq(False)))
    )["n"]
    tx.update(Update.table("users").key([user_id]).set("unread", unread))
    return unread

unread = db.transaction(mark_read)
```

The vocabulary is the Rust client's, name for name: `docs/CLIENT.md`
describes what each piece means and how the things usually said in SQL
are said here. `Query.table`, `Update.table` and `Delete.from_`
return a `TableQuery`, `TableUpdate` or `TableDelete` that requires an
access method (`key`, `range`, `index`, `search`, `ancestors`,
`descendants`, `whole`, or `planned`) before filtering or executing;
when adding this client to an application, also add the recommended
review rule in `docs/CLIENT.md` ("Preventing accidental full-table
scans") to flag `.whole()`, `.planned()`, and unbounded
`KeyRange.all()` on large tables. The bytes on the wire are `docs/PROTOCOL.md`.

## What differs from the Rust client

- **Names the language takes get an underscore:** `and_`, `or_`, `not_`,
  `KeyRange.is_`, `Delete.from_`, `all_`, `any_`, `list_`, `sum_`, `min_`,
  `max_`, and `recover(from_=...)`. `Expr.Depth` and `Expr.Rank` are
  `depth()` and `rank()`.
  Constructors are plain calls: `TableDef("t")`, `ColumnDef("c", Type.INT)`,
  `IndexDef("i")`.
- **Expressions are built with methods, not `and`/`or`/`not`:**
  `col("a").eq(1).and_(col("b").gt(2))`. Python's own `and` cannot be
  overloaded, so using an expression as a truth value raises `TypeError`
  instead of silently dropping half a filter. `+ - * / %` and unary `-`
  work on expressions.
- **Builders do not change:** each method returns a new builder, so a
  query kept in a variable can be narrowed twice. A `Batch` is the same.
- **It greets the server with protocol version 11** (`PROTOCOL_VERSION`),
  so it needs a server that speaks it: one released with sharded databases
  (`docs/CLIENT.md`, "A sharded database") or since. An older server refuses the
  greeting with `ProtocolMismatch`, which `connect` raises; the client
  does not fall back to an older version. Upgrade the server first: a
  server answers every older client as before.
- **A transaction of a sharded database goes through the server the
  client is connected to,** which sends each of its statements on to
  its shard: one round trip more inside the cluster, where the Rust
  client begins it on the shards themselves. A statement outside a
  transaction is sent to its shard as the Rust client sends it (see
  "Administration").
- **Properties where Rust has methods without arguments:** `db.admin`
  and `db.roles`. Rights are `Rights`, an `enum.IntFlag`:
  `Rights.READ | Rights.INSERT`.
- **A hold is a context manager** (`with db.admin.hold("shop") as
  held:`), and `move_database(source, destination, name)` is a function
  of the package.
- **`serial(work)`** begins a serial transaction on a directory held in
  the application's process, and is `exclusive` over a server
  (`docs/CLIENT.md`).
- **Calls block.** A `Client` may be shared between threads; it keeps a
  pool of connections (8 by default, `?pool=n` in the URL). A
  transaction is used by one thread at a time.
- **A transaction is a context manager:** it commits when the block
  ends and rolls back if the block raises. `db.transaction(work)` is the
  one that runs `work` again after a conflict, as in the Rust client
  (`docs/CLIENT.md`, "Transactions"): `optimistic_runs` times beside
  other writers, 2 unless set (`?optimistic_runs=1` in the URL, or 0 to
  take the write lock from the start), then as the database's only
  writer; and while more than a third of a client's transactions
  conflict on their first run, only one in eight still runs beside the
  others first. `transaction`, `exclusive` and `read` begin with their
  first statement, in the same request; `begin()`, `begin_optimistic()`
  and `begin_read()` begin at once.

```python
with db.begin() as tx:              # exclusive; begin_optimistic(), begin_read()
    tx.insert(Insert.into("audit").set("action", "user.create"))

with db.lock("shop.migrate"):       # a named lock, held until the block ends
    migrate(db)
```


## Prepared statements, batches and explain

A statement run often is built once with `param(n)` where its values
go, and run with `execute`: each connection sends it to the server
once, and after that only its number and the values travel.

```python
by_user = Prepared(Query.table("mails").index("mails_user_date", KeyRange.eq([param(0)])).limit(50))
page = db.execute(by_user, [user_id])
```

A `Batch` is several statements sent as one request and run as one
transaction, which is one round trip instead of one per statement.
`expect(n)` after a statement makes the batch stop with
`ErrorCode.UNMET`, and leaves nothing of it done, unless that statement
affected exactly `n` rows:

```python
moved = db.batch(
    Batch()
    .add(Update.table("accounts").key([1]).filter(col("balance").ge(10)).set("balance", col("balance") - 10))
    .expect(1)
    .add(Update.table("accounts").key([2]).set("balance", col("balance") + 10))
    .add_prepared(by_user, [user_id])
)  # a Rows for each statement
```

`db.explain(query)` (or `explain_prepared`) runs a query and answers
what it made the server read: `index_entries`, `rows_read`,
`rows_returned`, `took` and `way`, the way into each table, such as
`"mails" by index "mails_user_date", chosen`. `Query.whole()` makes a
query read the table itself in primary key order, whatever its filter.

## Summary indexes

A summary index keeps totals per group as rows change, so a grouped
aggregate costs its groups, not its rows (`docs/CLIENT.md`, "Summary
indexes"). It is made as the Rust client makes it: `on`, `on_each` and
`filter`, then `summary(names, totals)`, each total a `(name, aggregate)`
of `count()`, `count().filter(..)`, `sum_(x)`, `min_(x)` or `max_(x)`:

```python
from hoie_database_client import IndexDef, KeyRange, Query, col, count, max_, sum_

by_customer = (
    IndexDef("orders_by_customer")
    .on(["customer"])
    .on_each(col("tags"))
    .filter(col("amount").ge(0))
    .summary(
        ["customer", "tag"],
        [
            ("count", count()),
            ("unpaid", count().filter(col("paid").eq(False))),
            ("total", sum_(col("amount"))),
            ("latest", max_(col("placed"))),
        ],
    )
)
db.create_index("orders", by_customer)  # or in the table: TableDef("orders")...index(by_customer)

# One row per group: customer, tag, count, unpaid, total, latest.
groups = db.query(Query.table("orders").index("orders_by_customer", KeyRange.eq(["ann"])))
```

`describe()` gives a summary index with its `summary_names` set (`None`
for any other kind of index) and its `summary_totals`.

## Values

| Database | Python |
|---|---|
| NULL | `None` |
| bool | `bool` |
| int (64-bit) | `int`; one that does not fit 64 bits raises `ValueError` |
| float | `float` |
| decimal | `decimal.Decimal`, exact; at most 30 digits after the point |
| text | `str` |
| bytes | `bytes` (`bytearray` and `memoryview` are accepted) |
| uuid | `uuid.UUID` |
| timestamp | `datetime.datetime` |
| date | `datetime.date` |
| json | read: the parsed value. Written: a `dict`, or `Json(value)` for anything else |
| list | `list` (a `tuple` is accepted) |

**Timestamps** are microseconds since 1970-01-01T00:00:00Z. One read
from the server is a `datetime` with `tzinfo=timezone.utc`. One written
may be in any zone and is converted exactly, to the microsecond; a
`datetime` *without* a zone is taken to be UTC, not local time. The
database holds times and days far outside the years 1 to 9999 that
`datetime` can express; those are read as `Timestamp(micros)` and
`Date(days)`, which may also be written.

**JSON** must be told from text and from lists when written: `"x"` is
text and `[1, 2]` is a list, so a JSON string or array is written
`Json("x")` or `Json([1, 2])`. A `dict` can only be JSON and needs no
wrapper. Object keys come back in the order the server stores them: by
length, then by bytes. The server keeps an integer inside JSON exactly
from -2^63 to 2^64-1 and reads a larger one as a float, so one beyond
that raises `ValueError`; `float(n)` writes the float.

## On the server's host

An application on the server's own host can connect through the
server's Unix domain socket (its `DATABASE_SOCKET`) instead of TCP:
`?socket=/run/database/database.sock` in the URL, or `socket=` in a
`Config`. The host and port are then not used. A socket is never
encrypted, so a socket and TLS together are refused.

## TLS

Without a setting a connection is in the clear, the password included,
which is right only on a network nobody else can listen on; a server
started with a certificate refuses such a connection unless it was told
`DATABASE_TLS=optional`. The settings go in the URL, or in the `tls` of
a `Config`:

```python
# The server's certificate must be signed by an authority in this file, and by no other.
Client.connect("database://shop:secret@database:5454?tls_ca=%2Fetc%2Fdatabase%2Fca.pem")
# Reached by an address, or by a name the certificate does not carry.
Client.connect(Config("10.0.0.5", 5454, "shop", "secret", tls=Tls(ca="/etc/database/ca.pem", name="database.example.com")))
# Signed by a public authority.
Client.connect("database://shop:secret@database.example.com?tls=on")
```

| URL | `Config.tls` | |
|---|---|---|
| `tls=on` | `Tls()` | TLS, the server verified against the system's certificate authorities |
| `tls_ca=<file>` | `Tls(ca=...)` | verified against the authorities in that PEM file, and no other |
| `tls_cert=<file>` | `Tls(cert=...)` | the server must present exactly the first certificate in that PEM file, as for a certificate of its own making; neither its names nor its dates are checked |
| `tls_name=<name>` | `Tls(name=...)` | the name or address the certificate must be for, where that is not the host |
| `tls=off` | `None` | in the clear: the default |

`tls_ca`, `tls_cert` and `tls_name` turn TLS on by themselves, and
`tls=off` beside any of them is an invalid URL, as are `tls_ca` and
`tls_cert` together. A client that asks for TLS always verifies the
server: the certificate's authority and the name it is for, or, with
`tls_cert`, that it is exactly that certificate. There is no setting
that encrypts without verifying, and no falling back to a connection in
the clear. A server that cannot be verified, or that serves no TLS,
raises a `DbError` of code `CONNECTION` before the password is sent.
Only TLS 1.3 is spoken.

The certificate is read as the server's own client reads it. It is for
the names and addresses it lists as subject alternative names, never for
its subject's common name, with a wildcard standing for the whole
leftmost label only. Each certificate of the `tls_ca` file is trusted as
the issuer of one the server presents: an intermediate authority's as
well as a root's, but not the server's own certificate unless it signed
itself: named as its own issuer, with an authority key identifier, where
it has one, whose key identifier, serial number and issuer's name, each
where given, are its own, signed with an algorithm of its own key's
kind, and by its own key (with OpenSSL before 1.1.1h, also with a
keyUsage, where it has one, that lets it sign certificates). On Python
3.9, which shows no verified chain, a file holding the server's own
certificate is refused unless that certificate signed itself, also
beside the authority that issued it, which the server's own client
takes. The system's authorities are taken the same way: the server's
own certificate found among them is its own authority only where it
signed itself, which the client checks with a second handshake, and
makes nothing the server sent beside it an authority (on Python 3.9, it
is taken as OpenSSL takes it). A self-signed certificate of the file is asked its dates and what
it is for as any other is, and is refused where it constrains names
(nameConstraints), which OpenSSL does not hold it to. An authority's name
constraints bind the certificates below it, those of the file's own
authority as well. Whether the authority is the file's or the system's,
each certificate below it, the server's among them (and a self-signed
one that is its own authority):

- where it says what it is for (extendedKeyUsage), must say `serverAuth`
  itself, Server Gated Cryptography's purposes, which OpenSSL takes in
  its place, not being it;
- must be signed with RSA (PKCS #1, or PSS with its salt as long as its
  hash) with SHA-256, -384 or -512, ECDSA with SHA-256 or -384, or
  Ed25519, and each key of the chain, the authority's too, must be RSA
  of 2048 to 8192 bits with an odd exponent of 3 to 2^33-1, both
  numbers written as DER writes them (not negative, no needless leading
  zero), EC of P-256 or P-384 as an uncompressed point, or Ed25519, and
  none of the eight eMudhra keys the server's own client distrusts;
- must be of version 3, the server's not an authority's (CA:TRUE) and
  each intermediate one, with no more intermediates below it than its
  pathLenConstraint allows, and no more than six in all;
- may mark critical no extension but keyUsage, subjectAltName,
  basicConstraints, nameConstraints, cRLDistributionPoints,
  extendedKeyUsage and the signed certificate timestamps.

Python 3.9 shows the client the server's certificate alone, and asks
these of it alone: of an intermediate, of how many there are, of the key
that signed the server's certificate and of the authority, it takes what
OpenSSL takes (an intermediate for Server Gated Cryptography alone, or
with a critical certificatePolicies, or under a pathLenConstraint that
OpenSSL does not count it against, seven intermediates or more, an
issuer's key of P-521, of RSA above 8192 bits, with an exponent above
2^33-1 or with a number written with a needless leading zero, or of EC
as a compressed or hybrid point, or a distrusted key of an intermediate
or of the authority).

Only the `CERTIFICATE` blocks of a `tls_ca` or `tls_cert` file are read, so it
may hold a private key or other text beside them; a file that cannot be
read, or holds no certificate, raises `CONNECTION` before anything is
sent, as does an empty name (`Tls(name="")`, or an empty host with no
name), which is never taken for the host's.

## Errors

Everything the server refuses raises `DbError`, with `code` (an
`ErrorCode`), `message`, and for the constraint errors `constraint` and
`table`. A value Python holds that the database has no kind for raises
`TypeError` or `ValueError` before anything is sent.

```python
try:
    db.insert(Insert.into("users").set("email", email))
except DbError as e:
    if e.violates("users_email"):
        ...
```

A request answered `Unavailable` was not carried out, and its
connection is not kept: the database it was opened on was dropped,
restored over or moved to another server. The next request opens a new
connection to the same host, which in a cluster is the router and
finds the database where it now is (`docs/OPERATIONS.md`, "A
cluster").

## Administration

`db.admin` has `create_database`, `drop_database`, `set_password`,
`list_databases`, `checkpoint`, `check`, `stats`, `dump(out)` and
`restore(source, replace=False)`; all but `checkpoint`, `check`, `stats`
and a dump of the connection's own database need the administrator's
password (`Client.connect("database://<admin password>@host")`).

With the server's archive (`DATABASE_ARCHIVE`, `docs/OPERATIONS.md`),
`base(databases)` writes a base of them to it, `archive(history,
commits=False)` reports what it holds, and `recover(from_, to, target,
replace=False, password="")` makes `target` what `from_` held at
`Moment.end()`, `Moment.time(datetime)` or `Moment.position(generation,
offset)` (as `archive(..., commits=True)` lists them).

`hold(name)` holds a database for a move to another server: it takes no
write until the `Held` is released, and a dump taken then holds every
commit it acknowledged. `move_database(source, destination, name)`
does the whole move with two clients that have each server's
administrator's password: hold, dump into the destination, and drop at
the source only once the destination has all of it. A server of a
cluster is asked to have a database with `attach(name, force=False)`,
and to let one go with `detach(name)`. Holding needs a server built
with clusters.

A sharded database (`docs/CLIENT.md`, "A sharded database") is made on
a server of a cluster with `create_sharded_database(name, password,
shards)` or `create_sharded_database_if_not_exists`, and each of its
tables by a client connected to it, which says how the table is split:

```python
admin = Client.connect("database://<admin password>@database:5454")
admin.admin.create_sharded_database("shop", "secret", 16)   # 16 shards: a power of two, from 1 to 1024
db = Client.connect("database://shop:secret@database:5454")
db.create_sharded_table(orders, ["customer"])   # split by the first column of its primary key
db.create_reference_table(items)                # copied whole into every shard
```

The columns given to `create_sharded_table` are the table's shard key:
the first column of its primary key, or the first several. Any others
raise `DbError` with `ErrorCode.INVALID_REQUEST` before anything is
sent. It and `create_reference_table` are methods of a `Client` and not
of a transaction: the tables of a sharded database are changed outside
one. `create_table` is refused on a sharded database, and every other
request is the one it is on any database, with the differences
`docs/CLIENT.md` lists. Of the transactions, `transaction` may write in
several shards; `exclusive` and `begin()` are on one shard, and a
statement of theirs for a second is refused with
`ErrorCode.SEVERAL_SHARDS`. Where `transaction` has gone over to its
run as the only writer after conflicts and is refused so, it runs the
work beside other writers again, up to 24 runs in all, and then raises
the last conflict.

A client whose server says in its greeting that the database is sharded
reads the database's shard map and tables with its first statement, and
from then on sends a statement outside a transaction (a query, insert,
update or delete, a prepared one, or a batch) that is for one shard by
its shard key straight to that shard: as the database `<name>--<n>`,
with the same password or role, settings and TLS, on connections of its
own. A query that names no way in (`planned()`) is for one shard too
where its filter gives each column of the shard key one value (`eq` or
`is_not_distinct_from`) and holds nothing but comparisons of the table's
own columns with values of their types, and `is_null`, joined by `and`.
A statement that reads only reference tables goes to any shard, and
everything else to the database itself, as does every statement of a
transaction. A shard key counts only as values of its columns' own
types: `1` for an int column, never `1.0`, `True` or `"1"`. A shard that
answers `WRONG_SHARD` (its shards were split since the map was read) has
run nothing: the map is read again, and the statement goes to the
database itself that once. A database that is not sharded is asked for
nothing more.

`shard_database(name, shards, tables)` makes a database sharded where
it is, of at least `shards` shards, with nothing copied and writes
refused only for moments (`docs/SCALING.md`, section 7). Of a database
that is not sharded, `tables` names each of its tables with the
columns it is split by, the first of its primary key, or none for a
reference table; a table that may not be that is refused by name, and
nothing is changed. Of a sharded database, `tables` is left out, and
shards are split until there are `shards`:

```python
admin.admin.shard_database("shop", 4, {"accounts": ["id"], "items": []})   # accounts split by id, items a reference table
admin.admin.shard_database("shop", 8)                                       # sharded already: its shards split until there are 8
```

## Roles

A role of a database has a password of its own and rights on tables:
read, insert, update, delete, schema. A client connects as one by naming
it, with the role's password where the database's would be:

```python
db = Client.connect("database://shop:<role password>@database:5454?role=reader")
# or, with a Config: Config("database", 5454, "shop", "<role password>", role="reader")
```

A wrong password, the database's own password with a role named, and a
role that is not there are all refused at `connect` with
`ErrorCode.ACCESS_DENIED`. A statement that needs a right the role lacks
raises `DbError` with the same code, and a message that names the role
and the table: `role "reader" may not read table "orders"`. A revoke
binds the next statement of a client that is already connected.

Roles are made and granted through `db.roles`, connected with the
database's own password:

```python
db.roles.create("reader", "<role password>")      # create_if_not_exists, drop, drop_if_exists, set_password
db.roles.grant("reader", Rights.READ, "orders")
db.roles.grant_everywhere("writer", Rights.READ | Rights.INSERT | Rights.UPDATE)
db.roles.revoke("reader", Rights.READ, "orders")  # revoke_everywhere
for entry in db.roles.list():                     # a RoleRights per role and table
    print(entry.role, entry.table, entry.rights)  # table None: the rights on every table
```

## In the application's process

The package `hoie-database` holds the database in the application's own process
and gives this client of it (`bindings/python` in the repository). It
does so with `Client.connect(config, connector)`: the connector opens a
`Transport` for each of the client's connections, which answers the
frames the client writes as a server would, and the address in
`config` is not used. Its clients have serial transactions:
`serial(work)` begins one on the directory the process holds
(`docs/CLIENT.md`).

## Tests

```sh
cargo build -p hoie-database --features tls,cluster   # the integration tests start target/debug/database, and ask TLS and clusters of it
cd clients/python
python -m unittest discover -s tests -t .
```

- `tests/test_vectors.py`: every message of
  `protocol/fixtures/vectors.json` (the golden vectors, kept by the Rust
  crate's own tests) encodes to the same bytes here, and every response
  in it decodes to what it describes.
- `tests/test_builders.py`: the builders say what the Rust builders say.
  Among them the summary index of `tests/summary.py`, which is the golden
  vector `request.ddl.create_index.summary`: `test_integration.py` makes
  it on a server, describes it back as sent, and reads its totals after
  inserts, updates and deletes.
- `tests/test_values.py`: Python values, URLs and rows, without a server.
- `tests/test_shards.py`: the hash of a shard key against the vectors of
  `docs/PROTOCOL.md`, the shard map read from its text, where each
  statement is sent by it, and a client over a transport that answers
  as a sharded database and its shards.
- `tests/test_requests.py`: the requests the vectors do not hold
  (prepared statements, batches, `explain`, transactions that begin with
  a statement, roles, the archive, holds, sharded databases) encode to
  the bytes `docs/PROTOCOL.md` gives, what is refused before anything is
  sent, and how a client counts conflicts, without a server.
- `tests/test_integration.py`: every kind of request against a real
  server, in the clear and under TLS with the certificates of
  `protocol/fixtures/tls`, through a Unix domain socket, as a role, with
  the server's archive, moving a database between two servers, and on
  a sharded database of a server started as a cluster of one. Skipped if
  no server binary is found; `DATABASE_BIN` names one. The tests of
  holding, of moving and of a sharded database are skipped on a server
  built without `cluster`, unless `DATABASE_TEST_CLUSTER` is set: then
  they fail. With `DATABASE_TEST_EMBEDDED=1` the same tests run against a
  directory held in the test's process by the package `hoie-database`,
  built in `bindings/python` and installed, but for those about what only
  a server has.
