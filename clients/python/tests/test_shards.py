"""A sharded database as this client sees it, without a server: the hash
of a shard key against the vectors of ``docs/PROTOCOL.md`` ("The shard
map"), the map read from its text, where each statement is sent by it,
and a client over a transport that answers as a sharded database and its
shards, which sends a statement for one shard to that shard and, when the
shard says the map is old, reads it again and sends the statement to the
database."""

from __future__ import annotations

import struct
import unittest
from typing import Any, Callable, List, Optional, Set

from hoie_database_client import Batch, Bound, Client, ColumnDef, Config, Delete, Expr, IndexDef, Insert, KeyRange, Prepared, Query, TableDef, Type, Update, all_, ast, codec, col, count, param, scalar, val
from hoie_database_client.shards import ANY, EVERY, Route, ShardMap, key_hash, one, shard_of, together

from .test_serial import answer

#: The tables of ``docs/PROTOCOL.md``'s example: ``orders``, split by its
#: first column, and the reference table ``items``.
ORDERS = (
    TableDef("orders")
    .column(ColumnDef("customer", Type.INT))
    .column(ColumnDef("n", Type.INT))
    .column(ColumnDef("item", Type.INT))
    .primary_key(["customer", "n"])
    .index(IndexDef("orders_by_item").on(["customer", "item"]))
    .index(IndexDef("orders_item").on(["item"]))
)
ITEMS = TableDef("items").column(ColumnDef("id", Type.INT)).column(ColumnDef("price", Type.INT)).primary_key(["id"])
MAP = "map 3\nshards 2,2,2,2\ntable 1 6f7264657273\ntable 0 6974656d73\n"


def shards(*numbers: int) -> Route:
    return frozenset(numbers)


class Hash(unittest.TestCase):
    def test_the_hash_of_a_shard_key_is_the_one_docs_protocol_gives(self) -> None:
        self.assertEqual(key_hash([1]), 0xFF5386CE)
        self.assertEqual(key_hash([2]), 0x6258B25D)
        self.assertEqual(key_hash(["ann"]), 0xA23F0CC3)
        self.assertEqual(key_hash([1, "ann"]), 0x1BBE63A2)
        self.assertEqual(key_hash([]), 0xAB3E7C0B)
        # Of four shards of two bits, Int(1) is in shard 2 and Int(2) in shard 1.
        self.assertEqual(shard_of([2, 2, 2, 2], key_hash([1])), 2)
        self.assertEqual(shard_of([2, 2, 2, 2], key_hash([2])), 1)
        self.assertEqual(shard_of([0], 0xDEADBEEF), 0, "a database of one shard holds every key")


class Map(unittest.TestCase):
    def test_the_shard_map_is_read_as_docs_protocol_writes_it(self) -> None:
        read = ShardMap.parse(MAP, [ORDERS.spec, ITEMS.spec])
        self.assertEqual((read.version, read.bits), (3, (2, 2, 2, 2)))
        orders = read.tables["orders"]
        self.assertEqual((orders.key, orders.leading, orders.columns), ((("customer", Type.INT),), ("orders_by_item",), (("customer", Type.INT), ("n", Type.INT), ("item", Type.INT))))
        items = read.tables["items"]
        self.assertEqual((items.key, items.leading, items.columns), ((), (), (("id", Type.INT), ("price", Type.INT))))
        # A line of a later version is passed over, and so is a table the
        # definitions do not hold. A name is its bytes in hexadecimal, of
        # either case, and may be any text.
        named = TableDef("größe").column(ColumnDef("k", Type.TEXT)).primary_key(["k"])
        later = ShardMap.parse(f"map 4\nlater 1 2 3\nshards 1,1\ntable 1 676f6e65\ntable 1 {'größe'.encode().hex().upper()}\r\n", [named.spec])
        self.assertEqual((later.version, later.bits, list(later.tables)), (4, (1, 1), ["größe"]))
        self.assertEqual(later.tables["größe"].key, (("k", Type.TEXT),))
        for bad in ("map 1\n", "shards 1,x\n", "shards 256\n", "shards\n", "shards 1\ntable 1 6f7\n", "shards 1\ntable 1 zz\n", "shards 1\ntable x 6f\n", "shards 1\ntable 1 ff\n", "map 1\n\nshards 1\n", "shards ١\n"):
            with self.subTest(bad):
                with self.assertRaisesRegex(Exception, "the shard map is not one this client can read"):
                    ShardMap.parse(bad, [])
        self.assertEqual(ShardMap.parse("map 1\nshards 0\nlater 5\n", []).bits, (0,))


def statement(builder: Any) -> ast.Request:
    """The request a builder's statement is sent as."""
    for kind, spec in ((codec.QUERY, ast.QuerySpec), (codec.INSERT, ast.InsertSpec), (codec.UPDATE, ast.UpdateSpec), (codec.DELETE, ast.DeleteSpec)):
        if isinstance(builder.spec, spec):
            return codec.request(kind, builder.spec)
    raise TypeError(builder)


class Routes(unittest.TestCase):
    def test_a_statement_for_one_shard_is_sent_to_it_one_for_none_or_several_to_the_database(self) -> None:
        read = ShardMap.parse(MAP, [ORDERS.spec, ITEMS.spec])

        def route(builder: Any) -> Route:
            return read.route(builder if isinstance(builder, ast.Request) else statement(builder))

        # By the key, by a primary-key range that fixes the shard key, and
        # by an index that begins with it.
        self.assertEqual(route(Query.table("orders").key([1, 7])), shards(2))
        self.assertEqual(route(Query.table("orders").range(KeyRange.eq([1]))), shards(2))
        self.assertEqual(route(Query.table("orders").index("orders_by_item", KeyRange.eq([2, 3]))), shards(1))
        self.assertEqual(route(Update.table("orders").key([2, 1]).set("item", 4)), shards(1))
        self.assertEqual(route(Delete.from_("orders").key([2, 1])), shards(1))
        # An insert whose rows are all in one shard, and one whose are in two.
        self.assertEqual(route(Insert.into("orders").columns(["customer", "n", "item"]).values([1, 1, 5]).values([1, 2, 6])), shards(2))
        both = route(Insert.into("orders").columns(["customer", "n", "item"]).values([1, 1, 5]).values([2, 1, 6]))
        self.assertEqual(both, shards(1, 2))
        self.assertIsNone(one(both))
        # With the key as a parameter.
        by_key = Prepared(Query.table("orders").key([param(0), param(1)]))
        self.assertEqual(route(by_key._run([2, 1])), shards(1))
        # Nothing that fixes the shard key: the database.
        for every in (
            Query.table("orders").planned(),
            Query.table("orders").planned().filter(col("customer").gt(1)),
            Query.table("orders").index("orders_item", KeyRange.eq([3])),
            Query.table("orders").range(KeyRange.new(Bound.included([1]), Bound.included([3]))),
            Query.table("orders").key([col("n"), col("n")]),
            Query.table("unknown").key([1]),
        ):
            with self.subTest(every):
                self.assertEqual(route(every), EVERY)
        # A key given as a value of another type than its column's: the
        # server may store it as the same value, but it hashes otherwise.
        self.assertEqual(route(Query.table("orders").key([1.0, 1])), EVERY)
        self.assertEqual(route(Query.table("orders").key(["1", 1])), EVERY)
        self.assertEqual(route(Query.table("orders").key([True, 1])), EVERY)
        self.assertEqual(route(Insert.into("orders").set("customer", "1").set("n", 1)), EVERY)
        self.assertEqual(route(by_key._run([2.0, 1])), EVERY)
        # And one that cannot be written is the database's to refuse.
        self.assertEqual(route(Query.table("orders").key([1 << 63, 1])), EVERY)
        # A reference table is read on any shard and written on every one.
        self.assertEqual(route(Query.table("items").key([3])), ANY)
        self.assertEqual(route(Query.row().select("one", 1)), ANY)
        self.assertEqual(route(Update.table("items").key([3]).set("price", 4)), EVERY)

        # A query inside the statement holds it to the shard it reads.
        def item(customer: int) -> Any:
            return scalar(Query.table("orders").key([customer, 1]).columns(["item"]))

        self.assertEqual(route(Update.table("orders").key([1, 1]).set("item", item(1))), shards(2))
        self.assertEqual(route(Update.table("orders").key([1, 1]).set("item", item(2))), shards(1, 2))
        self.assertEqual(route(Update.table("orders").key([1, 1]).set("item", scalar(Query.table("items").key([3]).columns(["price"])))), shards(2))
        # A batch goes where its statements do.

        def batch(b: Batch) -> ast.Request:
            return codec.request(codec.BATCH, b.items)

        self.assertEqual(route(batch(Batch().add(Query.table("items").key([3])).add(Update.table("orders").key([1, 1]).set("item", 4)).add(Delete.from_("orders").key([1, 2])))), shards(2))
        self.assertEqual(route(batch(Batch().add(Delete.from_("orders").key([1, 2])).add(Delete.from_("orders").key([2, 2])))), shards(1, 2))
        self.assertEqual(route(batch(Batch().add(Delete.from_("orders").key([1, 2])).add(Query.table("orders").planned()))), EVERY)
        # Everything else is the database's.
        self.assertEqual(route(codec.request(codec.EXPLAIN, statement(Query.table("orders").key([1, 1])))), EVERY)
        self.assertEqual(route(codec.request(codec.COMMIT)), EVERY)
        self.assertEqual(together(shards(1), ANY), shards(1))


class ByFilter(unittest.TestCase):
    def test_a_query_that_names_no_way_in_whose_filter_gives_the_shard_key_one_value_is_for_that_key_s_shard(self) -> None:
        read = ShardMap.parse(MAP, [ORDERS.spec, ITEMS.spec])

        def route(builder: Any) -> Route:
            return read.route(builder if isinstance(builder, ast.Request) else statement(builder))

        def on(customer: int) -> Route:
            shard = read.shard_of([customer])
            assert shard is not None
            return shards(shard)

        def seven() -> Expr:
            return col("customer").eq(7)

        def own(column: str) -> Expr:
            return Expr(ast.Column("o", column))

        for one_ in (
            Query.table("orders").planned().filter(seven()),
            Query.table("orders").planned().filter(val(7).eq(col("customer"))),
            Query.table("orders").planned().filter(col("customer").is_not_distinct_from(7)),
            Query.table("orders").planned().filter(col("item").gt(3).and_(seven()).and_(col("n").is_null())),
            Query.table("orders").planned().filter(col("n").ne(1).and_(all_([col("item").le(None), seven()]))),
            Query.table("orders").alias("o").planned().filter(own("customer").eq(7)),
            Query.table("orders").planned().filter(seven()).select("n", count()),
        ):
            with self.subTest(one_):
                self.assertEqual(route(one_), on(7))
        self.assertEqual(route(Update.table("orders").planned().filter(seven()).set("item", 4)), on(7))
        self.assertEqual(route(Delete.from_("orders").planned().filter(seven())), on(7))
        by_filter = Prepared(Query.table("orders").planned().filter(col("customer").eq(param(0))))
        self.assertEqual(route(by_filter._run([7])), on(7))
        # Not one value, a filter that may fail on a row another shard
        # has, a way in asked for, a join, or another query's column:
        # every shard.
        for every in (
            Query.table("orders").planned().filter(col("customer").in_list([7, 8])),
            Query.table("orders").planned().filter(seven().or_(col("customer").eq(8))),
            Query.table("orders").planned().filter(col("customer").ge(7)),
            Query.table("orders").planned().filter(col("customer").eq(col("n"))),
            Query.table("orders").planned().filter(col("customer").eq("7")),
            Query.table("orders").planned().filter(col("customer").eq(None)),
            Query.table("orders").planned().filter(seven().and_((col("item") / col("n")).eq(1))),
            Query.table("orders").planned().filter(seven().and_(col("item").eq("x"))),
            Query.table("orders").planned().filter(seven().and_(col("price").eq(1))),
            Query.table("orders").planned().filter(seven().and_(seven().not_())),
            Query.table("orders").planned().filter(Expr(ast.Column("x", "customer")).eq(7)),
            Query.table("orders").whole().filter(seven()),
            Query.table("orders").planned().filter(seven()).join(Query.table("items").key([col("item")])),
        ):
            with self.subTest(every):
                self.assertEqual(route(every), EVERY)
        # A query inside a statement, by its filter, as by its key.
        other = next(c for c in range(8, 100) if on(c) != on(7))
        theirs = scalar(Query.table("orders").planned().filter(col("customer").eq(other)).select("n", count()))
        self.assertEqual(route(Query.table("items").key([3]).select("x", theirs)), on(other))
        self.assertEqual(route(Update.table("orders").key([7, 1]).set("item", theirs)), together(on(7), on(other)))


def framed(put: Callable[[codec.Writer], None]) -> bytes:
    w = codec.Writer()
    put(w)
    return struct.pack("<I", len(w.buf)) + bytes(w.buf)


#: What the requests are called in what the fake servers note down, by their tags.
ASKED = {2: "ping", 4: "commit", 9: "query", 10: "insert", 11: "update", 12: "delete", 14: "describe", 19: "prepared", 20: "begin_with", 21: "batch", 23: "shard map"}


class Servers:
    """A connection to a database, ``shop``, or to one of its shards, each
    ``shop--<n>``: each request after the greeting is noted in ``log`` as
    ``<database> <request>``. The greeting of ``shop`` says it is sharded
    where ``sharded`` says so, the map is ``MAP``, and a shard named in
    ``refusing`` answers a statement with ``WrongShard``."""

    def __init__(self, log: List[str], sharded: bool, refusing: Set[str]) -> None:
        self.log, self.sharded, self.refusing = log, sharded, refusing
        self.database = ""

    def call(self, frame: bytes, timeout: Optional[float]) -> bytes:
        r = codec.Reader(frame[4:])
        r.varint()
        tag = r.u8()
        if tag == 1:
            r.u32()
            self.database = r.text()

            def hello(w: codec.Writer) -> None:
                w.u8(2)
                w.u32(11)
                w.text("database 0.2 (sharded)" if self.sharded and self.database == "shop" else "database 0.2")

            return framed(hello)
        # Queries read at one moment: answered for each of a batch's.
        if tag == 23 and frame[r.pos + 4] == 12:
            r.u8()
            self.log.append(f"{self.database} at one moment")
            return answer("response.rows.empty") * (r.count() if r.u8() == 21 else 1)
        self.log.append(f"{self.database} {ASKED[tag]}")
        if tag == 23:

            def text(w: codec.Writer) -> None:
                w.u8(8)
                w.text(MAP)

            return framed(text)
        if tag == 14:

            def tables(w: codec.Writer) -> None:
                w.u8(4)
                w.varint(2)
                for table in (ORDERS.spec, ITEMS.spec):
                    codec.put_table(w, table)

            return framed(tables)
        if tag in (2, 4):
            return answer("response.ok")
        if self.database in self.refusing:
            return answer("response.error.WrongShard")
        # A batch is answered for each of its statements.
        return answer("response.rows.empty") * (r.count() if tag == 21 else 1)

    def close(self) -> None:
        pass


class Routed(unittest.TestCase):
    def test_a_statement_for_one_shard_is_sent_to_it_and_on_wrong_shard_to_the_database(self) -> None:
        log: List[str] = []
        refusing: Set[str] = set()
        db = Client.connect(Config("", 0, "shop", "pw"), lambda: Servers(log, True, refusing))
        self.addCleanup(db.close)
        db.get("orders", [1, 1])
        # The map and the tables, read once, of the database itself; the
        # query, of customer 1's shard.
        self.assertEqual(log, ["shop ping", "shop shard map", "shop describe", "shop--2 query"])
        del log[:]
        db.insert(Insert.into("orders").set("customer", 2).set("n", 1).set("item", 3))
        db.execute(Prepared(Delete.from_("orders").key([param(0), 1])), [2])
        db.batch(Batch().add(Update.table("orders").key([1, 1]).set("item", 4)).add(Query.table("items").key([3])))
        db.query(Query.table("orders").planned())
        db.update(Update.table("items").key([3]).set("price", 1))
        db.insert(Insert.into("orders").set("customer", "1").set("n", 1))
        db.transaction(lambda tx: tx.get("orders", [1, 1]))
        self.assertEqual(log, ["shop--1 insert", "shop--1 prepared", "shop--2 batch", "shop query", "shop update", "shop insert", "shop begin_with", "shop commit"])
        del log[:]
        # What any shard can answer goes to each in turn.
        for _ in range(4):
            db.get("items", [3])
        self.assertEqual(sorted(log), ["shop--0 query", "shop--1 query", "shop--2 query", "shop--3 query"])
        del log[:]

        # The shard says the map is old: it is read again, and the
        # statement, which the shard did not run, goes to the database once.
        refusing.add("shop--1")
        db.update(Update.table("orders").key([2, 1]).set("item", 4))
        self.assertEqual(log, ["shop--1 update", "shop shard map", "shop describe", "shop update"])
        del log[:]
        db.batch(Batch().add(Delete.from_("orders").key([2, 1])))
        self.assertEqual(log, ["shop--1 batch", "shop shard map", "shop describe", "shop batch"])
        del log[:]
        # Queries read at one moment go to the database, which reads
        # every shard at one place in its order.
        self.assertEqual(len(db.batch_at_one_moment(Batch().add(Query.table("orders").planned()).add(Query.table("items").key([3])))), 2)
        self.assertEqual(log, ["shop at one moment"])

    def test_a_client_of_a_database_that_is_not_sharded_asks_for_no_map(self) -> None:
        log: List[str] = []
        db = Client.connect(Config("", 0, "shop", "pw"), lambda: Servers(log, False, set()))
        self.addCleanup(db.close)
        db.get("orders", [1, 1])
        db.batch(Batch().add(Delete.from_("orders").key([2, 1])))
        # One database is one moment: a batch of queries is read so already.
        db.batch_at_one_moment(Batch().add(Query.table("orders").planned()))
        self.assertEqual(log, ["shop ping", "shop query", "shop batch", "shop batch"])


if __name__ == "__main__":
    unittest.main()
