// A tree kept in the browser's origin private file system (OPFS), where it
// stays from one visit of the page to the next. The module reads and
// writes its files in calls that do not wait, and only a worker's
// synchronous access handles (`FileSystemSyncAccessHandle`) read and write
// OPFS that way; making a file, or a handle on one, is asynchronous. So
// the files of the tree are not OPFS's own files: each is a slot, a file
// of OPFS made ahead of time and kept open, whose header says which file
// of the tree it is, if any. Making a file of the tree takes a free slot
// and writes its header; giving one another name writes its header again;
// removing one writes a free header. More slots are made between the
// module's calls, while there are few free.
//
// A header is written in one of two places in the slot, the one not
// holding the last header, and with a number higher than every header
// written before it and a checksum: a header half written is passed over
// for the other place's. A rename over a file is the renamed file's header
// written, and then the replaced file's freed: a stop between the two
// leaves both with the name, and the one with the higher number has it.
// Every header is flushed before the call that wrote it returns.

import { type Contents, Errno, type Kept, Refused, type Store } from "./tree.js";

// What is used of OPFS, which the types of Node 22 do not describe.

export interface SyncAccessHandle {
  read(into: Uint8Array, options: { at: number }): number;
  write(bytes: Uint8Array, options: { at: number }): number;
  truncate(size: number): void;
  getSize(): number;
  flush(): void;
  close(): void;
}

export interface FileHandle {
  readonly kind: "file";
  createSyncAccessHandle(): Promise<SyncAccessHandle>;
}

export interface DirectoryHandle {
  readonly kind: "directory";
  getDirectoryHandle(name: string, options?: { create?: boolean }): Promise<DirectoryHandle>;
  getFileHandle(name: string, options?: { create?: boolean }): Promise<FileHandle>;
  entries(): AsyncIterable<[string, FileHandle | DirectoryHandle]>;
}

/** A slot's name in the directory: its number, then this. */
const SLOT = ".slot";
/** Where a header is: one of two places, each this long. */
const HEADER = 512;
/** Where the file of the tree begins in a slot. */
const DATA = 4096;
const MAGIC = new TextEncoder().encode("HOIEDBS1");
/** Where a header's path begins. */
const PATH_AT = 24;
/** Where a header's checksum is: its last four bytes. */
const CHECKSUM_AT = HEADER - 4;
/** The longest path a header holds, in bytes. */
export const LONGEST_PATH = CHECKSUM_AT - PATH_AT;

const FREE = 0;
const FILE = 1;
const DIRECTORY = 2;

/**
 * Fewer free slots than this, or than there are files and directories,
 * and more are made: a checkpoint of every database, at a close, makes a
 * file for each in one call.
 */
const FEWEST_FREE = 16;

/** One slot: a file of OPFS, open, that is a file or directory of the tree or free. */
class Slot implements Kept {
  contents: SlotContents | null = null;
  constructor(
    readonly number: number,
    readonly handle: SyncAccessHandle,
    /** Which of the two places holds its last header. */
    public place: 0 | 1,
    public kind: number,
    public path: string,
    /** The number of its last header. */
    public written: bigint,
  ) {}
}

/** A file of the tree: the bytes of its slot after `DATA`. */
class SlotContents implements Contents {
  constructor(private readonly handle: SyncAccessHandle) {}

  size(): number {
    return this.handle.getSize() - DATA;
  }

  read(into: Uint8Array, at: number): number {
    if (at >= this.size() || into.length === 0) return 0;
    return this.handle.read(into, { at: DATA + at });
  }

  write(bytes: Uint8Array, at: number): void {
    // A gap past the end is zeros.
    if (at > this.size()) this.handle.truncate(DATA + at);
    let done = 0;
    while (done < bytes.length) {
      const n = this.handle.write(bytes.subarray(done), { at: DATA + at + done });
      if (n <= 0) throw new Refused(Errno.IO, "a write to the origin private file system wrote nothing");
      done += n;
    }
  }

  resize(size: number): void {
    this.handle.truncate(DATA + size);
  }

  sync(): void {
    this.handle.flush();
  }
}

/** What one of a slot's two places holds, if it holds a whole header. */
function header(bytes: Uint8Array): { kind: number; path: string; written: bigint } | null {
  if (!MAGIC.every((b, i) => bytes[i] === b)) return null;
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  if (view.getUint32(CHECKSUM_AT, true) !== crc32(bytes.subarray(0, CHECKSUM_AT))) return null;
  const length = view.getUint32(20, true);
  if (length > LONGEST_PATH) return null;
  const kind = view.getUint8(16);
  if (kind !== FREE && kind !== FILE && kind !== DIRECTORY) return null;
  const path = new TextDecoder().decode(bytes.subarray(PATH_AT, PATH_AT + length));
  return { kind, path, written: view.getBigUint64(8, true) };
}

export class OpfsStore implements Store {
  /** Every slot, by number. */
  private readonly slots = new Map<number, Slot>();
  /** The slots free to be taken. */
  private readonly free: Slot[] = [];
  /** Free slots that could not be brought to their size for want of room: tried again before any is made. */
  private readonly stunted: Slot[] = [];
  /** The number of the last header written. */
  private written = 0n;
  /** More slots being made. */
  private making: Promise<void> | null = null;
  /** Why the last slots could not be made, if they could not. */
  private failed: unknown = null;
  private closed = false;

  private constructor(private readonly directory: DirectoryHandle) {}

  /**
   * The store of `directory`, and what is kept in it: a handle is taken
   * on every slot there, which no other page or worker can take while
   * this store is open. Free slots are made if there are few.
   */
  static async open(directory: DirectoryHandle): Promise<{ store: OpfsStore; entries: { path: string; kept: Kept }[] }> {
    const store = new OpfsStore(directory);
    try {
      const found: { number: number; handle: FileHandle }[] = [];
      for await (const [name, handle] of directory.entries()) {
        const number = slotNumber(name);
        if (number !== null && handle.kind === "file") found.push({ number, handle });
      }
      found.sort((a, b) => a.number - b.number);
      for (const { number, handle } of found) await store.load(number, await handle.createSyncAccessHandle());
      // A path in two slots: a stop came between a rename's two headers,
      // and the later header has it.
      const named = new Map<string, Slot>();
      for (const slot of store.slots.values()) {
        if (slot.kind === FREE) continue;
        const other = named.get(slot.path);
        if (other === undefined) {
          named.set(slot.path, slot);
          continue;
        }
        const [kept, lost] = slot.written > other.written ? [slot, other] : [other, slot];
        named.set(slot.path, kept);
        store.writeHeader(lost, FREE, "");
      }
      for (const slot of store.slots.values()) {
        if (slot.kind === FREE) {
          // What a file freed before a stop left behind. One that cannot
          // be brought to its size (no room for it) is left unused.
          try {
            if (slot.handle.getSize() !== DATA) slot.handle.truncate(DATA);
          } catch {
            store.stunted.push(slot);
            continue;
          }
          store.free.push(slot);
        } else if (slot.kind === FILE) {
          slot.contents = new SlotContents(slot.handle);
        }
      }
      await store.reserve();
      // A browser whose handles are not synchronous, found by a slot made
      // in a new directory: refused now. A slot not made for want of room
      // is not: what is kept can still be read, and dropped.
      if (store.failed instanceof NotSynchronous) throw store.failed;
      return { store, entries: [...named.values()].map((slot) => ({ path: slot.path, kept: slot })) };
    } catch (e) {
      store.closeNow();
      throw e;
    }
  }

  private async load(number: number, handle: SyncAccessHandle): Promise<void> {
    // Browsers that made these handles' methods asynchronous (Chrome
    // before 108) could not be written to as the module writes.
    if (typeof (handle.getSize() as unknown) !== "number") {
      void handle.close();
      throw notSynchronous();
    }
    const places = new Uint8Array(2 * HEADER);
    handle.read(places, { at: 0 });
    const first = header(places.subarray(0, HEADER));
    const second = header(places.subarray(HEADER));
    const place: 0 | 1 = second !== null && (first === null || second.written > first.written) ? 1 : 0;
    const last = place === 1 ? second! : first;
    // A slot with no whole header is one whose making was stopped: free.
    const slot = new Slot(number, handle, place, last?.kind ?? FREE, last?.path ?? "", last?.written ?? 0n);
    if (slot.written > this.written) this.written = slot.written;
    this.slots.set(number, slot);
  }

  /** Writes a slot's next header, in the place its last is not, and flushes it. */
  private writeHeader(slot: Slot, kind: number, path: string): void {
    const name = new TextEncoder().encode(path);
    if (name.length > LONGEST_PATH) throw new Refused(Errno.NAMETOOLONG, `${path} is longer than the ${LONGEST_PATH} bytes a path may be here`);
    const bytes = new Uint8Array(HEADER);
    const view = new DataView(bytes.buffer);
    bytes.set(MAGIC, 0);
    const written = this.written + 1n;
    view.setBigUint64(8, written, true);
    view.setUint8(16, kind);
    view.setUint32(20, name.length, true);
    bytes.set(name, PATH_AT);
    view.setUint32(CHECKSUM_AT, crc32(bytes.subarray(0, CHECKSUM_AT)), true);
    const place = slot.place === 0 ? 1 : 0;
    if (slot.handle.write(bytes, { at: place * HEADER }) !== HEADER) throw new Refused(Errno.IO, "a slot's header was not written whole");
    slot.handle.flush();
    this.written = written;
    slot.place = place;
    slot.kind = kind;
    slot.path = path;
    slot.written = written;
  }

  /**
   * Makes free slots, if there are fewer than there should be: `null` if
   * there are enough, or what resolves when they are made. Called between
   * the module's calls, since a slot cannot be made in one.
   */
  reserve(): Promise<void> | null {
    if (this.free.length >= this.fewest() || this.closed) return null;
    this.making ??= this.make().finally(() => {
      this.making = null;
    });
    return this.making;
  }

  private async make(): Promise<void> {
    try {
      // Those left short first, so that a directory opened while there is
      // no room makes no more files than it had.
      while (this.stunted.length > 0) {
        this.stunted[0]!.handle.truncate(DATA);
        this.free.push(this.stunted.shift()!);
      }
      let next = Math.max(0, ...this.slots.keys()) + 1;
      // Made beyond the fewest, so that a few made between calls keep up.
      const made = this.fewest() + FEWEST_FREE;
      while (this.free.length < made && !this.closed) {
        const number = next++;
        const handle = await (await this.directory.getFileHandle(`${number}${SLOT}`, { create: true })).createSyncAccessHandle();
        if (this.closed) {
          handle.close();
          return;
        }
        if (typeof (handle.getSize() as unknown) !== "number") {
          void handle.close();
          throw notSynchronous();
        }
        const slot = new Slot(number, handle, 1, FREE, "", 0n);
        try {
          // Where the origin's storage is full, it is growing the file
          // that fails: the file is left, with no header, free to be
          // made again.
          handle.truncate(DATA);
          this.writeHeader(slot, FREE, "");
        } catch (e) {
          handle.close();
          throw e;
        }
        this.slots.set(number, slot);
        this.free.push(slot);
      }
      this.failed = null;
    } catch (e) {
      // Told when a slot is next wanted and none is free.
      this.failed = e;
    }
  }

  /** The fewest free slots there should be. */
  private fewest(): number {
    let used = 0;
    for (const slot of this.slots.values()) if (slot.kind !== FREE) used++;
    return Math.max(FEWEST_FREE, used);
  }

  /** Whether `path` has anything of the tree in it. */
  private holdsAny(path: string): boolean {
    const within = `${path}/`;
    for (const slot of this.slots.values()) if (slot.kind !== FREE && slot.path.startsWith(within)) return true;
    return false;
  }

  create(path: string, kind: "file" | "directory"): Kept {
    if (new TextEncoder().encode(path).length > LONGEST_PATH) throw new Refused(Errno.NAMETOOLONG, `${path} is longer than the ${LONGEST_PATH} bytes a path may be here`);
    const slot = this.free.pop();
    if (slot === undefined) {
      const why = this.failed instanceof Error ? `: ${this.failed.message}` : "";
      void this.reserve();
      throw new Refused(Errno.NOSPC, `no free slot for ${path} in the origin private file system${why}`);
    }
    try {
      this.writeHeader(slot, kind === "file" ? FILE : DIRECTORY, path);
    } catch (e) {
      this.free.push(slot);
      throw e;
    }
    slot.contents = kind === "file" ? new SlotContents(slot.handle) : null;
    // Free slots are made again once the module's call returns.
    if (this.free.length < this.fewest()) queueMicrotask(() => void this.reserve());
    return slot;
  }

  move(kept: Kept, to: string, replaced: Kept | null): void {
    const slot = kept as Slot;
    // A directory's files each have its path in their headers: it is
    // moved only while it holds none.
    if (slot.kind === DIRECTORY && this.holdsAny(slot.path)) throw new Refused(Errno.NOTSUP, `${slot.path} holds files, and a directory that holds any is not renamed here`);
    this.writeHeader(slot, slot.kind, to);
    if (replaced !== null) this.remove(replaced);
  }

  remove(kept: Kept): void {
    const slot = kept as Slot;
    const directory = slot.kind === DIRECTORY;
    this.writeHeader(slot, FREE, "");
    // A file's slot is free once no descriptor is open on it (`forget`);
    // a directory's has nothing open on it.
    if (directory) this.free.push(slot);
  }

  forget(kept: Kept): void {
    const slot = kept as Slot;
    slot.contents = null;
    slot.handle.truncate(DATA);
    this.free.push(slot);
  }

  /**
   * Lets go of every slot, for another page or worker to take: what
   * resolves once slots being made are let go of too.
   */
  async close(): Promise<void> {
    this.closeNow();
    // A slot being made is let go of as soon as it is (`make`).
    await this.making;
  }

  /** `close`, without waiting for slots being made. */
  closeNow(): void {
    this.closed = true;
    for (const slot of this.slots.values()) {
      try {
        slot.handle.flush();
        slot.handle.close();
      } catch {
        // Closed already.
      }
    }
  }
}

class NotSynchronous extends Error {}

function notSynchronous(): Error {
  return new NotSynchronous("this browser's access handles to the origin private file system are not synchronous: open the directory with { storage: \"memory\" }");
}

function slotNumber(name: string): number | null {
  if (!name.endsWith(SLOT)) return null;
  const digits = name.slice(0, -SLOT.length);
  return /^[1-9][0-9]{0,8}$/.test(digits) ? Number(digits) : null;
}

let table: Uint32Array | null = null;

/** CRC-32 (IEEE), as zlib computes it. */
export function crc32(bytes: Uint8Array): number {
  if (table === null) {
    table = new Uint32Array(256);
    for (let n = 0; n < 256; n++) {
      let c = n;
      for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
      table[n] = c >>> 0;
    }
  }
  let crc = 0xffffffff;
  for (const byte of bytes) crc = table[(crc ^ byte) & 0xff]! ^ (crc >>> 8);
  return (crc ^ 0xffffffff) >>> 0;
}
