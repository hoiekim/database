"""This client against a real server: every kind of request, over TCP.
Or, with ``DATABASE_TEST_EMBEDDED`` (``server.py``), against a directory
held in this process, but for what only a server has."""

from __future__ import annotations

import dataclasses
import datetime as dt
import io
import os
import re
import shutil
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import uuid
from decimal import Decimal
from typing import Any, Dict, List, Optional, Sequence, Tuple, Union
from unittest import mock
from urllib.parse import quote

from hoie_database_client import *
from hoie_database_client import codec
from hoie_database_client import conn as connections
from hoie_database_client.conn import Conn, _Certificate, _element

from .server import EMBEDDED, PASSWORD, SERVER_ALONE, InProcess, Server, fixture
from .summary import orders_by_tag

server: Optional[Union[Server, InProcess]] = None


def setUpModule() -> None:
    global server
    server = InProcess() if EMBEDDED else Server()


def tearDownModule() -> None:
    if server is not None:
        server.stop()


class Case(unittest.TestCase):
    """Each test gets a database of its own on the shared server."""

    db: Client

    def setUp(self) -> None:
        assert server is not None
        self.server = server
        self.name = f"t_{uuid.uuid4().hex[:12]}"
        self.db = server.client(self.name)
        self.addCleanup(self.db.close)

    def code(self, expected: ErrorCode, call: Any, *args: Any) -> DbError:
        with self.assertRaises(DbError) as caught:
            call(*args)
        self.assertEqual(caught.exception.code, expected, caught.exception)
        return caught.exception


def users() -> TableDef:
    return (
        TableDef("users")
        .column(ColumnDef("id", Type.INT).auto_increment())
        .column(ColumnDef("name", Type.TEXT))
        .column(ColumnDef("email", Type.TEXT).nullable())
        .column(ColumnDef("age", Type.INT).default(0))
        .column(ColumnDef("created", Type.TIMESTAMP).default_now())
        .primary_key(["id"])
        .unique("users_name_key", ["name"])
        .index(IndexDef("users_email").on_expr(col("email").lower()).unique().filter(col("email").is_not_null()))
        .check("age_not_negative", col("age").ge(0))
    )


def orders() -> TableDef:
    return (
        TableDef("orders")
        .column(ColumnDef("id", Type.UUID).default_random_uuid())
        .column(ColumnDef("user_id", Type.INT))
        .column(ColumnDef("day", Type.DATE))
        .column(ColumnDef("amount", Type.decimal(15, 2)))
        .column(ColumnDef("paid", Type.BOOL).default(False))
        .primary_key(["id"])
        .index(IndexDef("orders_user_day").on(["user_id"]).on_desc("day").on(["id"]))
        .foreign_key(["user_id"], "users", OnDelete.CASCADE)
    )


class Schema(Case):
    def test_tables_columns_and_indexes(self) -> None:
        db = self.db
        db.create_table(users())
        db.create_table(orders())
        self.code(ErrorCode.ALREADY_EXISTS, db.create_table, users())
        db.create_table_if_not_exists(users())

        # What the server holds is what was sent, read back through the
        # decoders for definitions, expressions and types.
        described = {t.name: t for t in db.describe()}
        self.assertEqual(set(described), {"users", "orders"})
        self.assertEqual(described["users"], users().spec)
        # But for a foreign key to a primary key, whose columns the server
        # has filled in.
        key = orders().spec.foreign_keys[0]
        stored = dataclasses.replace(orders().spec, foreign_keys=(dataclasses.replace(key, ref_columns=("id",)),))
        self.assertEqual(key.ref_columns, ())
        self.assertEqual(described["orders"], stored)
        self.assertEqual(db.describe_table("orders"), stored)
        self.assertIsNone(db.describe_table("nothing"))

        db.add_column("users", ColumnDef("tags", Type.list(Type.TEXT)).default(["new"]))
        db.add_column_if_not_exists("users", ColumnDef("tags", Type.list(Type.TEXT)))
        db.create_index("users", IndexDef("users_tags").on_each(col("tags")))
        db.create_index_if_not_exists("users", IndexDef("users_tags").on_each(col("tags")))
        db.insert(Insert.into("users").set("name", "ann"))
        tagged = db.query(Query.table("users").index("users_tags", KeyRange.eq(["new"])))
        self.assertEqual(tagged.column("name"), ["ann"])
        table = db.describe_table("users")
        assert table is not None
        self.assertEqual(table.column("tags").type, Type.list(Type.TEXT))  # type: ignore[union-attr]
        self.assertIsNotNone(table.index("users_tags"))

        db.drop_index("users", "users_tags")
        db.drop_index_if_exists("users", "users_tags")
        self.code(ErrorCode.NOT_FOUND, db.drop_index, "users", "users_tags")
        db.drop_column("users", "tags")
        db.drop_column_if_exists("users", "tags")
        db.drop_table("orders")
        db.drop_table_if_exists("orders")
        self.code(ErrorCode.NOT_FOUND, db.drop_table, "orders")
        self.code(ErrorCode.NOT_FOUND, db.query, Query.table("orders").whole())

    def test_summary_indexes(self) -> None:
        """Made with a table and on one, described, kept by every write."""
        db = self.db
        # With its table: the index of the golden vector, which the Rust
        # client builds to the same bytes (``test_builders``).
        table = (
            TableDef("orders")
            .column(ColumnDef("id", Type.INT))
            .column(ColumnDef("customer", Type.TEXT))
            .column(ColumnDef("tags", Type.list(Type.TEXT)).default([]))
            .column(ColumnDef("amount", Type.INT))
            .column(ColumnDef("paid", Type.BOOL).default(False))
            .column(ColumnDef("note", Type.TEXT).nullable().keep_start(64))
            .primary_key(["id"])
            .index(orders_by_tag())
        )
        db.create_table(table)
        self.assertEqual(db.describe_table("orders"), table.spec)

        def add(id: int, customer: str, tags: List[str], amount: int, paid: bool = False) -> None:
            db.insert(Insert.into("orders").set("id", id).set("customer", customer).set("tags", tags).set("amount", amount).set("paid", paid))

        add(1, "ann", ["a", "b"], 10)
        add(2, "ann", ["a"], 5, True)
        add(3, "bob", ["b"], 7)
        add(4, "bob", [], 3)  # under no tag: in no group of ``orders_by_tag``
        add(5, "ann", ["a"], -1)  # left out by the index's filter

        # On a table that exists, and has rows: they are counted at once.
        by_customer = IndexDef("orders_by_customer").on(["customer"]).summary(["customer"], [("count", count()), ("total", sum_(col("amount")))])
        db.create_index("orders", by_customer)
        db.create_index_if_not_exists("orders", by_customer)
        described = db.describe_table("orders")
        assert described is not None
        self.assertEqual(described.indexes, (orders_by_tag().spec, by_customer.spec))
        self.assertEqual(described.column("note").keep_start, 64)  # type: ignore[union-attr]

        def groups(index: str, key_range: KeyRange = KeyRange.all()) -> List[Any]:
            return db.query(Query.table("orders").index(index, key_range)).dicts()

        def tag(tag: str, count: int, unpaid: int, total: int, least: int, most: int) -> Any:
            return {"customer": "ann", "tag": tag, "count": count, "unpaid": unpaid, "total": total, "least": least, "most": most}

        self.assertEqual(groups("orders_by_tag", KeyRange.eq(["ann"])), [tag("a", 2, 1, 15, 5, 10), tag("b", 1, 1, 10, 10, 10)])
        self.assertEqual(groups("orders_by_tag", KeyRange.eq(["bob"])), [{"customer": "bob", "tag": "b", "count": 1, "unpaid": 1, "total": 7, "least": 7, "most": 7}])
        self.assertEqual(groups("orders_by_customer"), [{"customer": "ann", "count": 3, "total": 14}, {"customer": "bob", "count": 2, "total": 10}])

        # An update moves a row between groups and changes its totals.
        db.update(Update.table("orders").key([2]).set("amount", 20).set("tags", ["b"]))
        self.assertEqual(groups("orders_by_tag", KeyRange.eq(["ann"])), [tag("a", 1, 1, 10, 10, 10), tag("b", 2, 1, 30, 10, 20)])
        db.update(Update.table("orders").key([1]).set("paid", True))
        self.assertEqual(groups("orders_by_tag", KeyRange.eq(["ann"])), [tag("a", 1, 0, 10, 10, 10), tag("b", 2, 0, 30, 10, 20)])
        # A delete takes a row out, and a group with no rows left goes.
        db.delete(Delete.from_("orders").key([1]))
        self.assertEqual(groups("orders_by_tag", KeyRange.eq(["ann"])), [tag("b", 1, 0, 20, 20, 20)])
        self.assertEqual(groups("orders_by_customer"), [{"customer": "ann", "count": 2, "total": 19}, {"customer": "bob", "count": 2, "total": 10}])
        # The rows of a summary are filtered and ordered as any table's.
        busiest = db.query(Query.table("orders").index("orders_by_customer", KeyRange.all()).filter(col("total").gt(15)).order_by(col("total").desc()))
        self.assertEqual(busiest.column("customer"), ["ann"])

        db.drop_index("orders", "orders_by_customer")
        after = db.describe_table("orders")
        assert after is not None
        self.assertEqual(after.indexes, (orders_by_tag().spec,))


class Values(Case):
    def test_every_kind_of_value_comes_back_as_it_went(self) -> None:
        db = self.db
        db.create_table(
            TableDef("things")
            .column(ColumnDef("id", Type.INT))
            .column(ColumnDef("flag", Type.BOOL).nullable())
            .column(ColumnDef("n", Type.INT).nullable())
            .column(ColumnDef("x", Type.FLOAT).nullable())
            .column(ColumnDef("money", Type.decimal(15, 2)).nullable())
            .column(ColumnDef("exact", Type.DECIMAL).nullable())
            .column(ColumnDef("text", Type.TEXT).nullable())
            .column(ColumnDef("blob", Type.BYTES).nullable())
            .column(ColumnDef("uid", Type.UUID).nullable())
            .column(ColumnDef("at", Type.TIMESTAMP).nullable())
            .column(ColumnDef("day", Type.DATE).nullable())
            .column(ColumnDef("doc", Type.JSON).nullable())
            .column(ColumnDef("tags", Type.list(Type.TEXT)).nullable())
            .column(ColumnDef("grid", Type.list(Type.list(Type.INT))).nullable())
            .primary_key(["id"])
        )
        columns = ["id", "flag", "n", "x", "money", "exact", "text", "blob", "uid", "at", "day", "doc", "tags", "grid"]
        uid = uuid.UUID("6f9619ff-8b86-d011-b42d-00c04fc964ff")
        paris = dt.timezone(dt.timedelta(hours=2))
        at = dt.datetime(2026, 3, 5, 12, 20, 30, 123456, tzinfo=paris)
        first = [1, True, -(2**63), 1.5, Decimal("12.34"), Decimal("-0.000001"), "héllo, wörld: 日本語 🚀", b"\x00\xff\x07", uid, at, dt.date(2026, 3, 5), {"b": 1, "a": [1, 2.5, None, {"k": "v"}]}, ["a", "b"], [[1, 2], [], [3]]]
        second = [2, False, 2**63 - 1, float("-inf"), Decimal("5"), Decimal("123456789012345678.90"), "", b"", uuid.UUID(int=0), dt.datetime(1969, 12, 31, 23, 59, 59, 999999), dt.date(1, 1, 1), Json("just text"), [], None]
        third = [3] + [None] * 13
        db.insert(Insert.into("things").columns(columns).values(first).values(second).values(third))

        rows = db.query(Query.table("things").whole())
        self.assertEqual(rows.columns, tuple(columns))
        self.assertEqual(rows.affected, 3)
        one, two, three = rows
        self.assertEqual(one.values[:9], first[:9])
        self.assertIs(type(one["flag"]), bool)
        # A timestamp is one instant, read back in UTC.
        self.assertEqual(one["at"], at)
        self.assertEqual(one["at"].tzinfo, dt.timezone.utc)
        self.assertEqual(one["at"].hour, 10)
        self.assertEqual(one["day"], dt.date(2026, 3, 5))
        # JSON comes back parsed, its keys in the stored order.
        self.assertEqual(one["doc"], {"a": [1, 2.5, None, {"k": "v"}], "b": 1})
        self.assertEqual(list(one["doc"]), ["b", "a"][::-1])
        self.assertEqual(one["tags"], ["a", "b"])
        self.assertEqual(one["grid"], [[1, 2], [], [3]])

        self.assertEqual(two["n"], 2**63 - 1)
        self.assertEqual(two["x"], float("-inf"))
        # A decimal column keeps its scale: 5 in a (15, 2) column is 5.00.
        self.assertEqual(str(two["money"]), "5.00")
        self.assertEqual(two["exact"], Decimal("123456789012345678.90"))
        self.assertEqual(str(two["exact"]), "123456789012345678.90")
        self.assertEqual((two["text"], two["blob"], two["uid"]), ("", b"", uuid.UUID(int=0)))
        # A datetime without a zone was taken as UTC.
        self.assertEqual(two["at"], dt.datetime(1969, 12, 31, 23, 59, 59, 999999, tzinfo=dt.timezone.utc))
        self.assertEqual(two["day"], dt.date(1, 1, 1))
        self.assertEqual(two["doc"], "just text")
        self.assertEqual(two["tags"], [])
        self.assertEqual(three.values, third)

        # Values as keys and in expressions.
        self.assertEqual(db.get("things", [1])["uid"], uid)  # type: ignore[index]
        found = db.query(Query.table("things").planned().filter(col("at").eq(at)).select("id", col("id")))
        self.assertEqual(found.column(), [1])
        found = db.query(Query.table("things").planned().filter(col("money").gt(Decimal("5.001"))).select("id", col("id")))
        self.assertEqual(found.column(), [1])
        found = db.query(Query.table("things").planned().filter(col("doc").json_text(["a", 3, "k"]).eq("v")).select("id", col("id")))
        self.assertEqual(found.column(), [1])

        # Times beyond what datetime can express are read as they are held.
        far = Timestamp(-(2**62))
        db.update(Update.table("things").key([3]).set("at", far).set("day", Date(-1_000_000)))
        row = db.get("things", [3])
        assert row is not None
        self.assertEqual((row["at"], row["day"]), (far, Date(-1_000_000)))

    def test_what_python_cannot_send_is_refused_before_it_is_sent(self) -> None:
        db = self.db
        for bad in [2**63, Decimal("NaN"), Decimal("1e-31"), object(), {1, 2}]:
            with self.assertRaises((TypeError, ValueError)):
                db.query(Query.row().select("v", val(bad)))
        # Nothing was sent, so nothing was broken.
        self.assertEqual(db.query_one(Query.row().select("v", val(1)))["v"], 1)


class Statements(Case):
    def setUp(self) -> None:
        super().setUp()
        self.db.create_table(users())
        self.db.create_table(orders())

    def test_insert_upsert_update_delete_with_returning(self) -> None:
        db = self.db
        inserted = db.insert(Insert.into("users").set("name", "ann").set("email", "Ann@Example.com").returning(["id", "created"]))
        self.assertEqual(inserted.affected, 1)
        ann = inserted.one()
        self.assertEqual(ann["id"], 1)
        self.assertIsInstance(ann["created"], dt.datetime)
        self.assertLess(abs((ann["created"] - db.now()).total_seconds()), 60)

        several = db.insert(Insert.into("users").columns(["name", "age"]).values(["bob", 30]).values(["cy", 40]).returning_all())
        self.assertEqual(several.affected, 2)
        self.assertEqual(several.columns, ("id", "name", "email", "age", "created"))
        self.assertEqual(several.column("name"), ["bob", "cy"])

        # An upsert on the name: the existing row is updated, the proposed
        # values read through excluded().
        upsert = (
            Insert.into("users")
            .set("name", "bob")
            .set("age", 31)
            .on_conflict_update("users_name_key")
            .update("age", excluded("age") + col("age"))
            .returning(["id", "age"])
            .returning_expr("was", old("age"))
        )
        self.assertEqual(db.insert(upsert).one().as_dict(), {"id": 2, "age": 61, "was": 30})
        skipped = db.insert(Insert.into("users").set("name", "bob").on_conflict_do_nothing())
        self.assertEqual((skipped.affected, len(skipped)), (0, 0))
        copied = db.insert(
            Insert.into("users").columns(["name", "age"]).from_query(Query.table("users").whole().select("name", concat([col("name"), "2"])).select("age", col("age")))
        )
        self.assertEqual(copied.affected, 3)

        # Compare-and-swap: the count is the answer.
        swap = Update.table("users").key([1]).filter(col("age").eq(0)).set("age", col("age") + 1).returning(["age"]).returning_expr("was", old("age"))
        self.assertEqual(db.update(swap).one().as_dict(), {"age": 1, "was": 0})
        self.assertEqual(db.update(swap).affected, 0)
        raised = db.update(Update.table("users").planned().filter(col("age").ge(30)).set("age", col("age") + 100))
        self.assertEqual(raised.affected, 4)

        gone = db.delete(Delete.from_("users").key([3]).returning(["name"]))
        self.assertEqual(gone.one()["name"], "cy")
        self.assertIsNone(db.get("users", [3]))
        self.assertEqual(db.delete(Delete.from_("users").planned().filter(col("name").like("%2"))).affected, 3)
        self.assertEqual(db.query(Query.table("users").whole()).column("name"), ["ann", "bob"])

    def test_a_query_with_a_range_a_join_a_filter_and_aggregates(self) -> None:
        db = self.db
        db.insert(Insert.into("users").columns(["name", "age"]).values(["ann", 30]).values(["bob", 40]).values(["cy", 50]))
        insert = Insert.into("orders").columns(["user_id", "day", "amount", "paid"])
        for user in (1, 2, 3):
            for n in range(1, 11):
                insert = insert.values([user, dt.date(2026, 1, n), Decimal(n * user) / 4, n % 2 == 0])
        self.assertEqual(db.insert(insert).affected, 30)

        # The newest five of one user, through the index, in its order.
        page = db.query(Query.table("orders").index("orders_user_day", KeyRange.eq([2])).limit(5).columns(["day", "amount"]))
        self.assertEqual(page.column("day"), [dt.date(2026, 1, n) for n in (10, 9, 8, 7, 6)])
        self.assertEqual(page[0]["amount"], Decimal("5.00"))
        # The next page: the entries after a cursor (on a descending key, earlier days).
        cursor = KeyRange.within([2], Bound.excluded([dt.date(2026, 1, 6)]), Bound.UNBOUNDED)
        self.assertEqual(db.query(Query.table("orders").index("orders_user_day", cursor).limit(2)).column("day"), [dt.date(2026, 1, 5), dt.date(2026, 1, 4)])
        backwards = db.query(Query.table("orders").index("orders_user_day", KeyRange.eq([2])).reverse().limit(1))
        self.assertEqual(backwards.column("day"), [dt.date(2026, 1, 1)])

        # Two users' orders joined to their users, filtered, grouped, counted.
        report = db.query(
            Query.table("orders")
            .alias("o")
            .index_ranges("orders_user_day", [KeyRange.eq([1]), KeyRange.eq([3])])
            .join(Query.table("users").alias("u").key([col("o.user_id")]).filter(col("u.age").ge(30)))
            .filter(col("o.day").between(dt.date(2026, 1, 3), dt.date(2026, 1, 8)))
            .group_by([col("u.name")])
            .select("name", col("u.name"))
            .select("orders", count())
            .select("paid", count().filter(col("o.paid")))
            .select("total", sum_(col("o.amount")))
            .select("largest", max_(col("o.amount")))
            .select("days", collect(col("o.day")).distinct())
            .order_by(col("name").desc())
        )
        self.assertEqual(report.columns, ("name", "orders", "paid", "total", "largest", "days"))
        cy, ann = report
        self.assertEqual(cy.values[:5], ["cy", 6, 3, Decimal("24.75"), Decimal("6.00")])
        self.assertEqual(ann.values[:5], ["ann", 6, 3, Decimal("8.25"), Decimal("2.00")])
        self.assertEqual(sorted(ann["days"]), [dt.date(2026, 1, n) for n in range(3, 9)])

        # A left join keeps the rows without a match; a subquery reads the enclosing row.
        db.insert(Insert.into("users").set("name", "dee"))
        counted = db.query(
            Query.table("users")
            .alias("u").whole()
            .left_join(Query.table("orders").alias("o").index("orders_user_day", KeyRange.eq([col("u.id")])).limit(1))
            .select("name", col("u.name"))
            .select("latest", col("o.day"))
            .select("orders", scalar(Query.table("orders").index("orders_user_day", KeyRange.eq([col("u.id")])).select("n", count())))
            .select("any", exists(Query.table("orders").index("orders_user_day", KeyRange.eq([col("u.id")]))))
        )
        self.assertEqual(counted.dicts()[0], {"name": "ann", "latest": dt.date(2026, 1, 10), "orders": 10, "any": True})
        self.assertEqual(counted.dicts()[3], {"name": "dee", "latest": None, "orders": 0, "any": False})

        paged = db.query(Query.table("orders").planned().filter(col("paid")).order_by(col("amount").desc()).order_by(col("day")).offset(2).limit(3).with_total().columns(["amount"]))
        self.assertEqual((len(paged), paged.affected, paged.total), (3, 3, 15))
        self.assertEqual(paged.column(), [Decimal("5.00"), Decimal("4.50"), Decimal("4.00")])
        row = db.query_one(Query.row().select("sum", val(1) + 2).select("text", val("a").upper()).select("list", list_([1, "b"])))
        self.assertEqual(row.as_dict(), {"sum": 3, "text": "A", "list": [1, "b"]})
        self.assertIsNone(db.query_opt(Query.table("users").key([99])))
        self.code(ErrorCode.NOT_FOUND, db.query_one, Query.table("users").key([99]))
        self.code(ErrorCode.INVALID_REQUEST, db.query_one, Query.table("users").whole())

    def test_trees_and_full_text_search(self) -> None:
        db = self.db
        db.create_table(
            TableDef("pages")
            .column(ColumnDef("id", Type.INT))
            .column(ColumnDef("parent_id", Type.INT).nullable())
            .column(ColumnDef("title", Type.TEXT))
            .primary_key(["id"])
            .index(IndexDef("pages_parent").on(["parent_id", "id"]))
            .index(IndexDef("pages_search").full_text(TextConfig.ENGLISH, [(col("title"), 1.0)]))
        )
        insert = Insert.into("pages").columns(["id", "parent_id", "title"])
        for page, parent, title in [(1, None, "Invoices"), (2, 1, "Overdue invoices"), (3, 1, "Paid"), (4, 2, "An overdue invoice from March"), (5, 4, "Notes")]:
            insert = insert.values([page, parent, title])
        db.insert(insert)
        up = db.query(Query.table("pages").ancestors([[5]], "parent_id").select("id", col("id")).select("depth", depth()))
        self.assertEqual([tuple(r) for r in up], [(5, 0), (4, 1), (2, 2), (1, 3)])
        down = db.query(Query.table("pages").descendants([[1]], "parent_id", "pages_parent").stop_at(col("id").eq(4)).max_depth(3).select("id", col("id")))
        self.assertEqual(down.column(), [1, 2, 3, 4])
        roots = db.query(Query.table("pages").index("pages_parent", KeyRange.is_([None])))
        self.assertEqual(roots.column("id"), [1])
        self.assertEqual(len(db.query(Query.table("pages").index("pages_parent", KeyRange.eq([None])))), 0)
        hits = db.query(Query.table("pages").search("pages_search", [], "invoice overdue").select("id", col("id")).select("rank", rank()).order_by(rank().desc()))
        self.assertEqual(sorted(hits.column("id")), [2, 4])
        self.assertTrue(all(isinstance(r["rank"], float) and r["rank"] > 0 for r in hits))
        prefixed = db.query(Query.table("pages").search("pages_search", [], "inv").match_prefix().select("id", col("id")))
        self.assertEqual(sorted(prefixed.column()), [1, 2, 4])

    def test_a_result_larger_than_a_frame_arrives_whole(self) -> None:
        db = self.db
        db.create_table(TableDef("big").column(ColumnDef("id", Type.INT)).column(ColumnDef("body", Type.TEXT)).primary_key(["id"]))
        body = "0123456789abcdef" * 8192  # 128 KiB
        for start in range(0, 48, 8):
            insert = Insert.into("big").columns(["id", "body"])
            for n in range(start, start + 8):
                insert = insert.values([n, f"{n}:{body}"])
            db.insert(insert)
        rows = db.query(Query.table("big").whole())
        self.assertEqual((len(rows), rows.affected), (48, 48))
        self.assertTrue(all(row["body"] == f"{row['id']}:{body}" for row in rows))

        # On the wire it was several frames, all but the last marked so.
        if EMBEDDED:
            return
        conn = Conn(self.server.config(self.name))
        self.addCleanup(conn.close)
        conn.send(codec.request(codec.QUERY, Query.table("big").whole().spec))
        frames: List[Any] = []
        while not frames or frames[-1].more:
            frames.append(conn.receive())
        conn.settle()
        self.assertGreater(len(frames), 1)
        self.assertTrue(all(f.kind == codec.R_ROWS and f.value.affected == 48 for f in frames))
        self.assertEqual(sum(len(f.value.rows) for f in frames), 48)

    def test_errors_carry_their_code_and_what_was_broken(self) -> None:
        db = self.db
        db.insert(Insert.into("users").set("name", "ann").set("email", "ann@example.com"))
        duplicate = self.code(ErrorCode.UNIQUE_VIOLATION, db.insert, Insert.into("users").set("name", "ann"))
        self.assertEqual((duplicate.constraint, duplicate.table), ("users_name_key", "users"))
        self.assertTrue(duplicate.violates("users_name_key") and duplicate.is_unique_violation)
        self.assertIn("users_name_key", str(duplicate))
        primary = self.code(ErrorCode.UNIQUE_VIOLATION, db.insert, Insert.into("users").set("id", 1).set("name", "other"))
        self.assertEqual(primary.constraint, PRIMARY)
        expression = self.code(ErrorCode.UNIQUE_VIOLATION, db.insert, Insert.into("users").set("name", "ann2").set("email", "ANN@example.com"))
        self.assertEqual(expression.constraint, "users_email")
        missing = self.code(ErrorCode.NOT_NULL_VIOLATION, db.insert, Insert.into("users").set("email", "x@example.com"))
        self.assertEqual(missing.constraint, "name")
        check = self.code(ErrorCode.CHECK_VIOLATION, db.insert, Insert.into("users").set("name", "neg").set("age", -1))
        self.assertEqual(check.constraint, "age_not_negative")
        orphan = Insert.into("orders").set("user_id", 99).set("day", dt.date(2026, 1, 1)).set("amount", 1)
        self.assertEqual(self.code(ErrorCode.FOREIGN_KEY_VIOLATION, db.insert, orphan).constraint, "orders_user_id_fkey")
        self.code(ErrorCode.TYPE_MISMATCH, db.insert, Insert.into("users").set("name", 5))
        self.code(ErrorCode.TYPE_MISMATCH, db.query, Query.table("users").planned().filter(col("name").eq(5)))
        self.code(ErrorCode.NOT_FOUND, db.query, Query.table("nothing").whole())
        self.code(ErrorCode.NOT_FOUND, db.query, Query.table("users").index("no_such_index", KeyRange.all()))
        self.code(ErrorCode.ARITHMETIC, db.query, Query.row().select("x", val(1) / 0))
        self.code(ErrorCode.OUT_OF_RANGE, db.insert, Insert.into("orders").set("user_id", 1).set("day", dt.date(2026, 1, 1)).set("amount", Decimal("1e14")))
        # An error is an answer: the connection carries on, and nothing was written.
        self.assertEqual(db.query(Query.table("users").whole()).column("name"), ["ann"])
        # A delete takes its children with it, as the foreign key says.
        db.insert(Insert.into("orders").set("user_id", 1).set("day", dt.date(2026, 1, 1)).set("amount", 1))
        self.assertEqual(db.delete(Delete.from_("users").key([1])).affected, 1)
        self.assertEqual(len(db.query(Query.table("orders").whole())), 0)


class Transactions(Case):
    def setUp(self) -> None:
        super().setUp()
        self.db.create_table(TableDef("accounts").column(ColumnDef("id", Type.INT)).column(ColumnDef("balance", Type.INT)).primary_key(["id"]))
        self.db.insert(Insert.into("accounts").columns(["id", "balance"]).values([1, 100]).values([2, 100]))

    def balance(self, account: int, db: Optional[Db] = None) -> int:
        row = (db or self.db).get("accounts", [account])
        assert row is not None
        balance: int = row["balance"]
        return balance

    def test_commit_and_rollback(self) -> None:
        db = self.db
        with db.begin() as tx:
            tx.update(Update.table("accounts").key([1]).set("balance", 50))
            self.assertEqual(self.balance(1, tx), 50)
            # Nobody else sees it until the commit.
            self.assertEqual(self.balance(1), 100)
        self.assertEqual(self.balance(1), 50)
        self.assertTrue(tx.ended)
        self.code(ErrorCode.TRANSACTION_ABORTED, tx.query, Query.table("accounts").whole())
        self.code(ErrorCode.TRANSACTION_ABORTED, tx.commit)

        with self.assertRaises(RuntimeError):
            with db.begin_optimistic() as tx:
                tx.update(Update.table("accounts").key([1]).set("balance", 0))
                raise RuntimeError("changed my mind")
        self.assertEqual(self.balance(1), 50)

        tx = db.begin()
        tx.update(Update.table("accounts").key([1]).set("balance", 1))
        tx.rollback()
        self.assertEqual(self.balance(1), 50)
        self.assertEqual(db.exclusive(lambda tx: tx.update(Update.table("accounts").key([1]).set("balance", 60)).affected), 1)
        self.assertEqual(self.balance(1), 60)

    # Against a server ``serial`` is ``exclusive``; against a directory held
    # in this process (DATABASE_TEST_EMBEDDED) it begins a serial
    # transaction, and the same holds of it.
    def test_serial_runs_its_work_once_alone_and_gives_the_caller_its_outcome(self) -> None:
        db = self.db
        runs: List[int] = []

        def withdraw(tx: Transaction) -> int:
            runs.append(1)
            seen = self.balance(1, tx)
            tx.update(Update.table("accounts").key([1]).set("balance", seen - 30))
            return seen

        self.assertEqual((db.serial(withdraw), len(runs)), (100, 1))
        self.assertEqual(self.balance(1), 70)

        # What ``work`` raises is the caller's, and nothing of it is written.
        def refuse(tx: Transaction) -> None:
            tx.update(Update.table("accounts").key([1]).set("balance", 0))
            raise RuntimeError("insufficient funds")

        with self.assertRaisesRegex(RuntimeError, "insufficient funds"):
            db.serial(refuse)
        self.assertEqual(self.balance(1), 70)

        # A statement that fails fails the call, and the rest goes with it.
        def duplicate(tx: Transaction) -> None:
            tx.update(Update.table("accounts").key([2]).set("balance", 0))
            tx.insert(Insert.into("accounts").set("id", 1).set("balance", 0))

        self.code(ErrorCode.UNIQUE_VIOLATION, db.serial, duplicate)
        self.assertEqual(self.balance(2), 100)

        # Work that ends the transaction itself: its rollback is kept, and its error given.
        def by_hand(tx: Transaction) -> None:
            tx.update(Update.table("accounts").key([2]).set("balance", 0))
            tx.rollback()
            raise RuntimeError("rolled back by hand")

        with self.assertRaisesRegex(RuntimeError, "rolled back by hand"):
            db.serial(by_hand)
        self.assertEqual(self.balance(2), 100)
        # The connection it ran on goes back to the pool holding nothing.
        self.assertEqual(db.exclusive(lambda tx: self.balance(2, tx)), 100)

    def test_a_failed_statement_ends_the_transaction_unless_a_savepoint_was_taken(self) -> None:
        db = self.db
        tx = db.begin()
        tx.update(Update.table("accounts").key([1]).set("balance", 10))
        tx.savepoint("before")
        self.code(ErrorCode.UNIQUE_VIOLATION, tx.insert, Insert.into("accounts").set("id", 1).set("balance", 0))
        self.code(ErrorCode.TRANSACTION_ABORTED, tx.query, Query.table("accounts").whole())
        tx.rollback_to("before")
        tx.update(Update.table("accounts").key([2]).set("balance", 20))
        tx.savepoint("again")
        tx.update(Update.table("accounts").key([2]).set("balance", 0))
        tx.rollback_to("again")
        tx.release("again")
        tx.commit()
        self.assertEqual((self.balance(1), self.balance(2)), (10, 20))

        tx = db.begin()
        self.code(ErrorCode.NOT_FOUND, tx.query, Query.table("nothing").whole())
        self.code(ErrorCode.TRANSACTION_ABORTED, tx.commit)
        self.assertTrue(tx.ended)

    def test_a_transaction_that_conflicts_is_run_again(self) -> None:
        db = self.db
        other = self.server.client(self.name)
        self.addCleanup(other.close)

        # By hand: what this one read was changed by a commit made beside it.
        tx = db.begin_optimistic()
        seen = self.balance(1, tx)
        other.update(Update.table("accounts").key([1]).set("balance", col("balance") + 1))
        tx.update(Update.table("accounts").key([1]).set("balance", seen - 30))
        self.assertFalse(tx.conflicted)
        self.code(ErrorCode.CONFLICT, tx.commit)
        self.assertTrue(tx.conflicted)
        self.assertEqual(self.balance(1), 101)

        # `transaction` does the running again by itself.
        runs: List[int] = []

        def transfer(tx: Transaction) -> int:
            runs.append(len(runs))
            available = self.balance(1, tx)
            if len(runs) == 1:
                # Another writer gets in between the read and the write.
                other.update(Update.table("accounts").key([1]).set("balance", col("balance") + 1))
            tx.update(Update.table("accounts").key([1]).set("balance", available - 30))
            tx.update(Update.table("accounts").key([2]).set("balance", col("balance") + 30))
            return available

        self.assertEqual(db.transaction(transfer), 102)
        self.assertEqual(runs, [0, 1])
        self.assertEqual((self.balance(1), self.balance(2)), (72, 130))

        # Beaten twice, the third run is the database's only writer: it
        # cannot conflict, and the other writer waits for it.
        runs.clear()

        def contended(tx: Transaction) -> None:
            runs.append(len(runs))
            available = self.balance(1, tx)
            if len(runs) <= 2:
                other.update(Update.table("accounts").key([1]).set("balance", col("balance") + 1))
            tx.update(Update.table("accounts").key([1]).set("balance", available - 1))

        db.transaction(contended)
        self.assertEqual(runs, [0, 1, 2])
        self.assertEqual(self.balance(1), 73)

        # An error of the work's own is not a conflict: it is raised, once.
        runs.clear()

        def failing(tx: Transaction) -> None:
            runs.append(1)
            tx.update(Update.table("accounts").key([2]).set("balance", 0))
            raise KeyError("no")

        with self.assertRaises(KeyError):
            db.transaction(failing)
        self.assertEqual((runs, self.balance(2)), ([1], 130))

    def test_a_transaction_that_conflicts_before_its_commit_is_run_again(self) -> None:
        db = self.db
        other = self.server.client(self.name)
        self.addCleanup(other.close)
        bump = Update.table("accounts").key([1]).set("balance", col("balance") + 1)

        # More than eight rows in one insert is more than the server does
        # twice: a transaction asked for it becomes the database's writer
        # there and then, running what it did again on the newest version.
        # If another commit has changed what it read, that fails with
        # CONFLICT at the insert, before any commit.
        def many(start: int) -> Insert:
            insert = Insert.into("accounts").columns(["id", "balance"])
            for id in range(start, start + 9):
                insert = insert.values([id, 0])
            return insert

        tx = db.begin_optimistic()
        self.balance(1, tx)
        other.update(bump)
        self.code(ErrorCode.CONFLICT, tx.insert, many(10))
        self.assertTrue(tx.conflicted)
        self.code(ErrorCode.CONFLICT, tx.commit)

        # `transaction` runs the work again when that happens.
        runs: List[int] = []

        def work(tx: Transaction) -> None:
            runs.append(len(runs))
            available = self.balance(1, tx)
            if len(runs) == 1:
                other.update(bump)
            tx.insert(many(10 * len(runs)))
            tx.update(Update.table("accounts").key([1]).set("balance", available - 1))

        db.transaction(work)
        self.assertEqual(runs, [0, 1])
        self.assertEqual(self.balance(1), 101)
        self.assertEqual(db.query(Query.table("accounts").planned().filter(col("id").ge(10))).column("id"), list(range(20, 29)))

    def test_a_transaction_begins_with_its_first_statement(self) -> None:
        db = self.db
        # Its transactions wait for the write lock no longer than this,
        # so that a lock held elsewhere shows as LOCK_TIMEOUT at once.
        other = self.server.client(self.name, lock_wait=0.2)
        self.addCleanup(other.close)
        bump = Update.table("accounts").key([2]).set("balance", col("balance") + 1)

        def work(tx: Transaction) -> None:
            # Nothing is sent yet: the write lock is free for another.
            with other.begin() as beside:
                beside.update(bump)
            # The first statement takes the begin along, and the lock.
            tx.update(Update.table("accounts").key([1]).set("balance", 5))
            self.code(ErrorCode.LOCK_TIMEOUT, other.begin)

        db.exclusive(work)
        self.assertEqual((self.balance(1), self.balance(2)), (5, 101))

        # One that runs no statement never begins, and ends having asked
        # the server nothing: here it does not wait for the lock another
        # transaction holds.
        holder = self.server.client(self.name)
        self.addCleanup(holder.close)
        holding = holder.begin()
        holding.update(bump)
        self.assertEqual(other.exclusive(lambda tx: "nothing"), "nothing")
        self.assertEqual(other.transaction(lambda tx: "nothing"), "nothing")
        tx = other.begin_optimistic()
        unbegun = other._begin_later(ast.TxnKind.EXCLUSIVE)
        unbegun.rollback()
        self.assertTrue(unbegun.ended)
        tx.rollback()
        holding.rollback()

    def test_a_first_statement_refused_before_it_is_sent_leaves_the_transaction_to_begin(self) -> None:
        db = self.db

        def work(tx: Transaction) -> None:
            # A value the database has no type for is refused here, before
            # anything is sent: the transaction has not begun.
            with self.assertRaises(TypeError):
                tx.update(Update.table("accounts").key([1]).set("balance", object()))
            # The next statement begins it, and is part of it.
            tx.update(Update.table("accounts").key([1]).set("balance", 0))
            self.assertEqual(self.balance(1, tx), 0)
            raise RuntimeError("undone")

        with self.assertRaises(RuntimeError):
            db.exclusive(work)
        self.assertEqual(self.balance(1), 100)

    def test_a_transaction_made_on_a_lease_that_has_begun_one(self) -> None:
        # As a caller that began the transaction itself makes it: its kind
        # is only for one still to begin, and it runs as it was begun.
        db = self.db
        lease = db._pool.acquire()
        assert lease.conn is not None
        lease.conn.call(codec.request(codec.BEGIN, ast.TxnKind.EXCLUSIVE, 1000))
        lease.held = True
        tx = Transaction(lease)
        tx.update(Update.table("accounts").key([1]).set("balance", 3))
        tx.commit()
        self.assertTrue(tx.ended)
        self.assertEqual(self.balance(1), 3)

    def test_a_first_statement_the_server_refuses_has_begun_the_transaction(self) -> None:
        # One connection, so that the statement after the transaction
        # runs on the connection that carried it.
        db = self.server.client(self.name, pool_size=1)
        self.addCleanup(db.close)
        other = self.server.client(self.name)
        self.addCleanup(other.close)
        for bumped, run in enumerate((db.exclusive, db.transaction), start=101):

            def work(tx: Transaction) -> str:
                # Sent, and refused by the server: the transaction began
                # with it, and has failed.
                self.code(ErrorCode.NOT_FOUND, tx.query, Query.table("nothing").whole())
                # So the next statement does not begin another one.
                self.code(ErrorCode.TRANSACTION_ABORTED, tx.update, Update.table("accounts").key([1]).set("balance", 0))
                return "done"

            # Its commit is refused: the server rolled it back.
            self.code(ErrorCode.TRANSACTION_ABORTED, run, work)
            # Nothing of it took effect, and the connection carries no
            # transaction: a lone statement runs, and stays.
            self.assertEqual(self.balance(1), 100)
            db.update(Update.table("accounts").key([2]).set("balance", col("balance") + 1))
            self.assertEqual(self.balance(2, other), bumped)

    def test_a_reading_transaction_sees_the_moment_of_its_first_statement(self) -> None:
        db = self.db

        def work(tx: Transaction) -> List[int]:
            db.update(Update.table("accounts").key([1]).set("balance", 7))
            seen = [self.balance(1, tx)]
            db.update(Update.table("accounts").key([1]).set("balance", 8))
            seen.append(self.balance(1, tx))
            return seen

        self.assertEqual(db.read(work), [7, 7])
        self.assertEqual(self.balance(1), 8)

    def test_how_many_runs_beside_the_other_writers_a_transaction_gets(self) -> None:
        other = self.server.client(self.name)
        self.addCleanup(other.close)

        def client(runs: Optional[int] = None) -> Client:
            config = self.db.config if runs is None else dataclasses.replace(self.db.config, optimistic_runs=runs)
            made = Client(config, self.db._pool._connector)
            self.addCleanup(made.close)
            return made

        def kinds(db: Client, conflicting: bool) -> List[str]:
            """The kind of each run of one transaction. Every run beside
            the others conflicts if ``conflicting``: another writer
            changes what it read before it writes."""
            runs: List[str] = []

            def work(tx: Transaction) -> None:
                runs.append(tx._kind.name)
                available = self.balance(1, tx)
                if conflicting and tx._kind == ast.TxnKind.OPTIMISTIC:
                    other.update(Update.table("accounts").key([1]).set("balance", col("balance") + 1))
                tx.update(Update.table("accounts").key([1]).set("balance", available - 1))

            db.transaction(work)
            return runs

        O, E = "OPTIMISTIC", "EXCLUSIVE"
        # None: straight to the write lock.
        self.assertEqual(kinds(client(0), True), [E])
        # One: to the write lock after the first conflict.
        one = client(1)
        self.assertEqual(kinds(one, True), [O, E])
        self.assertEqual(kinds(one, False), [O])
        # Two, unless set; and a URL sets it as well.
        self.assertEqual(Config.from_url("database://d:p@h").optimistic_runs, 2)
        db = client()
        self.assertEqual(kinds(db, False), [O])
        # Each first run that conflicts counts: by the fourth in a row,
        # more than a third conflict, and a conflict goes straight to the
        # write lock instead of a second run beside the others.
        for _ in range(3):
            self.assertEqual(kinds(db, True), [O, O, E])
        self.assertEqual(kinds(db, True), [O, E])
        # While conflicts are the rule, one transaction in eight is still
        # run beside the others first, and the other seven are not.
        self.assertEqual(kinds(db, True), [O, E])
        for _ in range(7):
            self.assertEqual(kinds(db, True), [E])
        # The eighth that does not conflict stands for the eight: they are
        # over, and transactions run beside the others again.
        self.assertEqual(kinds(db, False), [O])
        self.assertEqual(kinds(db, True), [O, O, E])
        # Each of the 18 transactions took 1 once, whatever its runs, and
        # each of the 11 runs that conflicted was given 1 by the other.
        self.assertEqual(self.balance(1), 100 - 18 + 11)

    def test_a_reading_transaction_sees_one_moment(self) -> None:
        db = self.db
        with db.begin_read() as tx:
            self.assertEqual(self.balance(1, tx), 100)
            db.update(Update.table("accounts").key([1]).set("balance", 7))
            db.insert(Insert.into("accounts").set("id", 3).set("balance", 1))
            self.assertEqual(self.balance(1, tx), 100)
            self.assertEqual(len(tx.query(Query.table("accounts").whole())), 2)
            self.code(ErrorCode.INVALID_REQUEST, tx.update, Update.table("accounts").key([1]).set("balance", 0))
            moment = tx.now_micros()
            time.sleep(0.01)
            self.assertEqual(tx.now_micros(), moment)
        self.assertEqual(self.balance(1), 7)
        total = db.read(lambda tx: sum(tx.query(Query.table("accounts").whole()).column("balance")))
        self.assertEqual(total, 108)

    def test_many_threads_share_the_pool(self) -> None:
        db = self.server.client(self.name, pool_size=3)
        self.addCleanup(db.close)
        errors: List[BaseException] = []

        def work() -> None:
            try:
                for _ in range(10):
                    db.transaction(lambda tx: tx.update(Update.table("accounts").key([2]).set("balance", self.balance(2, tx) + 1)))
            except BaseException as e:  # noqa: BLE001
                errors.append(e)

        threads = [threading.Thread(target=work) for _ in range(8)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        self.assertEqual(errors, [])
        self.assertEqual(self.balance(2), 180)


def items() -> TableDef:
    return (
        TableDef("items")
        .column(ColumnDef("id", Type.INT))
        .column(ColumnDef("name", Type.TEXT))
        .column(ColumnDef("owner", Type.INT).default(0))
        .primary_key(["id"])
        .index(IndexDef("items_owner").on(["owner", "id"]))
    )


class PreparedStatements(Case):
    def setUp(self) -> None:
        super().setUp()
        self.db.create_table(items())

    def test_a_statement_is_prepared_once_and_run_with_values(self) -> None:
        db = self.db
        add = Prepared(Insert.into("items").set("id", param(0)).set("name", param(1)).set("owner", param(2)).returning(["id"]))
        by_id = Prepared(Query.table("items").key([param(0)]))
        rename = Prepared(Update.table("items").key([param(0)]).set("name", param(1)))
        remove = Prepared(Delete.from_("items").key([param(0)]))
        owned = Prepared(Query.table("items").index("items_owner", KeyRange.eq([param(0)])).columns(["name"]))
        for id, name, owner in [(1, "tea", 1), (2, "milk", 1), (3, "jam", 2)]:
            self.assertEqual(db.execute(add, [id, name, owner]).one()["id"], id)
        self.assertEqual(db.execute(by_id, [2]).one()["name"], "milk")
        self.assertEqual(db.execute(rename, [2, "oat milk"]).affected, 1)
        self.assertEqual(db.execute(remove, [3]).affected, 1)
        self.assertEqual(db.execute(owned, (1,)).column(), ["tea", "oat milk"])
        self.assertEqual(db.execute(owned, [2]).column(), [])

        # In a transaction, which begins with it, and explained.
        def work(tx: Transaction) -> str:
            tx.execute(add, [4, "bread", 2])
            name: str = tx.execute(by_id, [4]).one()["name"]
            return name

        self.assertEqual(db.exclusive(work), "bread")
        explained = db.explain_prepared(by_id, [4])
        self.assertEqual((explained.rows_read, explained.rows_returned, explained.way), (1, 1, '"items" by its primary key'))
        self.assertEqual(db.read(lambda tx: tx.explain_prepared(owned, [2]).rows_returned), 1)

    def test_a_connection_sends_a_statement_once_and_again_when_the_server_forgot_it(self) -> None:
        db = self.server.client(self.name, pool_size=1)
        self.addCleanup(db.close)
        db.insert(Insert.into("items").set("id", 1).set("name", "tea"))
        first = Prepared(Query.table("items").key([param(0)]))
        self.assertEqual(db.execute(first, [1]).column("name"), ["tea"])
        conn = db._pool._idle[0]
        sent: List[ast.Request] = []
        send = conn.send

        def recording(request: ast.Request, deadline: Optional[float] = None) -> None:
            sent.append(request)
            send(request, deadline)

        conn.send = recording  # type: ignore[method-assign]
        if EMBEDDED:
            # The database in this process keeps no statement: each
            # execute brings it whole, in one request, and is answered.
            self.assertEqual(conn.kept, set())
            for _ in range(3):
                self.assertEqual(db.execute(first, [1]).column("name"), ["tea"])
            self.assertEqual([request.args[1] is not None for request in sent], [True, True, True])
            self.assertEqual(conn.kept, set())
            return
        self.assertIn(first.id, conn.kept)
        # After the first time, its number is enough.
        self.assertEqual(db.execute(first, [1]).column("name"), ["tea"])
        self.assertEqual([request.args[1] for request in sent], [None])
        # The server keeps 256 statements for a connection, and forgets the
        # oldest: told so, the client sends it again whole.
        for _ in range(256):
            db.execute(Prepared(Query.table("items").key([param(0)])), [1])
        sent.clear()
        self.assertEqual(db.execute(first, [1]).column("name"), ["tea"])
        self.assertEqual([request.args[1] is None for request in sent], [True, False])
        self.assertIn(first.id, conn.kept)
        sent.clear()
        db.execute(first, [1])
        self.assertEqual([request.args[1] for request in sent], [None])

    def test_what_is_refused_of_a_prepared_statement(self) -> None:
        db = self.db
        by_id = Prepared(Query.table("items").key([param(0)]))
        self.code(ErrorCode.TYPE_MISMATCH, db.execute, by_id, ["one"])
        refused = self.code(ErrorCode.INVALID_REQUEST, db.execute, by_id, [])
        self.assertIn("given 0", refused.message)
        # A statement larger than a connection keeps, which only a server
        # keeps: the database in this process keeps none, and runs it.
        large = Prepared(Query.table("items").planned().filter(col("name").in_list(["x" * 1000] * 70)))
        if EMBEDDED:
            self.assertEqual(len(db.execute(large, [])), 0)
        else:
            self.assertIn("more than a connection keeps", self.code(ErrorCode.INVALID_REQUEST, db.execute, large, []).message)
        # A value the database has no type for, before anything is sent;
        # the connection is as it was.
        with self.assertRaises(TypeError):
            db.execute(by_id, [object()])
        with self.assertRaises(TypeError):
            db.execute(by_id, "1")
        self.assertEqual(len(db.execute(by_id, [1])), 0)
        with self.assertRaises(TypeError):
            db.explain(Insert.into("items").set("id", 1))  # type: ignore[arg-type]


class Batches(Case):
    def setUp(self) -> None:
        super().setUp()
        self.db.create_table(TableDef("accounts").column(ColumnDef("id", Type.INT)).column(ColumnDef("balance", Type.INT)).primary_key(["id"]))
        self.db.create_table(TableDef("ledger").column(ColumnDef("id", Type.INT).auto_increment()).column(ColumnDef("amount", Type.INT)).primary_key(["id"]))
        self.db.insert(Insert.into("accounts").columns(["id", "balance"]).values([1, 100]).values([2, 100]))

    def balances(self) -> List[int]:
        return self.db.query(Query.table("accounts").whole()).column("balance")

    @staticmethod
    def transfer(amount: int) -> Batch:
        return (
            Batch()
            .add(Update.table("accounts").key([1]).filter(col("balance").ge(amount)).set("balance", col("balance") - amount))
            .expect(1)
            .add(Update.table("accounts").key([2]).set("balance", col("balance") + amount))
            .expect(1)
            .add(Insert.into("ledger").set("amount", amount).returning(["id"]))
        )

    def test_a_batch_takes_effect_whole_or_not_at_all(self) -> None:
        db = self.db
        done = db.batch(self.transfer(30))
        self.assertEqual([rows.affected for rows in done], [1, 1, 1])
        self.assertEqual(done[2].one()["id"], 1)
        self.assertEqual(self.balances(), [70, 130])
        # The debit affects no row, as it had to affect one: nothing of
        # the batch takes effect, the credit and the ledger included.
        unmet = self.code(ErrorCode.UNMET, db.batch, self.transfer(100))
        self.assertIn("statement 1", unmet.message)
        self.assertEqual(self.balances(), [70, 130])
        self.assertEqual(len(db.query(Query.table("ledger").whole())), 1)
        # A statement that fails undoes those before it.
        failing = Batch().add(Update.table("accounts").key([1]).set("balance", 0)).add(Insert.into("accounts").set("id", 2).set("balance", 0))
        self.code(ErrorCode.UNIQUE_VIOLATION, db.batch, failing)
        self.assertEqual(self.balances(), [70, 130])
        # The connection is in order after either, and kept.
        kept = list(db._pool._idle)
        self.assertEqual(len(kept), 1)
        self.code(ErrorCode.UNMET, db.batch, self.transfer(100))
        self.assertEqual(db._pool._idle, kept)
        self.assertEqual(len(db.batch(Batch().add(Query.table("ledger").whole()))[0]), 1)

    def test_a_batch_of_queries_prepared_statements_and_long_results(self) -> None:
        db = self.db
        by_id = Prepared(Query.table("accounts").key([param(0)]).columns(["balance"]))
        both = Batch().add_prepared(by_id, [2]).add_prepared(by_id, [1]).add(Query.table("ledger").whole())
        for _ in range(2):
            answers = db.batch(both)
            self.assertEqual([rows.column() for rows in answers[:2]], [[100], [100]])
            self.assertEqual(len(answers[2]), 0)
        # A result of several frames is one result among the others.
        db.create_table(TableDef("big").column(ColumnDef("id", Type.INT)).column(ColumnDef("body", Type.TEXT)).primary_key(["id"]))
        body = "0123456789abcdef" * 8192  # 128 KiB, and 48 rows of it: 6 MiB
        for start in range(0, 48, 8):
            insert = Insert.into("big").columns(["id", "body"])
            for n in range(start, start + 8):
                insert = insert.values([n, f"{n}:{body}"])
            db.insert(insert)
        answers = db.batch(Batch().add(Query.table("big").whole()).add(Query.table("accounts").whole()).expect(2))
        self.assertEqual((len(answers), len(answers[0]), len(answers[1])), (2, 48, 2))
        self.assertTrue(all(row["body"] == f"{row['id']}:{body}" for row in answers[0]))
        # An empty batch asks nothing: there is no server here.
        self.assertEqual(Client.lazy("database://a:b@127.0.0.1:1").batch(Batch()), [])


class Explain(Case):
    def setUp(self) -> None:
        super().setUp()
        self.db.create_table(items())
        insert = Insert.into("items").columns(["id", "name", "owner"])
        for id in range(20):
            insert = insert.values([id, f"item {id}", id % 4])
        self.db.insert(insert)

    def test_explain_says_what_a_query_read_and_by_which_way(self) -> None:
        db = self.db
        named = db.explain(Query.table("items").index("items_owner", KeyRange.eq([1])))
        self.assertEqual((named.index_entries, named.rows_read, named.rows_returned), (5, 5, 5))
        self.assertEqual(named.way, '"items" by index "items_owner"')
        self.assertGreaterEqual(named.took, dt.timedelta(0))
        # A query that names no way in is given one from its filter.
        chosen = db.explain(Query.table("items").planned().filter(col("owner").eq(1)))
        self.assertEqual((chosen.rows_read, chosen.rows_returned, chosen.way), (5, 5, '"items" by index "items_owner", chosen'))
        by_key = db.explain(Query.table("items").planned().filter(col("id").eq(3)))
        self.assertEqual((by_key.rows_read, by_key.way), (1, '"items" by its primary key, chosen'))
        # In a transaction as well.
        self.assertEqual(db.read(lambda tx: tx.explain(Query.table("items").key([3])).rows_returned), 1)

    def test_the_whole_table_is_read_when_asked_for(self) -> None:
        db = self.db
        query = Query.table("items").planned().filter(col("owner").eq(1))
        whole = db.explain(query.whole())
        self.assertEqual((whole.index_entries, whole.rows_read, whole.rows_returned), (0, 20, 5))
        self.assertEqual(whole.way, '"items" by the whole table')
        # The same rows, in primary key order, as the way the server chose.
        self.assertEqual(db.query(query.whole()).column("id"), [1, 5, 9, 13, 17])
        self.assertEqual(db.query(query).column("id"), [1, 5, 9, 13, 17])
        self.assertEqual(db.query(Query.table("items").whole().filter(col("id").ge(18))).column("id"), [18, 19])


class LocksAndTimeouts(Case):
    def test_a_named_lock_is_held_by_one_at_a_time(self) -> None:
        db = self.db
        other = self.server.client(self.name)
        self.addCleanup(other.close)
        guard = db.try_lock("migrate")
        assert guard is not None
        self.assertEqual(guard.name, "migrate")
        self.assertIsNone(other.try_lock("migrate"))
        elsewhere = other.try_lock("something else")
        assert elsewhere is not None
        elsewhere.unlock()

        waited: List[float] = []

        def wait() -> None:
            began = time.monotonic()
            with other.lock("migrate"):
                waited.append(time.monotonic() - began)

        thread = threading.Thread(target=wait)
        thread.start()
        time.sleep(0.2)
        self.assertEqual(waited, [])
        guard.unlock()
        thread.join(timeout=30)
        self.assertEqual(len(waited), 1)
        self.assertGreater(waited[0], 0.15)
        with db.lock("migrate") as again:
            self.assertIsNone(other.try_lock("migrate"))
            self.assertIsNotNone(again)

    def test_a_statement_past_its_deadline_is_stopped(self) -> None:
        db = self.db
        db.create_table(TableDef("big").column(ColumnDef("id", Type.INT)).column(ColumnDef("text", Type.TEXT)).primary_key(["id"]))
        for batch in range(8):
            insert = Insert.into("big").columns(["id", "text"])
            for n in range(500):
                insert = insert.values([batch * 500 + n, "lorem ipsum dolor sit amet " * 40])
            db.insert(insert)
        # Every row is read and matched against a pattern that never matches.
        slow = Query.table("big").planned().filter(col("text").ilike("%a%b%c%d%e%f%g%h%zzz%")).select("n", count())
        quickest = float("inf")
        for _ in range(3):
            began = time.monotonic()
            self.assertEqual(db.query_one(slow)["n"], 0)
            quickest = min(quickest, time.monotonic() - began)
        # The deadline must fall while the statement runs, however fast
        # the machine is.
        hurried = self.server.client(self.name, statement_timeout=max(quickest / 8, 0.001))
        self.addCleanup(hurried.close)
        self.code(ErrorCode.TIMEOUT, hurried.query, slow)
        self.code(ErrorCode.TIMEOUT, hurried.update, Update.table("big").planned().filter(col("text").ilike("%a%b%c%d%e%f%g%h%zzz%").not_()).set("text", "x"))
        # The connection is still good, and nothing was changed.
        self.assertEqual(len(hurried.get("big", [1])["text"]), 27 * 40)  # type: ignore[index]

    @unittest.skipIf(EMBEDDED, SERVER_ALONE)
    def test_a_connection_left_mid_answer_is_not_used_again(self) -> None:
        conn = Conn(self.server.config(self.name))
        self.addCleanup(conn.close)
        conn.send(codec.request(codec.PING))
        with self.assertRaises(DbError) as caught:
            conn.call(codec.request(codec.PING))
        self.assertEqual(caught.exception.code, ErrorCode.CONNECTION)


@unittest.skipIf(EMBEDDED, SERVER_ALONE)
class Administration(Case):
    def test_databases_and_passwords(self) -> None:
        admin = self.server.admin()
        self.addCleanup(admin.close)
        self.assertIn(self.name, admin.admin.list_databases())
        other = f"{self.name}_other"
        admin.admin.create_database(other, "first")
        self.code(ErrorCode.ALREADY_EXISTS, admin.admin.create_database, other, "first")
        admin.admin.create_database_if_not_exists(other, "ignored")
        Client.connect(f"database://{other}:first@127.0.0.1:{self.server.port}").close()
        admin.admin.set_password(other, "s3cr@t/2")
        self.code(ErrorCode.ACCESS_DENIED, Client.connect, f"database://{other}:first@127.0.0.1:{self.server.port}")
        Client.connect(f"database://anything:s3cr%40t%2F2@127.0.0.1:{self.server.port}/{other}?pool=1&name=test").close()
        self.code(ErrorCode.ACCESS_DENIED, Client.connect, f"database://nothing:{PASSWORD}@127.0.0.1:{self.server.port}")
        # A database's own password does not administer the server.
        self.code(ErrorCode.ACCESS_DENIED, self.db.admin.list_databases)
        self.code(ErrorCode.ACCESS_DENIED, self.db.admin.create_database, "x", "y")
        admin.admin.drop_database(other)
        admin.admin.drop_database_if_exists(other)
        self.code(ErrorCode.NOT_FOUND, admin.admin.drop_database, other)
        self.assertNotIn(other, admin.admin.list_databases())
        unreachable = self.code(ErrorCode.CONNECTION, Client.connect, "database://a:b@127.0.0.1:1")
        self.assertIn("127.0.0.1:1", unreachable.message)
        # Times longer than a socket's timeout holds, which a URL may ask
        # for, are waited in pieces.
        far = Client.connect(f"database://{PASSWORD}@127.0.0.1:{self.server.port}/{self.name}?connect_timeout=1e10&statement_timeout=1e10")
        self.addCleanup(far.close)
        far.ping()

    def test_lazy_client_defers_connecting_until_first_request(self) -> None:
        self.code(ErrorCode.INVALID_REQUEST, Client.lazy, "not-a-url")

        unreachable = Client.lazy("database://a:b@127.0.0.1:1")
        self.code(ErrorCode.CONNECTION, unreachable.ping)

        by_url = Client.lazy(f"database://{self.name}:{PASSWORD}@127.0.0.1:{self.server.port}")
        self.addCleanup(by_url.close)
        by_url.create_table(TableDef("items").column(ColumnDef("id", Type.INT)).primary_key(["id"]))
        by_url.insert(Insert.into("items").set("id", 7))

        by_config = Client.lazy(self.server.config(self.name))
        self.addCleanup(by_config.close)
        row = by_config.get("items", [7])
        assert row is not None
        self.assertEqual(row["id"], 7)
        by_config.close()
        by_config.ping()

    def test_check_checkpoint_stats_dump_and_restore(self) -> None:
        db = self.db
        db.create_table(users())
        db.insert(Insert.into("users").columns(["name", "age"]).values(["ann", 30]).values(["bob", 40]))
        db.admin.checkpoint()
        self.assertIn("users", db.admin.check())
        self.assertIn("optimistic transactions", db.admin.stats())

        dump = io.BytesIO()
        written = db.admin.dump(dump)
        self.assertEqual(written, len(dump.getvalue()))
        self.assertGreater(written, 0)

        admin = self.server.admin()
        self.addCleanup(admin.close)
        db.delete(Delete.from_("users").key([1]))
        dump.seek(0)
        self.code(ErrorCode.ALREADY_EXISTS, admin.admin.restore, dump)
        dump.seek(0)
        admin.admin.restore(dump, replace=True)
        # The database was replaced under the old connections: they are
        # told to reconnect, and a new client reads what the dump held.
        self.code(ErrorCode.UNAVAILABLE, db.query, Query.table("users").whole())
        restored = Client.connect(self.server.config(self.name))
        self.addCleanup(restored.close)
        self.assertEqual(restored.query(Query.table("users").whole()).column("name"), ["ann", "bob"])
        self.code(ErrorCode.INVALID_REQUEST, admin.admin.restore, io.BytesIO(dump.getvalue()[: written // 2]), True)
        self.assertEqual(restored.query(Query.table("users").whole()).column("name"), ["ann", "bob"])


@unittest.skipIf(EMBEDDED, SERVER_ALONE)
class RolesOfADatabase(Case):
    """A database with users and orders, and a role ``reader`` that may
    read users."""

    def setUp(self) -> None:
        super().setUp()
        self.db.create_table(users())
        self.db.create_table(orders())
        self.db.insert(Insert.into("users").set("name", "ann"))
        self.db.roles.create("reader", "reader-password")
        self.db.roles.grant("reader", Rights.READ, "users")

    def config(self, role: Optional[str], password: str) -> Config:
        return dataclasses.replace(self.server.config(self.name, password), role=role, pool_size=1)

    def as_role(self, role: str, password: str) -> Client:
        client = Client.connect(self.config(role, password))
        self.addCleanup(client.close)
        return client

    def test_a_role_does_what_it_was_granted_and_nothing_else(self) -> None:
        # R-A1: the role is named in the greeting's database, which this
        # client's protocol version has like every other.
        reader = self.as_role("reader", "reader-password")
        self.assertEqual(reader.query(Query.table("users").whole().columns(["name"])).column(), ["ann"])
        by_url = Client.connect(f"database://{self.name}:reader-password@127.0.0.1:{self.server.port}?role=reader")
        self.addCleanup(by_url.close)
        self.assertEqual(len(by_url.query(Query.table("users").whole())), 1)

        # R-A2: no statement reads or changes a table without the right,
        # and the refusal names the role.
        read = self.code(ErrorCode.ACCESS_DENIED, reader.query, Query.table("orders").whole())
        self.assertIn('role "reader"', read.message)
        self.assertIn('"orders"', read.message)
        for write, statement in [
            (reader.insert, Insert.into("users").set("name", "bob")),
            (reader.update, Update.table("users").planned().filter(col("name").eq("ann")).set("age", 1)),
            (reader.delete, Delete.from_("users").planned().filter(col("name").eq("ann"))),
            (reader.drop_table, "users"),
        ]:
            refused = self.code(ErrorCode.ACCESS_DENIED, write, statement)
            self.assertIn('role "reader"', refused.message)
        # The role is still served after a refusal, and nothing was changed.
        self.assertEqual([row.as_dict() for row in reader.query(Query.table("users").whole().columns(["name", "age"]))], [{"name": "ann", "age": 0}])

        # The database's own password does beside the role what it always did.
        self.db.insert(Insert.into("users").set("name", "bob"))
        self.assertEqual(len(self.db.query(Query.table("orders").whole())), 0)
        self.assertEqual(reader.query(Query.table("users").whole().columns(["name"]).order_by(col("name"))).column(), ["ann", "bob"])

    def test_a_role_connects_with_its_own_password_and_no_other(self) -> None:
        # R-A1: the password that opens a role's connection is the role's.
        self.as_role("reader", "reader-password").close()
        self.code(ErrorCode.ACCESS_DENIED, Client.connect, self.config("reader", "not-the-password"))
        self.code(ErrorCode.ACCESS_DENIED, Client.connect, self.config("reader", PASSWORD))
        self.code(ErrorCode.ACCESS_DENIED, Client.connect, self.config("nobody", "reader-password"))
        self.code(ErrorCode.ACCESS_DENIED, Client.connect, f"database://{self.name}:{PASSWORD}@127.0.0.1:{self.server.port}?role=reader")
        # The role's password is not the database's.
        self.code(ErrorCode.ACCESS_DENIED, Client.connect, self.config(None, "reader-password"))
        # A role that was dropped connects no more.
        self.db.roles.drop("reader")
        self.code(ErrorCode.ACCESS_DENIED, Client.connect, self.config("reader", "reader-password"))

    def test_a_revoke_binds_the_next_statement_of_a_role_already_connected(self) -> None:
        reader = self.as_role("reader", "reader-password")
        self.assertEqual(len(reader.query(Query.table("users").whole())), 1)
        # R-A4: the revoke is answered when the call returns, and the
        # read that begins after it goes over the connection made before it.
        self.db.roles.revoke("reader", Rights.READ, "users")
        refused = self.code(ErrorCode.ACCESS_DENIED, reader.query, Query.table("users").whole())
        self.assertIn('role "reader"', refused.message)
        self.db.roles.grant_everywhere("reader", Rights.READ)
        self.assertEqual(len(reader.query(Query.table("users").whole())), 1)
        self.assertEqual(len(reader.query(Query.table("orders").whole())), 0)


    def test_roles_are_made_granted_listed_changed_and_dropped(self) -> None:
        roles = self.db.roles
        # Every role is listed with what it holds on every table, held or
        # not, then by table.
        self.assertEqual(roles.list(), [RoleRights("reader", None, Rights(0)), RoleRights("reader", "users", Rights.READ)])
        self.code(ErrorCode.ALREADY_EXISTS, roles.create, "reader", "other-password")
        # Left as it is, password and rights.
        roles.create_if_not_exists("reader", "other-password")
        self.as_role("reader", "reader-password").close()

        roles.create("writer", "writer-password")
        roles.grant_everywhere("writer", Rights.READ | Rights.WRITE)
        roles.grant("writer", Rights.SCHEMA, "orders")
        self.assertEqual(
            roles.list(),
            [
                RoleRights("reader", None, Rights(0)),
                RoleRights("reader", "users", Rights.READ),
                RoleRights("writer", None, Rights.READ | Rights.INSERT | Rights.UPDATE | Rights.DELETE),
                RoleRights("writer", "orders", Rights.SCHEMA),
            ],
        )
        # A table that is not one is refused before anything is sent: it
        # never stands for every table, which has methods of its own.
        listed = roles.list()
        for table in (None, b"users", ["users"]):
            with self.assertRaises(TypeError):
                roles.grant("reader", Rights.ALL, table)  # type: ignore[arg-type]
            with self.assertRaises(TypeError):
                roles.revoke("writer", Rights.READ, table)  # type: ignore[arg-type]
        self.assertEqual(roles.list(), listed)
        # A right held on every table is not taken from one alone.
        refused = self.code(ErrorCode.INVALID_REQUEST, roles.revoke, "writer", Rights.DELETE, "users")
        self.assertIn("every table", refused.message)
        roles.revoke_everywhere("writer", Rights.DELETE)
        writer = self.as_role("writer", "writer-password")
        writer.insert(Insert.into("users").set("name", "bob"))
        self.code(ErrorCode.ACCESS_DENIED, writer.delete, Delete.from_("users").planned().filter(col("name").eq("bob")))
        writer.create_index("orders", IndexDef("orders_paid").on(["paid"]))
        self.code(ErrorCode.ACCESS_DENIED, writer.create_index, "users", IndexDef("users_age").on(["age"]))
        # A role manages no roles.
        self.code(ErrorCode.ACCESS_DENIED, writer.roles.create, "third", "password")
        self.code(ErrorCode.ACCESS_DENIED, writer.roles.list)

        roles.set_password("writer", "new-password")
        self.code(ErrorCode.ACCESS_DENIED, Client.connect, self.config("writer", "writer-password"))
        self.as_role("writer", "new-password").close()
        roles.drop("writer")
        self.code(ErrorCode.NOT_FOUND, roles.drop, "writer")
        roles.drop_if_exists("writer")
        self.assertEqual([listed.role for listed in roles.list()], ["reader", "reader"])


@unittest.skipIf(EMBEDDED, SERVER_ALONE)
class Archive(unittest.TestCase):
    def code(self, expected: ErrorCode, call: Any, *args: Any) -> DbError:
        with self.assertRaises(DbError) as caught:
            call(*args)
        self.assertEqual(caught.exception.code, expected, caught.exception)
        return caught.exception

    def test_a_database_is_recovered_from_the_archive_to_a_moment(self) -> None:
        own = Server(archive=True)
        self.addCleanup(own.stop)
        admin = own.admin()
        self.addCleanup(admin.close)
        db = own.client("shop")
        self.addCleanup(db.close)
        db.create_table(TableDef("orders").column(ColumnDef("id", Type.INT)).column(ColumnDef("item", Type.TEXT)).primary_key(["id"]))
        for id in range(10):
            db.insert(Insert.into("orders").set("id", id).set("item", "tea"))
        self.assertIn("shop", admin.admin.base(["shop"]))
        # The server's clock, by which commits are timed: after the ten
        # rows and before the delete.
        between = db.now()
        db.delete(Delete.from_("orders").planned().filter(col("id").ge(5)))
        admin.admin.checkpoint()

        # Each commit is listed with its position: the moment before the
        # rows are deleted is the commit before the delete.
        listed = admin.admin.archive("shop", True)
        self.assertIn("whole", listed)
        positions = [line.split()[0] for line in listed.splitlines() if " bytes" in line and "base" not in line]
        self.assertEqual(len(positions), 12, listed)
        self.assertNotIn(positions[0], admin.admin.archive("shop"))
        generation, offset = positions[10].split(":")
        before = Moment.position(int(generation), int(offset))

        # Only the administrator recovers; not over a database unasked;
        # not to a name without a password; not from a history that is
        # not there.
        self.code(ErrorCode.ACCESS_DENIED, db.admin.recover, "shop", before, "shop", True)
        self.code(ErrorCode.ALREADY_EXISTS, admin.admin.recover, "shop", before, "shop")
        self.assertIn("no password yet", self.code(ErrorCode.INVALID_REQUEST, admin.admin.recover, "shop", before, "copy").message)
        self.code(ErrorCode.NOT_FOUND, admin.admin.recover, "none", before, "copy", False, PASSWORD)
        self.assertEqual(admin.admin.list_databases(), ["shop"])

        def rows(name: str) -> int:
            recovered = own.client(name)
            self.addCleanup(recovered.close)
            return len(recovered.query(Query.table("orders").whole()))

        self.assertIn("copy", admin.admin.recover("shop", before, "copy", False, PASSWORD))
        self.assertEqual(rows("copy"), 10)
        admin.admin.recover("shop", Moment.time(between), "then", password=PASSWORD)
        self.assertEqual(rows("then"), 10)
        admin.admin.recover("shop", Moment.end(), "now", password=PASSWORD)
        self.assertEqual(rows("now"), 5)
        # Over itself: connections to the old one are told.
        admin.admin.recover("shop", before, "shop", True)
        self.code(ErrorCode.UNAVAILABLE, db.query, Query.table("orders").whole())
        self.assertEqual(rows("shop"), 10)
        self.assertIn("whole", admin.admin.archive())

    def test_a_server_without_an_archive_says_so(self) -> None:
        assert isinstance(server, Server)
        admin = server.admin()
        self.addCleanup(admin.close)
        for call, args in ((admin.admin.base, ()), (admin.admin.archive, ()), (admin.admin.recover, ("a", Moment.end(), "b", False, "password"))):
            refused = self.code(ErrorCode.INVALID_REQUEST, call, *args)
            self.assertIn("DATABASE_ARCHIVE", refused.message)


def cluster_built(own: Server) -> bool:
    """Whether the server was built with clusters, which a hold needs:
    asked to hold a database it does not have, such a server says so."""
    admin = own.admin()
    try:
        admin.admin.hold("no database of this name")
    except DbError as e:
        if e.code == ErrorCode.NOT_FOUND:
            return True
        if "without `cluster`" in e.message and not os.environ.get("DATABASE_TEST_CLUSTER"):
            return False
        raise
    finally:
        admin.close()
    raise AssertionError("a database that is not there was held")


@unittest.skipIf(EMBEDDED, SERVER_ALONE)
class Moving(unittest.TestCase):
    """Holding a database, and moving it to another server. A hold needs
    a server built with clusters (``--features tls,cluster``): with
    another, these are skipped, unless ``DATABASE_TEST_CLUSTER`` is set."""

    source: Server
    destination: Server

    @classmethod
    def setUpClass(cls) -> None:
        cls.source = Server()
        cls.addClassCleanup(cls.source.stop)
        if not cluster_built(cls.source):
            raise unittest.SkipTest("the server was built without `cluster`")
        cls.destination = Server()
        cls.addClassCleanup(cls.destination.stop)

    def client(self, made: Client) -> Client:
        self.addCleanup(made.close)
        return made

    def code(self, expected: ErrorCode, call: Any, *args: Any) -> DbError:
        with self.assertRaises(DbError) as caught:
            call(*args)
        self.assertEqual(caught.exception.code, expected, caught.exception)
        return caught.exception

    def name(self) -> str:
        return f"t_{uuid.uuid4().hex[:12]}"

    def takes_writes_again(self, db: Client, id: int) -> None:
        """Waits for the server to see the holding connection close,
        which it does by itself: until then a write is refused."""
        deadline = time.monotonic() + 30
        while True:
            try:
                db.insert(Insert.into("events").set("id", id))
                return
            except DbError as e:
                self.assertEqual(e.code, ErrorCode.UNAVAILABLE)
                self.assertLess(time.monotonic(), deadline, "a database let go of takes writes again")

    def test_a_held_database_takes_no_writes_until_it_is_let_go(self) -> None:
        name = self.name()
        db = self.client(self.source.client(name))
        db.create_table(TableDef("events").column(ColumnDef("id", Type.INT)).primary_key(["id"]))
        db.insert(Insert.into("events").set("id", 1))
        admin = self.client(self.source.admin())
        held = admin.admin.hold(name)
        self.assertEqual(held.name, name)
        refused = self.code(ErrorCode.UNAVAILABLE, db.insert, Insert.into("events").set("id", 2))
        self.assertIn("moved", refused.message)
        self.code(ErrorCode.UNAVAILABLE, db.roles.create, "reader", "password")
        # Reads go on.
        self.assertEqual(db.query(Query.table("events").whole()).column(), [1])
        # One holder at a time, and only the administrator.
        other = self.client(self.source.admin())
        self.code(ErrorCode.UNAVAILABLE, other.admin.hold, name)
        self.code(ErrorCode.ACCESS_DENIED, db.admin.hold, name)
        self.code(ErrorCode.NOT_FOUND, admin.admin.hold, "nothing")

        held.release()
        self.takes_writes_again(db, 3)
        self.assertEqual(db.query(Query.table("events").whole()).column(), [1, 3])
        # Let go of, it is not dropped by what held it.
        self.code(ErrorCode.INVALID_REQUEST, held.drop_database)
        with other.admin.hold(name):
            self.code(ErrorCode.UNAVAILABLE, db.insert, Insert.into("events").set("id", 4))
        self.takes_writes_again(db, 4)

    def test_a_database_moves_with_everything_it_holds(self) -> None:
        source, destination = self.client(self.source.admin()), self.client(self.destination.admin())
        stays, name = self.name(), self.name()
        self.client(self.source.client(stays)).create_table(TableDef("events").column(ColumnDef("id", Type.INT)).primary_key(["id"]))
        shop = self.client(self.source.client(name))
        shop.create_table(TableDef("orders").column(ColumnDef("id", Type.INT).auto_increment()).column(ColumnDef("item", Type.TEXT)).primary_key(["id"]))
        for item in ["tea", "milk", "bread"]:
            shop.insert(Insert.into("orders").set("item", item))
        shop.delete(Delete.from_("orders").key([3]))
        shop.roles.create("reporting", "role-password")
        shop.roles.grant("reporting", Rights.READ, "orders")

        self.assertGreater(move_database(source, destination, name), 0)
        self.assertNotIn(name, source.admin.list_databases())
        self.assertIn(stays, source.admin.list_databases())
        self.assertIn(name, destination.admin.list_databases())
        # The client that was connected is told so, once.
        self.code(ErrorCode.UNAVAILABLE, shop.query, Query.table("orders").whole())
        self.code(ErrorCode.ACCESS_DENIED, shop.query, Query.table("orders").whole())
        moved = self.client(Client.connect(self.destination.config(name)))
        self.assertEqual(moved.query(Query.table("orders").whole()).column("item"), ["tea", "milk"])
        # The counter goes on from where it was, past the row deleted.
        self.assertEqual(moved.insert(Insert.into("orders").set("item", "jam").returning(["id"])).one()["id"], 4)
        # The role came too, with its password and its rights.
        reporting = self.client(Client.connect(dataclasses.replace(self.destination.config(name, "role-password"), role="reporting")))
        self.assertEqual(len(reporting.query(Query.table("orders").whole())), 3)
        self.code(ErrorCode.ACCESS_DENIED, reporting.insert, Insert.into("orders").set("item", "x"))

    def test_a_move_that_cannot_be_made_leaves_the_database_where_it_was(self) -> None:
        source, destination = self.client(self.source.admin()), self.client(self.destination.admin())
        name = self.name()
        shop = self.client(self.source.client(name))
        shop.create_table(TableDef("events").column(ColumnDef("id", Type.INT)).primary_key(["id"]))
        shop.insert(Insert.into("events").set("id", 1))
        there = self.client(self.destination.client(name))
        there.create_table(TableDef("events").column(ColumnDef("id", Type.INT)).primary_key(["id"]))
        there.insert(Insert.into("events").set("id", 99))

        # The destination has a database of that name: it is not replaced.
        refused = self.code(ErrorCode.ALREADY_EXISTS, move_database, source, destination, name)
        self.assertIn("nothing was moved", refused.message)
        self.code(ErrorCode.ALREADY_EXISTS, move_database, source, source, name)
        # A database the source does not have.
        self.code(ErrorCode.NOT_FOUND, move_database, source, destination, "nothing")
        # A database's own password moves nothing.
        self.code(ErrorCode.ACCESS_DENIED, move_database, shop, destination, f"{name}_mine")
        # Both are as they were, and the source takes writes.
        shop.insert(Insert.into("events").set("id", 2))
        self.assertEqual(shop.query(Query.table("events").whole()).column(), [1, 2])
        self.assertEqual(there.query(Query.table("events").whole()).column(), [99])

    def test_a_move_whose_connection_to_the_destination_is_lost_says_what_to_look_at(self) -> None:
        # R-O15: whether the restore's end reached the destination, which
        # then put the database in place, cannot be told from here, so the
        # error says what to look at. This one is cut before the end, and
        # the destination has none.
        source = self.client(self.source.admin())
        name = "shop"
        shop = self.client(self.source.client(name))
        shop.create_table(TableDef("events").column(ColumnDef("id", Type.INT)).column(ColumnDef("body", Type.TEXT).nullable()).primary_key(["id"]))
        insert = Insert.into("events").columns(["id", "body"])
        for id in range(100):
            insert = insert.values([id, "x" * 4000])
        shop.insert(insert)

        # The destination reached through a forwarder that cuts a
        # connection once it has carried 64 KiB to the server: part way
        # through the dump of 400 KB, and long after the greeting.
        listener = socket.create_server(("127.0.0.1", 0))
        self.addCleanup(listener.close)
        port = listener.getsockname()[1]

        def back(server: socket.socket, client: socket.socket) -> None:
            try:
                while True:
                    data = server.recv(8192)
                    if not data:
                        break
                    client.sendall(data)
            except OSError:
                pass

        def forward(client: socket.socket) -> None:
            try:
                server = socket.create_connection(("127.0.0.1", self.destination.port))
            except OSError:
                client.close()
                return
            threading.Thread(target=back, args=(server, client), daemon=True).start()
            carried = 0
            try:
                while carried < 64 << 10:
                    data = client.recv(8192)
                    if not data:
                        break
                    server.sendall(data)
                    carried += len(data)
            except OSError:
                pass
            # Both ways closed, as a network cut leaves them.
            for end in (client, server):
                try:
                    end.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass
                end.close()

        def accept() -> None:
            while True:
                try:
                    client, _ = listener.accept()
                except OSError:
                    return
                threading.Thread(target=forward, args=(client,), daemon=True).start()

        threading.Thread(target=accept, daemon=True).start()
        destination = self.client(Client.connect(dataclasses.replace(self.destination.config(), port=port)))

        lost = self.code(ErrorCode.CONNECTION, move_database, source, destination, name)
        self.assertTrue(lost.message.startswith("database 'shop' was not moved: the connection to the destination was lost ("), lost.message)
        self.assertTrue(lost.message.endswith("); it takes writes again here; if the destination now has 'shop' (`database list` there), drop it there"), lost.message)
        # It is here, taking writes once the source has seen the holding
        # connection close; and cut before its end, the restore kept
        # nothing there.
        self.takes_writes_again(shop, 100)
        self.assertEqual(len(shop.query(Query.table("events").whole()).column()), 101)
        self.assertNotIn(name, self.client(self.destination.admin()).admin.list_databases())

    def test_a_server_that_is_not_one_of_a_cluster_attaches_and_detaches_nothing(self) -> None:
        admin = self.client(self.source.admin())
        for call, args in ((admin.admin.attach, ("shop",)), (admin.admin.attach, ("shop", True)), (admin.admin.detach, ("shop",))):
            refused = self.code(ErrorCode.INVALID_REQUEST, call, *args)
            self.assertIn("DATABASE_CLUSTER", refused.message)


@unittest.skipIf(EMBEDDED, SERVER_ALONE)
class Sharded(unittest.TestCase):
    """A sharded database, on the one server of a cluster. It needs a
    server built with clusters, as a hold does: with another, this is
    skipped, unless ``DATABASE_TEST_CLUSTER`` is set."""

    def code(self, expected: ErrorCode, call: Any, *args: Any) -> DbError:
        with self.assertRaises(DbError) as caught:
            call(*args)
        self.assertEqual(caught.exception.code, expected, caught.exception)
        return caught.exception

    def test_a_sharded_database_is_one_database_to_whoever_connects_to_it(self) -> None:
        assert isinstance(server, Server)
        if not cluster_built(server):
            self.skipTest("the server was built without `cluster`")
        own = Server(cluster=True)
        self.addCleanup(own.stop)
        admin = own.admin()
        self.addCleanup(admin.close)
        admin.admin.create_sharded_database("shop", PASSWORD, 2)
        admin.admin.create_sharded_database_if_not_exists("shop", PASSWORD, 2)
        self.code(ErrorCode.ALREADY_EXISTS, admin.admin.create_sharded_database, "shop", PASSWORD, 2)
        # The shards of a database are a power of two.
        self.code(ErrorCode.INVALID_REQUEST, admin.admin.create_sharded_database, "other", PASSWORD, 3)
        self.assertEqual(admin.admin.list_databases(), ["shop"])
        shop = Client.connect(own.config("shop"))
        self.addCleanup(shop.close)

        # A table says how it is split, or it is not made.
        split = TableDef("orders").column(ColumnDef("customer", Type.INT)).column(ColumnDef("n", Type.INT)).column(ColumnDef("item", Type.INT)).primary_key(["customer", "n"])
        refused = self.code(ErrorCode.INVALID_REQUEST, shop.create_table, split)
        self.assertIn("how it is split", refused.message)
        shop.create_sharded_table(split, ["customer"])
        shop.create_reference_table(TableDef("items").column(ColumnDef("id", Type.INT)).column(ColumnDef("price", Type.INT)).primary_key(["id"]))
        self.code(ErrorCode.ALREADY_EXISTS, shop.create_sharded_table, split, ["customer"])
        self.assertEqual(sorted(table.name for table in shop.describe()), ["items", "orders"])

        shop.insert(Insert.into("items").columns(["id", "price"]).values([1, 5]).values([2, 7]))
        for customer in range(1, 21):
            self.assertEqual(shop.insert(Insert.into("orders").set("customer", customer).set("n", 1).set("item", 1)).affected, 1)
        # A query that names no shard key is answered by every shard, and
        # is ordered and cut over the rows of all of them.
        self.assertEqual(sorted(shop.query(Query.table("orders").planned()).column("customer")), list(range(1, 21)))
        last = shop.query(Query.table("orders").planned().order_by(col("customer").desc()).limit(3).columns(["customer"]))
        self.assertEqual(last.column("customer"), [20, 19, 18])
        # Each shard is a database of its own name. It has the reference
        # table whole, and the orders its hash gives it: customer 1's are
        # in the first shard of two, customer 2's in the second.
        held: List[List[int]] = []
        for n in range(2):
            shard = Client.connect(own.config(f"shop--{n}"))
            self.addCleanup(shard.close)
            self.assertEqual(shard.query(Query.table("items").planned()).column("price"), [5, 7])
            held.append(shard.query(Query.table("orders").planned()).column("customer"))
        self.assertIn(1, held[0])
        self.assertIn(2, held[1])
        self.assertEqual(sorted(held[0] + held[1]), list(range(1, 21)))

        def ordered(customer: int) -> Any:
            return shop.query_one(Query.table("orders").key([customer, 1]))["item"]

        def order(tx: Transaction, item: int) -> None:
            for customer in (1, 2):
                self.assertEqual(tx.update(Update.table("orders").key([customer, 1]).set("item", item)).affected, 1)

        # A transaction that writes in both shards commits in both.
        shop.transaction(lambda tx: order(tx, 2))
        self.assertEqual((ordered(1), ordered(2)), (2, 2))

        # And one that is given up leaves both as they were.
        def undone(tx: Transaction) -> None:
            order(tx, 1)
            self.assertEqual(tx.query_one(Query.table("orders").key([2, 1]))["item"], 1)
            raise RuntimeError("changed my mind")

        with self.assertRaises(RuntimeError):
            shop.transaction(undone)
        self.assertEqual((ordered(1), ordered(2)), (2, 2))

        # A transaction is the only writer of one shard, never of two:
        # ``exclusive`` and ``begin`` are refused the second, and what
        # they did in the first is undone with them.
        self.code(ErrorCode.SEVERAL_SHARDS, shop.exclusive, lambda tx: order(tx, 3))
        tx = shop.begin()
        tx.update(Update.table("orders").key([1, 1]).set("item", 3))
        self.code(ErrorCode.SEVERAL_SHARDS, tx.update, Update.table("orders").key([2, 1]).set("item", 3))
        tx.rollback()
        self.assertEqual((ordered(1), ordered(2)), (2, 2))
        # ``transaction`` that goes to be the only writer at once is
        # refused the same, and then commits beside the other writers.
        at_once = Client.connect(dataclasses.replace(own.config("shop"), optimistic_runs=0))
        self.addCleanup(at_once.close)
        runs: List[int] = []

        def counted(tx: Transaction) -> None:
            runs.append(len(runs))
            order(tx, 3)

        at_once.transaction(counted)
        self.assertEqual(runs, [0, 1])
        self.assertEqual((ordered(1), ordered(2)), (3, 3))

        # Dropped, its shards go with it.
        admin.admin.drop_database("shop")
        self.assertEqual(admin.admin.list_databases(), [])
        self.code(ErrorCode.ACCESS_DENIED, Client.connect, own.config("shop--0"))

    def test_a_statement_for_one_shard_is_sent_straight_to_it(self) -> None:
        assert isinstance(server, Server)
        if not cluster_built(server):
            self.skipTest("the server was built without `cluster`")
        own = Server(cluster=True)
        self.addCleanup(own.stop)
        admin = own.admin()
        self.addCleanup(admin.close)
        admin.admin.create_sharded_database("market", PASSWORD, 4)
        market = Client.connect(own.config("market"))
        self.addCleanup(market.close)
        market.create_sharded_table(TableDef("orders").column(ColumnDef("customer", Type.INT)).column(ColumnDef("n", Type.INT)).column(ColumnDef("item", Type.INT)).primary_key(["customer", "n"]), ["customer"])
        market.create_reference_table(TableDef("items").column(ColumnDef("id", Type.INT)).column(ColumnDef("price", Type.INT)).primary_key(["id"]))
        # The map and the tables are read with the first statement, this
        # write to a reference table, which then goes to the database.
        market.insert(Insert.into("items").set("id", 1).set("price", 10))

        # The database each statement is sent to: that of the connection
        # it is sent on.
        asked: List[str] = []
        acquire = connections.Pool.acquire

        def noted(pool: connections.Pool) -> connections.Lease:
            asked.append(pool.config.database)
            return acquire(pool)

        customers = range(1, 9)
        with mock.patch.object(connections.Pool, "acquire", noted):
            for customer in customers:
                market.insert(Insert.into("orders").set("customer", customer).set("n", 1).set("item", customer * 10))
            for customer in customers:
                self.assertEqual(market.query_one(Query.table("orders").key([customer, 1]))["item"], customer * 10)
            _, again = market.batch(Batch().add(Update.table("orders").key([1, 1]).set("item", 11)).add(Query.table("orders").key([1, 1])))
            self.assertEqual(again.one()["item"], 11)
        # None went to the database itself: each went to the shard that
        # holds its customer, customer 1's to shard 2 and customer 2's to
        # shard 1, as their hashes say.
        self.assertNotIn("market", asked)
        held: List[List[int]] = []
        for n in range(4):
            shard = Client.connect(own.config(f"market--{n}"))
            self.addCleanup(shard.close)
            held.append(shard.query(Query.table("orders").planned()).column("customer"))
            self.assertEqual(asked.count(f"market--{n}"), 2 * len(held[n]) + (1 in held[n]), held)
        self.assertEqual(sorted(sum(held, [])), list(customers))
        self.assertIn(1, held[2])
        self.assertIn(2, held[1])

        # A reference table is read on a shard, and so is a query whose
        # filter gives the shard key one value, on that value's shard, and
        # a transaction on its shard. A query that names no shard key goes
        # to the database itself.
        del asked[:]
        with mock.patch.object(connections.Pool, "acquire", noted):
            self.assertEqual(market.query_one(Query.table("items").key([1]))["price"], 10)
            self.assertEqual(market.query(Query.table("orders").planned().filter(col("customer").eq(3))).column("item"), [30])
            self.assertEqual(len(market.query(Query.table("orders").planned())), len(customers))
            market.transaction(lambda tx: tx.update(Update.table("orders").key([2, 1]).set("item", 21)))
        self.assertRegex(asked[0], r"^market--[0-3]$")
        third = next(n for n, customers_held in enumerate(held) if 3 in customers_held)
        # The transaction asks for a connection to the database, to find
        # it sharded, and gives it back unused.
        self.assertEqual(asked[1:], [f"market--{third}", "market", "market", "market--1"])
        self.assertEqual(market.query_one(Query.table("orders").key([2, 1]))["item"], 21)
        admin.admin.drop_database("market")

    def test_a_transaction_s_statements_go_straight_to_their_shards_and_it_commits_on_all_of_them_or_on_none(self) -> None:
        assert isinstance(server, Server)
        if not cluster_built(server):
            self.skipTest("the server was built without `cluster`")
        own = Server(cluster=True)
        self.addCleanup(own.stop)
        admin = own.admin()
        self.addCleanup(admin.close)
        admin.admin.create_sharded_database("bank", PASSWORD, 4)
        bank = Client.connect(own.config("bank"))
        self.addCleanup(bank.close)
        bank.create_sharded_table(TableDef("accounts").column(ColumnDef("id", Type.INT)).column(ColumnDef("balance", Type.INT)).primary_key(["id"]), ["id"])
        bank.create_reference_table(TableDef("items").column(ColumnDef("id", Type.INT)).column(ColumnDef("price", Type.INT)).primary_key(["id"]))
        bank.insert(Insert.into("items").set("id", 1).set("price", 5))
        # Accounts 1, 2 and 9 are in shards 2, 1 and 0 of the four.
        here, there, elsewhere = 1, 2, 9
        for id_ in (here, there, elsewhere):
            bank.insert(Insert.into("accounts").set("id", id_).set("balance", 100))

        def balance(db: Db, id_: int) -> int:
            value: int = db.query_one(Query.table("accounts").key([id_]))["balance"]
            return value

        def balances() -> Tuple[int, int]:
            return balance(bank, here), balance(bank, there)

        # Every request sent, by the database of the connection it is sent on.
        asked: List[str] = []
        acquire, send = connections.Pool.acquire, Conn.send

        def leased(pool: connections.Pool) -> connections.Lease:
            lease = acquire(pool)
            lease.conn._database = pool.config.database  # type: ignore[union-attr]
            return lease

        def sent(conn: Conn, request: ast.Request, deadline: Optional[float] = None) -> None:
            asked.append(getattr(conn, "_database", "?"))
            send(conn, request, deadline)

        def counted(work: Any) -> List[int]:
            del asked[:]
            with mock.patch.object(connections.Pool, "acquire", leased), mock.patch.object(Conn, "send", sent):
                work()
            return [asked.count(database) for database in ("bank", "bank--0", "bank--1", "bank--2")]

        # Read on two shards, written on two, committed on both. Each shard
        # is sent its statements alone, the first with the transaction's
        # beginning, and its seal; the database, the commit of the two.
        def move(tx: Transaction) -> int:
            from_, to = balance(tx, here), balance(tx, there)
            price: int = tx.query_one(Query.table("items").key([1]))["price"]
            tx.update(Update.table("accounts").key([here]).set("balance", from_ - price))
            tx.update(Update.table("accounts").key([there]).set("balance", to + price))
            # It reads its own writes on each shard, and one clock on both.
            self.assertEqual((balance(tx, here), balance(tx, there)), (95, 105))

            def clock(id_: int) -> Any:
                return tx.query_one(Query.table("accounts").key([id_]).select("at", now()))["at"]

            self.assertEqual(clock(here), clock(there))
            return price

        moved: List[int] = []
        # Shard 2: begin with a read, the item, an update, a read, the
        # clock, the seal. Shard 1: begin with a read, an update, a read,
        # the clock, the seal. The database: the commit.
        self.assertEqual(counted(lambda: moved.append(bank.transaction(move))), [1, 0, 5, 6])
        self.assertEqual((moved, balances()), ([5], (95, 105)))

        # What it read on one shard is changed by another's commit before
        # it commits: it conflicts as a whole, and its write on the other
        # shard is not made.
        tx = bank.begin_optimistic()
        seen = balance(tx, there)
        tx.update(Update.table("accounts").key([here]).set("balance", seen + 1000))
        bank.update(Update.table("accounts").key([there]).set("balance", 0))
        self.code(ErrorCode.CONFLICT, tx.commit)
        self.assertEqual(balances(), (95, 0))

        # Rolled back, it leaves nothing on any shard, and the database
        # itself is asked nothing.
        def rolled_back() -> None:
            tx = bank.begin_optimistic()
            tx.update(Update.table("accounts").key([here]).set("balance", 1))
            tx.update(Update.table("accounts").key([there]).set("balance", 1))
            tx.rollback()

        self.assertEqual(counted(rolled_back), [0, 0, 2, 2])
        self.assertEqual(balances(), (95, 0))
        # A savepoint stands on every shard it comes to, before and after.
        tx = bank.begin_optimistic()
        tx.update(Update.table("accounts").key([here]).set("balance", 96))
        tx.savepoint("s")
        tx.update(Update.table("accounts").key([here]).set("balance", 1))
        tx.update(Update.table("accounts").key([there]).set("balance", 1))
        tx.rollback_to("s")
        tx.update(Update.table("accounts").key([there]).set("balance", 2))
        tx.commit()
        self.assertEqual(balances(), (96, 2))

        # On one shard it is that shard's transaction, of any kind, and the
        # database itself hears nothing of it.
        def one_shard() -> None:
            bank.transaction(lambda tx: tx.update(Update.table("accounts").key([elsewhere]).set("balance", col("balance") + 1)))
            bank.exclusive(lambda tx: tx.update(Update.table("accounts").key([elsewhere]).set("balance", col("balance") + 1)))

        self.assertEqual(counted(one_shard), [0, 4, 0, 0])
        self.assertEqual(balance(bank, elsewhere), 102)
        # The only writer of one shard is not the only writer of two.
        tx = bank.begin()
        tx.update(Update.table("accounts").key([here]).set("balance", 7))
        refused = self.code(ErrorCode.SEVERAL_SHARDS, tx.update, Update.table("accounts").key([there]).set("balance", 7))
        self.assertIn("one shard", refused.message)
        # Committed regardless, nothing of it takes effect.
        self.code(ErrorCode.TRANSACTION_ABORTED, tx.commit)
        self.assertEqual(balance(bank, here), 96)
        # A statement inside a transaction says which shard it is for.
        tx = bank.begin_optimistic()
        refused = self.code(ErrorCode.INVALID_REQUEST, tx.update, Update.table("accounts").planned().filter(col("balance").gt(0)).set("balance", 0))
        self.assertIn("names the shard key", refused.message)
        tx.rollback()
        # After a statement that failed, only a rollback is left, and a
        # commit commits nothing.
        tx = bank.begin_optimistic()
        tx.update(Update.table("accounts").key([here]).set("balance", 1))
        tx.update(Update.table("accounts").key([there]).set("balance", 1))
        self.code(ErrorCode.UNIQUE_VIOLATION, tx.insert, Insert.into("accounts").set("id", there).set("balance", 1))
        self.code(ErrorCode.TRANSACTION_ABORTED, tx.update, Update.table("accounts").key([here]).set("balance", 2))
        self.code(ErrorCode.TRANSACTION_ABORTED, tx.commit)
        self.assertEqual((*balances(), balance(bank, elsewhere)), (96, 2, 102))
        # One that only reads reads each shard as it was when it came to
        # it, and a statement of it that is refused leaves it reading.
        tx = bank.begin_read()
        self.assertEqual(balance(tx, here), 96)
        bank.update(Update.table("accounts").key([here]).set("balance", 97))
        self.assertEqual(balance(tx, here), 96)
        with self.assertRaises(DbError):
            tx.update(Update.table("accounts").key([here]).set("balance", 1))
        self.assertEqual(balance(tx, there), 2)
        tx.commit()

        # No shard was left holding the rows: the next transaction on them
        # commits at once.
        def last(tx: Transaction) -> None:
            tx.update(Update.table("accounts").key([here]).set("balance", 90))
            tx.update(Update.table("accounts").key([there]).set("balance", 10))

        bank.transaction(last)
        self.assertEqual(balances(), (90, 10))
        admin.admin.drop_database("bank")


@unittest.skipIf(EMBEDDED, SERVER_ALONE)
class OverASocket(unittest.TestCase):
    def test_a_client_on_the_servers_host_connects_through_its_socket(self) -> None:
        own = Server(socket=True)
        self.addCleanup(own.stop)
        assert own.socket is not None
        own.client("shop").close()
        db = Client.connect(f"database://shop:{PASSWORD}@localhost?socket={quote(own.socket, safe='')}&pool=1")
        self.addCleanup(db.close)
        db.create_table(TableDef("notes").column(ColumnDef("id", Type.INT)).primary_key(["id"]))
        db.insert(Insert.into("notes").set("id", 1))
        conn = db._pool._idle[0]
        self.assertEqual(conn.sock.family, socket.AF_UNIX)  # type: ignore[union-attr]
        # The host and port are not used: there is nothing at these.
        by_config = Client.connect(Config("nowhere.invalid", 1, "shop", PASSWORD, socket=own.socket))
        self.addCleanup(by_config.close)
        self.assertEqual(by_config.query(Query.table("notes").whole()).column(), [1])

        missing = os.path.join(own.dir, "nothing.sock")
        refused = self.code(ErrorCode.CONNECTION, Config("localhost", own.port, "shop", PASSWORD, socket=missing))
        self.assertIn(f"cannot reach the database at {missing}", refused.message)
        # A socket is never encrypted: asked for both, the client sends
        # nothing, and reads no certificate for it.
        tls = Tls(ca=os.path.join(own.dir, "no-such-ca.pem"))
        both = self.code(ErrorCode.INVALID_REQUEST, Config("localhost", own.port, "shop", PASSWORD, socket=own.socket, tls=tls))
        self.assertIn("not encrypted", both.message)

    def code(self, expected: ErrorCode, config: Config) -> DbError:
        with self.assertRaises(DbError) as caught:
            Client.connect(config).close()
        self.assertEqual(caught.exception.code, expected, caught.exception)
        return caught.exception


@unittest.skipIf(EMBEDDED, SERVER_ALONE)
class Restarts(unittest.TestCase):
    def test_a_pooled_connection_from_before_a_restart_is_replaced(self) -> None:
        own = Server()
        self.addCleanup(own.stop)
        db = own.client("kept")
        self.addCleanup(db.close)
        db.create_table(TableDef("t").column(ColumnDef("id", Type.INT)).primary_key(["id"]))
        db.insert(Insert.into("t").set("id", 1))
        own.restart()
        # The pooled connection is dead, and a client cannot know before
        # it tries: that request fails, and the next has a new connection.
        with self.assertRaises(DbError) as caught:
            db.ping()
        self.assertEqual(caught.exception.code, ErrorCode.CONNECTION)
        self.assertEqual(db.query(Query.table("t").whole()).column(), [1])
        # A connection that has sat idle is tried with a ping first, so
        # its caller sees nothing of the restart.
        own.restart()
        for conn in db._pool._idle:
            conn.last_used -= 60
        self.assertEqual(db.query(Query.table("t").whole()).column(), [1])

    def test_a_client_whose_database_is_gone_from_the_server_finds_the_one_that_is_there_next(self) -> None:
        # What a database moved to another server looks like to a client
        # that goes by its name: the server it was on answers
        # ``Unavailable``, and the next connection leads to where the
        # database now is.
        own = Server()
        self.addCleanup(own.stop)
        db = own.client("moved", pool_size=1)
        self.addCleanup(db.close)
        admin = own.admin()
        self.addCleanup(admin.close)
        table = TableDef("t").column(ColumnDef("id", Type.INT)).primary_key(["id"])
        db.create_table(table)
        db.insert(Insert.into("t").set("id", 1))
        admin.admin.drop_database("moved")
        admin.admin.create_database("moved", PASSWORD)
        # The connection it had is told so once, and is not kept.
        with self.assertRaises(DbError) as caught:
            db.query(Query.table("t").whole())
        self.assertEqual(caught.exception.code, ErrorCode.UNAVAILABLE)
        db.create_table(table)
        db.insert(Insert.into("t").set("id", 2))
        self.assertEqual(db.query(Query.table("t").whole()).column(), [2])


#: The extensions of a server's certificate made for a test, and of an
#: authority's.
LEAF = "subjectAltName=DNS:localhost,IP:127.0.0.1\nbasicConstraints=CA:FALSE\nsubjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid\n"
AUTHORITY = "basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\nsubjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid\n"


class Made:
    """Certificates made with openssl for one test, in a directory of their
    own that goes with it, each with exactly the extensions asked for."""

    def __init__(self, test: unittest.TestCase) -> None:
        openssl = shutil.which("openssl")
        if openssl is None:
            test.skipTest("no openssl to make the certificates with")
        # OpenSSL 3 or later: LibreSSL (macOS's openssl) and OpenSSL 1 do
        # not take what these are made with.
        version = subprocess.run([openssl, "version"], capture_output=True, text=True).stdout.strip()
        if not re.match(r"OpenSSL [3-9]\.", version):
            test.skipTest(f"the certificates are made with OpenSSL 3 or later, not {version}")
        self.openssl = openssl
        self.test = test
        self.dir = tempfile.mkdtemp(prefix="database-python-certificates-")
        test.addCleanup(shutil.rmtree, self.dir, True)
        self.keys: Dict[str, str] = {}
        self.serials: Dict[str, int] = {}
        self.next_serial = 100

    def path(self, name: str) -> str:
        return os.path.join(self.dir, name)

    def run(self, *arguments: str) -> str:
        return subprocess.run([self.openssl, *arguments], cwd=self.dir, check=True, capture_output=True, text=True).stdout

    def write(self, name: str, content: bytes) -> str:
        with open(self.path(name), "wb") as f:
            f.write(content)
        return self.path(name)

    def key(self, name: str, kind: str = "P-256") -> None:
        """A key in ``name.key``: of the curve ``kind`` (``P-256``,
        ``P-384``, ``P-521``), its public point written ``compressed`` or
        ``hybrid`` where that follows (``P-256-hybrid``), of RSA of
        ``RSA-<bits>``, its public exponent ``<e>`` where ``-e<e>``
        follows, of RSA-PSS (``RSA-PSS``), of ``ED25519`` or of
        ``ED448``."""
        written = None
        if kind.startswith("P-"):
            curve, _, written = kind[:5], kind[5:6], kind[6:] or None
            how = ["-algorithm", "EC", "-pkeyopt", f"ec_paramgen_curve:{curve}"]
        elif kind.startswith("RSA-") and kind != "RSA-PSS":
            bits, _, exponent = kind[4:].partition("-e")
            how = ["-algorithm", "RSA", "-pkeyopt", f"rsa_keygen_bits:{bits}", *(["-pkeyopt", f"rsa_keygen_pubexp:{exponent}"] if exponent else [])]
        else:
            how = ["-algorithm", kind]
        self.run("genpkey", *how, "-out", f"{name}.key")
        if written is not None:
            self.run("ec", "-in", f"{name}.key", "-conv_form", written, "-out", f"{name}.key")

    def certificate(self, name: str, subject: str, extensions: Optional[str], key: Optional[str] = None, issuer: Optional[str] = None, serial: Optional[int] = None, days: int = 3650, signing: Sequence[str] = ()) -> None:
        """``name.pem`` for the key ``key`` (a new one, ``name.key``,
        where none is named), signed by the certificate made as ``issuer``
        or by its own key, with the options ``signing`` (a digest, how to
        pad); of version 1 where ``extensions`` is ``None``."""
        if key is None:
            self.key(name)
            key = name
        elif key != name:
            shutil.copy(self.path(f"{key}.key"), self.path(f"{name}.key"))
        self.keys[name] = key
        if serial is None:
            serial = self.next_serial
            self.next_serial += 1
        self.serials[name] = serial
        extended: List[str] = []
        if extensions is not None:
            with open(self.path(f"{name}.ext"), "w") as f:
                f.write(extensions)
            extended = ["-extfile", f"{name}.ext"]
        self.run("req", "-new", "-key", f"{key}.key", "-subj", subject, "-out", f"{name}.csr")
        if days < 0:
            self.expired(name, key, issuer, serial, extended, signing)
            return
        signer = ["-signkey", f"{key}.key"] if issuer is None else ["-CA", f"{issuer}.pem", "-CAkey", f"{self.keys[issuer]}.key"]
        self.run("x509", "-req", "-in", f"{name}.csr", *signer, "-set_serial", str(serial), "-days", str(days), *extended, *signing, "-out", f"{name}.pem")
        if extensions is None and not self.of_version_1(name):
            # OpenSSL 3.2 and later make every certificate of ``x509``
            # one of version 3, with key identifiers; ``req -x509v1``,
            # which they add, makes one of version 1.
            with open(self.path("version-1.cnf"), "w") as f:
                f.write("[req]\ndistinguished_name = dn\n[dn]\n")
            signer = ["-key", f"{key}.key"] if issuer is None else ["-CA", f"{issuer}.pem", "-CAkey", f"{self.keys[issuer]}.key"]
            self.run("req", "-x509", "-x509v1", "-config", "version-1.cnf", "-in", f"{name}.csr", *signer, "-set_serial", str(serial), "-days", str(days), *signing, "-out", f"{name}.pem")
            if not self.of_version_1(name):
                raise AssertionError(f"{name} is not of version 1")

    def of_version_1(self, name: str) -> bool:
        """Whether ``name.pem`` is of version 1."""
        return "Version: 1 (0x0)" in self.run("x509", "-in", f"{name}.pem", "-noout", "-text")

    def expired(self, name: str, key: str, issuer: Optional[str], serial: int, extended: List[str], signing: Sequence[str]) -> None:
        """``name.csr`` signed valid from two days ago to a day ago.
        ``openssl x509`` takes ``-days -1`` in OpenSSL 3.0 but newer
        versions refuse it, and 3.0 takes no start date there; ``openssl
        ca`` takes both dates in each."""
        if signing or not extended:
            raise ValueError(f"{name}: an expired certificate has extensions and is signed with SHA-256 only")
        with open(self.path(f"{name}.ca"), "w") as f:
            f.write(f"[ca]\ndefault_ca = d\n[d]\ndatabase = {name}.index\nserial = {name}.serial\nnew_certs_dir = .\nunique_subject = no\npolicy = p\n[p]\ncommonName = optional\n")
        with open(self.path(f"{name}.index"), "w"):
            pass
        with open(self.path(f"{name}.serial"), "w") as f:
            f.write(f"{serial:02x}\n")
        signer = ["-selfsign", "-keyfile", f"{key}.key"] if issuer is None else ["-cert", f"{issuer}.pem", "-keyfile", f"{self.keys[issuer]}.key"]
        now = dt.datetime.now(dt.timezone.utc)
        start, end = ((now - dt.timedelta(days=days)).strftime("%Y%m%d%H%M%SZ") for days in (2, 1))
        self.run("ca", "-batch", "-notext", "-preserveDN", "-config", f"{name}.ca", "-in", f"{name}.csr", *signer, "-md", "sha256", "-startdate", start, "-enddate", end, *extended, "-out", f"{name}.pem")

    def chain(self, name: str, *certificates: str) -> None:
        """``name.pem``, the certificates in this order, and ``name.key``,
        the first one's key: what a server is started with."""
        content = []
        for certificate in certificates:
            with open(self.path(f"{certificate}.pem"), "rb") as f:
                content.append(f.read())
        self.write(f"{name}.pem", b"".join(content))
        shutil.copy(self.path(f"{certificates[0]}.key"), self.path(f"{name}.key"))

    def key_id(self, name: str) -> str:
        """The subject key identifier OpenSSL gives the key ``name.key``,
        in hexadecimal."""
        self.run("req", "-new", "-x509", "-key", f"{self.keys.get(name, name)}.key", "-subj", "/CN=key-id", "-days", "1", "-addext", "subjectKeyIdentifier=hash", "-out", f"{name}-key-id.pem")
        shown = self.run("x509", "-in", f"{name}-key-id.pem", "-noout", "-ext", "subjectKeyIdentifier")
        return shown.splitlines()[-1].strip().replace(":", "")

    def rename_algorithm(self, name: str, issuer: str) -> None:
        """``name.pem``, which ``issuer`` (of RSA) signed with
        sha256WithRSAEncryption and its NULL parameters, signed again with
        the same, its signed part naming the algorithm with no parameters."""

        def element(content: bytes, tag: int = 0x30) -> bytes:
            size = len(content).to_bytes(2, "big")
            return bytes([tag, 0x82]) + size + content

        with open(self.path(f"{name}.pem")) as f:
            der = ssl.PEM_cert_to_DER_cert(f.read())
        # The certificate's header and the signed part's are four bytes long.
        signed_part = der[4 : 8 + int.from_bytes(der[6:8], "big")]
        named = bytes.fromhex("300d06092a864886f70d01010b0500")
        renamed = element(signed_part[4:].replace(named, bytes.fromhex("300b06092a864886f70d01010b"), 1))
        self.write(f"{name}.tbs", renamed)
        self.run("dgst", "-sha256", "-sign", f"{self.keys[issuer]}.key", "-out", f"{name}.sig", f"{name}.tbs")
        with open(self.path(f"{name}.sig"), "rb") as f:
            signature = f.read()
        self.write(f"{name}.pem", ssl.DER_cert_to_PEM_cert(element(renamed + named + element(b"\x00" + signature, 0x03))).encode())

    def pad_exponent(self, name: str, issuer: str, padded: bool) -> None:
        """``name.pem``, of an RSA key with the exponent 65537, signed
        again by ``issuer`` (of EC) with ECDSA and SHA-256, as it was, its
        key's exponent written where ``padded`` with a needless leading
        zero (``02 04 00 01 00 01``): the same key, only its encoding
        differs."""

        def element(tag: int, content: bytes) -> bytes:
            size = len(content)
            return (bytes([tag, size]) if size < 0x80 else bytes([tag, 0x82]) + size.to_bytes(2, "big")) + content

        with open(self.path(f"{name}.pem")) as f:
            der = ssl.PEM_cert_to_DER_cert(f.read())
        read = _Certificate.read(der)
        assert read is not None and read.public_key.endswith(bytes.fromhex("0203010001"))
        modulus = _element(read.public_key, _element(read.public_key, 0)[1])
        exponent = bytes.fromhex("020400010001" if padded else "0203010001")
        key_info = element(0x30, read.key_algorithm + element(0x03, b"\x00" + element(0x30, read.public_key[modulus[0] : modulus[2]] + exponent)))
        signed_part = _element(der, _element(der, 0)[1])
        algorithm = _element(der, signed_part[2])
        signed = element(0x30, der[signed_part[1] : signed_part[2]].replace(read.key_info, key_info, 1))
        self.write(f"{name}.tbs", signed)
        self.run("dgst", "-sha256", "-sign", f"{self.keys[issuer]}.key", "-out", f"{name}.sig", f"{name}.tbs")
        with open(self.path(f"{name}.sig"), "rb") as made:
            signature = made.read()
        self.write(f"{name}.pem", ssl.DER_cert_to_PEM_cert(element(0x30, signed + der[algorithm[0] : algorithm[2]] + element(0x03, b"\x00" + signature))).encode())

    def serial_of(self, name: str) -> int:
        return int(self.serials[name])

    def server(self, name: str) -> Server:
        """A server, requiring TLS, of ``name.pem`` and ``name.key``."""
        to = Server("required", certificate=self.path(name))
        self.test.addCleanup(to.stop)
        to.client("test").close()
        return to


@unittest.skipIf(EMBEDDED, SERVER_ALONE)
class OverTls(unittest.TestCase):
    """Against a server that serves nothing in the clear, one that serves
    both, and the shared one, which serves no TLS."""

    required: Server
    optional: Server

    #: Servers of certificates an intermediate authority signed, which
    #: ``chain-ca.pem`` signed: one for the names ``server.pem`` is for,
    #: one with a common name and no other name, and one only for
    #: ``d*.example.test``.
    chained: Server
    common_name: Server
    partial_wildcard: Server

    @classmethod
    def setUpClass(cls) -> None:
        cls.required = Server("required")
        cls.addClassCleanup(cls.required.stop)
        cls.optional = Server("optional")
        cls.addClassCleanup(cls.optional.stop)
        cls.chained = Server("required", certificate="intermediate")
        cls.addClassCleanup(cls.chained.stop)
        cls.common_name = Server("required", certificate="common-name")
        cls.addClassCleanup(cls.common_name.stop)
        cls.partial_wildcard = Server("required", certificate="partial-wildcard")
        cls.addClassCleanup(cls.partial_wildcard.stop)
        for own in (cls.required, cls.optional, cls.chained, cls.common_name, cls.partial_wildcard):
            own.client("test").close()

    def connect(self, target: Any) -> Client:
        db = Client.connect(target)
        self.addCleanup(db.close)
        return db

    def code(self, expected: ErrorCode, target: Any) -> DbError:
        with self.assertRaises(DbError) as caught:
            Client.connect(target).close()
        self.assertEqual(caught.exception.code, expected, caught.exception)
        return caught.exception

    @staticmethod
    def url(to: Server, host: str, settings: str) -> str:
        return f"database://test:{PASSWORD}@{host}:{to.port}?{settings}"

    ca = "tls_ca=" + quote(fixture("ca.pem"), safe="")

    # R-O12: everything a connection does, it does under TLS.
    def test_a_client_that_verifies_the_server_runs_its_statements_under_tls(self) -> None:
        db = self.connect(self.url(self.required, "localhost", self.ca))
        db.create_table(TableDef("notes").column(ColumnDef("id", Type.INT)).column(ColumnDef("body", Type.TEXT)).primary_key(["id"]))
        # A result of several frames, each far larger than a TLS record,
        # and requests as large.
        body = "y" * 500_000
        for n in range(12):
            db.insert(Insert.into("notes").set("id", n).set("body", f"{n}:{body}"))
        rows = db.query(Query.table("notes").whole())
        self.assertEqual(len(rows), 12)
        self.assertTrue(all(row["body"] == f"{row['id']}:{body}" for row in rows))

        def shorten(tx: Transaction) -> None:
            kept = tx.query_one(Query.table("notes").key([3]))["body"]
            tx.update(Update.table("notes").key([3]).set("body", kept[:4] + "!"))

        db.transaction(shorten)
        self.assertEqual(db.query_one(Query.table("notes").key([3]))["body"], "3:yy!")

        conn = Conn(self.required.config("test"))
        self.addCleanup(conn.close)
        self.assertIsInstance(conn.sock, ssl.SSLSocket)
        conn.send(codec.request(codec.QUERY, Query.table("notes").whole().spec))
        frames: List[Any] = []
        while not frames or frames[-1].more:
            frames.append(conn.receive())
        conn.settle()
        self.assertGreater(len(frames), 1)

        # The certificate carries the loopback address too, and a name
        # the host is not reached by can be given.
        by_address = self.connect(self.url(self.required, "127.0.0.1", self.ca))
        self.assertEqual(len(by_address.query(Query.table("notes").key([3]))), 1)
        by_name = self.connect(self.url(self.required, "127.0.0.1", self.ca + "&tls_name=database.test"))
        self.assertEqual(len(by_name.query(Query.table("notes").key([3]))), 1)
        by_named_address = dataclasses.replace(self.required.config("test"), host="localhost", tls=Tls(ca=fixture("ca.pem"), name="::1"))
        self.assertEqual(len(self.connect(by_named_address).query(Query.table("notes").key([3]))), 1)

    def test_a_client_that_trusts_one_certificate_takes_that_one_and_no_other(self) -> None:
        exactly = "tls_cert=" + quote(fixture("server.pem"), safe="")
        # Neither the name nor the authority is checked: the certificate is.
        db = self.connect(self.url(self.required, "127.0.0.1", exactly + "&tls_name=not-in-the-certificate.test"))
        db.ping()
        self.assertIsInstance(db._pool._idle[0].sock, ssl.SSLSocket)
        self.connect(dataclasses.replace(self.optional.config("test"), tls=Tls(cert=fixture("server.pem")))).ping()
        # Another certificate is refused: one the same authority signed
        # for the same names, one of a stranger, and the authority's own.
        for other in ("renewed.pem", "stranger.pem", "ca.pem"):
            with self.subTest(certificate=other):
                refused = self.code(ErrorCode.CONNECTION, self.url(self.required, "localhost", "tls_cert=" + quote(fixture(other), safe="")))
                self.assertRegex(refused.message, f"the TLS handshake with the database at localhost:{self.required.port} failed: its certificate is not the one in .*{other}")
        unread = self.code(ErrorCode.CONNECTION, self.url(self.required, "localhost", "tls_cert=%2Fnowhere%2Fserver.pem"))
        self.assertRegex(unread.message, "TLS cannot be set up: /nowhere/server.pem: .")
        none = self.code(ErrorCode.CONNECTION, self.url(self.required, "localhost", "tls_cert=" + quote(fixture("server.key"), safe="")))
        self.assertRegex(none.message, r"^TLS cannot be set up: .*server\.key holds no certificate$")
        both = self.code(ErrorCode.INVALID_REQUEST, dataclasses.replace(self.required.config("test"), tls=Tls(ca=fixture("ca.pem"), cert=fixture("server.pem"))))
        self.assertIn("not both", both.message)

    # R-O12: each certificate of tls_ca is trusted as the issuer of one in
    # the chain the server presents, as the server's own client trusts it:
    # an intermediate authority alone is enough, and the server's own
    # certificate, which it did not issue itself, vouches for nothing.
    def test_an_authority_is_trusted_as_the_issuer_of_a_certificate(self) -> None:
        # The intermediate, or its own authority.
        for authority in ("intermediate-ca.pem", "chain-ca.pem"):
            with self.subTest(authority=authority):
                self.connect(self.url(self.chained, "localhost", "tls_ca=" + quote(fixture(authority), safe=""))).ping()
        for to, authority in [(self.required, "server.pem"), (self.chained, "ca.pem")]:
            with self.subTest(certificate=to.certificate, authority=authority):
                refused = self.code(ErrorCode.CONNECTION, self.url(to, "localhost", "tls_ca=" + quote(fixture(authority), safe="")))
                self.assertRegex(refused.message, f"^the TLS handshake with the database at localhost:{to.port} failed: .")
        # The server's own certificate alone, the first of its file, is
        # refused also where the server sends its intermediate beside it,
        # which no certificate of the file issued. Beside the authority
        # that issued it, or beside the intermediate's own authority, it is
        # taken: the server's own certificate in the file changes nothing.
        # Python 3.9 shows no verified chain, and cannot tell a certificate
        # taken alone from one verified up to its issuer: it refuses each
        # file that holds the server's own certificate (README).
        leaf = self.read(fixture("intermediate.pem")).split(b"-----END CERTIFICATE-----")[0] + b"-----END CERTIFICATE-----\n"
        alone = self.file("leaf.pem", leaf)
        refused = self.code(ErrorCode.CONNECTION, self.url(self.chained, "localhost", "tls_ca=" + quote(alone, safe="")))
        self.assertRegex(refused.message, f"^the TLS handshake with the database at localhost:{self.chained.port} failed: .")
        beside = [
            (self.required, self.file("both.pem", self.read(fixture("server.pem")) + self.read(fixture("ca.pem")))),
            (self.chained, fixture("intermediate.pem")),
            (self.chained, self.file("leaf-chain.pem", leaf + self.read(fixture("chain-ca.pem")))),
        ]
        for to, path in beside:
            with self.subTest(beside=path):
                url = self.url(to, "localhost", "tls_ca=" + quote(path, safe=""))
                if sys.version_info >= (3, 10):
                    self.connect(url).ping()
                else:
                    refused = self.code(ErrorCode.CONNECTION, url)
                    self.assertEqual(refused.message, f"the TLS handshake with the database at localhost:{to.port} failed: certificate verify failed: no authority in {path} issued its certificate")
        # Nor is one taken that names no key identifiers to tell its
        # issuer by: its issuer's name is not its own.
        made = Made(self)
        made.certificate("root", "/CN=root.test", AUTHORITY)
        made.certificate("leaf", "/CN=leaf.test", LEAF.replace("subjectKeyIdentifier=hash", "subjectKeyIdentifier=none").replace("authorityKeyIdentifier=keyid", "authorityKeyIdentifier=none"), issuer="root")
        to = made.server("leaf")
        refused = self.code(ErrorCode.CONNECTION, self.url(to, "localhost", "tls_ca=" + quote(made.path("leaf.pem"), safe="")))
        self.assertEqual(refused.message, f"the TLS handshake with the database at localhost:{to.port} failed: certificate verify failed: no authority in {made.path('leaf.pem')} issued its certificate")

    # R-O12: a certificate is for the names and addresses of its subject
    # alternative names, never for its common name, and a wildcard is a
    # whole label.
    def test_a_name_is_matched_with_the_alternative_names_alone(self) -> None:
        chain = "tls_ca=" + quote(fixture("chain-ca.pem"), safe="")
        refused = self.code(ErrorCode.CONNECTION, self.url(self.common_name, "127.0.0.1", chain + "&tls_name=database.test"))
        self.assertRegex(refused.message, f"^the TLS handshake with the database at 127.0.0.1:{self.common_name.port} failed: .")
        # Trusted exactly, it is taken, since no name is checked then.
        self.connect(self.url(self.common_name, "127.0.0.1", "tls_cert=" + quote(fixture("common-name.pem"), safe=""))).ping()
        for name in ("db.example.test", "d.example.test", "a.db.example.test"):
            with self.subTest(name=name):
                refused = self.code(ErrorCode.CONNECTION, self.url(self.partial_wildcard, "127.0.0.1", chain + "&tls_name=" + name))
                self.assertRegex(refused.message, f"^the TLS handshake with the database at 127.0.0.1:{self.partial_wildcard.port} failed: .")

    # R-O12: a file may hold other blocks than certificates, a private key
    # among them, and text of any kind between them: only its certificates
    # are read.
    def test_only_the_certificates_of_a_file_are_read(self) -> None:
        note = "Schlüssel und Zertifikat, \u00e9t\u00e9 2026\n".encode("utf-8") + b"\xff\xfe not text at all\n"
        exactly = self.file("exactly.pem", note + self.read(fixture("intermediate.key")) + note + self.read(fixture("intermediate.pem")) + note)
        self.connect(self.url(self.chained, "127.0.0.1", "tls_cert=" + quote(exactly, safe="") + "&tls_name=elsewhere.test")).ping()
        authority = self.file("authority.pem", note + self.read(fixture("intermediate.key")) + self.read(fixture("chain-ca.pem")) + note)
        self.connect(self.url(self.chained, "localhost", "tls_ca=" + quote(authority, safe=""))).ping()
        for setting in ("tls_cert", "tls_ca"):
            with self.subTest(setting=setting):
                keyed = self.file("key.pem", note + self.read(fixture("intermediate.key")))
                none = self.code(ErrorCode.CONNECTION, self.url(self.chained, "localhost", f"{setting}=" + quote(keyed, safe="")))
                self.assertEqual(none.message, f"TLS cannot be set up: {keyed} holds no certificate")

    # R-O12: a certificate of tls_ca, or of the system's authorities, that
    # names itself as its issuer is its own authority only where its own
    # key signed it, as the server's own client takes one. Signed by
    # another key under the same name it is refused: with key identifiers
    # that differ, with none, with key identifiers that agree but an
    # authority key identifier whose serial number or issuer's name is not
    # its own, and with a signature of another kind than its key's. Python
    # 3.9, which shows no verified chain, takes the system's as they are
    # (README).
    def test_a_certificate_that_names_itself_its_issuer_vouches_for_itself_only_if_it_signed_itself(self) -> None:
        made = Made(self)
        subject = "/CN=self-issued.test"
        made.certificate("self-signed", subject, LEAF)
        for key in ("own", "other"):
            made.key(key)
        made.key("rsa", "RSA-2048")
        made.certificate("other", subject, AUTHORITY, key="other")
        made.certificate("rsa", subject, AUTHORITY, key="rsa")
        own = made.key_id("own")
        # Another key's certificates whose key identifier is the server's,
        # one of serial number 99 under the server's name, and one under
        # the server's name and serial number that another name issued.
        made.certificate("other-as-own", subject, AUTHORITY.replace("subjectKeyIdentifier=hash", f"subjectKeyIdentifier={own}"), key="other", serial=99)
        made.certificate("elsewhere", "/CN=elsewhere.test", AUTHORITY)
        made.certificate("other-as-own-elsewhere", subject, AUTHORITY.replace("subjectKeyIdentifier=hash", f"subjectKeyIdentifier={own}"), key="other", issuer="elsewhere", serial=8)
        with_akid = LEAF.replace("authorityKeyIdentifier=keyid", "authorityKeyIdentifier=keyid:always,issuer:always")
        shapes = [
            ("key-ids", "other", LEAF, None),
            ("no-key-ids", "other", LEAF.replace("subjectKeyIdentifier=hash", "subjectKeyIdentifier=none").replace("authorityKeyIdentifier=keyid", "authorityKeyIdentifier=none"), None),
            ("signed-with-rsa", "rsa", LEAF.replace("subjectKeyIdentifier=hash", "subjectKeyIdentifier=none").replace("authorityKeyIdentifier=keyid", "authorityKeyIdentifier=none"), None),
            ("another-serial", "other-as-own", with_akid, 8),
            ("another-issuer-name", "other-as-own-elsewhere", with_akid, 8),
        ]
        for name, issuer, extensions, serial in shapes:
            made.certificate(name, subject, extensions, key="own", issuer=issuer, serial=serial)
        for name, taken in [("self-signed", True)] + [(shape[0], False) for shape in shapes]:
            to = made.server(name)
            hows = [("tls_ca", "tls_ca=" + quote(made.path(f"{name}.pem"), safe=""), {}, f"in {made.path(name + '.pem')}")]
            if sys.version_info >= (3, 10):
                # The system's authorities are those of SSL_CERT_FILE, and
                # none of SSL_CERT_DIR, which has no index.
                hows.append(("tls=on", "tls=on", {"SSL_CERT_FILE": made.path(f"{name}.pem"), "SSL_CERT_DIR": made.dir}, "of this system"))
            for how, settings, environment, authorities in hows:
                with self.subTest(certificate=name, how=how), mock.patch.dict(os.environ, environment):
                    url = self.url(to, "localhost", settings)
                    if taken:
                        self.connect(url).ping()
                    else:
                        # OpenSSL checks the signature of one it takes for
                        # self-signed, and this client refuses the others.
                        refused = self.code(ErrorCode.CONNECTION, url)
                        self.assertIn(refused.message, [f"the TLS handshake with the database at localhost:{to.port} failed: {why}" for why in ("certificate signature failure", f"certificate verify failed: no authority {authorities} issued its certificate")])
            with self.subTest(certificate=name, how="tls_cert"):
                # Trusted exactly, each is taken: its key is the server's.
                self.connect(self.url(to, "localhost", "tls_cert=" + quote(made.path(f"{name}.pem"), safe=""))).ping()

    # The server's own certificate found alone among the system's
    # authorities is checked by a second handshake once: the client's
    # later connections take it as it is, having found it signed itself.
    def test_the_servers_own_certificate_among_the_systems_authorities_is_checked_once(self) -> None:
        if sys.version_info < (3, 10):
            self.skipTest("Python 3.9 shows no verified chain (README)")
        made = Made(self)
        made.certificate("self-signed", "/CN=self-signed.test", LEAF)
        to = made.server("self-signed")
        with mock.patch.dict(os.environ, {"SSL_CERT_FILE": made.path("self-signed.pem"), "SSL_CERT_DIR": made.dir}), mock.patch.object(connections, "_dial", wraps=connections._dial) as dial:
            client = self.connect(self.url(to, "localhost", "tls=on"))
            client.ping()
            self.assertEqual(dial.call_count, 2)
            client._pool.clear()
            client.ping()
            self.assertEqual(dial.call_count, 3)

    # R-O12: the server's own certificate found among the system's
    # authorities makes nothing the server sent beside it an authority:
    # what it was issued by is not among them.
    def test_the_servers_own_certificate_among_the_systems_authorities_vouches_for_nothing_beside_it(self) -> None:
        if sys.version_info < (3, 10):
            self.skipTest("Python 3.9 shows no verified chain (README)")
        made = Made(self)
        made.certificate("root", "/CN=root.test", AUTHORITY)
        made.certificate("intermediate", "/CN=intermediate.test", AUTHORITY, issuer="root")
        made.certificate("leaf", "/CN=leaf.test", LEAF, issuer="intermediate")
        made.chain("served", "leaf", "intermediate")
        to = made.server("served")
        url = self.url(to, "localhost", "tls=on")
        with mock.patch.dict(os.environ, {"SSL_CERT_FILE": made.path("leaf.pem"), "SSL_CERT_DIR": made.dir}):
            refused = self.code(ErrorCode.CONNECTION, url)
        self.assertEqual(refused.message, f"the TLS handshake with the database at localhost:{to.port} failed: certificate verify failed: no authority of this system issued its certificate")
        # Its issuer's issuer among them, it is taken.
        with mock.patch.dict(os.environ, {"SSL_CERT_FILE": made.path("root.pem"), "SSL_CERT_DIR": made.dir}):
            self.connect(url).ping()

    # R-O12: the server's own certificate in tls_ca is taken only through a
    # certificate beside it that issued it, and one that is only named as
    # its issuer does not do: one of another key whose key identifier is
    # not the one the server's certificate names, one of a key of another
    # kind, one whose serial number is not the one it names. Python 3.9,
    # which shows no verified chain, refuses the server's own certificate
    # beside its issuer too (README).
    def test_the_servers_own_certificate_is_taken_beside_its_issuer_and_no_other(self) -> None:
        made = Made(self)
        issuer = "/CN=issuer.test"
        made.certificate("authority", issuer, AUTHORITY)
        made.key("stranger")
        made.key("rsa", "RSA-2048")
        made.certificate("leaf", "/CN=leaf.test", LEAF.replace("authorityKeyIdentifier=keyid", "authorityKeyIdentifier=keyid:always,issuer:always"), issuer="authority", serial=3)
        authority_id = made.key_id("authority")
        same_id = AUTHORITY.replace("subjectKeyIdentifier=hash", f"subjectKeyIdentifier={authority_id}")
        made.certificate("another-key-id", issuer, AUTHORITY, key="stranger", serial=made.serial_of("authority"))
        made.certificate("another-kind", issuer, same_id, key="rsa", serial=made.serial_of("authority"))
        made.certificate("another-serial", issuer, same_id, key="stranger", serial=made.serial_of("authority") + 1)
        to = made.server("leaf")
        leaf = self.read(made.path("leaf.pem"))
        for beside, taken in [("authority", True), ("another-key-id", False), ("another-kind", False), ("another-serial", False)]:
            with self.subTest(beside=beside):
                path = made.write(f"leaf-and-{beside}.pem", leaf + self.read(made.path(f"{beside}.pem")))
                url = self.url(to, "localhost", "tls_ca=" + quote(path, safe=""))
                if taken and sys.version_info >= (3, 10):
                    self.connect(url).ping()
                else:
                    refused = self.code(ErrorCode.CONNECTION, url)
                    self.assertEqual(refused.message, f"the TLS handshake with the database at localhost:{to.port} failed: certificate verify failed: no authority in {path} issued its certificate")

    # R-O12: a self-signed certificate of tls_ca, the server's own, is still
    # asked its dates and what it is for.
    def test_a_self_signed_certificate_is_still_asked_its_dates_and_its_purpose(self) -> None:
        made = Made(self)
        for name, extensions, days in [
            ("for-servers", LEAF + "extendedKeyUsage=serverAuth\n", 3650),
            ("expired", LEAF, -1),
            ("for-clients", LEAF + "extendedKeyUsage=clientAuth\n", 3650),
            # Server Gated Cryptography's purposes, which OpenSSL takes for
            # serverAuth, are not it.
            ("for-ms-sgc", LEAF + "extendedKeyUsage=msSGC\n", 3650),
            ("for-ns-sgc", LEAF + "extendedKeyUsage=nsSGC\n", 3650),
        ]:
            made.certificate(name, "/CN=self-signed.test", extensions, days=days)
            with self.subTest(certificate=name):
                to = made.server(name)
                url = self.url(to, "localhost", "tls_ca=" + quote(made.path(f"{name}.pem"), safe=""))
                if name == "for-servers":
                    self.connect(url).ping()
                else:
                    refused = self.code(ErrorCode.CONNECTION, url)
                    self.assertRegex(refused.message, f"^the TLS handshake with the database at localhost:{to.port} failed: (certificate has expired|unsuitable certificate purpose|certificate verify failed: .* does not name serverAuth)$")

    # R-O12: the server's certificate and each intermediate below the
    # authority, where they say what they are for (extendedKeyUsage), must
    # say serverAuth: a purpose that stands for any, an empty list, or
    # Server Gated Cryptography's, which OpenSSL takes in its place, are
    # refused. Python 3.9 shows the client the server's certificate alone,
    # and there takes an intermediate that OpenSSL takes (README).
    def test_the_certificates_of_the_chain_must_be_for_a_server(self) -> None:
        made = Made(self)
        made.certificate("root", "/CN=root.test", AUTHORITY)
        purposes = {
            "server": "extendedKeyUsage=serverAuth\n",
            "client": "extendedKeyUsage=clientAuth\n",
            "any": "extendedKeyUsage=anyExtendedKeyUsage\n",
            "empty": "extendedKeyUsage=DER:30:00\n",
            "ms-sgc": "extendedKeyUsage=msSGC\n",
            "ns-sgc": "extendedKeyUsage=nsSGC\n",
        }
        ca = "tls_ca=" + quote(made.path("root.pem"), safe="")
        for purpose, extension in purposes.items():
            for at in ("leaf", "intermediate"):
                if at == "intermediate" and purpose == "server":
                    continue
                name = f"{at}-{purpose}"
                made.certificate(f"{name}-ca", f"/CN={name}.test", AUTHORITY + (extension if at == "intermediate" else purposes["server"]), issuer="root")
                made.certificate(f"{name}-own", "/CN=leaf.test", LEAF + (extension if at == "leaf" else purposes["server"]), issuer=f"{name}-ca")
                made.chain(name, f"{name}-own", f"{name}-ca")
                with self.subTest(certificate=name):
                    to = made.server(name)
                    url = self.url(to, "localhost", ca)
                    if purpose == "server" or (at == "intermediate" and purpose.endswith("sgc") and sys.version_info < (3, 10)):
                        self.connect(url).ping()
                    else:
                        refused = self.code(ErrorCode.CONNECTION, url)
                        self.assertRegex(refused.message, f"^the TLS handshake with the database at localhost:{to.port} failed: .*(unsuitable certificate purpose|does not name serverAuth)")

    # R-O12: the names an authority may vouch for (nameConstraints) bind
    # the certificates below it, the authority of tls_ca's own as well as
    # an intermediate's.
    def test_an_authority_vouches_only_for_the_names_it_may(self) -> None:
        made = Made(self)
        elsewhere = "nameConstraints=critical,permitted;DNS:.example.test\n"
        here = "nameConstraints=critical,permitted;DNS:localhost,permitted;IP:127.0.0.1/255.255.255.255\n"
        made.certificate("root", "/CN=root.test", AUTHORITY)
        made.certificate("root-elsewhere", "/CN=root-elsewhere.test", AUTHORITY + elsewhere)
        made.certificate("root-here", "/CN=root-here.test", AUTHORITY + here)
        made.certificate("intermediate-elsewhere", "/CN=intermediate-elsewhere.test", AUTHORITY + elsewhere, issuer="root")
        for authority in ("root-elsewhere", "root-here", "intermediate-elsewhere"):
            made.certificate(f"{authority}-own", "/CN=leaf.test", LEAF, issuer=authority)
        made.chain("under-intermediate", "intermediate-elsewhere-own", "intermediate-elsewhere")
        for name, server, authority, taken in [
            ("root-elsewhere", "root-elsewhere-own", "root-elsewhere", False),
            ("root-here", "root-here-own", "root-here", True),
            ("intermediate", "under-intermediate", "root", False),
            ("intermediate-as-authority", "under-intermediate", "intermediate-elsewhere", False),
        ]:
            with self.subTest(case=name):
                to = made.server(server)
                url = self.url(to, "localhost", "tls_ca=" + quote(made.path(f"{authority}.pem"), safe=""))
                if taken:
                    self.connect(url).ping()
                    self.connect(self.url(to, "127.0.0.1", "tls_ca=" + quote(made.path(f"{authority}.pem"), safe=""))).ping()
                else:
                    refused = self.code(ErrorCode.CONNECTION, url)
                    self.assertRegex(refused.message, f"^the TLS handshake with the database at localhost:{to.port} failed: permitted subtree violation$")

    # R-O12: each certificate below the authority, and a self-signed one
    # that is its own, is asked what the server's own client asks of it,
    # whether the authority is tls_ca's or the system's (tls=on): version 3;
    # signed with an algorithm it takes, by a key it takes; no critical
    # extension it does not understand; the server's certificate not an
    # authority's, each intermediate one, within its pathLenConstraint,
    # and no more than six of them; keys as ring reads them (an RSA
    # exponent odd and of 3 to 2^33-1, both numbers as DER writes them,
    # an EC point uncompressed); and one
    # that is its own authority constrains no names. The authority itself
    # is asked its key alone. Python 3.9 shows the client the server's
    # certificate alone, and takes what only an intermediate, their number
    # or the issuer's key would show (README); the server serves no
    # certificate of its own whose key ring would refuse.
    def test_the_chain_is_read_as_the_servers_own_client_reads_it(self) -> None:
        made = Made(self)
        Shape = Tuple[str, Optional[str], Optional[str], Sequence[str]]
        kinds = ["P-256", "P-384", "P-521", "P-256-compressed", "P-256-hybrid", "RSA-2048", "RSA-1024", "RSA-2048-e3", "RSA-2048-e8589934591", "RSA-2048-e17179869185", "RSA-PSS", "ED25519", "ED448"]
        if sys.version_info >= (3, 10):
            kinds.append("RSA-8200")  # slow to make, and not seen on Python 3.9
        for kind in kinds:
            made.key(f"root-{kind}", kind)
            made.certificate(f"root-{kind}", f"/CN=root-{kind}.test", AUTHORITY, key=f"root-{kind}")
        # The authority itself is not asked its signature, version or
        # extensions.
        made.certificate("root-SHA-1", "/CN=root-sha1.test", AUTHORITY, signing=("-sha1",))
        made.certificate("root-version-1", "/CN=root-v1.test", None)
        no_key_ids = LEAF.replace("authorityKeyIdentifier=keyid\n", "")
        intermediates: List[Shape] = [(f"/CN=intermediate-{n}.test", AUTHORITY, None, ()) for n in range(7)]
        intermediates[-1] = (intermediates[-1][0], AUTHORITY, "root-P-256", ())
        pss = ["-sigopt", "rsa_padding_mode:pss", "-sigopt", "rsa_pss_saltlen:"]
        # Each case: its name; the certificates of the server, the first
        # made as (subject, extensions, issuer, signing options), each
        # issued by the one after it, and the last by the authority (None
        # for a self-signed certificate, its own); whether it is taken;
        # and whether Python 3.9 sees why not. Where OpenSSL refuses it
        # too (SHA-1, RSA-1024, an intermediate that is not an authority's
        # or names another algorithm than it was signed with, a path too
        # long), the case guards against its taking it. A server's own
        # certificate of version 1, or with a critical extension the
        # server's own client does not understand, is not served at all.
        cases: List[Tuple[str, List[Shape], bool, bool]] = [
            ("self-signed", [("/CN=self.test", LEAF, None, ())], True, True),
            ("self-signed, constraining names", [("/CN=self.test", LEAF + "nameConstraints=critical,permitted;DNS:.example.test\n", None, ())], False, True),
            ("self-signed with SHA-1", [("/CN=self.test", LEAF, None, ("-sha1",))], False, True),
            ("self-signed with SHA-224", [("/CN=self.test", LEAF, None, ("-sha224",))], False, True),
            ("self-signed, an authority's", [("/CN=self.test", LEAF.replace("CA:FALSE", "CA:TRUE"), None, ())], False, True),
            ("RSA with SHA-256", [("/CN=leaf.test", LEAF, "root-RSA-2048", ("-sha256",))], True, True),
            ("RSA with SHA-512", [("/CN=leaf.test", LEAF, "root-RSA-2048", ("-sha512",))], True, True),
            ("RSA with SHA-1", [("/CN=leaf.test", LEAF, "root-RSA-2048", ("-sha1",))], False, True),
            ("RSA with SHA-224", [("/CN=leaf.test", LEAF, "root-RSA-2048", ("-sha224",))], False, True),
            ("RSA-PSS, salt as long as the hash", [("/CN=leaf.test", LEAF, "root-RSA-2048", ("-sha256", *pss[:3], pss[3] + "digest"))], True, True),
            ("RSA-PSS, salt of 20", [("/CN=leaf.test", LEAF, "root-RSA-2048", ("-sha256", *pss[:3], pss[3] + "20"))], False, True),
            ("ECDSA with SHA-512", [("/CN=leaf.test", LEAF, "root-P-256", ("-sha512",))], False, True),
            ("P-256 with SHA-384", [("/CN=leaf.test", LEAF, "root-P-256", ("-sha384",))], True, True),
            ("P-384 with SHA-256", [("/CN=leaf.test", LEAF, "root-P-384", ("-sha256",))], True, True),
            ("an issuer of P-521", [("/CN=leaf.test", LEAF, "root-P-521", ())], False, False),
            ("an issuer of RSA-1024", [("/CN=leaf.test", LEAF, "root-RSA-1024", ())], False, False),
            ("an issuer of RSA-8200", [("/CN=leaf.test", LEAF, "root-RSA-8200", ())], False, False),
            ("an issuer of P-256 as a compressed point", [("/CN=leaf.test", LEAF, "root-P-256-compressed", ())], False, False),
            ("an issuer of P-256 as a hybrid point", [("/CN=leaf.test", LEAF, "root-P-256-hybrid", ())], False, False),
            ("an issuer of RSA with the exponent 3", [("/CN=leaf.test", LEAF, "root-RSA-2048-e3", ())], True, True),
            ("an issuer of RSA with the exponent 2^33-1", [("/CN=leaf.test", LEAF, "root-RSA-2048-e8589934591", ())], True, True),
            ("an issuer of RSA with the exponent 2^34+1", [("/CN=leaf.test", LEAF, "root-RSA-2048-e17179869185", ())], False, False),
            ("an authority self-signed with SHA-1", [("/CN=leaf.test", LEAF, "root-SHA-1", ())], True, True),
            ("an authority of version 1", [("/CN=leaf.test", no_key_ids, "root-version-1", ())], True, True),
            ("an issuer of an RSA-PSS key", [("/CN=leaf.test", LEAF, "root-RSA-PSS", ())], False, True),
            ("an issuer of Ed25519", [("/CN=leaf.test", LEAF, "root-ED25519", ())], True, True),
            ("an issuer of Ed448", [("/CN=leaf.test", LEAF, "root-ED448", ())], False, True),
            ("the server's, an authority's", [("/CN=leaf.test", LEAF.replace("CA:FALSE", "CA:TRUE"), "root-P-256", ())], False, True),
            ("an extension it does not read, holding no DER", [("/CN=leaf.test", LEAF + "1.2.3.4=DER:de:ad:be:ef\n", "root-P-256", ())], True, True),
            ("keyUsage, its bits followed by more", [("/CN=leaf.test", LEAF + "keyUsage=critical,DER:03:02:05:a0:05:00\n", "root-P-256", ())], True, True),
            ("critical extensions it understands", [("/CN=leaf.test", "subjectAltName=critical,DNS:localhost,IP:127.0.0.1\nbasicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=critical,serverAuth\n", "root-P-256", ())], True, True),
            ("an intermediate", [("/CN=leaf.test", LEAF, None, ()), ("/CN=intermediate.test", AUTHORITY, "root-P-256", ())], True, True),
            ("an intermediate, a critical policy", [("/CN=leaf.test", LEAF, None, ()), ("/CN=intermediate.test", AUTHORITY + "certificatePolicies=critical,1.2.3.4\n", "root-P-256", ())], False, False),
            ("an intermediate of RSA signed again", [("/CN=leaf.test", LEAF, None, ()), ("/CN=intermediate.test", AUTHORITY, "root-P-256", ("exponent",))], True, True),
            ("an intermediate of RSA, its exponent with a needless zero", [("/CN=leaf.test", LEAF, None, ()), ("/CN=intermediate.test", AUTHORITY, "root-P-256", ("exponent padded",))], False, False),
            ("an intermediate naming its algorithm otherwise", [("/CN=leaf.test", LEAF, None, ()), ("/CN=intermediate.test", AUTHORITY, "root-RSA-2048", ("renamed",))], False, False),
            ("an intermediate, no basicConstraints", [("/CN=leaf.test", no_key_ids, None, ()), ("/CN=intermediate.test", "keyUsage=critical,keyCertSign\n", "root-P-256", ())], False, False),
            ("an intermediate of version 1", [("/CN=leaf.test", no_key_ids, None, ()), ("/CN=intermediate.test", None, "root-P-256", ())], False, True),
            ("pathLenConstraint 0, one below", [("/CN=leaf.test", LEAF, None, ()), ("/CN=intermediate.test", AUTHORITY.replace("CA:TRUE", "CA:TRUE,pathlen:0"), "root-P-256", ())], True, True),
            ("pathLenConstraint 0, two below", [("/CN=leaf.test", LEAF, None, ()), ("/CN=below.test", AUTHORITY, None, ()), ("/CN=intermediate.test", AUTHORITY.replace("CA:TRUE", "CA:TRUE,pathlen:0"), "root-P-256", ())], False, True),
            ("six intermediates", [("/CN=leaf.test", LEAF, None, ()), *intermediates[1:]], True, True),
            ("seven intermediates", [("/CN=leaf.test", LEAF, None, ()), *intermediates], False, False),
            ("pathLenConstraint 0, a self-issued one below", [("/CN=leaf.test", LEAF, None, ()), ("/CN=intermediate.test", AUTHORITY, None, ()), ("/CN=intermediate.test", AUTHORITY.replace("CA:TRUE", "CA:TRUE,pathlen:0"), "root-P-256", ())], False, False),
        ]
        for n, (case, certificates, taken, seen_on_3_9) in enumerate(cases):
            if not seen_on_3_9 and sys.version_info < (3, 10):
                # What OpenSSL makes of it (README).
                continue
            names = [f"case{n}-{depth}" for depth in range(len(certificates))]
            # The authority first, then down to the server's.
            for depth in reversed(range(len(certificates))):
                subject, extensions, issuer, signing = certificates[depth]
                if depth + 1 < len(certificates):
                    issuer = names[depth + 1]
                # A certificate whose signed part names its algorithm with
                # no parameters, signed with them.
                renamed = tuple(signing) == ("renamed",)
                # One of RSA with the exponent 65537 signed again, the
                # exponent written as it was or with a needless zero.
                exponent = tuple(signing) in (("exponent",), ("exponent padded",))
                if exponent:
                    made.key(names[depth], "RSA-2048")
                made.certificate(names[depth], subject, extensions, key=names[depth] if exponent else None, issuer=issuer, signing=("-sha256",) if renamed else () if exponent else signing)
                if renamed and issuer is not None:
                    made.rename_algorithm(names[depth], issuer)
                if exponent and issuer is not None:
                    made.pad_exponent(names[depth], issuer, signing[0] == "exponent padded")
            made.chain(f"case{n}", *names)
            authority = made.path(f"{certificates[-1][2]}.pem" if certificates[-1][2] else f"{names[0]}.pem")
            to = made.server(f"case{n}")
            # The system's authorities are those of SSL_CERT_FILE, and
            # none of SSL_CERT_DIR, which has no index.
            for how, settings, environment in [("tls_ca", "tls_ca=" + quote(authority, safe=""), {}), ("tls=on", "tls=on", {"SSL_CERT_FILE": authority, "SSL_CERT_DIR": made.dir})]:
                with self.subTest(case=case, how=how), mock.patch.dict(os.environ, environment):
                    url = self.url(to, "localhost", settings)
                    if taken:
                        self.connect(url).ping()
                    else:
                        refused = self.code(ErrorCode.CONNECTION, url)
                        self.assertRegex(refused.message, f"^the TLS handshake with the database at localhost:{to.port} failed: .")

    # R-O12: the signature a certificate of the tls_ca file that OpenSSL
    # takes for self-signed bears is checked, since the server's own may
    # be among them; the system's authorities are taken as they are, as
    # the server's own client takes them, which also keeps a policy that
    # refuses their older signatures (SHA-1) from refusing them. The
    # server's own found alone among them is checked by a second handshake
    # (test_a_certificate_that_names_itself_its_issuer_...).
    def test_only_a_files_self_signed_certificates_have_their_signatures_checked(self) -> None:
        check_ss_signature = 0x4000
        self.assertFalse(Tls().context().verify_flags & check_ss_signature)
        self.assertTrue(Tls(ca=fixture("ca.pem")).context().verify_flags & check_ss_signature)

    # R-O12: an empty name is no name a certificate can be for, whether it
    # is given as the name or is the host's, and is refused before the
    # client dials: it is not the host's in place of none.
    def test_an_empty_name_is_refused_before_the_client_dials(self) -> None:
        empty = 'TLS cannot be set up: "" is not a name a certificate can be for'
        config = self.required.config("test")
        for how in (Tls(), Tls(ca=fixture("ca.pem")), Tls(cert=fixture("server.pem"))):
            for given in (dataclasses.replace(config, host="localhost", tls=dataclasses.replace(how, name="")), dataclasses.replace(config, host="", tls=how), dataclasses.replace(config, host="[]", tls=how)):
                with self.subTest(host=given.host, tls=given.tls):
                    self.assertEqual(self.code(ErrorCode.CONNECTION, given).message, empty)
        for settings in ("tls=on", self.ca, "tls_cert=" + quote(fixture("server.pem"), safe="")):
            with self.subTest(settings=settings):
                self.assertEqual(self.code(ErrorCode.CONNECTION, self.url(self.required, "[]", settings)).message, empty)

    @staticmethod
    def read(path: str) -> bytes:
        with open(path, "rb") as f:
            return f.read()

    def file(self, name: str, content: bytes) -> str:
        path = os.path.join(self.required.dir, name)
        with open(path, "wb") as f:
            f.write(content)
        return path

    # R-O13: with TLS required, a greeting in the clear is refused whatever
    # password it carries, and the answer says why.
    def test_a_server_that_requires_tls_refuses_a_client_in_the_clear(self) -> None:
        for password in (PASSWORD, "not-the-password"):
            refused = self.code(ErrorCode.ACCESS_DENIED, self.required.config("test", password, clear=True))
            self.assertIn("only under TLS", refused.message)

    # R-O13: where TLS is optional, one port serves both, and both see the
    # same data.
    def test_a_server_where_tls_is_optional_serves_both(self) -> None:
        secured = self.connect(self.optional.config("test"))
        clear = self.connect(self.optional.config("test", clear=True))
        secured.create_table(TableDef("notes").column(ColumnDef("id", Type.INT)).primary_key(["id"]))
        secured.insert(Insert.into("notes").set("id", 1))
        clear.insert(Insert.into("notes").set("id", 2))
        self.assertEqual(secured.query(Query.table("notes").whole()).column(), [1, 2])
        self.assertEqual(clear.query(Query.table("notes").whole()).column(), [1, 2])

    # R-O12: a server the client cannot verify is not sent a greeting, also
    # where the server would have served the client in the clear.
    def test_a_client_refuses_a_server_it_cannot_verify(self) -> None:
        for to in (self.required, self.optional):
            for settings in [
                # Signed by an authority the client was not given.
                "tls_ca=" + quote(fixture("stranger-ca.pem"), safe=""),
                # The system's authorities have not signed it either.
                "tls=on",
                # The right authority, for a name the certificate does not carry.
                self.ca + "&tls_name=elsewhere.test",
            ]:
                with self.subTest(tls=to.tls, settings=settings):
                    refused = self.code(ErrorCode.CONNECTION, self.url(to, "localhost", settings))
                    self.assertRegex(refused.message, f"the TLS handshake with the database at localhost:{to.port} failed: .")
        unread = self.code(ErrorCode.CONNECTION, self.url(self.required, "localhost", "tls_ca=%2Fnowhere%2Fca.pem"))
        self.assertRegex(unread.message, "TLS cannot be set up: /nowhere/ca.pem: .")
        empty = self.code(ErrorCode.CONNECTION, self.url(self.required, "localhost", "tls_ca=" + quote(fixture("server.key"), safe="")))
        self.assertRegex(empty.message, r"^TLS cannot be set up: .*server\.key holds no certificate$")

    # R-O12: a client told to use TLS never talks in the clear instead.
    def test_a_client_asked_for_tls_does_not_talk_to_a_server_that_serves_none(self) -> None:
        assert server is not None
        refused = self.code(ErrorCode.CONNECTION, self.url(server, "127.0.0.1", self.ca))
        self.assertRegex(refused.message, f"the TLS handshake with the database at 127.0.0.1:{server.port} failed: .*does not serve TLS")
        # The same client without the setting is served: it was the TLS.
        self.connect(server.config()).ping()

    # R-O12: the server speaks TLS 1.3 and nothing older.
    def test_a_peer_limited_to_tls_1_2_is_refused(self) -> None:
        def handshake(newest: ssl.TLSVersion) -> Optional[str]:
            context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
            context.load_verify_locations(cafile=fixture("ca.pem"))
            context.maximum_version = newest
            with socket.create_connection(("127.0.0.1", self.required.port), timeout=10) as plain:
                with context.wrap_socket(plain, server_hostname="localhost") as secured:
                    return secured.version()

        with self.assertRaises((ssl.SSLError, ConnectionError)):
            handshake(ssl.TLSVersion.TLSv1_2)
        # The same peer without the limit is served: it was the version.
        self.assertEqual(handshake(ssl.TLSVersion.TLSv1_3), "TLSv1.3")


if __name__ == "__main__":
    unittest.main()
