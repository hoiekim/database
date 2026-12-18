// The origin private file system and the browser's locks, as `serve.ts`
// uses them, for the tests under Node: a directory of OPFS is a directory
// on disk, and a synchronous access handle a file open on it, held by one
// handle at a time as a browser holds it. What a test can do that a
// browser cannot: make a write fail (`fault`), or let go of every handle
// at once, as a page that is closed does (`crash`).

import { closeSync, fstatSync, ftruncateSync, mkdirSync, openSync, readSync, readdirSync, statSync, writeSync } from "node:fs";
import { join } from "node:path";

import type { DirectoryHandle, FileHandle, SyncAccessHandle } from "../lib/opfs.js";
import type { Locks } from "../lib/serve.js";

/** An error as a browser throws it: a `DOMException` with its name. */
function thrown(name: string, message: string): Error {
  const e = new Error(message);
  e.name = name;
  return e;
}

/** The files with a handle open on them, and their handles. */
const open = new Map<string, Handle>();

/** Whether a write is let through: a test's, to make one fail. */
let fault: ((path: string, at: number, bytes: Uint8Array) => boolean) | null = null;

/** Makes the writes `fails` says no to fail, until it is called again with `null`. */
export function failWrites(fails: ((path: string, at: number, bytes: Uint8Array) => boolean) | null): void {
  fault = fails;
}

/** Whether a file may grow: a test's, for an origin whose storage is full. */
let growth = true;

/** Makes every write or truncate that grows a file fail as a full origin's does, until called with `true`. */
export function allowGrowth(allowed: boolean): void {
  growth = allowed;
}

function full(): Error {
  return thrown("QuotaExceededError", "the origin's storage is full");
}

/** Lets go of every handle on a file under `path`, as a page closed lets go of its own. */
export function crash(path: string): void {
  for (const [file, handle] of open) if (file.startsWith(path)) handle.close();
}

/** How many times a handle on a file under `path` was flushed. */
export const flushes = new Map<string, number>();

class Handle implements SyncAccessHandle {
  private fd: number | null;

  constructor(private readonly path: string) {
    this.fd = openSync(path, "r+");
    open.set(path, this);
  }

  private open(): number {
    if (this.fd === null) throw thrown("InvalidStateError", "the access handle was closed");
    return this.fd;
  }

  read(into: Uint8Array, { at }: { at: number }): number {
    return readSync(this.open(), into, 0, into.length, at);
  }

  write(bytes: Uint8Array, { at }: { at: number }): number {
    const fd = this.open();
    if (fault !== null && !fault(this.path, at, bytes)) throw thrown("InvalidStateError", "a write the test made fail");
    if (!growth && at + bytes.length > fstatSync(fd).size) throw full();
    return writeSync(fd, bytes, 0, bytes.length, at);
  }

  truncate(size: number): void {
    if (!growth && size > fstatSync(this.open()).size) throw full();
    ftruncateSync(this.open(), size);
  }

  getSize(): number {
    return fstatSync(this.open()).size;
  }

  flush(): void {
    this.open();
    flushes.set(this.path, (flushes.get(this.path) ?? 0) + 1);
  }

  close(): void {
    if (this.fd === null) return;
    closeSync(this.fd);
    this.fd = null;
    open.delete(this.path);
  }
}

class File implements FileHandle {
  readonly kind = "file";
  constructor(private readonly path: string) {}

  async createSyncAccessHandle(): Promise<SyncAccessHandle> {
    if (open.has(this.path)) throw thrown("NoModificationAllowedError", `${this.path} has an access handle open on it already`);
    return new Handle(this.path);
  }
}

/** A directory of OPFS, on disk at `path`. */
export class Directory implements DirectoryHandle {
  readonly kind = "directory";
  constructor(readonly path: string) {}

  async getDirectoryHandle(name: string, options: { create?: boolean } = {}): Promise<DirectoryHandle> {
    const path = join(this.path, name);
    if (options.create) mkdirSync(path, { recursive: true });
    else if (!statSync(path, { throwIfNoEntry: false })?.isDirectory()) throw thrown("NotFoundError", `no directory ${name}`);
    return new Directory(path);
  }

  async getFileHandle(name: string, options: { create?: boolean } = {}): Promise<FileHandle> {
    const path = join(this.path, name);
    if (options.create) closeSync(openSync(path, "a"));
    else if (!statSync(path, { throwIfNoEntry: false })?.isFile()) throw thrown("NotFoundError", `no file ${name}`);
    return new File(path);
  }

  async *entries(): AsyncIterable<[string, FileHandle | DirectoryHandle]> {
    for (const entry of readdirSync(this.path, { withFileTypes: true })) {
      const path = join(this.path, entry.name);
      yield [entry.name, entry.isDirectory() ? new Directory(path) : new File(path)];
    }
  }
}

/** The browser's locks, in this process: each held until its holder lets it go. */
export class FakeLocks implements Locks {
  private readonly held = new Set<string>();

  async request(name: string, _options: { ifAvailable: true }, granted: (lock: unknown) => Promise<unknown>): Promise<unknown> {
    if (this.held.has(name)) return granted(null);
    this.held.add(name);
    try {
      return await granted({ name });
    } finally {
      this.held.delete(name);
    }
  }

  /** Lets go of every lock, as a page closed lets go of its own. */
  crash(): void {
    this.held.clear();
  }
}
