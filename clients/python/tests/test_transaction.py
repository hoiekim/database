"""``transaction`` over a scripted transport whose commit fails with an
error that is not ``CONFLICT``: that error reaches the caller, the work is
not run again, and the client does not count the run as a conflict. As
in the Rust client, only a conflict has the work run again.

And over one that answers as a sharded database answers a transaction
that writes in two of its shards: refused as the only writer of them, the
work is run beside the other writers again, 24 times in all at most."""

from __future__ import annotations

import unittest
from typing import Iterable, List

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


EXCLUSIVE = 1


def begun(frame: bytes) -> int:
    """The kind of transaction that the ``BeginWith`` in ``frame`` begins:
    the byte after the request's tag."""
    at = 4
    while frame[at] & 0x80:
        at += 1
    return frame[at + 2]


# What a run of the work below asks, and how a sharded database answers
# it: beside other writers, whose commits conflict with it or do not, and
# as the only writer, which its statement for a second shard cannot be.
BESIDE = ["optimistic", "statement", "commit"]
ALONE = ["exclusive", "statement", "rollback"]
ROWS = "response.rows.affected"
CONFLICTS = [ROWS, ROWS, "response.error.Conflict"]
COMMITS = [ROWS, ROWS, "response.ok"]
REFUSED = [ROWS, "response.error.SeveralShards", "response.ok"]


class Answering:
    """A connection that answers the greeting, and each request after it
    with the next of ``answers``, responses of the golden vectors. What
    it is asked goes to ``asked``: the kind of transaction a statement
    begins, or ``statement``, ``commit`` or ``rollback``."""

    def __init__(self, answers: Iterable[str], asked: List[str]) -> None:
        self.answers = iter(answers)
        self.asked = asked

    def call(self, frame: bytes, timeout: object) -> bytes:
        kind = tag(frame)
        if kind == HELLO:
            return answer("response.hello")
        if kind == BEGIN_WITH:
            self.asked.append("exclusive" if begun(frame) == EXCLUSIVE else "optimistic")
        else:
            self.asked.append({COMMIT: "commit", ROLLBACK: "rollback"}.get(kind, "statement"))
        # A request the script does not expect is answered with an error
        # no test here expects, so that the test fails on it.
        return answer(next(self.answers, "response.error.Internal"))

    def close(self) -> None:
        pass


class Wrapped(Exception):
    pass


class AcrossShards(unittest.TestCase):
    """``transaction`` whose work writes in two shards of a sharded
    database, which lets no transaction be the only writer of both."""

    def client(self, answers: Iterable[str], optimistic_runs: int) -> Client:
        """A client of a database that answers so, and nothing run yet."""
        self.asked: List[str] = []
        self.runs = 0
        db = Client.lazy(Config("", 0, "shop", "", pool_size=1, optimistic_runs=optimistic_runs), lambda: Answering(answers, self.asked))
        self.addCleanup(db.close)
        return db

    def work(self, tx: Transaction) -> int:
        self.runs += 1
        for customer in (1, 2):
            tx.update(Update.table("orders").key([customer, 1]).set("item", 2))
        return self.runs

    def wrapping(self, tx: Transaction) -> int:
        """The same work, raising an error of its own for the database's."""
        try:
            return self.work(tx)
        except DbError as e:
            raise Wrapped(str(e)) from e

    def code(self, expected: ErrorCode, db: Client) -> None:
        with self.assertRaises(DbError) as failed:
            db.transaction(self.work)
        self.assertEqual(failed.exception.code, expected, failed.exception)

    def test_refused_as_the_only_writer_it_runs_beside_the_others_again_and_24_times_in_all(self) -> None:
        db = self.client(CONFLICTS * 2 + REFUSED + CONFLICTS * 21, optimistic_runs=2)
        self.code(ErrorCode.CONFLICT, db)
        self.assertEqual((self.runs, self.asked), (24, BESIDE * 2 + ALONE + BESIDE * 21))
        # Of all those runs the client counts the first as a conflict,
        # and the refusal as neither a conflict nor a commit.
        self.assertEqual(db._pool._conflicts, 2)

    def test_the_run_as_the_only_writer_is_one_of_the_24_wherever_it_comes(self) -> None:
        db = self.client(REFUSED + CONFLICTS * 23, optimistic_runs=0)
        self.code(ErrorCode.CONFLICT, db)
        self.assertEqual((self.runs, self.asked), (24, ALONE + BESIDE * 23))
        self.assertEqual(db._pool._conflicts, 0)
        # As the last of them, it is followed by none, and the conflict
        # given is that of the run before it: told at the commit, or to
        # a statement.
        db = self.client(CONFLICTS * 23 + REFUSED, optimistic_runs=23)
        self.code(ErrorCode.CONFLICT, db)
        self.assertEqual((self.runs, self.asked), (24, BESIDE * 23 + ALONE))
        told = [ROWS, "response.error.Conflict", "response.ok"]
        db = self.client(told * 23 + REFUSED, optimistic_runs=23)
        self.code(ErrorCode.CONFLICT, db)
        self.assertEqual((self.runs, self.asked), (24, ["optimistic", "statement", "rollback"] * 23 + ALONE))

    def test_it_commits_on_the_first_run_beside_the_others_that_does_not_conflict(self) -> None:
        db = self.client(REFUSED + CONFLICTS + COMMITS, optimistic_runs=0)
        self.assertEqual(db.transaction(self.work), 3)
        self.assertEqual(self.asked, ALONE + BESIDE * 2)

    def test_an_error_other_than_a_conflict_ends_it(self) -> None:
        # In a run after the refusal: at its commit, and in the work.
        db = self.client(REFUSED + [ROWS, ROWS, "response.error.Unavailable"], optimistic_runs=0)
        self.code(ErrorCode.UNAVAILABLE, db)
        self.assertEqual((self.runs, self.asked), (2, ALONE + BESIDE))
        db = self.client(REFUSED + [ROWS, "response.error.NotFound", "response.ok"], optimistic_runs=0)
        self.code(ErrorCode.NOT_FOUND, db)
        self.assertEqual((self.runs, self.asked), (2, ALONE + ["optimistic", "statement", "rollback"]))
        # And a run as the only writer that another error refused is not
        # followed by any.
        db = self.client([ROWS, "response.error.InvalidRequest", "response.ok"], optimistic_runs=0)
        self.code(ErrorCode.INVALID_REQUEST, db)
        self.assertEqual((self.runs, self.asked), (1, ALONE))

    def test_the_refusal_and_the_conflicts_are_known_whatever_the_work_raises_for_them(self) -> None:
        # A conflict told to a statement, not at the commit, among them.
        told = [ROWS, "response.error.Conflict", "response.ok"]
        db = self.client(REFUSED + told + COMMITS, optimistic_runs=0)
        self.assertEqual(db.transaction(self.wrapping), 3)
        self.assertEqual(self.asked, ALONE + ["optimistic", "statement", "rollback"] + BESIDE)
        # Conflicting to the end, the caller is given what the work
        # raised for the last conflict.
        db = self.client(REFUSED + told * 23, optimistic_runs=0)
        with self.assertRaises(Wrapped):
            db.transaction(self.wrapping)
        self.assertEqual(self.runs, 24)

    def test_a_commit_refused_for_several_shards_has_it_run_beside_the_others_too(self) -> None:
        db = self.client([ROWS, ROWS, "response.error.SeveralShards"] + COMMITS, optimistic_runs=0)
        self.assertEqual(db.transaction(self.work), 2)
        self.assertEqual(self.asked, ["exclusive", "statement", "commit"] + BESIDE)

    def test_exclusive_gives_the_refusal_to_its_caller(self) -> None:
        db = self.client(REFUSED + COMMITS, optimistic_runs=2)
        with self.assertRaises(DbError) as refused:
            db.exclusive(self.work)
        self.assertEqual(refused.exception.code, ErrorCode.SEVERAL_SHARDS)
        self.assertEqual((self.runs, self.asked), (1, ALONE))


if __name__ == "__main__":
    unittest.main()
