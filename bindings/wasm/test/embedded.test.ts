// What a directory held in this process by the WebAssembly module does
// that a server does not: it is opened and closed by the application,
// and a client of it is the client of `@hoie/database-client`. That the
// client works on it, request by request, is the client's own suite, run
// in clients/typescript with DATABASE_TEST_EMBEDDED=wasm.

import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { mkdtempSync, rmSync, symlinkSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { type TestContext, test } from "node:test";

import { Client, ColumnDef, DbError, ErrorCode, Insert, Query, TableDef, Type, Update, open } from "../lib/index.js";

/** A data directory of the test's own, removed after it. */
function directory(t: TestContext): string {
  const dir = mkdtempSync(join(tmpdir(), "hoie-database-wasm-test-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return join(dir, "data");
}

/** This package, as a script elsewhere imports it. */
const here = new URL("../lib/index.js", import.meta.url).href;

/**
 * Runs `script` in a Node process of its own, with this package as
 * `database` and the directory as `path`. Resolves with what it printed, or
 * rejects with why it failed; a process that does not end of itself
 * within a minute is killed, and that is a failure too.
 */
function elsewhere(path: string, script: string, flags: string[] = []): Promise<string> {
  const program = `const database = await import(${JSON.stringify(here)}); const path = ${JSON.stringify(path)};\n${script}`;
  return new Promise((resolve, reject) => {
    execFile(process.execPath, [...flags, "--input-type=module", "-e", program], { timeout: 60_000 }, (e, stdout, stderr) => {
      if (e) reject(new Error(`${e.message}\n${stderr}`));
      else resolve(stdout.trim());
    });
  });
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

const balances = async (db: Client): Promise<unknown[]> => (await db.query(Query.table("accounts"))).column("balance");

test("a client of the directory is the client of @hoie/database-client, and its owner", async (t) => {
  const here = await open(directory(t));
  try {
    const db = await here.database("shop");
    assert.ok(db instanceof Client);
    await db.createTable(accounts());
    await db.insert(Insert.into("accounts").set("id", 1).set("balance", 10));
    await db.transaction(async (tx) => {
      await tx.update(Update.table("accounts").key([1]).set("balance", 11));
    });
    assert.deepEqual(await balances(db), [11]);

    // Whoever holds the directory is its administrator, with no password.
    const admin = await here.admin();
    await code(ErrorCode.InvalidRequest, admin.admin.createDatabase("other", ""));
    await admin.admin.createDatabase("other", "other-password");
    assert.deepEqual((await admin.admin.listDatabases()).sort(), ["other", "shop"]);
    await admin.admin.dropDatabase("other");
    assert.deepEqual(await admin.admin.listDatabases(), ["shop"]);
    // A dump is a server's, streamed to a connection.
    const dump = await code(ErrorCode.InvalidRequest, admin.admin.dump(() => {}));
    assert.match(dump.message, /database dump/);
    // A name that cannot be a database's is refused as a server refuses it.
    await code(ErrorCode.InvalidRequest, here.database("no/such name"));
  } finally {
    await here.close();
  }
});

test("what was committed is there when the directory is opened again", async (t) => {
  const path = directory(t);
  let here = await open(path);
  const db = await here.database("shop");
  await db.createTable(accounts());
  await db.insert(Insert.into("accounts").set("id", 1).set("balance", 10));
  await here.close();

  // Opened again after a clean close, in this process. Then written to
  // by another that ends without closing, as a process that is killed
  // ends, and with its client idle: an idle client keeps no process
  // alive. The next opening replays the log.
  here = await open(path);
  assert.deepEqual(await balances(await here.database("shop")), [10]);
  await here.close();
  await elsewhere(path, `const db = await (await database.open(path)).database("shop"); await db.insert(database.Insert.into("accounts").set("id", 2).set("balance", 20));`);
  here = await open(path);
  try {
    assert.deepEqual(await balances(await here.database("shop")), [10, 20]);
  } finally {
    await here.close();
  }
});

test("one directory is opened once on a thread until it is closed", async (t) => {
  const path = directory(t);
  const here = await open(path);
  const db = await here.database("shop");
  await db.createTable(accounts());
  await code(ErrorCode.Unavailable, open(path));
  await code(ErrorCode.Unavailable, open(join(path, "..", "data")));
  const link = join(path, "..", "link");
  symlinkSync(path, link);
  await code(ErrorCode.Unavailable, open(link));
  await here.close();
  const next = await open(path);
  try {
    // A second close of the first lets go of nothing: the directory is the next one's.
    await here.close();
    await code(ErrorCode.Unavailable, open(path));
    assert.deepEqual(await balances(await next.database("shop")), []);
  } finally {
    await next.close();
  }
});

test("a directory is held until the last connection lent out by its clients is closed", async (t) => {
  const path = directory(t);
  const here = await open(path);
  const db = await here.database("shop");
  await db.createTable(accounts());
  let closed!: () => void;
  const wasClosed = new Promise<void>((resolve) => (closed = resolve));
  let reopened: Promise<unknown> | undefined;
  const ended = db
    .transaction(async (tx) => {
      await tx.insert(Insert.into("accounts").set("id", 1).set("balance", 10));
      await wasClosed;
      // The transaction's connection is still open: the directory is still held.
      await code(ErrorCode.Unavailable, open(path));
      reopened = Promise.resolve();
    })
    .catch(() => undefined);
  await here.close();
  closed();
  await ended;
  assert.ok(reopened, "the opening while the transaction was open was not tried");
  const again = await open(path);
  await again.close();
});

test("a client asked for while the directory closes is closed with it", async (t) => {
  const path = directory(t);
  const here = await open(path);
  const asked = [here.database("shop"), here.admin(), here.database("other")];
  await here.close();
  for (const result of await Promise.allSettled(asked)) {
    if (result.status === "fulfilled") {
      await code(ErrorCode.Unavailable, result.value.query(Query.table("x")));
    } else {
      assert.ok(result.reason instanceof DbError || result.reason instanceof Error);
    }
  }
  const again = await open(path);
  await again.close();
});

test("a directory whose opening is collected unclosed is let go", async (t) => {
  const path = directory(t);
  const out = await elsewhere(
    path,
    `let here = await database.open(path); await (await here.database("shop")).describe(); here = null;
for (let i = 0; i < 20; i++) { globalThis.gc(); await new Promise((r) => setTimeout(r, 20)); }
const again = await database.open(path); await again.close(); console.log("opened");`,
    ["--expose-gc"],
  );
  assert.equal(out, "opened");
});

test("a restore is refused, and the directory goes on", async (t) => {
  const here = await open(directory(t));
  try {
    const db = await here.database("shop");
    await db.createTable(accounts());
    const refused = await code(ErrorCode.InvalidRequest, (await here.admin()).admin.restore(new Uint8Array([1, 2, 3])));
    assert.match(refused.message, /database restore/);
    await db.insert(Insert.into("accounts").set("id", 1).set("balance", 10));
    assert.deepEqual(await balances(db), [10]);
  } finally {
    await here.close();
  }
});

test("closing the directory ends the clients made from it", async (t) => {
  const here = await open(directory(t));
  const db = await here.database("shop");
  await db.ping();
  await here.close();
  await code(ErrorCode.Unavailable, db.ping());
  await code(ErrorCode.Unavailable, here.database("shop"));
  await here.close();
});

test("a database that was dropped is gone for those who held it", async (t) => {
  const here = await open(directory(t));
  try {
    const db = await here.database("shop");
    await db.createTable(accounts());
    await (await here.admin()).admin.dropDatabase("shop");
    await code(ErrorCode.Unavailable, db.query(Query.table("accounts")));
    // Asked for again, it is a new one.
    assert.deepEqual(await (await here.database("shop")).describe(), []);
  } finally {
    await here.close();
  }
});
