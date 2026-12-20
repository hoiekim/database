# Hoie.Database

A small database with a typed client and no SQL, held in the
application's own process, where an application would otherwise embed
SQLite. The client is the one of `Hoie.Database.Client`, which connects
to the database's server; here it is given a data directory the
application holds itself, and nothing else changes: the same statements,
transactions and answers, and a commit on disk before it is answered.
.NET 8 or later.

```sh
dotnet add package Hoie.Database
```

```cs
using Hoie.Database;
using Hoie.Database.Client;

await using Embedded here = await Embedded.OpenAsync("./data");  // the directory a server would be given
Client db = await here.DatabaseAsync("shop");                     // a Client of Hoie.Database.Client; the database is created if it is not there

await db.CreateTableIfNotExistsAsync(
    new TableDef("items").Column(new ColumnDef("id", ColumnType.Int)).Column(new ColumnDef("name", ColumnType.Text)).PrimaryKey(["id"]));
await db.InsertAsync(Insert.Into("items").Set("id", 1).Set("name", "nut"));
Rows items = await db.QueryAsync(Query.Table("items").Whole());
```

The package adds `Embedded`, `Settings` and `DirectorySettings` to what `Hoie.Database.Client`
has. The client's README and `docs/CLIENT.md` in the repository describe
the vocabulary; this package changes only where the client's requests
go. Code inside a namespace that begins `Hoie.Database` reads `Client`
as the client's namespace, and names the type with
`using DbClient = Hoie.Database.Client.Client;`.

## The directory

- `Embedded.OpenAsync(path)` opens the databases in the directory,
  creating it if it is not there and recovering each database as a
  server does when it starts. `Embedded.OpenAsync(path, new
  DirectorySettings { CacheMb = 64 })` opens it with a server's settings
  (`docs/OPERATIONS.md`), each its default where it is left null:
  `CacheMb` (32), `Sync` (true), `LockWait` (30 seconds; a write that is
  not in a transaction), `SlowStatement` (none; statements this slow are
  written to standard error with what they read), `Plan` (true),
  `Archive` (none; a directory to keep the log in, for restoring to a
  moment), `ArchiveEvery` (60 seconds) and `ArchiveKeep` (7 days, at most
  `DirectorySettings.LongestArchiveKeep`; zero for ever). A setting that
  cannot be is an `ArgumentException`, and nothing is opened.
- `here.DatabaseAsync(name, settings)` is a client of the database
  `name`, which is created if there is none. `settings` may set
  `PoolSize`, `StatementTimeout`, `LockWait` and `OptimisticRuns`, as in
  a `Config` (`OptimisticRuns = 0`: a transaction holds the write lock
  from its first statement). The
  client is of the database as it is now: if the database is dropped,
  or restored over, the client is told so with `Unavailable`; ask again.
- `here.AdminAsync()` is a client on no database, for creating, dropping
  and listing databases and restoring.
- A client's `SerialAsync(work)` here begins a serial transaction: an
  exclusive one that does not first wait for the commits before it to
  reach the disk, and whose outcome is given only once they and its own
  have (`docs/CLIENT.md`). Over a server it is `ExclusiveAsync`.
- `here.CloseAsync()`, which disposing calls, writes a checkpoint of
  every database and closes the clients made from it. Not calling it
  loses nothing: what was committed is in the log, and the next opening
  replays it, as after a crash.

The library's calls block, so each is made on the thread pool
(`Task.Run`), never on the thread that awaits it.

## What differs from a server

- **One process has a directory at a time.** While this one holds it,
  another process, or a server, cannot open it, and `OpenAsync` throws
  an `IOException` that says it is in use. A server may serve the
  directory afterwards, and it may be held again after that.
- **Whoever holds the directory is its administrator.** There are no
  passwords to give and no roles to connect as. A database created here
  has no password; a server started on the directory later serves it to
  the administrator alone until it is given one.
- **A dump is taken from a server** (`database dump`), not through
  `Admin.DumpAsync`, which is refused.
- **A transaction left open is never timed out.** It is the
  application's own to end.

Each of the client's connections is a connection of the directory in
place of a socket: the client writes the frames it would write to a
server, and the native library answers them as the server would, in
this process, on threads of its own. What it spares an application is a
server to run. The Rust crate `hoie-database` spares a request the
encoding and the other thread as well: a query on its own is answered
on the thread that asked.

## Platforms

The native library is the one of `bindings/c` (`hoie_database_embedded`).
The package carries it under `runtimes/<rid>/native/` for Linux (x64
and ARM64, as `libhoie_database_embedded.so`) and for macOS (x64 and
ARM64, as `libhoie_database_embedded.dylib`), and .NET loads the one for
the machine it runs on. Elsewhere, Windows included, or to use a library
of one's own, the environment variable `HOIE_DATABASE_LIBRARY` names the
file to load; when it names a file that is not there, the first use of
the package throws a `DllNotFoundException` that says so.

## Building and testing

The package is C# in `src/Hoie.Database`, around the native library of
`../c` (with `../frames`, which the other bindings share).

```sh
cd bindings
cargo build -r -p hoie-database-c   # target/release/libhoie_database_embedded.so, copied beside what is built here
cd csharp
dotnet test        # tests/: what a directory held in this process does that a server does not
cd ../../clients/csharp && DATABASE_TEST_EMBEDDED=1 dotnet test   # the client's own suite, against a directory held in its process
```

`dotnet pack` packs whatever is under `src/Hoie.Database/runtimes/`; the
library built for this machine is not packed by itself.
