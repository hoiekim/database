# HoieDatabase for Swift

A small database with a typed client and no SQL, held in the
application's own process, where an application would otherwise embed
SQLite. The client is the one of `HoieDatabaseClient`
(`clients/swift`), which connects to the database's server; here it is
given a data directory the application holds itself, and nothing else
changes: the same statements, transactions and answers, and a commit on
disk before it is answered. Swift 5.9 or later, on Linux and macOS. On
Linux, building it needs OpenSSL's headers (the package `libssl-dev`, or
`openssl-devel`), with which `HoieDatabaseClient` makes TLS, though a
directory held here is reached by none; on macOS nothing is needed.

```swift
// Package.swift
dependencies: [
    .package(url: "https://github.com/hoiekim/database", from: "0.1.9"),
],
targets: [
    .target(name: "App", dependencies: [
        .product(name: "HoieDatabase", package: "database"),
    ]),
]
```

Each release of the repository is tagged with its bare version, as
SwiftPM looks for.

```swift
import HoieDatabase

let here = try Embedded.open("./data")      // the directory a server would be given
defer { try? here.close() }
let db = try here.database("shop")          // a Client of HoieDatabaseClient; the database is created if it is not there
try db.createTableIfNotExists(
    TableDef("items").column(ColumnDef("id", .int)).column(ColumnDef("name", .text)).primaryKey(["id"])
)
_ = try db.insert(Insert.into("items").set("id", 1).set("name", "nut"))
let items = try db.query(Query.table("items").whole())
```

`HoieDatabase` exports everything `HoieDatabaseClient` does, and
`Embedded`. The client's README and `docs/CLIENT.md` in the repository
describe the vocabulary; this package changes only where the client's
requests go.

## The library

The database itself is the C library of `bindings/c`,
`libhoie_database_embedded`, which is Rust and built with Cargo; this
package links it, and the linker must be told where it is. On Linux,
OpenSSL's headers must be there as well (`sudo apt-get install
libssl-dev`, or `sudo dnf install openssl-devel`):

```sh
cargo build --release --manifest-path bindings/Cargo.toml -p hoie-database-c
swift build -Xlinker -L/path/to/database/bindings/target/release
```

`LIBRARY_PATH` naming that directory does the same as `-Xlinker -L`. The
directory holds the library twice: as `libhoie_database_embedded.a`,
linked into the program, and as `.so` (`.dylib` on macOS), which the
linker prefers and which must then be found again when the program
runs, through `LD_LIBRARY_PATH` (`DYLD_LIBRARY_PATH`) or an rpath
(`-Xlinker -rpath -Xlinker <directory>`). To link the static one, give
the linker a directory that holds only the `.a`.

Each release has the library built, for Linux (x86-64 and arm64, glibc
2.28 or later) and macOS (arm64 and x86-64): the GitHub release
`embedded-c-v<version>` of the repository holds
`hoie-database-embedded-<version>-<platform>.tar.gz`, whose `lib`
directory holds the static library alone:

```sh
curl -fsSL https://github.com/hoiekim/database/releases/download/embedded-c-v0.1.9/hoie-database-embedded-0.1.9-linux-x64-gnu.tar.gz | tar -xz
swift build -Xlinker -L$PWD/hoie-database-embedded-0.1.9-linux-x64-gnu/lib
```

The platforms are `linux-x64-gnu`, `linux-arm64-gnu`, `darwin-arm64` and
`darwin-x64`.

## The directory

- `Embedded.open(path)` opens the databases in the directory, creating
  it if it is not there and recovering each database as a server does
  when it starts. `Embedded.open(path, cacheMB:, sync:, lockWait:,
  slowStatement:, plan:, archive:, archiveEvery:, archiveKeep:)` opens it
  with a server's settings (`docs/OPERATIONS.md`), each its default where
  it is nil: a 32 MB page cache, every commit synced, 30 seconds' wait
  for the write lock (a write that is not in a transaction), no
  statement logged as slow (one this slow is written to standard error
  with what it read), queries planned, and no archive (a directory to
  keep the log in, for restoring to a moment), copied to within 60
  seconds and kept 7 days (at most `Embedded.longestArchiveKeep`; zero
  for ever). Times are in seconds. A setting that cannot be is a
  `DbError` with the code `.invalidRequest`, and nothing is opened.
- `here.database(name, poolSize:, statementTimeout:, lockWait:,
  optimisticRuns:)` is a client of the database `name`, which is created
  if there is none; the settings are a `Config`'s, each optional and its
  `Config` default where it is nil. The client is of the
  database as it is now: if the database is dropped, or restored over,
  the client is told so with `.unavailable`; ask again.
- `here.admin()` is a client on no database, for creating, dropping and
  listing databases and restoring.
- A prepared statement is sent with each run here: the directory keeps
  none for a connection, unlike a server, so the client holds none back.
- A client's `serial(work)` here begins a serial transaction: an
  exclusive one that does not first wait for the commits before it to
  reach the disk, and whose outcome is given only once they and its own
  have (`docs/CLIENT.md`). Over a server it is `exclusive`.
- `here.close()` writes a checkpoint of every database and closes the
  clients made from it. Not calling it loses nothing: what was committed
  is in the log, and the next opening replays it, as after a crash. The
  files are let go of once every client made from the directory is gone
  as well.

## What differs from a server

- **One process has a directory at a time.** While this one holds it,
  another process, or a server, cannot open it, and `open` throws a
  `DbError` of code `.io` that says the directory is in use. A server
  may serve the directory afterwards, and it may be held again after
  that.
- **Whoever holds the directory is its administrator.** There are no
  passwords to give and no roles to connect as. A database created here
  has no password; a server started on the directory later serves it to
  the administrator alone until it is given one.
- **A dump is taken from a server** (`database dump`), not through
  `admin.dump`, which is refused.
- **A transaction left open is never timed out.** It is the
  application's own to end.

Each of the client's connections is a connection of the directory in
place of a socket: the client writes the frames it would write to a
server, and the library answers them as the server would, in this
process, on threads of its own, while the thread that asked waits. What
it spares an application is a server to run. The Rust crate
`hoie-database` spares a request the encoding and the other thread as
well: a query on its own is answered on the thread that asked.

## Tests

From the repository's root, where `Package.swift` is, with OpenSSL's
headers there on Linux as above:

```sh
cargo build --release --manifest-path bindings/Cargo.toml -p hoie-database-c
DATABASE_TEST_EMBEDDED=1 swift test --scratch-path .build/embedded \
    -Xlinker -L$PWD/bindings/target/release -Xlinker -rpath -Xlinker $PWD/bindings/target/release
```

That runs two suites. `bindings/swift/Tests/HoieDatabaseTests` is what a
directory held in this process does that a server does not; for what
another process does to the directory it runs `HoieDatabaseElsewhere`,
a program of this package built beside the tests. The other is the
client's own suite, against a directory held in its process.

The manifest makes both depend on the library only when
`DATABASE_TEST_EMBEDDED` is set as the package is built, so that the
client and its tests build without it; a build with the variable is
best kept in a directory of its own (`--scratch-path`), as SwiftPM does
not rebuild when the variable changes.
