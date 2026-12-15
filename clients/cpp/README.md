# The C++ client

A synchronous client for the database server, in C++17 on POSIX sockets
alone, with OpenSSL for TLS where it is found. Built with CMake 3.16 or
later.

```cmake
# An application's CMakeLists.txt: from the release's tag,
include(FetchContent)
FetchContent_Declare(hoie_database_client
    URL https://github.com/hoiekim/database/archive/refs/tags/cpp-v0.1.7.tar.gz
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
are said here. The bytes on the wire are `docs/PROTOCOL.md`. The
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
- **It greets the server with protocol version 10** (`codec::PROTOCOL_VERSION`),
  so it needs a server that speaks it: one released with summary indexes
  (`docs/CLIENT.md`, "Summary indexes") or since. An older server refuses the
  greeting with `ProtocolMismatch`, which the connection throws; the
  client does not fall back to an older version. Upgrade the server
  first: a server answers every older client as before.
- It sends none of the requests versions 3 to 9 added: no prepared
  statements or `param(n)`, no transaction that begins with its first
  statement in one request, no batches, no `explain`, none of the
  requests about roles, no `whole()` access (version 7), and none of
  the admin requests `base`, `archive`, `recover`, `hold`, `attach` and
  `detach` (versions 8 and 9). Held in the application's
  process, it has no `serial(work)` transaction (`docs/CLIENT.md`), which
  the Rust client takes from the process and not from a request. It does set and read a column's
  `keep_start(bytes)` (`docs/CLIENT.md`, "Tables"), and makes and
  describes summary indexes (below).
- **Calls block.** A `Client` may be shared between threads, and copied:
  the copies share one pool of connections (8 by default, `?pool=n` in
  the URL), whose idle connections are closed when the last copy is
  gone. A transaction is used by one thread at a time.
- **Times are `std::chrono`:** a `Config`'s timeouts are milliseconds;
  in a URL they are seconds, as in every client (`?statement_timeout=2.5`).
- **A transaction is rolled back when it is destroyed open**, so one
  that an exception leaves is undone. `db.transaction(work)` is the one
  that runs `work` again after a conflict, as in the Rust client: twice
  beside other writers, then as the database's only writer. A lock is
  held by its guard.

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
| `tls=off` | `std::nullopt` | in the clear: the default |

`tls_ca` and `tls_name` turn TLS on by themselves, and `tls=off` beside
either is an invalid URL. A client that asks for TLS always verifies the
certificate and the name it is for: there is no setting that encrypts
without verifying, and no falling back to a connection in the clear. A
server that cannot be verified, or that serves no TLS, throws a
`DbError` of code `Connection` before the password is sent. Only
TLS 1.3 is spoken. The Rust client's `tls_cert`, which takes one exact
certificate for the server's, is not here.

TLS is OpenSSL's, 1.1.1 or later. The CMake option `HOIE_DATABASE_TLS`
is on wherever OpenSSL is found; built without it
(`-DHOIE_DATABASE_TLS=OFF`), the library has no dependency but the
system's, and a connection that asks for TLS is refused with a
`DbError` of code `Connection` that says so, never made in the clear.
`built_with_tls()` tells which build an application has.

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

This client cannot make a role or grant it anything: it does not send
those requests. Roles are made and
granted with the Rust client or on the server's command line (`database
role create|grant|revoke|drop ...`).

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
cargo build -p hoie-database --features tls   # the integration tests start target/debug/database, and ask TLS of it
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
  after inserts, updates and deletes.
- `tests/values.cpp`: values, URLs and rows, without a server.
- `tests/integration.cpp`: every kind of request against a real server,
  in the clear and under TLS with the certificates of
  `protocol/fixtures/tls`, and connecting as a role (the roles
  themselves are made with the server binary's `database role`
  commands). Skipped if no server binary is found; `DATABASE_BIN` names
  one, and a test fails if it names one that is not there. With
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
