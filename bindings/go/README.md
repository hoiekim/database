# github.com/hoiekim/database/bindings/go

A small database with a typed client and no SQL, held in the
application's own process, where an application would otherwise embed
SQLite. The client is the one of `github.com/hoiekim/database/clients/go`,
which connects to the database's server; here it is given a data
directory the application holds itself, and nothing else changes: the
same statements, transactions and answers, and a commit on disk before
it is answered. Go 1.22 or later, with cgo.

```go
import (
	embedded "github.com/hoiekim/database/bindings/go"
	database "github.com/hoiekim/database/clients/go"
)

here, err := embedded.Open("./data") // the directory a server would be given
if err != nil {
	return err
}
defer here.Close()
db, err := here.Database(ctx, "shop") // a *database.Client; the database is created if it is not there
if err != nil {
	return err
}
err = db.CreateTableIfNotExists(ctx, database.NewTable("items").
	Column(database.NewColumn("id", database.TypeInt)).
	Column(database.NewColumn("name", database.TypeText)).
	PrimaryKey("id"))
_, err = db.Insert(ctx, database.InsertInto("items").Set("id", 1).Set("name", "nut"))
items, err := db.Query(ctx, database.QueryTable("items").Whole())
```

The client's README and `docs/CLIENT.md` in the repository describe the
vocabulary; this module changes only where the client's requests go.

## The directory

- `embedded.Open(path, options...)` opens the databases in the
  directory, creating it if it is not there and recovering each database
  as a server does when it starts. The options are a server's settings
  (`docs/OPERATIONS.md`), each its default where it is not given:
  `embedded.CacheMB(n)` (32), `embedded.Sync(b)` (true),
  `embedded.WriteLockWait(d)` (30 seconds; a write that is not in a
  transaction), `embedded.SlowStatement(d)` (none; statements this slow
  are written to standard error with what they read), `embedded.Plan(b)`
  (true), `embedded.Archive(dir)` (none; a directory to keep the log in,
  for restoring to a moment), `embedded.ArchiveEvery(d)` (60 seconds) and
  `embedded.ArchiveKeep(d)` (7 days, at most 36500; 0 for ever). One that
  cannot be is a `*database.DbError` of `CodeInvalidRequest`, and nothing
  is opened.
- `here.Database(ctx, name, settings...)` is a client of the database
  `name`, which is created if there is none; the settings are
  `embedded.PoolSize(n)`, `embedded.StatementTimeout(d)`,
  `embedded.LockWait(d)` and `embedded.OptimisticRuns(n)` (2; with 0
  every transaction takes the write lock from its start), a `Config`'s.
  The client is of the database as it is now: if the database is
  dropped, or restored over, the client is told so with
  `CodeUnavailable`; ask again. Each call makes a client of its own,
  kept until `Close`: ask once for each database, and share the client,
  which is safe to share between goroutines. A prepared statement is
  handed to the database whole each time it runs: a database held here
  keeps none.
- `here.Admin(ctx)` is a client on no database, for creating, dropping
  and listing databases and restoring.
- A client's `Serial(ctx, work)` here begins a serial transaction: an
  exclusive one that does not first wait for the commits before it to
  reach the disk, and whose outcome is given only once they and its own
  have (`docs/CLIENT.md`). Over a server it is `Exclusive`.
- `here.Close()` writes a checkpoint of every database and ends the
  clients made from it: their requests are answered with
  `CodeUnavailable` from then on. Not calling it loses nothing: what was
  committed is in the log, and the next opening replays it, as after a
  crash.

## What differs from a server

- **One process has a directory at a time.** While this one holds it,
  another process, or a server, cannot open it, and `Open` returns an
  error that says it is in use. A server may serve the directory
  afterwards, and it may be held again after that.
- **Whoever holds the directory is its administrator.** There are no
  passwords to give and no roles to connect as. A database created here
  has no password; a server started on the directory later serves it to
  the administrator alone until it is given one.
- **A dump is taken from a server** (`database dump`), not through
  `Admin().Dump`, which is refused.
- **A transaction left open is never timed out.** It is the
  application's own to end.

Each of the client's connections is a connection of the directory in
place of a socket: the client writes the frames it would write to a
server, and the library answers them as the server would, in this
process, on threads of its own. A call waits on a goroutine of its own,
so a caller whose context is done is not kept waiting: its connection is
closed, as a socket is, and the request goes on to its end. What it
spares an application is a server to run. The Rust crate `hoie-database`
spares a request the encoding and the other thread as well: a query on
its own is answered on the thread that asked.

## Building

The library is Rust, the crate `hoie-database-c` in `../c`, with the C
header `../c/include/hoie_database.h`. This module links its static
library, `libhoie_database_embedded.a`, into the program, so the program
needs nothing beside it when it runs. cgo finds the library and the
header where `CGO_LDFLAGS` and `CGO_CFLAGS` say: `-L` a directory that
holds the static library alone (beside a `.so` or `.dylib`, the linker
would take that one instead), and `-I` the header's.

Each release has them built, for Linux (x86-64 and arm64, glibc 2.28 or
later) and macOS (arm64 and x86-64): the GitHub release
`embedded-c-v<version>` of the repository holds
`hoie-database-embedded-<version>-<platform>.tar.gz`, for the platforms
`linux-x64-gnu`, `linux-arm64-gnu`, `darwin-arm64` and `darwin-x64`:

```sh
go get github.com/hoiekim/database/bindings/go
curl -fsSL https://github.com/hoiekim/database/releases/download/embedded-c-v0.2.0/hoie-database-embedded-0.2.0-linux-x64-gnu.tar.gz | tar -xz
export CGO_CFLAGS=-I$PWD/hoie-database-embedded-0.2.0-linux-x64-gnu/include
export CGO_LDFLAGS=-L$PWD/hoie-database-embedded-0.2.0-linux-x64-gnu/lib
go build
```

In the repository, the header is found beside the module, and the
library is built on the machine and for the system the program is built
for, then copied into a directory of its own:

```sh
cd bindings
cargo build --release -p hoie-database-c
mkdir -p target/static && cp target/release/libhoie_database_embedded.a target/static/
export CGO_LDFLAGS=-L$PWD/target/static
```

## Testing

With the library built and `CGO_LDFLAGS` set as above:

```sh
cd bindings/go
go vet ./... && go test ./...
```

- `TestTheClientsIntegrationSuite` runs the client's own integration
  tests, from the package `databasetest` of `clients/go`, against a
  directory held in the test's process, but for those about what only a
  server has, which are skipped. It needs no server.
- The other tests are what a directory held in this process does that a
  server does not. The ones about another process run the test binary
  again as that process.
