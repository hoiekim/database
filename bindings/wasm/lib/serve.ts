// The database held in a browser's worker: one directory, kept in the
// origin private file system (`opfs.ts`) or in memory, opened by the page
// that made the worker, which sends the frames of its clients' requests
// here and is sent their answers (`browser.ts` is that side). `worker.ts`
// serves the worker's own messages; the tests serve a `MessageChannel`'s.
//
// What is said each way, one message an object:
//
//   page → worker                             worker → page
//   { id, op: "open", path, storage,          { id, value: null } or { id, error }
//     module, settings }
//   { id, op: "database", name }              { id, value: database }  (name null: no database)
//   { id, op: "connect", database }           { id, value: connection }
//   { id, op: "call", connection, frame }     { id, value: answer }
//   { id, op: "serial", connection,           { id, value: answer }
//     lockWaitMs }
//   { op: "disconnect", connection }
//   { op: "release", database }
//   { op: "free", database }
//   { id, op: "close" }                       { id, value: null or { code, message } }
//                                             { op: "closed" }  (the directory let go of)
//
// An error is `{ message, unavailable, code }`: `unavailable` where the
// page is to answer with a `DbError` of `Unavailable`, the directory being
// in use elsewhere; `code` where with a `DbError` of that code, a setting
// that cannot be (a `Coded`).

import type { Transport } from "@hoie/database-client";

import { type Compiled, Instance, MOUNTED, compile } from "./module.js";
import { type DirectoryHandle, OpfsStore } from "./opfs.js";
import { Coded, type Read, readSettings } from "./settings.js";
import { MemoryStore, type Store, Tree } from "./tree.js";
import { Wasi } from "./wasi.js";

/** What messages come in on and go out by: a worker's own scope, or a `MessagePort`. */
export interface Port {
  postMessage(message: unknown, transfer?: Transferable[]): void;
  onmessage: ((event: { data: unknown }) => void) | null;
}

type Transferable = ArrayBuffer;

/** What a browser's `navigator.locks` is, as it is used. */
export interface Locks {
  request(name: string, options: { ifAvailable: true }, granted: (lock: unknown) => Promise<unknown>): Promise<unknown>;
}

/** Where the worker finds what it needs: the browser's, or a test's. */
export interface Host {
  /** The bytes of `hoie-database.wasm`, from `module`, or from beside this file. */
  module(module: string | null): Promise<Uint8Array | ArrayBuffer>;
  /** The root of the origin private file system. */
  root(): Promise<DirectoryHandle>;
  /** The browser's locks, which hold a directory against other pages and workers; `null` where there are none. */
  locks: Locks | null;
  /**
   * How long, in milliseconds, a directory held by another page or
   * worker is waited for before it is refused: a page loaded again is
   * opened before the page it replaces has let go.
   */
  patience?: number;
}

/** How long a directory held elsewhere is waited for, unless the host says. */
const PATIENCE_MS = 3000;
/** How often it is tried again meanwhile. */
const RETRY_MS = 50;

/** The host of a browser's worker. */
export const browser: Host = {
  async module(module) {
    const url = module ?? new URL("../../hoie-database.wasm", import.meta.url).href;
    const response = await fetch(url);
    if (!response.ok) throw new Error(`@hoie/database-wasm could not fetch its module from ${url}: ${response.status} ${response.statusText}`);
    return response.arrayBuffer();
  },
  root() {
    const storage = (globalThis as { navigator?: { storage?: { getDirectory?(): Promise<DirectoryHandle> } } }).navigator?.storage;
    if (typeof storage?.getDirectory !== "function") return Promise.reject(new Error("this browser has no origin private file system: open the directory with { storage: \"memory\" }"));
    return storage.getDirectory();
  },
  locks: (globalThis as { navigator?: { locks?: Locks } }).navigator?.locks ?? null,
};

/** The prefix of the name of a lock that holds a directory. */
const LOCK = "@hoie/database-wasm:";

class Unavailable extends Error {}

/** The names of `path`'s directories in OPFS, from its root: no `..`, and none empty. */
export function names(path: string): string[] {
  const names = path.split("/").filter((name) => name !== "" && name !== ".");
  if (names.length === 0) throw new Error(`${JSON.stringify(path)} names no directory`);
  if (names.includes("..")) throw new Error(`${JSON.stringify(path)} goes up out of the origin private file system: name a directory in it`);
  return names;
}

/** Holds the lock `name` until what resolves is called; `null` if another holds it. */
async function hold(locks: Locks, name: string): Promise<(() => void) | null> {
  return new Promise((resolve, reject) => {
    locks
      .request(name, { ifAvailable: true }, (lock) => {
        if (lock === null) {
          resolve(null);
          return Promise.resolve();
        }
        return new Promise<void>((released) => resolve(() => released()));
      })
      .catch(reject);
  });
}

/** Serves one directory to the page at the other end of `port`, as `browser.ts` asks. */
export function serve(port: Port, host: Host = browser): void {
  let instance: Instance | null = null;
  let directory = 0;
  let store: OpfsStore | null = null;
  let release: (() => void) | null = null;
  const connections = new Map<number, Transport>();
  let connected = 0;

  const answer = (id: number, value: unknown): void => {
    port.postMessage({ id, value }, value instanceof Uint8Array ? [value.buffer as ArrayBuffer] : []);
  };
  const fail = (id: number, e: unknown): void => {
    const unavailable = e instanceof Unavailable || (e as { name?: unknown } | null)?.name === "NoModificationAllowedError";
    port.postMessage({ id, error: { message: e instanceof Error ? e.message : String(e), unavailable, code: e instanceof Coded ? e.code : undefined } });
  };
  /** Free slots made, if few are left, before a request that may want one. */
  const reserve = async (): Promise<void> => {
    const making = store?.reserve();
    if (making) await making;
  };
  /** Lets go of the directory: its slots, and then its lock. */
  const letGo = async (): Promise<void> => {
    const kept = store;
    const lock = release;
    store = null;
    release = null;
    // The lock is let go of last: another page or worker that takes it
    // finds every slot free to take.
    try {
      await kept?.close();
    } finally {
      lock?.();
    }
  };

  /** Answers `message`; `after.then`, if it sets it, is done once the answer is sent. */
  const handle = async (message: Record<string, unknown>, after: { then: (() => void) | null }): Promise<unknown> => {
    switch (message.op) {
      case "open": {
        if (instance !== null) throw new Error("this worker holds a directory already");
        const storage = message.storage;
        let tree: Tree;
        if (storage === "memory") {
          tree = new Tree(new MemoryStore());
        } else if (storage === "opfs") {
          const path = names(String(message.path));
          const until = Date.now() + (host.patience ?? PATIENCE_MS);
          /** Whether to try again: another holds it, and there is time to wait for it to let go. */
          const again = async (): Promise<boolean> => {
            if (Date.now() >= until) return false;
            await new Promise((resolve) => setTimeout(resolve, RETRY_MS));
            return true;
          };
          if (host.locks !== null) {
            while ((release = await hold(host.locks, LOCK + path.join("/"))) === null) {
              if (!(await again())) throw new Unavailable(`${path.join("/")} is in use by another page or worker`);
            }
          }
          try {
            let at = await host.root();
            for (const name of path) at = await at.getDirectoryHandle(name, { create: true });
            // Where there are no locks, or a page that let go of the lock
            // has not yet let go of its handles.
            let opened: Awaited<ReturnType<typeof OpfsStore.open>>;
            for (;;) {
              try {
                opened = await OpfsStore.open(at);
                break;
              } catch (e) {
                if ((e as { name?: unknown } | null)?.name !== "NoModificationAllowedError" || !(await again())) throw e;
              }
            }
            store = opened.store;
            tree = Tree.of(opened.store as Store, opened.entries);
          } catch (e) {
            await letGo();
            throw e;
          }
        } else {
          throw new Error(`a directory is kept in "opfs" or "memory", not ${JSON.stringify(storage)}`);
        }
        try {
          const module: Compiled = await compile(await host.module(typeof message.module === "string" ? message.module : null));
          instance = await Instance.of(module, new Wasi(tree, { mount: MOUNTED }));
          // Read again, the page's being another's: with no archive, which
          // the worker has no directory for.
          const settings: Read = readSettings((message.settings ?? {}) as Record<string, unknown>);
          if (settings.archive !== null) throw new Error("a browser has no directory for an archive");
          directory = instance.open(settings);
        } catch (e) {
          instance = null;
          await letGo();
          throw e;
        }
        return null;
      }
      case "database":
        // Making a database makes files: free slots are made first.
        await reserve();
        return held().database(directory, message.name === null ? null : String(message.name));
      case "connect": {
        const transport = held().connect(Number(message.database));
        connections.set(++connected, transport);
        return connected;
      }
      case "call": {
        const transport = connections.get(Number(message.connection));
        if (transport === undefined) throw new Error("the connection was closed");
        await reserve();
        const answered = await transport.call(message.frame as Uint8Array);
        // Made again for the next request, while there is time.
        void reserve();
        return answered;
      }
      case "serial": {
        const transport = connections.get(Number(message.connection));
        if (transport === undefined) throw new Error("the connection was closed");
        await reserve();
        const answered = await transport.beginSerial!(Number(message.lockWaitMs));
        void reserve();
        return answered;
      }
      case "disconnect":
        connections.get(Number(message.connection))?.close();
        connections.delete(Number(message.connection));
        return undefined;
      case "release":
        held().release(Number(message.database));
        return undefined;
      case "free":
        held().free(Number(message.database));
        return undefined;
      case "close": {
        const here = held();
        await reserve();
        // As under Node: let go of once the connections lent out are
        // closed too, and told after the close is answered.
        after.then = () =>
          here.whenNoneOpen(() => {
            void letGo().finally(() => port.postMessage({ op: "closed" }));
          });
        return here.close(directory);
      }
      default:
        throw new Error(`no such request: ${String(message.op)}`);
    }
  };

  const held = (): Instance => {
    if (instance === null) throw new Error("no directory is open in this worker");
    return instance;
  };

  port.onmessage = (event) => {
    const message = event.data as Record<string, unknown>;
    const id = typeof message.id === "number" ? message.id : null;
    const after: { then: (() => void) | null } = { then: null };
    handle(message, after).then(
      (value) => {
        if (id !== null) answer(id, value);
        after.then?.();
      },
      (e: unknown) => {
        if (id !== null) fail(id, e);
        after.then?.();
      },
    );
  };
}
