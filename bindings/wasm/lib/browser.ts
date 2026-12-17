// The database held in a browser's page, built for WebAssembly: the
// client of `@hoie/database-client` on a directory the page holds itself,
// kept in the browser's origin private file system, where it stays from
// one visit to the next. This is the package in a browser (the `browser`
// condition of package.json's `exports`); under Node it is `index.ts`.
//
//     import { open, ColumnDef, TableDef, Type } from "@hoie/database-wasm";
//
//     const here = await open("shop-data");   // a directory of the origin private file system
//     const db = await here.database("shop");  // a `Client`; the database is created if it is not there
//     await db.createTableIfNotExists(new TableDef("items").column(new ColumnDef("id", Type.Int)).primaryKey(["id"]));
//     await here.close();
//
// The module runs in a worker of its own (`worker.ts`, `serve.ts`): the
// origin private file system is read and written as the module needs,
// without waiting, only from a worker, and the page's thread is not held
// up by a request. Each of a client's connections sends its frames there
// in place of a socket. README.md has what differs from a server, and
// from the package under Node.

import { Client, type Config, DbError, ErrorCode, type Transport, config } from "@hoie/database-client";

import { Coded, type OpenSettings, badSetting, readSettings } from "./settings.js";

export * from "@hoie/database-client";
export type { OpenSettings } from "./settings.js";

/** What a client of `Embedded.database` may be given, as in a `Config`. Times are in seconds. */
export type Settings = Partial<Pick<Config, "poolSize" | "statementTimeout" | "lockWait" | "optimisticRuns">>;

/**
 * Where the directory is kept, and how it is opened: a server's settings,
 * as under Node, but for the archive, which a browser has no directory
 * for.
 */
export interface Options extends Omit<OpenSettings, "archive"> {
  /**
   * Where the directory is kept: `"opfs"`, the origin private file
   * system, from one visit of the page to the next (the default); or
   * `"memory"`, gone when it is closed or the page is.
   */
  storage?: "opfs" | "memory";
  /**
   * Where the worker's script is (`dist/lib/worker.js` of this package),
   * for a bundler that does not find it beside this file.
   */
  worker?: string | URL;
  /**
   * Where `hoie-database.wasm` is, for a bundler that does not find it
   * where the worker looks: beside this package's `package.json`. A
   * relative URL is the page's.
   */
  module?: string | URL;
}

/** What the page's side of a worker is: a `Worker`, or a test's `MessagePort`. */
export interface Peer {
  postMessage(message: unknown): void;
  onmessage: ((event: { data: unknown }) => void) | null;
  /** A worker's: it ends the worker. */
  terminate?(): void;
  /** A worker's: told when its script fails. */
  onerror?: ((event: { message?: string }) => void) | null;
}

interface Failure {
  message: string;
  unavailable: boolean;
  /** The code of the `DbError` it is, where the worker refused a setting (a `Coded`). */
  code?: ErrorCode;
}

/** `e`, made the `DbError` it stands for if it is a `Coded`. */
function made(e: unknown): unknown {
  return e instanceof Coded ? new DbError(e.code, e.message) : e;
}

/** The worker, as the page asks it things. */
export class Remote {
  private next = 0;
  private readonly asked = new Map<number, { answered(value: unknown): void; failed(why: Error): void }>();
  /** Why the worker can be asked nothing more, once it cannot. */
  private gone: Error | null = null;

  constructor(private readonly peer: Peer) {
    peer.onmessage = (event) => {
      const message = event.data as { id?: number; op?: string; value?: unknown; error?: Failure };
      if (message.op === "closed") {
        // Closed, and every connection lent out closed after it: the
        // worker has let go of the directory, and ends.
        this.end(new DbError(ErrorCode.Unavailable, "the directory was closed: open it again"));
        return;
      }
      const asked = this.asked.get(message.id!);
      if (asked === undefined) return;
      this.asked.delete(message.id!);
      if (message.error === undefined) asked.answered(message.value);
      else if (message.error.unavailable) asked.failed(new DbError(ErrorCode.Unavailable, message.error.message));
      else if (message.error.code !== undefined) asked.failed(new DbError(message.error.code, message.error.message));
      else asked.failed(new Error(message.error.message));
    };
    peer.onerror = (event) => {
      this.end(new Error(`@hoie/database-wasm's worker failed${event.message ? `: ${event.message}` : ""}`));
    };
  }

  ask(message: Record<string, unknown>): Promise<unknown> {
    if (this.gone) return Promise.reject(this.gone);
    return new Promise((answered, failed) => {
      const id = ++this.next;
      this.asked.set(id, { answered, failed });
      this.peer.postMessage({ ...message, id });
    });
  }

  tell(message: Record<string, unknown>): void {
    if (!this.gone) this.peer.postMessage(message);
  }

  /** Nothing more is asked: what was asked fails with `why`, and the worker ends. */
  end(why: Error): void {
    this.gone ??= why;
    for (const { failed } of this.asked.values()) failed(why);
    this.asked.clear();
    this.peer.terminate?.();
  }
}

/**
 * Opens the databases of the directory at `path` in the origin private
 * file system, creating it if it is not there and recovering each
 * database, as a server does when it starts: a name, or names with `/`
 * between them for one within another. While it is open, it is held
 * against every other page and worker of the site: opened again before it
 * is closed, it is refused. With `{ storage: "memory" }` the directory is
 * new and empty, and gone when it is closed.
 */
export async function open(path: string, options: Options = {}): Promise<Embedded> {
  const worker = options.worker
    ? new Worker(options.worker, { type: "module" })
    : // In this form, for bundlers to find the worker and bundle it.
      new Worker(new URL("./worker.js", import.meta.url), { type: "module" });
  return over(worker as unknown as Peer, path, options);
}

/** `open`, over a worker already made, or a test's `MessagePort`: what `serve` serves. */
export async function over(peer: Peer, path: string, options: Options = {}): Promise<Embedded> {
  let settings;
  try {
    // An archive is a directory the module copies the log to, and a
    // browser's origin private file system is the module's one directory.
    if ((options as OpenSettings).archive != null) throw badSetting("a browser has no directory for an archive: keep one under Node");
    settings = readSettings(options, ["storage", "worker", "module"]);
  } catch (e) {
    peer.terminate?.();
    throw made(e);
  }
  const remote = new Remote(peer);
  try {
    await remote.ask({ op: "open", path, storage: options.storage ?? "opfs", module: options.module === undefined ? null : moduleUrl(options.module), settings });
  } catch (e) {
    remote.end(e instanceof Error ? e : new Error(String(e)));
    throw e;
  }
  return new Embedded(remote);
}

/** `module` as the worker fetches it: a relative URL is the page's, as `worker` is. */
function moduleUrl(module: string | URL): string {
  const scope = globalThis as { document?: { baseURI?: string }; location?: { href?: string } };
  // A page's, or a worker's that opens a directory itself.
  const base = scope.document?.baseURI ?? scope.location?.href;
  return base === undefined ? String(module) : new URL(module, base).href;
}

// What a page is given of the worker's `Worker`: its constructor, which
// the types of Node 22 do not describe.
declare const Worker: new (url: string | URL, options: { type: "module" }) => unknown;

/** A connection of the worker's, as a transport of a client holds it. */
interface Connection {
  remote: Remote;
  connection: number;
  open: boolean;
}

/** Ends `held`'s connection in the worker, if it is still open. */
function disconnect(held: Connection): void {
  if (!held.open) return;
  held.open = false;
  held.remote.tell({ op: "disconnect", connection: held.connection });
}

/** A connection whose transport is collected unclosed (its client dropped) is ended. */
const dropped = new FinalizationRegistry<Connection>(disconnect);

/** The databases of one directory, held in a worker of this page. */
export class Embedded {
  /** The clients made here, to be closed with the directory, and their databases. */
  private made: { client: WeakRef<Client>; database: number }[] = [];
  /** The worker's connections handed to clients here, and their transports. */
  private connections = new Set<{ held: Connection; transport: WeakRef<Transport> }>();
  /** Whether `close()` has been called. */
  private closed = false;

  constructor(private readonly remote: Remote) {}

  /**
   * A client of the database `name`, as its owner: the database is
   * created if there is none of that name. It is a client of the
   * database as it is now: if the database is dropped, or restored
   * over, ask again.
   */
  async database(name: string, settings: Settings = {}): Promise<Client> {
    return this.client((await this.remote.ask({ op: "database", name })) as number, name, settings);
  }

  /** A client on no database: for creating, dropping and listing them, and restoring. */
  async admin(): Promise<Client> {
    return this.client((await this.remote.ask({ op: "database", name: null })) as number, "", {});
  }

  /**
   * Writes a checkpoint of every database, so that the next opening has
   * nothing to replay, and closes the clients made here, and the
   * connections of those dropped without closing. The directory
   * is let go of, for another page or worker to open, once every
   * connection a client lent out, to a transaction or for a named lock,
   * is closed too. Not calling this loses nothing: what was committed is
   * kept, and the next opening replays it.
   */
  async close(): Promise<void> {
    if (this.closed) return;
    this.closed = true;
    for (const { client, database } of this.made) {
      client.deref()?.close();
      this.remote.tell({ op: "release", database });
    }
    this.made = [];
    // The connections of clients dropped unclosed: their transports may
    // be collected before they are finalized, and the directory is let go
    // of only once every connection is ended. One still held is lent out.
    for (const { held, transport } of this.connections) if (transport.deref() === undefined) disconnect(held);
    this.connections.clear();
    const refused = (await this.remote.ask({ op: "close" })) as { code: number; message: string } | null;
    if (refused) throw new DbError(refused.code as ErrorCode, refused.message);
  }

  private connect(database: number): () => Promise<Transport> {
    return async () => {
      const connection = (await this.remote.ask({ op: "connect", database })) as number;
      const held: Connection = { remote: this.remote, connection, open: true };
      const transport: Transport = {
        call: (frame: Uint8Array): Promise<Uint8Array> => (held.open ? (this.remote.ask({ op: "call", connection, frame }) as Promise<Uint8Array>) : Promise.reject(new Error("the connection was closed"))),
        beginSerial: (lockWaitMs: number): Promise<Uint8Array> =>
          held.open ? (this.remote.ask({ op: "serial", connection, lockWaitMs }) as Promise<Uint8Array>) : Promise.reject(new Error("the connection was closed")),
        close: (): void => disconnect(held),
      };
      dropped.register(transport, held);
      // Kept to be ended by `close`, unless the directory is closed
      // already; those ended since are let go of.
      for (const kept of this.connections) if (!kept.held.open) this.connections.delete(kept);
      if (!this.closed) this.connections.add({ held, transport: new WeakRef(transport) });
      return transport;
    };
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
        this.connect(database),
      );
      if (this.closed) {
        // Made while the directory closed: it goes with the others.
        client.close();
        throw new DbError(ErrorCode.Unavailable, "the directory was closed: open it again");
      }
      // The databases of clients that are gone are let go of.
      this.made = this.made.filter(({ client, database }) => {
        if (client.deref() !== undefined) return true;
        this.remote.tell({ op: "free", database });
        return false;
      });
      this.made.push({ client: new WeakRef(client), database });
      return client;
    } catch (e) {
      this.remote.tell({ op: "free", database });
      throw e;
    }
  }
}
