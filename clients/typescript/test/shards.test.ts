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
import { Batch, Bound, Client, ColumnDef, Delete, Expr, IndexDef, Insert, KeyRange, Prepared, Query, TableDef, Type, Update, all, col, config, count, float, param, scalar, toWire, val, type ast, type Connector, type Value, type WireValue } from "../src/index.js";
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
const ASKED: Record<number, string> = { 2: "ping", 4: "commit", 9: "query", 10: "insert", 11: "update", 12: "delete", 14: "describe", 19: "prepared", 20: "begin_with", 21: "batch", 23: "shard map" };

/**
 * Connections to a database, `shop`, and to its shards, each `shop--<n>`:
 * each request after the greeting is noted in `log` as `<database>
 * <request>`. The greeting of `shop` says it is sharded where `sharded`
 * says so, the map is `MAP`, and a shard named in `refusing` answers a
 * statement with `WrongShard`.
 */
function servers(log: string[], sharded: boolean, refusing: Set<string>): Connector {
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
        // Queries read at one moment: answered for each of a batch's.
        if (tag === 23 && r.u8() === 12) {
          log.push(`${database} at one moment`);
          const answers = r.u8() === 21 ? r.count() : 1;
          return Buffer.concat(Array.from({ length: answers }, () => answer("response.rows.empty")));
        }
        log.push(`${database} ${ASKED[tag]}`);
        if (tag === 23) return written((w) => (w.u8(8), w.text(MAP)));
        if (tag === 14) return written((w) => (w.u8(4), w.list([ORDERS.spec, ITEMS.spec], putTable)));
        if (tag === 2 || tag === 4) return answer("response.ok");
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
    await db.transaction((tx) => tx.get("orders", [1, 1]));
    assert.deepEqual(log.splice(0), ["shop--1 insert", "shop--1 prepared", "shop--2 batch", "shop query", "shop update", "shop insert", "shop begin_with", "shop commit"]);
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

    // Queries read at one moment go to the database, which reads every
    // shard at one place in its order.
    assert.equal((await db.batchAtOneMoment(new Batch().add(Query.table("orders").planned()).add(Query.table("items").key([3])))).length, 2);
    assert.deepEqual(log.splice(0), ["shop at one moment"]);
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
    // One database is one moment: a batch of queries is read so already.
    await db.batchAtOneMoment(new Batch().add(Query.table("orders").planned()));
    assert.deepEqual(log, ["shop ping", "shop query", "shop batch", "shop batch"]);
  } finally {
    db.close();
  }
});
