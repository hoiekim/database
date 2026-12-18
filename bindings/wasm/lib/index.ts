// The database held in the application's process, built for WebAssembly:
// the client of `@hoie/database-client`, the one an application connects
// to a server with, on a data directory it holds itself. As the package
// `@hoie/database`, with one module for every platform Node runs on in
// place of a native one for each. This is the package under Node; in a
// browser it is `browser.ts` (package.json's `exports`).
//
//     import { open, ColumnDef, TableDef, Type } from "@hoie/database-wasm";
//
//     const here = await open("./data");
//     const db = await here.database("shop");   // a `Client`; the database is created if it is not there
//     await db.createTableIfNotExists(new TableDef("items").column(new ColumnDef("id", Type.Int)).primaryKey(["id"]));
//     await here.close();
//
// Each of the client's connections is a connection of the directory, in
// place of a socket: the client writes the frames it writes to a server,
// and the module answers them as a server would, in this process, on the
// application's own thread. README.md has what differs from
// `@hoie/database`.

import { mkdirSync, realpathSync, statSync } from "node:fs";
import { readFile } from "node:fs/promises";
import { resolve } from "node:path";
import { WASI } from "node:wasi";

import { Client, type Config, DbError, ErrorCode, config } from "@hoie/database-client";

import { type Compiled, Instance, MOUNTED, compile } from "./module.js";
import { Coded, type OpenSettings, readSettings } from "./settings.js";

export * from "@hoie/database-client";
export type { OpenSettings } from "./settings.js";

/** Where the module sees the archive, when the directory keeps one. */
const ARCHIVE = "/archive";

/** What a client of `Embedded.database` may be given, as in a `Config`. Times are in seconds. */
export type Settings = Partial<Pick<Config, "poolSize" | "statementTimeout" | "lockWait" | "optimisticRuns">>;

/**
 * Opens the databases of the directory at `path`, creating it if it is
 * not there and recovering each database, as a server does when it
 * starts, with a server's settings unless `settings` says otherwise.
 * Opened again on this thread before it is closed, by any path to it, it
 * is refused. WebAssembly has no locks on files, so it is not held
 * against a worker thread or another process, as `@hoie/database` holds
 * it: keep to one opening of a directory at a time.
 */
export async function open(path: string, settings: OpenSettings = {}): Promise<Embedded> {
  try {
    return await opened(path, settings);
  } catch (e) {
    // A setting that cannot be, refused where `DbError` is not imported.
    throw e instanceof Coded ? new DbError(e.code, e.message) : e;
  }
}

/** `open`, with a setting that cannot be refused as a `Coded`. */
async function opened(path: string, settings: OpenSettings): Promise<Embedded> {
  const read = readSettings(settings);
  mkdirSync(resolve(path), { recursive: true });
  // The module sees the archive where WASI gives it the directory.
  const preopens: Record<string, string> = {};
  if (read.archive !== null) {
    mkdirSync(resolve(read.archive), { recursive: true });
    preopens[ARCHIVE] = realpathSync(read.archive);
    read.archive = ARCHIVE;
  }
  // Two instances of the module on one directory would each write its
  // log as though it were alone, and lose each other's commits. Without
  // locks on files, this thread keeps to one of its own.
  const at = realpathSync(path);
  // By the directory itself, not its name: a link to it, or its name in
  // other letter case where names do not tell case apart, is the same.
  const { dev, ino } = statSync(at, { bigint: true });
  const key = `${dev}:${ino}`;
  if (held.has(key)) throw new DbError(ErrorCode.Unavailable, `${at} is in use by another server`);
  const hold = new Hold(key);
  try {
    const wasi = new WASI({ version: "preview1", preopens: { ...preopens, [MOUNTED]: at }, returnOnExit: true });
    const instance = await Instance.of(await module(), { imports: () => wasi.getImportObject() as Record<string, Record<string, unknown>>, initialize: (instance) => wasi.initialize(instance) });
    return new Embedded(instance, instance.open(read), hold);
  } catch (e) {
    hold.release();
    throw e;
  }
}

let compiled: Promise<Compiled> | null = null;

/** The module, compiled once in a process. */
function module(): Promise<Compiled> {
  compiled ??= readFile(new URL("../../hoie-database.wasm", import.meta.url)).then(
    (bytes) => compile(bytes),
    (e: NodeJS.ErrnoException) => {
      compiled = null;
      if (e.code === "ENOENT") throw new Error("@hoie/database-wasm has no hoie-database.wasm: build it with `npm run wasm`");
      throw e;
    },
  );
  return compiled;
}

/** The directories open on this thread, by device and inode. */
const held = new Set<string>();

/** One opening's hold on a directory in `held`. */
class Hold {
  private holding = true;

  constructor(private readonly key: string) {
    held.add(key);
  }

  /** Once: a second release would let go of another opening's hold. */
  release(): void {
    if (!this.holding) return;
    this.holding = false;
    held.delete(this.key);
  }
}

/**
 * Lets the directory go when its instance of the module is collected
 * without a close: nothing is left then that could write to it.
 */
const unclosed = new FinalizationRegistry<Hold>((hold) => hold.release());

/** The databases of one data directory, open in this process. */
export class Embedded {
  /** The clients made here, to be closed with the directory, and their databases. */
  private made: { client: WeakRef<Client>; database: number }[] = [];
  constructor(
    private readonly instance: Instance,
    private readonly directory: number,
    private readonly hold: Hold,
  ) {
    unclosed.register(instance, hold);
  }

  /** Whether `close()` has been called. */
  private closed = false;

  /**
   * A client of the database `name`, as its owner: the database is
   * created if there is none of that name. It is a client of the
   * database as it is now: if the database is dropped, or restored
   * over, ask again.
   */
  async database(name: string, settings: Settings = {}): Promise<Client> {
    return this.client(this.instance.database(this.directory, name), name, settings);
  }

  /** A client on no database: for creating, dropping and listing them, and restoring. */
  async admin(): Promise<Client> {
    return this.client(this.instance.database(this.directory, null), "", {});
  }

  /**
   * Writes a checkpoint of every database, so that the next opening has
   * nothing to replay, and closes the clients made here. Not calling
   * this loses nothing: what was committed is in the log, and the next
   * opening replays it.
   */
  async close(): Promise<void> {
    this.closed = true;
    for (const { client, database } of this.made) {
      client.deref()?.close();
      // Kept, so that what the client is still asked is refused as
      // closed; it goes with the instance.
      this.instance.release(database);
    }
    this.made = [];
    let refused: { code: number; message: string } | null;
    try {
      refused = this.instance.close(this.directory);
    } finally {
      // A connection that a client has lent out, to a transaction or for
      // a named lock, is left open by its close and can still write: the
      // directory is let go of once the last one is closed too.
      this.instance.whenNoneOpen(() => this.hold.release());
    }
    if (refused) throw new DbError(refused.code as ErrorCode, refused.message);
  }

  private async client(database: number, name: string, settings: Settings): Promise<Client> {
    const base = config("", 0, name, "");
    try {
      const client = await Client.connect(
        {
          ...base,
          poolSize: settings.poolSize ?? base.poolSize,
          statementTimeout: settings.statementTimeout ?? base.statementTimeout,
          lockWait: settings.lockWait ?? base.lockWait,
          optimisticRuns: settings.optimisticRuns ?? base.optimisticRuns,
        },
        () => this.instance.connect(database),
      );
      if (this.closed) {
        // Made while the directory closed: it goes with the others.
        client.close();
        throw new DbError(ErrorCode.Unavailable, "the directory was closed: open it again");
      }
      // The databases of clients that are gone are let go of.
      this.made = this.made.filter(({ client, database }) => {
        if (client.deref() !== undefined) return true;
        this.instance.free(database);
        return false;
      });
      this.made.push({ client: new WeakRef(client), database });
      return client;
    } catch (e) {
      this.instance.free(database);
      throw e;
    }
  }
}
