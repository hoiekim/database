// What `chrome.ts` has a real browser run: the package as a page uses it,
// in a worker, on the origin private file system. Each step reports to
// the server that served it, and the first goes on to the second, as a
// page loaded again, to read what the first kept.

import { ColumnDef, DbError, ErrorCode, Insert, Query, TableDef, Type, open } from "../lib/browser.js";

// A page's globals, which the types of Node do not describe.
declare const location: { search: string; assign(url: string): void };
declare const addEventListener: (type: string, listener: (event: { reason?: unknown; error?: unknown; message?: string }) => void) => void;

const step = new URLSearchParams(location.search).get("step") ?? "1";

async function report(result: { step: string; ok: boolean; error?: string }): Promise<void> {
  await fetch("/result", { method: "POST", body: JSON.stringify(result) });
}

function check(that: boolean, what: string): void {
  if (!that) throw new Error(what);
}

const same = (a: unknown, b: unknown): boolean => JSON.stringify(a) === JSON.stringify(b);

async function refused(attempt: Promise<unknown>, what: string): Promise<void> {
  const result = await attempt.then(
    (value) => ({ value }),
    (e: unknown) => ({ e }),
  );
  check("e" in result, `${what} was not refused`);
  const e = (result as { e: unknown }).e;
  check(e instanceof DbError && e.code === ErrorCode.Unavailable, `${what} was refused with ${String(e)}`);
}

const accounts = (): TableDef => new TableDef("accounts").column(new ColumnDef("id", Type.Int)).column(new ColumnDef("balance", Type.Int)).primaryKey(["id"]);

async function first(): Promise<void> {
  const here = await open("tests/shop-data");
  const db = await here.database("shop");
  await db.createTable(accounts());
  await db.insert(Insert.into("accounts").set("id", 1).set("balance", 10));
  await db.transaction(async (tx) => {
    await tx.insert(Insert.into("accounts").set("id", 2).set("balance", 20));
  });
  check(same((await db.query(Query.table("accounts"))).column("balance"), [10, 20]), "the rows written were not read back");
  // Held against every other worker of the site until it is closed.
  await refused(open("tests/shop-data"), "a second opening while it was open");

  // In memory: new, held against no one, and gone when closed.
  const memory = await open("tests/shop-data", { storage: "memory" });
  const kept = await memory.database("shop");
  check(same(await kept.describe(), []), "a directory in memory was not new");
  await kept.createTable(accounts());
  await memory.close();
  const again = await open("tests/shop-data", { storage: "memory" });
  check(same(await (await again.database("shop")).describe(), []), "a directory in memory was kept");
  await again.close();

  await here.close();
  await refused(db.ping(), "a client of a closed directory");
}

async function second(): Promise<void> {
  const here = await open("tests/shop-data");
  try {
    const db = await here.database("shop");
    check(same((await db.query(Query.table("accounts"))).column("balance"), [10, 20]), "the rows were not kept from the first loading");
    check(same(await (await here.admin()).admin.listDatabases(), ["shop"]), "the databases kept were not the one made");
  } finally {
    await here.close();
  }
  // Let go of once closed.
  await (await open("tests/shop-data")).close();
}

const failed = (e: unknown): Promise<void> => report({ step, ok: false, error: e instanceof Error ? `${e.message}\n${e.stack ?? ""}` : String(e) });
addEventListener("unhandledrejection", (event) => void failed(event.reason));
addEventListener("error", (event) => void failed(event.error ?? event.message));

try {
  await (step === "1" ? first() : second());
  await report({ step, ok: true });
  if (step === "1") location.assign("/?step=2");
} catch (e) {
  await failed(e);
}
