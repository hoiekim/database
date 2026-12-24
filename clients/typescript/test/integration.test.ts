// This client against a real server: every kind of request, over TCP.
// Or, with DATABASE_TEST_EMBEDDED (`server.ts`), against a directory
// held in this process, but for what only a server has.

import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { X509Certificate, randomBytes } from "node:crypto";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { createConnection, createServer, type AddressInfo, type Socket } from "node:net";
import { join } from "node:path";
import { after, before, describe, test } from "node:test";
import { createServer as createTlsServer } from "node:tls";
import { promisify } from "node:util";

import { Reader } from "../src/codec.js";
import { Conn } from "../src/conn.js";
import { dial, unlike } from "../src/socket.js";
import {
  Batch,
  Bound,
  CalendarDate,
  Client,
  ColumnDef,
  DbError,
  Decimal,
  Delete,
  ErrorCode,
  IndexDef,
  Insert,
  KeyRange,
  Moment,
  PRIMARY,
  Prepared,
  Query,
  Rights,
  TableDef,
  Timestamp,
  Type,
  Update,
  Uuid,
  col,
  configFromUrl,
  collect,
  concat,
  count,
  depth,
  excluded,
  exists,
  float,
  json,
  list,
  max,
  moveDatabase,
  now,
  old,
  param,
  rank,
  scalar,
  sum,
  val,
  type Config,
  type Db,
  type Tls,
  type Transaction,
  type ast,
} from "../src/index.js";
import { AUTHORITY, Certificates, Factored, SERVER, noOpenssl, type Made } from "./certificates.js";
import { EMBEDDED, PASSWORD, Server, binary, fixture } from "./server.js";
import { ordersByTag } from "./summary.js";

const path = binary();
const run = promisify(execFile);
/**
 * Connects as the Config of `argv[2]` (JSON) says, with the package at
 * `argv[1]`, and prints "accepted", or why not: run in a process of its
 * own, whose system authorities NODE_EXTRA_CA_CERTS adds to.
 */
const ON_SYSTEM = `const { Client } = await import(process.argv[1]);
try {
  const db = await Client.connect(JSON.parse(process.argv[2]));
  await db.ping();
  db.close();
  console.log("accepted");
} catch (e) {
  console.log(String(e));
}`;
const skip = path === null && !EMBEDDED ? "no server binary: run `cargo build -p hoie-database`, or set DATABASE_BIN" : false;
/** For what only a server has: passwords and roles, TLS, a dump, a restart, the frames on its socket. */
const serverAlone = EMBEDDED ? "only a server has this, and with DATABASE_TEST_EMBEDDED there is none" : skip;

async function code(expected: ErrorCode, attempt: Promise<unknown>): Promise<DbError> {
  let caught: unknown;
  await assert.rejects(attempt, (e) => {
    caught = e;
    return true;
  });
  assert.ok(caught instanceof DbError, String(caught));
  assert.equal(caught.codeName, new DbError(expected, "").codeName, caught.message);
  return caught;
}

const users = (): TableDef =>
  new TableDef("users")
    .column(new ColumnDef("id", Type.Int).autoIncrement())
    .column(new ColumnDef("name", Type.Text))
    .column(new ColumnDef("email", Type.Text).nullable())
    .column(new ColumnDef("age", Type.Int).default(0))
    .column(new ColumnDef("created", Type.Timestamp).defaultNow())
    .primaryKey(["id"])
    .unique("users_name_key", ["name"])
    .index(new IndexDef("users_email").onExpr(col("email").lower()).unique().filter(col("email").isNotNull()))
    .check("age_not_negative", col("age").ge(0));

const orders = (): TableDef =>
  new TableDef("orders")
    .column(new ColumnDef("id", Type.Uuid).defaultRandomUuid())
    .column(new ColumnDef("user_id", Type.Int))
    .column(new ColumnDef("day", Type.Date))
    .column(new ColumnDef("amount", Type.decimal(15, 2)))
    .column(new ColumnDef("paid", Type.Bool).default(false))
    .primaryKey(["id"])
    .index(new IndexDef("orders_user_day").on(["user_id"]).onDesc("day").on(["id"]))
    .foreignKey(["user_id"], "users", "cascade");

const day = (n: number): CalendarDate => CalendarDate.fromYmd(2026, 1, n);
const text = (values: unknown[]): string[] => values.map(String);

describe(EMBEDDED ? "against a directory held in this process" : "against a server", { skip }, () => {
  let server: Server;
  const opened: Client[] = [];

  before(async () => {
    server = EMBEDDED ? await Server.hold() : await Server.start(path!);
  });

  after(async () => {
    for (const client of opened) client.close();
    await server?.stop();
  });

  /** A database of its own for each test. */
  async function fresh(): Promise<[string, Client]> {
    const name = `t_${randomBytes(6).toString("hex")}`;
    const db = await server.client(name);
    opened.push(db);
    return [name, db];
  }

  async function another(name: string, settings: Partial<Config> = {}): Promise<Client> {
    const db = await server.client(name, settings);
    opened.push(db);
    return db;
  }

  test("tables, columns and indexes", async () => {
    const [, db] = await fresh();
    await db.createTable(users());
    await db.createTable(orders());
    await code(ErrorCode.AlreadyExists, db.createTable(users()));
    await db.createTableIfNotExists(users());

    // What the server holds is what was sent, read back through the
    // decoders for definitions, expressions and types.
    const described = new Map((await db.describe()).map((t) => [t.name, t]));
    assert.deepEqual([...described.keys()].sort(), ["orders", "users"]);
    assert.deepEqual(described.get("users"), users().spec);
    // But for a foreign key to a primary key, whose columns the server has filled in.
    const sent = orders().spec;
    assert.deepEqual(sent.foreignKeys[0]!.refColumns, []);
    const stored = { ...sent, foreignKeys: [{ ...sent.foreignKeys[0]!, refColumns: ["id"] }] };
    assert.deepEqual(described.get("orders"), stored);
    assert.deepEqual(await db.describeTable("orders"), stored);
    assert.equal(await db.describeTable("nothing"), null);

    await db.addColumn("users", new ColumnDef("tags", Type.list(Type.Text)).default(["new"]));
    await db.addColumnIfNotExists("users", new ColumnDef("tags", Type.list(Type.Text)));
    await db.createIndex("users", new IndexDef("users_tags").onEach(col("tags")));
    await db.createIndexIfNotExists("users", new IndexDef("users_tags").onEach(col("tags")));
    await db.insert(Insert.into("users").set("name", "ann"));
    const tagged = await db.query(Query.table("users").index("users_tags", KeyRange.eq(["new"])));
    assert.deepEqual(tagged.column("name"), ["ann"]);
    const table = await db.describeTable("users");
    assert.deepEqual(table?.columns.find((c) => c.name === "tags")?.type, Type.list(Type.Text));
    assert.ok(table?.indexes.some((i) => i.name === "users_tags"));

    await db.dropIndex("users", "users_tags");
    await db.dropIndexIfExists("users", "users_tags");
    await code(ErrorCode.NotFound, db.dropIndex("users", "users_tags"));
    await db.dropColumn("users", "tags");
    await db.dropColumnIfExists("users", "tags");
    await db.dropTable("orders");
    await db.dropTableIfExists("orders");
    await code(ErrorCode.NotFound, db.dropTable("orders"));
    await code(ErrorCode.NotFound, db.query(Query.table("orders").whole()));
  });

  test("summary indexes: made with a table and on one, described, kept by every write", async () => {
    const [, db] = await fresh();
    // With its table: the index of the golden vector, which the Rust
    // client builds to the same bytes (`builders.test.ts`).
    const table = new TableDef("orders")
      .column(new ColumnDef("id", Type.Int))
      .column(new ColumnDef("customer", Type.Text))
      .column(new ColumnDef("tags", Type.list(Type.Text)).default([]))
      .column(new ColumnDef("amount", Type.Int))
      .column(new ColumnDef("paid", Type.Bool).default(false))
      .column(new ColumnDef("note", Type.Text).nullable().keepStart(64))
      .primaryKey(["id"])
      .index(ordersByTag());
    await db.createTable(table);
    assert.deepEqual(await db.describeTable("orders"), table.spec);

    const add = (id: number, customer: string, tags: string[], amount: number, paid = false) =>
      db.insert(Insert.into("orders").set("id", id).set("customer", customer).set("tags", tags).set("amount", amount).set("paid", paid));
    await add(1, "ann", ["a", "b"], 10);
    await add(2, "ann", ["a"], 5, true);
    await add(3, "bob", ["b"], 7);
    await add(4, "bob", [], 3); // under no tag: in no group of `orders_by_tag`
    await add(5, "ann", ["a"], -1); // left out by the index's filter

    // On a table that exists, and has rows: they are counted at once.
    const byCustomer = new IndexDef("orders_by_customer").on(["customer"]).summary(["customer"], [["count", count()], ["total", sum(col("amount"))]]);
    await db.createIndex("orders", byCustomer);
    await db.createIndexIfNotExists("orders", byCustomer);
    const described = await db.describeTable("orders");
    assert.deepEqual(described?.indexes, [ordersByTag().spec, byCustomer.spec]);
    assert.deepEqual(described?.columns.find((c) => c.name === "note")?.keepStart, 64);

    const groups = async (index: string, range: KeyRange = KeyRange.all()) => (await db.query(Query.table("orders").index(index, range))).objects();
    const tag = (tag: string, count: number, unpaid: number, total: number, least: number, most: number) => ({ customer: "ann", tag, count, unpaid, total, least, most });
    assert.deepEqual(await groups("orders_by_tag", KeyRange.eq(["ann"])), [tag("a", 2, 1, 15, 5, 10), tag("b", 1, 1, 10, 10, 10)]);
    assert.deepEqual(await groups("orders_by_tag", KeyRange.eq(["bob"])), [{ customer: "bob", tag: "b", count: 1, unpaid: 1, total: 7, least: 7, most: 7 }]);
    assert.deepEqual(await groups("orders_by_customer"), [
      { customer: "ann", count: 3, total: 14 },
      { customer: "bob", count: 2, total: 10 },
    ]);

    // An update moves a row between groups and changes its totals.
    await db.update(Update.table("orders").key([2]).set("amount", 20).set("tags", ["b"]));
    assert.deepEqual(await groups("orders_by_tag", KeyRange.eq(["ann"])), [tag("a", 1, 1, 10, 10, 10), tag("b", 2, 1, 30, 10, 20)]);
    await db.update(Update.table("orders").key([1]).set("paid", true));
    assert.deepEqual(await groups("orders_by_tag", KeyRange.eq(["ann"])), [tag("a", 1, 0, 10, 10, 10), tag("b", 2, 0, 30, 10, 20)]);
    // A delete takes a row out, and a group with no rows left goes.
    await db.delete(Delete.from("orders").key([1]));
    assert.deepEqual(await groups("orders_by_tag", KeyRange.eq(["ann"])), [tag("b", 1, 0, 20, 20, 20)]);
    assert.deepEqual(await groups("orders_by_customer"), [
      { customer: "ann", count: 2, total: 19 },
      { customer: "bob", count: 2, total: 10 },
    ]);
    // The rows of a summary are filtered and ordered as any table's.
    const busiest = await db.query(Query.table("orders").index("orders_by_customer", KeyRange.all()).filter(col("total").gt(15)).orderBy(col("total").desc()));
    assert.deepEqual(busiest.column("customer"), ["ann"]);

    await db.dropIndex("orders", "orders_by_customer");
    assert.deepEqual((await db.describeTable("orders"))?.indexes, [ordersByTag().spec]);
  });

  test("every kind of value comes back as it went", async () => {
    const [, db] = await fresh();
    await db.createTable(
      new TableDef("things")
        .column(new ColumnDef("id", Type.Int))
        .column(new ColumnDef("flag", Type.Bool).nullable())
        .column(new ColumnDef("n", Type.Int).nullable())
        .column(new ColumnDef("x", Type.Float).nullable())
        .column(new ColumnDef("money", Type.decimal(15, 2)).nullable())
        .column(new ColumnDef("exact", Type.Decimal).nullable())
        .column(new ColumnDef("text", Type.Text).nullable())
        .column(new ColumnDef("blob", Type.Bytes).nullable())
        .column(new ColumnDef("uid", Type.Uuid).nullable())
        .column(new ColumnDef("at", Type.Timestamp).nullable())
        .column(new ColumnDef("day", Type.Date).nullable())
        .column(new ColumnDef("doc", Type.Json).nullable())
        .column(new ColumnDef("tags", Type.list(Type.Text)).nullable())
        .column(new ColumnDef("grid", Type.list(Type.list(Type.Int))).nullable())
        .primaryKey(["id"]),
    );
    const columns = ["id", "flag", "n", "x", "money", "exact", "text", "blob", "uid", "at", "day", "doc", "tags", "grid"];
    const uid = Uuid.parse("6f9619ff-8b86-d011-b42d-00c04fc964ff");
    const at = new Timestamp(1_772_706_030_123_456n);
    await db.insert(
      Insert.into("things")
        .columns(columns)
        .values([1, true, -(2n ** 63n), 1.5, Decimal.parse("12.34"), Decimal.parse("-0.000001"), "héllo, wörld: 日本語 🚀", new Uint8Array([0, 255, 7]), uid, at, day(5), { b: 1, a: [1, 2.5, null, { k: "v" }] }, ["a", "b"], [[1, 2], [], [3]]])
        .values([2, false, 2n ** 63n - 1n, float(-Infinity), Decimal.parse("5"), Decimal.parse("123456789012345678.90"), "", new Uint8Array(), new Uuid(new Uint8Array(16)), new Date(1500), CalendarDate.parse("0001-01-01"), json("just text"), [], null])
        .values([3, ...Array<null>(13).fill(null)]),
    );

    const rows = await db.query(Query.table("things").whole());
    assert.deepEqual(rows.columns, columns);
    assert.equal(rows.affected, 3);
    const [one, two, three] = rows.rows as [(typeof rows.rows)[0], (typeof rows.rows)[0], (typeof rows.rows)[0]];
    assert.deepEqual([one.get("id"), one.get("flag"), one.get("n"), one.get("x")], [1, true, -(2n ** 63n), 1.5]);
    assert.equal(String(one.get("money")), "12.34");
    assert.equal(String(one.get("exact")), "-0.000001");
    assert.equal(one.get("text"), "héllo, wörld: 日本語 🚀");
    assert.deepEqual([...(one.get("blob") as Uint8Array)], [0, 255, 7]);
    assert.ok((one.get("uid") as Uuid).equals(uid));
    // A timestamp keeps its microseconds, which a Date would drop.
    assert.equal((one.get("at") as Timestamp).micros, at.micros);
    assert.equal(String(one.get("at")), "2026-03-05T10:20:30.123456Z");
    assert.equal(String(one.get("day")), "2026-01-05");
    // JSON comes back parsed, its keys in the stored order.
    assert.deepEqual(one.get("doc"), { a: [1, 2.5, null, { k: "v" }], b: 1 });
    assert.deepEqual(Object.keys(one.get("doc") as object), ["a", "b"]);
    assert.deepEqual(one.get("tags"), ["a", "b"]);
    assert.deepEqual(one.get("grid"), [[1, 2], [], [3]]);

    assert.equal(two.get("n"), 2n ** 63n - 1n);
    assert.equal(two.bigint("n"), 2n ** 63n - 1n);
    assert.equal(two.get("x"), -Infinity);
    // A decimal column keeps its scale: 5 in a (15, 2) column is 5.00.
    assert.equal(String(two.get("money")), "5.00");
    assert.equal(String(two.get("exact")), "123456789012345678.90");
    assert.deepEqual([two.get("text"), (two.get("blob") as Uint8Array).length, String(two.get("uid"))], ["", 0, "00000000-0000-0000-0000-000000000000"]);
    // A Date was written to the millisecond.
    assert.equal((two.get("at") as Timestamp).micros, 1_500_000n);
    assert.equal(String(two.get("day")), "0001-01-01");
    assert.equal(two.get("doc"), "just text");
    assert.deepEqual(two.get("tags"), []);
    assert.deepEqual(three.values, [3, ...Array<null>(13).fill(null)]);

    // Values as keys and in expressions.
    assert.ok(((await db.get("things", [1]))?.get("uid") as Uuid).equals(uid));
    const ids = async (q: Query): Promise<unknown[]> => (await db.query(q.select("id", col("id")))).column();
    assert.deepEqual(await ids(Query.table("things").planned().filter(col("at").eq(at))), [1]);
    assert.deepEqual(await ids(Query.table("things").planned().filter(col("money").gt(Decimal.parse("5.001")))), [1]);
    assert.deepEqual(await ids(Query.table("things").planned().filter(col("doc").jsonText(["a", 3, "k"]).eq("v"))), [1]);
    // A whole number given to a float column is widened by the server.
    await db.update(Update.table("things").key([3]).set("x", 2));
    assert.equal((await db.get("things", [3]))?.get("x"), 2);

    // Keys that look like array indices come first in a JavaScript
    // object whatever the stored order; read as text, the JSON keeps it.
    await db.update(Update.table("things").key([3]).set("doc", { "2": 1, b: 2, "10": 3 }));
    const doc = await db.queryOne(Query.table("things").key([3]).select("doc", col("doc")).select("text", col("doc").cast(Type.Text)));
    assert.deepEqual(Object.keys(doc.get("doc") as object), ["2", "10", "b"]);
    assert.deepEqual([...(doc.get("text") as string).matchAll(/"(\w+)":/g)].map((m) => m[1]), ["2", "b", "10"]);

    // What JavaScript cannot send is refused before it is sent.
    assert.throws(() => Query.row().select("v", val(2n ** 63n)), RangeError);
    assert.throws(() => Query.row().select("v", val(new Map() as never)), TypeError);
    assert.equal((await db.queryOne(Query.row().select("v", val(1)))).get("v"), 1);
  });

  test("a text that begins with a byte-order mark comes back with it", async () => {
    // A mail body can begin with U+FEFF. The server keeps it; so must
    // what reads it back.
    const [, db] = await fresh();
    await db.createTable(
      new TableDef("mails")
        .column(new ColumnDef("id", Type.Int))
        .column(new ColumnDef("body", Type.Text))
        .column(new ColumnDef("doc", Type.Json))
        .column(new ColumnDef("tags", Type.list(Type.Text)))
        .primaryKey(["id"]),
    );
    const [only, letter, twice] = ["\uFEFF", "\uFEFFDear Ann,", "\uFEFF\uFEFFtwice"] as const;
    await db.insert(
      Insert.into("mails")
        .columns(["id", "body", "doc", "tags"])
        .values([1, only, json(only), [only]])
        .values([2, letter, { body: letter }, ["\uFEFFa", "b"]])
        .values([3, twice, json(twice), []]),
    );

    const rows = await db.query(
      Query.table("mails").whole()
        .select("body", col("body"))
        .select("doc", col("doc"))
        .select("tags", col("tags"))
        .select("bytes", col("body").octetLength())
        .select("chars", col("body").length()),
    );
    assert.deepEqual(rows.column("body"), [only, letter, twice]);
    // What the server holds, measured there: the mark is three bytes and one character.
    assert.deepEqual(rows.column("bytes"), [3, 12, 11]);
    assert.deepEqual(rows.column("chars"), [1, 10, 7]);
    assert.deepEqual(rows.column("doc"), [only, { body: letter }, twice]);
    assert.deepEqual(rows.column("tags"), [[only], ["\uFEFFa", "b"], []]);

    // A member of a JSON value read out as text, and a row found by the mark alone.
    const member = await db.queryOne(Query.table("mails").key([2]).select("v", col("doc").jsonText(["body"])));
    assert.equal(member.get("v"), letter);
    assert.equal((await db.get("mails", [1]))?.get("body"), only);
    const found = await db.query(Query.table("mails").planned().filter(col("body").eq(only)).select("id", col("id")));
    assert.deepEqual(found.column("id"), [1]);
  });

  test("insert, upsert, update and delete, with returning", async () => {
    const [, db] = await fresh();
    await db.createTable(users());
    const inserted = await db.insert(Insert.into("users").set("name", "ann").set("email", "Ann@Example.com").returning(["id", "created"]));
    assert.equal(inserted.affected, 1);
    const ann = inserted.one();
    assert.equal(ann.get("id"), 1);
    const created = ann.get("created");
    assert.ok(created instanceof Timestamp);
    assert.ok(Math.abs(created.toDate().getTime() - (await db.now()).toDate().getTime()) < 60_000);

    const several = await db.insert(Insert.into("users").columns(["name", "age"]).values(["bob", 30]).values(["cy", 40]).returningAll());
    assert.equal(several.affected, 2);
    assert.deepEqual(several.columns, ["id", "name", "email", "age", "created"]);
    assert.deepEqual(several.column("name"), ["bob", "cy"]);

    // An upsert on the name: the existing row is updated, the proposed
    // values read through excluded().
    const upsert = Insert.into("users")
      .set("name", "bob")
      .set("age", 31)
      .onConflictUpdate("users_name_key")
      .update("age", excluded("age").add(col("age")))
      .returning(["id", "age"])
      .returningExpr("was", old("age"));
    assert.deepEqual((await db.insert(upsert)).one().toObject(), { id: 2, age: 61, was: 30 });
    const skipped = await db.insert(Insert.into("users").set("name", "bob").onConflictDoNothing());
    assert.deepEqual([skipped.affected, skipped.length], [0, 0]);
    const copied = await db.insert(
      Insert.into("users")
        .columns(["name", "age"])
        .fromQuery(Query.table("users").whole().select("name", concat([col("name"), "2"])).select("age", col("age"))),
    );
    assert.equal(copied.affected, 3);

    // Compare-and-swap: the count is the answer.
    const swap = Update.table("users").key([1]).filter(col("age").eq(0)).set("age", col("age").add(1)).returning(["age"]).returningExpr("was", old("age"));
    assert.deepEqual((await db.update(swap)).one().toObject(), { age: 1, was: 0 });
    assert.equal((await db.update(swap)).affected, 0);
    assert.equal((await db.update(Update.table("users").planned().filter(col("age").ge(30)).set("age", col("age").add(100)))).affected, 4);

    const gone = await db.delete(Delete.from("users").key([3]).returning(["name"]));
    assert.equal(gone.one().get("name"), "cy");
    assert.equal(await db.get("users", [3]), null);
    assert.equal((await db.delete(Delete.from("users").planned().filter(col("name").like("%2")))).affected, 3);
    assert.deepEqual((await db.query(Query.table("users").whole())).column("name"), ["ann", "bob"]);
  });

  test("a query with a range, a join, a filter and aggregates", async () => {
    const [, db] = await fresh();
    await db.createTable(users());
    await db.createTable(orders());
    await db.insert(Insert.into("users").columns(["name", "age"]).values(["ann", 30]).values(["bob", 40]).values(["cy", 50]));
    let insert = Insert.into("orders").columns(["user_id", "day", "amount", "paid"]);
    for (const user of [1, 2, 3]) {
      for (let n = 1; n <= 10; n++) insert = insert.values([user, day(n), new Decimal(BigInt(n * user * 25), 2), n % 2 === 0]);
    }
    assert.equal((await db.insert(insert)).affected, 30);

    // The newest five of one user, through the index, in its order.
    const page = await db.query(Query.table("orders").index("orders_user_day", KeyRange.eq([2])).limit(5).columns(["day", "amount"]));
    assert.deepEqual(text(page.column("day")), [10, 9, 8, 7, 6].map((n) => String(day(n))));
    assert.equal(String(page.rows[0]!.get("amount")), "5.00");
    // The next page: the entries after a cursor (on a descending key, earlier days).
    const cursor = KeyRange.within([2], Bound.excluded([day(6)]), Bound.Unbounded);
    assert.deepEqual(text((await db.query(Query.table("orders").index("orders_user_day", cursor).limit(2))).column("day")), ["2026-01-05", "2026-01-04"]);
    const backwards = await db.query(Query.table("orders").index("orders_user_day", KeyRange.eq([2])).reverse().limit(1));
    assert.deepEqual(text(backwards.column("day")), ["2026-01-01"]);

    // Two users' orders joined to their users, filtered, grouped, counted.
    const report = await db.query(
      Query.table("orders")
        .alias("o")
        .indexRanges("orders_user_day", [KeyRange.eq([1]), KeyRange.eq([3])])
        .join(Query.table("users").alias("u").key([col("o.user_id")]).filter(col("u.age").ge(30)))
        .filter(col("o.day").between(day(3), day(8)))
        .groupBy([col("u.name")])
        .select("name", col("u.name"))
        .select("orders", count())
        .select("paid", count().filter(col("o.paid")))
        .select("total", sum(col("o.amount")))
        .select("largest", max(col("o.amount")))
        .select("days", collect(col("o.day")).distinct())
        .orderBy(col("name").desc()),
    );
    assert.deepEqual(report.columns, ["name", "orders", "paid", "total", "largest", "days"]);
    const [cy, ann] = report.rows as [(typeof report.rows)[0], (typeof report.rows)[0]];
    assert.deepEqual(text(cy.values.slice(0, 5)), ["cy", "6", "3", "24.75", "6.00"]);
    assert.deepEqual(text(ann.values.slice(0, 5)), ["ann", "6", "3", "8.25", "2.00"]);
    assert.deepEqual(text(ann.get("days") as unknown[]).sort(), [3, 4, 5, 6, 7, 8].map((n) => String(day(n))));

    // A left join keeps the rows without a match; a subquery reads the enclosing row.
    await db.insert(Insert.into("users").set("name", "dee"));
    const own = (): Query => Query.table("orders").index("orders_user_day", KeyRange.eq([col("u.id")]));
    const counted = await db.query(
      Query.table("users")
        .alias("u").whole()
        .leftJoin(own().alias("o").limit(1))
        .select("name", col("u.name"))
        .select("latest", col("o.day"))
        .select("orders", scalar(own().select("n", count())))
        .select("any", exists(own())),
    );
    const objects = counted.objects();
    assert.deepEqual({ ...objects[0], latest: String(objects[0]!.latest) }, { name: "ann", latest: "2026-01-10", orders: 10, any: true });
    assert.deepEqual(objects[3], { name: "dee", latest: null, orders: 0, any: false });

    const paged = await db.query(Query.table("orders").planned().filter(col("paid")).orderBy(col("amount").desc()).orderBy(col("day")).offset(2).limit(3).withTotal().columns(["amount"]));
    assert.deepEqual([paged.length, paged.affected, paged.total], [3, 3, 15]);
    assert.deepEqual(text(paged.column()), ["5.00", "4.50", "4.00"]);
    const row = await db.queryOne(Query.row().select("sum", val(1).add(2)).select("text", val("a").upper()).select("list", list([1, "b"])));
    assert.deepEqual(row.toObject(), { sum: 3, text: "A", list: [1, "b"] });
    assert.equal(await db.queryOpt(Query.table("users").key([99])), null);
    await code(ErrorCode.NotFound, db.queryOne(Query.table("users").key([99])));
    await code(ErrorCode.InvalidRequest, db.queryOne(Query.table("users").whole()));
  });

  test("trees and full-text search", async () => {
    const [, db] = await fresh();
    await db.createTable(
      new TableDef("pages")
        .column(new ColumnDef("id", Type.Int))
        .column(new ColumnDef("parent_id", Type.Int).nullable())
        .column(new ColumnDef("title", Type.Text))
        .primaryKey(["id"])
        .index(new IndexDef("pages_parent").on(["parent_id", "id"]))
        .index(new IndexDef("pages_search").fullText("english", [[col("title"), 1.0]])),
    );
    let insert = Insert.into("pages").columns(["id", "parent_id", "title"]);
    const pages: [number, number | null, string][] = [
      [1, null, "Invoices"],
      [2, 1, "Overdue invoices"],
      [3, 1, "Paid"],
      [4, 2, "An overdue invoice from March"],
      [5, 4, "Notes"],
    ];
    for (const page of pages) insert = insert.values(page);
    await db.insert(insert);
    const up = await db.query(Query.table("pages").ancestors([[5]], "parent_id").select("id", col("id")).select("depth", depth()));
    assert.deepEqual(
      up.rows.map((r) => r.values),
      [
        [5, 0],
        [4, 1],
        [2, 2],
        [1, 3],
      ],
    );
    const down = await db.query(Query.table("pages").descendants([[1]], "parent_id", "pages_parent").stopAt(col("id").eq(4)).maxDepth(3).select("id", col("id")));
    assert.deepEqual(down.column(), [1, 2, 3, 4]);
    assert.deepEqual((await db.query(Query.table("pages").index("pages_parent", KeyRange.is([null])))).column("id"), [1]);
    assert.equal((await db.query(Query.table("pages").index("pages_parent", KeyRange.eq([null])))).length, 0);
    const hits = await db.query(Query.table("pages").search("pages_search", [], "invoice overdue").select("id", col("id")).select("rank", rank()).orderBy(rank().desc()));
    assert.deepEqual(hits.column("id").sort(), [2, 4]);
    assert.ok(hits.rows.every((r) => typeof r.get("rank") === "number" && (r.get("rank") as number) > 0));
    const prefixed = await db.query(Query.table("pages").search("pages_search", [], "inv").matchPrefix().select("id", col("id")));
    assert.deepEqual(prefixed.column().sort(), [1, 2, 4]);
  });

  test("a result larger than a frame arrives whole", async () => {
    const [name, db] = await fresh();
    await db.createTable(new TableDef("big").column(new ColumnDef("id", Type.Int)).column(new ColumnDef("body", Type.Text)).primaryKey(["id"]));
    const body = "0123456789abcdef".repeat(8192); // 128 KiB
    for (let start = 0; start < 48; start += 8) {
      let insert = Insert.into("big").columns(["id", "body"]);
      for (let n = start; n < start + 8; n++) insert = insert.values([n, `${n}:${body}`]);
      await db.insert(insert);
    }
    const rows = await db.query(Query.table("big").whole());
    assert.deepEqual([rows.length, rows.affected], [48, 48]);
    assert.ok(rows.rows.every((row) => row.get("body") === `${row.int("id")}:${body}`));

    // On the wire it was several frames, all but the last marked so.
    if (EMBEDDED) return;
    const conn = await Conn.open(server.config(name));
    try {
      await conn.send({ kind: "query", query: Query.table("big").whole().spec });
      const frames: (ast.Response & { kind: "rows" })[] = [];
      do {
        const frame = await conn.receive();
        assert.equal(frame.kind, "rows");
        if (frame.kind === "rows") frames.push(frame);
      } while (frames.at(-1)!.more);
      conn.settle();
      assert.ok(frames.length > 1);
      assert.ok(frames.every((f) => f.affected === 48n));
      assert.equal(
        frames.reduce((n, f) => n + f.rows.length, 0),
        48,
      );
    } finally {
      conn.close();
    }
  });

  test("a dump read slowly holds the server back", { skip: serverAlone }, async () => {
    const [name, db] = await fresh();
    await db.createTable(new TableDef("blobs").column(new ColumnDef("id", Type.Int)).column(new ColumnDef("body", Type.Bytes)).primaryKey(["id"]));
    for (let id = 0; id < 16; id++) await db.insert(Insert.into("blobs").set("id", id).set("body", randomBytes(1 << 20)));

    // A dump taken a frame at a time, slower than the server sends it:
    // what has arrived and not been read stays near the high-water mark
    // instead of growing to the whole dump.
    const conn = await Conn.open(server.config(name));
    const unread = (): number => (conn as unknown as { buffered: number }).buffered;
    let most = 0;
    let total = 0;
    try {
      await conn.send({ kind: "admin", admin: { kind: "dump", databases: [] } });
      for (;;) {
        const frame = await conn.receive();
        if (frame.kind !== "chunk") {
          assert.equal(frame.kind, "ok");
          break;
        }
        total += frame.bytes.length;
        await new Promise((resolve) => setTimeout(resolve, 20));
        most = Math.max(most, unread());
      }
      conn.settle();
    } finally {
      conn.close();
    }
    assert.ok(total > 16 << 20, String(total));
    assert.ok(most < 4 << 20, `${most} bytes waited unread`);

    // Admin.dump with a slow `write` gets the whole of it.
    let written = 0;
    const counted = await db.admin.dump(async (chunk) => {
      written += chunk.length;
      await new Promise((resolve) => setTimeout(resolve, 1));
    });
    assert.equal(counted, written);
    assert.ok(written > 16 << 20);
  });

  test("errors carry their code and what was broken", async () => {
    const [, db] = await fresh();
    await db.createTable(users());
    await db.createTable(orders());
    await db.insert(Insert.into("users").set("name", "ann").set("email", "ann@example.com"));
    const duplicate = await code(ErrorCode.UniqueViolation, db.insert(Insert.into("users").set("name", "ann")));
    assert.deepEqual([duplicate.constraint, duplicate.table], ["users_name_key", "users"]);
    assert.ok(duplicate.violates("users_name_key") && duplicate.isUniqueViolation);
    const primary = await code(ErrorCode.UniqueViolation, db.insert(Insert.into("users").set("id", 1).set("name", "other")));
    assert.equal(primary.constraint, PRIMARY);
    const expression = await code(ErrorCode.UniqueViolation, db.insert(Insert.into("users").set("name", "ann2").set("email", "ANN@example.com")));
    assert.equal(expression.constraint, "users_email");
    assert.equal((await code(ErrorCode.NotNullViolation, db.insert(Insert.into("users").set("email", "x@example.com")))).constraint, "name");
    assert.equal((await code(ErrorCode.CheckViolation, db.insert(Insert.into("users").set("name", "neg").set("age", -1)))).constraint, "age_not_negative");
    const orphan = Insert.into("orders").set("user_id", 99).set("day", day(1)).set("amount", 1);
    assert.equal((await code(ErrorCode.ForeignKeyViolation, db.insert(orphan))).constraint, "orders_user_id_fkey");
    await code(ErrorCode.TypeMismatch, db.insert(Insert.into("users").set("name", 5)));
    await code(ErrorCode.TypeMismatch, db.query(Query.table("users").planned().filter(col("name").eq(5))));
    await code(ErrorCode.NotFound, db.query(Query.table("nothing").whole()));
    await code(ErrorCode.NotFound, db.query(Query.table("users").index("no_such_index", KeyRange.all())));
    await code(ErrorCode.Arithmetic, db.query(Query.row().select("x", val(1).div(0))));
    await code(ErrorCode.OutOfRange, db.insert(Insert.into("orders").set("user_id", 1).set("day", day(1)).set("amount", Decimal.parse("1e14"))));
    // An error is an answer: the connection carries on, and nothing was written.
    assert.deepEqual((await db.query(Query.table("users").whole())).column("name"), ["ann"]);
    // A delete takes its children with it, as the foreign key says.
    await db.insert(Insert.into("orders").set("user_id", 1).set("day", day(1)).set("amount", 1));
    assert.equal((await db.delete(Delete.from("users").key([1]))).affected, 1);
    assert.equal((await db.query(Query.table("orders").whole())).length, 0);
  });

  async function accounts(): Promise<[string, Client]> {
    const [name, db] = await fresh();
    await db.createTable(new TableDef("accounts").column(new ColumnDef("id", Type.Int)).column(new ColumnDef("balance", Type.Int)).primaryKey(["id"]));
    await db.insert(Insert.into("accounts").columns(["id", "balance"]).values([1, 100]).values([2, 100]));
    return [name, db];
  }

  const balance = async (db: Db, account: number): Promise<number> => (await db.get("accounts", [account]))!.int("balance");
  const setBalance = (account: number, value: number): Update => Update.table("accounts").key([account]).set("balance", value);
  const bump = Update.table("accounts").key([1]).set("balance", col("balance").add(1));

  test("commit and rollback", async () => {
    const [, db] = await accounts();
    let tx = await db.begin();
    await tx.update(setBalance(1, 50));
    assert.equal(await balance(tx, 1), 50);
    // Nobody else sees it until the commit.
    assert.equal(await balance(db, 1), 100);
    await tx.commit();
    assert.equal(await balance(db, 1), 50);
    assert.ok(tx.ended);
    await code(ErrorCode.TransactionAborted, tx.query(Query.table("accounts").whole()));
    await code(ErrorCode.TransactionAborted, tx.commit());

    tx = await db.beginOptimistic();
    await tx.update(setBalance(1, 0));
    await tx.rollback();
    assert.equal(await balance(db, 1), 50);
    assert.equal(await db.exclusive(async (tx) => (await tx.update(setBalance(1, 60))).affected), 1);
    assert.equal(await balance(db, 1), 60);
    await assert.rejects(
      db.exclusive(async (tx) => {
        await tx.update(setBalance(1, 0));
        throw new Error("changed my mind");
      }),
      /changed my mind/,
    );
    assert.equal(await balance(db, 1), 60);
    // Requests made at once on one transaction go one after another.
    const both = await db.exclusive((tx) => Promise.all([balance(tx, 1), balance(tx, 2)]));
    assert.deepEqual(both, [60, 100]);
  });

  // Against a server `serial` is `exclusive`; against a directory held in
  // this process (DATABASE_TEST_EMBEDDED) it begins a serial transaction,
  // and the same holds of it.
  test("serial runs its work once, alone, and gives the caller its outcome", async () => {
    const [, db] = await accounts();
    let runs = 0;
    const seen = await db.serial(async (tx) => {
      runs++;
      const seen = await balance(tx, 1);
      await tx.update(setBalance(1, seen - 30));
      return seen;
    });
    assert.deepEqual([seen, runs], [100, 1]);
    assert.equal(await balance(db, 1), 70);
    // What `work` throws is the caller's, and nothing of it is written.
    await assert.rejects(
      db.serial(async (tx) => {
        await tx.update(setBalance(1, 0));
        throw new Error("insufficient funds");
      }),
      /insufficient funds/,
    );
    assert.equal(await balance(db, 1), 70);
    // A statement that fails fails the call, and the rest goes with it.
    await code(
      ErrorCode.UniqueViolation,
      db.serial(async (tx) => {
        await tx.update(setBalance(2, 0));
        await tx.insert(Insert.into("accounts").set("id", 1).set("balance", 0));
      }),
    );
    assert.equal(await balance(db, 2), 100);
    // Work that ends the transaction itself: its rollback is kept, and its error given.
    await assert.rejects(
      db.serial(async (tx) => {
        await tx.update(setBalance(2, 0));
        await tx.rollback();
        throw new Error("rolled back by hand");
      }),
      /rolled back by hand/,
    );
    assert.equal(await balance(db, 2), 100);
    // The connection it ran on goes back to the pool holding nothing.
    assert.equal(await db.exclusive((tx) => balance(tx, 2)), 100);
  });

  test("a failed statement ends the transaction unless a savepoint was taken", async () => {
    const [, db] = await accounts();
    let tx = await db.begin();
    await tx.update(setBalance(1, 10));
    await tx.savepoint("before");
    await code(ErrorCode.UniqueViolation, tx.insert(Insert.into("accounts").set("id", 1).set("balance", 0)));
    await code(ErrorCode.TransactionAborted, tx.query(Query.table("accounts").whole()));
    await tx.rollbackTo("before");
    await tx.update(setBalance(2, 20));
    await tx.savepoint("again");
    await tx.update(setBalance(2, 0));
    await tx.rollbackTo("again");
    await tx.release("again");
    await tx.commit();
    assert.deepEqual([await balance(db, 1), await balance(db, 2)], [10, 20]);

    tx = await db.begin();
    await code(ErrorCode.NotFound, tx.query(Query.table("nothing").whole()));
    await code(ErrorCode.TransactionAborted, tx.commit());
    assert.ok(tx.ended);
  });

  test("a transaction that conflicts is run again", async () => {
    const [name, db] = await accounts();
    const other = await another(name);

    // By hand: what this one read was changed by a commit made beside it.
    const tx = await db.beginOptimistic();
    const seen = await balance(tx, 1);
    await other.update(bump);
    await tx.update(setBalance(1, seen - 30));
    assert.equal(tx.conflicted, false);
    await code(ErrorCode.Conflict, tx.commit());
    assert.equal(tx.conflicted, true);
    assert.equal(await balance(db, 1), 101);

    // `transaction` does the running again by itself.
    let runs = 0;
    const transferred = await db.transaction(async (tx: Transaction) => {
      runs++;
      const available = await balance(tx, 1);
      // Another writer gets in between the read and the write.
      if (runs === 1) await other.update(bump);
      await tx.update(setBalance(1, available - 30));
      await tx.update(Update.table("accounts").key([2]).set("balance", col("balance").add(30)));
      return available;
    });
    assert.deepEqual([transferred, runs], [102, 2]);
    assert.deepEqual([await balance(db, 1), await balance(db, 2)], [72, 130]);

    // Beaten twice, the third run is the database's only writer: it
    // cannot conflict.
    runs = 0;
    await db.transaction(async (tx) => {
      runs++;
      const available = await balance(tx, 1);
      if (runs <= 2) await other.update(bump);
      await tx.update(setBalance(1, available - 1));
    });
    assert.equal(runs, 3);
    assert.equal(await balance(db, 1), 73);

    // An error of the work's own is not a conflict: it is thrown, once.
    runs = 0;
    await assert.rejects(
      db.transaction(async (tx) => {
        runs++;
        await tx.update(setBalance(2, 0));
        throw new RangeError("no");
      }),
      RangeError,
    );
    assert.deepEqual([runs, await balance(db, 2)], [1, 130]);
  });

  test("a transaction that conflicts before its commit is run again", async () => {
    const [name, db] = await accounts();
    const other = await another(name);
    // More than eight rows in one insert is more than the server does
    // twice: a transaction asked for it becomes the database's writer
    // there and then, running what it did again on the newest version.
    // If another commit has changed what it read, that fails with
    // Conflict at the insert, before any commit.
    const many = (from: number): Insert => {
      let insert = Insert.into("accounts").columns(["id", "balance"]);
      for (let id = from; id < from + 9; id++) insert = insert.values([id, 0]);
      return insert;
    };

    const tx = await db.beginOptimistic();
    await balance(tx, 1);
    await other.update(bump);
    await code(ErrorCode.Conflict, tx.insert(many(10)));
    assert.equal(tx.conflicted, true);
    await code(ErrorCode.Conflict, tx.commit());

    // `transaction` runs the work again when that happens.
    let runs = 0;
    await db.transaction(async (tx) => {
      runs++;
      const available = await balance(tx, 1);
      if (runs === 1) await other.update(bump);
      await tx.insert(many(10 * runs));
      await tx.update(setBalance(1, available - 1));
    });
    assert.equal(runs, 2);
    assert.equal(await balance(db, 1), 101);
    const ids = (await db.query(Query.table("accounts").planned().filter(col("id").ge(10)))).column("id");
    assert.deepEqual(ids, [20, 21, 22, 23, 24, 25, 26, 27, 28]);
  });

  test("a reading transaction sees one moment", async () => {
    const [, db] = await accounts();
    const tx = await db.beginRead();
    assert.equal(await balance(tx, 1), 100);
    await db.update(setBalance(1, 7));
    await db.insert(Insert.into("accounts").set("id", 3).set("balance", 1));
    assert.equal(await balance(tx, 1), 100);
    assert.equal((await tx.query(Query.table("accounts").whole())).length, 2);
    await code(ErrorCode.InvalidRequest, tx.update(setBalance(1, 0)));
    const moment = await tx.now();
    await new Promise((resolve) => setTimeout(resolve, 10));
    assert.ok((await tx.now()).equals(moment));
    await tx.rollback();
    assert.equal(await balance(db, 1), 7);
    const total = await db.read(async (tx) => (await tx.query(Query.table("accounts").whole())).rows.reduce((n, row) => n + row.int("balance"), 0));
    assert.equal(total, 108);
  });

  test("many tasks share the pool", async () => {
    const [name] = await accounts();
    const db = await another(name, { poolSize: 3 });
    const work = async (): Promise<void> => {
      for (let i = 0; i < 10; i++) {
        await db.transaction(async (tx) => {
          await tx.update(setBalance(2, (await balance(tx, 2)) + 1));
        });
      }
    };
    await Promise.all(Array.from({ length: 8 }, work));
    assert.equal(await balance(db, 2), 180);
  });

  test("a named lock is held by one at a time", async () => {
    const [name, db] = await fresh();
    const other = await another(name);
    const guard = await db.tryLock("migrate");
    assert.ok(guard);
    assert.equal(guard.name, "migrate");
    assert.equal(await other.tryLock("migrate"), null);
    const elsewhere = await other.tryLock("something else");
    assert.ok(elsewhere);
    await elsewhere.unlock();

    const began = Date.now();
    let waited: number | null = null;
    const waiting = other.lock("migrate").then(async (held) => {
      waited = Date.now() - began;
      await held.unlock();
    });
    await new Promise((resolve) => setTimeout(resolve, 200));
    assert.equal(waited, null);
    await guard.unlock();
    await waiting;
    assert.ok(waited !== null && waited > 150);
    const again = await db.lock("migrate");
    assert.equal(await other.tryLock("migrate"), null);
    await again.unlock();
    await again.unlock();
  });

  test("a statement past its deadline is stopped", async () => {
    const [name, db] = await fresh();
    await db.createTable(new TableDef("big").column(new ColumnDef("id", Type.Int)).column(new ColumnDef("text", Type.Text)).primaryKey(["id"]));
    for (let batch = 0; batch < 8; batch++) {
      let insert = Insert.into("big").columns(["id", "text"]);
      for (let n = 0; n < 500; n++) insert = insert.values([batch * 500 + n, "lorem ipsum dolor sit amet ".repeat(40)]);
      await db.insert(insert);
    }
    // Every row is read and matched against a pattern that never matches.
    const never = col("text").ilike("%a%b%c%d%e%f%g%h%zzz%");
    const slow = Query.table("big").planned().filter(never).select("n", count());
    let quickest = Infinity;
    for (let i = 0; i < 3; i++) {
      const began = performance.now();
      assert.equal((await db.queryOne(slow)).get("n"), 0);
      quickest = Math.min(quickest, performance.now() - began);
    }
    // The deadline must fall while the statement runs, however fast the machine is.
    const hurried = await another(name, { statementTimeout: Math.max(quickest / 8, 1) / 1000 });
    await code(ErrorCode.Timeout, hurried.query(slow));
    await code(ErrorCode.Timeout, hurried.update(Update.table("big").planned().filter(never.not()).set("text", "x")));
    // The connection is still good, and nothing was changed.
    assert.equal(((await hurried.get("big", [1]))?.get("text") as string).length, 27 * 40);
  });

  test("a connection left mid-answer is not used again", { skip: serverAlone }, async () => {
    const [name] = await fresh();
    const conn = await Conn.open(server.config(name));
    try {
      await conn.send({ kind: "ping" });
      await code(ErrorCode.Connection, conn.call({ kind: "ping" }));
    } finally {
      conn.close();
    }
  });

  test("databases and passwords", { skip: serverAlone }, async () => {
    const [name, db] = await fresh();
    const admin = await server.admin();
    opened.push(admin);
    const at = `127.0.0.1:${server.port}`;
    assert.ok((await admin.admin.listDatabases()).includes(name));
    const other = `${name}_other`;
    await admin.admin.createDatabase(other, "first");
    await code(ErrorCode.AlreadyExists, admin.admin.createDatabase(other, "first"));
    await admin.admin.createDatabaseIfNotExists(other, "ignored");
    (await Client.connect(`database://${other}:first@${at}`)).close();
    await admin.admin.setPassword(other, "s3cr@t/2");
    await code(ErrorCode.AccessDenied, Client.connect(`database://${other}:first@${at}`));
    (await Client.connect(`database://anything:s3cr%40t%2F2@${at}/${other}?pool=1&name=test`)).close();
    await code(ErrorCode.AccessDenied, Client.connect(`database://nothing:${PASSWORD}@${at}`));
    // A database's own password does not administer the server.
    await code(ErrorCode.AccessDenied, db.admin.listDatabases());
    await code(ErrorCode.AccessDenied, db.admin.createDatabase("x", "y"));
    await admin.admin.dropDatabase(other);
    await admin.admin.dropDatabaseIfExists(other);
    await code(ErrorCode.NotFound, admin.admin.dropDatabase(other));
    assert.ok(!(await admin.admin.listDatabases()).includes(other));
    const unreachable = await code(ErrorCode.Connection, Client.connect("database://a:b@127.0.0.1:1"));
    assert.match(unreachable.message, /127\.0\.0\.1:1/);

    // A connect timeout longer than a timer holds is waited in full, not
    // cut to a millisecond.
    const overflows: Error[] = [];
    const warned = (w: Error): void => void (w.name === "TimeoutOverflowWarning" && overflows.push(w));
    process.on("warning", warned);
    try {
      for (let i = 0; i < 20; i++) (await Client.connect(`database://${PASSWORD}@${at}/${name}?connect_timeout=3000000`)).close();
      await new Promise((resolve) => setImmediate(resolve));
    } finally {
      process.off("warning", warned);
    }
    assert.deepEqual(overflows, []);
  });

  test("Client.lazy defers connecting until the first request", { skip: serverAlone }, async () => {
    const [name] = await fresh();
    assert.throws(
      () => Client.lazy("not-a-url"),
      (e: unknown) => e instanceof DbError && e.codeName === new DbError(ErrorCode.InvalidRequest, "").codeName,
    );

    const unreachable = Client.lazy("database://a:b@127.0.0.1:1");
    await code(ErrorCode.Connection, unreachable.ping());

    const byUrl = Client.lazy(`database://${name}:${PASSWORD}@127.0.0.1:${server.port}`);
    opened.push(byUrl);
    await byUrl.createTable(new TableDef("items").column(new ColumnDef("id", Type.Int)).primaryKey(["id"]));
    await byUrl.insert(Insert.into("items").set("id", 7));

    const byConfig = Client.lazy(server.config(name));
    opened.push(byConfig);
    const row = await byConfig.get("items", [7]);
    assert.equal(row?.int("id"), 7);
    byConfig.close();
    await byConfig.ping();
  });

  /** A database with users and orders, and a role `reader` that may read users, made by this client. */
  async function withReader(): Promise<[string, Client]> {
    const [name, db] = await fresh();
    await db.createTable(users());
    await db.createTable(orders());
    await db.insert(Insert.into("users").set("name", "ann"));
    await db.roles.create("reader", "reader-password");
    await db.roles.grant("reader", Rights.READ, "users");
    return [name, db];
  }

  async function asRole(name: string, role: string, password: string): Promise<Client> {
    const db = await Client.connect({ ...server.config(name, password), role, poolSize: 1 });
    opened.push(db);
    return db;
  }

  test("a role does what it was granted and nothing else", { skip: serverAlone }, async () => {
    const [name, db] = await withReader();
    // R-A1: the role is named in the greeting's database, which this
    // client's protocol version has like every other.
    const reader = await asRole(name, "reader", "reader-password");
    assert.deepEqual((await reader.query(Query.table("users").whole().columns(["name"]))).column(), ["ann"]);
    const byUrl = await Client.connect(`database://${name}:reader-password@127.0.0.1:${server.port}?role=reader`);
    opened.push(byUrl);
    assert.equal((await byUrl.query(Query.table("users").whole())).rows.length, 1);

    // R-A2: no statement reads or changes a table without the right, and
    // the refusal names the role.
    const read = await code(ErrorCode.AccessDenied, reader.query(Query.table("orders").whole()));
    assert.match(read.message, /role "reader"/);
    assert.match(read.message, /"orders"/);
    for (const write of [
      reader.insert(Insert.into("users").set("name", "bob")),
      reader.update(Update.table("users").planned().filter(col("name").eq("ann")).set("age", 1)),
      reader.delete(Delete.from("users").planned().filter(col("name").eq("ann"))),
      reader.dropTable("users"),
    ]) {
      const refused = await code(ErrorCode.AccessDenied, write);
      assert.match(refused.message, /role "reader"/);
    }
    // The role is still served after a refusal, and nothing was changed.
    assert.deepEqual((await reader.query(Query.table("users").whole().columns(["name", "age"]))).rows.map((row) => row.toObject()), [{ name: "ann", age: 0 }]);

    // The database's own password does beside the role what it always did.
    await db.insert(Insert.into("users").set("name", "bob"));
    assert.deepEqual((await db.query(Query.table("orders").whole())).rows.length, 0);
    assert.deepEqual((await reader.query(Query.table("users").whole().columns(["name"]).orderBy(col("name")))).column(), ["ann", "bob"]);
  });

  test("a role connects with its own password and no other", { skip: serverAlone }, async () => {
    const [name, db] = await withReader();
    // R-A1: the password that opens a role's connection is the role's.
    (await asRole(name, "reader", "reader-password")).close();
    await code(ErrorCode.AccessDenied, Client.connect({ ...server.config(name, "not-the-password"), role: "reader" }));
    await code(ErrorCode.AccessDenied, Client.connect({ ...server.config(name, PASSWORD), role: "reader" }));
    await code(ErrorCode.AccessDenied, Client.connect({ ...server.config(name, "reader-password"), role: "nobody" }));
    await code(ErrorCode.AccessDenied, Client.connect(`database://${name}:${PASSWORD}@127.0.0.1:${server.port}?role=reader`));
    // The role's password is not the database's.
    await code(ErrorCode.AccessDenied, Client.connect(server.config(name, "reader-password")));
    // A role that was dropped connects no more.
    await db.roles.drop("reader");
    await code(ErrorCode.AccessDenied, Client.connect({ ...server.config(name, "reader-password"), role: "reader" }));
    await code(ErrorCode.NotFound, db.roles.drop("reader"));
    await db.roles.dropIfExists("reader");
    // Made again, and its password changed: the connections it opens
    // from then on take the new one.
    await db.roles.create("reader", "reader-password");
    await code(ErrorCode.AlreadyExists, db.roles.create("reader", "other"));
    await db.roles.createIfNotExists("reader", "ignored");
    const before = await asRole(name, "reader", "reader-password");
    await db.roles.setPassword("reader", "new-password");
    await code(ErrorCode.AccessDenied, Client.connect({ ...server.config(name, "reader-password"), role: "reader" }));
    (await asRole(name, "reader", "new-password")).close();
    // A connection opened before stays open.
    await before.ping();
  });

  test("a revoke binds the next statement of a role already connected", { skip: serverAlone }, async () => {
    const [name, db] = await withReader();
    const reader = await asRole(name, "reader", "reader-password");
    assert.equal((await reader.query(Query.table("users").whole())).rows.length, 1);
    // R-A4: the revoke is answered when the command returns, and the read
    // that begins after it goes over the connection made before it.
    await db.roles.revoke("reader", Rights.READ, "users");
    const refused = await code(ErrorCode.AccessDenied, reader.query(Query.table("users").whole()));
    assert.match(refused.message, /role "reader"/);
    await db.roles.grantEverywhere("reader", Rights.READ);
    assert.equal((await reader.query(Query.table("users").whole())).rows.length, 1);
    assert.equal((await reader.query(Query.table("orders").whole())).rows.length, 0);
    // A right held on every table is not taken on one.
    await code(ErrorCode.InvalidRequest, db.roles.revoke("reader", Rights.READ, "users"));
    await db.roles.revokeEverywhere("reader", Rights.READ);
    await code(ErrorCode.AccessDenied, reader.query(Query.table("orders").whole()));
  });

  test("the roles of a database are listed with their rights", { skip: serverAlone }, async () => {
    const [name, db] = await withReader();
    await db.roles.create("writer", "writer-password");
    await db.roles.grant("writer", Rights.WRITE | Rights.READ, "orders");
    await db.roles.grantEverywhere("writer", Rights.SCHEMA);
    assert.deepEqual(await db.roles.list(), [
      { role: "reader", table: null, rights: Rights.NONE },
      { role: "reader", table: "users", rights: Rights.READ },
      { role: "writer", table: null, rights: Rights.SCHEMA },
      { role: "writer", table: "orders", rights: Rights.READ | Rights.WRITE },
    ]);
    // A role makes no roles; nor does the administrator's password name a database to make them in.
    const reader = await asRole(name, "reader", "reader-password");
    await code(ErrorCode.AccessDenied, reader.roles.create("other", "pw"));
    const admin = await server.admin();
    opened.push(admin);
    await code(ErrorCode.InvalidRequest, admin.roles.list());
    // Rights that are not rights are not sent.
    await assert.rejects(db.roles.grant("reader", 64, "users"), RangeError);
    await assert.rejects(db.roles.grant("reader", Rights.READ, null as never), TypeError);
    await assert.rejects(db.roles.revokeEverywhere("reader", -1), RangeError);
  });

  test("check, checkpoint, stats, dump and restore", { skip: serverAlone }, async () => {
    const [name, db] = await fresh();
    await db.createTable(users());
    await db.insert(Insert.into("users").columns(["name", "age"]).values(["ann", 30]).values(["bob", 40]));
    await db.admin.checkpoint();
    assert.match(await db.admin.check(), /users/);
    assert.match(await db.admin.stats(), /optimistic transactions/);

    const pieces: Uint8Array[] = [];
    const written = await db.admin.dump((chunk) => void pieces.push(chunk));
    const dump = Buffer.concat(pieces);
    assert.equal(written, dump.length);
    assert.ok(written > 0);

    const admin = await server.admin();
    opened.push(admin);
    await db.delete(Delete.from("users").key([1]));
    await code(ErrorCode.AlreadyExists, admin.admin.restore(dump));
    await admin.admin.restore([dump.subarray(0, 100), dump.subarray(100)], true);
    // The database was replaced under the old connections: they are told
    // to reconnect, and a new client reads what the dump held.
    await code(ErrorCode.Unavailable, db.query(Query.table("users").whole()));
    const restored = await Client.connect(server.config(name));
    opened.push(restored);
    assert.deepEqual((await restored.query(Query.table("users").whole())).column("name"), ["ann", "bob"]);
    await code(ErrorCode.InvalidRequest, admin.admin.restore(dump.subarray(0, written >> 1), true));
    assert.deepEqual((await restored.query(Query.table("users").whole())).column("name"), ["ann", "bob"]);
  });

  test("a prepared statement runs with the values it is given", async () => {
    const [name, db] = await accounts();
    const byId = new Prepared(Query.table("accounts").key([param(0)]));
    assert.equal((await db.execute(byId, [1])).one().int("balance"), 100);
    assert.equal((await db.execute(byId, [2n])).one().int("id"), 2);
    assert.equal((await db.execute(byId, [3])).length, 0);
    const open = new Prepared(Insert.into("accounts").set("id", param(0)).set("balance", param(1)).returning(["balance"]));
    const inserted = await db.execute(open, [3, 7]);
    assert.deepEqual([inserted.affected, inserted.one().int("balance")], [1, 7]);
    const move = new Prepared(Update.table("accounts").key([param(0)]).set("balance", col("balance").add(param(1))));
    assert.equal((await db.execute(move, [3, -2])).affected, 1);
    const close = new Prepared(Delete.from("accounts").planned().filter(col("balance").lt(param(0))));
    assert.equal((await db.execute(close, [6])).affected, 1);
    // A prepared statement runs in a transaction as any statement does,
    // and the transaction can begin with it.
    await db.exclusive(async (tx) => {
      assert.equal((await tx.execute(byId, [1])).one().int("balance"), 100);
      await tx.execute(move, [1, -10]);
    });
    assert.equal(await balance(db, 1), 90);
    // A value is checked where it is used, and a missing one is an error
    // of the request, which leaves the connection as it was.
    await code(ErrorCode.TypeMismatch, db.execute(move, [1, "ten"]));
    await code(ErrorCode.InvalidRequest, db.execute(byId, []));
    assert.equal((await db.execute(byId, [1])).one().int("balance"), 90);
    // The values are a list: one is written [value].
    await assert.rejects(db.execute(byId, 1 as never), TypeError);
    await assert.rejects(db.execute(byId, "1" as never), TypeError);
    // The same with any client of the database: it belongs to none.
    const other = await another(name);
    assert.equal((await other.execute(byId, [2])).one().int("balance"), 100);
  });

  test("a connection sends a prepared statement once, and again when the server has let it go", async () => {
    const [name] = await accounts();
    // One connection, so that every request goes over the same.
    const db = await another(name, { poolSize: 1 });
    const prepared = new Prepared(Query.table("accounts").key([param(0)]).columns(["balance"]));
    assert.equal((await db.execute(prepared, [1])).one().int("balance"), 100);
    // Named again, it goes by its number alone: the server runs what it
    // keeps, whatever the statement here has become meanwhile. A
    // database held in this process keeps none, and each request brings
    // the statement as it is.
    const kept = prepared.statement;
    (prepared as { statement: ast.Request }).statement = { kind: "query", query: Query.table("nothing").whole().spec };
    try {
      if (EMBEDDED) {
        await code(ErrorCode.NotFound, db.execute(prepared, [1]));
      } else {
        assert.equal((await db.execute(prepared, [1])).one().int("balance"), 100);
        assert.equal((await db.explainPrepared(prepared, [1])).rowsReturned, 1);
        assert.equal((await db.batch(new Batch().addPrepared(prepared, [2])))[0]!.one().int("balance"), 100);
      }
    } finally {
      (prepared as { statement: ast.Request }).statement = kept;
    }
    // The server keeps 256 statements a connection: after more, it has
    // let go of the first, says so, and is sent it again.
    for (let n = 0; n < 300; n++) await db.execute(new Prepared(Query.table("accounts").key([n])), []);
    assert.equal((await db.execute(prepared, [2])).one().int("balance"), 100);
    for (let n = 0; n < 300; n++) await db.execute(new Prepared(Query.table("accounts").key([n])), []);
    assert.equal((await db.batch(new Batch().addPrepared(prepared, [1]).addPrepared(prepared, [2]))).map((rows) => rows.one().int("balance")).join(), "100,100");
    for (let n = 0; n < 300; n++) await db.execute(new Prepared(Query.table("accounts").key([n])), []);
    await db.exclusive(async (tx) => assert.equal((await tx.execute(prepared, [1])).one().int("balance"), 100));
  });

  test("a batch runs whole or not at all", async () => {
    const [, db] = await accounts();
    const transfer = (from: number, to: number, amount: number): Batch =>
      new Batch()
        .add(Update.table("accounts").key([from]).filter(col("balance").ge(amount)).set("balance", col("balance").sub(amount)))
        .expect(1)
        .add(Update.table("accounts").key([to]).set("balance", col("balance").add(amount)))
        .expect(1)
        .add(Query.table("accounts").whole().columns(["id", "balance"]));
    const [debit, credit, after] = await db.batch(transfer(1, 2, 30));
    assert.deepEqual([debit!.affected, credit!.affected], [1, 1]);
    assert.deepEqual(after!.objects(), [
      { id: 1, balance: 70 },
      { id: 2, balance: 130 },
    ]);
    // The debit affects no row: the batch stops there, and the credit
    // before which it stopped never happened.
    const unmet = await code(ErrorCode.Unmet, db.batch(transfer(1, 2, 1000)));
    assert.match(unmet.message, /statement 1|first/);
    assert.deepEqual([await balance(db, 1), await balance(db, 2)], [70, 130]);
    // A statement that fails undoes those before it.
    await code(
      ErrorCode.UniqueViolation,
      db.batch(new Batch().add(Update.table("accounts").key([1]).set("balance", 0)).add(Insert.into("accounts").set("id", 2).set("balance", 0))),
    );
    assert.equal(await balance(db, 1), 70);
    // With prepared statements in it, and nothing in it.
    const add = new Prepared(Insert.into("accounts").set("id", param(0)).set("balance", param(1)));
    const both = await db.batch(new Batch().addPrepared(add, [3, 1]).addPrepared(add, [4, 2]).expect(1));
    assert.deepEqual(
      both.map((rows) => rows.affected),
      [1, 1],
    );
    assert.deepEqual(await db.batch(new Batch()), []);
    await assert.rejects(db.batch([] as never), TypeError);
  });

  test("a query explained says what it read, and the way in", async () => {
    const [, db] = await accounts();
    for (let id = 3; id <= 10; id++) await db.insert(Insert.into("accounts").set("id", id).set("balance", id));
    const one = await db.explain(Query.table("accounts").key([3]));
    assert.deepEqual([one.indexEntries, one.rowsRead, one.rowsReturned], [0, 1, 1]);
    assert.ok(one.took >= 0 && one.took < 60);
    assert.match(one.way, /"accounts"/);
    // The whole table, asked for as such, read in key order.
    const whole = await db.explain(Query.table("accounts").whole().filter(col("balance").lt(5)));
    assert.deepEqual([whole.rowsRead, whole.rowsReturned], [10, 2]);
    assert.equal(whole.way, '"accounts" by the whole table');
    assert.deepEqual((await db.query(Query.table("accounts").whole().filter(col("balance").lt(5)))).column("id"), [3, 4]);
    const prepared = new Prepared(Query.table("accounts").key([param(0)]));
    assert.equal((await db.explainPrepared(prepared, [4])).rowsReturned, 1);
    // What is explained is a query.
    await code(ErrorCode.InvalidRequest, db.explainPrepared(new Prepared(Delete.from("accounts").key([1])), []));
    assert.equal(await balance(db, 1), 100);
    // In a transaction too.
    assert.equal(await db.read(async (tx) => (await tx.explain(Query.table("accounts").whole())).rowsReturned), 10);
  });

  test("a transaction begins with its first statement", { skip: serverAlone }, async () => {
    const [name, db] = await accounts();
    // Another writer whose wait for the write lock is short.
    const other = await another(name, { lockWait: 0.2 });
    const otherWrites = (): Promise<boolean> =>
      other.exclusive((tx) => tx.update(Update.table("accounts").key([2]).set("balance", col("balance").add(1)))).then(
        () => true,
        (e: unknown) => {
          assert.ok(e instanceof DbError && e.code === ErrorCode.LockTimeout, String(e));
          return false;
        },
      );
    // Until its first statement, a transaction holds nothing: another
    // writer goes before it.
    const seen = await db.exclusive(async (tx) => {
      const before = await otherWrites();
      await tx.update(setBalance(1, 1));
      // Now it holds the write lock, and the other waits in vain.
      const after = await otherWrites();
      return [before, after];
    });
    assert.deepEqual(seen, [true, false]);
    // One that runs no statement sends nothing, and commits nothing.
    assert.equal(await db.exclusive(async () => "nothing"), "nothing");
    assert.equal(await db.transaction(async () => 7), 7);
    assert.equal(await db.read(async () => 8), 8);
    assert.deepEqual([await balance(db, 1), await balance(db, 2)], [1, 101]);
  });

  test("over a server, serial begins with its first statement, as exclusive does", { skip: serverAlone }, async () => {
    const [name, db] = await accounts();
    const other = await another(name, { lockWait: 0.2 });
    const otherWrites = (): Promise<boolean> =>
      other.exclusive((tx) => tx.update(Update.table("accounts").key([2]).set("balance", col("balance").add(1)))).then(
        () => true,
        (e: unknown) => {
          assert.ok(e instanceof DbError && e.code === ErrorCode.LockTimeout, String(e));
          return false;
        },
      );
    // Before its first statement it holds nothing: another writer goes before it.
    const seen = await db.serial(async (tx) => {
      const before = await otherWrites();
      await tx.update(setBalance(1, 1));
      const after = await otherWrites();
      return [before, after];
    });
    assert.deepEqual(seen, [true, false]);
    assert.equal(await db.serial(async () => "nothing"), "nothing");
    assert.deepEqual([await balance(db, 1), await balance(db, 2)], [1, 101]);
  });

  test("a first statement refused before it was sent leaves the transaction to begin with the next", async () => {
    const [, db] = await accounts();
    const walk = Query.table("accounts").ancestors([[1]], "id").maxDepth(-1);
    await assert.rejects(
      db.exclusive(async (tx) => {
        // Never sent: a depth below zero cannot be written.
        await assert.rejects(tx.query(walk), RangeError);
        // So this is the first statement, and the transaction begins with it.
        await tx.insert(Insert.into("accounts").set("id", 3).set("balance", 3));
        assert.equal(await balance(tx, 3), 3);
        throw new Error("rolled back");
      }),
      /rolled back/,
    );
    assert.equal(await db.get("accounts", [3]), null);
    // A first statement the server refused did begin the transaction, as
    // the server holds it: dead, until it is rolled back.
    await db
      .exclusive(async (tx) => {
        await code(ErrorCode.NotFound, tx.query(Query.table("nothing").whole()));
        await code(ErrorCode.TransactionAborted, tx.insert(Insert.into("accounts").set("id", 3).set("balance", 3)));
        throw new Error("rolled back");
      })
      .catch((e: unknown) => assert.match(String(e), /rolled back/));
    assert.equal(await db.get("accounts", [3]), null);
    const tx = await db.begin();
    await code(ErrorCode.NotFound, tx.query(Query.table("nothing").whole()));
    await code(ErrorCode.TransactionAborted, tx.commit());
    assert.equal(await balance(db, 1), 100);
  });

  test("optimistic runs: as many as the setting says, then the write lock", { skip: serverAlone }, async () => {
    const [name] = await accounts();
    const other = await another(name, { lockWait: 0.2 });
    // A run that holds the write lock keeps the other writer out; one
    // beside the others does not. Account 3 is one no run reads.
    await other.insert(Insert.into("accounts").set("id", 3).set("balance", 0));
    const beside = (): Promise<boolean> =>
      other.exclusive((tx) => tx.update(Update.table("accounts").key([3]).set("balance", col("balance").add(1)))).then(
        () => true,
        (e: unknown) => {
          assert.ok(e instanceof DbError && e.code === ErrorCode.LockTimeout, String(e));
          return false;
        },
      );
    /** Runs a transaction that conflicts on each of the first `conflicts` runs that are beside the others, and says how each run went. */
    const runs = async (db: Client, conflicts: number): Promise<string[]> => {
      const seen: string[] = [];
      await db.transaction(async (tx) => {
        const available = await balance(tx, 1);
        const optimistic = await beside();
        seen.push(optimistic ? "beside" : "locked");
        if (optimistic && seen.length <= conflicts) await other.update(bump);
        await tx.update(setBalance(2, available));
      });
      return seen;
    };
    const set = async (optimisticRuns: number): Promise<Client> => another(name, { optimisticRuns });
    assert.deepEqual(await runs(await set(0), 1), ["locked"]);
    assert.deepEqual(await runs(await set(1), 0), ["beside"]);
    assert.deepEqual(await runs(await set(1), 1), ["beside", "locked"]);
    assert.deepEqual(await runs(await set(2), 2), ["beside", "beside", "locked"]);
    assert.deepEqual(await runs(await set(3), 2), ["beside", "beside", "beside"]);
    // By URL too.
    const byUrl = await Client.connect(`database://${name}:${PASSWORD}@127.0.0.1:${server.port}?optimistic_runs=0`);
    opened.push(byUrl);
    assert.deepEqual(await runs(byUrl, 0), ["locked"]);
    await assert.rejects(another(name, { optimisticRuns: -1 }), RangeError);
    await assert.rejects(another(name, { optimisticRuns: 1.5 }), RangeError);
  });

  /**
   * Runs transactions whose first runs mostly conflict, and checks that
   * the contention builds up and goes away as it should. `write` is the
   * last statement of each: where its conflict shows, at the commit or
   * in the statement itself, the count must be kept the same.
   */
  async function contention(write: (available: number) => Update): Promise<void> {
    const [name] = await accounts();
    const other = await another(name, { lockWait: 0.2 });
    await other.insert(Insert.into("accounts").set("id", 3).set("balance", 0));
    const beside = (): Promise<boolean> =>
      other.exclusive((tx) => tx.update(Update.table("accounts").key([3]).set("balance", col("balance").add(1)))).then(
        () => true,
        (e: unknown) => {
          assert.ok(e instanceof DbError && e.code === ErrorCode.LockTimeout, String(e));
          return false;
        },
      );
    const db = await another(name);
    const runs = async (conflicts: number): Promise<string> => {
      const seen: string[] = [];
      await db.transaction(async (tx) => {
        const available = await balance(tx, 1);
        const optimistic = await beside();
        seen.push(optimistic ? "b" : "l");
        if (optimistic && seen.length <= conflicts) await other.update(bump);
        await tx.update(write(available));
      });
      return seen.join("");
    };
    // Each first run that conflicts counts 2, each that commits takes 1
    // off: two commits for every conflict keep the count down.
    for (let n = 0; n < 4; n++) {
      assert.equal(await runs(1), "bb");
      assert.equal(await runs(0), "b");
      assert.equal(await runs(0), "b");
    }
    // Four conflicts more than commits: the database is contended. The
    // fourth's second run is not made beside the others.
    assert.deepEqual([await runs(1), await runs(1), await runs(1), await runs(1)], ["bb", "bb", "bb", "bl"]);
    // Now one transaction in eight is run beside the others, and the
    // seven after it go to the write lock at once.
    assert.equal(await runs(1), "bl");
    for (let n = 0; n < 7; n++) assert.equal(await runs(0), "l");
    // The eighth is run beside the others, and its commit stands for
    // eight: the contention is over.
    assert.equal(await runs(0), "b");
    assert.equal(await runs(1), "bb");
  }

  test("while most first runs conflict, a transaction goes to the write lock", { skip: serverAlone }, async () => {
    // By key, the update is made on the transaction's own copy, and the
    // conflict is found at the commit.
    await contention((available) => setBalance(2, available));
  });

  test("a first run whose statement conflicts counts as one that conflicts", { skip: serverAlone }, async () => {
    // By filter, the update takes the write lock, and the conflict fails
    // the statement inside `work`, before any commit.
    await contention((available) => Update.table("accounts").planned().filter(col("id").eq(2)).set("balance", available));
  });

  test("a commit that fails for another reason than a conflict is not run again", { skip: serverAlone }, async () => {
    const own = await Server.start(path!);
    try {
      const db = await own.client("dropped", { poolSize: 1 });
      const admin = await own.admin();
      await db.createTable(new TableDef("t").column(new ColumnDef("id", Type.Int)).primaryKey(["id"]));
      let runs = 0;
      // The database is dropped between the statement and the commit:
      // the commit fails with `Unavailable`, which another run would not
      // mend, so it is the transaction's error, and `work` ran once.
      await code(
        ErrorCode.Unavailable,
        db.transaction(async (tx) => {
          runs++;
          await tx.insert(Insert.into("t").set("id", runs));
          await admin.admin.dropDatabase("dropped");
        }),
      );
      assert.equal(runs, 1);
      db.close();
      admin.close();
    } finally {
      await own.stop();
    }
  });

  test("a pooled connection from before a restart is replaced", { skip: serverAlone }, async () => {
    const own = await Server.start(path!);
    try {
      const db = await own.client("kept");
      await db.createTable(new TableDef("t").column(new ColumnDef("id", Type.Int)).primaryKey(["id"]));
      await db.insert(Insert.into("t").set("id", 1));
      await own.restart();
      // The pooled connection was closed by the server, and the pool saw
      // it close: the next request gets a new one, and what was
      // committed is there.
      assert.deepEqual((await db.query(Query.table("t").whole())).column(), [1]);
      db.close();
    } finally {
      await own.stop();
    }
  });

  test("a client whose database is gone from the server finds the one that is there next", { skip: serverAlone }, async () => {
    // What a database moved to another server looks like to a client
    // that goes by its name: the server it was on answers `Unavailable`,
    // and the next connection leads to where the database now is.
    const own = await Server.start(path!);
    try {
      const db = await own.client("moved", { poolSize: 1 });
      const admin = await own.admin();
      const table = new TableDef("t").column(new ColumnDef("id", Type.Int)).primaryKey(["id"]);
      await db.createTable(table);
      await db.insert(Insert.into("t").set("id", 1));
      await admin.admin.dropDatabase("moved");
      await admin.admin.createDatabase("moved", PASSWORD);
      // The connection it had is told so once, and is not kept.
      await code(ErrorCode.Unavailable, db.query(Query.table("t").whole()));
      await db.createTable(table);
      await db.insert(Insert.into("t").set("id", 2));
      assert.deepEqual((await db.query(Query.table("t").whole())).column(), [2]);
      db.close();
      admin.close();
    } finally {
      await own.stop();
    }
  });
});

describe("against a server that serves TLS", { skip: serverAlone }, () => {
  /** One that serves nothing in the clear, one that serves both, and one that serves no TLS. */
  let required: Server;
  let optional: Server;
  let open: Server;
  const opened: Client[] = [];

  before(async () => {
    [required, optional, open] = await Promise.all([Server.start(path!, "required"), Server.start(path!, "optional"), Server.start(path!)]);
    for (const server of [required, optional, open]) (await server.client("test")).close();
  });

  after(async () => {
    for (const client of opened) client.close();
    await Promise.all([required, optional, open].map((server) => server?.stop()));
  });

  async function connect(target: string | Config): Promise<Client> {
    const db = await Client.connect(target);
    opened.push(db);
    return db;
  }

  const url = (server: Server, host: string, settings: string): string => `database://test:${PASSWORD}@${host}:${server.port}?${settings}`;
  const ca = `tls_ca=${encodeURIComponent(fixture("ca.pem"))}`;

  // R-O12: everything a connection does, it does under TLS.
  test("a client that verifies the server runs its statements under TLS", async () => {
    const db = await connect(url(required, "localhost", ca));
    await db.createTable(new TableDef("notes").column(new ColumnDef("id", Type.Int)).column(new ColumnDef("body", Type.Text)).primaryKey(["id"]));
    // A result of several frames, each far larger than a TLS record, and
    // requests as large.
    const body = "y".repeat(500_000);
    for (let id = 0; id < 12; id++) await db.insert(Insert.into("notes").set("id", id).set("body", `${id}:${body}`));
    const rows = await db.query(Query.table("notes").whole());
    assert.equal(rows.length, 12);
    assert.ok(rows.rows.every((row) => row.get("body") === `${row.int("id")}:${body}`));
    await db.transaction(async (tx) => {
      const row = await tx.queryOne(Query.table("notes").key([3]));
      await tx.update(Update.table("notes").key([3]).set("body", `${String(row.get("body")).slice(0, 4)}!`));
    });
    assert.equal((await db.queryOne(Query.table("notes").key([3]))).get("body"), "3:yy!");

    const conn = await Conn.open(required.config("test"));
    try {
      await conn.send({ kind: "query", query: Query.table("notes").whole().spec });
      let frames = 0;
      for (let more = true; more; frames++) {
        const frame = await conn.receive();
        assert.equal(frame.kind, "rows");
        more = frame.kind === "rows" && frame.more;
      }
      conn.settle();
      assert.ok(frames > 1);
    } finally {
      conn.close();
    }

    // The certificate carries the loopback address too, and a name the
    // host is not reached by can be given.
    const byAddress = await connect(url(required, "127.0.0.1", ca));
    assert.equal((await byAddress.query(Query.table("notes").key([3]))).length, 1);
    const byName = await connect(url(required, "127.0.0.1", `${ca}&tls_name=database.test`));
    assert.equal((await byName.query(Query.table("notes").key([3]))).length, 1);
    const byNamedAddress = await connect({ ...required.config("test"), host: "localhost", tls: { ca: fixture("ca.pem"), name: "::1" } });
    assert.equal((await byNamedAddress.query(Query.table("notes").key([3]))).length, 1);
  });

  // R-O13: with TLS required, a greeting in the clear is refused whatever
  // password it carries, and the answer says why.
  test("a server that requires TLS refuses a client in the clear", async () => {
    for (const password of [PASSWORD, "not-the-password"]) {
      const refused = await code(ErrorCode.AccessDenied, Client.connect(required.config("test", password, null)));
      assert.match(refused.message, /only under TLS/);
    }
  });

  // R-O13: where TLS is optional, one port serves both, and both see the
  // same data.
  test("a server where TLS is optional serves both", async () => {
    const secured = await connect(optional.config("test"));
    const clear = await connect(optional.config("test", PASSWORD, null));
    await secured.createTable(new TableDef("notes").column(new ColumnDef("id", Type.Int)).primaryKey(["id"]));
    await secured.insert(Insert.into("notes").set("id", 1));
    await clear.insert(Insert.into("notes").set("id", 2));
    assert.deepEqual((await secured.query(Query.table("notes").whole())).column(), [1, 2]);
    assert.deepEqual((await clear.query(Query.table("notes").whole())).column(), [1, 2]);
  });

  // R-O12: a server the client cannot verify is not sent a greeting, also
  // where the server would have served the client in the clear.
  test("a client refuses a server it cannot verify", async () => {
    for (const server of [required, optional]) {
      for (const settings of [
        // Signed by an authority the client was not given.
        `tls_ca=${encodeURIComponent(fixture("stranger-ca.pem"))}`,
        // The system's authorities have not signed it either.
        "tls=on",
        // The right authority, for a name the certificate does not carry.
        `${ca}&tls_name=elsewhere.test`,
      ]) {
        const refused = await code(ErrorCode.Connection, Client.connect(url(server, "localhost", settings)));
        assert.match(refused.message, new RegExp(`the TLS handshake with the database at localhost:${server.port} failed: .`), settings);
      }
    }
    const unread = await code(ErrorCode.Connection, Client.connect(url(required, "localhost", "tls_ca=%2Fnowhere%2Fca.pem")));
    assert.match(unread.message, /TLS cannot be set up: .*\/nowhere\/ca\.pem/);
    const empty = await code(ErrorCode.Connection, Client.connect(url(required, "localhost", `tls_ca=${encodeURIComponent(fixture("server.key"))}`)));
    assert.match(empty.message, /TLS cannot be set up: .*server\.key holds no certificate/);
  });

  // R-O12, rule 17(d): with no name to verify the server for (no host, a
  // host of `[]`, or an empty tls_name), TLS cannot be set up, whatever is
  // trusted, and nothing is dialed, as the Rust client refuses it. The
  // files are read first, as there.
  test("an empty name is refused before anything is dialed", async () => {
    const dialed: Socket[] = [];
    const listener = createServer((socket) => dialed.push(socket));
    await new Promise<void>((resolve) => listener.listen(0, resolve));
    const port = (listener.address() as AddressInfo).port;
    try {
      const trusts: [string, Tls][] = [
        ["tls=on", {}],
        [`tls_ca=${encodeURIComponent(fixture("ca.pem"))}`, { ca: fixture("ca.pem") }],
        [`tls_cert=${encodeURIComponent(fixture("server.pem"))}`, { cert: fixture("server.pem") }],
      ];
      for (const [settings, tls] of trusts) {
        const base = { ...required.config("test"), port };
        for (const [target, what] of [
          [{ ...base, host: "", tls }, "no host"],
          [`database://test:${PASSWORD}@[]:${port}?${settings}`, "host []"],
          [{ ...base, host: "localhost", tls: { ...tls, name: "" } }, "tls_name empty"],
        ] as [string | Config, string][]) {
          const refused = await code(ErrorCode.Connection, Client.connect(target));
          assert.equal(refused.message, 'TLS cannot be set up: "" is not a name a certificate can be for', `${settings}, ${what}`);
          // A connection opened by itself, not by a client's pool.
          const alone = await code(ErrorCode.Connection, Conn.open(typeof target === "string" ? configFromUrl(target) : target));
          assert.equal(alone.message, refused.message, `${settings}, ${what}, alone`);
        }
      }
      // A file that cannot be read is said first.
      const unreadable: Config = { ...required.config("test"), port, host: "", tls: { ca: "/nowhere/ca.pem" } };
      for (const attempt of [Client.connect(unreadable), Conn.open(unreadable)]) {
        assert.match((await code(ErrorCode.Connection, attempt)).message, /TLS cannot be set up: .*\/nowhere\/ca\.pem/);
      }
      await new Promise((resolve) => setTimeout(resolve, 50));
      assert.equal(dialed.length, 0);
    } finally {
      for (const socket of dialed) socket.destroy();
      await new Promise((resolve) => listener.close(resolve));
    }
  });

  // R-O12: a client given the server's certificate itself takes for the
  // server whoever presents exactly that one and holds its key: no
  // authority, name or date is asked.
  test("a client given the server's certificate trusts that one and no other", async () => {
    const cert = `tls_cert=${encodeURIComponent(fixture("server.pem"))}`;
    for (const server of [required, optional]) {
      const db = await connect(url(server, "127.0.0.1", `${cert}&tls_name=not-in-the-certificate.test`));
      await db.ping();
    }
    const byConfig = await connect({ ...required.config("test"), tls: { cert: fixture("server.pem"), name: "elsewhere.test" } });
    await byConfig.ping();
    for (const other of ["renewed.pem", "stranger.pem", "ca.pem"]) {
      const refused = await code(ErrorCode.Connection, Client.connect(url(required, "localhost", `tls_cert=${encodeURIComponent(fixture(other))}`)));
      assert.match(refused.message, /the TLS handshake with the database at localhost:\d+ failed: the server presented a certificate other than the one given to trust/, other);
    }
    const empty = await code(ErrorCode.Connection, Client.connect(url(required, "localhost", `tls_cert=${encodeURIComponent(fixture("server.key"))}`)));
    assert.match(empty.message, /TLS cannot be set up: .*server\.key holds no certificate/);
    // One of an authority and a certificate.
    await code(ErrorCode.InvalidRequest, Client.connect({ ...required.config("test"), tls: { ca: fixture("ca.pem"), cert: fixture("server.pem") } }));
    // To a server that serves no TLS, it says nothing in the clear either.
    const clear = await code(ErrorCode.Connection, Client.connect(url(open, "127.0.0.1", cert)));
    assert.match(clear.message, /does not serve TLS/);
  });

  // R-O12, rule 17(d): the authorities of tls_ca and the names a
  // certificate is for are read as the Rust client reads them. The
  // fixtures' servers' certificates are issued by `intermediate-ca.pem`,
  // itself issued by `chain-ca.pem`, and each server sends its own and the
  // intermediate's; those that name themselves as their issuer are made
  // here.
  test("authorities and names are read as the Rust client reads them", async () => {
    const own = await Promise.all(["intermediate", "common-name", "partial-wildcard"].map((certificate) => Server.start(path!, { tls: "required", certificate })));
    const [chained, commonName, partial] = own as [Server, Server, Server];
    for (const server of own) (await server.client("test")).close();
    const files = mkdtempSync(join(tmpdir(), "database-typescript-tls-"));
    const handshake = (server: Server): RegExp => new RegExp(`the TLS handshake with the database at 127\\.0\\.0\\.1:${server.port} failed: .`);
    let made: Certificates | undefined;
    try {
      // An intermediate authority is one to trust by itself, without the
      // root above it; the root is one too.
      for (const authority of ["intermediate-ca.pem", "chain-ca.pem"]) {
        for (const name of ["database.test", "127.0.0.1", "::1", "DATABASE.Test"]) {
          const db = await connect({ ...chained.config("test"), tls: { ca: fixture(authority), name } });
          await db.ping();
        }
      }
      await code(ErrorCode.Connection, Client.connect({ ...chained.config("test"), tls: { ca: fixture("ca.pem") } }));

      // The server's own certificate is no authority: not the one alone,
      // nor that of a chain without the intermediate above it.
      const alone = await code(ErrorCode.Connection, Client.connect(url(required, "127.0.0.1", `tls_ca=${encodeURIComponent(fixture("server.pem"))}`)));
      assert.match(alone.message, handshake(required));
      const [leaf] = /-----BEGIN CERTIFICATE-----[^-]*-----END CERTIFICATE-----\n/.exec(readFileSync(fixture("intermediate.pem"), "latin1"))!;
      writeFileSync(join(files, "leaf.pem"), leaf);
      const leafAlone = await code(ErrorCode.Connection, Client.connect({ ...chained.config("test"), tls: { ca: join(files, "leaf.pem"), name: "database.test" } }));
      assert.match(leafAlone.message, handshake(chained));
      // With the authority that issued it, the same file is one.
      writeFileSync(join(files, "leaf-and-issuer.pem"), leaf + readFileSync(fixture("intermediate-ca.pem"), "latin1"));
      await (await connect({ ...chained.config("test"), tls: { ca: join(files, "leaf-and-issuer.pem"), name: "database.test" } })).ping();

      // A certificate whose subject's common name is the name, with no
      // names of its own, is for nothing; exactly that certificate is
      // still the server's.
      for (const name of ["database.test", "127.0.0.1"]) {
        const refused = await code(ErrorCode.Connection, Client.connect({ ...commonName.config("test"), tls: { ca: fixture("chain-ca.pem"), name } }));
        assert.match(refused.message, handshake(commonName));
      }
      await (await connect({ ...commonName.config("test"), tls: { cert: fixture("common-name.pem"), name: "database.test" } })).ping();

      // A wildcard is the whole leftmost label or nothing: `d*.example.test`
      // is for no name.
      for (const name of ["database.example.test", "d.example.test", "db.example.test"]) {
        const refused = await code(ErrorCode.Connection, Client.connect({ ...partial.config("test"), tls: { ca: fixture("chain-ca.pem"), name } }));
        assert.match(refused.message, new RegExp(`${handshake(partial).source}*not for ${name.replace(/\./g, "\\.")}`), name);
      }

      // A file of PEM blocks is read for its certificates alone: the key
      // beside them, before or after, is passed over.
      const key = readFileSync(fixture("intermediate.key"), "latin1");
      const certificate = readFileSync(fixture("intermediate.pem"), "latin1");
      writeFileSync(join(files, "key-first.pem"), key + certificate);
      writeFileSync(join(files, "key-last.pem"), certificate + key);
      for (const file of ["key-first.pem", "key-last.pem"]) {
        await (await connect({ ...chained.config("test"), tls: { cert: join(files, file), name: "elsewhere.test" } })).ping();
      }
      writeFileSync(join(files, "authority-and-key.pem"), key + readFileSync(fixture("intermediate-ca.pem"), "latin1") + key);
      await (await connect({ ...chained.config("test"), tls: { ca: join(files, "authority-and-key.pem"), name: "database.test" } })).ping();
      // The file's first certificate is the one: the intermediate's,
      // second in the file, is not the server's.
      writeFileSync(join(files, "intermediate-first.pem"), readFileSync(fixture("intermediate-ca.pem"), "latin1") + certificate);
      const other = await code(ErrorCode.Connection, Client.connect({ ...chained.config("test"), tls: { cert: join(files, "intermediate-first.pem") } }));
      assert.match(other.message, /a certificate other than the one given to trust/);
      const keyOnly = await code(ErrorCode.Connection, Client.connect({ ...chained.config("test"), tls: { ca: fixture("intermediate.key") } }));
      assert.match(keyOnly.message, /TLS cannot be set up: .*intermediate\.key holds no certificate$/);

      // A certificate that names itself as its issuer is its own authority
      // only where its own key signed it: not one signed by another key
      // under the same name, whether it carries key identifiers, none, or
      // an authority's identifier by a serial that is not its own; nor is
      // one its own key signed under another's name.
      if (noOpenssl() === false) {
        made = new Certificates();
        const subject = "/CN=self-issued.test";
        made.make("other", { subject, extensions: AUTHORITY, serial: 1 });
        // An authority by another name, of the same key.
        made.make("another", { subject: "/CN=Another", extensions: AUTHORITY, key: "own" });
        for (const [name, identifiers, by] of [
          ["no-key-identifiers", ["subjectKeyIdentifier=none", "authorityKeyIdentifier=none"], "other"],
          ["key-identifiers", ["subjectKeyIdentifier=hash", "authorityKeyIdentifier=keyid:always"], "other"],
          ["serial-identifier", ["subjectKeyIdentifier=none", "authorityKeyIdentifier=issuer:always"], "other"],
          ["under-another-name", ["subjectKeyIdentifier=none", "authorityKeyIdentifier=none"], "another"],
        ] as [string, string[], string][]) {
          made.make(name, { subject, extensions: [...SERVER, ...identifiers], by, key: "own", serial: 2 });
          const server = await Server.start(path!, { tls: "required", certificate: made.bundle(`${name}-served`, name) });
          own.push(server);
          (await server.client("test")).close();
          const refused = await code(ErrorCode.Connection, Client.connect({ ...server.config("test"), host: "localhost", tls: { ca: made.path(`${name}.pem`) } }));
          assert.match(refused.message, new RegExp(`^the TLS handshake with the database at localhost:${server.port} failed: .`), name);
          // Exactly that certificate is still the server's.
          await (await connect({ ...server.config("test"), host: "localhost", tls: { cert: made.path(`${name}.pem`) } })).ping();
        }
      }
    } finally {
      rmSync(files, { recursive: true, force: true });
      made?.remove();
      await Promise.all(own.map((server) => server.stop()));
    }
  });

  // 13. A key webpki distrusts (one of eMudhra's G3 authorities', which
  // nobody here holds) refuses the chain wherever it is, the authority
  // included.
  test("a chain with a key webpki distrusts is refused", { skip: noOpenssl() }, () => {
    const made = new Certificates();
    try {
      made.make("root", { subject: "/CN=Root", extensions: AUTHORITY });
      made.make("ca", { subject: "/CN=Intermediate", extensions: AUTHORITY, by: "root" });
      made.make("leaf", { subject: "/CN=leaf", extensions: SERVER, by: "ca" });
      const names = ["leaf", "ca", "root"];
      const chain = (): X509Certificate[] => names.map((name) => new X509Certificate(readFileSync(made.path(`${name}.pem`))));
      assert.equal(unlike(chain()), undefined);
      const distrusted = Buffer.from(
        "3076301006072a8648ce3d020106052b8104002203620004e79ed9c04a9773c4735e51111da85ac2bd5e64ab374b80e12cbc2038ec1e4f0e3b812fc9859e1e67afb04e2f8bc97f7485ba65aa911ee8a4e45b62d5cc03d56be678b3c38cb4dc937ca2460e238453c892935d29d44f91e15606b63ccedab468",
        "hex",
      );
      for (const [at, name] of names.entries()) {
        const original = readFileSync(made.path(`${name}.pem`));
        made.withKey(name, names[at + 1] ?? name, distrusted);
        assert.match(unlike(chain()) ?? "taken", /has a key webpki distrusts$/, name);
        writeFileSync(made.path(`${name}.pem`), original);
      }
    } finally {
      made.remove();
    }
  });

  // R-O12, rule 17(d): a chain is verified as the Rust client (webpki)
  // verifies it, against certificates made here: the server's own
  // certificate is no authority unless it signed itself, and is still
  // asked its dates and its uses; every certificate below the authority
  // is asked its uses, its signature, its critical extensions and
  // whether it is an authority, and every key its kind and size; and the
  // names an authority or an intermediate is constrained to are kept.
  test("a chain is verified as the Rust client verifies it", { skip: noOpenssl() }, async () => {
    const made = new Certificates();
    const servers = new Map<string, Server>();
    try {
      made.make("root", { subject: "/CN=Root", extensions: AUTHORITY });
      const chain = (name: string, intermediate: string[], leaf: string[] = SERVER, root = "root"): string => {
        made.make(`${name}-ca`, { subject: `/CN=${name} intermediate`, extensions: [...AUTHORITY, ...intermediate], by: root });
        made.make(name, { subject: `/CN=${name}`, extensions: leaf, by: `${name}-ca` });
        return made.bundle(`${name}-served`, name, `${name}-ca`);
      };
      const own = (name: string, extensions: string[], days?: number): string => {
        made.make(name, { subject: `/CN=${name}`, extensions, ...(days === undefined ? {} : { days }) });
        return made.bundle(`${name}-served`, name);
      };
      const files: Record<string, string> = {
        chain: chain("chain", []),
        // Signed by their own key, as the server's own.
        self: own("self", SERVER),
        "self-signing-only": own("self-signing-only", [...SERVER, "keyUsage=critical,digitalSignature"]),
        "self-signing-only-expired": own("self-signing-only-expired", [...SERVER, "keyUsage=critical,digitalSignature"], -1),
        "self-signing-only-for-clients": own("self-signing-only-for-clients", [...SERVER.slice(0, 2), "extendedKeyUsage=clientAuth", "keyUsage=critical,digitalSignature"]),
        "self-expired": own("self-expired", SERVER, -1),
        "self-for-clients": own("self-for-clients", [...SERVER.slice(0, 2), "extendedKeyUsage=clientAuth"]),
        "self-for-any-use": own("self-for-any-use", [...SERVER.slice(0, 2), "extendedKeyUsage=anyExtendedKeyUsage"]),
        // The uses of the server's own certificate, and of its intermediate.
        "leaf-for-any-use": chain("leaf-for-any-use", [], [...SERVER.slice(0, 2), "extendedKeyUsage=anyExtendedKeyUsage"]),
        "leaf-for-no-use": chain("leaf-for-no-use", [], [...SERVER.slice(0, 2), "2.5.29.37=DER:30:00"]),
        "leaf-for-every-use": chain("leaf-for-every-use", [], SERVER.slice(0, 2)),
        "under-servers": chain("under-servers", ["extendedKeyUsage=serverAuth"]),
        "under-clients": chain("under-clients", ["extendedKeyUsage=clientAuth"]),
        "under-any-use": chain("under-any-use", ["extendedKeyUsage=anyExtendedKeyUsage"]),
        "under-no-use": chain("under-no-use", ["2.5.29.37=DER:30:00"]),
        // The names an intermediate is constrained to.
        "under-constrained": chain("under-constrained", ["nameConstraints=critical,permitted;DNS:.example.test"]),
      };
      // The names an authority is constrained to, which this server is not
      // for, and those it is for.
      made.make("constrained", { subject: "/CN=Constrained", extensions: [...AUTHORITY, "nameConstraints=critical,permitted;DNS:.example.test"] });
      files["below-constrained"] = chain("below-constrained", [], SERVER, "constrained");
      made.make("permitting", { subject: "/CN=Permitting", extensions: [...AUTHORITY, "nameConstraints=critical,permitted;DNS:localhost,permitted;IP:127.0.0.1/255.255.255.255"] });
      files["below-permitting"] = chain("below-permitting", [], SERVER, "permitting");
      await Promise.all(
        Object.entries(files).map(async ([name, file]) => {
          const server = await Server.start(path!, { tls: "required", certificate: file });
          servers.set(name, server);
          (await server.client("test")).close();
        }),
      );

      const attempt = (name: string, ...authorities: string[]): Promise<Client> => {
        const file = authorities.length === 1 ? made.path(`${authorities[0]}.pem`) : `${made.bundle(authorities.join("+"), ...authorities)}.pem`;
        return Client.connect({ ...servers.get(name)!.config("test"), host: "localhost", tls: { ca: file } });
      };
      const accepted = async (name: string, ...authorities: string[]): Promise<void> => {
        const db = await attempt(name, ...authorities).catch((e: unknown) => assert.fail(`${name} against ${authorities.join(", ")}: ${String(e)}`));
        try {
          await db.ping();
        } finally {
          db.close();
        }
      };
      const refused = async (name: string, ...authorities: string[]): Promise<void> => {
        const refusal = await code(ErrorCode.Connection, attempt(name, ...authorities));
        assert.match(refusal.message, new RegExp(`^the TLS handshake with the database at localhost:${servers.get(name)!.port} failed: .`), `${name} against ${authorities.join(", ")}`);
      };

      // 1. The server's own certificate is no authority by itself, also
      // where the server sends its intermediate after it; beside the root
      // or the intermediate, it is.
      await accepted("chain", "root");
      await accepted("chain", "chain-ca");
      await refused("chain", "chain");
      await accepted("chain", "chain", "root");
      await accepted("chain", "chain", "chain-ca");

      // 2. One that signed itself is its own authority, whatever uses of
      // its key it names; it is still asked its dates and its uses.
      await accepted("self", "self");
      await accepted("self-signing-only", "self-signing-only");
      await refused("self-expired", "self-expired");
      await refused("self-for-clients", "self-for-clients");
      await refused("self-for-any-use", "self-for-any-use");
      await refused("self-signing-only-expired", "self-signing-only-expired");
      await refused("self-signing-only-for-clients", "self-signing-only-for-clients");

      // 5. Where the server's own certificate, or its intermediate, names
      // the uses of its key, serving is one of them: any use alone is
      // not, and naming none is not either.
      await accepted("leaf-for-every-use", "root");
      await refused("leaf-for-any-use", "root");
      await refused("leaf-for-no-use", "root");
      await accepted("under-servers", "root");
      for (const name of ["under-clients", "under-any-use", "under-no-use"]) {
        await refused(name, "root");
        // Also where the file holds the server's own certificate.
        await refused(name, name, "root");
      }

      // 6. An authority's constraints on names are kept, as an
      // intermediate's are, also where the file holds the server's own
      // certificate.
      await refused("below-constrained", "constrained");
      await refused("below-constrained", "below-constrained", "constrained");
      await accepted("below-permitting", "permitting");
      await refused("under-constrained", "root");
      await refused("under-constrained", "under-constrained", "root");
      await refused("under-constrained", "under-constrained-ca");

      // 6b-10. What else webpki asks of every certificate below the
      // authority, and of the server's own where it is its own authority,
      // where OpenSSL alone would take the chain (or does not, and the row
      // guards it): each row is tried with its authority as tls_ca, and
      // among the system's (tls=on). The server cannot serve a certificate
      // webpki cannot read (of version 1, or with a critical extension it
      // does not know), so those are served by a server that only shakes
      // hands, and tried with tls_ca.
      const RSA = (bits: number): string[] => ["-algorithm", "RSA", "-pkeyopt", `rsa_keygen_bits:${bits}`];
      const EC = (curve: string): string[] => ["-algorithm", "EC", "-pkeyopt", `ec_paramgen_curve:${curve}`];
      const PSS = (salt: string): string[] => ["-sha256", "-sigopt", "rsa_padding_mode:pss", "-sigopt", `rsa_pss_saltlen:${salt}`];
      const below = (name: string, how: { ca?: Partial<Made>; leaf?: Partial<Made>; root?: string } = {}): Row => {
        made.make(`${name}-ca`, { subject: `/CN=${name} intermediate`, extensions: AUTHORITY, by: how.root ?? "root", ...how.ca });
        made.make(name, { subject: `/CN=${name}`, extensions: SERVER, by: `${name}-ca`, ...how.leaf });
        return { served: made.bundle(`${name}-served`, name, `${name}-ca`), authority: how.root ?? "root" };
      };
      const alone = (name: string, how: Partial<Made> = {}): Row => {
        made.make(name, { subject: `/CN=${name}`, extensions: SERVER, ...how });
        return { served: made.bundle(`${name}-served`, name), authority: name };
      };
      // One signed with RSA and SHA-256, signed again with the NULL
      // parameters of that algorithm left out.
      const withoutParameters = (name: string): Row => {
        below(name, { ca: { keyType: RSA(2048) } });
        made.withoutParameters(name, `${name}-ca`);
        return { served: made.bundle(`${name}-served`, name, `${name}-ca`), authority: "root" };
      };
      // Those signed again by hand as of a version but 3, their
      // extensions kept: the server's own, or its intermediate.
      const belowOfVersion = (name: string, which: "leaf" | "ca", version: 1 | 2): Row => {
        below(name);
        if (which === "leaf") made.version(name, `${name}-ca`, version);
        else made.version(`${name}-ca`, "root", version);
        return { served: made.bundle(`${name}-served`, name, `${name}-ca`), authority: "root" };
      };
      const aloneOfVersion = (name: string, version: 1 | 2): Row => {
        alone(name);
        made.version(name, name, version);
        return { served: made.bundle(`${name}-served`, name), authority: name };
      };
      // A chain of `count` intermediates, each signed by the one above.
      const deeper = (name: string, count: number): Row => {
        let by = "root";
        const intermediates: string[] = [];
        for (let at = 1; at <= count; at++) {
          made.make(`${name}-ca${at}`, { subject: `/CN=${name} intermediate ${at}`, extensions: AUTHORITY, by });
          intermediates.unshift((by = `${name}-ca${at}`));
        }
        made.make(name, { subject: `/CN=${name}`, extensions: SERVER, by });
        return { served: made.bundle(`${name}-served`, name, ...intermediates), authority: "root" };
      };
      interface Row {
        served: string;
        authority: string;
      }
      made.make("weak-root", { subject: "/CN=Weak root", extensions: AUTHORITY, keyType: RSA(1024) });
      // The authority is not asked its signature, its version or its
      // extensions, only its key.
      made.make("sha1-root", { subject: "/CN=SHA-1 root", extensions: AUTHORITY, keyType: RSA(2048), signing: ["-sha1"] });
      made.make("version-1-root", { subject: "/CN=Version 1 root", extensions: [] });
      made.make("huge-root", { subject: "/CN=Huge root", extensions: AUTHORITY, keyType: RSA(8200) });
      made.make("compressed-root", { subject: "/CN=Compressed root", extensions: AUTHORITY, point: "compressed" });
      const exponent = (e: number): string[] => [...RSA(2048), "-pkeyopt", `rsa_keygen_pubexp:${e}`];
      // An intermediate whose key is `key` (signed again by the root), on a
      // modulus whose primes are known, the server's certificate signed for
      // that key by hand.
      const factored = new Factored(65537n * 32769n);
      const keyed = (name: string, e: bigint, written?: string): Row => {
        below(name, { ca: { keyType: RSA(2048) } });
        // An even exponent signs only what has a square root: made again until it has.
        while (!made.signedBy(name, (encoded) => factored.sign(encoded, e))) made.make(name, { subject: `/CN=${name}`, extensions: SERVER, by: `${name}-ca` });
        made.withKey(`${name}-ca`, "root", factored.key(e, written));
        return { served: made.bundle(`${name}-served`, name, `${name}-ca`), authority: "root" };
      };
      made.make("deep-ca", { subject: "/CN=Deep top", extensions: [...AUTHORITY, "basicConstraints=critical,CA:TRUE,pathlen:0"], by: "root" });
      made.make("deep-ca2", { subject: "/CN=Deep below", extensions: AUTHORITY, by: "deep-ca" });
      made.make("deep", { subject: "/CN=deep", extensions: SERVER, by: "deep-ca2" });
      const serving = SERVER.slice(0, 2);
      const rows: [string, Row, boolean, "stand-in"?][] = [
        // 7. Server Gated Cryptography is not serving.
        ["leaf-ms-sgc", below("leaf-ms-sgc", { leaf: { extensions: [...serving, "extendedKeyUsage=msSGC"] } }), false],
        ["leaf-ns-sgc", below("leaf-ns-sgc", { leaf: { extensions: [...serving, "extendedKeyUsage=nsSGC"] } }), false],
        ["leaf-serving-and-sgc", below("leaf-serving-and-sgc", { leaf: { extensions: [...serving, "extendedKeyUsage=serverAuth,msSGC,nsSGC"] } }), true],
        ["under-ms-sgc", below("under-ms-sgc", { ca: { extensions: [...AUTHORITY, "extendedKeyUsage=msSGC"] } }), false],
        ["under-ns-sgc", below("under-ns-sgc", { ca: { extensions: [...AUTHORITY, "extendedKeyUsage=nsSGC"] } }), false],
        ["self-ms-sgc", alone("self-ms-sgc", { extensions: [...serving, "extendedKeyUsage=msSGC"] }), false],
        ["self-ns-sgc", alone("self-ns-sgc", { extensions: [...serving, "extendedKeyUsage=nsSGC"] }), false],
        // 6b. One that is its own authority is held to its own constraints
        // by webpki, which nothing here would hold it to.
        ["self-constrained", alone("self-constrained", { extensions: [...SERVER, "nameConstraints=critical,permitted;DNS:.example.test"] }), false],
        // 8. The algorithms of the signatures, and the keys that make them.
        ["signed-rsa-sha256", below("signed-rsa-sha256", { ca: { keyType: RSA(2048) } }), true],
        ["signed-rsa-sha512", below("signed-rsa-sha512", { ca: { keyType: RSA(2048) }, leaf: { signing: ["-sha512"] } }), true],
        ["signed-rsa-without-parameters", withoutParameters("signed-rsa-without-parameters"), true],
        ["signed-rsa-sha1", below("signed-rsa-sha1", { ca: { keyType: RSA(2048) }, leaf: { signing: ["-sha1"] } }), false],
        ["signed-rsa-sha224", below("signed-rsa-sha224", { ca: { keyType: RSA(2048) }, leaf: { signing: ["-sha224"] } }), false],
        ["signed-rsa-md5", below("signed-rsa-md5", { ca: { keyType: RSA(2048) }, leaf: { signing: ["-md5"] } }), false],
        ["signed-pss", below("signed-pss", { ca: { keyType: RSA(2048) }, leaf: { signing: PSS("digest") } }), true],
        ["signed-pss-short-salt", below("signed-pss-short-salt", { ca: { keyType: RSA(2048) }, leaf: { signing: PSS("20") } }), false],
        ["signed-p256-sha384", below("signed-p256-sha384", { leaf: { signing: ["-sha384"] } }), true],
        ["signed-p384-sha256", below("signed-p384-sha256", { ca: { keyType: EC("P-384") } }), true],
        ["signed-ecdsa-sha512", below("signed-ecdsa-sha512", { leaf: { signing: ["-sha512"] } }), false],
        ["signed-ed25519", below("signed-ed25519", { ca: { keyType: ["-algorithm", "ED25519"] } }), true],
        ["signed-rsa-1024", below("signed-rsa-1024", { ca: { keyType: RSA(1024) } }), false],
        ["signed-p521", below("signed-p521", { ca: { keyType: EC("P-521") } }), false],
        ["below-weak-root", below("below-weak-root", { root: "weak-root" }), false],
        ["self-sha1", alone("self-sha1", { signing: ["-sha1"] }), false],
        // 9. The server's certificate is no authority's; one above it is.
        ["leaf-authority", below("leaf-authority", { leaf: { extensions: [...serving.slice(0, 1), "basicConstraints=CA:TRUE", "extendedKeyUsage=serverAuth"] } }), false],
        ["self-authority", alone("self-authority", { extensions: [...serving.slice(0, 1), "basicConstraints=CA:TRUE", "extendedKeyUsage=serverAuth"] }), false],
        ["under-no-basic-constraints", below("under-no-basic-constraints", { ca: { extensions: ["keyUsage=critical,keyCertSign,cRLSign"] } }), false],
        ["under-netscape-authority", below("under-netscape-authority", { ca: { extensions: ["keyUsage=critical,keyCertSign,cRLSign", "nsCertType=sslCA"] } }), false],
        ["under-version-1", below("under-version-1", { ca: { extensions: [] } }), false],
        ["under-path-length", { served: made.bundle("deep-served", "deep", "deep-ca2", "deep-ca"), authority: "root" }, false],
        ["leaf-version-1", below("leaf-version-1", { leaf: { extensions: [] } }), false, "stand-in"],
        ["self-version-1", alone("self-version-1", { extensions: [] }), false, "stand-in"],
        // Of version 2, or of 1 with extensions, the server's own or its intermediate.
        ["leaf-version-2", belowOfVersion("leaf-version-2", "leaf", 2), false, "stand-in"],
        ["leaf-version-1-extensions", belowOfVersion("leaf-version-1-extensions", "leaf", 1), false, "stand-in"],
        ["under-version-2", belowOfVersion("under-version-2", "ca", 2), false],
        ["under-version-1-extensions", belowOfVersion("under-version-1-extensions", "ca", 1), false],
        ["self-version-2", aloneOfVersion("self-version-2", 2), false, "stand-in"],
        ["self-version-1-extensions", aloneOfVersion("self-version-1-extensions", 1), false, "stand-in"],
        // An authority by its basicConstraints though its key only signs.
        ["leaf-authority-signing-only", below("leaf-authority-signing-only", { leaf: { extensions: [...serving.slice(0, 1), "basicConstraints=CA:TRUE", "keyUsage=critical,digitalSignature", "extendedKeyUsage=serverAuth"] } }), false],
        ["self-authority-signing-only", alone("self-authority-signing-only", { extensions: [...serving.slice(0, 1), "basicConstraints=CA:TRUE", "keyUsage=critical,digitalSignature", "extendedKeyUsage=serverAuth"] }), false],
        // 12. At most six intermediates.
        ["six-intermediates", deeper("six-intermediates", 6), true],
        ["seven-intermediates", deeper("seven-intermediates", 7), false],
        // 11. Keys as ring reads them: an EC point uncompressed, an RSA
        // exponent odd and of 3 to 2^33-1.
        ["under-compressed-point", below("under-compressed-point", { ca: { point: "compressed" } }), false],
        ["under-hybrid-point", below("under-hybrid-point", { ca: { point: "hybrid" } }), false],
        ["leaf-compressed-point", below("leaf-compressed-point", { leaf: { point: "compressed" } }), false, "stand-in"],
        ["below-compressed-root", below("below-compressed-root", { root: "compressed-root" }), false],
        ["under-exponent-3", below("under-exponent-3", { ca: { keyType: exponent(3) } }), true],
        ["under-exponent-largest", below("under-exponent-largest", { ca: { keyType: exponent(2 ** 33 - 1) } }), true],
        ["under-exponent-too-large", below("under-exponent-too-large", { ca: { keyType: exponent(2 ** 33 + 1) } }), false],
        ["under-exponent-signed-by-hand", keyed("under-exponent-signed-by-hand", 65537n), true],
        ["under-exponent-1", keyed("under-exponent-1", 1n), false],
        ["under-exponent-even", keyed("under-exponent-even", 65538n), false],
        // 14. The same exponent with a needless leading zero.
        ["under-exponent-padded", keyed("under-exponent-padded", 65537n, "00010001"), false],
        // The authority's signature, version and extensions are its own.
        ["below-sha1-root", below("below-sha1-root", { root: "sha1-root" }), true],
        ["below-version-1-root", below("below-version-1-root", { root: "version-1-root" }), true],
        ["below-huge-root", below("below-huge-root", { root: "huge-root" }), false],
        // 10. No extension webpki does not know is critical.
        ["under-critical-policies", below("under-critical-policies", { ca: { extensions: [...AUTHORITY, "certificatePolicies=critical,1.2.3.4"] } }), false],
        ["leaf-critical-policies", below("leaf-critical-policies", { leaf: { extensions: [...SERVER, "certificatePolicies=critical,1.2.3.4"] } }), false, "stand-in"],
        ["self-critical-policies", alone("self-critical-policies", { extensions: [...SERVER, "certificatePolicies=critical,1.2.3.4"] }), false, "stand-in"],
        // What the server that only shakes hands serves is otherwise taken.
        ["leaf-stand-in", below("leaf-stand-in"), true, "stand-in"],
        ["self-stand-in", alone("self-stand-in"), true, "stand-in"],
      ];
      // Those that signed themselves, as the system's authorities.
      const system = made.path("system.pem");
      writeFileSync(system, ["root", "weak-root", "sha1-root", "version-1-root", "huge-root", "compressed-root", ...rows.filter(([name]) => name.startsWith("self-")).map(([name]) => name)].map((name) => readFileSync(made.path(`${name}.pem`), "latin1")).join(""));
      const failures: string[] = [];
      // A refusal is the handshake's, said as the client says it.
      const refusal = (outcome: string): string | undefined => (/^DbError: the TLS handshake with the database at localhost:\d+ failed: ./.test(outcome) ? outcome : undefined);
      for (const [name, { served, authority }, accepted, standIn] of rows) {
        const ca = made.path(`${authority}.pem`);
        if (standIn !== undefined) {
          const listener = createTlsServer({ cert: readFileSync(`${served}.pem`), key: readFileSync(`${served}.key`), minVersion: "TLSv1.3" }, (socket) => socket.end());
          listener.on("tlsClientError", () => {});
          await new Promise<void>((resolve) => listener.listen(0, "127.0.0.1", resolve));
          try {
            const port = (listener.address() as AddressInfo).port;
            const outcome = await dial({ ...required.config("test"), host: "localhost", port, tls: { ca } }).then(
              (stream) => {
                (stream as Socket).destroy();
                return "accepted";
              },
              (e: unknown) => String(e),
            );
            if (outcome !== (accepted ? "accepted" : refusal(outcome))) failures.push(`${name}, tls_ca: ${outcome}`);
          } finally {
            await new Promise((resolve) => listener.close(resolve));
          }
          continue;
        }
        const server = await Server.start(path!, { tls: "required", certificate: served });
        try {
          (await server.client("test")).close();
          const target = { ...server.config("test"), host: "localhost" };
          const outcome = await Client.connect({ ...target, tls: { ca } }).then(
            async (db) => {
              await db.ping();
              db.close();
              return "accepted";
            },
            (e: unknown) => String(e),
          );
          if (outcome !== (accepted ? "accepted" : refusal(outcome))) failures.push(`${name}, tls_ca: ${outcome}`);
          {
            const { stdout } = await run(process.execPath, ["--input-type=module", "-e", ON_SYSTEM, new URL("../src/index.js", import.meta.url).href, JSON.stringify({ ...target, tls: {} })], { env: { ...process.env, NODE_EXTRA_CA_CERTS: system } });
            const onSystem = stdout.trim();
            if (onSystem !== (accepted ? "accepted" : refusal(onSystem))) failures.push(`${name}, tls=on: ${onSystem}`);
          }
        } finally {
          await server.stop();
        }
      }
      assert.deepEqual(failures, []);
    } finally {
      await Promise.all([...servers.values()].map((server) => server.stop()));
      made.remove();
    }
  });

  // R-O12: a client told to use TLS never talks in the clear instead.
  test("a client asked for TLS does not talk to a server that serves none", async () => {
    const refused = await code(ErrorCode.Connection, Client.connect(url(open, "127.0.0.1", ca)));
    assert.match(refused.message, /the TLS handshake with the database at 127\.0\.0\.1:\d+ failed: .*does not serve TLS/);
    // The same client without the setting is served: it was the TLS.
    const clear = await connect(open.config("test"));
    await clear.ping();
  });
});

describe("against a server that listens on a Unix domain socket", { skip: process.platform === "win32" ? "no Unix domain sockets here" : serverAlone }, () => {
  let server: Server;

  before(async () => {
    server = await Server.start(path!, { socket: true });
    (await server.client("test")).close();
  });

  after(async () => {
    await server?.stop();
  });

  test("a client connects through the socket, and runs everything through it", async () => {
    const socket = encodeURIComponent(server.socket);
    // The host and port are not used: those here reach nothing.
    const db = await Client.connect(`database://test:${PASSWORD}@127.0.0.1:1?socket=${socket}&pool=2`);
    try {
      await db.createTable(new TableDef("notes").column(new ColumnDef("id", Type.Int)).column(new ColumnDef("body", Type.Text)).primaryKey(["id"]));
      const body = "z".repeat(300_000);
      for (let id = 0; id < 4; id++) await db.insert(Insert.into("notes").set("id", id).set("body", body));
      assert.equal((await db.query(Query.table("notes").whole())).length, 4);
      await db.transaction(async (tx) => {
        await tx.update(Update.table("notes").key([1]).set("body", "short"));
      });
      assert.equal((await db.get("notes", [1]))?.get("body"), "short");
    } finally {
      db.close();
    }
    const byConfig = await Client.connect({ ...server.config("test"), port: 1, socket: server.socket });
    await byConfig.ping();
    byConfig.close();
  });

  test("a socket that is not there, and a socket under TLS, are refused", async () => {
    const missing = join(server.directory, "nothing.sock");
    const refused = await code(ErrorCode.Connection, Client.connect({ ...server.config("test"), socket: missing }));
    assert.ok(refused.message.includes(`cannot reach the database at ${missing}`), refused.message);
    const encrypted = await code(ErrorCode.InvalidRequest, Client.connect({ ...server.config("test"), socket: server.socket, tls: {} }));
    assert.match(encrypted.message, /a Unix domain socket is not encrypted/);
    await code(ErrorCode.InvalidRequest, Client.connect(`database://test:${PASSWORD}@localhost?socket=${encodeURIComponent(server.socket)}&tls=on`));
  });
});

describe("against a server that keeps an archive", { skip: serverAlone }, () => {
  let server: Server;
  let plain: Server;
  let archive: string;

  before(async () => {
    archive = mkdtempSync(join(tmpdir(), "database-typescript-archive-"));
    [server, plain] = await Promise.all([Server.start(path!, { archive }), Server.start(path!)]);
  });

  after(async () => {
    await Promise.all([server?.stop(), plain?.stop()]);
    rmSync(archive, { recursive: true, force: true });
  });

  test("a database is recovered from the archive to a moment of its history", async () => {
    const admin = await server.admin();
    const db = await server.client("shop");
    try {
      await db.createTable(new TableDef("orders").column(new ColumnDef("id", Type.Int)).column(new ColumnDef("item", Type.Text)).primaryKey(["id"]));
      for (let id = 0; id < 5; id++) await db.insert(Insert.into("orders").set("id", id).set("item", "tea"));
      assert.match(await admin.admin.base(["shop"]), /shop/);
      await admin.admin.checkpoint();
      const before = await db.now();
      await db.delete(Delete.from("orders").planned().filter(col("id").ge(3)));
      await admin.admin.checkpoint();

      // Each commit is listed with its position: the one before the
      // delete is the moment to go back to.
      assert.match(await admin.admin.archive("shop"), /shop/);
      const listed = await admin.admin.archive("shop", true);
      const positions = listed
        .split("\n")
        .filter((line) => line.includes(" bytes") && !line.includes("base"))
        .map((line) => line.trim().split(/\s+/)[0]!);
      assert.equal(positions.length, 7, `the table, five rows and the delete: ${listed}`);
      const [generation, offset] = positions[5]!.split(":");
      const beforeDelete = Moment.position(BigInt(generation!), BigInt(offset!));

      // Only the administrator recovers; not over a database unasked;
      // not to a name without a password; not from a history not there.
      await code(ErrorCode.AccessDenied, db.admin.recover("shop", beforeDelete, "shop", true));
      await code(ErrorCode.AlreadyExists, admin.admin.recover("shop", beforeDelete, "shop"));
      assert.match((await code(ErrorCode.InvalidRequest, admin.admin.recover("shop", beforeDelete, "copy"))).message, /no password yet/);
      await code(ErrorCode.NotFound, admin.admin.recover("none", beforeDelete, "copy", false, PASSWORD));
      await assert.rejects(admin.admin.recover("shop", "end" as never, "copy", false, PASSWORD), TypeError);

      const ids = async (name: string, password = PASSWORD): Promise<unknown[]> => {
        const copy = await Client.connect(server.config(name, password));
        try {
          return (await copy.query(Query.table("orders").whole())).column("id");
        } finally {
          copy.close();
        }
      };
      assert.match(await admin.admin.recover("shop", beforeDelete, "at_position", false, "copy-password"), /at_position/);
      assert.deepEqual(await ids("at_position", "copy-password"), [0, 1, 2, 3, 4]);
      await admin.admin.recover("shop", Moment.time(before), "at_time", false, PASSWORD);
      assert.deepEqual(await ids("at_time"), [0, 1, 2, 3, 4]);
      await admin.admin.recover("shop", Moment.End, "at_end", false, PASSWORD);
      assert.deepEqual(await ids("at_end"), [0, 1, 2]);
      // Over itself, keeping its password.
      await admin.admin.recover("shop", beforeDelete, "shop", true);
      await code(ErrorCode.Unavailable, db.query(Query.table("orders").whole()));
      assert.deepEqual(await ids("shop"), [0, 1, 2, 3, 4]);
      // A base of every database at once.
      assert.match(await admin.admin.base(), /at_end/);
      await assert.rejects(admin.admin.base("shop" as never), TypeError);
    } finally {
      admin.close();
      db.close();
    }
    // A server without an archive says so.
    const without = await plain.admin();
    try {
      const refused = await code(ErrorCode.InvalidRequest, without.admin.base());
      assert.match(refused.message, /DATABASE_ARCHIVE/);
    } finally {
      without.close();
    }
  });
});

/** Fails at once, saying why, where the server binary cannot hold, move or attach. */
async function needsCluster(server: Server): Promise<void> {
  const admin = await server.admin();
  try {
    await admin.admin.hold("nothing");
  } catch (e) {
    // The server's own message says how to build it; anything else (the
    // database is not there) is the answer a cluster-built server gives.
    if (e instanceof DbError && /without `cluster`/.test(e.message)) throw e;
  } finally {
    admin.close();
  }
}

describe("between two servers, a database held and moved", { skip: serverAlone }, () => {
  let from: Server;
  let to: Server;
  const opened: Client[] = [];

  before(async () => {
    [from, to] = await Promise.all([Server.start(path!), Server.start(path!)]);
    await needsCluster(from);
  });

  after(async () => {
    for (const client of opened) client.close();
    await Promise.all([from?.stop(), to?.stop()]);
  });

  const admin = async (server: Server): Promise<Client> => {
    const client = await server.admin();
    opened.push(client);
    return client;
  };

  const events = (): TableDef => new TableDef("events").column(new ColumnDef("id", Type.Int)).column(new ColumnDef("body", Type.Text).nullable()).primaryKey(["id"]);
  const ids = async (db: Client): Promise<unknown[]> => (await db.query(Query.table("events").whole())).column("id");

  test("a held database takes no write until it is let go", async () => {
    const db = await from.client("held");
    opened.push(db);
    await db.createTable(events());
    await db.insert(Insert.into("events").set("id", 1));
    const source = await admin(from);
    const held = await source.admin.hold("held");
    assert.equal(held.name, "held");
    const refused = await code(ErrorCode.Unavailable, db.insert(Insert.into("events").set("id", 2)));
    assert.match(refused.message, /being moved/);
    await code(ErrorCode.Unavailable, db.batch(new Batch().add(Insert.into("events").set("id", 3))));
    await code(ErrorCode.Unavailable, db.roles.create("reader", "pw"));
    // Reads go on.
    const reading = await from.client("held");
    opened.push(reading);
    assert.deepEqual(await ids(reading), [1]);
    // Held once at a time; by the administrator alone; a database that is there.
    await code(ErrorCode.Unavailable, (await admin(from)).admin.hold("held"));
    await code(ErrorCode.AccessDenied, reading.admin.hold("held"));
    await code(ErrorCode.NotFound, source.admin.hold("nothing"));
    held.release();
    held.release();
    // Let go of, it takes writes again (a new connection: the ones the
    // hold refused were told to go).
    const again = await from.client("held");
    opened.push(again);
    await again.insert(Insert.into("events").set("id", 4));
    assert.deepEqual(await ids(again), [1, 4]);
    // Dropped through the hold, it is gone, and the guard holds nothing.
    const dropping = await source.admin.hold("held");
    await dropping.dropDatabase();
    assert.ok(!(await source.admin.listDatabases()).includes("held"));
    await code(ErrorCode.InvalidRequest, dropping.dropDatabase());
  });

  test("a database moves with everything it holds", async () => {
    const shop = await from.client("shop");
    opened.push(shop);
    await shop.createTable(new TableDef("orders").column(new ColumnDef("id", Type.Int).autoIncrement()).column(new ColumnDef("item", Type.Text)).primaryKey(["id"]).index(new IndexDef("orders_item").on(["item"])));
    await shop.insert(Insert.into("orders").set("item", "tea"));
    await shop.insert(Insert.into("orders").set("item", "milk"));
    await shop.roles.create("reporting", "role-password");
    await shop.roles.grant("reporting", Rights.READ, "orders");
    const stays = await from.client("stays");
    opened.push(stays);
    await stays.createTable(events());
    await stays.insert(Insert.into("events").set("id", 7));

    const bytes = await moveDatabase(await admin(from), await admin(to), "shop");
    assert.ok(bytes > 0);
    assert.ok(!(await (await admin(from)).admin.listDatabases()).includes("shop"));
    assert.ok((await (await admin(to)).admin.listDatabases()).includes("shop"));
    // The client of the source is told the database is gone.
    await code(ErrorCode.Unavailable, shop.query(Query.table("orders").whole()));
    const moved = await to.client("shop");
    opened.push(moved);
    assert.deepEqual((await moved.query(Query.table("orders").whole())).column("item"), ["tea", "milk"]);
    assert.deepEqual((await moved.query(Query.table("orders").index("orders_item", KeyRange.eq(["milk"])))).column("item"), ["milk"]);
    // Its counters and its roles came along.
    assert.equal((await moved.insert(Insert.into("orders").set("item", "jam").returning(["id"]))).one().int("id"), 3);
    const reporting = await Client.connect({ ...to.config("shop", "role-password"), role: "reporting" });
    opened.push(reporting);
    assert.equal((await reporting.query(Query.table("orders").whole())).length, 3);
    await code(ErrorCode.AccessDenied, reporting.insert(Insert.into("orders").set("item", "x")));
    assert.deepEqual(await ids(stays), [7]);
  });

  // A dump that waited for a restore that had stopped would wait for ever.
  test("a move that fails leaves the database where it was", { timeout: 60_000 }, async () => {
    const shop = await from.client("kept");
    opened.push(shop);
    await shop.createTable(events());
    await shop.insert(Insert.into("events").set("id", 1));
    const other = await to.client("kept");
    opened.push(other);
    await other.createTable(events());
    await other.insert(Insert.into("events").set("id", 99));

    // The destination has a database of that name: it is not replaced.
    const refused = await code(ErrorCode.AlreadyExists, moveDatabase(await admin(from), await admin(to), "kept"));
    assert.match(refused.message, /nothing was moved/);
    await code(ErrorCode.AlreadyExists, moveDatabase(await admin(from), await admin(from), "kept"));
    await code(ErrorCode.NotFound, moveDatabase(await admin(from), await admin(to), "nothing"));
    // A database's own password moves nothing.
    const mine = await from.client("mine");
    opened.push(mine);
    await code(ErrorCode.AccessDenied, moveDatabase(mine, await admin(to), "mine"));
    // Both are as they were, and the source takes writes.
    await shop.insert(Insert.into("events").set("id", 2));
    assert.deepEqual(await ids(shop), [1, 2]);
    assert.deepEqual(await ids(other), [99]);

    // A destination that does not take the copy: here one whose
    // administrator's password is not this one. The source is let go
    // of and nothing is left at the destination.
    const big = await from.client("big");
    opened.push(big);
    await big.createTable(events());
    const body = "x".repeat(4000);
    for (let chunk = 0; chunk < 10; chunk++) {
      let insert = Insert.into("events").columns(["id", "body"]);
      for (let n = 0; n < 100; n++) insert = insert.values([chunk * 100 + n, body]);
      await big.insert(insert);
    }
    const wrong = Client.lazy({ ...to.config(""), password: "not-the-password" });
    opened.push(wrong);
    await code(ErrorCode.AccessDenied, moveDatabase(await admin(from), wrong, "big"));
    // And a destination whose restore stops half way, the dump stopping with it.
    const shut = Client.lazy({ ...to.config(""), poolSize: 1 });
    opened.push(shut);
    const failing = Object.create(shut) as Client;
    Object.defineProperty(failing, "admin", {
      get: () => {
        const real = shut.admin;
        return Object.assign(Object.create(real) as typeof real, {
          restore: async (source: AsyncIterable<Uint8Array>) => {
            // Takes the first piece of the dump, then gives up.
            for await (const _ of source) break;
            throw new DbError(ErrorCode.Io, "the disk is full");
          },
        });
      },
    });
    const halfway = await code(ErrorCode.Io, moveDatabase(await admin(from), failing, "big"));
    assert.match(halfway.message, /database "big" was not moved: the destination did not take it: the disk is full/);
    const names = (await (await admin(from)).admin.listDatabases()).sort();
    assert.ok(names.includes("big") && names.includes("kept"));
    await big.insert(Insert.into("events").set("id", -1));
    assert.ok(!(await (await admin(to)).admin.listDatabases()).includes("big"));
  });

  // R-O15: a connection to the destination lost during the restore. The
  // move cannot tell from here whether the restore's end reached the
  // destination, which then put the database in place, so it says what to
  // look at; this one is cut before the end, and the destination has none.
  test("a move whose connection to the destination is lost says what to look at", { timeout: 60_000 }, async () => {
    // Servers of its own, so that the destination has no database at all.
    const [source, target] = await Promise.all([Server.start(path!), Server.start(path!)]);
    // The destination reached through a forwarder that cuts a connection
    // once it has carried 64 KiB to the server: part way through the dump
    // of 400 KB, and long after the greeting.
    const sockets = new Set<Socket>();
    const forwarder = createServer((client) => {
      sockets.add(client);
      client.on("close", () => sockets.delete(client));
      client.on("error", () => undefined);
      client.pause();
      const server = createConnection(target.port, "127.0.0.1", () => {
        server.pipe(client);
        let carried = 0;
        client.on("data", (piece: Buffer) => {
          if (carried >= 64 << 10) return;
          server.write(piece);
          carried += piece.length;
          // Both ways closed, as a network cut leaves them.
          if (carried >= 64 << 10) {
            client.destroy();
            server.destroy();
          }
        });
        client.on("close", () => server.destroy());
        client.resume();
      });
      sockets.add(server);
      server.on("close", () => sockets.delete(server));
      server.on("error", () => client.destroy());
    });
    await new Promise<void>((resolve) => forwarder.listen(0, "127.0.0.1", resolve));
    const port = (forwarder.address() as AddressInfo).port;
    const mine: Client[] = [];
    try {
      const shop = await source.client("shop");
      mine.push(shop);
      await shop.createTable(events());
      const body = "x".repeat(4000);
      let insert = Insert.into("events").columns(["id", "body"]);
      for (let id = 0; id < 100; id++) insert = insert.values([id, body]);
      await shop.insert(insert);
      const from = await source.admin();
      mine.push(from);
      const destination = await Client.connect({ ...target.config(""), port });
      mine.push(destination);

      const lost = await code(ErrorCode.Connection, moveDatabase(from, destination, "shop"));
      assert.ok(lost.message.startsWith('database "shop" was not moved: the connection to the destination was lost ('), lost.message);
      assert.ok(lost.message.endsWith('); it takes writes again here; if the destination now has "shop" (`database list` there), drop it there'), lost.message);
      // It is here, taking writes once the source has seen the holding
      // connection close; and cut before its end, the restore kept
      // nothing there.
      const deadline = Date.now() + 30_000;
      for (;;) {
        try {
          await shop.insert(Insert.into("events").set("id", 100));
          break;
        } catch (e) {
          assert.ok(e instanceof DbError && e.code === ErrorCode.Unavailable && Date.now() < deadline, String(e));
          await new Promise((resolve) => setTimeout(resolve, 5));
        }
      }
      assert.equal((await ids(shop)).length, 101);
      const there = await target.admin();
      mine.push(there);
      assert.deepEqual(await there.admin.listDatabases(), []);
    } finally {
      for (const client of mine) client.close();
      for (const socket of sockets) socket.destroy();
      await new Promise((resolve) => forwarder.close(resolve));
      await Promise.all([source.stop(), target.stop()]);
    }
  });
});

describe("against the servers of a cluster", { skip: serverAlone }, () => {
  let shared: string;
  let nodes: Server[];
  const opened: Client[] = [];

  before(async () => {
    shared = mkdtempSync(join(tmpdir(), "database-typescript-cluster-"));
    const archive = join(shared, "archive");
    const cluster = join(shared, "cluster");
    nodes = await Promise.all([Server.start(path!, { archive, cluster }), Server.start(path!, { archive, cluster })]);
    await needsCluster(nodes[0]!);
  });

  after(async () => {
    for (const client of opened) client.close();
    await Promise.all((nodes ?? []).map((node) => node.stop()));
    rmSync(shared, { recursive: true, force: true });
  });

  test("a database is let go of by one server and taken by another", async () => {
    const direct = await Promise.all(nodes.map((node) => node.admin()));
    opened.push(...direct);
    await direct[0]!.admin.createDatabase("shop", PASSWORD);
    // Whichever server has it serves it; the other says so.
    let holder = -1;
    let shop: Client | null = null;
    for (const [n, node] of nodes.entries()) {
      try {
        shop = await Client.connect(node.config("shop"));
        holder = n;
        break;
      } catch (e) {
        assert.ok(e instanceof DbError && e.code === ErrorCode.Unavailable, String(e));
      }
    }
    assert.ok(shop !== null && holder >= 0);
    opened.push(shop);
    await shop.createTable(new TableDef("events").column(new ColumnDef("id", Type.Int)).primaryKey(["id"]));
    await shop.insert(Insert.into("events").set("id", 1));
    const elsewhere = 1 - holder;

    // Let go of by hand, and asked for by hand on the other server.
    await code(ErrorCode.NotFound, direct[elsewhere]!.admin.detach("shop"));
    await direct[holder]!.admin.detach("shop");
    await direct[elsewhere]!.admin.attach("shop");
    await direct[elsewhere]!.admin.attach("shop", false);
    // The server that does not have it says who does, and takes it only by force.
    await code(ErrorCode.Unavailable, direct[holder]!.admin.attach("shop"));
    const there = await Client.connect(nodes[elsewhere]!.config("shop"));
    opened.push(there);
    assert.deepEqual((await there.query(Query.table("events").whole())).column("id"), [1]);
    await code(ErrorCode.Unavailable, Client.connect(nodes[holder]!.config("shop")));
    // By force, it is taken from the server that has it.
    await direct[holder]!.admin.attach("shop", true);
    const back = await Client.connect(nodes[holder]!.config("shop"));
    opened.push(back);
    assert.deepEqual((await back.query(Query.table("events").whole())).column("id"), [1]);
  });

  test("a server that is not one of a cluster attaches nothing", async () => {
    const alone = await Server.start(path!);
    try {
      const admin = await alone.admin();
      try {
        assert.match((await code(ErrorCode.InvalidRequest, admin.admin.attach("shop"))).message, /DATABASE_CLUSTER/);
        assert.match((await code(ErrorCode.InvalidRequest, admin.admin.detach("shop"))).message, /DATABASE_CLUSTER/);
      } finally {
        admin.close();
      }
    } finally {
      await alone.stop();
    }
  });
});

describe("against a cluster of one server, a sharded database", { skip: serverAlone }, () => {
  let shared: string;
  let server: Server;
  const opened: Client[] = [];

  before(async () => {
    shared = mkdtempSync(join(tmpdir(), "database-typescript-sharded-"));
    server = await Server.start(path!, { archive: join(shared, "archive"), cluster: join(shared, "cluster") });
    await needsCluster(server);
  });

  after(async () => {
    for (const client of opened) client.close();
    await server?.stop();
    rmSync(shared, { recursive: true, force: true });
  });

  test("its tables are split or copied, a query reads every shard, and a transaction commits on all of them or on none", async () => {
    const admin = await server.admin();
    opened.push(admin);
    await admin.admin.createShardedDatabase("shop", PASSWORD, 2);
    await code(ErrorCode.AlreadyExists, admin.admin.createShardedDatabase("shop", PASSWORD, 2));
    await admin.admin.createShardedDatabaseIfNotExists("shop", PASSWORD, 2);
    assert.match((await code(ErrorCode.InvalidRequest, admin.admin.createShardedDatabase("three", PASSWORD, 3))).message, /a power of two/);
    assert.deepEqual(await admin.admin.listDatabases(), ["shop"]);
    const db = await Client.connect(server.config("shop"));
    opened.push(db);

    const split = new TableDef("orders").column(new ColumnDef("customer", Type.Int)).column(new ColumnDef("n", Type.Int)).column(new ColumnDef("item", Type.Int)).primaryKey(["customer", "n"]);
    await db.createShardedTable(split, ["customer"]);
    await db.createReferenceTable(new TableDef("items").column(new ColumnDef("id", Type.Int)).column(new ColumnDef("price", Type.Int)).primaryKey(["id"]));
    // A table of a sharded database says how it is split.
    await code(ErrorCode.InvalidRequest, db.createTable(new TableDef("plain").column(new ColumnDef("id", Type.Int)).primaryKey(["id"])));
    assert.deepEqual((await db.describe()).map((table) => table.name).sort(), ["items", "orders"]);

    for (const id of [1, 2]) await db.insert(Insert.into("items").set("id", id).set("price", id * 10));
    const customers = Array.from({ length: 20 }, (_, i) => i + 1);
    for (const customer of customers) await db.insert(Insert.into("orders").set("customer", customer).set("n", 1).set("item", 1));
    // One query, answered by both shards.
    assert.deepEqual(((await db.query(Query.table("orders").planned())).column("customer") as number[]).sort((a, b) => a - b), customers);
    assert.deepEqual((await db.query(Query.table("orders").planned().orderBy(col("customer").desc()).limit(5))).column("customer"), [20, 19, 18, 17, 16]);
    // Each shard is a database by its own name: the first has customer 1's
    // rows and the second customer 2's, and each has the items whole.
    for (const [n, customer] of [1, 2].entries()) {
      const shard = await Client.connect(server.config(`shop--${n}`));
      opened.push(shard);
      const held = (await shard.query(Query.table("orders").planned())).column("customer");
      assert.ok(held.includes(customer) && !held.includes(3 - customer), `shard ${n} holds the customers ${String(held)}`);
      assert.deepEqual((await shard.query(Query.table("items").planned())).column("id"), [1, 2]);
    }

    // A transaction on both shards commits on both, or on neither.
    const bought = async (): Promise<unknown[]> => [(await db.get("orders", [1, 1]))?.get("item"), (await db.get("orders", [2, 1]))?.get("item")];
    const both = async (tx: Transaction, item: number): Promise<void> => {
      for (const customer of [1, 2]) assert.equal((await tx.update(Update.table("orders").key([customer, 1]).set("item", item))).affected, 1);
    };
    await db.transaction((tx) => both(tx, 2));
    assert.deepEqual(await bought(), [2, 2]);
    await assert.rejects(
      db.transaction(async (tx) => {
        await both(tx, 1);
        throw new Error("not after all");
      }),
      /not after all/,
    );
    assert.deepEqual(await bought(), [2, 2]);

    // A transaction that is the only writer is on one shard. Where
    // `transaction` begins as one, it is refused at the second shard and
    // run again beside the others.
    await code(ErrorCode.SeveralShards, db.exclusive((tx) => both(tx, 3)));
    assert.deepEqual(await bought(), [2, 2]);
    const writer = await Client.connect({ ...server.config("shop"), optimisticRuns: 0 });
    opened.push(writer);
    let runs = 0;
    await writer.transaction((tx) => {
      runs++;
      return both(tx, 3);
    });
    assert.equal(runs, 2);
    assert.deepEqual(await bought(), [3, 3]);

    await admin.admin.dropDatabase("shop");
    assert.deepEqual(await admin.admin.listDatabases(), []);
  });

  /**
   * A forwarder to the server, which counts the requests each database is
   * sent after the greeting: `count(database)`. `close` stops it.
   */
  async function counting(): Promise<{ port: number; count: (database: string) => number; close: () => Promise<void> }> {
    const asked = new Map<string, number>();
    const sockets = new Set<Socket>();
    const forwarder = createServer((client) => {
      const upstream = createConnection(server.port, "127.0.0.1");
      for (const socket of [client, upstream]) {
        sockets.add(socket);
        socket.on("close", () => sockets.delete(socket));
        socket.on("error", () => undefined);
      }
      client.on("close", () => upstream.destroy());
      upstream.on("close", () => client.destroy());
      upstream.pipe(client);
      let database: string | null = null;
      let held = Buffer.alloc(0);
      client.on("data", (piece: Buffer) => {
        upstream.write(piece);
        held = Buffer.concat([held, piece]);
        while (held.length >= 4 && held.length >= 4 + held.readUInt32LE(0)) {
          const payload = held.subarray(4, 4 + held.readUInt32LE(0));
          held = held.subarray(4 + payload.length);
          if (database === null) {
            // The greeting: its `timeout_ms`, its tag, the version, then the database.
            const r = new Reader(payload);
            r.varint();
            r.u8();
            r.u32();
            database = r.text();
          } else {
            asked.set(database, (asked.get(database) ?? 0) + 1);
          }
        }
      });
    });
    await new Promise<void>((resolve) => forwarder.listen(0, "127.0.0.1", resolve));
    return {
      port: (forwarder.address() as AddressInfo).port,
      count: (database: string): number => asked.get(database) ?? 0,
      close: async () => {
        for (const socket of sockets) socket.destroy();
        await new Promise((resolve) => forwarder.close(resolve));
      },
    };
  }

  test("a statement for one shard is sent straight to it", async () => {
    const admin = await server.admin();
    opened.push(admin);
    await admin.admin.createShardedDatabase("market", PASSWORD, 4);
    // The client reaches the server through a forwarder, which counts
    // the requests each database is sent after the greeting.
    const forwarder = await counting();
    const count = forwarder.count;
    const toShards = (): number => [0, 1, 2, 3].reduce((sum, n) => sum + count(`market--${n}`), 0);
    try {
      const db = await Client.connect({ ...server.config("market"), port: forwarder.port });
      opened.push(db);
      await db.createShardedTable(new TableDef("orders").column(new ColumnDef("customer", Type.Int)).column(new ColumnDef("n", Type.Int)).column(new ColumnDef("item", Type.Int)).primaryKey(["customer", "n"]), ["customer"]);
      await db.createReferenceTable(new TableDef("items").column(new ColumnDef("id", Type.Int)).column(new ColumnDef("price", Type.Int)).primaryKey(["id"]));
      // The map and the tables are read with the first statement, this
      // write to a reference table, which then goes to the database.
      await db.insert(Insert.into("items").set("id", 1).set("price", 10));
      const whole = count("market");
      assert.equal(toShards(), 0);

      const customers = [1, 2, 3, 4, 5, 6, 7, 8];
      for (const customer of customers) await db.insert(Insert.into("orders").set("customer", customer).set("n", 1).set("item", customer * 10));
      for (const customer of customers) assert.equal((await db.get("orders", [customer, 1]))?.get("item"), customer * 10);
      const [, again] = await db.batch(new Batch().add(Update.table("orders").key([1, 1]).set("item", 11)).add(Query.table("orders").key([1, 1])));
      assert.equal(again!.one().get("item"), 11);
      // None of them went to the database itself.
      assert.equal(count("market"), whole);
      // Each shard was sent the statements for the customers it holds:
      // customer 1's in shard 2 and customer 2's in shard 1, as their
      // hashes say.
      const holders: number[][] = [];
      for (let n = 0; n < 4; n++) {
        const shard = await Client.connect(server.config(`market--${n}`));
        opened.push(shard);
        const held = (await shard.query(Query.table("orders").planned())).column("customer") as number[];
        holders.push(held);
        assert.equal(count(`market--${n}`), 2 * held.length + (held.includes(1) ? 1 : 0), `shard ${n} holds ${String(held)}`);
      }
      assert.deepEqual(holders.flat().sort((a, b) => a - b), customers);
      assert.ok(holders[2]!.includes(1) && holders[1]!.includes(2), String(holders));

      // A reference table is read on a shard, and so is a query whose
      // filter gives the shard key one value, on that value's shard, and
      // a transaction on its shard: its beginning with its statement, and
      // its commit. A query that names no shard key goes to the database
      // itself.
      const sent = toShards();
      assert.equal((await db.get("items", [1]))?.get("price"), 10);
      const third = `market--${holders.findIndex((held) => held.includes(3))}`;
      const before = count(third);
      assert.deepEqual((await db.query(Query.table("orders").planned().filter(col("customer").eq(3)))).column("item"), [30]);
      assert.equal(count(third), before + 1);
      assert.deepEqual([count("market"), toShards()], [whole, sent + 2]);
      assert.equal((await db.query(Query.table("orders").planned())).length, customers.length);
      await db.transaction((tx) => tx.update(Update.table("orders").key([2, 1]).set("item", 21)));
      assert.deepEqual([count("market"), toShards()], [whole + 1, sent + 4]);
      assert.equal((await db.get("orders", [2, 1]))?.get("item"), 21);
    } finally {
      await forwarder.close();
    }
    await admin.admin.dropDatabase("market");
  });

  test("a transaction's statements go straight to their shards, and it commits on all of them or on none", async () => {
    const admin = await server.admin();
    opened.push(admin);
    await admin.admin.createShardedDatabase("bank", PASSWORD, 4);
    const forwarder = await counting();
    const { count } = forwarder;
    try {
      const db = await Client.connect({ ...server.config("bank"), port: forwarder.port });
      opened.push(db);
      await db.createShardedTable(new TableDef("accounts").column(new ColumnDef("id", Type.Int)).column(new ColumnDef("balance", Type.Int)).primaryKey(["id"]), ["id"]);
      await db.createReferenceTable(new TableDef("items").column(new ColumnDef("id", Type.Int)).column(new ColumnDef("price", Type.Int)).primaryKey(["id"]));
      await db.insert(Insert.into("items").set("id", 1).set("price", 5));
      // Accounts 1, 2 and 9 are in shards 2, 1 and 0 of the four.
      const [here, there, elsewhere] = [1, 2, 9];
      for (const id of [here, there, elsewhere]) await db.insert(Insert.into("accounts").set("id", id).set("balance", 100));
      const balance = async (on: Db, id: number): Promise<number> => (await on.get("accounts", [id]))!.get("balance") as number;
      const balances = async (): Promise<number[]> => [await balance(db, here), await balance(db, there)];
      const asked = (): number[] => [count("bank"), count("bank--0"), count("bank--1"), count("bank--2")];
      const since = (before: number[]): number[] => asked().map((n, at) => n - before[at]!);

      // Read on two shards, written on two, committed on both. Each
      // shard is sent its statements alone, the first with the
      // transaction's beginning, and its seal; the database, the commit
      // of the two.
      let before = asked();
      const moved = await db.transaction(async (tx) => {
        const [from, to] = [await balance(tx, here), await balance(tx, there)];
        const price = (await tx.get("items", [1]))!.get("price") as number;
        await tx.update(Update.table("accounts").key([here]).set("balance", from - price));
        await tx.update(Update.table("accounts").key([there]).set("balance", to + price));
        // It reads its own writes on each shard, and one clock on both.
        assert.deepEqual([await balance(tx, here), await balance(tx, there)], [95, 105]);
        const clock = async (id: number): Promise<unknown> => (await tx.query(Query.table("accounts").key([id]).select("at", now()))).one().get("at");
        assert.deepEqual(await clock(here), await clock(there));
        return price;
      });
      // Shard 2: begin with a read, the item, an update, a read, the
      // clock, the seal. Shard 1: begin with a read, an update, a read,
      // the clock, the seal. The database: the commit.
      assert.deepEqual(since(before), [1, 0, 5, 6]);
      assert.deepEqual([moved, ...(await balances())], [5, 95, 105]);

      // What it read on one shard is changed by another's commit before
      // it commits: it conflicts as a whole, and its write on the other
      // shard is not made.
      let tx = await db.beginOptimistic();
      const seen = await balance(tx, there);
      await tx.update(Update.table("accounts").key([here]).set("balance", seen + 1000));
      await db.update(Update.table("accounts").key([there]).set("balance", 0));
      await code(ErrorCode.Conflict, tx.commit());
      assert.deepEqual(await balances(), [95, 0]);
      // Rolled back, it leaves nothing on any shard, and the database
      // itself is asked nothing.
      before = asked();
      tx = await db.beginOptimistic();
      await tx.update(Update.table("accounts").key([here]).set("balance", 1));
      await tx.update(Update.table("accounts").key([there]).set("balance", 1));
      await tx.rollback();
      assert.deepEqual(since(before), [0, 0, 2, 2]);
      assert.deepEqual(await balances(), [95, 0]);
      // A savepoint stands on every shard it comes to, before and after.
      tx = await db.beginOptimistic();
      await tx.update(Update.table("accounts").key([here]).set("balance", 96));
      await tx.savepoint("s");
      await tx.update(Update.table("accounts").key([here]).set("balance", 1));
      await tx.update(Update.table("accounts").key([there]).set("balance", 1));
      await tx.rollbackTo("s");
      await tx.update(Update.table("accounts").key([there]).set("balance", 2));
      await tx.commit();
      assert.deepEqual(await balances(), [96, 2]);

      // On one shard it is that shard's transaction, of any kind, and
      // the database itself hears nothing of it.
      before = asked();
      await db.transaction((tx) => tx.update(Update.table("accounts").key([elsewhere]).set("balance", col("balance").add(1))));
      await db.exclusive((tx) => tx.update(Update.table("accounts").key([elsewhere]).set("balance", col("balance").add(1))));
      assert.deepEqual(since(before), [0, 4, 0, 0]);
      assert.equal(await balance(db, elsewhere), 102);
      // The only writer of one shard is not the only writer of two.
      tx = await db.begin();
      await tx.update(Update.table("accounts").key([here]).set("balance", 7));
      assert.match((await code(ErrorCode.SeveralShards, tx.update(Update.table("accounts").key([there]).set("balance", 7)))).message, /one shard/);
      // Committed regardless, nothing of it takes effect.
      await code(ErrorCode.TransactionAborted, tx.commit());
      assert.equal(await balance(db, here), 96);
      // A statement inside a transaction says which shard it is for.
      tx = await db.beginOptimistic();
      assert.match((await code(ErrorCode.InvalidRequest, tx.update(Update.table("accounts").planned().filter(col("balance").gt(0)).set("balance", 0)))).message, /names the shard key/);
      await tx.rollback();
      // After a statement that failed, only a rollback is left, and a
      // commit commits nothing.
      tx = await db.beginOptimistic();
      await tx.update(Update.table("accounts").key([here]).set("balance", 1));
      await tx.update(Update.table("accounts").key([there]).set("balance", 1));
      await code(ErrorCode.UniqueViolation, tx.insert(Insert.into("accounts").set("id", there).set("balance", 1)));
      await code(ErrorCode.TransactionAborted, tx.update(Update.table("accounts").key([here]).set("balance", 2)));
      await code(ErrorCode.TransactionAborted, tx.commit());
      assert.deepEqual([...(await balances()), await balance(db, elsewhere)], [96, 2, 102]);
      // One that only reads reads each shard as it was when it came to
      // it, and a statement of it that is refused leaves it reading.
      tx = await db.beginRead();
      assert.equal(await balance(tx, here), 96);
      await db.update(Update.table("accounts").key([here]).set("balance", 97));
      assert.equal(await balance(tx, here), 96);
      await assert.rejects(tx.update(Update.table("accounts").key([here]).set("balance", 1)));
      assert.equal(await balance(tx, there), 2);
      await tx.commit();
      // No shard was left holding the rows: the next transaction on them commits at once.
      await db.transaction(async (tx) => {
        await tx.update(Update.table("accounts").key([here]).set("balance", 90));
        await tx.update(Update.table("accounts").key([there]).set("balance", 10));
      });
      assert.deepEqual(await balances(), [90, 10]);
    } finally {
      await forwarder.close();
    }
    await admin.admin.dropDatabase("bank");
  });
});
