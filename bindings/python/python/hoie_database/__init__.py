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

import os
import threading
import weakref
from typing import Any, List, Optional, Tuple, Union

from hoie_database_client import *
from hoie_database_client import Client, Config, DbError, ErrorCode
from hoie_database_client import __all__ as _client_names

from . import _native

# ``open`` is left out, so that ``from hoie_database import *`` does not hide the
# built-in of that name: it is ``hoie_database.open``.
__all__ = ["Embedded", *_client_names]


#: The longest an archive keeps commits for, short of for ever, in days.
_ARCHIVE_KEEP_DAYS = 36_500


#: How the message of a setting that cannot be begins, here and from the module.
_INVALID_SETTING = "invalid setting of the directory: "


def _bad_setting(why: str) -> DbError:
    return DbError(ErrorCode.INVALID_REQUEST, _INVALID_SETTING + why)


def _seconds(name: str, value: Optional[float]) -> Optional[float]:
    if value is None:
        return None
    if isinstance(value, bool) or not isinstance(value, (int, float)) or not (0 <= value < 2**64):
        raise _bad_setting(f"{name} is not a number of seconds from 0 up: {value!r}")
    return float(value)


def _flag(name: str, value: Optional[bool]) -> Optional[bool]:
    if value is not None and not isinstance(value, bool):
        raise _bad_setting(f"{name} is not True or False: {value!r}")
    return value


def open(
    path: str,
    *,
    cache_mb: Optional[int] = None,
    sync: Optional[bool] = None,
    lock_wait: Optional[float] = None,
    slow_statement: Optional[float] = None,
    plan: Optional[bool] = None,
    archive: Union[str, "os.PathLike[str]", None] = None,
    archive_every: Optional[float] = None,
    archive_keep: Optional[float] = None,
) -> "Embedded":
    """Opens the databases of the directory at ``path``, creating it if it
    is not there and recovering each database, as a server does when it
    starts. One process has a directory at a time: while this one holds
    it, another process, or a server, cannot open it (``OSError``).

    The rest are a server's settings (``docs/OPERATIONS.md`` in the
    repository, "The server"), each a server's default where it is not
    given, or given as ``None``; times are in seconds:

    - ``cache_mb``: memory for cached pages, shared by every database, in
      MB (32).
    - ``sync``: whether a commit waits for the disk (``True``). ``False``
      is for tests: a crash can then lose the last moments of commits,
      never corrupt them.
    - ``lock_wait``: how long a write that is not in a transaction waits
      for the database's write lock (30).
    - ``slow_statement``: a statement that takes this long or longer is
      written to the process's standard error, with what it read (none).
    - ``plan``: whether a query that names no way in has one chosen for it
      (``True``); ``False``: it reads its whole table.
    - ``archive``: a directory to keep the log in beyond its checkpoints,
      so that a database can be restored as it stood at a moment (none).
    - ``archive_every``: with an archive, the longest a commit waits
      before its log file is copied there (60); 0 leaves it to the
      ordinary checkpoints.
    - ``archive_keep``: with an archive, how far back it restores to (7
      days); 0 keeps everything, for ever. At most 36500 days.

    A setting that cannot be is a ``DbError`` (``INVALID_REQUEST``),
    raised before anything is opened."""
    if cache_mb is not None and (isinstance(cache_mb, bool) or not isinstance(cache_mb, int) or cache_mb < 0):
        raise _bad_setting(f"cache_mb is not a whole number of megabytes from 0 up: {cache_mb!r}")
    if cache_mb is not None and cache_mb >= 2**64:
        # More than the module takes, and than any machine addresses.
        raise _bad_setting(f"a page cache of {cache_mb} MB is more than this machine can address")
    keep = _seconds("archive_keep", archive_keep)
    if keep is not None and keep > _ARCHIVE_KEEP_DAYS * 86_400:
        raise _bad_setting(f"an archive keeps commits for at most {_ARCHIVE_KEEP_DAYS} days, or for ever (0): {keep} seconds")
    if archive is not None:
        if not isinstance(archive, (str, os.PathLike)) or os.fspath(archive) == "":
            raise _bad_setting("archive is not the path of a directory")
    settings = dict(
        cache_mb=cache_mb,
        sync=_flag("sync", sync),
        lock_wait=_seconds("lock_wait", lock_wait),
        slow_statement=_seconds("slow_statement", slow_statement),
        plan=_flag("plan", plan),
        archive=None if archive is None else os.fspath(archive),
        archive_every=_seconds("archive_every", archive_every),
        archive_keep=keep,
    )
    try:
        directory = _native.open(path, **settings)
    except ValueError as e:
        # Settings only the module could tell cannot be, as a page cache
        # larger than this machine can address.
        if str(e).startswith(_INVALID_SETTING):
            raise DbError(ErrorCode.INVALID_REQUEST, str(e)) from None
        raise
    return Embedded(directory)


class Embedded:
    """The databases of one data directory, open in this process. Used as
    a context manager, it is closed at the end of the block."""

    def __init__(self, directory: _native.Directory) -> None:
        self._directory = directory
        self._lock = threading.Lock()
        #: The clients made here, to be closed with the directory.
        self._made: List[Tuple["weakref.ref[Client]", "weakref.ref[_native.Database]"]] = []

    def database(self, name: str, *, pool_size: Optional[int] = None, statement_timeout: Optional[float] = None, lock_wait: Optional[float] = None, optimistic_runs: Optional[int] = None) -> Client:
        """A client of the database ``name``, as its owner: the database is
        created if there is none of that name. It is a client of the
        database as it is now: if the database is dropped, or restored
        over, ask again. The settings are a ``Config``'s, times in
        seconds; each one not given, or given as None, is a ``Config``'s
        default."""
        return self._client(self._directory.database(name), name, pool_size, statement_timeout, lock_wait, optimistic_runs)

    def admin(self) -> Client:
        """A client on no database: for creating, dropping and listing
        them, and restoring."""
        return self._client(self._directory.admin(), "", None, None, None, None)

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

    def _client(self, database: _native.Database, name: str, pool_size: Optional[int], statement_timeout: Optional[float], lock_wait: Optional[float], optimistic_runs: Optional[int]) -> Client:
        config = Config("", 0, name)
        if pool_size is not None:
            config.pool_size = pool_size
        if statement_timeout is not None:
            config.statement_timeout = statement_timeout
        if lock_wait is not None:
            config.lock_wait = lock_wait
        if optimistic_runs is not None:
            config.optimistic_runs = optimistic_runs
        client = Client.connect(config, database.connect)
        with self._lock:
            self._made = [(c, d) for c, d in self._made if c() is not None]
            self._made.append((weakref.ref(client), weakref.ref(database)))
        return client
