// A sharded database as this client sees it, without a server: the hash
// of a shard key against the vectors of docs/PROTOCOL.md ("The shard
// map"), the map read from its text, where each statement is sent by it,
// and a client over a transport that answers as a sharded database and
// its shards, which sends a statement for one shard to that shard and,
// when the shard says the map is old, reads it again and sends the
// statement to the database.

import assert from "node:assert/strict";
import { test } from "node:test";

import { Reader, Writer, putTable } from "../src/codec.js";
import { Batch, Bound, Client, ColumnDef, DbError, Delete, ErrorCode, Expr, IndexDef, Insert, KeyRange, Prepared, Query, TableDef, Type, Update, all, col, config, count, float, param, scalar, toWire, val, type ast, type Connector, type Transaction, type Value, type WireValue } from "../src/index.js";
import { type Route, ShardMap, hash, one, shardOf, together } from "../src/shards.js";
import { load, unhex } from "./describe.js";

/** A shard key's values, or a prepared statement's, as the wire holds them. */
const key = (...values: Value[]): WireValue[] => values.map(toWire);

test("the hash of a shard key is the one docs/PROTOCOL.md gives", () => {
  assert.equal(hash(key(1)), 0xff5386ce);
  assert.equal(hash(key(2)), 0x6258b25d);
  assert.equal(hash(key("ann")), 0xa23f0cc3);
  assert.equal(hash(key(1, "ann")), 0x1bbe63a2);
  assert.equal(hash([]), 0xab3e7c0b);
  // Of four shards of two bits, Int(1) is in shard 2 and Int(2) in shard 1.
  assert.equal(shardOf([2, 2, 2, 2], hash(key(1))), 2);
  assert.equal(shardOf([2, 2, 2, 2], hash(key(2))), 1);
  assert.equal(shardOf([0], 0xdeadbeef), 0, "a database of one shard holds every key");
});

/** The tables of docs/PROTOCOL.md's example: `orders`, split by its first column, and the reference table `items`. */
const ORDERS = new TableDef("orders")
  .column(new ColumnDef("customer", Type.Int))
  .column(new ColumnDef("n", Type.Int))
  .column(new ColumnDef("item", Type.Int))
  .primaryKey(["customer", "n"])
  .index(new IndexDef("orders_by_item").on(["customer", "item"]))
  .index(new IndexDef("orders_item").on(["item"]));
const ITEMS = new TableDef("items").column(new ColumnDef("id", Type.Int)).column(new ColumnDef("price", Type.Int)).primaryKey(["id"]);
const MAP = "map 3\nshards 2,2,2,2\ntable 1 6f7264657273\ntable 0 6974656d73\n";

test("the shard map is read as docs/PROTOCOL.md writes it", () => {
  const map = ShardMap.parse(MAP, [ORDERS.spec, ITEMS.spec]);
  assert.equal(map.version, 3n);
  assert.deepEqual(map.bits, [2, 2, 2, 2]);
  const int = { kind: "int" };
  assert.deepEqual(map.tables.get("orders"), { key: [["customer", int]], leading: ["orders_by_item"], columns: [["customer", int], ["n", int], ["item", int]] });
  assert.deepEqual(map.tables.get("items"), { key: [], leading: [], columns: [["id", int], ["price", int]] });
  // A line of a later version is passed over, and so is a table the
  // definitions do not hold. A name is its bytes in hexadecimal, of
  // either case, and may be any text.
  const named = new TableDef("größe").column(new ColumnDef("k", Type.Text)).primaryKey(["k"]);
  const later = ShardMap.parse(`map 4\nlater 1 2 3\nshards 1,1\ntable 1 676f6e65\ntable 1 ${Buffer.from("größe").toString("hex").toUpperCase()}\r\n`, [named.spec]);
  assert.deepEqual([later.version, later.bits, [...later.tables.keys()]], [4n, [1, 1], ["größe"]]);
  assert.deepEqual(later.tables.get("größe")!.key, [["k", { kind: "text" }]]);
  for (const bad of ["map 1\n", "shards 1,x\n", "shards 256\n", "shards\n", "shards 1\ntable 1 6f7\n", "shards 1\ntable 1 zz\n", "shards 1\ntable x 6f\n", "shards 1\ntable 1 ff\n", "map 1\n\nshards 1\n"]) {
    assert.throws(() => ShardMap.parse(bad, []), /the shard map is not one this client can read/, JSON.stringify(bad));
  }
  assert.deepEqual(ShardMap.parse("map 1\nshards 0\nlater 5\n", []).bits, [0]);
});

const shards = (...numbers: number[]): Route => ({ kind: "shards", shards: new Set(numbers) });

test("a statement for one shard is sent to it, one for none or several to the database", () => {
  const map = ShardMap.parse(MAP, [ORDERS.spec, ITEMS.spec]);
  const route = (request: ast.Request): Route => map.route(request);
  const query = (q: Query): ast.Request => ({ kind: "query", query: q.spec });
  // By the key, by a primary-key range that fixes the shard key, and by
  // an index that begins with it.
  assert.deepEqual(route(query(Query.table("orders").key([1, 7]))), shards(2));
  assert.deepEqual(route(query(Query.table("orders").range(KeyRange.eq([1])))), shards(2));
  assert.deepEqual(route(query(Query.table("orders").index("orders_by_item", KeyRange.eq([2, 3])))), shards(1));
  assert.deepEqual(route({ kind: "update", update: Update.table("orders").key([2, 1]).set("item", 4).spec }), shards(1));
  assert.deepEqual(route({ kind: "delete", delete: Delete.from("orders").key([2, 1]).spec }), shards(1));
  // An insert whose rows are all in one shard, and one whose are in two.
  assert.deepEqual(route({ kind: "insert", insert: Insert.into("orders").columns(["customer", "n", "item"]).values([1, 1, 5]).values([1, 2, 6]).spec }), shards(2));
  const both = route({ kind: "insert", insert: Insert.into("orders").columns(["customer", "n", "item"]).values([1, 1, 5]).values([2, 1, 6]).spec });
  assert.deepEqual(both, shards(1, 2));
  assert.equal(one(both), null);
  // With the key as a parameter.
  const byKey = new Prepared(Query.table("orders").key([param(0), param(1)]));
  assert.deepEqual(route({ kind: "prepared", id: byKey.id, statement: byKey.statement, params: key(2, 1) }), shards(1));
  // Nothing that fixes the shard key: the database.
  for (const [at, every] of [
    Query.table("orders").planned(),
    Query.table("orders").planned().filter(col("customer").gt(1)),
    Query.table("orders").index("orders_item", KeyRange.eq([3])),
    Query.table("orders").range(KeyRange.of(Bound.included([1]), Bound.included([3]))),
    Query.table("orders").key([col("n"), col("n")]),
    Query.table("unknown").key([1]),
  ].entries()) {
    assert.deepEqual(route(query(every)), { kind: "every" }, String(at));
  }
  // A key given as a value of another type than its column's: the
  // server may store it as the same value, but it hashes otherwise.
  assert.deepEqual(route(query(Query.table("orders").key([float(1), 1]))), { kind: "every" });
  assert.deepEqual(route(query(Query.table("orders").key(["1", 1]))), { kind: "every" });
  assert.deepEqual(route(query(Query.table("orders").key([true, 1]))), { kind: "every" });
  assert.deepEqual(route({ kind: "insert", insert: Insert.into("orders").set("customer", "1").set("n", 1).spec }), { kind: "every" });
  assert.deepEqual(route({ kind: "prepared", id: byKey.id, statement: byKey.statement, params: key(float(2), 1) }), { kind: "every" });
  // A reference table is read on any shard and written on every one.
  assert.deepEqual(route(query(Query.table("items").key([3]))), { kind: "any" });
  assert.deepEqual(route(query(Query.row().select("one", 1))), { kind: "any" });
  assert.deepEqual(route({ kind: "update", update: Update.table("items").key([3]).set("price", 4).spec }), { kind: "every" });
  // A query inside the statement holds it to the shard it reads.
  const item = (customer: number) => scalar(Query.table("orders").key([customer, 1]).columns(["item"]));
  assert.deepEqual(route({ kind: "update", update: Update.table("orders").key([1, 1]).set("item", item(1)).spec }), shards(2));
  assert.deepEqual(route({ kind: "update", update: Update.table("orders").key([1, 1]).set("item", item(2)).spec }), shards(1, 2));
  assert.deepEqual(route({ kind: "update", update: Update.table("orders").key([1, 1]).set("item", scalar(Query.table("items").key([3]).columns(["price"]))).spec }), shards(2));
  // A batch goes where its statements do.
  const batch = (b: Batch): ast.Request => ({ kind: "batch", items: [...b.items] });
  assert.deepEqual(route(batch(new Batch().add(Query.table("items").key([3])).add(Update.table("orders").key([1, 1]).set("item", 4)).add(Delete.from("orders").key([1, 2])))), shards(2));
  assert.deepEqual(route(batch(new Batch().add(Delete.from("orders").key([1, 2])).add(Delete.from("orders").key([2, 2])))), shards(1, 2));
  assert.deepEqual(route(batch(new Batch().add(Delete.from("orders").key([1, 2])).add(Query.table("orders").planned()))), { kind: "every" });
  // Everything else is the database's.
  assert.deepEqual(route({ kind: "explain", statement: query(Query.table("orders").key([1, 1])) }), { kind: "every" });
  assert.deepEqual(route({ kind: "commit" }), { kind: "every" });
  assert.deepEqual(together(shards(1), { kind: "any" }), shards(1));
});

test("a query that names no way in, whose filter gives the shard key one value, is for that key's shard", () => {
  const map = ShardMap.parse(MAP, [ORDERS.spec, ITEMS.spec]);
  const route = (request: ast.Request): Route => map.route(request);
  const query = (q: Query): ast.Request => ({ kind: "query", query: q.spec });
  const on = (customer: number): Route => shards(map.shardOf(key(customer))!);
  const seven = (): Expr => col("customer").eq(7);
  const own = (column: string): Expr => new Expr({ kind: "column", table: "o", name: column });
  for (const [at, one] of [
    Query.table("orders").planned().filter(seven()),
    Query.table("orders").planned().filter(val(7).eq(col("customer"))),
    Query.table("orders").planned().filter(col("customer").isNotDistinctFrom(7)),
    Query.table("orders").planned().filter(col("item").gt(3).and(seven()).and(col("n").isNull())),
    Query.table("orders").planned().filter(col("n").ne(1).and(all([col("item").le(null), seven()]))),
    Query.table("orders").alias("o").planned().filter(own("customer").eq(7)),
    Query.table("orders").planned().filter(seven()).select("n", count()),
  ].entries()) {
    assert.deepEqual(route(query(one)), on(7), String(at));
  }
  assert.deepEqual(route({ kind: "update", update: Update.table("orders").planned().filter(seven()).set("item", 4).spec }), on(7));
  assert.deepEqual(route({ kind: "delete", delete: Delete.from("orders").planned().filter(seven()).spec }), on(7));
  const byFilter = new Prepared(Query.table("orders").planned().filter(col("customer").eq(param(0))));
  assert.deepEqual(route({ kind: "prepared", id: byFilter.id, statement: byFilter.statement, params: key(7) }), on(7));
  // Not one value, a filter that may fail on a row another shard has, a
  // way in asked for, a join, or another query's column: every shard.
  for (const [at, every] of [
    Query.table("orders").planned().filter(col("customer").inList([7, 8])),
    Query.table("orders").planned().filter(seven().or(col("customer").eq(8))),
    Query.table("orders").planned().filter(col("customer").ge(7)),
    Query.table("orders").planned().filter(col("customer").eq(col("n"))),
    Query.table("orders").planned().filter(col("customer").eq("7")),
    Query.table("orders").planned().filter(col("customer").eq(null)),
    Query.table("orders").planned().filter(seven().and(col("item").div(col("n")).eq(1))),
    Query.table("orders").planned().filter(seven().and(col("item").eq("x"))),
    Query.table("orders").planned().filter(seven().and(col("price").eq(1))),
    Query.table("orders").planned().filter(seven().and(seven().not())),
    Query.table("orders").planned().filter(new Expr({ kind: "column", table: "x", name: "customer" }).eq(7)),
    Query.table("orders").whole().filter(seven()),
    Query.table("orders").planned().filter(seven()).join(Query.table("items").key([col("item")])),
  ].entries()) {
    assert.deepEqual(route(query(every)), { kind: "every" }, String(at));
  }
  // A query inside a statement, by its filter, as by its key.
  let other = 8;
  while (map.shardOf(key(other)) === map.shardOf(key(7))) other++;
  const theirs = scalar(Query.table("orders").planned().filter(col("customer").eq(other)).select("n", count()));
  assert.deepEqual(route(query(Query.table("items").key([3]).select("x", theirs))), on(other));
  assert.deepEqual(route({ kind: "update", update: Update.table("orders").key([7, 1]).set("item", theirs).spec }), together(on(7), on(other)));
});

const vectors = new Map(load().vectors.map((v) => [v.name, v]));

/** A frame of the given payload: its length first. */
function framed(payload: Uint8Array): Uint8Array {
  const frame = new Uint8Array(4 + payload.length);
  new DataView(frame.buffer).setUint32(0, payload.length, true);
  frame.set(payload, 4);
  return frame;
}

function written(put: (w: Writer) => void): Uint8Array {
  const w = new Writer();
  put(w);
  return framed(w.bytes());
}

const answer = (name: string): Uint8Array => framed(unhex(vectors.get(name)!.hex));

/** What the requests are called in what the fake servers note down, by their tags. */
const ASKED: Record<number, string> = { 2: "ping", 3: "begin", 4: "commit", 5: "rollback", 6: "savepoint", 7: "rollback_to", 8: "release", 9: "query", 10: "insert", 11: "update", 12: "delete", 14: "describe", 17: "now", 19: "prepared", 20: "begin_with", 21: "batch" };
/** And the requests of a sharded database, by the tag after `Shard`'s. */
const SHARD_ASKED: Record<number, string> = { 1: "shard map", 6: "shard begin", 7: "shard seal", 8: "shard commit", 13: "shard begin_with" };

/** The time a shard's fake begins a transaction at, when it is given none. */
const BEGUN_AT = 1_700_000_000_000_000n;

/** The ticket a shard's fake seals its part of a transaction with: 16 bytes, each its number. */
const ticket = (shard: number): Uint8Array => new Uint8Array(16).fill(shard);

/** What the fake servers answer otherwise than they would: each, while it is set, to the request it names (as `ASKED` and `SHARD_ASKED` name them). */
type Answers = Map<string, string>;

/**
 * Connections to a database, `shop`, and to its shards, each `shop--<n>`:
 * each request after the greeting is noted in `log` as `<database>
 * <request>`, with what a transaction's requests carry: `shard begin at
 * <time>`, `shard commit <shard>:<ticket's first byte>,...`, the kind of a
 * `begin` and a savepoint's name. The greeting of `shop` says it is
 * sharded where `sharded` says so, the map is `MAP`, a shard named in
 * `refusing` answers a statement with `WrongShard`, and a request named
 * in `errors` as `<database> <request>` is answered with the error the
 * golden vector `response.error.<value>` holds, or, for `closed`, has its
 * connection lost, that once.
 */
function servers(log: string[], sharded: boolean, refusing: Set<string>, errors: Answers = new Map()): Connector {
  return () => {
    let database = "";
    return {
      call: async (frame: Uint8Array): Promise<Uint8Array> => {
        const r = new Reader(frame.subarray(4));
        r.varint();
        const tag = r.u8();
        if (tag === 1) {
          r.u32();
          database = r.text();
          return written((w) => {
            w.u8(2);
            w.u32(11);
            w.text(sharded && database === "shop" ? "database 0.2 (sharded)" : "database 0.2");
          });
        }
        const asked = tag === 23 ? SHARD_ASKED[r.u8()]! : ASKED[tag]!;
        let noted = `${database} ${asked}`;
        if ((asked === "shard begin" || asked === "shard begin_with") && r.flag()) noted += ` at ${r.zigzag()}`;
        if (asked === "shard commit") noted += ` ${r.list(() => `${r.varint()}:${r.blob()[0]}`).join(",")}`;
        if (asked === "begin" || asked === "begin_with") noted += ` ${["read", "exclusive", "optimistic"][r.u8()]}`;
        if (asked === "begin_with") r.varint();
        // Begun with a statement: the statement, as it would be alone.
        const within = asked === "begin_with" || (asked === "shard begin_with" && r.flag()) ? ASKED[r.u8()]! : null;
        if (within !== null) noted += ` ${within}`;
        if (asked === "savepoint" || asked === "rollback_to" || asked === "release") noted += ` ${r.text()}`;
        log.push(noted);
        const error = errors.get(`${database} ${asked}`) ?? (within === null ? undefined : errors.get(`${database} ${within}`));
        // The connection lost, as when the server lets the database go: once.
        if (error === "closed") {
          errors.delete(`${database} ${asked}`);
          throw new Error("the connection closed");
        }
        if (error !== undefined) return answer(`response.error.${error}`);
        if (asked === "shard map") return written((w) => (w.u8(8), w.text(MAP)));
        if (asked === "shard begin") return written((w) => (w.u8(6), w.zigzag(BEGUN_AT)));
        if (refusing.has(database) && within !== null) return answer("response.error.WrongShard");
        if (asked === "shard begin_with") {
          const begun = [written((w) => (w.u8(6), w.zigzag(BEGUN_AT))), written((w) => (w.u8(9), w.blob(ticket(Number(database.split("--")[1]!)))))];
          return Buffer.concat(within === null ? begun : [...begun, answer("response.rows.empty")]);
        }
        if (asked === "shard seal") return written((w) => (w.u8(9), w.blob(ticket(Number(database.split("--")[1]!)))));
        if (tag === 14) return written((w) => (w.u8(4), w.list([ORDERS.spec, ITEMS.spec], putTable)));
        if (asked !== "query" && asked !== "insert" && asked !== "update" && asked !== "delete" && asked !== "prepared" && asked !== "batch" && asked !== "begin_with") return answer("response.ok");
        if (refusing.has(database)) return answer("response.error.WrongShard");
        // A batch is answered for each of its statements.
        const answers = tag === 21 ? r.count() : 1;
        return Buffer.concat(Array.from({ length: answers }, () => answer("response.rows.empty")));
      },
      close: () => {},
    };
  };
}

test("a client sends a statement for one shard to that shard, and on WrongShard reads the map again and sends it to the database", async () => {
  const log: string[] = [];
  const refusing = new Set<string>();
  const db = await Client.connect(config("", 0, "shop", "pw"), servers(log, true, refusing));
  try {
    await db.get("orders", [1, 1]);
    // The map and the tables, read once, of the database itself; the
    // query, of customer 1's shard.
    assert.deepEqual(log.splice(0), ["shop ping", "shop shard map", "shop describe", "shop--2 query"]);
    await db.insert(Insert.into("orders").set("customer", 2).set("n", 1).set("item", 3));
    await db.execute(new Prepared(Delete.from("orders").key([param(0), 1])), [2]);
    await db.batch(new Batch().add(Update.table("orders").key([1, 1]).set("item", 4)).add(Query.table("items").key([3])));
    await db.query(Query.table("orders").planned());
    await db.update(Update.table("items").key([3]).set("price", 1));
    await db.insert(Insert.into("orders").set("customer", "1").set("n", 1));
    assert.deepEqual(log.splice(0), ["shop--1 insert", "shop--1 prepared", "shop--2 batch", "shop query", "shop update", "shop insert"]);
    // What any shard can answer goes to each in turn.
    for (let i = 0; i < 4; i++) await db.get("items", [3]);
    assert.deepEqual(log.splice(0).sort(), ["shop--0 query", "shop--1 query", "shop--2 query", "shop--3 query"]);

    // The shard says the map is old: it is read again, and the
    // statement, which the shard did not run, goes to the database once.
    refusing.add("shop--1");
    await db.update(Update.table("orders").key([2, 1]).set("item", 4));
    assert.deepEqual(log.splice(0), ["shop--1 update", "shop shard map", "shop describe", "shop update"]);
    await db.batch(new Batch().add(Delete.from("orders").key([2, 1])));
    assert.deepEqual(log.splice(0), ["shop--1 batch", "shop shard map", "shop describe", "shop batch"]);
  } finally {
    db.close();
  }
});

test("a client of a database that is not sharded asks for no map, and sends everything to the database", async () => {
  const log: string[] = [];
  const db = await Client.connect(config("", 0, "shop", "pw"), servers(log, false, new Set()));
  try {
    await db.get("orders", [1, 1]);
    await db.batch(new Batch().add(Delete.from("orders").key([2, 1])));
    assert.deepEqual(log, ["shop ping", "shop query", "shop batch"]);
  } finally {
    db.close();
  }
});

test("a transaction of a sharded database begins on each shard it comes to, and commits on one there and on several through the database", async () => {
  const log: string[] = [];
  const errors: Answers = new Map();
  const db = await Client.connect(config("", 0, "shop", "pw"), servers(log, true, new Set(), errors));
  try {
    // Begun, it has been sent nowhere.
    let tx = await db.beginOptimistic();
    assert.deepEqual(log.splice(0), ["shop ping"]);
    // Its first statement begins it on its shard, in the same round trip,
    // with no time: the one that shard answers is the transaction's
    // clock. Each further shard is begun at that time, and given the
    // savepoints that stand, oldest first, before anything else: then
    // it is begun on its own.
    await tx.get("orders", [1, 1]);
    await tx.savepoint("a");
    await tx.savepoint("b");
    await tx.release("b");
    await tx.savepoint("c");
    await tx.update(Update.table("orders").key([2, 1]).set("item", 4));
    // What any shard answers goes to one it is on already.
    await tx.get("items", [3]);
    await tx.rollbackTo("a");
    await tx.insert(Insert.into("orders").set("customer", 1).set("n", 2).set("item", 5));
    assert.equal(tx.spansShards, true);
    // Each seals its part, and the database commits the parts by their tickets.
    await tx.commit();
    assert.deepEqual(log.splice(0), [
      "shop shard map",
      "shop describe",
      "shop--2 shard begin_with query",
      "shop--2 savepoint a",
      "shop--2 savepoint b",
      "shop--2 release b",
      "shop--2 savepoint c",
      `shop--1 shard begin_with at ${BEGUN_AT}`,
      "shop--1 savepoint a",
      "shop--1 savepoint c",
      "shop--1 update",
      "shop--2 query",
      "shop--2 rollback_to a",
      "shop--1 rollback_to a",
      "shop--2 insert",
      "shop--2 shard seal",
      "shop--1 shard seal",
      "shop shard commit 2:2,1:1",
    ]);
    // On one shard it is that shard's transaction, and commits there.
    await db.transaction((tx) => tx.get("orders", [1, 1]));
    assert.deepEqual(log.splice(0), ["shop--2 shard begin_with query", "shop--2 commit"]);
    // A transaction that sent nothing has nothing to end.
    await (await db.beginOptimistic()).commit();
    assert.deepEqual(log.splice(0), []);
    // Rolled back, on each shard; a later shard is begun with its first
    // statement at the first shard's time.
    tx = await db.beginOptimistic();
    await tx.get("orders", [1, 1]);
    await tx.get("orders", [2, 1]);
    await tx.rollback();
    assert.deepEqual(log.splice(0), ["shop--2 shard begin_with query", `shop--1 shard begin_with at ${BEGUN_AT} query`, "shop--2 rollback", "shop--1 rollback"]);
    await assert.rejects(tx.get("orders", [1, 1]), (e: unknown) => e instanceof DbError && e.code === ErrorCode.TransactionAborted);
    // A reading transaction is begun with `Begin` on each shard, and
    // committed on each.
    await db.read(async (tx) => {
      await tx.get("orders", [1, 1]);
      await tx.get("orders", [2, 1]);
    });
    assert.deepEqual(log.splice(0), ["shop--2 begin read", "shop--2 query", "shop--1 begin read", "shop--1 query", "shop--2 rollback", "shop--1 rollback"]);
    tx = await db.beginRead();
    await tx.get("orders", [1, 1]);
    await tx.get("orders", [2, 1]);
    await tx.commit();
    assert.deepEqual(log.splice(0), ["shop--2 begin read", "shop--2 query", "shop--1 begin read", "shop--1 query", "shop--2 commit", "shop--1 commit"]);

    // The database's answer to the commit is the transaction's.
    errors.set("shop shard commit", "Conflict");
    tx = await db.beginOptimistic();
    await tx.get("orders", [1, 1]);
    await tx.get("orders", [2, 1]);
    await assert.rejects(tx.commit(), (e: unknown) => e instanceof DbError && e.code === ErrorCode.Conflict);
    assert.equal(tx.conflicted, true);
    errors.clear();
    assert.deepEqual(log.splice(2), ["shop--2 shard seal", "shop--1 shard seal", "shop shard commit 2:2,1:1"]);
    log.length = 0;
    // A shard that cannot seal its part: the seals and the commit go at
    // once, the one that could not seal is rolled back, and the seal's
    // error is the transaction's, whatever the database answered.
    const map = ShardMap.parse(MAP, [ORDERS.spec, ITEMS.spec]);
    let third = 3;
    while (map.shardOf(key(third)) === 1 || map.shardOf(key(third)) === 2) third++;
    errors.set("shop--1 shard seal", "TransactionAborted");
    tx = await db.beginOptimistic();
    await tx.get("orders", [1, 1]);
    await tx.get("orders", [2, 1]);
    await tx.get("orders", [third, 1]);
    await assert.rejects(tx.commit(), (e: unknown) => e instanceof DbError && e.code === ErrorCode.TransactionAborted);
    errors.clear();
    const third_ = map.shardOf(key(third));
    assert.deepEqual(log.splice(3), ["shop--2 shard seal", "shop--1 shard seal", `shop--${third_} shard seal`, `shop shard commit 2:2,1:1,${third_}:${third_}`, "shop--1 rollback"]);
    log.length = 0;
  } finally {
    db.close();
  }
});

test("a transaction of a sharded database refuses what it cannot run on its shards, and after a failed statement only ends", async () => {
  const log: string[] = [];
  const refusing = new Set<string>();
  const errors: Answers = new Map();
  const db = await Client.connect(config("", 0, "shop", "pw"), servers(log, true, refusing, errors));
  const code = (expected: ErrorCode) => (e: unknown) => e instanceof DbError && e.code === expected;
  try {
    // The only writer of one shard is not the only writer of two: the
    // second is refused before it is sent anything, and the transaction
    // can then only end, with nothing of it taking effect.
    let tx = await db.begin();
    await tx.get("orders", [1, 1]);
    await assert.rejects(tx.get("orders", [2, 1]), (e: unknown) => code(ErrorCode.SeveralShards)(e) && /one shard/.test((e as Error).message));
    assert.equal(tx.cameToSeveralShards, true);
    await assert.rejects(tx.get("orders", [1, 1]), code(ErrorCode.TransactionAborted));
    await assert.rejects(tx.commit(), code(ErrorCode.TransactionAborted));
    assert.deepEqual(log.splice(0), ["shop ping", "shop shard map", "shop describe", "shop--2 begin_with exclusive query", "shop--2 rollback"]);

    // A statement that names no one shard is refused before any shard
    // hears of it, and the transaction can then only be rolled back, or
    // back to a savepoint made before.
    tx = await db.beginOptimistic();
    await tx.get("orders", [1, 1]);
    await tx.savepoint("s");
    await assert.rejects(tx.query(Query.table("orders").planned()), (e: unknown) => code(ErrorCode.InvalidRequest)(e) && /names the shard key/.test((e as Error).message));
    await assert.rejects(tx.get("orders", [1, 1]), code(ErrorCode.TransactionAborted));
    await assert.rejects(tx.savepoint("t"), code(ErrorCode.TransactionAborted));
    await tx.rollbackTo("s");
    await tx.get("orders", [2, 1]);
    await assert.rejects(tx.createTable(new TableDef("t").column(new ColumnDef("id", Type.Int)).primaryKey(["id"])), (e: unknown) => code(ErrorCode.InvalidRequest)(e) && /outside a transaction/.test((e as Error).message));
    await assert.rejects(tx.commit(), code(ErrorCode.TransactionAborted));
    assert.deepEqual(log.splice(0), [
      "shop--2 shard begin_with query",
      "shop--2 savepoint s",
      "shop--2 rollback_to s",
      `shop--1 shard begin_with at ${BEGUN_AT}`,
      "shop--1 savepoint s",
      "shop--1 query",
      "shop--2 rollback",
      "shop--1 rollback",
    ]);
    // A statement a shard refuses does the same; in a transaction that
    // only reads, it leaves it reading.
    errors.set("shop--2 update", "UniqueViolation");
    tx = await db.beginOptimistic();
    await assert.rejects(tx.update(Update.table("orders").key([1, 1]).set("item", 1)), code(ErrorCode.UniqueViolation));
    await assert.rejects(tx.commit(), code(ErrorCode.TransactionAborted));
    tx = await db.beginRead();
    await assert.rejects(tx.update(Update.table("orders").key([1, 1]).set("item", 1)), code(ErrorCode.UniqueViolation));
    await tx.get("orders", [1, 1]);
    await tx.commit();
    errors.clear();
    assert.deepEqual(log.splice(0), ["shop--2 shard begin_with update", "shop--2 rollback", "shop--2 begin read", "shop--2 update", "shop--2 query", "shop--2 commit"]);

    // A shard whose connection kept in the pool was closed by its server
    // (it was let go there, as a move does): the transaction is begun
    // there again on a new connection, and goes on.
    tx = await db.beginOptimistic();
    await tx.get("orders", [2, 1]);
    await tx.rollback();
    log.length = 0;
    errors.set("shop--1 shard begin_with", "closed");
    tx = await db.beginOptimistic();
    await tx.get("orders", [2, 1]);
    await tx.commit();
    assert.deepEqual(log.splice(0), ["shop--1 shard begin_with query", "shop--1 shard begin_with query", "shop--1 commit"]);
    // So does one begun on its own, where a savepoint stands.
    tx = await db.beginOptimistic();
    await tx.savepoint("s");
    await tx.get("orders", [2, 1]);
    await tx.rollback();
    log.length = 0;
    errors.set("shop--1 shard begin_with", "closed");
    tx = await db.beginOptimistic();
    await tx.savepoint("s");
    await tx.get("orders", [2, 1]);
    await tx.commit();
    assert.deepEqual(log.splice(0), ["shop--1 shard begin_with", "shop--1 shard begin_with", "shop--1 savepoint s", "shop--1 query", "shop--1 commit"]);

    // A shard that says the map is old: the map is read again, and the
    // transaction conflicts, to be run again by the map as it is now.
    refusing.add("shop--1");
    tx = await db.beginOptimistic();
    await tx.get("orders", [1, 1]);
    await assert.rejects(tx.get("orders", [2, 1]), code(ErrorCode.Conflict));
    assert.equal(tx.conflicted, true);
    await tx.rollback();
    refusing.clear();
    assert.deepEqual(log.splice(0), ["shop--2 shard begin_with query", `shop--1 shard begin_with at ${BEGUN_AT} query`, "shop shard map", "shop describe", "shop--2 rollback", "shop--1 rollback"]);
  } finally {
    db.close();
  }
});

test("`transaction` runs a transaction across shards again while it conflicts, up to 24 runs, and one refused a second shard as the only writer beside the others", async () => {
  const log: string[] = [];
  const errors: Answers = new Map([["shop shard commit", "Conflict"]]);
  const db = await Client.connect(config("", 0, "shop", "pw"), servers(log, true, new Set(), errors));
  const across = async (tx: Transaction): Promise<void> => {
    await tx.get("orders", [1, 1]);
    await tx.get("orders", [2, 1]);
  };
  try {
    // Every run conflicts at its commit. One that came to two shards is
    // never run as the only writer: 24 runs, each beside the others.
    let runs = 0;
    await assert.rejects(
      db.transaction((tx) => (runs++, across(tx))),
      (e: unknown) => e instanceof DbError && e.code === ErrorCode.Conflict,
    );
    assert.equal(runs, 24);
    assert.equal(log.filter((line) => line.includes(" exclusive")).length, 0);
    assert.equal(log.filter((line) => line === "shop shard commit 2:2,1:1").length, 24);
    log.length = 0;
    // One that conflicts and stays on one shard goes on to the write lock.
    errors.set("shop--2 commit", "Conflict");
    runs = 0;
    await db.transaction((tx) => {
      if (++runs === 3) errors.delete("shop--2 commit");
      return tx.get("orders", [1, 1]);
    });
    assert.deepEqual([runs, log.filter((line) => line.includes(" exclusive"))], [3, ["shop--2 begin_with exclusive query"]]);
    errors.delete("shop--2 commit");
    log.length = 0;
    // Begun as the only writer, it is refused the second shard and run
    // beside the others: then committed once the commits stop conflicting.
    const writer = await Client.connect({ ...config("", 0, "shop", "pw"), optimisticRuns: 0 }, servers(log, true, new Set(), errors));
    try {
      runs = 0;
      await writer.transaction(async (tx) => {
        if (++runs === 3) errors.clear();
        await across(tx);
      });
      assert.equal(runs, 3);
      assert.deepEqual(log.filter((line) => /begin|commit|rollback|seal/.test(line)).slice(-12), [
        "shop--2 begin_with exclusive query",
        "shop--2 rollback",
        "shop--2 shard begin_with query",
        `shop--1 shard begin_with at ${BEGUN_AT} query`,
        "shop--2 shard seal",
        "shop--1 shard seal",
        "shop shard commit 2:2,1:1",
        "shop--2 shard begin_with query",
        `shop--1 shard begin_with at ${BEGUN_AT} query`,
        "shop--2 shard seal",
        "shop--1 shard seal",
        "shop shard commit 2:2,1:1",
      ]);
    } finally {
      writer.close();
    }
  } finally {
    db.close();
  }
});
