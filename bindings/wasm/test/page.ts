// The package as a browser's page uses it, run under Node: the page's side
// (`browser.ts`) and the worker's (`serve.ts`) in this process, over a
// `MessageChannel`, with the origin private file system on disk
// (`opfs.ts` of the tests). The clients' suite runs on it too, with
// DATABASE_TEST_EMBEDDED=wasm-browser (clients/typescript/test/server.ts).

import { readFile } from "node:fs/promises";
import { basename, dirname } from "node:path";

import { type Embedded, type Options, type Peer, over } from "../lib/browser.js";
import { type Host, type Port, serve } from "../lib/serve.js";
import { Directory, FakeLocks } from "./opfs.js";

/** The browser's locks of this process: one site's. */
export const locks = new FakeLocks();

/**
 * A worker's host whose origin private file system is the directory `root`
 * on disk. A directory held elsewhere is waited for `patience` ms: less
 * than a browser's, for the tests' refusals to be quick.
 */
export function host(root: string, withLocks: FakeLocks | null = locks, patience = 100): Host {
  return {
    module: () => readFile(new URL("../../hoie-database.wasm", import.meta.url)),
    root: async () => new Directory(root),
    locks: withLocks,
    patience,
  };
}

/**
 * Opens `name` as a page opens a directory, in a worker served in this
 * process whose origin private file system is the directory `root`.
 */
export function openIn(root: string, name: string, options: Options = {}, withLocks: FakeLocks | null = locks, patience?: number): Promise<Embedded> {
  const { port1, port2 } = new MessageChannel();
  serve(port1 as unknown as Port, host(root, withLocks, patience));
  const peer = port2 as unknown as Peer;
  const end = (): void => {
    port1.close();
    port2.close();
    served.delete(end);
  };
  peer.terminate = end;
  served.add(end);
  return over(peer, name, options);
}

/** How to end each worker served here and not yet ended. */
const served = new Set<() => void>();

/** Ends every worker served here, as the pages that opened them closing: for a test that failed with one open. */
export function endAll(): void {
  for (const end of served) end();
}

/** The directory at `path` on disk, as the clients' suite opens one: its last name, in the directory above. */
export function open(path: string): Promise<Embedded> {
  return openIn(dirname(path), basename(path));
}
