# @hoie/database

A small database with a typed client and no SQL, held in the
application's own process, where an application would otherwise embed
SQLite. The client is the one of `@hoie/database-client`, which connects to the
database's server; here it is given a data directory the application
holds itself, and nothing else changes: the same statements,
transactions and answers, and a commit on disk before it is answered.
Node 20 or later; an ES module.

```sh
npm install @hoie/database
```

```ts
import { open, ColumnDef, Insert, Query, TableDef, Type } from "@hoie/database";

const here = await open("./data");          // the directory a server would be given
const db = await here.database("shop");     // a `Client` of @hoie/database-client; the database is created if it is not there

await db.createTableIfNotExists(
  new TableDef("items").column(new ColumnDef("id", Type.Int)).column(new ColumnDef("name", Type.Text)).primaryKey(["id"]),
);
await db.insert(Insert.into("items").set("id", 1).set("name", "nut"));
const items = await db.query(Query.table("items").whole());

await here.close();
```

The package exports everything `@hoie/database-client` does, and `open`. The
client's README and `docs/CLIENT.md` in the repository describe the
vocabulary; this package changes only where the client's requests go.

## The directory

- `open(path, settings?)` opens the databases in the directory, creating
  it if it is not there and recovering each database as a server does
  when it starts. `settings` are a server's (`docs/OPERATIONS.md`),
  each its default where it is left out: `cacheMb` (32), `sync` (`true`),
  `lockWait` (30 seconds; a write that is not in a transaction),
  `slowStatement` (none; statements this slow are written to standard
  error with what they read), `plan` (`true`), `archive` (none; a
  directory to keep the log in, for restoring to a moment),
  `archiveEvery` (60 seconds) and `archiveKeep` (7 days, at most 36500;
  0 for ever). Times are in seconds. A setting that cannot be is a
  `DbError` of `InvalidRequest`, and nothing is opened.
- `here.database(name, settings?)` is a client of the database `name`,
  which is created if there is none. `settings` may set `poolSize`,
  `statementTimeout`, `lockWait` and `optimisticRuns`, as in a `Config`. The client is of
  the database as it is now: if the database is dropped, or restored
  over, the client is told so with `Unavailable`; ask again.
- `here.admin()` is a client on no database, for creating, dropping and
  listing databases and restoring.
- A client's `serial(work)` here begins a serial transaction: an
  exclusive one that does not first wait for the commits before it to
  reach the disk, and whose outcome is given only once they and its own
  have (`docs/CLIENT.md`). Over a server it is `exclusive`.
- `here.close()` writes a checkpoint of every database and closes the
  clients made from it. Not calling it loses nothing: what was committed
  is in the log, and the next opening replays it, as after a crash.

## What differs from a server

- **One process has a directory at a time.** While this one holds it,
  another process, or a server, cannot open it, and `open` rejects. A
  server may serve the directory afterwards, and it may be held again
  after that.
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
server, and the native module answers them as the server would, in this
process, on threads of its own. What it spares an application is a
server to run. The Rust crate `hoie-database` spares a request the encoding and
the other thread as well: a query on its own is answered on the thread
that asked.

## Platforms

The native module comes prebuilt for Linux with the GNU C library and
for macOS, each on x86-64 and on ARM64, in a package of its own
(`@hoie/database-linux-x64-gnu`, `@hoie/database-linux-arm64-gnu`, `@hoie/database-darwin-x64`,
`@hoie/database-darwin-arm64`) that npm installs for the machine it runs on.

## Building and testing

The module is Rust, in `src/` (with `../frames`, which the Python
module shares); `lib/` is the TypeScript around it.

```sh
cd clients/typescript && npm ci && npm run build   # the client this package depends on
cd ../../bindings/node
npm ci
npm run native     # builds the module for this machine into this directory, where it is looked for first
npm test           # test/: what a directory held in this process does that a server does not
cd ../../clients/typescript && DATABASE_TEST_EMBEDDED=1 npm test   # the client's own suite, against a directory held in its process
```
