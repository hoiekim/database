"""The client: statements, transactions, named locks, administration."""

from __future__ import annotations

import datetime as _dt
import enum
import itertools
import threading
import time
from dataclasses import dataclass
from typing import Any, Callable, Dict, Iterable, Iterator, List, Mapping, Optional, Protocol, Sequence, Tuple, TypeVar, Union, overload

from . import ast, codec
from .builders import ColumnDef, Delete, IndexDef, Insert, Query, TableDef, Update, _column, _index, _table
from .conn import Config, Connector, Lease, Pool
from .errors import DbError, ErrorCode
from .shards import Across, Shards
from .values import Timestamp

T = TypeVar("T")


class Sink(Protocol):
    """Where a dump is written: a binary file, or anything with these two."""

    def write(self, data: bytes, /) -> Any: ...

    def flush(self) -> Any: ...


class Source(Protocol):
    """Where a dump is read from: a binary file, or anything that reads so."""

    def read(self, size: int, /) -> bytes: ...

#: What ``explain`` answers: four figures, and the way in.
_EXPLAIN_COLUMNS = ("index_entries", "rows_read", "rows_returned", "micros")
_EXPLAIN_WAY = "way"

#: How many times in all ``Client.transaction`` runs work that came to
#: span the shards of a sharded database, where it cannot become the only
#: writer: it then gives the caller the conflict of the last run.
_RUNS_ACROSS_SHARDS = 24


def _unexpected(what: str) -> DbError:
    return DbError(ErrorCode.CONNECTION, f"the server answered {what} with something else")


class Row(Sequence[Any]):
    """One row of a result: its values in order, also read by column name
    (``row["name"]``)."""

    __slots__ = ("columns", "values")

    def __init__(self, columns: Sequence[str], values: List[Any]) -> None:
        self.columns = columns
        self.values = values

    @overload
    def __getitem__(self, key: int) -> Any: ...

    @overload
    def __getitem__(self, key: str) -> Any: ...

    @overload
    def __getitem__(self, key: slice) -> List[Any]: ...

    def __getitem__(self, key: Union[int, str, slice]) -> Any:
        if isinstance(key, str):
            try:
                return self.values[self.columns.index(key)]
            except ValueError:
                raise KeyError(f"no column {key!r} in the result") from None
        return self.values[key]

    def get(self, name: str, default: Any = None) -> Any:
        """The column's value, or ``default`` if the result has no such column."""
        return self[name] if name in self.columns else default

    def __len__(self) -> int:
        return len(self.values)

    def as_dict(self) -> Dict[str, Any]:
        return dict(zip(self.columns, self.values))

    def __eq__(self, other: object) -> bool:
        if isinstance(other, Row):
            return list(self.columns) == list(other.columns) and self.values == other.values
        return NotImplemented

    def __repr__(self) -> str:
        return f"Row({self.as_dict()!r})"


class Rows(Sequence[Row]):
    """The rows a statement returned, and how many rows it touched."""

    __slots__ = ("columns", "affected", "total", "_rows")

    def __init__(self, rows: ast.RowSet) -> None:
        self.columns: Sequence[str] = tuple(rows.columns)
        #: Rows a write inserted, updated or deleted, whether or not it
        #: returned them; rows a read returned.
        self.affected = rows.affected
        #: For a query built ``with_total``: how many rows there are
        #: before offset and limit.
        self.total = rows.total
        self._rows = [Row(self.columns, values) for values in rows.rows]

    @overload
    def __getitem__(self, index: int) -> Row: ...

    @overload
    def __getitem__(self, index: slice) -> List[Row]: ...

    def __getitem__(self, index: Union[int, slice]) -> Union[Row, List[Row]]:
        return self._rows[index]

    def __len__(self) -> int:
        return len(self._rows)

    def __iter__(self) -> Iterator[Row]:
        return iter(self._rows)

    def first(self) -> Optional[Row]:
        return self._rows[0] if self._rows else None

    def opt(self) -> Optional[Row]:
        """The first row, if there is one."""
        return self.first()

    def one(self) -> Row:
        """The only row. An error if there is none or more than one."""
        if len(self._rows) == 1:
            return self._rows[0]
        if not self._rows:
            raise DbError(ErrorCode.NOT_FOUND, "expected one row, got none")
        raise DbError(ErrorCode.INVALID_REQUEST, "expected one row, got several")

    def column(self, name: Union[str, int] = 0) -> List[Any]:
        """One column of every row: the first, or the one named."""
        return [row[name] for row in self._rows]

    def dicts(self) -> List[Dict[str, Any]]:
        return [row.as_dict() for row in self._rows]

    def __repr__(self) -> str:
        return f"Rows(affected={self.affected}, total={self.total}, rows={self._rows!r})"


def _rows(response: ast.Response) -> Rows:
    if response.kind != codec.R_ROWS:
        raise _unexpected("a statement")
    return Rows(response.value)


def _ok(response: ast.Response) -> None:
    if response.kind != codec.R_OK:
        raise _unexpected("a command")


def _spec(statement: Any, builder: type, spec: type) -> Any:
    if isinstance(statement, builder):
        return getattr(statement, "spec")
    if isinstance(statement, spec):
        return statement
    raise TypeError(f"expected {builder.__name__}, got {statement!r}")


#: A query, an insert, an update or a delete: what can be prepared, and
#: what a batch holds.
Statement = Union[Query, Insert, Update, Delete, ast.QuerySpec, ast.InsertSpec, ast.UpdateSpec, ast.DeleteSpec]


def _statement(statement: Statement) -> ast.Request:
    for kind, builder, spec in (
        (codec.QUERY, Query, ast.QuerySpec),
        (codec.INSERT, Insert, ast.InsertSpec),
        (codec.UPDATE, Update, ast.UpdateSpec),
        (codec.DELETE, Delete, ast.DeleteSpec),
    ):
        if isinstance(statement, (builder, spec)):
            return codec.request(kind, _spec(statement, builder, spec))
    raise TypeError(f"expected a Query, Insert, Update or Delete, got {statement!r}")


def _list(items: Any, what: str) -> Tuple[Any, ...]:
    """A list the caller gave, refusing a string, which would be taken
    for a list of its characters."""
    if isinstance(items, (str, bytes)) or not isinstance(items, Iterable):
        raise TypeError(f"expected a list of {what}, got {items!r}")
    return tuple(items)


_next_prepared = itertools.count(1)
_next_prepared_lock = threading.Lock()


class Prepared:
    """A statement to run many times with different values, as a
    prepared statement is in SQL. Where the values go it says
    ``param(0)``, ``param(1)``, and so on; ``Db.execute`` then runs it
    with a value for each.

    Each connection sends the statement to the server once, which keeps
    it as it is decoded; after that only its number and the values
    travel. That is most of what a small request costs either side, so it
    is worth doing for whatever an application runs often: build each
    such statement once, when the application starts, and keep it::

        by_token = Prepared(Query.table("sessions").index("sessions_token", KeyRange.eq([param(0)])))
        session = db.execute(by_token, [token_hash]).opt()

    It belongs to no client or connection, and may be used with any,
    inside a transaction or not, from any thread."""

    __slots__ = ("id", "statement")

    def __init__(self, statement: Statement) -> None:
        self.statement = _statement(statement)
        with _next_prepared_lock:
            #: What connections know it by: unlike any other's in this process.
            self.id = next(_next_prepared)

    def _run(self, params: Iterable[Any]) -> ast.Request:
        """The request that runs it with these values. The statement goes
        along; a connection that has sent it before leaves it out."""
        return codec.request(codec.PREPARED, self.id, self.statement, _list(params, "values, one for each param"))

    def __repr__(self) -> str:
        return f"Prepared({self.id}, {self.statement!r})"


class Batch:
    """Statements to run as one transaction, sent to the server whole:
    see ``Client.batch``. Each method returns a new batch."""

    __slots__ = ("items",)

    def __init__(self, items: Tuple[Tuple[ast.Request, Optional[int]], ...] = ()) -> None:
        self.items = items

    def add(self, statement: Statement) -> "Batch":
        """Adds a statement, to run after those added before it."""
        return Batch(self.items + ((_statement(statement), None),))

    def add_prepared(self, prepared: Prepared, params: Iterable[Any] = ()) -> "Batch":
        """Adds a prepared statement with the values to run it with."""
        return Batch(self.items + ((prepared._run(params), None),))

    def expect(self, rows: int) -> "Batch":
        """Says how many rows the statement added last must affect (a
        query: return). If it affects any other number the batch stops
        there with ``ErrorCode.UNMET``, and nothing of it takes effect.
        This is how a later statement is made to depend on an earlier
        one: debit an account ``filter``ed on its balance and
        ``expect(1)``, and the credit after it happens only if the debit
        did. On an empty batch it does nothing."""
        if isinstance(rows, bool) or not isinstance(rows, int) or not 0 <= rows < 1 << 64:
            raise ValueError(f"a batch expects a number of rows from 0 to 2**64 - 1, not {rows!r}")
        if not self.items:
            return self
        last, _ = self.items[-1]
        return Batch(self.items[:-1] + ((last, rows),))

    def __len__(self) -> int:
        return len(self.items)

    def __repr__(self) -> str:
        return f"Batch({list(self.items)!r})"


@dataclass(frozen=True)
class Explained:
    """What a query made the server read: the answer of ``Db.explain``.

    A query reads the range it names, in order, and filters what that
    gives; one that names none reads a range the server chose from its
    filter, or the whole table. What can be wrong with either is that
    far more is read than the query returns, and these figures say so,
    with the way in that was taken."""

    #: Entries read from indexes: those of an ordered index's range, the
    #: children a tree walk found, a search's hits.
    index_entries: int
    #: Rows read from tables: in key order, through an index, and by
    #: joins and subqueries.
    rows_read: int
    #: Rows the query returned.
    rows_returned: int
    #: How long the server took over it.
    took: _dt.timedelta
    #: The way into each table: the query's own if it named one, then
    #: each the server chose, for the query or for a join or subquery of
    #: it, marked ``chosen``. For example ``"mails" by index
    #: "mails_user_date", chosen``, or ``"mails" by the whole table,
    #: chosen`` where nothing fit.
    way: str


def _explained(response: ast.Response) -> Explained:
    row = _rows(response).one()
    try:
        figures = [max(int(row[name]), 0) for name in _EXPLAIN_COLUMNS]
        way = row[_EXPLAIN_WAY]
    except (KeyError, TypeError, ValueError):
        raise _unexpected("explain") from None
    if not isinstance(way, str):
        raise _unexpected("explain")
    return Explained(figures[0], figures[1], figures[2], _dt.timedelta(microseconds=figures[3]), way)


class Db:
    """What a ``Client`` and a ``Transaction`` have in common, so code that
    reads and writes can be handed either.

    On a ``Client`` each statement is its own transaction: it takes effect
    whole or not at all, and is durable when the call returns."""

    def _call(self, request: ast.Request) -> ast.Response:
        raise NotImplementedError

    def query(self, query: Union[Query, ast.QuerySpec]) -> Rows:
        """Runs a query."""
        return _rows(self._call(codec.request(codec.QUERY, _spec(query, Query, ast.QuerySpec))))

    def query_opt(self, query: Union[Query, ast.QuerySpec]) -> Optional[Row]:
        """Runs a query and gives its first row, if it has one."""
        return self.query(query).opt()

    def query_one(self, query: Union[Query, ast.QuerySpec]) -> Row:
        """Runs a query that must give exactly one row."""
        return self.query(query).one()

    def get(self, table: str, key: Iterable[Any]) -> Optional[Row]:
        """The row with this primary key."""
        return self.query_opt(Query.table(table).key(key))

    def insert(self, insert: Union[Insert, ast.InsertSpec]) -> Rows:
        """Inserts rows. The result holds what ``returning`` asked for
        and, as ``affected``, how many rows were inserted or updated."""
        return _rows(self._call(codec.request(codec.INSERT, _spec(insert, Insert, ast.InsertSpec))))

    def update(self, update: Union[Update, ast.UpdateSpec]) -> Rows:
        return _rows(self._call(codec.request(codec.UPDATE, _spec(update, Update, ast.UpdateSpec))))

    def delete(self, delete: Union[Delete, ast.DeleteSpec]) -> Rows:
        return _rows(self._call(codec.request(codec.DELETE, _spec(delete, Delete, ast.DeleteSpec))))

    def execute(self, prepared: Prepared, params: Iterable[Any] = ()) -> Rows:
        """Runs a prepared statement with a value for each of its
        ``param``s, in order: see ``Prepared``. The result is what the
        statement gives when run as it is: a query's rows, or what a
        write returns."""
        return _rows(self._call(prepared._run(params)))

    def explain(self, query: Union[Query, ast.QuerySpec]) -> Explained:
        """Runs a query and says what it made the server read, instead of
        giving its rows: see ``Explained``. For finding out why a query
        is slow, or whether one will be when the table has grown."""
        statement = codec.request(codec.QUERY, _spec(query, Query, ast.QuerySpec))
        return _explained(self._call(codec.request(codec.EXPLAIN, statement)))

    def explain_prepared(self, prepared: Prepared, params: Iterable[Any] = ()) -> Explained:
        """The same for a prepared query run with these values."""
        return _explained(self._call(codec.request(codec.EXPLAIN, prepared._run(params))))

    def _ddl(self, *args: Any) -> None:
        _ok(self._call(codec.request(codec.DDL, *args)))

    def create_table(self, table: Union[TableDef, ast.TableSpec]) -> None:
        """Creates a table. An error if one of that name exists."""
        self._ddl(codec.CREATE_TABLE, _table(table), False)

    def create_table_if_not_exists(self, table: Union[TableDef, ast.TableSpec]) -> None:
        """Creates a table unless one of that name exists. Does not
        compare the definitions."""
        self._ddl(codec.CREATE_TABLE, _table(table), True)

    def drop_table(self, name: str) -> None:
        self._ddl(codec.DROP_TABLE, name, False)

    def drop_table_if_exists(self, name: str) -> None:
        self._ddl(codec.DROP_TABLE, name, True)

    def add_column(self, table: str, column: Union[ColumnDef, ast.ColumnSpec]) -> None:
        """Adds a column. Existing rows read its default, or NULL."""
        self._ddl(codec.ADD_COLUMN, table, _column(column), False)

    def add_column_if_not_exists(self, table: str, column: Union[ColumnDef, ast.ColumnSpec]) -> None:
        self._ddl(codec.ADD_COLUMN, table, _column(column), True)

    def drop_column(self, table: str, column: str) -> None:
        self._ddl(codec.DROP_COLUMN, table, column, False)

    def drop_column_if_exists(self, table: str, column: str) -> None:
        self._ddl(codec.DROP_COLUMN, table, column, True)

    def create_index(self, table: str, index: Union[IndexDef, ast.IndexSpec]) -> None:
        """Adds an index and fills it from the rows already there."""
        self._ddl(codec.CREATE_INDEX, table, _index(index), False)

    def create_index_if_not_exists(self, table: str, index: Union[IndexDef, ast.IndexSpec]) -> None:
        self._ddl(codec.CREATE_INDEX, table, _index(index), True)

    def drop_index(self, table: str, index: str) -> None:
        self._ddl(codec.DROP_INDEX, table, index, False)

    def drop_index_if_exists(self, table: str, index: str) -> None:
        self._ddl(codec.DROP_INDEX, table, index, True)

    def describe(self) -> List[ast.TableSpec]:
        """Every table's definition as the server holds it."""
        response = self._call(codec.request(codec.DESCRIBE))
        if response.kind != codec.R_TABLES:
            raise _unexpected("describe")
        tables: List[ast.TableSpec] = response.value
        return tables

    def describe_table(self, name: str) -> Optional[ast.TableSpec]:
        """One table's definition, if the table exists."""
        return next((t for t in self.describe() if t.name == name), None)

    def now(self) -> _dt.datetime:
        """The server's clock. Inside a transaction, the moment it began."""
        return Timestamp(self.now_micros()).to_datetime()

    def now_micros(self) -> int:
        """The server's clock, in microseconds since 1970-01-01T00:00:00Z."""
        response = self._call(codec.request(codec.NOW))
        if response.kind != codec.R_TIME:
            raise _unexpected("now")
        micros: int = response.value
        return micros


def _ended() -> DbError:
    return DbError(ErrorCode.TRANSACTION_ABORTED, "the transaction has already ended")


class Transaction(Db):
    """An open transaction. Statements run through it see each other's
    effects; nobody else sees them until ``commit``.

    As a context manager it commits when the block ends and rolls back if
    the block raises. After a statement fails, the transaction can only be
    rolled back, or rolled back to a savepoint taken before the failure."""

    def __init__(self, lease: Optional[Lease], kind: ast.TxnKind = ast.TxnKind.EXCLUSIVE, pending: Optional[int] = None, across: Optional[Across] = None) -> None:
        """``pending`` is the lock wait, in milliseconds, of a transaction
        that is still to begin on the server, with its first statement,
        as a transaction of ``kind``; ``None`` for one that has begun,
        whatever its kind. ``across`` is, in a sharded database, the
        transaction as it is on each shard it has come to, in place of
        ``lease``."""
        self._lease: Optional[Lease] = lease
        self._across = across
        #: Whether, in a sharded database, it has come to more than one shard.
        self.spans_shards = False
        self._lock = threading.Lock()
        self._kind = kind
        self._pending = pending
        #: Whether the server has ended the transaction because a commit
        #: made beside it changed something it had read: it can be run
        #: again. Only an optimistic transaction ever is.
        self.conflicted = False
        # Whether the server refused it a statement for a second shard of
        # a sharded database, as it does a transaction that is its
        # shard's only writer: run beside other writers, it may span them.
        self._several_shards = False

    def _note(self, e: DbError) -> None:
        if e.code == ErrorCode.CONFLICT:
            self.conflicted = True
        elif e.code == ErrorCode.SEVERAL_SHARDS:
            self._several_shards = True

    def _call(self, request: ast.Request) -> ast.Response:
        with self._lock:
            across = self._across
            if across is not None:
                try:
                    return across.call(request)
                except DbError as e:
                    self._note(e)
                    raise
                finally:
                    self.spans_shards = self.spans_shards or across.spans
            lease = self._lease
            if lease is None or lease.conn is None:
                raise _ended()
            conn = lease.conn
            lock_wait_ms, self._pending = self._pending, None
            if lock_wait_ms is not None:
                # Its first statement: the server begins the transaction
                # and runs the statement in it. Whatever it answers, the
                # connection then carries a transaction that has to be
                # ended.
                lease.held = True
                request = codec.request(codec.BEGIN_WITH, self._kind, lock_wait_ms, request)
            try:
                return conn.call(request)
            except DbError as e:
                self._note(e)
                raise
            finally:
                if lock_wait_ms is not None and conn.never_left():
                    # Refused here, before it was sent (a value that
                    # cannot be written, a request too large): the server
                    # has begun nothing. The transaction is still to
                    # begin, with whatever statement comes next; were it
                    # taken for begun, that statement would go out alone.
                    self._pending = lock_wait_ms
                    lease.held = False

    def _finish(self, kind: int) -> None:
        with self._lock:
            across, self._across = self._across, None
            if across is not None:
                try:
                    across.finish(kind == codec.COMMIT)
                except DbError as e:
                    self._note(e)
                    raise
                return
            lease, self._lease = self._lease, None
            if lease is None or lease.conn is None:
                raise _ended()
            if self._pending is not None:
                # It ran no statement, so it never began: there is
                # nothing on the server to end.
                self._pending = None
                lease.release()
                return
            try:
                # Whatever the answer, the server has ended the
                # transaction: an error on commit means it was rolled back.
                response = lease.conn.call(codec.request(kind))
            except DbError as e:
                self._note(e)
                raise
            finally:
                lease.held = False
                lease.release()
        _ok(response)

    @property
    def ended(self) -> bool:
        return self._lease is None and self._across is None

    def commit(self) -> None:
        """Makes the transaction's changes permanent and visible. When
        this returns they are on disk."""
        self._finish(codec.COMMIT)

    def rollback(self) -> None:
        self._finish(codec.ROLLBACK)

    def savepoint(self, name: str) -> None:
        """Marks a point to return to with ``rollback_to``."""
        _ok(self._call(codec.request(codec.SAVEPOINT, name)))

    def rollback_to(self, name: str) -> None:
        """Undoes everything since the savepoint, which stays in place.
        Also clears the failed state a statement error left behind."""
        _ok(self._call(codec.request(codec.ROLLBACK_TO, name)))

    def release(self, name: str) -> None:
        """Forgets the savepoint, keeping what was done since."""
        _ok(self._call(codec.request(codec.RELEASE, name)))

    def _abandon(self) -> None:
        if not self.ended:
            try:
                self.rollback()
            except DbError:
                pass

    def __enter__(self) -> "Transaction":
        return self

    def __exit__(self, kind: Any, error: Any, traceback: Any) -> None:
        if kind is not None:
            self._abandon()
        elif not self.ended:
            self.commit()


class LockGuard:
    """A named lock held on the server. See ``Client.lock``. As a context
    manager it unlocks when the block ends."""

    def __init__(self, lease: Lease, name: str) -> None:
        self._lease: Optional[Lease] = lease
        self.name = name

    def unlock(self) -> None:
        """Gives the lock up."""
        lease, self._lease = self._lease, None
        if lease is None or lease.conn is None:
            return
        try:
            _ok(lease.conn.call(codec.request(codec.UNLOCK, self.name)))
            lease.held = False
        finally:
            # Still held, the connection is closed, which gives the lock up too.
            lease.release()

    def __enter__(self) -> "LockGuard":
        return self

    def __exit__(self, *exc: Any) -> None:
        self.unlock()


#: The requests that go straight to a shard of a sharded database, where
#: they are for one.
_ROUTED = frozenset({codec.QUERY, codec.INSERT, codec.UPDATE, codec.DELETE, codec.PREPARED, codec.BATCH})


class Client(Db):
    """A handle on the database, safe to share between threads. It keeps
    a small pool of connections and opens them as they are needed."""

    def __init__(self, config: Config, connector: Optional[Connector] = None) -> None:
        """With a ``connector``, the connections are the ones it opens and
        the address in ``config`` is not used."""
        self.config = config
        self._pool = Pool(config, connector)
        #: What the client keeps of a sharded database, from when a server
        #: says the database is one.
        self._shards = Shards(self._pool)

    @staticmethod
    def lazy(target: Union[str, Config], connector: Optional[Connector] = None) -> "Client":
        """Builds a client from a ``database://`` URL or a ``Config``
        without opening a connection. A malformed URL still raises here;
        connections open on the first request, so a service can start
        while the database is temporarily unreachable."""
        return Client(Config.from_url(target) if isinstance(target, str) else target, connector)

    @staticmethod
    def connect(target: Union[str, Config], connector: Optional[Connector] = None) -> "Client":
        """Connects to a ``database://`` URL or a ``Config``, checking the
        address and the password with one connection. With a
        ``connector``, the connections are the ones it opens, and the
        address is not used."""
        client = Client.lazy(target, connector)
        client.ping()
        return client

    def _call(self, request: ast.Request) -> ast.Response:
        if self._pool.sharded:
            answers = self._on_its_shard(request, 1)
            if answers is not None:
                return answers[0]
        with self._pool.acquire() as conn:
            return conn.call(request)

    def _on_its_shard(self, request: ast.Request, statements: int) -> Optional[List[ast.Response]]:
        """Sends a statement or a batch of a sharded database straight to
        the shard that holds every row it names, or to any shard if it
        reads only reference tables, and gives the answers of its
        ``statements``. Gives ``None`` where there is no such shard: the
        request then goes to the database itself."""
        if request.kind not in _ROUTED:
            return None
        shard = self._shards.shard_for(request)
        if shard is None:
            return None
        try:
            with self._shards.pool(shard).acquire() as conn:
                return conn.call_batch(request, statements) if request.kind == codec.BATCH else [conn.call(request)]
        except DbError as e:
            if e.code != ErrorCode.WRONG_SHARD:
                raise
        # The map this client keeps is old: it is read again, and the
        # request, which the shard did not run, goes the long way this
        # once.
        self._shards.read_again()
        return None

    def ping(self) -> None:
        """Whether the server answers."""
        _ok(self._call(codec.request(codec.PING)))

    def create_sharded_table(self, table: Union[TableDef, ast.TableSpec], key_columns: Iterable[str]) -> None:
        """In a sharded database: creates a table whose rows are split
        between the shards by ``key_columns``, the first columns of its
        primary key. Rows that agree on them are in one shard, and a
        statement that names them runs on that shard alone."""
        spec = _table(table)
        key = _list(key_columns, "column names")
        if not key or tuple(spec.primary_key[: len(key)]) != key:
            raise DbError(
                ErrorCode.INVALID_REQUEST,
                f"the shard key of table {spec.name!r} is the first columns of its primary key {list(spec.primary_key)!r}: not {list(key)!r}",
            )
        _ok(self._call(codec.request(codec.SHARD, codec.SHARD_CREATE_TABLE, spec, len(key), False)))

    def create_reference_table(self, table: Union[TableDef, ast.TableSpec]) -> None:
        """In a sharded database: creates a reference table, copied whole
        into every shard. For small tables read beside the others and
        seldom written: every statement finds it on its own shard, and a
        write to it is made on all of them at once."""
        _ok(self._call(codec.request(codec.SHARD, codec.SHARD_CREATE_TABLE, _table(table), 0, False)))

    def close(self) -> None:
        """Closes idle connections. The client can still be used and will
        reconnect."""
        self._pool.clear()
        self._shards.clear()

    def __enter__(self) -> "Client":
        return self

    def __exit__(self, *exc: Any) -> None:
        self.close()

    # ---- transactions

    def _lock_wait_ms(self) -> int:
        return int(self.config.lock_wait * 1000)

    def _begin(self, kind: ast.TxnKind) -> Transaction:
        lease = self._pool.acquire()
        if self._pool.sharded:
            lease.release()
            return self._across(kind)
        try:
            assert lease.conn is not None
            _ok(lease.conn.call(codec.request(codec.BEGIN, kind, self._lock_wait_ms())))
        except BaseException:
            lease.release()
            raise
        lease.held = True
        return Transaction(lease, kind)

    def _begin_later(self, kind: ast.TxnKind) -> Transaction:
        """A transaction that begins on the server with its first
        statement: the two travel as one request. Until then nothing has
        been sent, and it reads and holds nothing."""
        lease = self._pool.acquire()
        if self._pool.sharded:
            lease.release()
            return self._across(kind)
        return Transaction(lease, kind, self._lock_wait_ms())

    def _across(self, kind: ast.TxnKind) -> Transaction:
        """A transaction of a sharded database, which has begun nowhere:
        it begins on each shard its statements come to, and on none
        before."""
        return Transaction(None, kind, across=Across(self._shards, self._pool, kind, self._lock_wait_ms()))

    def begin(self) -> Transaction:
        """Starts a transaction that is the database's only writer until
        it ends. It waits for any other writer to finish, and every other
        writer then waits for it: keep it short. Its commit cannot
        conflict."""
        return self._begin(ast.TxnKind.EXCLUSIVE)

    def begin_optimistic(self) -> Transaction:
        """Starts a transaction that may write and holds nobody up: it
        runs beside other writers, on a copy of the database that only it
        sees. Its ``commit`` checks that no commit made meanwhile has
        changed anything it was told; if one has, the commit fails with
        ``ErrorCode.CONFLICT``, nothing of the transaction takes effect,
        and it can be run again. ``transaction`` does all of that."""
        return self._begin(ast.TxnKind.OPTIMISTIC)

    def begin_read(self) -> Transaction:
        """Starts a transaction that only reads. It sees the database as
        of this moment whatever is written meanwhile, and blocks nobody."""
        return self._begin(ast.TxnKind.READ)

    def transaction(self, work: Callable[[Transaction], T]) -> T:
        """Runs ``work(tx)`` in a writing transaction: commits if it
        returns, rolls back if it raises. The result is as if nothing
        else had written while it ran.

        ``work`` may be called more than once. It runs first beside other
        writers (see ``begin_optimistic``), so that it holds nobody up
        while it waits for its statements' answers. If another writer's
        commit then proves to have changed something it read, that run is
        undone whole and ``work`` is called again: once more the same
        way, and after that as the database's only writer, which cannot
        fail so. ``work`` should therefore do nothing but talk to the
        database through the transaction it is given; use ``exclusive``
        for work that must run exactly once.

        In a sharded database, a transaction that comes to several shards
        cannot be the only writer of them all. Once a run has come to
        several, or its run as the only writer is refused a second shard
        (``ErrorCode.SEVERAL_SHARDS``), ``work`` is run beside the other
        writers again for as long as it conflicts, up to 24 runs in all,
        after which the last conflict is raised.

        How many runs it gets beside the others is
        ``Config.optimistic_runs``, 2 unless set. While more than a third
        of this client's transactions conflict on their first run, a
        second such run would mostly conflict again, and a transaction
        that conflicts goes straight to the write lock instead; and only
        one transaction in eight is then run beside the others at all,
        which is enough to notice when the conflicts are over.

        The transaction begins on the server with its first statement,
        not when ``work`` is called: the two are sent as one request.
        What it sees of the database is as of that statement. (For
        statements that need no answers from each other, ``batch`` sends
        the whole transaction as one.)"""
        pool = self._pool
        # Where conflicts are the rule, a run beside the others mostly
        # conflicts: a second such run is not made, and of the first runs
        # only enough to notice when that is over.
        first = pool.first_run()
        runs = 0
        conflict: Optional[Exception] = None
        # Whether a run came to several shards: none can then be the only
        # writer.
        across = False
        for run in range(self.config.optimistic_runs):
            if (first is None) if run == 0 else pool.contended():
                break
            runs += 1
            tx = self._begin_later(ast.TxnKind.OPTIMISTIC)
            try:
                value = work(tx)
            except BaseException as e:
                conflicted = tx.conflicted
                tx._abandon()
                if not conflicted or not isinstance(e, Exception):
                    raise
                conflict = e
            else:
                try:
                    tx.commit()
                except DbError as e:
                    if e.code != ErrorCode.CONFLICT:
                        raise
                    conflict = e
                else:
                    if run == 0:
                        pool.note_first_run(False, first or 1)
                    return value
            if run == 0:
                pool.note_first_run(True, 1)
            if tx.spans_shards:
                across = True
                break
        if not across:
            runs += 1
            tx = self._begin_later(ast.TxnKind.EXCLUSIVE)
            try:
                value = work(tx)
                tx.commit()
            except BaseException as e:
                tx._abandon()
                if not tx._several_shards or not isinstance(e, Exception):
                    raise
            else:
                return value
        # The transaction came to a second shard of a sharded database,
        # so no run of it can be the only writer: it is run beside the
        # others for as long as it conflicts, and the caller is given the
        # last conflict once it has been run 24 times in all. After the
        # second run each waits a moment first, more each time up to
        # 10 ms, for the commits it conflicts with to be over.
        for run in range(runs, _RUNS_ACROSS_SHARDS):
            if run > 1:
                time.sleep(min(run, 10) / 1000)
            tx = self._begin_later(ast.TxnKind.OPTIMISTIC)
            try:
                value = work(tx)
            except BaseException as e:
                conflicted = tx.conflicted
                tx._abandon()
                if not conflicted or not isinstance(e, Exception):
                    raise
                conflict = e
            else:
                try:
                    tx.commit()
                except DbError as e:
                    if e.code != ErrorCode.CONFLICT:
                        raise
                    conflict = e
                else:
                    return value
        assert conflict is not None
        raise conflict

    def batch(self, batch: Batch) -> List[Rows]:
        """Runs the statements of ``batch`` as one transaction, in one
        request: all of them take effect or none does, nothing else is
        written between them, and they are on disk when this returns.
        Gives one result for each statement, in order.

        This is for a transaction whose statements need nothing from each
        other's answers. Where ``transaction`` talks to the server once
        per statement and may be run again after a conflict, a batch is
        one round trip and runs once, as the database's only writer for
        the moment it takes. A statement can still be made a condition of
        the rest: see ``Batch.expect``. A batch of queries alone reads one
        moment of the database and holds nobody up::

            db.batch(
                Batch()
                .add(Update.table("accounts").key([source]).filter(col("balance").ge(amount)).set("balance", col("balance") - amount))
                .expect(1)
                .add(Update.table("accounts").key([target]).set("balance", col("balance") + amount))
                .expect(1)
            )"""
        if not isinstance(batch, Batch):
            raise TypeError(f"expected a Batch, got {batch!r}")
        if not batch.items:
            return []
        request = codec.request(codec.BATCH, batch.items)
        answers = self._on_its_shard(request, len(batch.items)) if self._pool.sharded else None
        if answers is None:
            with self._pool.acquire() as conn:
                answers = conn.call_batch(request, len(batch.items))
        return [_rows(answer) for answer in answers]

    def exclusive(self, work: Callable[[Transaction], T]) -> T:
        """Runs ``work(tx)``, once, in a transaction that is the
        database's only writer while it runs (see ``begin``). It becomes
        the writer with its first statement, which is when it begins on
        the server."""
        tx = self._begin_later(ast.TxnKind.EXCLUSIVE)
        try:
            value = work(tx)
        except BaseException:
            tx._abandon()
            raise
        tx.commit()
        return value

    def serial(self, work: Callable[[Transaction], T]) -> T:
        """Runs ``work(tx)``, once, in a transaction that is the database's
        only writer while it runs, as ``exclusive`` does, but without
        first waiting for the commits before it to reach the disk: for
        transactions that queue for the same rows.

        An ``exclusive`` transaction shows ``work`` only what is on disk,
        so each begins by waiting for the sync of the one before it, and a
        queue of them moves at one sync apiece. Here ``work`` reads the
        newest commit as it stands, which a crash in the next moment may
        still take back, and nothing leaves this call until that cannot
        happen: what ``work`` returns, or what it raises, is given to the
        caller only once every commit the transaction read is on disk,
        and its own with them. The transactions then follow each other as
        fast as they run and share the syncs. If that never comes to
        pass, because the disk fails first, the call fails with the
        disk's error whatever ``work`` did.

        The price is a rule for ``work``: it must do nothing but talk to
        the database through the transaction it is given, since whatever
        else it did with what it read could be about a commit that, after
        a crash, was never made. What the call returns is safe to act on.

        Only a database held in this process (the package
        ``hoie-database``) has such transactions. Over a connection to a
        server this is ``exclusive``."""
        lease = self._pool.acquire()
        try:
            assert lease.conn is not None
            begun = lease.conn.begin_serial(int(self.config.lock_wait * 1000))
        except BaseException:
            lease.release()
            raise
        if not begun:
            lease.release()
            return self.exclusive(work)
        lease.held = True
        tx = Transaction(lease)
        try:
            value = work(tx)
        except BaseException:
            # What ``work`` raised may rest on what it read, so it is the
            # caller's only once that is on disk, which is what the
            # rollback waits for. If the wait fails (the disk did), the
            # caller is told that, and not what ``work`` made of a commit
            # that may never have been. A transaction ``work`` ended
            # itself has waited already.
            if not tx.ended:
                tx.rollback()
            raise
        tx.commit()
        return value

    def read(self, work: Callable[[Transaction], T]) -> T:
        """The same for a transaction that only reads: ``work`` sees one
        moment of the database, that of its first statement."""
        tx = self._begin_later(ast.TxnKind.READ)
        try:
            return work(tx)
        finally:
            tx._abandon()

    # ---- named locks

    def lock(self, name: str) -> LockGuard:
        """Takes the named lock, waiting as long as it takes. The lock
        belongs to the guard, not to a transaction: it is held until
        ``unlock``. For work that only one process should do at a time,
        such as migrations."""
        while True:
            # Wait in slices, so a statement timeout cannot cut the wait.
            guard = self._lock_for(name, 5_000)
            if guard is not None:
                return guard

    def try_lock(self, name: str) -> Optional[LockGuard]:
        """Takes the named lock if nobody holds it."""
        return self._lock_for(name, 0)

    def _lock_for(self, name: str, wait_ms: int) -> Optional[LockGuard]:
        lease = self._pool.acquire()
        try:
            assert lease.conn is not None
            response = lease.conn.call(codec.request(codec.LOCK, name, wait_ms))
            if response.kind != codec.R_FLAG:
                raise _unexpected("lock")
        except BaseException:
            lease.release()
            raise
        if response.value:
            lease.held = True
            return LockGuard(lease, name)
        lease.release()
        return None

    @property
    def admin(self) -> "Admin":
        """Server-wide operations. Most need the administrator's password."""
        return Admin(self)

    @property
    def roles(self) -> "Roles":
        """The roles of this client's database: who else may connect to
        it, and what they may do. For a client that connected with the
        database's own password or the administrator's, not as a role."""
        return Roles(self)


class Rights(enum.IntFlag):
    """A set of rights a role holds on a table: combine them with ``|``.

    ``READ`` is being shown what rows hold, by any way a statement can
    learn it; ``INSERT``, ``UPDATE`` and ``DELETE`` are the changes to
    rows; ``SCHEMA`` is changing what the table is (its columns and
    indexes, and whether it exists). There is no right to grant rights: a
    database's own password does that, and a role never does."""

    READ = 1
    INSERT = 2
    UPDATE = 4
    DELETE = 8
    SCHEMA = 16
    #: Inserting, updating and deleting: every change to rows.
    WRITE = 2 | 4 | 8
    ALL = 31

    def names(self) -> List[str]:
        """The names of the rights in the set, in the order of their bits."""
        return [name for name, right in _RIGHT_NAMES if self & right]

    @staticmethod
    def parse(text: str) -> "Rights":
        """Reads names separated by commas: the five rights, ``write`` for
        the three that change rows, ``all`` for every one."""
        rights = Rights(0)
        for word in (word.strip() for word in text.split(",")):
            if word == "write":
                rights |= Rights.WRITE
            elif word == "all":
                rights |= Rights.ALL
            else:
                right = dict(_RIGHT_NAMES).get(word)
                if right is None:
                    raise DbError(
                        ErrorCode.INVALID_REQUEST,
                        f"{word!r} is not a right: the rights are read, insert, update, delete and schema, with write for the middle three and all for every one",
                    )
                rights |= right
        return rights


_RIGHT_NAMES = (("read", Rights.READ), ("insert", Rights.INSERT), ("update", Rights.UPDATE), ("delete", Rights.DELETE), ("schema", Rights.SCHEMA))


def _rights(rights: Any) -> int:
    if isinstance(rights, bool) or not isinstance(rights, int):
        raise TypeError(f"expected Rights, got {rights!r}")
    if not 0 <= rights <= Rights.ALL:
        raise ValueError(f"{int(rights)} names a right that does not exist")
    return int(rights)


def _one_table(table: Any) -> str:
    # ``None`` would be every table: that is ``grant_everywhere`` and
    # ``revoke_everywhere``, never a table left out by mistake.
    if not isinstance(table, str):
        raise TypeError(f"expected the name of a table, got {table!r}: rights on every table are given with grant_everywhere and taken with revoke_everywhere")
    return table


@dataclass(frozen=True)
class RoleRights:
    """What a role of the database may do: one entry of ``Roles.list``."""

    role: str
    #: The table the rights are on; ``None`` for the rights the role
    #: holds on every table, which every role is listed with, held or not.
    table: Optional[str]
    rights: Rights


class Roles:
    """The roles of a database. See ``Client.roles``.

    A role is a name with a password of its own and rights on tables. A
    client connects as one by naming it (``Config.role``, ``?role=`` in
    the URL) with the role's password, and each of its statements is then
    refused unless the role holds the right for everything the statement
    would read or change."""

    def __init__(self, client: Client) -> None:
        self._client = client

    def _call(self, *args: Any) -> ast.Response:
        return self._client._call(codec.request(codec.ADMIN, *args))

    def create(self, name: str, password: str) -> None:
        """Makes a role, which may do nothing until it is granted rights."""
        _ok(self._call(codec.CREATE_ROLE, name, password, False))

    def create_if_not_exists(self, name: str, password: str) -> None:
        """Makes a role unless there is one of that name, which is left as
        it is, password and rights."""
        _ok(self._call(codec.CREATE_ROLE, name, password, True))

    def drop(self, name: str) -> None:
        """Removes a role and its rights. Its connections are refused from
        their next statement on."""
        _ok(self._call(codec.DROP_ROLE, name, False))

    def drop_if_exists(self, name: str) -> None:
        _ok(self._call(codec.DROP_ROLE, name, True))

    def set_password(self, name: str, password: str) -> None:
        """Changes a role's password. Connections already open stay open."""
        _ok(self._call(codec.SET_ROLE_PASSWORD, name, password))

    def grant(self, role: str, rights: Rights, table: str) -> None:
        """Gives a role rights on one table."""
        _ok(self._call(codec.GRANT, role, _one_table(table), _rights(rights)))

    def grant_everywhere(self, role: str, rights: Rights) -> None:
        """Gives a role rights on every table of the database, those made
        later included. ``Rights.SCHEMA`` so given is also the right to
        create tables."""
        _ok(self._call(codec.GRANT, role, None, _rights(rights)))

    def revoke(self, role: str, rights: Rights, table: str) -> None:
        """Takes rights on one table from a role. Fails, having changed
        nothing, if the role holds one of them on every table: such a
        right is taken with ``revoke_everywhere``."""
        _ok(self._call(codec.REVOKE, role, _one_table(table), _rights(rights)))

    def revoke_everywhere(self, role: str, rights: Rights) -> None:
        """Takes rights from a role on every table, however they were
        granted. When this returns, no statement that begins runs by them."""
        _ok(self._call(codec.REVOKE, role, None, _rights(rights)))

    def list(self) -> List[RoleRights]:
        """Every role and what it may do, by role and then by table."""
        response = self._call(codec.LIST_ROLES)
        if response.kind != codec.R_ROWS:
            raise _unexpected("list roles")
        listed: List[RoleRights] = []
        for row in response.value.rows:
            if len(row) != 3:
                raise _unexpected("list roles")
            role, table, names = row
            if not isinstance(role, str) or not (table is None or isinstance(table, str)) or not isinstance(names, list):
                raise _unexpected("list roles")
            rights = Rights(0)
            for name in names:
                if not isinstance(name, str):
                    raise _unexpected("list roles")
                rights |= Rights.parse(name)
            listed.append(RoleRights(role, table, rights))
        return listed


@dataclass(frozen=True)
class Moment:
    """A moment of a database's history: what ``Admin.recover`` restores.
    Made by ``Moment.end()``, ``Moment.time(...)`` or ``Moment.position(...)``."""

    #: ``codec.MOMENT_END``, ``codec.MOMENT_TIME`` or ``codec.MOMENT_POSITION``.
    kind: int
    #: The time's microseconds since 1970-01-01T00:00:00Z, or the
    #: position's generation and offset.
    numbers: Tuple[int, ...] = ()

    @staticmethod
    def end() -> "Moment":
        """Every commit the archive holds."""
        return Moment(codec.MOMENT_END)

    @staticmethod
    def time(at: Union[_dt.datetime, Timestamp]) -> "Moment":
        """Every commit made at or before this time. A ``datetime``
        without a zone is taken as UTC."""
        if isinstance(at, _dt.datetime):
            at = Timestamp.from_datetime(at)
        if not isinstance(at, Timestamp):
            raise TypeError(f"expected a datetime or a Timestamp, got {at!r}")
        if not -(1 << 63) <= at.micros < 1 << 63:
            raise ValueError(f"{at.micros} microseconds is not a time the server holds")
        return Moment(codec.MOMENT_TIME, (at.micros,))

    @staticmethod
    def position(generation: int, offset: int) -> "Moment":
        """Every commit up to the one whose record ends here: byte
        ``offset`` of log file ``generation``. ``Admin.archive`` lists
        these, as ``generation:offset``."""
        for n in (generation, offset):
            if isinstance(n, bool) or not isinstance(n, int) or not 0 <= n < 1 << 64:
                raise ValueError(f"a position is two numbers from 0 to 2**64 - 1, not {n!r}")
        return Moment(codec.MOMENT_POSITION, (generation, offset))


def _shards(shards: Any) -> int:
    if isinstance(shards, bool) or not isinstance(shards, int):
        raise TypeError(f"expected a number of shards, got {shards!r}")
    if not 0 <= shards < 1 << 32:
        raise ValueError(f"a request carries a number of shards from 0 to 2**32 - 1, not {shards}")
    return shards


def _keys(tables: Any) -> Tuple[Tuple[str, Tuple[str, ...]], ...]:
    """The tables ``Admin.shard_database`` names, each with its columns,
    from a dict or from (name, columns) pairs. A string, of tables or of
    columns, is refused, as it would be taken for a list of its
    characters."""
    pairs = tables.items() if isinstance(tables, Mapping) else _list(tables, "tables, each (name, columns)")
    keys = []
    for table, columns in pairs:
        if not isinstance(table, str):
            raise TypeError(f"expected a table's name, got {table!r}")
        names = _list(columns, f"column names of table {table!r}")
        if not all(isinstance(column, str) for column in names):
            raise TypeError(f"expected the column names of table {table!r}, got {names!r}")
        keys.append((table, names))
    return tuple(keys)


class Admin:
    """Server-wide operations. See ``Client.admin``."""

    def __init__(self, client: Client) -> None:
        self._client = client

    def _call(self, *args: Any) -> ast.Response:
        return self._client._call(codec.request(codec.ADMIN, *args))

    def create_database(self, name: str, password: str) -> None:
        _ok(self._call(codec.CREATE_DATABASE, name, password, False))

    def create_database_if_not_exists(self, name: str, password: str) -> None:
        _ok(self._call(codec.CREATE_DATABASE, name, password, True))

    def drop_database(self, name: str) -> None:
        """Removes a database and its files."""
        _ok(self._call(codec.DROP_DATABASE, name, False))

    def drop_database_if_exists(self, name: str) -> None:
        _ok(self._call(codec.DROP_DATABASE, name, True))

    def set_password(self, name: str, password: str) -> None:
        _ok(self._call(codec.SET_PASSWORD, name, password))

    def list_databases(self) -> List[str]:
        response = self._call(codec.LIST_DATABASES)
        if response.kind != codec.R_NAMES:
            raise _unexpected("list databases")
        names: List[str] = response.value
        return names

    def checkpoint(self) -> None:
        """Moves everything the log holds into the data file."""
        _ok(self._call(codec.CHECKPOINT))

    def _text(self, sub: int, what: str) -> str:
        return self._text_of(self._call(sub), what)

    @staticmethod
    def _text_of(response: ast.Response, what: str) -> str:
        if response.kind != codec.R_TEXT:
            raise _unexpected(what)
        text: str = response.value
        return text

    def check(self) -> str:
        """Verifies the files of the connection's database, or of every
        database on an administering connection. Returns a report; raises
        if anything is wrong."""
        return self._text(codec.CHECK, "check")

    def stats(self) -> str:
        return self._text(codec.STATS, "stats")

    def base(self, databases: Sequence[str] = ()) -> str:
        """Writes a base of the named databases, or of all of them when
        none is named, to the server's archive: the data file as of a
        checkpoint, which the archived log after it brings to any later
        moment. The server writes one by itself where the archive has
        none; a newer one makes a recovery shorter, and lets what is
        older be removed from the archive. Returns a line for each base."""
        names = _list(databases, "database names")
        response = self._call(codec.BASE, names)
        return self._text_of(response, "base")

    def archive(self, history: str = "", commits: bool = False) -> str:
        """Reads the server's archive and reports what it holds of the
        histories ``history`` names: a database's name, one history's
        name, or nothing for all of them. An error if one is not whole: a
        base or a log file is damaged or missing. With ``commits``, the
        report has a line for every commit: its position in the log, as
        ``Moment.position`` takes it, and its time."""
        return self._text_of(self._call(codec.ARCHIVE, history, commits), "archive")

    def recover(self, from_: str, to: Moment, target: str, replace: bool = False, password: str = "") -> str:
        """Makes the database ``target`` what ``from_`` held at the moment
        ``to``, from the server's archive. ``from_`` is a database's name,
        or the name of one history in the archive. ``target`` must not
        exist unless ``replace`` is given; replaced, it keeps its
        password, and new, it takes ``password``. The server is as it was
        if this fails."""
        if not isinstance(to, Moment):
            raise TypeError(f"expected a Moment, got {to!r}")
        moment = (to.kind,) + to.numbers
        return self._text_of(self._call(codec.RECOVER, from_, moment, target, replace, password), "recover")

    def hold(self, name: str) -> "Held":
        """Holds the named database for a move to another server: once
        this returns it takes no write, and a dump taken from then on
        holds every commit it ever acknowledged. Reads go on. The hold
        lasts as long as the ``Held``: released, or lost with its
        connection or with the server, the database takes writes again.
        See ``move_database``. Needs a server built with clusters."""
        lease = self._client._pool.acquire()
        # Closed when the hold ends, never used again by another.
        lease.held = True
        try:
            assert lease.conn is not None
            _ok(lease.conn.call(codec.request(codec.ADMIN, codec.HOLD, name)))
        except BaseException:
            lease.release()
            raise
        return Held(lease, name)

    def attach(self, name: str, force: bool = False) -> None:
        """Asks a server of a cluster to have the named database,
        restoring it from the cluster's archive if no server has it. With
        ``force``, also when another server has it: for a server that is
        gone for good, at the price of what it committed since its last
        log file reached the archive."""
        _ok(self._call(codec.ATTACH, name, force))

    def detach(self, name: str) -> None:
        """Asks a server of a cluster to let the named database go: all of
        it is then in the cluster's archive, and the next connection to it
        has it restored on whichever server is given it."""
        _ok(self._call(codec.DETACH, name))

    def create_sharded_database(self, name: str, password: str, shards: int) -> None:
        """Asks a server of a cluster to make a database split into
        ``shards`` shards, a power of two: each a database of its own
        with this password, on that server until the cluster moves them
        (``docs/SCALING.md``)."""
        _ok(self._call(codec.CREATE_SHARDED, name, password, _shards(shards), False))

    def create_sharded_database_if_not_exists(self, name: str, password: str, shards: int) -> None:
        _ok(self._call(codec.CREATE_SHARDED, name, password, _shards(shards), True))

    def shard_database(self, name: str, shards: int, tables: Union[Mapping[str, Iterable[str]], Iterable[Tuple[str, Iterable[str]]]] = ()) -> None:
        """Asks a server of a cluster to make database ``name`` sharded
        where it is, of at least ``shards`` shards, with nothing copied
        and writes refused only for moments (``docs/SCALING.md``, section
        7). A database that is not sharded names each of its tables in
        ``tables`` with the columns it is split by, the first of its
        primary key, or none for a reference table: a dict, such as
        ``{"accounts": ["id"], "items": []}``, or (name, columns) pairs,
        sent in their order. A table that may not be what that makes it
        is refused by name, and nothing is changed. Of a sharded
        database, ``tables`` is empty, and shards are split until there
        are ``shards``."""
        _ok(self._call(codec.SHARD_DATABASE, name, _shards(shards), _keys(tables)))

    def dump(self, out: Sink, databases: Sequence[str] = ()) -> int:
        """Writes a dump of the named databases, or of all of them when
        none is named, to ``out``. The dump is each database as of one
        moment, taken without stopping writers. Returns the bytes written."""
        names = _list(databases, "database names")
        written = 0
        with self._client._pool.acquire() as conn:
            conn.send(codec.request(codec.ADMIN, codec.DUMP, names))
            while True:
                response = conn.receive()
                if response.kind == codec.R_CHUNK:
                    out.write(response.value)
                    written += len(response.value)
                elif response.kind == codec.R_OK:
                    conn.settle()
                    out.flush()
                    return written
                elif response.kind == codec.R_ERROR:
                    conn.settle()
                    raise response.value
                else:
                    raise _unexpected("dump")

    def restore(self, source: Source, replace: bool = False) -> None:
        """Loads a dump read from ``source``. Each database in it is
        created; one that already exists is an error unless ``replace``,
        which swaps it for the dump's. Nothing is changed unless the whole
        dump is read and verified."""
        lease = self._client._pool.acquire()
        try:
            conn = lease.conn
            assert conn is not None
            # Until the restore ends, the connection holds a half-loaded dump.
            lease.held = True
            _ok(conn.call(codec.request(codec.ADMIN, codec.RESTORE_BEGIN, replace)))
            while True:
                chunk = source.read(1 << 20)
                if not chunk:
                    break
                _ok(conn.call(codec.request(codec.ADMIN, codec.RESTORE_CHUNK, chunk)))
            try:
                _ok(conn.call(codec.request(codec.ADMIN, codec.RESTORE_END)))
            finally:
                lease.held = False
        finally:
            lease.release()


class Held:
    """A database held for a move: see ``Admin.hold``. As a context
    manager it lets go when the block ends."""

    def __init__(self, lease: Lease, name: str) -> None:
        self._lease: Optional[Lease] = lease
        self.name = name

    def drop_database(self) -> None:
        """Drops the held database, on the connection that holds it, and
        ends the hold. If the hold was lost meanwhile (the server
        restarted, the connection broke), so was the connection, and
        nothing is dropped: a database that took writes since it was
        copied is never removed by this."""
        lease, self._lease = self._lease, None
        if lease is None or lease.conn is None:
            raise DbError(ErrorCode.INVALID_REQUEST, f"database {self.name!r} is no longer held")
        try:
            _ok(lease.conn.call(codec.request(codec.ADMIN, codec.DROP_DATABASE, self.name, False)))
        finally:
            lease.release()

    def release(self) -> None:
        """Lets go of the database, which takes writes again: the
        connection that holds it is closed."""
        lease, self._lease = self._lease, None
        if lease is not None:
            lease.release()

    def __enter__(self) -> "Held":
        return self

    def __exit__(self, *exc: Any) -> None:
        self.release()


class _Pipe:
    """Bytes written on one thread and read on another, with at most
    ``room`` of them in between: a dump that runs ahead of the restore
    reading it waits for it."""

    def __init__(self, room: int) -> None:
        self._room = room
        self._buffer = bytearray()
        self._changed = threading.Condition()
        self._written = False
        self._read = False

    def write(self, data: bytes) -> int:
        view = memoryview(data)
        with self._changed:
            while view:
                while len(self._buffer) >= self._room and not self._read:
                    self._changed.wait()
                if self._read:
                    raise BrokenPipeError("the restore stopped reading")
                n = min(len(view), self._room - len(self._buffer))
                self._buffer += view[:n]
                view = view[n:]
                self._changed.notify_all()
        return len(data)

    def flush(self) -> None:
        pass

    def read(self, n: int = -1) -> bytes:
        with self._changed:
            while not self._buffer and not self._written:
                self._changed.wait()
            n = len(self._buffer) if n < 0 else min(n, len(self._buffer))
            out = bytes(self._buffer[:n])
            del self._buffer[:n]
            self._changed.notify_all()
            return out

    def end_writing(self) -> None:
        with self._changed:
            self._written = True
            self._changed.notify_all()

    def end_reading(self) -> None:
        with self._changed:
            self._read = True
            self._changed.notify_all()


def move_database(source: Client, destination: Client, name: str) -> int:
    """Moves a database from one server to another, with everything it
    holds: tables, rows, counters, roles and its password. ``source`` and
    ``destination`` are clients with each server's administrator's
    password; the source needs a server built with clusters. Returns the
    bytes copied.

    The database takes no write from the moment the move begins: a write
    is answered ``UNAVAILABLE``, and reads go on. It is then copied as it
    stands, and dropped from the source only once the destination holds
    all of it. So every commit acknowledged before the move is at the
    destination after it, and none was acknowledged during it. A move
    that fails, or is cut off, before the destination has been sent the
    end of the restore leaves the database on the source, taking writes
    again, and nothing at the destination.

    The outcomes that are not one of those two come after that. The
    connection to the source lost while it is asked to drop the
    database: whether it did is then not known here. The connection to
    the destination lost once it has been sent the end of the restore:
    whether the destination put the database in place is not known
    here. Either error says so and what to look at, and nothing is
    removed. And a move cut off once the destination has been sent that
    end (this call interrupted, or its process or the source killed)
    may leave the database on both; the source's then takes writes
    again and is the one to keep."""
    if name in destination.admin.list_databases():
        raise DbError(ErrorCode.ALREADY_EXISTS, f"the destination already has a database {name!r}: nothing was moved")
    held = source.admin.hold(name)
    try:
        pipe = _Pipe(1 << 20)
        dumped: List[Any] = []

        def dump() -> None:
            try:
                dumped.append(source.admin.dump(pipe, [name]))
            except Exception as e:
                dumped.append(e)
            finally:
                # The end of the stream, which the restore waits for.
                pipe.end_writing()

        dumping = threading.Thread(target=dump, name="move_database dump", daemon=True)
        dumping.start()
        try:
            # When this ends early, the dump stops at its next write
            # instead of waiting for a reader.
            destination.admin.restore(pipe, replace=False)
        except DbError as e:
            if e.code == ErrorCode.CONNECTION:
                # Lost on the way, the restore's end may have reached the
                # destination, which then put the database in place.
                raise DbError(
                    e.code,
                    f"database {name!r} was not moved: the connection to the destination was lost ({e.message}); it takes writes again here; "
                    f"if the destination now has {name!r} (`database list` there), drop it there",
                ) from None
            raise DbError(e.code, f"database {name!r} was not moved: the destination did not take it: {e.message}") from None
        finally:
            pipe.end_reading()
            dumping.join()
        outcome = dumped[0] if dumped else DbError(ErrorCode.INTERNAL, "the dump ended without an outcome")
        if isinstance(outcome, BaseException):
            # The restore ended on a stream that did: it loaded nothing,
            # or it would have failed. Nothing is left to chance.
            try:
                destination.admin.drop_database_if_exists(name)
            except DbError:
                pass
            code = outcome.code if isinstance(outcome, DbError) else ErrorCode.IO
            why = outcome.message if isinstance(outcome, DbError) else str(outcome)
            raise DbError(code, f"database {name!r} was not moved: the source did not give it whole: {why}")
        copied: int = outcome
    except BaseException:
        held.release()
        raise
    try:
        held.drop_database()
    except DbError as e:
        if e.code == ErrorCode.CONNECTION:
            raise DbError(
                ErrorCode.CONNECTION,
                f"database {name!r} was copied to the destination, and the connection to the source was lost as it was asked to drop it: "
                f"{e.message}. Look at the source (`database list`). If it no longer has {name!r}, the move is done. "
                "If it has, it takes writes again and is the one to keep: drop the copy at the destination",
            ) from None
        # The source refused, and keeps the database: the copy goes.
        try:
            destination.admin.drop_database(name)
            copy = "the copy at the destination was removed"
        except DbError as cleaning:
            copy = f"the copy at the destination could not be removed ({cleaning.message}): drop it there"
        raise DbError(e.code, f"database {name!r} was not moved: the source would not drop it ({e.message}); it takes writes again, and {copy}") from None
    return copied
