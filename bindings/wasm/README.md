# @hoie/database-wasm

A small database with a typed client and no SQL, held in the
application's own process, built for WebAssembly. It is the package
`@hoie/database` with one module for every platform Node runs on, in
place of a native module for each: for a platform that package has no
module for, or where a native module cannot be loaded. The client is the
one of `@hoie/database-client`, and nothing else changes: the same
statements, transactions and answers, and a commit on disk before it is
answered. Node 20 or later, or a browser's page (below); an ES module.

```sh
npm install @hoie/database-wasm
```

```ts
import { open, ColumnDef, Insert, Query, TableDef, Type } from "@hoie/database-wasm";

const here = await open("./data");          // the directory a server would be given
const db = await here.database("shop");     // a `Client` of @hoie/database-client; the database is created if it is not there

await db.createTableIfNotExists(
  new TableDef("items").column(new ColumnDef("id", Type.Int)).column(new ColumnDef("name", Type.Text)).primaryKey(["id"]),
);
await db.insert(Insert.into("items").set("id", 1).set("name", "nut"));
const items = await db.query(Query.table("items").whole());

await here.close();
```

The package exports what `@hoie/database` does: everything of
`@hoie/database-client`, and `open`, with the same `database`, `admin` and
`close`. That package's README says what they do and what differs from a
server; this one says what differs from that package.

## What differs from `@hoie/database`

- **The directory is not held against another process.** WebAssembly
  has no locks on files, so a second process, a worker thread or a
  server could open the directory while this one holds it, and the two
  would spoil it. Keep to one opening of a directory at a time, as
  `@hoie/database` makes you. On one thread, a directory open already is
  refused, by any path to it, until it is closed and every connection
  its clients lent out, to a transaction or for a named lock, is closed
  too, or until its opening is collected unclosed.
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
- **Another host of WASI** can load `hoie-database.wasm` itself:
  `src/lib.rs` documents the functions it exports. A browser has no WASI
  of its own: the package brings one, below.

## In a browser

In a page, the package holds a directory in a worker of its own, kept
in the site's origin private file system (OPFS), and the page's clients
ask the worker over messages. `@hoie/database-wasm/browser` is the
package as a page has it. A bundler that follows the `browser` condition
(Vite, webpack, esbuild, Rollup's node-resolve with `browser: true`)
picks it for `@hoie/database-wasm` too, but TypeScript does so only with
`customConditions: ["browser"]`: without it, it reads the types of Node's
`open`, which takes no `storage`, `worker` or `module`.

```ts
import { open, Query } from "@hoie/database-wasm/browser";

const here = await open("shop-data");       // a directory in the origin private file system: a name, or names with `/` between
const db = await here.database("shop");     // a `Client`, as under Node
const items = await db.query(Query.table("items").whole());
await here.close();
```

- **The worker.** `open` starts `worker.js` of the package, in the form
  webpack and Vite find and bundle (`new URL("./worker.js",
  import.meta.url)`), and the worker fetches `hoie-database.wasm` beside
  the package's files. Vite before 8 does not find them in its dev
  server unless the package is left out of its pre-bundling:
  `optimizeDeps: { exclude: ["@hoie/database-wasm"] }`. esbuild and
  Rollup leave the worker out of the bundle: serve `dist/lib/` of the
  package (the worker imports the files beside it) and
  `hoie-database.wasm`, and say where, `open(path, { worker: url,
  module: url })`, as wherever else they are served from. A relative
  URL is the page's. The worker of the package is
  `@hoie/database-wasm/worker`, and the module
  `@hoie/database-wasm/hoie-database.wasm`.
- **Held against the site's other pages.** While it is open, a
  directory is held, by the browser's locks, against every other page,
  tab and worker of the site: opened again, it is refused with
  `Unavailable`, until it is closed and every connection its clients
  lent out is closed too. A page closed without closing it lets go of
  it, and loses nothing committed. A directory held elsewhere is waited
  for, up to 3 seconds, before it is refused: a page loaded again opens
  it while the page it replaces is still letting go.
- **What is kept, and where.** The directory's files are kept in
  slots, files of OPFS named `1.slot`, `2.slot` and on, made ahead so
  that the module can write without waiting: each holds one of the
  engine's files, under its name. They are kept as long as the site's
  storage is: a browser can clear it when it runs short of room, unless
  the page asks it not to with `navigator.storage.persist()`.
- **Settings.** `open(path, { cacheMb: 64 })` takes the settings of
  `@hoie/database`'s `open`, read the same way, but for `archive`, which
  is refused: a page has no directory to keep an archive in, beside the
  directory itself, that a server could restore from. This is the
  browser's limit; under Node the package keeps one where it is told.
  A slow statement is written to the worker's console. Here and under
  Node, `cacheMb` is at most 4095: the module's memory is wasm32's, of
  4 GiB at most, and a larger page cache is refused with a `DbError` of
  `InvalidRequest` before anything is opened.
- **In memory.** `open(path, { storage: "memory" })` holds a new,
  empty directory in the worker's memory instead, gone when it is
  closed: for a browser with no origin private file system (or none in
  a worker), and for tests.
- **No server.** A page has no sockets: a client connecting to a server
  from it is refused.
- **A browser's limits.** A path in the directory is at most 484 bytes.
  A wait in the module (for a named lock, or a backoff) is spent
  waiting on the worker's thread. The package is tested in Chrome; other
  browsers with OPFS's synchronous access handles in workers have not
  been tried, and a browser whose handles are not synchronous (Chrome
  before 108) is refused, for `{ storage: "memory" }`.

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
npm test           # test/: what a directory held in this process does that a server does not, and the browser's path under Node
npm run test:browser   # the package in a real Chrome, if one is on the PATH (or in CHROME): kept in OPFS from one loading to the next
cd ../../clients/typescript
DATABASE_TEST_EMBEDDED=wasm npm test           # the client's own suite, against a directory held by this package
DATABASE_TEST_EMBEDDED=wasm-browser npm test   # the same, through the browser's worker and WASI, run under Node
```
