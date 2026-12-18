"""``serial`` over a transport that begins serial transactions, scripted
here: what reaches the caller when ``work`` raises and the rollback that
follows fails. The rollback waits for what ``work`` read to reach the
disk; if that fails, the caller is told so, and not what ``work`` made of
commits that may never have been."""

from __future__ import annotations

import struct
import unittest
from typing import List, Optional, Union

from hoie_database_client import Client, Config, DbError, ErrorCode

from . import describe

VECTORS = {v["name"]: v for v in describe.load()["vectors"]}

HELLO = 1
ROLLBACK = 5


def answer(name: str) -> bytes:
    """The frame of a response of the golden vectors, its length first."""
    payload = bytes.fromhex(VECTORS[name]["hex"])
    return struct.pack("<I", len(payload)) + payload


def tag(frame: bytes) -> int:
    """The tag of the request in ``frame``: after its length and its ``timeout_ms``."""
    at = 4
    while frame[at] & 0x80:
        at += 1
    return frame[at + 1]


class Scripted:
    """A connection that begins serial transactions and answers a rollback
    with ``rollback``, a response of the golden vectors. The tags of the
    requests it is sent, and "serial" for each serial transaction begun,
    go to ``asked``."""

    def __init__(self, rollback: str, asked: List[Union[int, str]]) -> None:
        self.rollback = rollback
        self.asked = asked

    def call(self, frame: bytes, timeout: Optional[float]) -> bytes:
        kind = tag(frame)
        self.asked.append(kind)
        if kind == HELLO:
            return answer("response.hello")
        return answer(self.rollback if kind == ROLLBACK else "response.ok")

    def begin_serial(self, lock_wait_ms: int, timeout: Optional[float]) -> bytes:
        self.asked.append("serial")
        return answer("response.ok")

    def close(self) -> None:
        pass


def scripted(rollback: str, asked: List[Union[int, str]]) -> Client:
    return Client.connect(Config("", 0, "test", "", pool_size=1), lambda: Scripted(rollback, asked))


class Insufficient(Exception):
    pass


def work(tx: object) -> None:
    raise Insufficient("insufficient funds")


class SerialRollback(unittest.TestCase):
    def test_the_rollbacks_error_is_given_not_works_when_the_rollback_after_work_fails(self) -> None:
        asked: List[Union[int, str]] = []
        db = scripted("response.error.Io", asked)
        try:
            with self.assertRaises(DbError) as failed:
                db.serial(work)
            self.assertEqual(failed.exception.code, ErrorCode.IO)
            self.assertEqual(asked[-2:], ["serial", ROLLBACK])
        finally:
            db.close()

    def test_works_error_is_given_when_the_rollback_after_it_is_answered(self) -> None:
        asked: List[Union[int, str]] = []
        db = scripted("response.ok", asked)
        try:
            with self.assertRaises(Insufficient):
                db.serial(work)
            self.assertEqual(asked[-2:], ["serial", ROLLBACK])
        finally:
            db.close()


if __name__ == "__main__":
    unittest.main()
