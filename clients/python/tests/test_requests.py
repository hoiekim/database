"""The requests of protocol versions 3 to 11, byte by byte, as
``docs/PROTOCOL.md`` writes them out, and what this client refuses before
it sends anything."""

from __future__ import annotations

import datetime as dt
import io
import unittest
from typing import Any, List

from hoie_database_client import (
    Batch,
    Client,
    ColumnDef,
    DbError,
    Delete,
    ErrorCode,
    Insert,
    KeyRange,
    Moment,
    Prepared,
    Query,
    Rights,
    TableDef,
    Timestamp,
    Type,
    Update,
    ast,
    codec,
    col,
    param,
)
from hoie_database_client.client import _explained
from hoie_database_client.conn import Config, Pool

from .test_serial import HELLO, answer, tag

KEYED = bytes.fromhex("09 01 74 00 01 00 01 01 01 16 00 01 01 16 00 00 00 00 00 00 00 00 00 00 00 00 00")
# Of "Requests of version 11, byte by byte": the request for the database
# ``shop``, the one making it sharded where it is, and the tables
# ``orders`` and ``items`` as a request holds them.
SHOP = bytes.fromhex("e8 07 12 18 04 73 68 6f 70 02 70 77 40 01")
SHOP_SHARDED = bytes.fromhex("e8 07 12 19 04 73 68 6f 70 04 02 08 61 63 63 6f 75 6e 74 73 01 02 69 64 05 69 74 65 6d 73 00")
ORDERS = bytes.fromhex("06 6f 72 64 65 72 73 02 08 63 75 73 74 6f 6d 65 72 02 00 00 00 01 6e 02 00 00 00 02 08 63 75 73 74 6f 6d 65 72 01 6e 00 00 00 00")
ITEMS = bytes.fromhex("05 69 74 65 6d 73 01 02 69 64 02 00 00 00 01 02 69 64 00 00 00 00")


def hexed(text: str) -> bytes:
    return bytes.fromhex(text)


def encoded(request: ast.Request) -> bytes:
    return codec.encode_request(request, 1000)


class Recording:
    """A connection that answers the greeting, and ``ok`` to every
    request after it. Each of those goes to ``sent``, as the frame it
    came in without the frame's length."""

    def __init__(self, sent: List[bytes]) -> None:
        self.sent = sent

    def call(self, frame: bytes, timeout: object) -> bytes:
        if tag(frame) == HELLO:
            return answer("response.hello")
        self.sent.append(frame[4:])
        return answer("response.ok")

    def close(self) -> None:
        pass


def recording(sent: List[bytes]) -> Client:
    """A client whose requests go to ``sent``, each with the time limit of
    the examples in ``docs/PROTOCOL.md``: a second."""
    return Client.lazy(Config("", 0, "shop", "", pool_size=1, statement_timeout=1.0), lambda: Recording(sent))


class Examples(unittest.TestCase):
    """The examples of "Requests of versions 3 and 4, byte by byte"."""

    def setUp(self) -> None:
        self.statement = Query.table("t").key([param(0)])
        self.prepared = Prepared(self.statement)
        # The examples number the statement 7.
        self.prepared.id = 7

    def test_the_statement_they_share(self) -> None:
        w = codec.Writer()
        codec.put_request(w, codec.request(codec.QUERY, self.statement.spec))
        self.assertEqual(bytes(w.buf), KEYED)

    def test_a_prepared_statement_with_its_statement_and_without(self) -> None:
        self.assertEqual(encoded(self.prepared._run([5])), hexed("e8 07 13 07 01") + KEYED + hexed("01 03 0a"))
        self.assertEqual(encoded(codec.request(codec.PREPARED, 7, None, (5,))), hexed("e8 07 13 07 00 01 03 0a"))

    def test_a_transaction_that_begins_with_it(self) -> None:
        by_number = codec.request(codec.PREPARED, 7, None, (5,))
        self.assertEqual(encoded(codec.request(codec.BEGIN_WITH, ast.TxnKind.OPTIMISTIC, 5000, by_number)), hexed("e8 07 14 02 88 27 13 07 00 01 03 0a"))

    def test_a_batch(self) -> None:
        batch = Batch().add(Update.table("t").key([1]).set("a", col("a") - 1)).expect(1).add_prepared(self.prepared, [5])
        items = tuple((codec.request(codec.PREPARED, 7, None, (5,)) if statement.kind == codec.PREPARED else statement, expect) for statement, expect in batch.items)
        self.assertEqual(
            encoded(codec.request(codec.BATCH, items)),
            hexed(
                "e8 07 15 02 0b 01 74 00 01 00 01 01 01 01 03 02 01 01 01 03 02 00 00 00 00 00 00 00 00 00 00 00 00"
                " 01 01 61 0e 01 02 00 01 61 01 03 02 00 01 01 13 07 00 01 03 0a 00"
            ),
        )

    def test_explain(self) -> None:
        by_number = codec.request(codec.PREPARED, 7, None, (5,))
        self.assertEqual(encoded(codec.request(codec.EXPLAIN, by_number)), hexed("e8 07 16 13 07 00 01 03 0a"))
        whole = codec.request(codec.QUERY, Query.table("t").whole().spec)
        self.assertEqual(encoded(codec.request(codec.EXPLAIN, whole)), hexed("e8 07 16 09 01 74 00 05 00 00 00 00 00 00 00 00 00 00 00"))

    def test_the_answers_to_explain(self) -> None:
        figures = "0d 69 6e 64 65 78 5f 65 6e 74 72 69 65 73 09 72 6f 77 73 5f 72 65 61 64 0d 72 6f 77 73 5f 72 65 74 75 72 6e 65 64 06 6d 69 63 72 6f 73"
        five = codec.decode_response(
            hexed(
                "03 00 05 " + figures + " 03 77 61 79 01 00 01 03 00 03 64 03 64 03 e0 03 06 16 22 74 22 20 62 79 20 74 68 65 20 77 68 6f 6c 65 20 74 61 62 6c 65"
            )
        )
        explained = _explained(five)
        self.assertEqual((explained.index_entries, explained.rows_read, explained.rows_returned), (0, 50, 50))
        self.assertEqual((explained.took, explained.way), (dt.timedelta(microseconds=240), '"t" by the whole table'))
        # Four columns are what a server of versions 4 to 6 answers, and
        # this client greets as a later version: no way is no answer.
        four = codec.decode_response(hexed("03 00 04 " + figures + " 01 00 01 03 00 03 02 03 02 03 e0 03"))
        with self.assertRaises(DbError) as caught:
            _explained(four)
        self.assertEqual(caught.exception.code, ErrorCode.CONNECTION)

    def test_a_whole_table_and_its_parameter_read_back(self) -> None:
        r = codec.Reader(hexed("05"))
        self.assertEqual(codec.get_access(r), ast.Whole())
        r = codec.Reader(hexed("16 07"))
        self.assertEqual(codec.get_expr(r), ast.Param(7))
        # Whole stays whole when reversed: only a range has two ends.
        self.assertEqual(Query.table("t").whole().reverse().spec.access, ast.Whole())


class Administration(unittest.TestCase):
    def admin(self, sub: int, *args: object) -> bytes:
        return encoded(codec.request(codec.ADMIN, sub, *args))

    def test_roles(self) -> None:
        # "A request of version 6, byte by byte".
        self.assertEqual(self.admin(codec.GRANT, "reader", "orders", Rights.READ | Rights.INSERT), hexed("e8 07 12 0f 06 72 65 61 64 65 72 01 06 6f 72 64 65 72 73 03"))
        self.assertEqual(self.admin(codec.REVOKE, "r", None, Rights.ALL), hexed("e8 07 12 10 01 72 00 1f"))
        self.assertEqual(self.admin(codec.CREATE_ROLE, "r", "p", True), hexed("e8 07 12 0c 01 72 01 70 01"))
        self.assertEqual(self.admin(codec.DROP_ROLE, "r", False), hexed("e8 07 12 0d 01 72 00"))
        self.assertEqual(self.admin(codec.SET_ROLE_PASSWORD, "r", "p"), hexed("e8 07 12 0e 01 72 01 70"))
        self.assertEqual(self.admin(codec.LIST_ROLES), hexed("e8 07 12 11"))

    def test_the_archive(self) -> None:
        self.assertEqual(self.admin(codec.BASE, ("a", "b")), hexed("e8 07 12 12 02 01 61 01 62"))
        self.assertEqual(self.admin(codec.ARCHIVE, "", True), hexed("e8 07 12 13 00 01"))
        end = Moment.end()
        self.assertEqual(self.admin(codec.RECOVER, "a", (end.kind,) + end.numbers, "b", False, "p"), hexed("e8 07 12 14 01 61 00 01 62 00 01 70"))
        at = Moment.time(Timestamp(-1))
        self.assertEqual(self.admin(codec.RECOVER, "a", (at.kind,) + at.numbers, "b", True, ""), hexed("e8 07 12 14 01 61 01 01 01 62 01 00"))
        position = Moment.position(3, 300)
        self.assertEqual(self.admin(codec.RECOVER, "a", (position.kind,) + position.numbers, "a", True, ""), hexed("e8 07 12 14 01 61 02 03 ac 02 01 61 01 00"))

    def test_a_cluster(self) -> None:
        self.assertEqual(self.admin(codec.HOLD, "a"), hexed("e8 07 12 15 01 61"))
        self.assertEqual(self.admin(codec.ATTACH, "a", True), hexed("e8 07 12 16 01 61 01"))
        self.assertEqual(self.admin(codec.DETACH, "a"), hexed("e8 07 12 17 01 61"))

    def test_a_sharded_database(self) -> None:
        # "Requests of version 11, byte by byte".
        self.assertEqual(self.admin(codec.CREATE_SHARDED, "shop", "pw", 64, True), SHOP)
        self.assertEqual(self.admin(codec.CREATE_SHARDED, "a", "p", 1024, False), hexed("e8 07 12 18 01 61 01 70 80 08 00"))
        self.assertEqual(self.admin(codec.SHARD_DATABASE, "shop", 4, (("accounts", ("id",)), ("items", ()))), SHOP_SHARDED)
        # A sharded database names no tables.
        self.assertEqual(self.admin(codec.SHARD_DATABASE, "shop", 8, ()), hexed("e8 07 12 19 04 73 68 6f 70 08 00"))
        self.assertEqual(self.admin(codec.SHARD_DATABASE, "a", (1 << 32) - 1, ()), hexed("e8 07 12 19 01 61 ff ff ff ff 0f 00"))

    def test_the_requests_of_a_transaction_across_shards(self) -> None:
        # "Requests of version 11, byte by byte": the others a client sends.
        def shard(*args: Any) -> bytes:
            return encoded(codec.request(codec.SHARD, *args))

        self.assertEqual(shard(codec.SHARD_BEGIN, None), hexed("e8 07 17 06 00"))
        self.assertEqual(shard(codec.SHARD_BEGIN, 1_700_000_000_000_000), hexed("e8 07 17 06 01 80 80 f2 81 83 89 85 06"))
        self.assertEqual(shard(codec.SHARD_SEAL), hexed("e8 07 17 07"))
        parts = [(0, bytes(range(1, 17))), (3, bytes(range(17, 33)))]
        self.assertEqual(
            shard(codec.SHARD_COMMIT, parts),
            hexed("e8 07 17 08 02 00 10 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f 10 03 10 11 12 13 14 15 16 17 18 19 1a 1b 1c 1d 1e 1f 20"),
        )
        # A shard's number is one the wire's 32 bits hold.
        with self.assertRaises(ValueError):
            shard(codec.SHARD_COMMIT, [(1 << 32, bytes(16))])
        # "Requests of version 12, byte by byte": a shard begun with its
        # first statement.
        statement = codec.request(codec.PREPARED, 7, None, (1,))
        self.assertEqual(shard(codec.SHARD_BEGIN_WITH, None, statement), hexed("e8 07 17 0d 00 01 13 07 00 01 03 02"))
        self.assertEqual(shard(codec.SHARD_BEGIN_WITH, 1_700_000_000_000_000, statement), hexed("e8 07 17 0d 01 80 80 f2 81 83 89 85 06 01 13 07 00 01 03 02"))
        self.assertEqual(shard(codec.SHARD_BEGIN_WITH, None, None), hexed("e8 07 17 0d 00 00"))


def orders() -> TableDef:
    return TableDef("orders").column(ColumnDef("customer", Type.INT)).column(ColumnDef("n", Type.INT)).primary_key(["customer", "n"])


def items() -> TableDef:
    return TableDef("items").column(ColumnDef("id", Type.INT)).primary_key(["id"])


class Sharded(unittest.TestCase):
    """The examples of "Requests of version 11, byte by byte", and what
    the client's own methods send of them."""

    def setUp(self) -> None:
        self.sent: List[bytes] = []
        self.db = recording(self.sent)
        self.addCleanup(self.db.close)

    def test_the_tables_of_the_examples(self) -> None:
        self.assertEqual(encoded(codec.request(codec.SHARD, codec.SHARD_CREATE_TABLE, orders().spec, 1, False)), hexed("e8 07 17 02") + ORDERS + hexed("01 00"))
        self.assertEqual(encoded(codec.request(codec.SHARD, codec.SHARD_CREATE_TABLE, items().spec, 0, True)), hexed("e8 07 17 02") + ITEMS + hexed("00 01"))

    def test_a_database_is_made_of_a_number_of_shards(self) -> None:
        self.db.admin.create_sharded_database_if_not_exists("shop", "pw", 64)
        self.db.admin.create_sharded_database("shop", "pw", 2)
        self.assertEqual(self.sent, [SHOP, hexed("e8 07 12 18 04 73 68 6f 70 02 70 77 02 00")])

    def test_a_database_is_made_sharded_where_it_is(self) -> None:
        self.db.admin.shard_database("shop", 4, [("accounts", ["id"]), ("items", [])])
        self.db.admin.shard_database("shop", 4, {"accounts": ("id",), "items": ()})
        # A sharded database names no tables: its shards are split.
        self.db.admin.shard_database("shop", 8)
        self.assertEqual(self.sent, [SHOP_SHARDED, SHOP_SHARDED, hexed("e8 07 12 19 04 73 68 6f 70 08 00")])

    def test_a_table_is_split_by_the_first_columns_of_its_primary_key(self) -> None:
        self.db.create_sharded_table(orders(), ["customer"])
        # By the whole of it, and given as the server describes a table.
        self.db.create_sharded_table(orders().spec, ("customer", "n"))
        self.assertEqual(self.sent, [hexed("e8 07 17 02") + ORDERS + hexed("01 00"), hexed("e8 07 17 02") + ORDERS + hexed("02 00")])

    def test_a_reference_table_has_no_shard_key(self) -> None:
        self.db.create_reference_table(items())
        self.assertEqual(self.sent, [hexed("e8 07 17 02") + ITEMS + hexed("00 00")])


class Contention(unittest.TestCase):
    """How a client counts the conflicts of transactions' first runs
    beside the other writers, as ``Client.transaction`` asks it."""

    def test_more_than_a_third_conflicting_is_contention(self) -> None:
        pool = Pool(Config("nowhere.invalid"))
        self.assertEqual((pool.first_run(), pool.contended()), (1, False))
        # A conflict counts 2, a first run that commits takes 1 away: one
        # in three conflicting holds the count where it is.
        for _ in range(3):
            pool.note_first_run(True, 1)
            pool.note_first_run(False, 1)
            pool.note_first_run(False, 1)
        self.assertEqual((pool.first_run(), pool.contended()), (1, False))
        for _ in range(3):
            pool.note_first_run(True, 1)
        self.assertFalse(pool.contended())
        pool.note_first_run(True, 1)
        self.assertTrue(pool.contended())
        # Eight is where it starts: one fewer is not contention.
        pool.note_first_run(False, 1)
        self.assertFalse(pool.contended())
        pool.note_first_run(True, 1)
        self.assertTrue(pool.contended())
        # Then one transaction in eight is still run beside the others,
        # and stands for the eight.
        self.assertEqual([pool.first_run() for _ in range(17)], [8] + [None] * 7 + [8] + [None] * 7 + [8])
        pool.note_first_run(False, 8)
        self.assertEqual((pool.first_run(), pool.contended()), (1, False))

    def test_the_count_has_a_ceiling(self) -> None:
        pool = Pool(Config("nowhere.invalid"))
        # However long conflicts were the rule, two eighths that commit
        # beside the others are enough to end it.
        for _ in range(20):
            pool.note_first_run(True, 1)
        pool.note_first_run(False, 8)
        self.assertTrue(pool.contended())
        pool.note_first_run(False, 8)
        self.assertFalse(pool.contended())
        # And it does not go below none.
        pool.note_first_run(False, 8)
        pool.note_first_run(True, 1)
        pool.note_first_run(True, 1)
        pool.note_first_run(True, 1)
        self.assertFalse(pool.contended())
        pool.note_first_run(True, 1)
        self.assertTrue(pool.contended())


class RefusedBeforeSending(unittest.TestCase):
    def test_a_parameter_is_numbered_by_a_whole_number_that_fits(self) -> None:
        self.assertEqual(param(0xFFFF_FFFF).node, ast.Param(0xFFFF_FFFF))
        with self.assertRaises(ValueError):
            param(1 << 32)
        with self.assertRaises(ValueError):
            param(-1)
        for wrong in ("0", 1.0, True):
            with self.assertRaises(TypeError):
                param(wrong)  # type: ignore[arg-type]

    def test_values_are_a_list(self) -> None:
        prepared = Prepared(Query.table("t").key([param(0)]))
        # A string is not taken for a list of its characters.
        with self.assertRaises(TypeError):
            prepared._run("ab")
        with self.assertRaises(TypeError):
            Batch().add_prepared(prepared, b"ab")
        with self.assertRaises(TypeError):
            prepared._run(5)  # type: ignore[arg-type]

    def test_what_can_be_prepared_and_batched(self) -> None:
        for statement in (Query.table("t").whole(), Insert.into("t").set("a", 1), Update.table("t").whole().set("a", 1), Query.table("t").whole().spec):
            Prepared(statement)
            Batch().add(statement)
        for wrong in ("t", KeyRange.all(), col("a"), Query.table("t"), Update.table("t"), Delete.from_("t")):
            with self.assertRaises(TypeError):
                Prepared(wrong)  # type: ignore[arg-type]
            with self.assertRaises(TypeError):
                Batch().add(wrong)  # type: ignore[arg-type]

    def test_each_prepared_statement_has_its_own_number(self) -> None:
        a, b = Prepared(Query.table("t").whole()), Prepared(Query.table("t").whole())
        self.assertNotEqual(a.id, b.id)
        self.assertGreater(a.id, 0)

    def test_what_a_batch_expects(self) -> None:
        # Of an empty batch, nothing: there is no statement to expect of.
        self.assertEqual(Batch().expect(1).items, ())
        batch = Batch().add(Query.table("t").whole()).add(Query.table("u").whole()).expect(2)
        self.assertEqual([expect for _, expect in batch.items], [None, 2])
        self.assertEqual([expect for _, expect in batch.expect(3).items], [None, 3])
        # Each method gives a new batch and leaves the old as it was.
        self.assertEqual(len(batch), 2)
        self.assertEqual(len(batch.add(Query.table("v").whole())), 3)
        self.assertEqual(len(batch), 2)
        for wrong in (-1, 1 << 64, True, 1.5):
            with self.assertRaises(ValueError):
                batch.expect(wrong)  # type: ignore[arg-type]

    def test_moments(self) -> None:
        self.assertEqual(Moment.time(dt.datetime(1970, 1, 1, 0, 0, 1)), Moment(codec.MOMENT_TIME, (1_000_000,)))
        self.assertEqual(Moment.time(dt.datetime(1970, 1, 1, 1, tzinfo=dt.timezone(dt.timedelta(hours=1)))), Moment(codec.MOMENT_TIME, (0,)))
        with self.assertRaises(TypeError):
            Moment.time(5)  # type: ignore[arg-type]
        for wrong in (-1, 1 << 64):
            with self.assertRaises(ValueError):
                Moment.position(wrong, 0)
            with self.assertRaises(ValueError):
                Moment.position(0, wrong)

    def test_administration_refuses_what_it_cannot_send(self) -> None:
        # Port 1 answers nothing: each of these must fail before a
        # connection is tried.
        client = Client.lazy("database://d:pw@127.0.0.1:1")
        for wrong in (32, -1):
            with self.assertRaises(ValueError):
                client.roles.grant("r", wrong, "t")  # type: ignore[arg-type]
        with self.assertRaises(TypeError):
            client.roles.revoke_everywhere("r", "read")  # type: ignore[arg-type]
        with self.assertRaises(TypeError):
            client.admin.base("shop")
        with self.assertRaises(TypeError):
            client.admin.dump(io.BytesIO(), "shop")
        with self.assertRaises(TypeError):
            client.admin.recover("a", "end", "b")  # type: ignore[arg-type]
        with self.assertRaises(TypeError):
            client.batch([Query.table("t").whole()])  # type: ignore[arg-type]
        for wrong in (-1, 1 << 32):
            with self.assertRaises(ValueError):
                client.admin.create_sharded_database("shop", "pw", wrong)
            with self.assertRaises(ValueError):
                client.admin.shard_database("shop", wrong)
        for wrong in ("2", 2.0, True):
            with self.assertRaises(TypeError):
                client.admin.create_sharded_database_if_not_exists("shop", "pw", wrong)  # type: ignore[arg-type]
            with self.assertRaises(TypeError):
                client.admin.shard_database("shop", wrong)  # type: ignore[arg-type]
        # A string is not taken for a list of tables, or of columns.
        for tables in ("accounts", [("accounts", "id")], {"accounts": "id"}, [(1, ["id"])]):
            with self.assertRaises(TypeError):
                client.admin.shard_database("shop", 4, tables)  # type: ignore[arg-type]

    def test_a_shard_key_is_the_first_columns_of_the_primary_key(self) -> None:
        sent: List[bytes] = []
        db = recording(sent)
        self.addCleanup(db.close)
        for wrong in ([], ["n"], ["n", "customer"], ["customer", "n", "item"], ["Customer"]):
            with self.assertRaises(DbError) as refused:
                db.create_sharded_table(orders(), wrong)
            self.assertEqual(refused.exception.code, ErrorCode.INVALID_REQUEST)
            self.assertEqual(refused.exception.message, f"the shard key of table 'orders' is the first columns of its primary key ['customer', 'n']: not {wrong!r}")
        # A table with no primary key has no shard key to name.
        with self.assertRaises(DbError) as refused:
            db.create_sharded_table(TableDef("events").column(ColumnDef("id", Type.INT)), ["id"])
        self.assertEqual(refused.exception.message, "the shard key of table 'events' is the first columns of its primary key []: not ['id']")
        # A string is not taken for a list of its characters.
        with self.assertRaises(TypeError):
            db.create_sharded_table(orders(), "customer")
        with self.assertRaises(TypeError):
            db.create_sharded_table("orders", ["customer"])  # type: ignore[arg-type]
        with self.assertRaises(TypeError):
            db.create_reference_table("items")  # type: ignore[arg-type]
        self.assertEqual(sent, [])

    def test_rights(self) -> None:
        self.assertEqual(Rights.WRITE, Rights.INSERT | Rights.UPDATE | Rights.DELETE)
        self.assertEqual(Rights.parse("read, write"), Rights.READ | Rights.WRITE)
        self.assertEqual(Rights.parse("all"), Rights.ALL)
        self.assertEqual((Rights.READ | Rights.SCHEMA).names(), ["read", "schema"])
        self.assertEqual(Rights(0).names(), [])
        with self.assertRaises(DbError):
            Rights.parse("everything")


if __name__ == "__main__":
    unittest.main()


class ShardBegunWithAPreparedStatement(unittest.TestCase):
    def test_a_prepared_statement_a_shard_is_begun_with_is_kept_and_goes_by_its_number_once_kept(self) -> None:
        from hoie_database_client.conn import _with_statements

        statement = codec.request(codec.PING)
        begun = codec.request(codec.SHARD, codec.SHARD_BEGIN_WITH, None, codec.request(codec.PREPARED, 7, statement, ()))
        seen: List[Any] = []

        def note(id_: int, inner: Any) -> Any:
            seen.append((id_, inner is not None))
            return None

        short = _with_statements(begun, note)
        self.assertEqual(seen, [(7, True)])
        self.assertEqual(short.args[2].args, (7, None, ()))
        # Begun alone, it holds none.
        alone = codec.request(codec.SHARD, codec.SHARD_BEGIN_WITH, None, None)
        self.assertIs(_with_statements(alone, lambda *_: self.fail("no statement")), alone)
