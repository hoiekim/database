// The package's own WASI, which the module runs on in a browser, called as
// the module calls it: by numbers, in a memory of its own.

import assert from "node:assert/strict";
import { test } from "node:test";

import { MemoryStore, Tree } from "../lib/tree.js";
import { Wasi } from "../lib/wasi.js";

declare const WebAssembly: { Memory: new (descriptor: { initial: number }) => { buffer: ArrayBuffer } };

const ESUCCESS = 0;
const EBADF = 8;
const EEXIST = 20;
const EFBIG = 22;
const EISDIR = 31;
const ENOENT = 44;
const ENOTDIR = 54;
const ENOTEMPTY = 55;
const ENOTCAPABLE = 76;

const CREAT = 1;
const DIRECTORY = 2;
const EXCL = 4;
const READ = 1n << 1n;
const WRITE = 1n << 6n;

type Calls = Record<string, (...args: (number | bigint)[]) => number>;

/** A WASI on a tree in memory, with what calls it as the module would. */
function wasi() {
  const memory = new WebAssembly.Memory({ initial: 1 });
  const system = new Wasi(new Tree(new MemoryStore()), { mount: "/data" });
  system.initialize({ exports: { memory } });
  const calls = system.imports().wasi_snapshot_preview1 as unknown as Calls;
  const view = () => new DataView(memory.buffer);
  const bytes = () => new Uint8Array(memory.buffer);
  let free = 1024;
  /** `text` put in the memory: where it is, and its length. */
  const put = (text: string | Uint8Array): [number, number] => {
    const encoded = typeof text === "string" ? new TextEncoder().encode(text) : text;
    const at = free;
    bytes().set(encoded, at);
    free += encoded.length + 8;
    return [at, encoded.length];
  };
  const OUT = 64;
  const open = (path: string, oflags = 0, rights = READ | WRITE): number | { errno: number } => {
    const errno = calls.path_open!(3, 0, ...put(path), oflags, rights, 0n, 0, OUT);
    return errno === ESUCCESS ? view().getUint32(OUT, true) : { errno };
  };
  const write = (fd: number, text: string): number => {
    const [at, length] = put(text);
    view().setUint32(16, at, true);
    view().setUint32(20, length, true);
    return calls.fd_write!(fd, 16, 1, OUT);
  };
  const read = (fd: number, length: number): string => {
    const at = free;
    free += length;
    view().setUint32(16, at, true);
    view().setUint32(20, length, true);
    assert.equal(calls.fd_read!(fd, 16, 1, OUT), ESUCCESS);
    return new TextDecoder().decode(bytes().slice(at, at + view().getUint32(OUT, true)));
  };
  return { calls, view, put, open, write, read, OUT };
}

test("a file unlinked while it is open is read and written until it is closed", () => {
  const { calls, put, open, write, read } = wasi();
  const fd = open("a", CREAT);
  assert.equal(typeof fd, "number");
  assert.equal(write(fd as number, "kept"), ESUCCESS);
  assert.equal(calls.path_unlink_file!(3, ...put("a")), ESUCCESS);
  assert.deepEqual(open("a"), { errno: ENOENT });
  assert.equal(calls.fd_seek!(fd as number, 0n, 0, 64), ESUCCESS);
  assert.equal(read(fd as number, 10), "kept");
  assert.equal(calls.fd_close!(fd as number), ESUCCESS);
  assert.equal(calls.fd_close!(fd as number), EBADF);
});

test("a path is refused that leaves the directory, or opens as what it is not", () => {
  const { calls, put, open } = wasi();
  assert.deepEqual(open("../a", CREAT), { errno: ENOTCAPABLE });
  assert.deepEqual(open("d/../../a", CREAT), { errno: ENOENT });
  assert.equal(calls.path_create_directory!(3, ...put("d")), ESUCCESS);
  assert.equal(calls.path_create_directory!(3, ...put("d")), EEXIST);
  assert.deepEqual(open("d/../../a", CREAT), { errno: ENOTCAPABLE });
  assert.deepEqual(open("d", 0, WRITE), { errno: EISDIR });
  assert.equal(typeof open("d", DIRECTORY, READ), "number");
  assert.equal(typeof open("d/f", CREAT), "number");
  assert.deepEqual(open("d/f", CREAT | EXCL), { errno: EEXIST });
  assert.deepEqual(open("d/f/g", CREAT), { errno: ENOTDIR });
  assert.equal(calls.path_remove_directory!(3, ...put("d")), ENOTEMPTY);
  assert.equal(calls.path_rename!(3, ...put("d"), 3, ...put("d/e")), 28);
});

test("a directory is read a part at a time, from where the last part stopped", () => {
  const { calls, view, open } = wasi();
  const names = ["one", "two", "three", "four"];
  for (const name of names) assert.equal(typeof open(name, CREAT), "number");
  const read: string[] = [];
  let cookie = 0n;
  // Room for one entry and a little of the next: the next is read again.
  const BUF = 4096;
  for (let tries = 0; tries < 20; tries++) {
    assert.equal(calls.fd_readdir!(3, BUF, 24 + 5 + 10, cookie, 64), ESUCCESS);
    const used = view().getUint32(64, true);
    if (used === 0) break;
    const length = view().getUint32(BUF + 16, true);
    if (used < 24 + length) {
      // Not even one whole entry: the buffer is too small for it.
      assert.fail(`an entry of ${length} bytes did not fit`);
    }
    read.push(new TextDecoder().decode(new Uint8Array(view().buffer, BUF + 24, length).slice()));
    cookie = view().getBigUint64(BUF, true);
  }
  assert.deepEqual(read.filter((name) => name !== "." && name !== "..").sort(), [...names].sort());
});

test("a directory read while its entries are removed lists every entry not removed", () => {
  const { calls, view, put, open } = wasi();
  for (const name of ["a", "b", "c", "d"]) assert.equal(typeof open(name, CREAT), "number");
  const read: string[] = [];
  let cookie = 0n;
  const BUF = 4096;
  for (let tries = 0; tries < 20; tries++) {
    assert.equal(calls.fd_readdir!(3, BUF, 24 + 1, cookie, 64), ESUCCESS);
    if (view().getUint32(64, true) === 0) break;
    const name = new TextDecoder().decode(new Uint8Array(view().buffer, BUF + 24, 1).slice());
    read.push(name);
    cookie = view().getBigUint64(BUF, true);
    // As a removal of the whole directory does: each entry as it is read.
    assert.equal(calls.path_unlink_file!(3, ...put(name)), ESUCCESS);
  }
  assert.deepEqual(read, ["a", "b", "c", "d"]);
});

test("a size or cookie of 2^63 or more, which comes in below 0, is taken as the large number it is", () => {
  const { calls, view, open, write, read } = wasi();
  const fd = open("a", CREAT) as number;
  assert.equal(write(fd, "kept"), ESUCCESS);
  // A u64 arrives from the module as a signed i64.
  for (const size of [-1n, -(1n << 63n)]) assert.equal(calls.fd_filestat_set_size!(fd, size), EFBIG);
  assert.equal(calls.fd_seek!(fd, 0n, 0, 64), ESUCCESS);
  assert.equal(read(fd, 10), "kept");
  // Past every entry: nothing is listed.
  for (const cookie of [-1n, -(1n << 63n)]) {
    view().setUint32(64, 999, true);
    assert.equal(calls.fd_readdir!(3, 4096, 256, cookie, 64), ESUCCESS);
    assert.equal(view().getUint32(64, true), 0);
  }
});
