// The requests of protocol versions 3 to 11 that the golden vectors do
// not hold, written with this client's builders and compared byte by
// byte: with the example docs/PROTOCOL.md gives, where it gives one (a
// prepared statement, a transaction's first statement, a batch, explain,
// a grant, a sharded database and its tables), and otherwise with bytes
// written out from the layout its tables give. And what the builders
// refuse before anything is sent.

import assert from "node:assert/strict";
import { test } from "node:test";

import { decodeResponse, encodeRequest } from "../src/codec.js";
import { Batch, Client, ColumnDef, DbError, Delete, ErrorCode, Moment, Prepared, Query, Rights, TableDef, Timestamp, Type, Update, col, config, param, toWire, type ast } from "../src/index.js";
import * as browser from "../src/socket-browser.js";
import { hex, unhex } from "./describe.js";

/** Bytes as docs/PROTOCOL.md writes them, spaced, without their comments. */
function bytes(spaced: string): string {
  return spaced.replace(/\s+/g, "");
}

const encoded = (request: ast.Request): string => hex(encodeRequest(request, 1000n));

/** The statement docs/PROTOCOL.md's examples share: the row of `t` whose key is the first value given. */
const byKey = (): Query => Query.table("t").key([param(0)]);
const QUERY = bytes("09 01 74 00 01 00 01 01 01 16 00 01 01 16 00 00" + " 00 00 00 00 00 00" + " 00 00 00 00 00");

/** A prepared statement known as `id`, as the examples number it: a `Prepared` numbers itself. */
function numbered(request: ast.Request, id: bigint, keep: boolean): ast.Request {
  switch (request.kind) {
    case "prepared":
      return { ...request, id, statement: keep ? request.statement : null };
    case "begin_with":
    case "explain":
      return { ...request, statement: numbered(request.statement, id, keep) };
    case "batch":
      return { ...request, items: request.items.map((item) => ({ ...item, statement: numbered(item.statement, id, keep) })) };
    default:
      return request;
  }
}

const run = (prepared: Prepared, params: unknown[]): ast.Request => ({ kind: "prepared", id: prepared.id, statement: prepared.statement, params: params.map((v) => toWire(v as never)) });

test("a prepared statement, with its statement and by its number", () => {
  const prepared = new Prepared(byKey());
  assert.deepEqual(prepared.statement, { kind: "query", query: byKey().spec });
  assert.equal(hex(encodeRequest(prepared.statement, 0n)).slice(2), QUERY);
  assert.equal(encoded(numbered(run(prepared, [5]), 7n, true)), bytes(`e8 07 13 07 01 ${QUERY} 01 03 0a`));
  assert.equal(encoded(numbered(run(prepared, [5]), 7n, false)), bytes("e8 07 13 07 00 01 03 0a"));
  // Each is numbered apart from every other in the process.
  const other = new Prepared(byKey());
  assert.ok(other.id > prepared.id);
});

test("a transaction that begins with its first statement", () => {
  const prepared = new Prepared(byKey());
  const request: ast.Request = { kind: "begin_with", txn: "optimistic", lockWaitMs: 5000n, statement: run(prepared, [5]) };
  assert.equal(encoded(numbered(request, 7n, false)), bytes("e8 07 14 02 88 27 13 07 00 01 03 0a"));
});

test("a batch, with what a statement must affect", () => {
  const prepared = new Prepared(byKey());
  const batch = new Batch()
    .add(Update.table("t").key([1]).set("a", col("a").sub(1)))
    .expect(1)
    .addPrepared(prepared, [5]);
  assert.deepEqual([batch.length, batch.isEmpty, new Batch().isEmpty], [2, false, true]);
  const update = "0b 0174 00 01 00 01 01 01 01 03 02 01 01 01 03 02 00 0000000000000000000000 01 0161 0e 01 02 00 0161 01 03 02 00";
  const expected = bytes(`e8 07 15 02 ${update} 01 01 13 07 00 01 03 0a 00`);
  assert.equal(encoded(numbered({ kind: "batch", items: [...batch.items] }, 7n, false)), expected);
  // A batch is not changed by what is built from it.
  const longer = batch.add(Query.table("t").whole());
  assert.deepEqual([batch.length, longer.length], [2, 3]);
  assert.equal(batch.expect(0).items[1]!.expect, 0n);
  assert.equal(batch.items[1]!.expect, null);
});

test("a statement explained, and the answer", () => {
  const prepared = new Prepared(byKey());
  assert.equal(encoded(numbered({ kind: "explain", statement: run(prepared, [5]) }, 7n, false)), bytes("e8 07 16 13 07 00 01 03 0a"));
  // A query of the whole table, which it asks for as such.
  assert.equal(encoded({ kind: "explain", statement: { kind: "query", query: Query.table("t").whole().spec } }), bytes("e8 07 16 09 01 74 00 05 00 00 00 00 00 00 00 00 00 00 00"));
  const answer = decodeResponse(
    unhex(
      bytes(`
03 00 05
0d 69 6e 64 65 78 5f 65 6e 74 72 69 65 73
09 72 6f 77 73 5f 72 65 61 64
0d 72 6f 77 73 5f 72 65 74 75 72 6e 65 64
06 6d 69 63 72 6f 73
03 77 61 79
01 00 01
03 00 03 64 03 64
03 e0 03
06 16 22 74 22 20 62 79 20 74 68 65 20 77 68 6f 6c 65 20 74 61 62 6c 65`),
    ),
  );
  assert.equal(answer.kind, "rows");
  assert.ok(answer.kind === "rows");
  assert.deepEqual(answer.columns, ["index_entries", "rows_read", "rows_returned", "micros", "way"]);
  assert.deepEqual(answer.rows[0], [toWire(0), toWire(50), toWire(50), toWire(240), toWire('"t" by the whole table')]);
});

test("a grant, and the rights", () => {
  const request: ast.Request = { kind: "admin", admin: { kind: "grant", role: "reader", table: "orders", rights: Rights.READ | Rights.INSERT } };
  assert.equal(encoded(request), bytes("e8 07 12 0f 06 72 65 61 64 65 72 01 06 6f 72 64 65 72 73 03"));
  assert.equal(Rights.WRITE, Rights.INSERT | Rights.UPDATE | Rights.DELETE);
  assert.equal(Rights.ALL, Rights.READ | Rights.WRITE | Rights.SCHEMA);
  // A bit that is no right is not sent: it may be one a later version gives a meaning to.
  assert.throws(() => encoded({ kind: "admin", admin: { kind: "grant", role: "r", table: null, rights: 32 } }), RangeError);
  assert.equal(encoded({ kind: "admin", admin: { kind: "revoke", role: "r", table: null, rights: Rights.ALL } }), bytes("e8 07 12 10 01 72 00 1f"));
});

test("the requests of the archive and of a move", () => {
  const admin = (a: ast.AdminRequest): string => encoded({ kind: "admin", admin: a });
  assert.equal(admin({ kind: "base", databases: ["a", "b"] }), bytes("e8 07 12 12 02 01 61 01 62"));
  assert.equal(admin({ kind: "archive", history: "a", commits: true }), bytes("e8 07 12 13 01 61 01"));
  assert.equal(admin({ kind: "recover", from: "a", to: Moment.End, target: "b", replace: false, password: "p" }), bytes("e8 07 12 14 01 61 00 01 62 00 01 70"));
  assert.equal(admin({ kind: "recover", from: "a", to: Moment.time(new Timestamp(-1n)), target: "b", replace: true, password: "" }), bytes("e8 07 12 14 01 61 01 01 01 62 01 00"));
  assert.equal(admin({ kind: "recover", from: "a", to: Moment.position(3, 300n), target: "b", replace: false, password: "" }), bytes("e8 07 12 14 01 61 02 03 ac 02 01 62 00 00"));
  assert.equal(admin({ kind: "hold", name: "a" }), bytes("e8 07 12 15 01 61"));
  assert.equal(admin({ kind: "attach", name: "a", force: true }), bytes("e8 07 12 16 01 61 01"));
  assert.equal(admin({ kind: "detach", name: "a" }), bytes("e8 07 12 17 01 61"));
  assert.equal(admin({ kind: "create_role", name: "r", password: "p", ifNotExists: true }), bytes("e8 07 12 0c 01 72 01 70 01"));
  assert.equal(admin({ kind: "drop_role", name: "r", ifExists: false }), bytes("e8 07 12 0d 01 72 00"));
  assert.equal(admin({ kind: "set_role_password", name: "r", password: "p" }), bytes("e8 07 12 0e 01 72 01 70"));
  assert.equal(admin({ kind: "list_roles" }), bytes("e8 07 12 11"));
});

/** The tables of docs/PROTOCOL.md's examples of version 11: `orders`, whose primary key is two int columns, and `items`, whose is one. */
const ORDERS = new TableDef("orders").column(new ColumnDef("customer", Type.Int)).column(new ColumnDef("n", Type.Int)).primaryKey(["customer", "n"]);
const ITEMS = new TableDef("items").column(new ColumnDef("id", Type.Int)).primaryKey(["id"]);
const ORDERS_DEF = bytes(`
06 6f 72 64 65 72 73
02
08 63 75 73 74 6f 6d 65 72
02 00 00 00
01 6e
02 00 00 00
02
08 63 75 73 74 6f 6d 65 72
01 6e
00 00 00 00`);
const ITEMS_DEF = bytes("05 69 74 65 6d 73 01 02 69 64 02 00 00 00 01 02 69 64 00 00 00 00");

test("the requests of a sharded database", () => {
  const created = (shards: number): string => encoded({ kind: "admin", admin: { kind: "create_sharded", name: "shop", password: "pw", shards, ifNotExists: true } });
  assert.equal(created(64), bytes("e8 07 12 18 04 73 68 6f 70 02 70 77 40 01"));
  const table = (def: TableDef, key: number, ifNotExists: boolean): string => encoded({ kind: "shard", shard: { kind: "create_table", def: def.spec, key, ifNotExists } });
  assert.equal(table(ORDERS, 1, false), bytes(`e8 07 17 02 ${ORDERS_DEF} 01 00`));
  assert.equal(table(ITEMS, 0, true), bytes(`e8 07 17 02 ${ITEMS_DEF} 00 01`));
  const sharded = (shards: number, tables: [string, string[]][]): string => encoded({ kind: "admin", admin: { kind: "shard", name: "shop", shards, tables } });
  assert.equal(sharded(4, [["accounts", ["id"]], ["items", []]]), bytes("e8 07 12 19 04 73 68 6f 70 04 02 08 61 63 63 6f 75 6e 74 73 01 02 69 64 05 69 74 65 6d 73 00"));
  // A sharded database names no tables.
  assert.equal(sharded(8, []), bytes("e8 07 12 19 04 73 68 6f 70 08 00"));
  // A count of shards, or of a shard key's columns, is one the wire's 32 bits hold.
  for (const n of [-1, 1.5, 2 ** 32, NaN]) {
    assert.throws(() => created(n), RangeError, String(n));
    assert.throws(() => table(ORDERS, n, false), RangeError, String(n));
    assert.throws(() => sharded(n, []), RangeError, String(n));
  }
  assert.equal(created(2 ** 32 - 1), bytes("e8 07 12 18 04 73 68 6f 70 02 70 77 ff ff ff ff 0f 01"));
  assert.equal(sharded(2 ** 32 - 1, []), bytes("e8 07 12 19 04 73 68 6f 70 ff ff ff ff 0f 00"));
});

test("the requests of a transaction across shards", () => {
  // "Requests of version 11, byte by byte": the others a client sends.
  const shard = (request: ast.ShardRequest): string => encoded({ kind: "shard", shard: request });
  assert.equal(shard({ kind: "begin", at: null }), bytes("e8 07 17 06 00"));
  assert.equal(shard({ kind: "begin", at: 1_700_000_000_000_000n }), bytes("e8 07 17 06 01 80 80 f2 81 83 89 85 06"));
  assert.equal(shard({ kind: "seal" }), bytes("e8 07 17 07"));
  const ticket = (from: number): Uint8Array => Uint8Array.from({ length: 16 }, (_, i) => from + i);
  assert.equal(
    shard({ kind: "commit", parts: [[0, ticket(1)], [3, ticket(17)]] }),
    bytes("e8 07 17 08 02 00 10 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f 10 03 10 11 12 13 14 15 16 17 18 19 1a 1b 1c 1d 1e 1f 20"),
  );
  // A shard's number is one the wire's 32 bits hold.
  for (const n of [-1, 1.5, 2 ** 32]) assert.throws(() => shard({ kind: "commit", parts: [[n, ticket(0)]] }), RangeError, String(n));
  // "Requests of version 12, byte by byte": a shard begun with its first statement.
  const statement: ast.Request = { kind: "prepared", id: 7n, statement: null, params: [{ kind: "int", value: 1n }] };
  assert.equal(shard({ kind: "begin_with", at: null, statement }), bytes("e8 07 17 0d 00 01 13 07 00 01 03 02"));
  assert.equal(shard({ kind: "begin_with", at: 1_700_000_000_000_000n, statement }), bytes("e8 07 17 0d 01 80 80 f2 81 83 89 85 06 01 13 07 00 01 03 02"));
  assert.equal(shard({ kind: "begin_with", at: null, statement: null }), bytes("e8 07 17 0d 00 00"));
});

test("a sharded database and its tables as the client asks for them, and the shard key it refuses", async () => {
  const written: string[] = [];
  const frame = (...payload: number[]): Uint8Array => {
    const out = new Uint8Array(4 + payload.length);
    new DataView(out.buffer).setUint32(0, payload.length, true);
    out.set(payload, 4);
    return out;
  };
  const transport = {
    async call(request: Uint8Array): Promise<Uint8Array> {
      written.push(hex(request.subarray(4)));
      // The greeting answered Hello of version 11 from "", anything else Ok.
      return written.length === 1 ? frame(2, 11, 0, 0, 0, 0) : frame(1);
    },
    close(): void {},
  };
  const db = Client.lazy(config("", 0, "shop", "pw"), () => transport);
  await db.admin.createShardedDatabase("shop", "pw", 64);
  await db.admin.createShardedDatabaseIfNotExists("shop", "pw", 64);
  await db.createShardedTable(ORDERS, ["customer"]);
  await db.createShardedTable(ORDERS.spec, ["customer", "n"]);
  await db.createReferenceTable(ITEMS);
  await db.admin.shardDatabase("shop", 4, [["accounts", ["id"]], ["items", []]]);
  await db.admin.shardDatabase("shop", 4, new Map([["accounts", ["id"]], ["items", []]]));
  await db.admin.shardDatabase("shop", 8);
  // After the greeting, each with the minute the client gives a statement.
  const minute = "e0 d4 03";
  const shardedWhereItIs = "12 19 04 73 68 6f 70 04 02 08 61 63 63 6f 75 6e 74 73 01 02 69 64 05 69 74 65 6d 73 00";
  assert.deepEqual(written.slice(1), [
    bytes(`${minute} 12 18 04 73 68 6f 70 02 70 77 40 00`),
    bytes(`${minute} 12 18 04 73 68 6f 70 02 70 77 40 01`),
    bytes(`${minute} 17 02 ${ORDERS_DEF} 01 00`),
    bytes(`${minute} 17 02 ${ORDERS_DEF} 02 00`),
    bytes(`${minute} 17 02 ${ITEMS_DEF} 00 00`),
    bytes(`${minute} ${shardedWhereItIs}`),
    bytes(`${minute} ${shardedWhereItIs}`),
    bytes(`${minute} 12 19 04 73 68 6f 70 08 00`),
  ]);

  // A shard key is the first columns of the primary key, one at least.
  const refused: [string[], string][] = [
    [[], "[]"],
    [["n"], '["n"]'],
    [["n", "customer"], '["n", "customer"]'],
    [["customer", "m"], '["customer", "m"]'],
    [["customer", "n", "item"], '["customer", "n", "item"]'],
  ];
  for (const [key, shown] of refused) {
    await assert.rejects(db.createShardedTable(ORDERS, key), (e: unknown) => {
      assert.ok(e instanceof DbError, String(e));
      assert.equal(e.code, ErrorCode.InvalidRequest);
      assert.equal(e.message, `the shard key of table "orders" is the first columns of its primary key ["customer", "n"]: not ${shown}`);
      return true;
    });
  }
  // A list of names: a string would be spread into its letters.
  await assert.rejects(db.createShardedTable(new TableDef("t").column(new ColumnDef("c", Type.Int)).primaryKey(["c"]), "c" as never), TypeError);
  await assert.rejects(db.admin.shardDatabase("shop", 4, "accounts" as never), TypeError);
  await assert.rejects(db.admin.shardDatabase("shop", 4, [["accounts", "id"]] as never), TypeError);
  // None of them was sent.
  assert.equal(written.length, 9);
  db.close();
});

test("what a builder refuses before anything is sent", () => {
  for (const n of [-1, 1.5, 2 ** 32, NaN]) assert.throws(() => param(n), RangeError, String(n));
  assert.deepEqual(param(2 ** 32 - 1).node, { kind: "param", n: 2 ** 32 - 1 });
  const prepared = new Prepared(byKey());
  // A list of values: a string would be spread into its letters.
  assert.throws(() => new Batch().addPrepared(prepared, "abc" as never), TypeError);
  assert.throws(() => new Batch().addPrepared(prepared, 5 as never), TypeError);
  assert.throws(() => new Batch().addPrepared(prepared, [undefined as never]), TypeError);
  assert.throws(() => new Batch().addPrepared({ id: 1n, statement: byKey().spec } as never, [1]), TypeError);
  assert.throws(() => new Prepared(byKey().spec as never), TypeError);
  assert.throws(() => new Prepared(Query.table("t") as never), TypeError);
  assert.throws(() => new Prepared(Update.table("t") as never), TypeError);
  assert.throws(() => new Prepared(Delete.from("t") as never), TypeError);
  assert.throws(() => new Batch().add("t" as never), TypeError);
  assert.throws(() => new Batch().add(Query.table("t") as never), TypeError);
  assert.throws(() => new Batch().add(Update.table("t") as never), TypeError);
  assert.throws(() => new Batch().add(Delete.from("t") as never), TypeError);
  // What a statement affects is a count of rows.
  for (const rows of [-1, 1.5, -1n, 2n ** 64n, NaN]) assert.throws(() => new Batch().add(byKey()).expect(rows as never), RangeError, String(rows));
  assert.throws(() => new Batch().expect(1), TypeError);
  assert.equal(new Batch().add(byKey()).expect(2n ** 64n - 1n).items[0]!.expect, 2n ** 64n - 1n);
  // A moment's position is two counts.
  for (const [generation, offset] of [
    [-1, 0],
    [0, -1n],
    [1.5, 0],
    [0, 2n ** 64n],
  ] as const) {
    assert.throws(() => Moment.position(generation, offset), RangeError);
  }
  assert.throws(() => Moment.time("2026-01-01" as never), TypeError);
  assert.deepEqual(Moment.time(new Date(0)), { kind: "time", micros: 0n });
  assert.ok(Object.isFrozen(Moment.End));
});

test("in a browser, a Unix domain socket and a certificate file are refused as the platform's limit", async () => {
  const base = config("localhost", 5454, "shop", "pw");
  const refused = async (attempt: () => Promise<unknown>, pattern: RegExp): Promise<void> => {
    await assert.rejects(attempt, (e: unknown) => e instanceof DbError && e.code === ErrorCode.Connection && pattern.test(e.message));
  };
  await refused(() => browser.dial({ ...base, socket: "/run/database/database.sock" }), /a browser has no Unix domain sockets \(socket\)/);
  await refused(() => browser.dial({ ...base, tls: { cert: "server.pem" } }), /a browser cannot read a certificate file \(tls_cert\)/);
  assert.throws(
    () => browser.tlsContext({ cert: "server.pem" }),
    (e: unknown) => e instanceof DbError && /tls_cert/.test(e.message),
  );
  await refused(() => browser.dial(base), /a browser has no sockets/);
});

test("over a Transport, a database in the process, each request brings its prepared statement", async () => {
  // The other side keeps nothing (see the server's local sessions): a
  // statement held back would be answered NotPrepared and sent again.
  const written: Uint8Array[] = [];
  const frame = (...bytes: number[]): Uint8Array => {
    const out = new Uint8Array(4 + bytes.length);
    new DataView(out.buffer).setUint32(0, bytes.length, true);
    out.set(bytes, 4);
    return out;
  };
  const transport = {
    async call(request: Uint8Array): Promise<Uint8Array> {
      written.push(request.subarray(4));
      // The greeting answered Hello of version 11 from "", the ping Ok, anything else an empty result.
      return written.length === 1 ? frame(2, 11, 0, 0, 0, 0) : written.length === 2 ? frame(1) : frame(3, 0, 0, 0, 0, 0);
    },
    close(): void {},
  };
  const db = await Client.connect(config("", 0, "shop", "pw"), () => transport);
  await assert.rejects(() => db.query(Query.table("t") as never), TypeError);
  await assert.rejects(() => db.update(Update.table("t") as never), TypeError);
  await assert.rejects(() => db.delete(Delete.from("t") as never), TypeError);
  const prepared = new Prepared(byKey());
  await db.execute(prepared, [5]);
  await db.execute(prepared, [5]);
  await db.batch(new Batch().addPrepared(prepared, [5]));
  const whole = hex(encodeRequest(run(prepared, [5]), 60_000n));
  // The greeting, the ping of `connect`, then the three.
  assert.deepEqual(written.slice(2, 4).map(hex), [whole, whole]);
  assert.equal(hex(written[4]!), hex(encodeRequest({ kind: "batch", items: [{ statement: run(prepared, [5]), expect: null }] }, 60_000n)));
  db.close();
});

test("a prepared statement a shard is begun with is one a connection keeps, and goes by its number once kept", async () => {
  const { forEachPrepared, withoutKept } = await import("../src/conn.js");
  const statement: ast.Request = { kind: "ping" };
  const begun: ast.Request = { kind: "shard", shard: { kind: "begin_with", at: null, statement: { kind: "prepared", id: 7n, statement, params: [] } } };
  const found: [bigint, boolean][] = [];
  forEachPrepared(begun, (id, s) => found.push([id, s !== null]));
  assert.deepEqual(found, [[7n, true]]);
  const short = withoutKept(begun, new Set([7n]));
  assert.deepEqual(short, { kind: "shard", shard: { kind: "begin_with", at: null, statement: { kind: "prepared", id: 7n, statement: null, params: [] } } });
  // Begun alone, it holds none.
  const alone: ast.Request = { kind: "shard", shard: { kind: "begin_with", at: null, statement: null } };
  forEachPrepared(alone, () => assert.fail("no statement"));
  assert.equal(withoutKept(alone, new Set([7n])), alone);
});
