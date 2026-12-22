# The C++ client

A synchronous client for the database server, in C++17 on POSIX sockets
alone, with OpenSSL for TLS where it is found. Built with CMake 3.16 or
later.

```cmake
# An application's CMakeLists.txt: from the release's tag,
include(FetchContent)
FetchContent_Declare(hoie_database_client
    URL https://github.com/hoiekim/database/archive/refs/tags/cpp-v0.2.0.tar.gz
    SOURCE_SUBDIR clients/cpp)
FetchContent_MakeAvailable(hoie_database_client)
# or from a checkout of the repository, add_subdirectory(path/to/database/clients/cpp),
# or, once installed (cmake --install), find_package(hoie_database_client REQUIRED)
target_link_libraries(app PRIVATE hoie::hoie_database_client)
```

Each release of the repository is tagged `cpp-v<version>`.

```cpp
#include <hoie/database/client.hpp>
using namespace hoie::database;

Client db = Client::connect("database://shop:secret@database:5454");

db.create_table_if_not_exists(
    TableDef("mails")
        .column(ColumnDef("mail_id", Type::Uuid).default_random_uuid())
        .column(ColumnDef("user_id", Type::Uuid))
        .column(ColumnDef("subject", Type::Text).default_(""))
        .column(ColumnDef("date", Type::Timestamp).default_now())
        .column(ColumnDef("read", Type::Bool).default_(false))
        .primary_key({"mail_id"})
        .index(IndexDef("mails_user_date").on({"user_id"}).on_desc("date").on({"mail_id"})));

// The newest 50 mails of a user: 50 index entries read, 50 rows fetched.
Rows page = db.query(Query::table("mails").index("mails_user_date", KeyRange::eq({user_id})).limit(50));
for (const Row& mail : page) {
    std::cout << mail["subject"] << " " << mail["date"] << "\n";
}

// Several statements as one, as if nothing else wrote while it ran.
std::int64_t unread = db.transaction([&](Transaction& tx) {
    std::int64_t n = tx.query_one(Query::table("mails")
                                      .index("mails_user_date", KeyRange::eq({user_id}))
                                      .select("n", count().filter(col("read").eq(false))))["n"]
                         .get<std::int64_t>();
    tx.update(Update::table("users").key({user_id}).set("unread", n));
    return n;
});
```

The vocabulary is the Rust client's, name for name: `docs/CLIENT.md`
describes what each piece means and how the things usually said in SQL
are said here. `Query::table`, `Update::table` and `Delete::from`
return a `TableQuery`, `TableUpdate` or `TableDelete` that will not
compile until an access method (`key`, `range`, `index`, `search`,
`ancestors`, `descendants`, `whole`, or `planned`) is chosen; when
adding this client to an application, also add the recommended review
rule in `docs/CLIENT.md` ("Preventing accidental full-table scans") to
flag `.whole()`, `.planned()`, and unbounded `KeyRange::all()` on large
tables. The bytes on the wire are `docs/PROTOCOL.md`. The
headers are under `include/hoie/database/`: `client.hpp` takes in the
rest; `ast.hpp` holds what the builders build, as plain data.

## What differs from the Rust client

- **Names the language takes get an underscore:** `and_`, `or_`, `not_`,
  `case_`, `Client::delete_`, `KeyRange::new_`, `ColumnDef::default_`,
  `TableDef::volatile_`. `Expr::Depth` and `Expr::Rank` are `depth()` and
  `rank()`. Constructors are plain: `TableDef("t")`,
  `ColumnDef("c", Type::Int)`, `IndexDef("i")`.
- **Expressions are built with methods and operators:**
  `col("a").eq(1).and_(col("b").gt(2))`, `+ - * / %`, unary `-`, and
  `!`, which is `not_()`. `&&` and `||` are not given a meaning on
  expressions, since they would not evaluate both sides as the built-in
  ones do, and an expression does not convert to `bool`, so a filter
  cannot lose half of itself to the language's own logic.
- **Builders do not change:** each method returns a new builder, so a
  query kept in a variable can be narrowed twice.
- **It greets the server with protocol version 11** (`codec::PROTOCOL_VERSION`),
  so it needs a server that speaks it: one released with sharded databases
  (`docs/CLIENT.md`, "A sharded database") or since. An older server refuses the
  greeting with `ProtocolMismatch`, which the connection throws; the
  client does not fall back to an older version. Upgrade the server
  first: a server answers every older client as before.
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
  their own types, one of which is the shard key `eq` one value.
- `serial(work)` begins a serial transaction on a directory held in the
  application's process, and is `exclusive` over a server
  (`docs/CLIENT.md`).
- **Calls block.** A `Client` may be shared between threads, and copied:
  the copies share one pool of connections (8 by default, `?pool=n` in
  the URL), whose idle connections are closed when the last copy is
  gone. A transaction is used by one thread at a time.
- **Times are `std::chrono`:** a `Config`'s timeouts are milliseconds;
  in a URL they are seconds, as in every client (`?statement_timeout=2.5`).
- **A transaction is rolled back when it is destroyed open**, so one
  that an exception leaves is undone. A lock is held by its guard.

```cpp
{
    Transaction tx = db.begin();       // exclusive; begin_optimistic(), begin_read()
    tx.insert(Insert::into("audit").set("action", "user.create"));
    tx.commit();
}
{
    LockGuard migrating = db.lock("shop.migrate");   // held until the guard is destroyed
    migrate(db);
}
```

`Client` and `Transaction` both derive from `Db`, which has the
statements, so a function that only reads and writes takes a `Db&` and
works inside a transaction or outside one.

## Transactions

`db.transaction(work)` runs `work` beside the other writers and commits;
if a commit made meanwhile changed what it read, it runs `work` again,
up to `optimistic_runs` times in all (2 by default; `Config::optimistic_runs`,
`?optimistic_runs=n` in the URL), then once more as the database's only
writer, where it cannot conflict. `optimistic_runs=0` runs every
transaction as the only writer. Where conflicts are the rule, as in the
Rust client, a transaction that conflicts goes to the write lock without
a second run beside the others, and only one in eight is run beside them
first, until those commit again: the client counts, per pool, how its
first runs end. Only a conflict runs `work` again; any other error, the
work's own included, is thrown once.

On a sharded database `exclusive(work)` and `begin()` are on one shard:
a statement of theirs for a second shard throws `ErrorCode::SeveralShards`.
When `transaction`'s run as the only writer throws it, `work` is run
beside the other writers again, and again after each conflict, until it
commits or 24 runs were made in all; the last one's `Conflict` is then
thrown.

`transaction`, `exclusive(work)` and `read(work)` begin on the server
with their first statement, in one request (`BeginWith`): a transaction
that sends nothing sends nothing at all, a reading one sees the database
as of its first statement, and an exclusive one waits for the write lock
then. A statement that could not be sent (a value refused as it was
encoded) begins nothing, and the next one begins the transaction.
`begin()`, `begin_optimistic()` and `begin_read()` begin it there and
then.

## Prepared statements

A statement run often is prepared once, with `param(n)` where its values
go, and run with the values in order:

```cpp
Prepared by_token(Query::table("sessions").key({param(0)}));
std::optional<Row> session = db.execute(by_token, {token_hash}).opt();
Prepared pay(Update::table("accounts").key({param(0)}).set("balance", col("balance") - param(1)));
db.transaction([&](Transaction& tx) { tx.execute(pay, {account, amount}); });
```

Each connection sends the statement once and names it by its number
after that; a statement the server has let go of (it keeps 256 per
connection) is sent again by itself. The database held in the
application's own process (a `Transport`, as `bindings/cpp` gives it)
keeps no statements: there each run hands it the statement whole, which
costs no more than any other request does there. `Prepared` is made from a `Query`,
`Insert`, `Update` or `Delete`, and may be kept and shared between
threads. `param(n)` takes 0 to 4294967295; another number throws
`std::out_of_range`.

## Batches

A batch is statements run as one transaction in one request: all take
effect or none does, nothing else is written between them, and they are
on disk when `batch` returns, with one `Rows` for each statement. It
runs once, as the database's only writer, and is for statements that
need nothing from each other's answers. `expect(n)` says how many rows
the statement added last must affect (a query: return); any other number
stops the batch with `ErrorCode::Unmet`, and nothing of it takes effect:

```cpp
std::vector<Rows> done = db.batch(Batch()
    .add(Update::table("accounts").key({from}).set("balance", col("balance") - 30).filter(col("balance").ge(30)))
    .expect(1)
    .add(Update::table("accounts").key({to}).set("balance", col("balance") + 30))
    .add(Insert::into("transfers").set("from", from).set("to", to).set("amount", 30)));
```

A failed statement's error, or `Unmet`, names it by its place in the
batch, from 1. A batch of no statements sends nothing and returns no
results; `expect` with a negative number throws `std::out_of_range`.

## Explain

`db.explain(query)` runs a query for what it read in place of its rows:
`Explained` has `index_entries`, `rows_read`, `rows_returned`, `took`
(`std::chrono::microseconds`) and `way`, the way into each table, as
`"mails" by index "mails_user_date"` or `"mails" by the whole table,
chosen`. `explain_prepared(prepared, values)` explains a prepared query.
A query that is meant to read every row says so with `whole()`, and
`way` then shows it as its own way in and not as one chosen.

## Summary indexes

A summary index keeps totals per group as rows change, so a grouped
aggregate costs its groups, not its rows (`docs/CLIENT.md`, "Summary
indexes"). It is made as the Rust client makes it: `on`, `on_each` and
`filter`, then `summary(names, totals)`, each total a name and one of
`count()`, `count().filter(..)`, `sum(x)`, `min(x)` or `max(x)`:

```cpp
IndexDef by_customer = IndexDef("orders_by_customer")
                           .on({"customer"})
                           .on_each(col("tags"))
                           .filter(col("amount").ge(0))
                           .summary({"customer", "tag"}, {{"count", count()},
                                                          {"unpaid", count().filter(col("paid").eq(false))},
                                                          {"total", sum(col("amount"))},
                                                          {"latest", max(col("placed"))}});
db.create_index("orders", by_customer);   // or in the table: TableDef("orders")...index(by_customer)

// One row per group: customer, tag, count, unpaid, total, latest.
Rows groups = db.query(Query::table("orders").index("orders_by_customer", KeyRange::eq({"ann"})));
```

`describe()` gives a summary index with its `summary` set: its `names`
and its `totals`.

## Values

`Value` is a `std::variant` of one C++ type for each of the database's
kinds; `value.is<T>()`, `value.get<T>()` and `value.get_if<T>()` read it,
and every one of these types converts to a `Value` where a value is
asked for.

| Database | C++ |
|---|---|
| NULL | `nullptr` |
| bool | `bool` |
| int (64-bit) | `std::int64_t`; any integer type is accepted, and an unsigned one past 2^63-1 throws `std::out_of_range` |
| float | `double` |
| decimal | `Decimal`, exact; at most 30 digits after the point. `Decimal(1234, 2)` is 12.34; `Decimal::parse("12.34")` reads text as the server does |
| text | `std::string`, which must be UTF-8 |
| bytes | `Bytes` (`std::vector<std::uint8_t>`) |
| uuid | `Uuid` (`Uuid::parse`, `to_string`) |
| timestamp | `Timestamp`: a `std::chrono::time_point` of the system clock, in microseconds |
| date | `Date`: days since 1970-01-01 (`Date::from_ymd`, `ymd()`) |
| json | `Json`: the JSON text, checked when it is made |
| list | `Value::List` (`std::vector<Value>`) |

**Timestamps** are microseconds since 1970-01-01T00:00:00Z, in UTC with
no zone to convert: `timestamp_from_micros(n)` and `micros_of(t)` go
between the two, and `std::chrono::system_clock::now()` converts with a
`time_point_cast` to microseconds. The whole range the database holds is
a `Timestamp`, and every day of it a `Date`.

**JSON** is written as its text, `Json(R"({"a": 1})")`, so it is never
taken for text or a list. The text is checked when the `Json` is made,
as the server reads it, and `std::invalid_argument` is thrown for text
that is not JSON or that the server would not keep as written: an
integer beyond -2^63 to 2^64-1, which the server reads as a float
(write `1e20` for the float), or arrays and objects nested deeper than
100. `Json::string(text)` is a JSON string. Read back, the text is the
server's stored form: no spaces, and object keys by length, then by
bytes. The client parses no JSON for the application; any JSON library
reads `json.text()`.

## TLS

Without a setting a connection is in the clear, the password included,
which is right only on a network nobody else can listen on; a server
started with a certificate refuses such a connection unless it was told
`DATABASE_TLS=optional`. The settings go in the URL, or in the `tls` of
a `Config`:

```cpp
// The server's certificate must be signed by an authority in this file, and by no other.
Client::connect("database://shop:secret@database:5454?tls_ca=%2Fetc%2Fdatabase%2Fca.pem");
// Reached by an address, or by a name the certificate does not carry.
Config config("10.0.0.5", 5454, "shop", "secret");
config.tls = Tls{"/etc/database/ca.pem", "database.example.com"};
Client::connect(config);
// Signed by a public authority.
Client::connect("database://shop:secret@database.example.com?tls=on");
```

| URL | `Config::tls` | |
|---|---|---|
| `tls=on` | `Tls{}` | TLS, the server verified against the system's certificate authorities |
| `tls_ca=<file>` | `Tls{ca}` | verified against the authorities in that PEM file, and no other |
| `tls_name=<name>` | `Tls{std::nullopt, name}` | the name or address the certificate must be for, where that is not the host |
| `tls_cert=<file>` | `Tls{std::nullopt, std::nullopt, file}` | the server must present exactly the first certificate in that PEM file; no authority is asked, and its name and dates are not looked at |
| `tls=off` | `std::nullopt` | in the clear: the default |

`tls_ca`, `tls_cert` and `tls_name` turn TLS on by themselves, and
`tls=off` beside any of them is an invalid URL, as are `tls_ca` and
`tls_cert` together (a `Tls` with both is refused when it connects). A client that asks for TLS always verifies the
certificate: by an authority, and then also the name it is for, taken
from the certificate's subject alternative names alone (never its common
name, and a wildcard only as a whole first label, `*.example.com`), as
the Rust client does; or, with `tls_cert`, by being exactly that
certificate, whose name is then not looked at. Each certificate in the
`tls_ca` file is trusted only as the issuer of one in the server's
chain, as the Rust client trusts it: the file may hold the root
authority, an intermediate authority alone, or a server certificate that
is its own issuer (self-signed), but the server's own certificate alone,
issued by an authority that is not in the file, is refused, even when
the server sends that authority after it; beside the root authority
above it, it is trusted through that root. A certificate is its own
issuer only if its own key signed it, and, trusted so, it is still
checked as the server's certificate. The chain is then read as the Rust
client reads it, with `tls_ca` and with `tls=on`, below the authority
trusted (and a certificate that is its own issuer included): an
extended key usage, on the server's certificate or on an authority, must
list the server's use itself (one for any use alone, one for Server
Gated Cryptography alone, or one that lists nothing, is refused); each
certificate is of version 3, signed with RSA (PKCS#1 or PSS) and
SHA-256, -384 or -512, with ECDSA and SHA-256 or -384, or with Ed25519,
and has no critical extension but key usage, subject alternative name,
basic and name constraints, CRL distribution points and extended key
usage; every key in the chain is RSA of 2048 to 8192 bits with an odd
public exponent of 3 to 2^33 - 1 (modulus and exponent written as DER
writes them: no needless leading zero, neither negative, nothing after
them), ECDSA on P-256 or P-384 with its point uncompressed, or Ed25519,
and none is one of the eight keys the Rust client distrusts (eMudhra's G3 authorities); the server's
certificate is no authority, and
each between it and the one trusted is one, by its basic constraints,
within its path length, and there are at most six of them; and the names an authority is limited to, the file's
own included, hold below it. A certificate that is its own issuer and
limits names is refused, as OpenSSL does not hold it to its own limits.
With no name for the certificate (no host, the
URL's host `[]`, or an empty `tls_name`), the client throws a `DbError`
of code `Connection`, `TLS cannot be set up: "" is not a name a
certificate can be for`, before it dials. Only the
`CERTIFICATE` blocks of a `tls_ca` or `tls_cert` file are read, so it may
hold the private key too; a file with no certificate throws a `DbError`
of code `Connection`, `TLS cannot be set up: <file> holds no
certificate`. There is no setting that encrypts without verifying,
and no falling back to a connection in the clear. A
server that cannot be verified, or that serves no TLS, throws a
`DbError` of code `Connection` before the password is sent. Only
TLS 1.3 is spoken.

TLS is OpenSSL's, 1.1.1 or later. The CMake option `HOIE_DATABASE_TLS`
is on wherever OpenSSL is found; built without it
(`-DHOIE_DATABASE_TLS=OFF`), the library has no dependency but the
system's, and a connection that asks for TLS is refused with a
`DbError` of code `Connection` that says so, never made in the clear.
`built_with_tls()` tells which build an application has.

## A Unix domain socket

On the server's own machine a client can connect over the socket the
server was started with (`DATABASE_SOCKET`): `?socket=/run/database.sock`
in the URL, or `Config::socket`. The host and port are then not used.
Nothing on a socket is encrypted, so a socket and TLS together are
refused: an invalid URL, or a `DbError` of code `InvalidRequest` from a
`Config`.

## Errors

Everything the server refuses throws `DbError`, a `std::runtime_error`
with `code()` (an `ErrorCode`), `message()`, and for the constraint
errors `constraint()` and `table()`. A value the database has no kind for
is refused before anything is sent: `std::out_of_range` for a number
past its field's width, `std::invalid_argument` for text that is not
UTF-8 and the like. Most such mistakes do not compile at all: a pointer
is not a `Value`, and an expression is not a `bool`.

```cpp
try {
    db.insert(Insert::into("users").set("email", email));
} catch (const DbError& e) {
    if (e.violates("users_email")) {
        // ...
    }
}
```

A request answered `Unavailable` was not carried out, and its
connection is not kept: the database it was opened on was dropped,
restored over or moved to another server. The next request opens a new
connection to the same host, which in a cluster is the router and
finds the database where it now is (`docs/OPERATIONS.md`, "A
cluster").

## Administration

`db.admin()` has `create_database`, `drop_database`, `set_password`,
`list_databases`, `checkpoint`, `check`, `stats`, `dump(out)` (to a
`std::ostream`) and `restore(source, replace)` (from a `std::istream`);
all but `checkpoint`, `check`, `stats` and a dump of the connection's
own database need the administrator's password
(`Client::connect("database://<admin password>@host")`).

On a server with an archive (`DATABASE_ARCHIVE`, `docs/OPERATIONS.md`),
`base(databases)` writes a base of each to it, `archive(history,
commits)` reports what it holds, with each commit's position when
`commits` is set, and `recover(from, to, target, replace, password)`
makes `target` what `from` held at the `Moment` `to`:
`Moment::end()`, `Moment::time(timestamp)` or
`Moment::position(generation, offset)` as `archive` lists it.

`hold(name)` holds a database for a move: it takes no write while the
returned `Held` lasts, and reads go on; `Held::drop_database()` drops it
on the connection that holds it, and `release()` or its destruction lets
it go. `move_database(source, destination, name)` moves a database from
one server's administrator client to another's with everything it
holds, its roles included, and returns the bytes it copied; the
database takes no write from when the move begins. A move that fails,
or is cut off, before the destination has been sent the end of the
restore leaves it where it was, taking writes again, and nothing at the
destination. After that, a connection lost to the source as it is asked
to drop the database, or to the destination once it has been sent that
end, leaves it not known whether that server did: the error says so and
what to look at, and nothing is removed. A move cut off then (its
process or the source killed) may leave the database on both; the
source's then takes writes again and is the one to keep. On a server of a cluster
(`docs/OPERATIONS.md`, "A cluster"), `attach(name, force)` asks it to
have the database and `detach(name)` to let it go to the cluster's
archive. `hold`, and so `move_database`, need a server built with its
`cluster` feature.

A sharded database (`docs/CLIENT.md`, "A sharded database") is made on
a server of a cluster, with the number of its shards, a power of two
from 1 to 1024. A client connects to it by its name as to any other
database, and makes each table with how it is split between the shards:

```cpp
admin.admin().create_sharded_database("shop", "secret", 16);   // or create_sharded_database_if_not_exists
Client db = Client::connect("database://shop:secret@router:5454");
db.create_sharded_table(orders, {"customer"});   // split by the first column of its primary key, or the first several
db.create_reference_table(items);                // copied whole into every shard
```

Both are methods of `Client`. `create_table` is refused on a sharded
database (`InvalidRequest`), and the other changes to tables are the
same calls; `docs/CLIENT.md` says what else differs there. A shard key
that is empty, or is not the first columns of the table's primary key,
throws a `DbError` of code `InvalidRequest` before anything is sent.
`ErrorCode::WrongShard` is what a shard answers when it is sent a row
that is another shard's, as when the shards changed since the client
read its map: the client then reads the map again and sends the
statement to the database itself, that once, so only a client
connected to a shard by the shard's own name (`shop--0`) is told so.

`admin.admin().shard_database(name, shards, tables)` makes a database
sharded where it is, of at least `shards` shards, with nothing copied
and writes refused only for moments. Of one that is not sharded,
`tables` names each of its tables with the columns it is split by, the
first of its primary key, or none for a reference table; of one that is
sharded already, `tables` is empty, and its shards are split until there
are `shards`:

```cpp
admin.admin().shard_database("shop", 4, {{"accounts", {"id"}}, {"items", {}}});
```

## Roles

A role of a database has a password of its own and rights on tables:
read, insert, update, delete, schema. A client connects as one by naming
it, with the role's password where the database's would be:

```cpp
Client db = Client::connect("database://shop:<role password>@database:5454?role=reader");
// or, with a Config: config.role = "reader";
```

A wrong password, the database's own password with a role named, and a
role that is not there are all refused at `connect` with
`ErrorCode::AccessDenied`. A statement that needs a right the role lacks
throws `DbError` with the same code, and a message that names the role
and the table: `role "reader" may not read table "orders"`. A revoke
binds the next statement of a client that is already connected.

Roles are made and granted on a client of the database's own password,
with `db.roles()`:

```cpp
db.roles().create("reader", "<role password>");
db.roles().grant("reader", Rights::READ, "orders");
db.roles().grant_everywhere("reader", Rights::READ | Rights::INSERT);   // every table, later ones too
db.roles().revoke("reader", Rights::INSERT, "orders");
std::vector<RoleRights> rights = db.roles().list();   // role, table (none: every table), rights
db.roles().drop("reader");
```

`Rights` are `READ`, `INSERT`, `UPDATE`, `DELETE` and `SCHEMA`, with
`WRITE` for the middle three and `ALL`, combined with `|`;
`Rights::parse("read, insert")` reads them from their names. A right a
role holds on every table is taken with `revoke_everywhere`: `revoke`
on one table refuses it with `InvalidRequest`, having changed nothing.
`create_if_not_exists`, `drop_if_exists` and `set_password` are there
too.

## In the application's process

The package in `bindings/cpp` holds the database in the application's
own process and gives this client of it. It does so with
`Client::connect(config, connector)`: the connector opens a `Transport`
for each of the client's connections, which answers the frames the
client writes as a server would, and the address in `config` is not
used.

### From C

There is no client in C. A C program has the library of `bindings/c`
(`hoie_database.h`), which holds the database in its process and
answers frames of the wire protocol: the program writes each request's
bytes as `docs/PROTOCOL.md` has them and reads the answer's, with no
builders, values or errors made for it. `bindings/c/README.md` describes
it. A C program that wants this client's vocabulary has it through a
C++ file of its own that exposes what it needs with `extern "C"`
functions.

## Tests

```sh
cargo build -p hoie-database --features tls,cluster   # the integration tests start target/debug/database, and ask TLS and a cluster of it
cmake -S clients/cpp -B clients/cpp/build -DHOIE_DATABASE_WERROR=ON
cmake --build clients/cpp/build
ctest --test-dir clients/cpp/build --output-on-failure
```

The tests are programs of their own, with a small runner in
`tests/check.hpp` and no framework; each is one CTest test, and one that
has no server to run against is reported as skipped.

- `tests/vectors.cpp`: every message of `protocol/fixtures/vectors.json`
  (the golden vectors, kept by the Rust crate's own tests) encodes to the
  same bytes here, and every response in it decodes to what it
  describes. The file is read by a small JSON parser of the tests'
  own, `tests/json.hpp`.
- `tests/builders.cpp`: the builders say what the Rust builders say.
  Among them the summary index of `tests/summary.hpp`, which is the
  golden vector `request.ddl.create_index.summary`: `integration.cpp`
  makes it on a server, describes it back as sent, and reads its totals
  after inserts, updates and deletes. The requests of a sharded
  database, which have no golden vector, come out as `docs/PROTOCOL.md`
  writes them byte by byte, from the codec and from the client's
  methods, and a shard key that is not the first columns of the primary
  key is refused before a connection is opened.
- `tests/values.cpp`: values, URLs and rows, without a server.
- `tests/shards.cpp`: the hash of a shard key and the shard map as
  `docs/PROTOCOL.md` gives them, which shard each kind of statement is
  for, and, against a sharded database played as a `Transport`, that a
  statement for one shard is sent on a connection to that shard, and
  that one refused with `WrongShard` is sent to the database itself
  once the map is read again.
- `tests/transport.cpp`: what a connection sends, seen by a server played
  by the test over a Unix domain socket: when a prepared statement goes
  with its text and when by its number, and that a transaction's
  beginning goes with its first statement that is sent, and not
  otherwise; and that the same server played as a `Transport`, as the
  database held in a process is, is handed every statement whole. Played
  as a sharded database that refuses a transaction on two shards its run
  as the only writer, it shows `transaction` running beside the others
  again, 24 runs in all.
- `tests/integration.cpp`: every kind of request against a real server,
  in the clear, under TLS with the certificates of
  `protocol/fixtures/tls` and over a Unix domain socket; connecting as a
  role; the archive, holds, moves, two servers of a cluster, and a
  sharded database on a cluster of one server, whose statements for one
  shard go straight to it.
  Skipped if no server binary is found; `DATABASE_BIN` names
  one, and a test fails if it names one that is not there. The tests of
  holds, moves, clusters and the sharded database are skipped when the
  binary was built without `cluster`, and fail then with
  `DATABASE_TEST_CLUSTER` set, as CI sets it. With
  `DATABASE_TEST_EMBEDDED=1` the same tests run against a directory held
  in the test's process by `bindings/cpp`, but for those about what only
  a server has; CTest runs it so as `integration_embedded` when the
  tests were built with the embedded package. That is when the C
  library has been built
  (`cargo build --release -p hoie-database-c --manifest-path bindings/Cargo.toml`)
  or `HOIE_DATABASE_EMBEDDED_LIBRARY` names it, or when
  `-DHOIE_DATABASE_TEST_WITH_EMBEDDED=ON` asks for it.

`-DHOIE_DATABASE_SANITIZE=ON` builds the library and the tests with
AddressSanitizer and UndefinedBehaviorSanitizer.
