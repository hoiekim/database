// The WebAssembly module, `src/lib.rs`, built for WASI: one instance of it
// for each directory opened, with the directory as the one the module sees
// at `/data`. Under Node, Node's WASI gives it the directory on disk
// (`index.ts`); in a browser, `wasi.ts` gives it one kept in the browser's
// storage (`serve.ts`). Nothing here is Node's or a browser's.

import type { Transport } from "@hoie/database-client";

import { Coded, INVALID_REQUEST, type Read } from "./settings.js";

// What is used of the global `WebAssembly`, which the types of Node 22 do
// not describe.
declare namespace WebAssembly {
  interface Memory {
    readonly buffer: ArrayBuffer;
  }
  interface Module {}
  interface Instance {
    readonly exports: Record<string, unknown>;
  }
  type Imports = Record<string, Record<string, unknown>>;
  function compile(bytes: Uint8Array | ArrayBuffer): Promise<Module>;
  function instantiate(module: Module, imports: Imports): Promise<Instance>;
}

/** The module compiled: made once, for every instance. */
export type Compiled = WebAssembly.Module;

/** Compiles the bytes of `hoie-database.wasm`. */
export function compile(bytes: Uint8Array | ArrayBuffer): Promise<Compiled> {
  return WebAssembly.compile(bytes);
}

/** A WASI for one instance: Node's (`node:wasi`), or `wasi.ts`. */
export interface Wasi {
  /** What the module imports. */
  imports(): Record<string, Record<string, unknown>>;
  /** Called with the instance before the module is first called. */
  initialize(instance: { exports: Record<string, unknown> }): void;
}

/** The module's functions, as `src/lib.rs` exports them. */
interface Exports {
  memory: WebAssembly.Memory;
  hoie_db_alloc(len: number): number;
  hoie_db_free(ptr: number, len: number): void;
  hoie_db_out_ptr(): number;
  hoie_db_out_len(): number;
  hoie_db_open(path: number, len: number): number;
  hoie_db_open_with(path: number, len: number, cacheMb: number, sync: number, lockWaitMs: number, slowMs: number, plan: number, archive: number, archiveLen: number, archiveEveryMs: number, archiveKeepMs: number): number;
  hoie_db_database(directory: number, name: number, len: number): number;
  hoie_db_admin(directory: number): number;
  hoie_db_close(directory: number): number;
  hoie_db_connect(database: number): number;
  hoie_db_database_release(database: number): void;
  hoie_db_database_free(database: number): void;
  hoie_db_call(connection: number, frame: number, len: number): number;
  hoie_db_begin_serial(connection: number, lockWaitMs: number): number;
  hoie_db_poll(call: number): number;
  hoie_db_connection_close(connection: number): void;
  hoie_db_connection_free(connection: number): void;
}

const OK = 0;
const REFUSED = 2;
const PENDING = 3;

/** The longest the module is left between polls of a request that waits, in milliseconds. */
const LONGEST_REST = 10;

/** Where the module sees the directory. */
export const MOUNTED = "/data";

/** One instance of the module: the directory it holds, and its databases and connections. */
export class Instance {
  private constructor(private readonly exports: Exports) {}

  /** An instance of `module`, with what `wasi` has at `MOUNTED` as its directory. */
  static async of(module: Compiled, wasi: Wasi): Promise<Instance> {
    const instance = await WebAssembly.instantiate(module, wasi.imports());
    wasi.initialize(instance);
    return new Instance(instance.exports as unknown as Exports);
  }

  /** Copies `bytes` into the module's memory, runs `f` with where they are, and gives the memory back. */
  private with<T>(bytes: Uint8Array, f: (ptr: number, len: number) => T): T {
    const ptr = this.exports.hoie_db_alloc(bytes.length);
    try {
      new Uint8Array(this.exports.memory.buffer, ptr, bytes.length).set(bytes);
      return f(ptr, bytes.length);
    } finally {
      this.exports.hoie_db_free(ptr, bytes.length);
    }
  }

  /** A copy of the out buffer: the last call's answer, or its reason. */
  private out(): Uint8Array {
    const ptr = this.exports.hoie_db_out_ptr();
    return new Uint8Array(this.exports.memory.buffer, ptr, this.exports.hoie_db_out_len()).slice();
  }

  private reason(): string {
    return new TextDecoder().decode(this.out());
  }

  /**
   * Opens the directory, and its databases, with `settings`; their
   * archive, if any, is the path the module sees it at. Its number.
   */
  open(settings: Read): number {
    const encoder = new TextEncoder();
    const directory = this.with(encoder.encode(MOUNTED), (ptr, len) =>
      this.with(encoder.encode(settings.archive ?? ""), (archive, archiveLen) =>
        this.exports.hoie_db_open_with(
          ptr,
          len,
          settings.cacheMb,
          settings.sync ? 1 : 0,
          settings.lockWait * 1000,
          settings.slowStatement === null ? -1 : settings.slowStatement * 1000,
          settings.plan ? 1 : 0,
          archive,
          archiveLen,
          settings.archiveEvery * 1000,
          settings.archiveKeep * 1000,
        ),
      ),
    );
    if (directory === 0) {
      const reason = this.reason();
      // Settings only the module could tell cannot be: a `DbError` of
      // `InvalidRequest` to the application, as `readSettings` refuses.
      if (reason.startsWith("invalid setting of the directory: ")) throw new Coded(INVALID_REQUEST, reason);
      throw new Error(reason);
    }
    return directory;
  }

  /** The database `name`, created if there is none, or with `null` no database. Its number. */
  database(directory: number, name: string | null): number {
    const database = name === null ? this.exports.hoie_db_admin(directory) : this.with(new TextEncoder().encode(name), (ptr, len) => this.exports.hoie_db_database(directory, ptr, len));
    if (database === 0) throw new Error(this.reason());
    return database;
  }

  /** Closes the directory: why its last checkpoint was refused, if it was. */
  close(directory: number): { code: number; message: string } | null {
    const closed = this.exports.hoie_db_close(directory);
    if (closed === OK) return null;
    if (closed !== REFUSED) throw new Error(this.reason());
    const out = this.out();
    return { code: new DataView(out.buffer).getUint32(0, true), message: new TextDecoder().decode(out.subarray(4)) };
  }

  release(database: number): void {
    this.exports.hoie_db_database_release(database);
  }

  free(database: number): void {
    this.exports.hoie_db_database_free(database);
  }

  /** The requests under way that wait, and what to tell when each is answered. */
  private waiting = new Map<number, { answered(answer: Uint8Array): void; failed(why: Error): void }>();
  /** How long the module rests before the requests that wait are polled again. */
  private rest = 0;
  private polling: ReturnType<typeof setTimeout> | null = null;

  /**
   * A connection to the database, in place of a socket. A request is
   * begun when it is written, and most are answered then. One that waits,
   * for a named lock or for its turn to write, is polled after each
   * request that follows, and between them after a moment, until it is
   * answered: the module runs only when it is called, on the
   * application's own thread.
   */
  connect(database: number): Transport {
    const connection = this.exports.hoie_db_connect(database);
    if (connection === 0) throw new Error(this.reason());
    this.connections++;
    let open = true;
    /** The answer to the request `begin` begins, once it is in. */
    const answer = (begin: () => number): Promise<Uint8Array> =>
      new Promise((answered, failed) => {
        if (!open) throw new Error("the connection was closed");
        const call = begin();
        if (call === 0) throw new Error(this.reason());
        this.waiting.set(call, { answered, failed });
        this.rest = 0;
        this.poll();
      });
    return {
      call: (frame: Uint8Array): Promise<Uint8Array> => answer(() => this.with(frame, (ptr, len) => this.exports.hoie_db_call(connection, ptr, len))),
      beginSerial: (lockWaitMs: number): Promise<Uint8Array> => answer(() => this.exports.hoie_db_begin_serial(connection, lockWaitMs)),
      close: (): void => {
        if (!open) return;
        open = false;
        this.exports.hoie_db_connection_free(connection);
        if (--this.connections === 0) this.idle();
      },
    };
  }

  /** The connections open, which may still write to the directory. */
  private connections = 0;
  /** What waits for the last of them to close. */
  private idle: () => void = () => {};

  /** Runs `then` once no connection is open: at once if none is. */
  whenNoneOpen(then: () => void): void {
    if (this.connections === 0) {
      then();
    } else {
      this.idle = () => {
        this.idle = () => {};
        then();
      };
    }
  }

  /** Polls every request that waits, and comes back later for those still waiting. */
  private poll(): void {
    if (this.polling) clearTimeout(this.polling);
    this.polling = null;
    let moved = false;
    for (const [call, { answered, failed }] of this.waiting) {
      const where = this.exports.hoie_db_poll(call);
      if (where === PENDING) continue;
      this.waiting.delete(call);
      moved = true;
      if (where === OK) answered(this.out());
      else failed(new Error(this.reason()));
    }
    if (this.waiting.size === 0) return;
    // Soon after something moves, and less often the longer nothing does.
    this.rest = moved ? 0 : Math.min(LONGEST_REST, this.rest + 1);
    this.polling = setTimeout(() => this.poll(), this.rest);
  }
}
