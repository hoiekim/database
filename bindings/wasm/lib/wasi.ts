// WASI (`wasi_snapshot_preview1`) for the module in a browser, which has
// none: the calls the module makes (`src/lib.rs`, built for
// `wasm32-wasip1`), answered from a `Tree` (`tree.ts`) mounted where the
// module looks for its directory, as Node's WASI answers them from a
// directory on disk. Only what the module imports is here: files and
// directories, the clocks, randomness, and stdout and stderr. A call the
// module does not make is not offered, and instantiating a module that
// asks for one fails.

import { type DirectoryNode, Errno, type FileNode, Refused, type Tree } from "./tree.js";

const FILETYPE_CHARACTER_DEVICE = 2;
const FILETYPE_DIRECTORY = 3;
const FILETYPE_REGULAR_FILE = 4;

const OFLAGS_CREAT = 1;
const OFLAGS_DIRECTORY = 2;
const OFLAGS_EXCL = 4;
const OFLAGS_TRUNC = 8;

const FDFLAGS_APPEND = 1;

/** The right to write to a descriptor, which no directory is opened with. */
const RIGHTS_FD_WRITE = 1n << 6n;
/** Every right: the module is not held to fewer than the call asked for. */
const RIGHTS_ALL = (1n << 30n) - 1n;

const WHENCE_SET = 0;
const WHENCE_CUR = 1;
const WHENCE_END = 2;

const CLOCK_REALTIME = 0;
const SUBSCRIPTION_CLOCK_ABSTIME = 1;
const EVENTTYPE_CLOCK = 0;

/** The largest file: what a JavaScript number holds exactly. */
const LARGEST = Number.MAX_SAFE_INTEGER;

/** The module's `proc_exit`: thrown out of the call it was made in. */
export class Exit extends Error {
  constructor(readonly code: number) {
    super(`the module exited with ${code}`);
  }
}

type Descriptor =
  | { kind: "stdio"; fd: number }
  | { kind: "directory"; node: DirectoryNode; preopen: string | null; listing?: string[] }
  | { kind: "file"; node: FileNode; position: number; append: boolean };

/** What the module's memory is, as the calls need it. */
interface Memory {
  readonly buffer: ArrayBuffer;
}

export interface Options {
  /** Where the module finds the tree's root: `/data`. */
  mount: string;
  /** Where the module's stdout (1) and stderr (2) go, a line at a time. By default, the console. */
  print?: (fd: number, line: string) => void;
}

export class Wasi {
  private memory: Memory | null = null;
  private readonly descriptors = new Map<number, Descriptor>();
  private readonly print: (fd: number, line: string) => void;
  /** What was written to stdout and stderr since its last whole line. */
  private readonly lines = new Map<number, { decoder: InstanceType<typeof TextDecoder>; text: string }>();

  constructor(
    private readonly tree: Tree,
    private readonly options: Options,
  ) {
    this.print = options.print ?? ((fd, line) => (fd === 2 ? console.error(line) : console.log(line)));
    for (const fd of [0, 1, 2]) this.descriptors.set(fd, { kind: "stdio", fd });
    this.descriptors.set(3, { kind: "directory", node: tree.root, preopen: options.mount });
  }

  /** Called with the instance before the module is first called: the memory the calls read and write. */
  initialize(instance: { exports: Record<string, unknown> }): void {
    this.memory = instance.exports.memory as Memory;
    const initialize = instance.exports._initialize;
    if (typeof initialize === "function") (initialize as () => void)();
  }

  private view(): DataView {
    return new DataView(this.memory!.buffer);
  }

  private bytes(ptr: number, len: number): Uint8Array {
    return new Uint8Array(this.memory!.buffer, ptr, len);
  }

  private text(ptr: number, len: number): string {
    // Copied: a decoder may not read shared memory.
    return new TextDecoder("utf-8", { fatal: true }).decode(this.bytes(ptr, len).slice());
  }

  private descriptor(fd: number): Descriptor {
    const descriptor = this.descriptors.get(fd);
    if (descriptor === undefined) throw new Refused(Errno.BADF);
    return descriptor;
  }

  private file(fd: number): Descriptor & { kind: "file" } {
    const descriptor = this.descriptor(fd);
    if (descriptor.kind === "directory") throw new Refused(Errno.ISDIR);
    if (descriptor.kind !== "file") throw new Refused(Errno.BADF);
    return descriptor;
  }

  private directory(fd: number): Descriptor & { kind: "directory" } {
    const descriptor = this.descriptor(fd);
    if (descriptor.kind !== "directory") throw new Refused(Errno.NOTDIR);
    return descriptor;
  }

  /** The lowest number free, from 4 up (0 to 2 are stdio, 3 the tree). */
  private add(descriptor: Descriptor): number {
    let fd = 4;
    while (this.descriptors.has(fd)) fd++;
    this.descriptors.set(fd, descriptor);
    return fd;
  }

  private find(fd: number, ptr: number, len: number) {
    return this.tree.find(this.directory(fd).node, this.text(ptr, len));
  }

  /** `filestat` at `out`: 64 bytes. */
  private stat(out: number, ino: bigint, filetype: number, size: number): void {
    const view = this.view();
    for (let i = 0; i < 64; i += 8) view.setBigUint64(out + i, 0n, true);
    view.setBigUint64(out, 1n, true); // dev
    view.setBigUint64(out + 8, ino, true);
    view.setUint8(out + 16, filetype);
    view.setBigUint64(out + 24, 1n, true); // nlink
    view.setBigUint64(out + 32, BigInt(size), true);
  }

  private written(fd: number, bytes: Uint8Array): void {
    let line = this.lines.get(fd);
    if (line === undefined) this.lines.set(fd, (line = { decoder: new TextDecoder(), text: "" }));
    line.text += line.decoder.decode(bytes, { stream: true });
    let end: number;
    while ((end = line.text.indexOf("\n")) >= 0) {
      this.print(fd, line.text.slice(0, end));
      line.text = line.text.slice(end + 1);
    }
  }

  /** The import object to instantiate the module with. */
  imports(): Record<string, Record<string, unknown>> {
    const calls: Record<string, (...args: never[]) => number> = {
      environ_get: () => 0,
      environ_sizes_get: (count: number, size: number) => {
        this.view().setUint32(count, 0, true);
        this.view().setUint32(size, 0, true);
        return 0;
      },

      clock_time_get: (id: number, _precision: bigint, out: number) => {
        this.view().setBigUint64(out, now(id), true);
        return 0;
      },

      random_get: (ptr: number, len: number) => {
        // At most 65536 bytes a call, as the Web Crypto API allows.
        for (let at = 0; at < len; at += 65536) {
          const chunk = new Uint8Array(Math.min(65536, len - at));
          crypto.getRandomValues(chunk);
          this.bytes(ptr + at, chunk.length).set(chunk);
        }
        return 0;
      },

      proc_exit: (code: number) => {
        throw new Exit(code);
      },

      // The module sleeps only for a clock: it reads nothing it waits on.
      poll_oneoff: (subscriptions: number, events: number, n: number, written: number) => {
        const view = this.view();
        let soonest = Infinity;
        const clocks: { userdata: bigint; deadline: number }[] = [];
        const ready: { userdata: bigint; type: number }[] = [];
        for (let i = 0; i < n; i++) {
          const at = subscriptions + i * 48;
          const userdata = view.getBigUint64(at, true);
          const type = view.getUint8(at + 8);
          if (type !== EVENTTYPE_CLOCK) {
            ready.push({ userdata, type });
            continue;
          }
          const clock = view.getUint32(at + 16, true);
          const timeout = view.getBigUint64(at + 24, true);
          const absolute = (view.getUint16(at + 40, true) & SUBSCRIPTION_CLOCK_ABSTIME) !== 0;
          const ms = Number(absolute ? timeout - now(clock) : timeout) / 1e6;
          const deadline = performance.now() + Math.max(0, ms);
          clocks.push({ userdata, deadline });
          soonest = Math.min(soonest, deadline);
        }
        if (ready.length === 0 && soonest !== Infinity) sleep(soonest - performance.now());
        const at = performance.now();
        for (const clock of clocks) if (clock.deadline <= at) ready.push({ userdata: clock.userdata, type: EVENTTYPE_CLOCK });
        ready.forEach((event, i) => {
          const out = events + i * 32;
          for (let b = 0; b < 32; b += 8) view.setBigUint64(out + b, 0n, true);
          view.setBigUint64(out, event.userdata, true);
          view.setUint8(out + 10, event.type);
        });
        view.setUint32(written, ready.length, true);
        return 0;
      },

      fd_prestat_get: (fd: number, out: number) => {
        const descriptor = this.descriptor(fd);
        if (descriptor.kind !== "directory" || descriptor.preopen === null) return Errno.BADF;
        this.view().setUint8(out, 0);
        this.view().setUint32(out + 4, new TextEncoder().encode(descriptor.preopen).length, true);
        return 0;
      },

      fd_prestat_dir_name: (fd: number, ptr: number, len: number) => {
        const descriptor = this.descriptor(fd);
        if (descriptor.kind !== "directory" || descriptor.preopen === null) return Errno.BADF;
        const name = new TextEncoder().encode(descriptor.preopen);
        if (len < name.length) return Errno.INVAL;
        this.bytes(ptr, name.length).set(name);
        return 0;
      },

      fd_fdstat_get: (fd: number, out: number) => {
        const descriptor = this.descriptor(fd);
        const view = this.view();
        const filetype = descriptor.kind === "stdio" ? FILETYPE_CHARACTER_DEVICE : descriptor.kind === "directory" ? FILETYPE_DIRECTORY : FILETYPE_REGULAR_FILE;
        view.setUint8(out, filetype);
        view.setUint16(out + 2, descriptor.kind === "file" && descriptor.append ? FDFLAGS_APPEND : 0, true);
        view.setBigUint64(out + 8, RIGHTS_ALL, true);
        view.setBigUint64(out + 16, RIGHTS_ALL, true);
        return 0;
      },

      fd_filestat_get: (fd: number, out: number) => {
        const descriptor = this.descriptor(fd);
        if (descriptor.kind === "stdio") this.stat(out, 0n, FILETYPE_CHARACTER_DEVICE, 0);
        else if (descriptor.kind === "directory") this.stat(out, descriptor.node.ino, FILETYPE_DIRECTORY, 0);
        else this.stat(out, descriptor.node.ino, FILETYPE_REGULAR_FILE, descriptor.node.contents.size());
        return 0;
      },

      fd_filestat_set_size: (fd: number, size: bigint) => {
        const { node } = this.file(fd);
        // A size is unsigned, and one of 2^63 or more comes in below 0.
        if (size < 0n || size > BigInt(LARGEST)) return Errno.FBIG;
        node.contents.resize(Number(size));
        return 0;
      },

      fd_close: (fd: number) => {
        const descriptor = this.descriptor(fd);
        this.descriptors.delete(fd);
        if (descriptor.kind === "file") this.tree.closed(descriptor.node);
        return 0;
      },

      fd_read: (fd: number, iovs: number, n: number, read: number) => {
        const descriptor = this.descriptor(fd);
        let total = 0;
        if (descriptor.kind === "file") {
          const view = this.view();
          for (let i = 0; i < n; i++) {
            const into = this.bytes(view.getUint32(iovs + i * 8, true), view.getUint32(iovs + i * 8 + 4, true));
            const got = descriptor.node.contents.read(into, descriptor.position);
            descriptor.position += got;
            total += got;
            if (got < into.length) break;
          }
        } else if (descriptor.kind === "directory") {
          return Errno.ISDIR;
        }
        // stdin is empty.
        this.view().setUint32(read, total, true);
        return 0;
      },

      fd_write: (fd: number, iovs: number, n: number, wrote: number) => {
        const descriptor = this.descriptor(fd);
        const view = this.view();
        let total = 0;
        for (let i = 0; i < n; i++) {
          // Copied out of the module's memory before anything is called that could grow it.
          const bytes = this.bytes(view.getUint32(iovs + i * 8, true), view.getUint32(iovs + i * 8 + 4, true)).slice();
          if (descriptor.kind === "stdio") {
            if (descriptor.fd === 0) return Errno.BADF;
            this.written(descriptor.fd, bytes);
          } else if (descriptor.kind === "file") {
            if (descriptor.append) descriptor.position = descriptor.node.contents.size();
            if (descriptor.position + bytes.length > LARGEST) return Errno.FBIG;
            descriptor.node.contents.write(bytes, descriptor.position);
            descriptor.position += bytes.length;
          } else {
            return Errno.ISDIR;
          }
          total += bytes.length;
        }
        this.view().setUint32(wrote, total, true);
        return 0;
      },

      fd_seek: (fd: number, offset: bigint, whence: number, out: number) => {
        const descriptor = this.descriptor(fd);
        if (descriptor.kind === "stdio") return Errno.NOTSUP;
        if (descriptor.kind === "directory") return Errno.ISDIR;
        const from = whence === WHENCE_SET ? 0 : whence === WHENCE_CUR ? descriptor.position : whence === WHENCE_END ? descriptor.node.contents.size() : NaN;
        if (Number.isNaN(from)) return Errno.INVAL;
        const to = BigInt(from) + offset;
        if (to < 0n) return Errno.INVAL;
        if (to > BigInt(LARGEST)) return Errno.FBIG;
        descriptor.position = Number(to);
        this.view().setBigUint64(out, to, true);
        return 0;
      },

      fd_sync: (fd: number) => {
        const descriptor = this.descriptor(fd);
        // A directory: the store keeps each change to the tree as it is
        // made, before the call that made it returns.
        if (descriptor.kind === "file") descriptor.node.contents.sync();
        return 0;
      },

      fd_readdir: (fd: number, buf: number, len: number, signed: bigint, used: number) => {
        // A cookie is unsigned, and one of 2^63 or more comes in below 0:
        // past every entry, as any larger than the listing is.
        const cookie = BigInt.asUintN(64, signed);
        const descriptor = this.directory(fd);
        const { node } = descriptor;
        // The names as they were when the listing began (cookie 0), so
        // that one removed while it is read moves no other: an entry
        // removed since is passed over, and one added is not listed.
        if (cookie === 0n || descriptor.listing === undefined) descriptor.listing = [...node.entries.keys()].sort();
        const names = descriptor.listing;
        const out = this.bytes(buf, len);
        let at = 0;
        for (let i = Number(cookie); i < names.length && at < len; i++) {
          const entry = node.entries.get(names[i]!);
          if (entry === undefined) continue;
          const name = new TextEncoder().encode(names[i]!);
          const dirent = new Uint8Array(24 + name.length);
          const view = new DataView(dirent.buffer);
          view.setBigUint64(0, BigInt(i + 1), true); // the cookie of the next
          view.setBigUint64(8, entry.ino, true);
          view.setUint32(16, name.length, true);
          view.setUint8(20, entry.kind === "directory" ? FILETYPE_DIRECTORY : FILETYPE_REGULAR_FILE);
          dirent.set(name, 24);
          // An entry that does not fit is cut, and the buffer full tells
          // the module to read again from it with a larger one.
          const n = Math.min(dirent.length, len - at);
          out.set(dirent.subarray(0, n), at);
          at += n;
        }
        this.view().setUint32(used, at, true);
        return 0;
      },

      path_filestat_get: (fd: number, _flags: number, ptr: number, len: number, out: number) => {
        const { node } = this.find(fd, ptr, len);
        if (node === undefined) return Errno.NOENT;
        if (node.kind === "directory") this.stat(out, node.ino, FILETYPE_DIRECTORY, 0);
        else this.stat(out, node.ino, FILETYPE_REGULAR_FILE, node.contents.size());
        return 0;
      },

      path_open: (fd: number, _dirflags: number, ptr: number, len: number, oflags: number, rights: bigint, _inheriting: bigint, fdflags: number, out: number) => {
        const found = this.find(fd, ptr, len);
        let { node } = found;
        if (node !== undefined) {
          if (oflags & OFLAGS_CREAT && oflags & OFLAGS_EXCL) return Errno.EXIST;
          if (node.kind === "directory") {
            if (rights & RIGHTS_FD_WRITE || oflags & OFLAGS_TRUNC) return Errno.ISDIR;
            this.view().setUint32(out, this.add({ kind: "directory", node, preopen: null }), true);
            return 0;
          }
          if (oflags & OFLAGS_DIRECTORY) return Errno.NOTDIR;
          if (oflags & OFLAGS_TRUNC) node.contents.resize(0);
        } else {
          if (!(oflags & OFLAGS_CREAT)) return Errno.NOENT;
          if (oflags & OFLAGS_DIRECTORY || found.parent === null) return Errno.INVAL;
          node = this.tree.createFile(found.parent, found.name);
        }
        node.opened++;
        this.view().setUint32(out, this.add({ kind: "file", node, position: 0, append: (fdflags & FDFLAGS_APPEND) !== 0 }), true);
        return 0;
      },

      path_create_directory: (fd: number, ptr: number, len: number) => {
        const found = this.find(fd, ptr, len);
        if (found.node !== undefined || found.parent === null) return Errno.EXIST;
        this.tree.createDirectory(found.parent, found.name);
        return 0;
      },

      path_remove_directory: (fd: number, ptr: number, len: number) => {
        const found = this.find(fd, ptr, len);
        if (found.node === undefined) return Errno.NOENT;
        if (found.node.kind !== "directory") return Errno.NOTDIR;
        if (found.parent === null) return Errno.BUSY;
        if (found.node.entries.size > 0) return Errno.NOTEMPTY;
        this.tree.remove(found.parent, found.name);
        return 0;
      },

      path_unlink_file: (fd: number, ptr: number, len: number) => {
        const found = this.find(fd, ptr, len);
        if (found.node === undefined) return Errno.NOENT;
        if (found.node.kind === "directory" || found.parent === null) return Errno.ISDIR;
        this.tree.remove(found.parent, found.name);
        return 0;
      },

      path_rename: (fd: number, fromPtr: number, fromLen: number, toFd: number, toPtr: number, toLen: number) => {
        const from = this.find(fd, fromPtr, fromLen);
        const to = this.find(toFd, toPtr, toLen);
        if (from.node === undefined) return Errno.NOENT;
        if (from.parent === null || to.parent === null) return Errno.BUSY;
        if (to.node === from.node) return 0;
        if (to.node !== undefined) {
          if (from.node.kind === "file" && to.node.kind === "directory") return Errno.ISDIR;
          if (from.node.kind === "directory" && to.node.kind === "file") return Errno.NOTDIR;
          if (to.node.kind === "directory" && to.node.entries.size > 0) return Errno.NOTEMPTY;
        }
        // Not into itself.
        if (from.node.kind === "directory" && from.node.holds(to.parent)) return Errno.INVAL;
        this.tree.rename(from.parent, from.name, to.parent, to.name);
        return 0;
      },
    };

    const wrapped: Record<string, unknown> = {};
    for (const [name, call] of Object.entries(calls)) {
      wrapped[name] = (...args: never[]): number => {
        try {
          return call(...args);
        } catch (e) {
          if (e instanceof Exit) throw e;
          return errno(e);
        }
      };
    }
    return { wasi_snapshot_preview1: wrapped };
  }
}

/** WASI's code for what a call threw. */
function errno(e: unknown): number {
  if (e instanceof Refused) return e.errno;
  // What a store's storage throws: a `DOMException` in a browser.
  const name = (e as { name?: unknown } | null)?.name;
  if (name === "QuotaExceededError") return Errno.NOSPC;
  if (name === "NoModificationAllowedError" || name === "NotAllowedError") return Errno.ACCES;
  if (e instanceof TypeError || e instanceof RangeError) return Errno.INVAL;
  return Errno.IO;
}

/** The time of `clock`, in nanoseconds: the wall clock, or one that only goes forward. */
function now(clock: number): bigint {
  const ms = clock === CLOCK_REALTIME ? performance.timeOrigin + performance.now() : performance.now();
  return BigInt(Math.round(ms * 1e6));
}

/**
 * Waits `ms` on this thread, which nothing else runs on while the module
 * is in a call: by `Atomics.wait` where shared memory is allowed (a
 * worker of a page that is cross-origin isolated), and otherwise by
 * looking at the clock until it is time.
 */
function sleep(ms: number): void {
  if (!(ms > 0)) return;
  if (typeof SharedArrayBuffer === "function") {
    try {
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
      return;
    } catch {
      // A thread that may not wait: a page's main thread.
    }
  }
  const until = performance.now() + ms;
  while (performance.now() < until) {
    // Nothing to do but wait.
  }
}
