# The database in a C++ application's process

A small database with a typed client and no SQL, held in the
application's own process, where an application would otherwise embed
SQLite. The client is the one of `clients/cpp`, which connects to the
database's server; here it is given a data directory the application
holds itself, and nothing else changes: the same statements,
transactions and answers, and a commit on disk before it is answered.
C++17, built with CMake.

```cpp
#include <hoie/database/embedded.hpp>
using namespace hoie::database;

Embedded here = Embedded::open("./data");   // the directory a server would be given
Client db = here.database("shop");          // a Client of clients/cpp; the database is created if it is not there
db.create_table_if_not_exists(
    TableDef("items").column(ColumnDef("id", Type::Int)).column(ColumnDef("name", Type::Text)).primary_key({"id"}));
db.insert(Insert::into("items").set("id", 1).set("name", "nut"));
Rows items = db.query(Query::table("items").whole());
here.close();
```

`embedded.hpp` takes in the client's `client.hpp`. The client's README
and `docs/CLIENT.md` describe the vocabulary; this package changes only
where the client's requests go.

## The directory

- `Embedded::open(path)` opens the databases in the directory, creating
  it if it is not there and recovering each database as a server does
  when it starts. A directory that cannot be opened is a `DbError` of
  code `Io`, whose message says why. `Embedded::open(path, settings)`
  opens it with a server's settings (`docs/OPERATIONS.md`), each its
  default where `Embedded::DirectorySettings` leaves it out: `cache_mb`
  (32), `sync` (true), `lock_wait` (30 seconds; a write that is not in a
  transaction), `slow_statement` (none; statements this slow are written
  to standard error with what they read), `plan` (true), `archive`
  (none; a directory to keep the log in, for restoring to a moment),
  `archive_every` (60 seconds) and `archive_keep` (7 days, at most
  `longest_archive_keep`; zero for ever). A setting that cannot be is a
  `DbError` of code `InvalidRequest`, and nothing is opened.
- `here.database(name, settings)` is a client of the database `name`,
  which is created if there is none. `Embedded::Settings` holds what of
  a `Config` may be given: `pool_size`, `statement_timeout`,
  `lock_wait` and `optimistic_runs`. The client is of the database as it is now: if the
  database is dropped, or restored over, the client is told so with
  `Unavailable`; ask again.
- `here.admin()` is a client on no database, for creating, dropping and
  listing databases and restoring.
- A client's `serial(work)` here begins a serial transaction: an
  exclusive one that does not first wait for the commits before it to
  reach the disk, and whose outcome is given only once they and its own
  have (`docs/CLIENT.md`). Over a server it is `exclusive`.
- `here.close()` writes a checkpoint of every database and closes the
  clients made from it: their requests fail with `Unavailable` from then
  on. An `Embedded` destroyed without it is closed then, and an error
  of that close is lost. Not closing at all, as when the process is
  killed, loses nothing: what was committed is in the log, and the next
  opening replays it, as after a crash.

An `Embedded` can be moved, not copied. Its clients are `Client`s like
any other: copied, shared between threads and kept as long as they are
wanted; one kept past `close` answers `Unavailable`.

## What differs from a server

- **One process has a directory at a time.** While this one holds it,
  another process, or a server, cannot open it, and `open` throws a
  `DbError` that says it is in use. A server may serve the directory
  afterwards, and it may be held again after that.
- **Whoever holds the directory is its administrator.** There are no
  passwords to give and no roles to connect as. A database created here
  has no password; a server started on the directory later serves it to
  the administrator alone until it is given one.
- **A dump is taken from a server** (`database dump`), not through
  `admin().dump`, which is refused.
- **A transaction left open is never timed out.** It is the
  application's own to end.

Each of the client's connections is a connection of the directory in
place of a socket: the client writes the frames it would write to a
server, and the C library of `bindings/c` answers them as the server
would, in this process, on threads of its own. Unlike a server, it keeps no prepared
statement for a connection: each run of one hands it
the statement whole, in one call. A call blocks its
thread, and other threads run meanwhile. What it spares an application
is a server to run. The Rust crate `hoie-database` spares a request the
encoding and the other thread as well: a query on its own is answered
on the thread that asked.

The library's threads are not copied by `fork()`, so a child process
that is to use the database starts afresh with `exec`, as the tests do.

## Building

The C library is Rust, built with Cargo; this package is built with
CMake beside the client, which it takes from `clients/cpp`:

```sh
cargo build --release -p hoie-database-c --manifest-path bindings/Cargo.toml
```

```cmake
# An application's CMakeLists.txt, from a checkout of the repository:
add_subdirectory(path/to/database/bindings/cpp)
target_link_libraries(app PRIVATE hoie::database_embedded)
```

Or, without a checkout, from a release: the source from its tag,
`cpp-v<version>`, and the C library built, from its GitHub release
`embedded-c-v<version>`, which holds
`hoie-database-embedded-<version>-<platform>.tar.gz` for `linux-x64-gnu`,
`linux-arm64-gnu`, `darwin-arm64` and `darwin-x64`:

```cmake
include(FetchContent)
FetchContent_Declare(hoie_database_c
    URL https://github.com/hoiekim/database/releases/download/embedded-c-v0.2.0/hoie-database-embedded-0.2.0-linux-x64-gnu.tar.gz)
FetchContent_MakeAvailable(hoie_database_c)
set(HOIE_DATABASE_EMBEDDED_LIBRARY ${hoie_database_c_SOURCE_DIR}/lib/libhoie_database_embedded.a CACHE FILEPATH "")
FetchContent_Declare(hoie_database
    URL https://github.com/hoiekim/database/archive/refs/tags/cpp-v0.2.0.tar.gz
    SOURCE_SUBDIR bindings/cpp)
FetchContent_MakeAvailable(hoie_database)
target_link_libraries(app PRIVATE hoie::database_embedded)
```

The C library is found at `HOIE_DATABASE_EMBEDDED_LIBRARY`, by default
`bindings/target/release/libhoie_database_embedded.a`, which the
application then carries inside it, with the system libraries Rust's
standard library needs. The shared library
(`libhoie_database_embedded.so`, or `.dylib` on macOS) may be named
instead, and must then be found when the application runs. The C++
library's target is `hoie_database_embedded_cpp`, a name of its own
beside the C library's file.

## Tests

`tests/embedded.cpp` is what a directory held in this process does that
a server does not: opened and closed by the application, one process at
a time, and a client of it that is the client of `clients/cpp`. What
another process does is done by the test program again, started with
`--elsewhere`. That the client works on the directory, request by
request, is the client's own suite, run with `DATABASE_TEST_EMBEDDED`.

```sh
cargo build --release -p hoie-database-c --manifest-path bindings/Cargo.toml
cmake -S bindings/cpp -B bindings/cpp/build -DHOIE_DATABASE_WERROR=ON
cmake --build bindings/cpp/build
ctest --test-dir bindings/cpp/build --output-on-failure   # tests/: what a directory held in this process does
cmake -S clients/cpp -B clients/cpp/build && cmake --build clients/cpp/build
ctest --test-dir clients/cpp/build -R integration_embedded --output-on-failure   # the client's own suite, against a directory held in its process
```
