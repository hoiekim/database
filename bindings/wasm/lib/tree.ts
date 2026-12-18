// The files the module sees in a browser: a tree of directories and files
// held here, whose every change a `Store` is told of before it is made, so
// that the store can keep it (`opfs.ts`) or not (`MemoryStore`). `wasi.ts`
// reads and changes the tree for the module, as Node's WASI does a
// directory on disk. Nothing here is Node's.

/** A code of WASI's `errno`, which a call of `wasi.ts` answers with. */
export const Errno = {
  ACCES: 2,
  BADF: 8,
  BUSY: 10,
  EXIST: 20,
  FBIG: 22,
  INVAL: 28,
  IO: 29,
  ISDIR: 31,
  NAMETOOLONG: 37,
  NOENT: 44,
  NOSPC: 51,
  NOSYS: 52,
  NOTDIR: 54,
  NOTEMPTY: 55,
  NOTSUP: 58,
  NOTCAPABLE: 76,
} as const;

/** A call refused, with WASI's code for why. */
export class Refused extends Error {
  constructor(
    readonly errno: number,
    why = `refused (errno ${errno})`,
  ) {
    super(why);
  }
}

/** The bytes of a file, wherever a store keeps them. */
export interface Contents {
  size(): number;
  /** Reads into `into` from `at`: how many bytes there were, fewer at the end of the file. */
  read(into: Uint8Array, at: number): number;
  /** Writes `bytes` at `at`, the file made longer if they go past its end, with zeros in any gap. */
  write(bytes: Uint8Array, at: number): void;
  /** Makes the file `size` bytes: cut, or made longer with zeros. */
  resize(size: number): void;
  /** Puts what was written where it stays, before this returns. */
  sync(): void;
}

/** What a store keeps for one directory or file of the tree: its own, opaque to the tree. */
export interface Kept {
  /** A file's bytes; `null` for a directory. */
  readonly contents: Contents | null;
}

/**
 * Where a tree is kept. Each change is asked of it before the tree makes
 * it, and a store that cannot make it throws (a `Refused`, or anything
 * else for `EIO`), and the tree is left as it was. Paths are from the
 * tree's root, without a leading `/`: `shop.db`, `archive/1`.
 */
export interface Store {
  /** A new file, or directory, at `path`, where nothing is. */
  create(path: string, kind: "file" | "directory"): Kept;
  /**
   * What is at `from` (an empty directory or a file) is at `to` now; and
   * `replaced`, what was at `to`, is gone, in the same step: a stop
   * between them leaves one name or the other, never both or neither.
   */
  move(kept: Kept, to: string, replaced: Kept | null): void;
  /** What is at `path` is gone from the tree; a file's bytes are still read and written until `forget`. */
  remove(kept: Kept): void;
  /** A file removed from the tree, with no descriptor open on it any more: its bytes may go. */
  forget(kept: Kept): void;
}

let inodes = 0n;

export class FileNode {
  readonly kind = "file";
  readonly ino = ++inodes;
  /** Descriptors open on it. */
  opened = 0;
  /** Whether it is in the tree: a file removed lives on while it is open. */
  linked = true;
  constructor(public kept: Kept) {}
  get contents(): Contents {
    return this.kept.contents!;
  }
}

export class DirectoryNode {
  readonly kind = "directory";
  readonly ino = ++inodes;
  readonly entries = new Map<string, Node>();
  constructor(
    public kept: Kept | null,
    public parent: DirectoryNode | null,
    public name: string,
  ) {}

  /** Its path from the root, as a store names it: "" for the root. */
  path(): string {
    return this.parent === null ? "" : join(this.parent.path(), this.name);
  }

  /** Whether it is `other`, or holds it however deep. */
  holds(other: DirectoryNode): boolean {
    for (let at: DirectoryNode | null = other; at !== null; at = at.parent) if (at === this) return true;
    return false;
  }
}

export type Node = FileNode | DirectoryNode;

function join(dir: string, name: string): string {
  return dir === "" ? name : `${dir}/${name}`;
}

/** Where a path leads: the directory it ends in and the name there, and what is there if anything. */
export interface Found {
  /** `null` when the path ends at a directory itself (`.`, `..`), not at a name in one. */
  parent: DirectoryNode | null;
  name: string;
  node: Node | undefined;
}

export class Tree {
  readonly root = new DirectoryNode(null, null, "");

  constructor(readonly store: Store) {}

  /**
   * A tree of what a store kept: `entries`, each a directory or a file
   * at its path. A directory a path goes through that is not among them
   * is made, and the store told of it.
   */
  static of(store: Store, entries: Iterable<{ path: string; kept: Kept }>): Tree {
    const tree = new Tree(store);
    // Shorter paths first: a directory before what is in it.
    const sorted = [...entries].sort((a, b) => depth(a.path) - depth(b.path) || (a.path < b.path ? -1 : 1));
    for (const { path, kept } of sorted) {
      const names = path.split("/");
      const name = names.pop()!;
      let dir = tree.root;
      for (let i = 0; i < names.length; i++) {
        const next = dir.entries.get(names[i]!);
        if (next?.kind === "directory") {
          dir = next;
        } else {
          // Kept, with no directory to be in: its directory is made again.
          const made = new DirectoryNode(store.create(names.slice(0, i + 1).join("/"), "directory"), dir, names[i]!);
          dir.entries.set(names[i]!, made);
          dir = made;
        }
      }
      dir.entries.set(name, kept.contents === null ? new DirectoryNode(kept, dir, name) : new FileNode(kept));
    }
    return tree;
  }

  /**
   * Where `path` leads from `from`: through directories that are there,
   * to its last name, which need not be. It cannot leave the tree.
   */
  find(from: DirectoryNode, path: string): Found {
    if (path === "" || path.includes("\0")) throw new Refused(Errno.NOENT);
    if (path.startsWith("/")) throw new Refused(Errno.NOTCAPABLE);
    const names = path.split("/").filter((name) => name !== "");
    // A path that ends in `/` names a directory.
    const directory = path.endsWith("/");
    let dir = from;
    for (let i = 0; i < names.length - 1; i++) {
      dir = step(dir, names[i]!);
    }
    const last = names[names.length - 1] ?? ".";
    if (last === "." || last === "..") return { parent: null, name: "", node: step(dir, last) };
    const node = dir.entries.get(last);
    if (directory && node?.kind === "file") throw new Refused(Errno.NOTDIR);
    return { parent: dir, name: last, node };
  }

  createFile(parent: DirectoryNode, name: string): FileNode {
    const file = new FileNode(this.store.create(join(parent.path(), name), "file"));
    parent.entries.set(name, file);
    return file;
  }

  createDirectory(parent: DirectoryNode, name: string): DirectoryNode {
    const dir = new DirectoryNode(this.store.create(join(parent.path(), name), "directory"), parent, name);
    parent.entries.set(name, dir);
    return dir;
  }

  /** Takes a file, or an empty directory, out of the tree. */
  remove(parent: DirectoryNode, name: string): void {
    const node = parent.entries.get(name)!;
    this.store.remove(node.kept!);
    parent.entries.delete(name);
    if (node.kind === "file") {
      node.linked = false;
      if (node.opened === 0) this.store.forget(node.kept);
    }
  }

  /** Moves what is at `from` in `parent` to `to` in `into`, over what is there. The checks are the caller's. */
  rename(parent: DirectoryNode, from: string, into: DirectoryNode, to: string): void {
    const node = parent.entries.get(from)!;
    const replaced = into.entries.get(to) ?? null;
    this.store.move(node.kept!, join(into.path(), to), replaced?.kept ?? null);
    parent.entries.delete(from);
    into.entries.set(to, node);
    if (node.kind === "directory") {
      node.parent = into;
      node.name = to;
    }
    if (replaced?.kind === "file") {
      replaced.linked = false;
      if (replaced.opened === 0) this.store.forget(replaced.kept);
    }
  }

  /** A descriptor on `file` is closed. */
  closed(file: FileNode): void {
    file.opened--;
    if (!file.linked && file.opened === 0) this.store.forget(file.kept);
  }
}

function depth(path: string): number {
  return path.split("/").length;
}

function step(dir: DirectoryNode, name: string): DirectoryNode {
  if (name === "." || name === "") return dir;
  if (name === "..") {
    // Not out of the tree: the module sees nothing above it.
    if (dir.parent === null) throw new Refused(Errno.NOTCAPABLE);
    return dir.parent;
  }
  const next = dir.entries.get(name);
  if (next === undefined) throw new Refused(Errno.NOENT);
  if (next.kind !== "directory") throw new Refused(Errno.NOTDIR);
  return next;
}

/** A file's bytes in memory, in a buffer that grows by doubling. */
export class MemoryContents implements Contents {
  private bytes = new Uint8Array(0);
  private length = 0;

  size(): number {
    return this.length;
  }

  read(into: Uint8Array, at: number): number {
    const n = Math.max(0, Math.min(into.length, this.length - at));
    into.set(this.bytes.subarray(at, at + n));
    return n;
  }

  write(bytes: Uint8Array, at: number): void {
    const end = at + bytes.length;
    if (end > this.length) this.resize(end);
    this.bytes.set(bytes, at);
  }

  resize(size: number): void {
    if (size > this.bytes.length) {
      const grown = new Uint8Array(Math.max(size, this.bytes.length * 2, 4096));
      grown.set(this.bytes.subarray(0, this.length));
      this.bytes = grown;
    } else if (size < this.length) {
      // What is cut reads as zeros if the file is made longer again.
      this.bytes.fill(0, size, this.length);
    }
    this.length = size;
  }

  sync(): void {}
}

/** A store that keeps nothing: the tree is in memory, and gone with it. */
export class MemoryStore implements Store {
  create(_path: string, kind: "file" | "directory"): Kept {
    return { contents: kind === "file" ? new MemoryContents() : null };
  }
  move(): void {}
  remove(): void {}
  forget(): void {}
}
