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
from hoie_database import Client, ColumnDef, DbError, ErrorCode, Insert, Query, TableDef, Type, Update


def accounts() -> TableDef:
    return TableDef("accounts").column(ColumnDef("id", Type.INT)).column(ColumnDef("balance", Type.INT)).primary_key(["id"])


def balances(db: Client) -> List[Any]:
    return db.query(Query.table("accounts")).column("balance")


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
            self.code(ErrorCode.UNAVAILABLE, db.query, Query.table("accounts"))
            # Asked for again, it is a new one.
            self.assertEqual(here.database("shop").describe(), [])


if __name__ == "__main__":
    unittest.main()
