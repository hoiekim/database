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
from typing import Any, Callable, Dict, List, Optional, Set

from hoie_database_client import Batch, Bound, Client, ColumnDef, Config, DbError, Delete, ErrorCode, Expr, IndexDef, Insert, KeyRange, Prepared, Query, TableDef, Type, Update, all_, ast, codec, col, count, param, scalar, val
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
ASKED = {
    2: "ping",
    3: "begin",
    4: "commit",
    5: "rollback",
    6: "savepoint",
    7: "rollback_to",
    8: "release",
    9: "query",
    10: "insert",
    11: "update",
    12: "delete",
    14: "describe",
    19: "prepared",
    20: "begin_with",
    21: "batch",
}
#: And the requests of a sharded database, by the tag after ``Shard``'s.
SHARD_ASKED = {1: "shard map", 6: "shard begin", 7: "shard seal", 8: "shard commit", 13: "shard begin_with"}
#: What a statement is answered with: rows.
STATEMENTS = {"query", "insert", "update", "delete", "prepared", "batch", "begin_with", "shard begin_with"}

#: The time a shard's fake begins a transaction at, when it is given none.
BEGUN_AT = 1_700_000_000_000_000


def ticket(shard: int) -> bytes:
    """The ticket a shard's fake seals its part with: 16 bytes, each its number."""
    return bytes([shard]) * 16


class Servers:
    """A connection to a database, ``shop``, or to one of its shards, each
    ``shop--<n>``: each request after the greeting is noted in ``log`` as
    ``<database> <request>``, with what a transaction's requests carry:
    ``shard begin at <time>``, ``shard commit <shard>:<ticket's first
    byte>,...``, the kind of a ``begin`` and a savepoint's name. The
    greeting of ``shop`` says it is sharded where ``sharded`` says so, the
    map is ``MAP``, a shard named in ``refusing`` answers a statement with
    ``WrongShard``, and a request named in ``errors`` as ``<database>
    <request>`` is answered with the error the golden vector
    ``response.error.<value>`` holds."""

    def __init__(self, log: List[str], sharded: bool, refusing: Set[str], errors: Optional[Dict[str, str]] = None) -> None:
        self.log, self.sharded, self.refusing = log, sharded, refusing
        self.errors = {} if errors is None else errors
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
        asked = SHARD_ASKED[r.u8()] if tag == 23 else ASKED[tag]
        noted = f"{self.database} {asked}"
        within = None
        if asked in ("shard begin", "shard begin_with") and r.flag():
            noted += f" at {r.zigzag()}"
        elif asked == "shard commit":
            noted += " " + ",".join(f"{r.varint()}:{r.blob()[0]}" for _ in range(r.count()))
        elif asked in ("begin", "begin_with"):
            noted += " " + ["read", "exclusive", "optimistic"][r.u8()]
        elif asked in ("savepoint", "rollback_to", "release"):
            noted += f" {r.text()}"
        if asked == "begin_with" or (asked == "shard begin_with" and r.flag()):
            # Begun with a statement: the statement, as it would be alone.
            if asked == "begin_with":
                r.varint()
            within = ASKED[r.u8()]
            noted += f" {within}"
        self.log.append(noted)
        error = self.errors.get(f"{self.database} {asked}") or (None if within is None else self.errors.get(f"{self.database} {within}"))
        # The connection lost, as when the server lets the database go: once.
        if error == "closed":
            self.errors.pop(f"{self.database} {asked}", None) or self.errors.pop(f"{self.database} {within}", None)
            raise OSError("the connection closed")
        if error is not None:
            return answer(f"response.error.{error}")
        if asked == "shard begin":
            return framed(lambda w: (w.u8(6), w.zigzag(BEGUN_AT)) and None)
        if asked == "shard seal":
            return framed(lambda w: (w.u8(9), w.blob(ticket(int(self.database.split("--")[1])))) and None)
        if asked == "shard map":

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
        if asked not in STATEMENTS:
            return answer("response.ok")
        if self.database in self.refusing and (asked != "shard begin_with" or within is not None):
            return answer("response.error.WrongShard")
        if asked == "shard begin_with":
            # The time and the shard's ticket, then the statement's answer.
            begun = framed(lambda w: (w.u8(6), w.zigzag(BEGUN_AT)) and None) + framed(lambda w: (w.u8(9), w.blob(ticket(int(self.database.split("--")[1])))) and None)
            return begun if within is None else begun + answer("response.rows.empty")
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
        self.assertEqual(log, ["shop--1 insert", "shop--1 prepared", "shop--2 batch", "shop query", "shop update", "shop insert"])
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

    def test_a_client_of_a_database_that_is_not_sharded_asks_for_no_map(self) -> None:
        log: List[str] = []
        db = Client.connect(Config("", 0, "shop", "pw"), lambda: Servers(log, False, set()))
        self.addCleanup(db.close)
        db.get("orders", [1, 1])
        db.batch(Batch().add(Delete.from_("orders").key([2, 1])))
        self.assertEqual(log, ["shop ping", "shop query", "shop batch"])



class Across(unittest.TestCase):
    """A transaction of a sharded database, on its shards."""

    def connect(self, log: List[str], errors: Dict[str, str], refusing: Optional[Set[str]] = None, runs: int = 2) -> Client:
        db = Client.connect(Config("", 0, "shop", "pw", optimistic_runs=runs), lambda: Servers(log, True, set() if refusing is None else refusing, errors))
        self.addCleanup(db.close)
        return db

    def refused(self, code: ErrorCode, work: Callable[[], Any], pattern: str = "") -> None:
        with self.assertRaises(DbError) as caught:
            work()
        self.assertEqual(caught.exception.code, code, caught.exception)
        if pattern:
            self.assertRegex(str(caught.exception), pattern)

    def test_a_transaction_whose_database_cannot_be_reached_at_its_commit_rolls_back_on_each_shard(self) -> None:
        from unittest import mock

        from hoie_database_client import conn as connections

        log: List[str] = []
        db = self.connect(log, {})
        tx = db.begin_optimistic()
        tx.get("orders", [1, 1])
        tx.get("orders", [2, 1])
        del log[:]
        acquire = connections.Pool.acquire

        def unreachable(pool: connections.Pool) -> connections.Lease:
            if pool.config.database == "shop":
                raise DbError(ErrorCode.CONNECTION, "cannot reach the database")
            return acquire(pool)

        with mock.patch.object(connections.Pool, "acquire", unreachable):
            self.refused(ErrorCode.CONNECTION, tx.commit)
        # Nothing was sealed or committed; each shard rolled back, and its
        # connection given back for the next transaction.
        self.assertEqual(sorted(log), ["shop--1 rollback", "shop--2 rollback"])
        tx = db.begin_optimistic()
        tx.get("orders", [1, 1])
        tx.commit()

    def test_a_transaction_begins_on_each_shard_it_comes_to_and_commits_on_one_there_and_on_several_through_the_database(self) -> None:
        log: List[str] = []
        errors: Dict[str, str] = {}
        db = self.connect(log, errors)
        # Begun, it has been sent nowhere.
        tx = db.begin_optimistic()
        self.assertEqual(log, ["shop ping"])
        del log[:]
        # Its first statement begins it on its shard, in the same round
        # trip, with no time: the one that shard answers is the
        # transaction's clock. Each further shard is begun at that time,
        # and given the savepoints that stand, oldest first, before
        # anything else: then it is begun on its own.
        tx.get("orders", [1, 1])
        tx.savepoint("a")
        tx.savepoint("b")
        tx.release("b")
        tx.savepoint("c")
        tx.update(Update.table("orders").key([2, 1]).set("item", 4))
        # What any shard answers goes to one it is on already.
        tx.get("items", [3])
        tx.rollback_to("a")
        tx.insert(Insert.into("orders").set("customer", 1).set("n", 2).set("item", 5))
        self.assertTrue(tx.spans_shards)
        # Each seals its part, and the database commits the parts by their tickets.
        tx.commit()
        self.assertEqual(
            log,
            [
                "shop shard map",
                "shop describe",
                "shop--2 shard begin_with query",
                "shop--2 savepoint a",
                "shop--2 savepoint b",
                "shop--2 release b",
                "shop--2 savepoint c",
                f"shop--1 shard begin_with at {BEGUN_AT}",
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
            ],
        )
        del log[:]
        # On one shard it is that shard's transaction, and commits there.
        db.transaction(lambda tx: tx.get("orders", [1, 1]))
        self.assertEqual(log, ["shop--2 shard begin_with query", "shop--2 commit"])
        del log[:]
        # A transaction that sent nothing has nothing to end.
        db.begin_optimistic().commit()
        self.assertEqual(log, [])
        # Rolled back, on each shard; a later shard is begun with its first
        # statement at the first shard's time.
        tx = db.begin_optimistic()
        tx.get("orders", [1, 1])
        tx.get("orders", [2, 1])
        tx.rollback()
        self.assertEqual(log, ["shop--2 shard begin_with query", f"shop--1 shard begin_with at {BEGUN_AT} query", "shop--2 rollback", "shop--1 rollback"])
        del log[:]
        self.refused(ErrorCode.TRANSACTION_ABORTED, lambda: tx.get("orders", [1, 1]))
        # A reading transaction is begun with ``Begin`` on each shard, and
        # committed on each.
        tx = db.begin_read()
        tx.get("orders", [1, 1])
        tx.get("orders", [2, 1])
        tx.commit()
        self.assertEqual(log, ["shop--2 begin read", "shop--2 query", "shop--1 begin read", "shop--1 query", "shop--2 commit", "shop--1 commit"])
        del log[:]

        # The database's answer to the commit is the transaction's.
        errors["shop shard commit"] = "Conflict"
        tx = db.begin_optimistic()
        tx.get("orders", [1, 1])
        tx.get("orders", [2, 1])
        self.refused(ErrorCode.CONFLICT, tx.commit)
        self.assertTrue(tx.conflicted)
        errors.clear()
        self.assertEqual(log[2:], ["shop--2 shard seal", "shop--1 shard seal", "shop shard commit 2:2,1:1"])
        del log[:]
        # A shard that cannot seal its part: the seals and the commit go at
        # once, the one that could not seal is rolled back, and the seal's
        # error is the transaction's, whatever the database answered.
        map_ = ShardMap.parse(MAP, [ORDERS.spec, ITEMS.spec])
        third = next(c for c in range(3, 100) if map_.shard_of([c]) not in (1, 2))
        errors["shop--1 shard seal"] = "TransactionAborted"
        tx = db.begin_optimistic()
        tx.get("orders", [1, 1])
        tx.get("orders", [2, 1])
        tx.get("orders", [third, 1])
        self.refused(ErrorCode.TRANSACTION_ABORTED, tx.commit)
        errors.clear()
        last = map_.shard_of([third])
        self.assertEqual(log[3:], ["shop--2 shard seal", "shop--1 shard seal", f"shop--{last} shard seal", f"shop shard commit 2:2,1:1,{last}:{last}", "shop--1 rollback"])

    def test_a_transaction_refuses_what_it_cannot_run_on_its_shards_and_after_a_failed_statement_only_ends(self) -> None:
        log: List[str] = []
        errors: Dict[str, str] = {}
        refusing: Set[str] = set()
        db = self.connect(log, errors, refusing)
        # The only writer of one shard is not the only writer of two: the
        # second is refused before it is sent anything, and the
        # transaction can then only end, with nothing of it taking effect.
        tx = db.begin()
        tx.get("orders", [1, 1])
        self.refused(ErrorCode.SEVERAL_SHARDS, lambda: tx.get("orders", [2, 1]), "one shard")
        self.refused(ErrorCode.TRANSACTION_ABORTED, lambda: tx.get("orders", [1, 1]))
        self.refused(ErrorCode.TRANSACTION_ABORTED, tx.commit)
        self.assertEqual(log, ["shop ping", "shop shard map", "shop describe", "shop--2 begin_with exclusive query", "shop--2 rollback"])
        del log[:]

        # A statement that names no one shard is refused before any shard
        # hears of it, and the transaction can then only be rolled back,
        # or back to a savepoint made before.
        tx = db.begin_optimistic()
        tx.get("orders", [1, 1])
        tx.savepoint("s")
        self.refused(ErrorCode.INVALID_REQUEST, lambda: tx.query(Query.table("orders").planned()), "names the shard key")
        self.refused(ErrorCode.TRANSACTION_ABORTED, lambda: tx.get("orders", [1, 1]))
        self.refused(ErrorCode.TRANSACTION_ABORTED, lambda: tx.savepoint("t"))
        tx.rollback_to("s")
        tx.get("orders", [2, 1])
        self.refused(ErrorCode.INVALID_REQUEST, lambda: tx.create_table(TableDef("t").column(ColumnDef("id", Type.INT)).primary_key(["id"])), "outside a transaction")
        self.refused(ErrorCode.TRANSACTION_ABORTED, tx.commit)
        self.assertEqual(
            log,
            [
                "shop--2 shard begin_with query",
                "shop--2 savepoint s",
                "shop--2 rollback_to s",
                f"shop--1 shard begin_with at {BEGUN_AT}",
                "shop--1 savepoint s",
                "shop--1 query",
                "shop--2 rollback",
                "shop--1 rollback",
            ],
        )
        del log[:]
        # A statement a shard refuses does the same; in a transaction that
        # only reads, it leaves it reading.
        errors["shop--2 update"] = "UniqueViolation"
        tx = db.begin_optimistic()
        self.refused(ErrorCode.UNIQUE_VIOLATION, lambda: tx.update(Update.table("orders").key([1, 1]).set("item", 1)))
        self.refused(ErrorCode.TRANSACTION_ABORTED, tx.commit)
        tx = db.begin_read()
        self.refused(ErrorCode.UNIQUE_VIOLATION, lambda: tx.update(Update.table("orders").key([1, 1]).set("item", 1)))
        tx.get("orders", [1, 1])
        tx.commit()
        errors.clear()
        self.assertEqual(log, ["shop--2 shard begin_with update", "shop--2 rollback", "shop--2 begin read", "shop--2 update", "shop--2 query", "shop--2 commit"])
        del log[:]

        # A shard whose connection kept in the pool was closed by its server
        # (it was let go there, as a move does): the transaction is begun
        # there again on a new connection, and goes on.
        tx = db.begin_optimistic()
        tx.get("orders", [2, 1])
        tx.rollback()
        del log[:]
        errors["shop--1 shard begin_with"] = "closed"
        tx = db.begin_optimistic()
        tx.get("orders", [2, 1])
        tx.commit()
        self.assertEqual(log, ["shop--1 shard begin_with query", "shop--1 shard begin_with query", "shop--1 commit"])
        # So does one begun on its own, where a savepoint stands.
        tx = db.begin_optimistic()
        tx.savepoint("s")
        tx.get("orders", [2, 1])
        tx.rollback()
        del log[:]
        errors["shop--1 shard begin_with"] = "closed"
        tx = db.begin_optimistic()
        tx.savepoint("s")
        tx.get("orders", [2, 1])
        tx.commit()
        self.assertEqual(log, ["shop--1 shard begin_with", "shop--1 shard begin_with", "shop--1 savepoint s", "shop--1 query", "shop--1 commit"])
        del log[:]

        # A shard that says the map is old: the map is read again, and the
        # transaction conflicts, to be run again by the map as it is now.
        refusing.add("shop--1")
        tx = db.begin_optimistic()
        tx.get("orders", [1, 1])
        self.refused(ErrorCode.CONFLICT, lambda: tx.get("orders", [2, 1]))
        self.assertTrue(tx.conflicted)
        tx.rollback()
        self.assertEqual(log, ["shop--2 shard begin_with query", f"shop--1 shard begin_with at {BEGUN_AT} query", "shop shard map", "shop describe", "shop--2 rollback", "shop--1 rollback"])

    def test_transaction_runs_one_across_shards_again_while_it_conflicts_up_to_24_runs_and_one_refused_a_second_shard_beside_the_others(self) -> None:
        log: List[str] = []
        errors = {"shop shard commit": "Conflict"}
        db = self.connect(log, errors)
        runs = [0]

        def across(tx: Any) -> None:
            runs[0] += 1
            tx.get("orders", [1, 1])
            tx.get("orders", [2, 1])

        # Every run conflicts at its commit. One that came to two shards is
        # never run as the only writer: 24 runs, each beside the others.
        self.refused(ErrorCode.CONFLICT, lambda: db.transaction(across))
        self.assertEqual(runs[0], 24)
        self.assertEqual([line for line in log if " exclusive" in line], [])
        self.assertEqual(log.count("shop shard commit 2:2,1:1"), 24)
        del log[:]
        # One that conflicts and stays on one shard goes on to the write lock.
        errors["shop--2 commit"] = "Conflict"
        runs[0] = 0

        def one_shard(tx: Any) -> None:
            runs[0] += 1
            if runs[0] == 3:
                del errors["shop--2 commit"]
            tx.get("orders", [1, 1])

        db.transaction(one_shard)
        self.assertEqual((runs[0], [line for line in log if " exclusive" in line]), (3, ["shop--2 begin_with exclusive query"]))
        del log[:]
        # Begun as the only writer, it is refused the second shard and run
        # beside the others: then committed once the commits stop conflicting.
        writer = self.connect(log, errors, runs=0)
        runs[0] = 0

        def until_third(tx: Any) -> None:
            if runs[0] == 2:
                errors.clear()
            across(tx)

        writer.transaction(until_third)
        self.assertEqual(runs[0], 3)
        self.assertEqual(
            [line for line in log if any(word in line for word in ("begin", "commit", "rollback", "seal"))][-12:],
            [
                "shop--2 begin_with exclusive query",
                "shop--2 rollback",
                "shop--2 shard begin_with query",
                f"shop--1 shard begin_with at {BEGUN_AT} query",
                "shop--2 shard seal",
                "shop--1 shard seal",
                "shop shard commit 2:2,1:1",
                "shop--2 shard begin_with query",
                f"shop--1 shard begin_with at {BEGUN_AT} query",
                "shop--2 shard seal",
                "shop--1 shard seal",
                "shop shard commit 2:2,1:1",
            ],
        )


if __name__ == "__main__":
    unittest.main()
