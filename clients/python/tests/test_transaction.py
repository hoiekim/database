"""``transaction`` over a scripted transport whose commit fails with an
error that is not ``CONFLICT``: that error reaches the caller, the work is
not run again, and the client does not count the run as a conflict. As
in the Rust client, only a conflict has the work run again."""

from __future__ import annotations

import unittest
from typing import List

from hoie_database_client import Client, Config, DbError, ErrorCode, Transaction, Update, col

from .test_serial import HELLO, ROLLBACK, answer, tag

PING, BEGIN, COMMIT, BEGIN_WITH = 2, 3, 4, 20


class Scripted:
    """A connection that answers every statement as one that changed a
    row, a commit with ``commit``, and any other command with ``ok``, a response of the golden vectors.
    The tags of the requests it is sent go to ``asked``."""

    def __init__(self, commit: str, asked: List[int]) -> None:
        self.commit = commit
        self.asked = asked

    def call(self, frame: bytes, timeout: object) -> bytes:
        kind = tag(frame)
        self.asked.append(kind)
        if kind == HELLO:
            return answer("response.hello")
        if kind == COMMIT:
            return answer(self.commit)
        if kind in (PING, BEGIN, ROLLBACK):
            return answer("response.ok")
        return answer("response.rows.affected")

    def close(self) -> None:
        pass


class CommitFails(unittest.TestCase):
    def test_an_error_on_commit_other_than_a_conflict_is_given_and_the_work_is_not_run_again(self) -> None:
        asked: List[int] = []
        db = Client.connect(Config("", 0, "test", "", pool_size=1), lambda: Scripted("response.error.Unavailable", asked))
        self.addCleanup(db.close)
        runs: List[int] = []

        def work(tx: Transaction) -> None:
            runs.append(len(runs))
            tx.update(Update.table("accounts").key([1]).set("balance", col("balance") - 30))

        with self.assertRaises(DbError) as failed:
            db.transaction(work)
        self.assertEqual(failed.exception.code, ErrorCode.UNAVAILABLE)
        # Run once, beside the others; no run as the only writer follows.
        self.assertEqual(runs, [0])
        self.assertEqual(asked[asked.index(BEGIN_WITH) :], [BEGIN_WITH, COMMIT])
        self.assertNotIn(BEGIN, asked)
        # Not counted as a conflict: the next transaction's first run is
        # beside the others, as if nothing had happened.
        self.assertEqual(db._pool._conflicts, 0)


if __name__ == "__main__":
    unittest.main()
