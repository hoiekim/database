// The package as a browser's page holds a directory: in a worker, kept in
// the origin private file system or in memory. Run under Node, over a
// `MessageChannel`, with OPFS on disk (`page.ts`, `opfs.ts`); the clients'
// suite runs on it too, with DATABASE_TEST_EMBEDDED=wasm-browser. That it
// runs in a real browser is `chrome.ts`.

import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { type TestContext, after, test } from "node:test";
import { setFlagsFromString } from "node:v8";
import { runInNewContext } from "node:vm";

import { Client, ColumnDef, DbError, ErrorCode, Insert, type Peer, Query, TableDef, Type, Update, col, over } from "../lib/browser.js";
import { LONGEST_PATH, OpfsStore, crc32 } from "../lib/opfs.js";
import { type Port, serve } from "../lib/serve.js";
import { Errno, Refused } from "../lib/tree.js";
import { dump } from "./dump.js";
import { Directory, FakeLocks, allowGrowth, crash, failWrites, flushes } from "./opfs.js";
import { endAll, host, locks, openIn } from "./page.js";

// A test that fails with a worker open leaves its ports open: ended here,
// so that the run ends.
after(endAll);

/** An origin private file system of the test's own, on disk, removed after it. */
function origin(t: TestContext): string {
  const dir = mkdtempSync(join(tmpdir(), "hoie-database-wasm-browser-test-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}

async function code(expected: ErrorCode, attempt: Promise<unknown>): Promise<DbError> {
  const refused = await attempt.then(
    () => assert.fail("it was not refused"),
    (e: unknown) => e,
  );
  assert.ok(refused instanceof DbError, String(refused));
  assert.equal(refused.code, expected, refused.message);
  return refused;
}

const accounts = (): TableDef => new TableDef("accounts").column(new ColumnDef("id", Type.Int)).column(new ColumnDef("balance", Type.Int)).primaryKey(["id"]);

const balances = async (db: Client): Promise<unknown[]> => (await db.query(Query.table("accounts").whole())).column("balance");

test("a page's directory is kept in the origin private file system from one opening to the next", async (t) => {
  const root = origin(t);
  let here = await openIn(root, "apps/shop-data");
  const db = await here.database("shop");
  assert.ok(db instanceof Client);
  await db.createTable(accounts());
  await db.insert(Insert.into("accounts").set("id", 1).set("balance", 10));
  await db.transaction(async (tx) => {
    await tx.insert(Insert.into("accounts").set("id", 2).set("balance", 20));
  });
  await here.close();
  // Its files are slots in the directory named, one within another.
  assert.ok(readdirSync(join(root, "apps", "shop-data")).every((name) => /^[1-9][0-9]*\.slot$/.test(name)));

  here = await openIn(root, "apps/shop-data");
  try {
    assert.deepEqual(await balances(await here.database("shop")), [10, 20]);
    assert.deepEqual(await (await here.admin()).admin.listDatabases(), ["shop"]);
  } finally {
    await here.close();
  }
});

test("a page that ends without closing loses nothing committed", async (t) => {
  const root = origin(t);
  const { port1, port2 } = new MessageChannel();
  serve(port1 as unknown as Port, host(root));
  const here = await over(port2 as unknown as Peer, "data", {});
  const db = await here.database("shop");
  await db.createTable(accounts());
  await db.insert(Insert.into("accounts").set("id", 1).set("balance", 10));
  // The page is closed: its worker ends, with its handles and its lock.
  port1.close();
  port2.close();
  crash(join(root, "data"));
  locks.crash();

  const again = await openIn(root, "data");
  try {
    assert.deepEqual(await balances(await again.database("shop")), [10]);
  } finally {
    await again.close();
  }
});

test("a directory is held against every other page and worker until it is closed", async (t) => {
  const root = origin(t);
  const here = await openIn(root, "data");
  await (await here.database("shop")).createTable(accounts());
  // By the browser's lock.
  await code(ErrorCode.Unavailable, openIn(root, "data"));
  await code(ErrorCode.Unavailable, openIn(root, "./data/"));
  // Where there are no locks, by the handles on its files, which one
  // page or worker holds at a time.
  await code(ErrorCode.Unavailable, openIn(root, "data", {}, null));
  // Another directory is another.
  const other = await openIn(root, "other");
  await other.close();
  await here.close();
  const next = await openIn(root, "data");
  try {
    // A second close of the first lets go of nothing.
    await here.close();
    await code(ErrorCode.Unavailable, openIn(root, "data"));
    assert.deepEqual(await balances(await next.database("shop")), []);
  } finally {
    await next.close();
  }
});

test("a directory let go of while another page waits for it is opened there", async (t) => {
  const root = origin(t);
  for (const withLocks of [locks, null]) {
    const here = await openIn(root, "data", {}, withLocks);
    await (await here.database("shop")).ping();
    // As a page loaded again opens what the page it replaces still holds.
    const waiting = openIn(root, "data", {}, withLocks, 5000);
    await new Promise((resolve) => setTimeout(resolve, 200));
    await here.close();
    await (await waiting).close();
  }
});

test("a client dropped without closing does not keep the directory held", async (t) => {
  setFlagsFromString("--expose-gc");
  const gc = runInNewContext("gc") as () => void;
  const root = origin(t);
  const here = await openIn(root, "data");
  let db: Client | null = await here.database("shop");
  await db.ping();
  const collected = new WeakRef(db);
  db = null;
  for (let tries = 0; tries < 20 && collected.deref() !== undefined; tries++) {
    await new Promise((resolve) => setTimeout(resolve, 10));
    gc();
  }
  assert.equal(collected.deref(), undefined, "the client was not collected");
  await here.close();
  await (await openIn(root, "data")).close();
});

test("a client dropped holding a named lock lets go of it, with the directory still open", async (t) => {
  setFlagsFromString("--expose-gc");
  const gc = runInNewContext("gc") as () => void;
  const here = await openIn(origin(t), "data");
  try {
    const db = await here.database("shop");
    let dropped: Client | null = await here.database("shop");
    const collected = new WeakRef(dropped);
    // Its guard is dropped with it: the lock is held by a connection lent out.
    assert.notEqual(await dropped.tryLock("migrations"), null);
    assert.equal(await db.tryLock("migrations"), null);
    dropped = null;
    for (let tries = 0; tries < 50 && collected.deref() !== undefined; tries++) {
      await new Promise((resolve) => setTimeout(resolve, 10));
      gc();
    }
    assert.equal(collected.deref(), undefined, "the client was not collected");
    // Its connection is ended once it is finalized, and the lock with it.
    let guard = null;
    for (let tries = 0; tries < 50 && guard === null; tries++) {
      await new Promise((resolve) => setTimeout(resolve, 10));
      guard = await db.tryLock("migrations");
    }
    assert.notEqual(guard, null, "the dropped client's lock was not let go of");
    await guard!.unlock();
  } finally {
    await here.close();
  }
});

test("a directory whose storage is full is opened, and read, each time", async (t) => {
  // Full as a browser may say so: when a file is made, or when one grows.
  for (const when of ["made", "grown"]) {
    const root = origin(t);
    const here = await openIn(root, "data");
    const db = await here.database("shop");
    await db.createTable(accounts());
    await db.insert(Insert.into("accounts").set("id", 1).set("balance", 10));
    await here.close();
    // Every free slot gone, and no room for another.
    for (const name of readdirSync(join(root, "data"))) {
      const bytes = readFileSync(join(root, "data", name));
      const places = [0, 512].map((at) => ({ written: bytes.readBigUInt64LE(at + 8), kind: bytes[at + 16] }));
      const last = places[0]!.written >= places[1]!.written ? places[0]! : places[1]!;
      if (last.kind === 0) rmSync(join(root, "data", name));
    }
    class Full extends Directory {
      override async getDirectoryHandle(name: string, options: { create?: boolean } = {}) {
        return new Full(((await super.getDirectoryHandle(name, options)) as Directory).path);
      }
      override async getFileHandle(name: string, options: { create?: boolean } = {}) {
        if (when === "made" && options.create && !readdirSync(this.path).includes(name)) {
          const e = new Error("the origin's storage is full");
          e.name = "QuotaExceededError";
          throw e;
        }
        return super.getFileHandle(name, options);
      }
    }
    allowGrowth(when !== "grown");
    try {
      const files = readdirSync(join(root, "data")).length;
      // Opened again and again: what one left behind does not refuse the
      // next, nor pile up.
      for (let opening = 0; opening < 4; opening++) {
        const { port1, port2 } = new MessageChannel();
        serve(port1 as unknown as Port, { ...host(root), root: async () => new Full(root) });
        const peer = port2 as unknown as Peer;
        peer.terminate = () => {
          port1.close();
          port2.close();
        };
        const full = await over(peer, "data");
        try {
          assert.deepEqual(await balances(await full.database("shop")), [10], `${when}, opening ${opening + 1}`);
        } finally {
          await full.close().catch(() => undefined);
          peer.terminate();
        }
        assert.ok(readdirSync(join(root, "data")).length <= files + 1, `${when}: files left after opening ${opening + 1}`);
      }
    } finally {
      allowGrowth(true);
    }
  }
});

test("a directory is held until the last connection lent out by its clients is closed", async (t) => {
  const root = origin(t);
  const here = await openIn(root, "data");
  const db = await here.database("shop");
  await db.createTable(accounts());
  let closed!: () => void;
  const wasClosed = new Promise<void>((resolve) => (closed = resolve));
  let reopened: Promise<unknown> | undefined;
  const ended = db
    .transaction(async (tx) => {
      await tx.insert(Insert.into("accounts").set("id", 1).set("balance", 10));
      await wasClosed;
      await code(ErrorCode.Unavailable, openIn(root, "data"));
      reopened = Promise.resolve();
    })
    .catch(() => undefined);
  await here.close();
  closed();
  await ended;
  assert.ok(reopened, "the opening while the transaction was open was not tried");
  // The worker lets go once the transaction's connection is closed.
  for (let tries = 0; ; tries++) {
    try {
      await (await openIn(root, "data")).close();
      break;
    } catch (e) {
      if (tries > 100 || !(e instanceof DbError)) throw e;
      await new Promise((resolve) => setTimeout(resolve, 10));
    }
  }
});

test("a client asked for while the directory closes is closed with it", async (t) => {
  const root = origin(t);
  const here = await openIn(root, "data");
  const asked = [here.database("shop"), here.admin(), here.database("other")];
  await here.close();
  for (const result of await Promise.allSettled(asked)) {
    if (result.status === "fulfilled") {
      await code(ErrorCode.Unavailable, result.value.query(Query.table("x").whole()));
    } else {
      assert.ok(result.reason instanceof DbError || result.reason instanceof Error);
    }
  }
  const again = await openIn(root, "data");
  await again.close();
});

test("closing the directory ends the clients made from it", async (t) => {
  const here = await openIn(origin(t), "data");
  const db = await here.database("shop");
  await db.ping();
  await here.close();
  await code(ErrorCode.Unavailable, db.ping());
  await code(ErrorCode.Unavailable, here.database("shop"));
});

test("a directory in memory is new when it is opened, and gone when it is closed", async (t) => {
  const root = origin(t);
  const here = await openIn(root, "data", { storage: "memory" });
  const db = await here.database("shop");
  await db.createTable(accounts());
  await db.insert(Insert.into("accounts").set("id", 1).set("balance", 10));
  assert.deepEqual(await balances(db), [10]);
  // Nothing of it is in the origin private file system, and it is held
  // against no one.
  assert.deepEqual(readdirSync(root), []);
  const other = await openIn(root, "data", { storage: "memory" });
  try {
    assert.deepEqual(await (await other.database("shop")).describe(), []);
  } finally {
    await other.close();
    await here.close();
  }
});

test("a page's directory restores a dump, kept from one opening to the next", async (t) => {
  const root = origin(t);
  let here = await openIn(root, "data");
  try {
    const admin = await here.admin();
    const pieces = dump("shop", [[1, 10], [2, 20]]);
    await admin.admin.restore([pieces.subarray(0, 30), pieces.subarray(30)]);
    assert.deepEqual(await balances(await here.database("shop")), [10, 20]);
    await code(ErrorCode.AlreadyExists, admin.admin.restore(dump("shop", [[1, 99]])));
    await admin.admin.restore(dump("shop", [[1, 30]]), true);
    const whole = dump("shop", [[1, 40]]);
    await code(ErrorCode.InvalidRequest, admin.admin.restore(whole.subarray(0, whole.length - 3), true));
    assert.deepEqual(await balances(await here.database("shop")), [30]);
  } finally {
    await here.close();
  }
  here = await openIn(root, "data");
  try {
    assert.deepEqual(await balances(await here.database("shop")), [30]);
  } finally {
    await here.close();
  }
});

/** The number in `report` right before `after`, on the line that begins with `line`. */
function numberBefore(report: string, line: string, after: string): number {
  const found = report.split("\n").find((l) => l.startsWith(line));
  assert.ok(found, `no line ${line} in ${report}`);
  const words = found.slice(0, found.indexOf(after)).trim().split(/[ ,]+/);
  return Number(words[words.length - 1]);
}

test("a page's directory is opened as its settings say, but for an archive", async (t) => {
  const root = origin(t);
  for (const [cacheMb, sync] of [
    [3, false],
    [5, true],
  ] as const) {
    const here = await openIn(root, `data-${sync}`, { cacheMb, sync, lockWait: 0.2 });
    try {
      const db = await here.database("shop");
      await db.createTable(accounts());
      const syncs = async (): Promise<number> => numberBefore(await db.admin.stats(), "database shop:", "syncs of the log");
      const before = await syncs();
      for (let id = 1; id <= 5; id++) await db.insert(Insert.into("accounts").set("id", id).set("balance", 0));
      const report = await db.admin.stats();
      assert.equal(numberBefore(report, "cache:", "pages"), (cacheMb * 2 ** 20) / 8192, report);
      const synced = (await syncs()) - before;
      assert.ok(sync ? synced >= 5 : synced === 0, `${synced} syncs of the log for five commits, with sync ${sync}`);
      const tx = await db.begin();
      await tx.update(Update.table("accounts").key([1]).set("balance", 1));
      const waited = await code(ErrorCode.LockTimeout, (await here.database("shop")).insert(Insert.into("accounts").set("id", 9).set("balance", 0)));
      assert.match(waited.message, /waited 200ms for the write lock/);
      await tx.rollback();
    } finally {
      await here.close();
    }
  }
  // The slow-statement log is the worker's console, and the planner is
  // as it is told.
  const logged: string[] = [];
  const error = console.error;
  console.error = (line: unknown) => logged.push(String(line));
  try {
    for (const plan of [true, false]) {
      const here = await openIn(root, `slow-${plan}`, { storage: "memory", plan, slowStatement: 0 });
      try {
        const db = await here.database("shop");
        await db.createTable(accounts());
        for (let id = 1; id <= 10; id++) await db.insert(Insert.into("accounts").set("id", id).set("balance", 0));
        await db.query(Query.table("accounts").planned().filter(col("id").eq(3)));
      } finally {
        await here.close();
      }
    }
  } finally {
    console.error = error;
  }
  const queries = logged.filter((line) => line.startsWith("database: slow:") && line.includes("query"));
  assert.equal(queries.length, 2, logged.join("\n"));
  assert.match(queries[0]!, /read 0 index entries and 1 rows; chose /);
  assert.match(queries[1]!, /read 0 index entries and 10 rows$/);
  // A browser has no directory for an archive: refused, and nothing is
  // opened, as with any setting that cannot be.
  for (const [options, why] of [
    [{ archive: "archive" }, /a browser has no directory for an archive/],
    [{ cacheMb: -1 }, /cacheMb/],
    [{ cacheMb: 4096 }, /more than this machine can address/],
    [{ cache: 3 }, /unknown setting, cache/],
  ] as [object, RegExp][]) {
    const refused = await code(ErrorCode.InvalidRequest, openIn(root, "refused", options));
    assert.match(refused.message, why);
  }
  assert.ok(!readdirSync(root).includes("refused"), "a directory was made for settings that were refused");
});

test("a setting the worker refuses reaches the page as a DbError", async (t) => {
  const { port1, port2 } = new MessageChannel();
  serve(port1 as unknown as Port, host(origin(t)));
  t.after(() => {
    port1.close();
    port2.close();
  });
  // A page whose settings the worker reads otherwise than the page did:
  // the worker's own reading refuses them, with no `DbError` of its own.
  const port = port2 as unknown as Peer;
  const peer: Peer = {
    postMessage: (message) => {
      const asked = message as { op?: string; settings?: unknown };
      port.postMessage(asked.op === "open" ? { ...asked, settings: { cacheMb: 4096 } } : message);
    },
    set onmessage(listener) {
      port.onmessage = listener;
    },
    get onmessage() {
      return port.onmessage;
    },
  };
  const refused = await code(ErrorCode.InvalidRequest, over(peer, "data", { storage: "memory" }));
  assert.match(refused.message, /invalid setting of the directory: a page cache of 4096 MB is more than this machine can address/);
});

test("serial begins a serial transaction in the worker", async (t) => {
  const { port1, port2 } = new MessageChannel();
  serve(port1 as unknown as Port, host(origin(t)));
  t.after(() => {
    port1.close();
    port2.close();
  });
  // The page's side, with the serial transactions it asks for counted.
  let begun = 0;
  const port = port2 as unknown as Peer;
  const peer: Peer = {
    postMessage: (message) => {
      if ((message as { op?: string }).op === "serial") begun++;
      port.postMessage(message);
    },
    set onmessage(listener) {
      port.onmessage = listener;
    },
    get onmessage() {
      return port.onmessage;
    },
  };
  const here = await over(peer, "data");
  try {
    const db = await here.database("shop");
    await db.createTable(accounts());
    await db.insert(Insert.into("accounts").set("id", 1).set("balance", 100));
    const seen = await db.serial(async (tx) => {
      const seen = (await tx.get("accounts", [1]))!.int("balance");
      await tx.update(Update.table("accounts").key([1]).set("balance", col("balance").sub(30)));
      return seen;
    });
    assert.deepEqual([seen, begun], [100, 1]);
    await assert.rejects(
      db.serial(async (tx) => {
        await tx.update(Update.table("accounts").key([1]).set("balance", 0));
        throw new Error("insufficient funds");
      }),
      /insufficient funds/,
    );
    assert.deepEqual([await balances(db), begun], [[70], 2]);
  } finally {
    await here.close();
  }
});

test("a path that leaves the origin private file system, or names nothing, is refused", async (t) => {
  const root = origin(t);
  for (const path of ["..", "a/../../b", "", "/", "."]) {
    await assert.rejects(openIn(root, path), /names no directory|goes up out/, path);
  }
  await assert.rejects(openIn(root, "data", { storage: "disk" as "opfs" }), /"opfs" or "memory"/);
});

// The store, slot by slot.

/** A store of OPFS on `path`, and the tree it holds, as `path` reads. */
async function store(path: string) {
  return OpfsStore.open(new Directory(path));
}

function bytes(text: string): Uint8Array {
  return new TextEncoder().encode(text);
}

function text(contents: { size(): number; read(into: Uint8Array, at: number): number }): string {
  const into = new Uint8Array(contents.size());
  contents.read(into, 0);
  return new TextDecoder().decode(into);
}

test("a slot's header is flushed before the call that wrote it returns, and a file's bytes when it is synced", async (t) => {
  const root = origin(t);
  const { store: kept } = await store(root);
  flushes.clear();
  const file = kept.create("a", "file");
  assert.equal([...flushes.values()].reduce((a, b) => a + b, 0), 1);
  file.contents!.write(bytes("hello"), 0);
  assert.equal([...flushes.values()].reduce((a, b) => a + b, 0), 1);
  file.contents!.sync();
  assert.equal([...flushes.values()].reduce((a, b) => a + b, 0), 2);
  await kept.close();
});

test("a rename stopped between its two headers leaves the renamed file with the name", async (t) => {
  const root = origin(t);
  let opened = await store(root);
  const a = opened.store.create("a", "file");
  a.contents!.write(bytes("new"), 0);
  const b = opened.store.create("b", "file");
  b.contents!.write(bytes("old"), 0);
  // The renamed file's header is written, and the replaced one's is not.
  let headers = 0;
  failWrites((_path, at) => !(at < 4096 && ++headers > 1));
  try {
    assert.throws(() => opened.store.move(a, "b", b));
  } finally {
    failWrites(null);
  }
  await opened.store.close();

  opened = await store(root);
  assert.deepEqual(
    opened.entries.map(({ path }) => path),
    ["b"],
  );
  assert.equal(text(opened.entries[0]!.kept.contents!), "new");
  await opened.store.close();
});

test("a header half written is passed over for the slot's other", async (t) => {
  const root = origin(t);
  let opened = await store(root);
  const a = opened.store.create("a", "file");
  a.contents!.write(bytes("kept"), 0);
  opened.store.move(a, "b", null);
  await opened.store.close();
  // The last header, "b", is in the slot's first place: spoil a byte of it.
  const slot = readdirSync(root)
    .map((name) => join(root, name))
    .find((path) => {
      const first = readFileSync(path).subarray(0, 512);
      return first.readUInt32LE(20) === 1 && first[24] === 0x62;
    })!;
  const spoiled = readFileSync(slot);
  spoiled[30] = spoiled[30]! ^ 0xff;
  writeFileSync(slot, spoiled);
  assert.notEqual(crc32(spoiled.subarray(0, 508)), spoiled.readUInt32LE(508));

  opened = await store(root);
  assert.deepEqual(
    opened.entries.map(({ path }) => path),
    ["a"],
  );
  assert.equal(text(opened.entries[0]!.kept.contents!), "kept");
  await opened.store.close();
});

test("a file removed is read until it is forgotten, and its slot is then free", async (t) => {
  const root = origin(t);
  let opened = await store(root);
  const slots = readdirSync(root).length;
  const a = opened.store.create("a", "file");
  a.contents!.write(bytes("still here"), 0);
  opened.store.remove(a);
  assert.equal(text(a.contents!), "still here");
  opened.store.forget(a);
  await opened.store.close();
  opened = await store(root);
  assert.deepEqual(opened.entries, []);
  assert.equal(readdirSync(root).length, slots);
  await opened.store.close();
});

test("a directory that holds files is not renamed, and a path too long is refused", async (t) => {
  const { store: kept } = await store(origin(t));
  const dir = kept.create("d", "directory");
  kept.create("d/f", "file");
  assert.throws(
    () => kept.move(dir, "e", null),
    (e: unknown) => e instanceof Refused && e.errno === Errno.NOTSUP,
  );
  const empty = kept.create("x", "directory");
  kept.move(empty, "y", null);
  assert.throws(
    () => kept.create("p".repeat(LONGEST_PATH + 1), "file"),
    (e: unknown) => e instanceof Refused && e.errno === Errno.NAMETOOLONG,
  );
  await kept.close();
});

test("free slots are made between calls, and a call with none free is refused", async (t) => {
  const { store: kept } = await store(origin(t));
  const made: unknown[] = [];
  // More files than slots made at the opening, in one call.
  assert.throws(
    () => {
      for (let i = 0; i < 1000; i++) made.push(kept.create(`f${i}`, "file"));
    },
    (e: unknown) => e instanceof Refused && e.errno === Errno.NOSPC,
  );
  assert.ok(made.length >= 16, `${made.length} made`);
  // Between calls, enough are made again for as many files again.
  await kept.reserve();
  for (let i = 0; i < made.length; i++) kept.create(`g${i}`, "file");
  await kept.close();
});

test("a browser whose access handles are not synchronous is refused, with a directory or without", async (t) => {
  const root = origin(t);
  // As Chrome before 108 made them: each method a promise.
  const asynchronous = (directory: Directory): Directory =>
    Object.assign(Object.create(directory), {
      getFileHandle: async (name: string, options?: { create?: boolean }) => {
        const file = await directory.getFileHandle(name, options);
        return {
          kind: "file",
          createSyncAccessHandle: async () => {
            const handle = await file.createSyncAccessHandle();
            return {
              read: (into: Uint8Array, at: { at: number }) => handle.read(into, at),
              write: (bytes: Uint8Array, at: { at: number }) => handle.write(bytes, at),
              truncate: async (size: number) => handle.truncate(size),
              getSize: async () => handle.getSize(),
              flush: async () => handle.flush(),
              close: async () => handle.close(),
            };
          },
        };
      },
      entries: async function* () {
        for await (const [name] of directory.entries()) yield [name, await (asynchronous(directory) as Directory).getFileHandle(name)];
      },
    });
  await assert.rejects(OpfsStore.open(asynchronous(new Directory(root))), /not synchronous/);
  // A directory with slots already in it.
  await (await store(root)).store.close();
  await assert.rejects(OpfsStore.open(asynchronous(new Directory(root))), /not synchronous/);
});

test("the browser's locks are held until let go of, and refused meanwhile", async () => {
  const fake = new FakeLocks();
  let release!: () => void;
  const held = fake.request("x", { ifAvailable: true }, (lock) => {
    assert.notEqual(lock, null);
    return new Promise<void>((resolve) => (release = resolve));
  });
  await fake.request("x", { ifAvailable: true }, async (lock) => assert.equal(lock, null));
  release();
  await held;
  await fake.request("x", { ifAvailable: true }, async (lock) => assert.notEqual(lock, null));
});

test("a client's optimisticRuns: a transaction runs beside the other writers, or holds the write lock", async (t) => {
  const here = await openIn(origin(t), "data");
  try {
    const db = await here.database("shop");
    await db.createTable(accounts());
    await db.insert(Insert.into("accounts").set("id", 1).set("balance", 10));
    await db.insert(Insert.into("accounts").set("id", 2).set("balance", 0));
    const other = await here.database("shop", { lockWait: 0.2 });
    // Whether another writer gets in while the transaction is open: it
    // does beside a run that holds no lock, and waits in vain for one
    // that holds the write lock.
    const how = (client: Client): Promise<string> =>
      client.transaction(async (tx) => {
        await tx.update(Update.table("accounts").key([1]).set("balance", 11));
        return other.exclusive((o) => o.update(Update.table("accounts").key([2]).set("balance", 1))).then(
          () => "beside",
          (e: unknown) => {
            assert.ok(e instanceof DbError && e.code === ErrorCode.LockTimeout, String(e));
            return "locked";
          },
        );
      });
    assert.equal(await how(db), "beside");
    assert.equal(await how(await here.database("shop", { optimisticRuns: 0 })), "locked");
  } finally {
    await here.close();
  }
});
