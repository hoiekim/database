"""What a directory held in this process does that a server does not: it
is opened and closed by the application, one process at a time, and a
client of it is the client of ``hoie-database-client``. That the client works on
it, request by request, is the client's own suite, run in
``clients/python`` with ``DATABASE_TEST_EMBEDDED``."""

from __future__ import annotations

import io
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from typing import Any, List

import hoie_database
from hoie_database import Client, ColumnDef, Config, DbError, ErrorCode, Insert, Query, TableDef, Type, Update, col
from hoie_database import _native


def accounts() -> TableDef:
    return TableDef("accounts").column(ColumnDef("id", Type.INT)).column(ColumnDef("balance", Type.INT)).primary_key(["id"])


def balances(db: Client) -> List[Any]:
    return db.query(Query.table("accounts").whole()).column("balance")


def number_before(report: str, line: str, after: str) -> int:
    """The number in ``report`` right before ``after``, on the line that
    begins with ``line``."""
    found = next(l for l in report.split("\n") if l.startswith(line))
    return int(found[: found.index(after)].strip().replace(",", " ").split()[-1])


class Directory(unittest.TestCase):
    def setUp(self) -> None:
        dir = tempfile.mkdtemp(prefix="hoie-database-test-")
        self.addCleanup(shutil.rmtree, dir, True)
        self.path = os.path.join(dir, "data")

    def elsewhere(self, script: str) -> str:
        """Runs ``script`` in a Python process of its own, with this
        package as ``hoie_database`` and the directory as ``path``: what it
        printed. It fails the test if it fails, or if it does not end of
        itself within a minute."""
        program = f"import hoie_database\npath = {self.path!r}\n{script}"
        done = subprocess.run([sys.executable, "-c", program], capture_output=True, text=True, timeout=60, env=dict(os.environ, PYTHONPATH=os.pathsep.join(sys.path)))
        if done.returncode != 0:
            raise RuntimeError(done.stderr)
        return done.stdout.strip()

    def code(self, expected: ErrorCode, call: Any, *args: Any) -> DbError:
        with self.assertRaises(DbError) as caught:
            call(*args)
        self.assertEqual(caught.exception.code, expected, caught.exception)
        return caught.exception

    def test_a_client_of_the_directory_is_the_client_of_hoie_database_client_and_its_owner(self) -> None:
        with hoie_database.open(self.path) as here:
            db = here.database("shop")
            self.assertIsInstance(db, Client)
            db.create_table(accounts())
            db.insert(Insert.into("accounts").set("id", 1).set("balance", 10))
            db.transaction(lambda tx: tx.update(Update.table("accounts").key([1]).set("balance", 11)))
            self.assertEqual(balances(db), [11])

            # Whoever holds the directory is its administrator, with no
            # password.
            admin = here.admin()
            self.code(ErrorCode.INVALID_REQUEST, admin.admin.create_database, "other", "")
            admin.admin.create_database("other", "other-password")
            self.assertEqual(sorted(admin.admin.list_databases()), ["other", "shop"])
            admin.admin.drop_database("other")
            self.assertEqual(admin.admin.list_databases(), ["shop"])
            # A dump is a server's, streamed to a connection.
            dump = self.code(ErrorCode.INVALID_REQUEST, admin.admin.dump, io.BytesIO())
            self.assertIn("database dump", dump.message)
            # A name that cannot be a database's is refused as a server
            # refuses it.
            self.code(ErrorCode.INVALID_REQUEST, here.database, "no/such name")

    def test_what_was_committed_is_there_when_the_directory_is_opened_again(self) -> None:
        here = hoie_database.open(self.path)
        db = here.database("shop")
        db.create_table(accounts())
        db.insert(Insert.into("accounts").set("id", 1).set("balance", 10))
        here.close()

        # Opened again after a clean close, in this process. Then written
        # to by another that ends without closing, as a process that is
        # killed ends, and with its client idle: an idle client keeps no
        # process alive. The next opening replays the log.
        with hoie_database.open(self.path) as here:
            self.assertEqual(balances(here.database("shop")), [10])
        self.elsewhere('hoie_database.open(path).database("shop").insert(hoie_database.Insert.into("accounts").set("id", 2).set("balance", 20))')
        with hoie_database.open(self.path) as here:
            self.assertEqual(balances(here.database("shop")), [10, 20])

    def test_one_process_has_the_directory_at_a_time(self) -> None:
        here = hoie_database.open(self.path)
        here.database("shop").close()
        with self.assertRaisesRegex(OSError, "in use"):
            hoie_database.open(self.path)
        with self.assertRaisesRegex(RuntimeError, "in use"):
            self.elsewhere("hoie_database.open(path)")
        here.close()
        self.assertEqual(self.elsewhere("with hoie_database.open(path) as here: print(','.join(here.admin().admin.list_databases()))"), "shop")

    def test_closing_the_directory_ends_the_clients_made_from_it(self) -> None:
        here = hoie_database.open(self.path)
        db = here.database("shop")
        db.ping()
        here.close()
        self.code(ErrorCode.UNAVAILABLE, db.ping)
        self.code(ErrorCode.UNAVAILABLE, here.database, "shop")
        here.close()

    def test_a_database_that_was_dropped_is_gone_for_those_who_held_it(self) -> None:
        with hoie_database.open(self.path) as here:
            db = here.database("shop")
            db.create_table(accounts())
            here.admin().admin.drop_database("shop")
            self.code(ErrorCode.UNAVAILABLE, db.query, Query.table("accounts").whole())
            # Asked for again, it is a new one.
            self.assertEqual(here.database("shop").describe(), [])


class Settings(unittest.TestCase):
    def setUp(self) -> None:
        self.dir = tempfile.mkdtemp(prefix="hoie-database-test-")
        self.addCleanup(shutil.rmtree, self.dir, True)

    def test_a_directory_is_opened_as_its_settings_say(self) -> None:
        for cache_mb, sync in [(3, False), (5, True)]:
            archive = os.path.join(self.dir, f"archive-{sync}")
            with hoie_database.open(os.path.join(self.dir, f"data-{sync}"), cache_mb=cache_mb, sync=sync, lock_wait=0.2, archive=archive) as here:
                db = here.database("shop")
                db.create_table(accounts())
                before = number_before(db.admin.stats(), "database shop:", "syncs of the log")
                for id in range(1, 6):
                    db.insert(Insert.into("accounts").set("id", id).set("balance", 0))
                report = db.admin.stats()
                self.assertEqual(number_before(report, "cache:", "pages"), cache_mb * 2**20 // 8192, report)
                # Each of the five commits is synced, or none is.
                synced = number_before(report, "database shop:", "syncs of the log") - before
                self.assertTrue(synced >= 5 if sync else synced == 0, f"{synced} syncs of the log for five commits, with sync {sync}")
                self.assertTrue(any(line.startswith("archive of shop:") for line in report.split("\n")), report)
                # A write waits for the write lock as long as the directory says.
                tx = db.begin()
                tx.update(Update.table("accounts").key([1]).set("balance", 1))
                with self.assertRaises(DbError) as waited:
                    here.database("shop").insert(Insert.into("accounts").set("id", 9).set("balance", 0))
                self.assertEqual(waited.exception.code, ErrorCode.LOCK_TIMEOUT)
                self.assertIn("waited 200ms for the write lock", waited.exception.message)
                tx.rollback()
            self.assertTrue(os.listdir(archive), f"nothing was archived in {archive}")
        # Unless given, or given as None, each setting is a server's.
        with hoie_database.open(os.path.join(self.dir, "data"), cache_mb=None) as here:
            self.assertEqual(number_before(here.admin().admin.stats(), "cache:", "pages"), 32 * 2**20 // 8192)

    def test_a_client_runs_its_transactions_beside_other_writers_as_its_optimistic_runs_say(self) -> None:
        with hoie_database.open(os.path.join(self.dir, "data")) as here:
            here.database("shop").create_table(accounts())
            # A writer whose transactions wait a moment for the write lock,
            # and fail with LOCK_TIMEOUT if another writer holds it.
            other = here.database("shop", lock_wait=0.05)

            def how(db: Client) -> List[str]:
                """What became of a write made by another writer while
                ``db``'s transaction runs, after its first statement: one
                for each run of the transaction."""
                outcome: List[str] = []

                def work(tx: Any) -> None:
                    # A row that the other writer's never is: its write
                    # does not make this run conflict.
                    tx.get("accounts", [0])
                    try:
                        other.exclusive(lambda mine: mine.insert(Insert.into("accounts").set("id", len(balances(other)) + 1).set("balance", 0)))
                        outcome.append("beside")
                    except DbError as e:
                        self.assertEqual(e.code, ErrorCode.LOCK_TIMEOUT, e)
                        self.assertIn("waited 50ms for the write lock", e.message)
                        outcome.append("locked")

                db.transaction(work)
                return outcome

            # Unless set, a transaction runs beside the other writers and
            # holds nobody up; with 0 runs it holds the write lock from its
            # start, and the other writer times out waiting for it.
            self.assertEqual(how(here.database("shop")), ["beside"])
            self.assertEqual(how(here.database("shop", optimistic_runs=None)), ["beside"])
            self.assertEqual(how(here.database("shop", optimistic_runs=0)), ["locked"])

    def test_a_directory_logs_its_slow_statements_and_plans_its_queries_as_its_settings_say(self) -> None:
        def read(plan: bool, slow: bool) -> str:
            path = tempfile.mkdtemp(dir=self.dir)
            program = f"""import hoie_database
from hoie_database import *
with hoie_database.open({path!r}, plan={plan!r}, slow_statement={0 if slow else None!r}) as here:
    db = here.database("shop")
    db.create_table(TableDef("items").column(ColumnDef("id", Type.INT)).primary_key(["id"]))
    for id in range(1, 11):
        db.insert(Insert.into("items").set("id", id))
    db.query(Query.table("items").planned().filter(col("id").eq(3)))
"""
            done = subprocess.run([sys.executable, "-c", program], capture_output=True, text=True, timeout=60, env=dict(os.environ, PYTHONPATH=os.pathsep.join(sys.path)))
            self.assertEqual(done.returncode, 0, done.stderr)
            return done.stderr

        def query(log: str) -> str:
            lines = [line for line in log.split("\n") if line.startswith("database: slow:") and "query" in line]
            self.assertTrue(lines, f"no slow query in {log}")
            return lines[0]

        # Planned, the query reads the one row its key names; not, the whole table.
        self.assertRegex(query(read(True, True)), r"read 0 index entries and 1 rows; chose ")
        self.assertRegex(query(read(False, True)), r"read 0 index entries and 10 rows$")
        self.assertNotIn("database: slow:", read(True, False))

    def test_settings_that_cannot_be_are_refused_before_anything_is_opened(self) -> None:
        path = os.path.join(self.dir, "data")
        for settings, why in [
            (dict(cache_mb=-1), "cache_mb"),
            (dict(cache_mb=1.5), "cache_mb"),
            (dict(cache_mb=True), "cache_mb"),
            (dict(lock_wait=float("nan")), "lock_wait"),
            (dict(slow_statement=-1), "slow_statement"),
            (dict(sync="off"), "sync"),
            (dict(plan=1), "plan"),
            (dict(archive=""), "archive"),
            (dict(archive_keep=36_500 * 86_400 + 1), "36500 days"),
            # More than the module takes.
            (dict(cache_mb=2**64), "more than this machine can address"),
            # What only the module can tell: a page cache of 2^64 bytes or
            # more, which no machine Python runs on can address.
            (dict(cache_mb=2**44), "a page cache of 17592186044416 MB is more than this machine can address"),
        ]:
            with self.assertRaises(DbError) as refused:
                hoie_database.open(path, **settings)  # type: ignore[arg-type]
            self.assertEqual(refused.exception.code, ErrorCode.INVALID_REQUEST)
            self.assertTrue(refused.exception.message.startswith("invalid setting of the directory: "), refused.exception.message)
            self.assertIn(why, refused.exception.message)
        # One that is not a setting at all is refused as Python refuses it.
        with self.assertRaises(TypeError):
            hoie_database.open(path, cache=3)  # type: ignore[call-arg]
        self.assertFalse(os.path.exists(path), "a directory was made for settings that were refused")


class Serial(unittest.TestCase):
    def setUp(self) -> None:
        self.dir = tempfile.mkdtemp(prefix="hoie-database-test-")
        self.addCleanup(shutil.rmtree, self.dir, True)

    def test_serial_begins_a_serial_transaction_on_the_directory_s_connection(self) -> None:
        directory = _native.open(os.path.join(self.dir, "native"))
        self.addCleanup(directory.close)
        shop = directory.database("shop")
        begun: List[int] = []

        class Counted:
            """A connection of the directory that counts the serial
            transactions it begins."""

            def __init__(self) -> None:
                self.connection = shop.connect()

            def call(self, frame: bytes, timeout: Any) -> bytes:
                return self.connection.call(frame, timeout)

            def begin_serial(self, lock_wait_ms: int, timeout: Any) -> bytes:
                begun.append(lock_wait_ms)
                return self.connection.begin_serial(lock_wait_ms, timeout)

            def close(self) -> None:
                self.connection.close()

        config = Config("", 0, "shop")
        config.lock_wait = 7
        db = Client.connect(config, Counted)
        self.addCleanup(db.close)
        db.create_table(accounts())
        db.insert(Insert.into("accounts").set("id", 1).set("balance", 100))

        def withdraw(tx: Any) -> int:
            seen: int = tx.get("accounts", [1])["balance"]
            tx.update(Update.table("accounts").key([1]).set("balance", col("balance") - 30))
            return seen

        self.assertEqual((db.serial(withdraw), begun), (100, [7000]))
        self.assertEqual(balances(db), [70])

        def refuse(tx: Any) -> None:
            tx.update(Update.table("accounts").key([1]).set("balance", 0))
            raise RuntimeError("insufficient funds")

        with self.assertRaisesRegex(RuntimeError, "insufficient funds"):
            db.serial(refuse)
        self.assertEqual((balances(db), len(begun)), ([70], 2))

        # A client of ``Embedded`` does the same.
        with hoie_database.open(os.path.join(self.dir, "data")) as here:
            held = here.database("shop")
            held.create_table(accounts())
            self.assertEqual(held.serial(lambda tx: tx.insert(Insert.into("accounts").set("id", 1).set("balance", 1)).affected), 1)


if __name__ == "__main__":
    unittest.main()
