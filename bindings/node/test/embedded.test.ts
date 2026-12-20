// What a directory held in this process does that a server does not:
// it is opened and closed by the application, one process at a time,
// and a client of it is the client of `@hoie/database-client`. That the client
// works on it, request by request, is the client's own suite, run in
// clients/typescript with DATABASE_TEST_EMBEDDED.

import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { existsSync, mkdtempSync, readdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { type TestContext, test } from "node:test";

import { Client, ColumnDef, DbError, ErrorCode, Insert, Query, TableDef, type Transport, Type, Update, col, config, open } from "../lib/index.js";
import { native } from "../lib/native.js";

/** A data directory of the test's own, removed after it. */
function directory(t: TestContext): string {
  const dir = mkdtempSync(join(tmpdir(), "hoie-database-test-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return join(dir, "data");
}

/**
 * Runs `script` in a Node process of its own, with this package as
 * `database` and the directory as `path`. Resolves with what it printed, or
 * rejects with why it failed; a process that does not end of itself
 * within a minute is killed, and that is a failure too.
 */
function elsewhere(path: string, script: string): Promise<string> {
  const program = `const database = await import(${JSON.stringify(new URL("../lib/index.js", import.meta.url).href)}); const path = ${JSON.stringify(path)};\n${script}`;
  return new Promise((resolve, reject) => {
    execFile(process.execPath, ["--input-type=module", "-e", program], { timeout: 60_000 }, (e, stdout, stderr) => {
      if (e) reject(new Error(`${e.message}\n${stderr}`));
      else resolve(stdout.trim());
    });
  });
}

/**
 * Runs `script` as `elsewhere` does, and resolves with what the process
 * wrote to its standard error.
 */
function errorsOf(path: string, script: string): Promise<string> {
  const program = `const database = await import(${JSON.stringify(new URL("../lib/index.js", import.meta.url).href)}); const path = ${JSON.stringify(path)};\n${script}`;
  return new Promise((resolve, reject) => {
    execFile(process.execPath, ["--input-type=module", "-e", program], { timeout: 60_000 }, (e, _stdout, stderr) => {
      if (e) reject(new Error(`${e.message}\n${stderr}`));
      else resolve(stderr);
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

const balances = async (db: Client): Promise<unknown[]> => (await db.query(Query.table("accounts").whole())).column("balance");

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

test("one process has the directory at a time", async (t) => {
  const path = directory(t);
  const here = await open(path);
  (await here.database("shop")).close();
  await assert.rejects(open(path), /in use/);
  await assert.rejects(elsewhere(path, `await database.open(path);`), /in use/);
  await here.close();
  assert.equal(await elsewhere(path, `const here = await database.open(path); console.log((await (await here.admin()).admin.listDatabases()).join()); await here.close();`), "shop");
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
    await code(ErrorCode.Unavailable, db.query(Query.table("accounts").whole()));
    // Asked for again, it is a new one.
    assert.deepEqual(await (await here.database("shop")).describe(), []);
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

test("a directory is opened as its settings say", async (t) => {
  for (const [cacheMb, sync] of [
    [3, false],
    [5, true],
  ] as const) {
    const path = directory(t);
    const archive = join(path, "..", "archive");
    const here = await open(path, { cacheMb, sync, lockWait: 0.2, archive });
    try {
      const db = await here.database("shop");
      await db.createTable(accounts());
      const syncs = async (): Promise<number> => numberBefore(await db.admin.stats(), "database shop:", "syncs of the log");
      const before = await syncs();
      for (let id = 1; id <= 5; id++) await db.insert(Insert.into("accounts").set("id", id).set("balance", 0));
      const report = await db.admin.stats();
      assert.equal(numberBefore(report, "cache:", "pages"), (cacheMb * 2 ** 20) / 8192, report);
      // Each of the five commits is synced, or none is.
      const synced = (await syncs()) - before;
      assert.ok(sync ? synced >= 5 : synced === 0, `${synced} syncs of the log for five commits, with sync ${sync}`);
      assert.ok(report.split("\n").some((line) => line.startsWith("archive of shop:")), report);
      // A write waits for the write lock as long as the directory says.
      const tx = await db.begin();
      await tx.update(Update.table("accounts").key([1]).set("balance", 1));
      const waited = await code(ErrorCode.LockTimeout, (await here.database("shop")).insert(Insert.into("accounts").set("id", 9).set("balance", 0)));
      assert.match(waited.message, /waited 200ms for the write lock/);
      await tx.rollback();
    } finally {
      await here.close();
    }
    assert.ok(readdirSync(archive).length > 0, `nothing was archived in ${archive}`);
  }
  // Unless given, or given as null, each setting is a server's.
  const here = await open(directory(t), { cacheMb: null, archive: undefined });
  try {
    assert.equal(numberBefore(await (await here.admin()).admin.stats(), "cache:", "pages"), (32 * 2 ** 20) / 8192);
  } finally {
    await here.close();
  }
});

test("a directory logs its slow statements, and plans its queries, as its settings say", async (t) => {
  const read = (plan: boolean, slow: boolean): Promise<string> =>
    errorsOf(
      directory(t),
      `const here = await database.open(path, { plan: ${plan}${slow ? ", slowStatement: 0" : ""} });
       const db = await here.database("shop");
       await db.createTable(new database.TableDef("items").column(new database.ColumnDef("id", database.Type.Int)).primaryKey(["id"]));
       for (let id = 1; id <= 10; id++) await db.insert(database.Insert.into("items").set("id", id));
       await db.query(database.Query.table("items").planned().filter(database.col("id").eq(3)));
       await here.close();`,
    );
  const query = (log: string): string => {
    const line = log.split("\n").find((line) => line.startsWith("database: slow:") && line.includes("query"));
    assert.ok(line, `no slow query in ${log}`);
    return line;
  };
  // Planned, the query reads the one row its key names; not, the whole table.
  assert.match(query(await read(true, true)), /read 0 index entries and 1 rows; chose /);
  assert.match(query(await read(false, true)), /read 0 index entries and 10 rows$/);
  assert.doesNotMatch(await read(true, false), /database: slow:/);
});

test("settings that cannot be are refused before anything is opened", async (t) => {
  const path = directory(t);
  for (const [settings, why] of [
    [{ cacheMb: -1 }, /cacheMb/],
    [{ cacheMb: 1.5 }, /cacheMb/],
    [{ lockWait: Number.NaN }, /lockWait/],
    [{ slowStatement: -1 }, /slowStatement/],
    [{ sync: "off" }, /sync/],
    [{ archive: "" }, /archive/],
    [{ archiveKeep: 36_500 * 86_400 + 1 }, /36500 days/],
    [{ cache: 3 }, /unknown setting, cache/],
    // What only the module can tell: a page cache of 2^64 bytes or more,
    // which no machine Node runs on can address.
    [{ cacheMb: 2 ** 44 }, /a page cache of 17592186044416 MB is more than this machine can address/],
  ] as [object, RegExp][]) {
    const refused = await code(ErrorCode.InvalidRequest, open(path, settings));
    assert.match(refused.message, /^invalid setting of the directory: /);
    assert.match(refused.message, why);
  }
  assert.ok(!existsSync(path), "a directory was made for settings that were refused");
});

test("serial begins a serial transaction on the directory's connection", async (t) => {
  const here = await open(directory(t));
  const database = await native.open(directory(t));
  try {
    // A client of the directory as `Embedded` makes one, on connections
    // that count the serial transactions they begin.
    let begun = 0;
    const shop = await database.database("shop");
    const db = await Client.connect(config("", 0, "shop", ""), (): Transport => {
      const connection = shop.connect();
      return { call: (frame) => connection.call(frame), close: () => connection.close(), beginSerial: (ms) => (begun++, connection.beginSerial!(ms)) };
    });
    await db.createTable(accounts());
    await db.insert(Insert.into("accounts").set("id", 1).set("balance", 100));
    const seen = await db.serial(async (tx) => {
      const seen = (await tx.get("accounts", [1]))!.int("balance");
      await tx.update(Update.table("accounts").key([1]).set("balance", col("balance").sub(30)));
      return seen;
    });
    assert.deepEqual([seen, begun], [100, 1]);
    assert.deepEqual(await balances(db), [70]);
    await assert.rejects(
      db.serial(async (tx) => {
        await tx.update(Update.table("accounts").key([1]).set("balance", 0));
        throw new Error("insufficient funds");
      }),
      /insufficient funds/,
    );
    assert.deepEqual([await balances(db), begun], [[70], 2]);
    db.close();
    // A client of `Embedded` does the same.
    const held = await here.database("shop");
    await held.createTable(accounts());
    assert.equal(await held.serial(async (tx) => (await tx.insert(Insert.into("accounts").set("id", 1).set("balance", 1))).affected), 1);
  } finally {
    await database.close();
    await here.close();
  }
});

test("a client's optimisticRuns: a transaction runs beside the other writers, or holds the write lock", async (t) => {
  const here = await open(directory(t));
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
