"""The database held in the application's process: the client of
``hoie-database-client``, the one an application connects to a server with, on a
data directory it holds itself.

    import hoie_database
    from hoie_database import ColumnDef, TableDef, Type

    here = hoie_database.open("./data")
    db = here.database("shop")  # a ``Client``; the database is created if it is not there
    db.create_table_if_not_exists(TableDef("items").column(ColumnDef("id", Type.INT)).primary_key(["id"]))
    here.close()

Each of the client's connections is a connection of the directory, in
place of a socket: the client writes the frames it writes to a server,
and the native module answers them as a server would, in this process,
on threads of its own, with the interpreter's lock let go of while it
waits. ``docs/CLIENT.md`` in the repository has what is the same as with
a server and what is not.
"""

from __future__ import annotations

import threading
import weakref
from typing import Any, List, Optional, Tuple

from hoie_database_client import *
from hoie_database_client import Client, Config, DbError, ErrorCode
from hoie_database_client import __all__ as _client_names

from . import _native

# ``open`` is left out, so that ``from hoie_database import *`` does not hide the
# built-in of that name: it is ``hoie_database.open``.
__all__ = ["Embedded", *_client_names]


def open(path: str) -> "Embedded":
    """Opens the databases of the directory at ``path``, creating it if it
    is not there and recovering each database, as a server does when it
    starts. One process has a directory at a time: while this one holds
    it, another process, or a server, cannot open it (``OSError``)."""
    return Embedded(_native.open(path))


class Embedded:
    """The databases of one data directory, open in this process. Used as
    a context manager, it is closed at the end of the block."""

    def __init__(self, directory: _native.Directory) -> None:
        self._directory = directory
        self._lock = threading.Lock()
        #: The clients made here, to be closed with the directory.
        self._made: List[Tuple["weakref.ref[Client]", "weakref.ref[_native.Database]"]] = []

    def database(self, name: str, *, pool_size: Optional[int] = None, statement_timeout: Optional[float] = None, lock_wait: Optional[float] = None) -> Client:
        """A client of the database ``name``, as its owner: the database is
        created if there is none of that name. It is a client of the
        database as it is now: if the database is dropped, or restored
        over, ask again. The settings are a ``Config``'s, in seconds."""
        return self._client(self._directory.database(name), name, pool_size, statement_timeout, lock_wait)

    def admin(self) -> Client:
        """A client on no database: for creating, dropping and listing
        them, and restoring."""
        return self._client(self._directory.admin(), "", None, None, None)

    def close(self) -> None:
        """Writes a checkpoint of every database, so that the next opening
        has nothing to replay, and closes the clients made here. A
        transaction or a lock still held keeps the files open until it
        ends. Not calling this loses nothing: what was committed is in the
        log, and the next opening replays it."""
        with self._lock:
            made, self._made = self._made, []
        for client, database in made:
            held = client()
            if held is not None:
                held.close()
            native = database()
            if native is not None:
                native.release()
        refused = self._directory.close()
        if refused is not None:
            code, message = refused
            raise DbError(ErrorCode(code), message)

    def __enter__(self) -> "Embedded":
        return self

    def __exit__(self, *exc: Any) -> None:
        self.close()

    def _client(self, database: _native.Database, name: str, pool_size: Optional[int], statement_timeout: Optional[float], lock_wait: Optional[float]) -> Client:
        config = Config("", 0, name)
        if pool_size is not None:
            config.pool_size = pool_size
        if statement_timeout is not None:
            config.statement_timeout = statement_timeout
        if lock_wait is not None:
            config.lock_wait = lock_wait
        client = Client.connect(config, database.connect)
        with self._lock:
            self._made = [(c, d) for c, d in self._made if c() is not None]
            self._made.append((weakref.ref(client), weakref.ref(database)))
        return client
