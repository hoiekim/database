# @hoie/database-wasm

A small database with a typed client and no SQL, held in the
application's own process, built for WebAssembly. It is the package
`@hoie/database` with one module for every platform Node runs on, in
place of a native module for each: for a platform that package has no
module for, or where a native module cannot be loaded. The client is the
one of `@hoie/database-client`, and nothing else changes: the same
statements, transactions and answers, and a commit on disk before it is
answered. Node 20 or later; an ES module.

```sh
npm install @hoie/database-wasm
```

It is not on npm yet. Until it is, build it from this repository, as
"Building and testing" below says.

```ts
import { open, ColumnDef, Insert, Query, TableDef, Type } from "@hoie/database-wasm";

const here = await open("./data");          // the directory a server would be given
const db = await here.database("shop");     // a `Client` of @hoie/database-client; the database is created if it is not there

await db.createTableIfNotExists(
  new TableDef("items").column(new ColumnDef("id", Type.Int)).column(new ColumnDef("name", Type.Text)).primaryKey(["id"]),
);
await db.insert(Insert.into("items").set("id", 1).set("name", "nut"));
const items = await db.query(Query.table("items"));

await here.close();
```

The package exports what `@hoie/database` does: everything of
`@hoie/database-client`, and `open`, with the same `database`, `admin` and
`close`. That package's README says what they do and what differs from a
server; this one says what differs from that package.

## What differs from `@hoie/database`

- **The directory is held by a file, not a lock.** WebAssembly has no
  locks on files, so this package writes `LOCK.wasm` in the directory,
  naming its process: an opening by this package, in this process, a
  worker of it or another process, is refused while it is there. It is
  removed on `close()`, or when the opening is collected unclosed, and
  one left by a process that has ended is taken over. A server or
  `@hoie/database` does not look for it, nor this package for their
  lock: keep to one of them on a directory, or the two would spoil it.
- **A restore is refused.** The server reads a restore on a thread of
  its own, and the module has none: restore with `database restore` from
  a server on the directory, or with `@hoie/database`.
- **It runs on the application's thread.** The module has no threads:
  a request is answered while the client waits for it, and the event
  loop waits too. A request that waits, for a named lock or for its
  turn to write, does not hold it: it is taken up again after the
  requests that follow and every few milliseconds, until it is answered.
  The checkpoints and merges a native module makes on threads of its own
  are made between requests.
- **It is slower.** A request is answered by WebAssembly, under Node's
  WASI, which Node still calls experimental and says so once when it is
  first used.
- **Node only.** The module reads and writes the directory through
  WASI, which Node has (`node:wasi`) and browsers do not. Another host of
  WASI can load `hoie-database.wasm` itself: `src/lib.rs` documents the
  functions it exports.

## Building and testing

The module is Rust, in `src/` (with `../frames`, which the native
modules share), built for Rust's `wasm32-wasip1` target; `lib/` is the
TypeScript around it.

```sh
rustup target add wasm32-wasip1
cd clients/typescript && npm ci && npm run build   # the client this package depends on
cd ../../bindings/wasm
npm ci
npm run wasm       # builds the module into this directory, as hoie-database.wasm
npm test           # test/: what a directory held in this process does that a server does not
cd ../../clients/typescript && DATABASE_TEST_EMBEDDED=wasm npm test   # the client's own suite, against a directory held by this package
```
