"""A sharded database, as its client sees it: one database, whose
statements the client sends each to the shard that has its rows.

A sharded database is made of shards, each a database on some server of
a cluster. A connection that names the database itself reaches a server
that answers for all of it, at the price of that server sending each
statement on. So a client that is told the database is sharded (the
server's name in its answer to the greeting says so) asks once for its
map, which says how many shards there are and which columns of each
table decide a row's shard, and from then on sends a statement that
names those columns straight to its shard: it then costs what it costs
on any database. Whatever names no one shard still goes to a server that
answers for the whole database. A transaction is begun on each shard a
statement of it comes to, and its statements go straight to their shards
too (``Across``, below).

A shard that is sent a row that is not its own, or a statement for rows
by a key that is not its own, refuses it (``ErrorCode.WRONG_SHARD``):
the map changed, as a split changes it. The client reads the map again,
and the statement goes by the long way that once.

Which shard a statement is for is decided here as the servers decide it
(``protocol/src/shard.rs``; ``docs/PROTOCOL.md``, "The shard map").
Where that cannot be said, the statement goes to the database itself,
which is always right, only slower.
"""

from __future__ import annotations

import datetime as _dt
import itertools
import re
import threading
import uuid as _uuid
from dataclasses import dataclass
from typing import Any, Callable, Dict, FrozenSet, List, Optional, Sequence, Set, Tuple, Union

from . import ast, codec
from .conn import Lease, Pool, call_each
from .errors import DbError, ErrorCode
from .values import Date, Timestamp


def _written(key: Sequence[Any]) -> bytes:
    """The bytes a shard key's values have on the wire, one after another."""
    w = codec.Writer()
    for value in key:
        codec.put_value(w, value)
    return bytes(w.buf)


def key_hash(key: Sequence[Any]) -> int:
    """The hash of a shard key: FNV-1a over the bytes its values have on
    the wire, then mixed, so that keys that differ only in their last
    byte (numbers in a row) do not share their low bits. All of it modulo
    2**32."""
    h = 0x811C9DC5
    for byte in _written(key):
        h = ((h ^ byte) * 0x01000193) & 0xFFFF_FFFF
    h ^= h >> 16
    h = (h * 0x85EBCA6B) & 0xFFFF_FFFF
    h ^= h >> 13
    h = (h * 0xC2B2AE35) & 0xFFFF_FFFF
    return h ^ (h >> 16)


def _low(bits: int) -> int:
    """The low ``bits`` bits of a number."""
    return 0xFFFF_FFFF if bits >= 32 else (1 << bits) - 1


def holds(number: int, bits: int, hash_: int) -> bool:
    """Whether the shard of this number, which holds the keys whose hash
    ends in the low ``bits`` bits of its number, holds a key of this
    hash."""
    return hash_ & _low(bits) == number & _low(bits)


def shard_of(bits: Sequence[int], hash_: int) -> Optional[int]:
    """The shard that holds a key of this hash, among shards that each
    hold the low ``bits[n]`` bits of their number ``n``."""
    return next((n for n, low in enumerate(bits) if holds(n, low, hash_)), None)


#: The types a column of a shard key may be of, by their tags: bool,
#: int, text, bytes, uuid, timestamp and date, whose values have one form
#: on the wire.
_KEY_TYPES = frozenset({1, 2, 5, 6, 7, 8, 9})


def keys(ty: ast.Type) -> bool:
    """Whether a column of this type may be part of a shard key."""
    return ty.tag in _KEY_TYPES


def _type_of(value: Any) -> Optional[int]:
    """The tag of the type a value is written as, of the types a shard key
    may be of; ``None`` for any other. In the order ``codec.put_value``
    tells them apart: a ``bool`` is an ``int`` too, a ``datetime`` a
    ``date``."""
    if isinstance(value, bool):
        return 1
    if isinstance(value, int):
        return 2
    if isinstance(value, str):
        return 5
    if isinstance(value, (bytes, bytearray, memoryview)):
        return 6
    if isinstance(value, _uuid.UUID):
        return 7
    if isinstance(value, (Timestamp, _dt.datetime)):
        return 8
    if isinstance(value, (Date, _dt.date)):
        return 9
    return None


def stored(ty: ast.Type, value: Any) -> Optional[Any]:
    """The value a column of a shard key holds when it is given ``value``,
    if that can be said without the server: a value of the column's own
    type. Any other is for the server to make of what it can, and no
    client can say which shard it falls in; and one that cannot be
    written at all is for the server to refuse."""
    if not keys(ty) or _type_of(value) != ty.tag:
        return None
    try:
        codec.put_value(codec.Writer(), value)
    except (ValueError, TypeError, OverflowError):
        return None
    return value


#: Where a statement of a sharded database is to run: on ``ANY`` one
#: shard (it reads reference tables alone, or no table); on the shards of
#: a ``frozenset``, which hold every row it names; or on ``EVERY`` shard
#: (it does not say which rows it is for by their shard key, or it writes
#: a reference table).
ANY = "any"
EVERY = "every"
Route = Union[str, FrozenSet[int]]


def together(a: Route, b: Route) -> Route:
    """Where two statements of one batch run together, or a statement and
    a query inside it."""
    if a == ANY:
        return b
    if b == ANY:
        return a
    if isinstance(a, frozenset) and isinstance(b, frozenset):
        return a | b
    return EVERY


def one(route: Route) -> Optional[int]:
    """The one shard a statement is for, if it is for one."""
    return next(iter(route)) if isinstance(route, frozenset) and len(route) == 1 else None


@dataclass(frozen=True)
class Split:
    """How one table of a sharded database is split."""

    #: The columns of its shard key, the first of its primary key, with
    #: their types. None for a reference table, which every shard holds
    #: whole.
    key: Tuple[Tuple[str, ast.Type], ...]
    #: Its indexes whose first columns are the shard key's.
    leading: Tuple[str, ...]
    #: All its columns, with their types.
    columns: Tuple[Tuple[str, ast.Type], ...]


#: What ``_known`` gives for an expression whose value needs a row.
_UNKNOWN: Any = object()


def _known(expr: ast.ExprNode, params: Sequence[Any]) -> Any:
    """The value an expression gives without a row: one written in the
    statement, or the one given for a parameter."""
    if isinstance(expr, ast.Lit):
        return expr.value
    if isinstance(expr, ast.Param):
        return params[expr.n] if 0 <= expr.n < len(params) else _UNKNOWN
    return _UNKNOWN


def _key_ranges(split: Split, access: ast.Access) -> Optional[Tuple[ast.KeyRangeSpec, ...]]:
    """The ranges of a query's way in that can fix a shard key: of the
    primary key, or of an index that begins with the shard key."""
    if isinstance(access, ast.Primary):
        return access.ranges
    if isinstance(access, ast.Index) and access.index in split.leading:
        return access.ranges
    return None


def _unnamed(access: ast.Access) -> bool:
    """Whether a query names no way in: the whole of its primary key, in
    order, as a query that leaves the way in to the server asks."""
    return isinstance(access, ast.Primary) and not access.reverse and len(access.ranges) == 1 and access.ranges[0].lower.kind == 0 and access.ranges[0].upper.kind == 0


def _keyed_by_filter(q: ast.QuerySpec, split: Split, params: Sequence[Any]) -> Optional[List[Any]]:
    """The shard key a query names by its filter alone, where it names no
    way in: its filter is a comparison, or an ``and`` of comparisons, each
    of a column of its table with a value of that column's own type,
    written out or given as a parameter, and some say each column of the
    shard key ``=`` one value. Such a filter fails on no row, so the rows
    of other shards, which it would leave out, are not read for it. A
    query that joins is left to every shard."""
    if not split.key or not _unnamed(q.access) or q.joins or q.unnest is not None or q.filter is None:
        return None
    conds: List[ast.ExprNode] = []
    every: List[ast.ExprNode] = [q.filter]
    while every:
        expr = every.pop()
        if isinstance(expr, ast.And):
            every.extend(expr.parts)
        else:
            conds.append(expr)

    # Each condition, as the column it compares, how, and with what: a
    # column of this table only, not one of a query it is inside.
    def own(expr: ast.ExprNode) -> Optional[str]:
        if isinstance(expr, ast.Column) and (expr.table is None or expr.table == q.table or expr.table == q.alias):
            return expr.name
        return None

    compared: List[Tuple[Optional[ast.CmpOp], str, Any]] = []
    for cond in conds:
        if isinstance(cond, ast.Cmp):
            left, right = own(cond.left), own(cond.right)
            if (left is None) == (right is None):
                return None
            value = _known(cond.right if right is None else cond.left, params)
            if value is _UNKNOWN:
                return None
            op: Optional[ast.CmpOp] = cond.op
            column = left if left is not None else right
        elif isinstance(cond, ast.IsNull):
            found = own(cond.expr)
            if found is None:
                return None
            op, column, value = None, found, None
        else:
            return None
        assert column is not None
        ty = next((ty for name, ty in split.columns if name == column), None)
        if ty is None:
            return None
        if value is not None and stored(ty, value) is None and not (ty.tag == 3 and isinstance(value, float)):
            return None
        compared.append((op, column, value))
    key: List[Any] = []
    for column, ty in split.key:
        given = next((value for op, name, value in compared if op in (ast.CmpOp.EQ, ast.CmpOp.IS_NOT_DISTINCT_FROM) and name == column), None)
        value = None if given is None else stored(ty, given)
        if value is None:
            return None
        key.append(value)
    return key


_COUNT = re.compile(r"\+?[0-9]+")
_HEX = re.compile(r"(?:[0-9a-fA-F]{2})*")


@dataclass(frozen=True)
class ShardMap:
    """A sharded database's shard map: its shards, and how each of its
    tables is split."""

    #: One more with each change of the tables' keys or of the shards.
    version: int
    #: For each shard, by its number: how many low bits of a key's hash
    #: say that the key is its own.
    bits: Tuple[int, ...]
    tables: Dict[str, Split]

    @staticmethod
    def parse(text: str, tables: Sequence[ast.TableSpec]) -> "ShardMap":
        """Reads the answer to ``Shard::Map``: a line ``map <version>``, a
        line ``shards <bits>,<bits>,...``, and for each table a line
        ``table <columns of its shard key> <its name, in hexadecimal>``;
        and takes from the tables' definitions what the map needs of
        them. A line whose first word is not one of these is what a later
        version says, and this one does not need."""

        def bad() -> DbError:
            return DbError(ErrorCode.INVALID_REQUEST, "the shard map is not one this client can read")

        def counted(text: str, most: int) -> int:
            """A count as the map writes it: digits, up to ``most``."""
            if not _COUNT.fullmatch(text) or int(text) > most:
                raise bad()
            return int(text)

        version = 0
        bits: Tuple[int, ...] = ()
        split: Dict[str, Split] = {}
        lines = text.split("\n")
        if lines[-1] == "":
            lines.pop()
        for ended in lines:
            line = ended[:-1] if ended.endswith("\r") else ended
            word, space, rest = line.partition(" ")
            if not space:
                raise bad()
            if word == "map":
                version = counted(rest, (1 << 64) - 1)
            elif word == "shards":
                bits = tuple(counted(each, 255) for each in rest.split(","))
            elif word == "table":
                count, gap, hex_name = rest.partition(" ")
                if not gap or not _HEX.fullmatch(hex_name):
                    raise bad()
                key = counted(count, (1 << 64) - 1)
                try:
                    name = bytes.fromhex(hex_name).decode("utf-8")
                except UnicodeDecodeError:
                    raise bad() from None
                # A table the definitions do not hold was dropped, or
                # made, between the two answers: it is found when the map
                # is read again.
                table = next((table for table in tables if table.name == name), None)
                if table is None:
                    continue
                columns = table.primary_key[:key]
                typed: List[Tuple[str, ast.Type]] = []
                for column in columns:
                    found = table.column(column)
                    if found is None:
                        raise bad()
                    typed.append((column, found.type))
                leading = tuple(
                    index.name
                    for index in table.indexes
                    if index.text_config is None
                    and index.summary_names is None
                    and len(index.keys) >= key
                    and all(not k.each and isinstance(k.expr, ast.Column) and k.expr.table is None and k.expr.name == column for k, column in zip(index.keys, columns))
                )
                split[name] = Split(tuple(typed), leading, tuple((column.name, column.type) for column in table.columns))
        if not bits:
            raise bad()
        return ShardMap(version, bits, split)

    def shard_of(self, key: Sequence[Any]) -> Optional[int]:
        """The shard that holds the rows whose shard key has these values."""
        return shard_of(self.bits, key_hash(key))

    def route(self, statement: ast.Request, params: Sequence[Any] = ()) -> Route:
        """Where a statement is to run. A statement that names its shard
        by the key of the rows it is for, with every query inside it
        either on a reference table or on the same shard by its own key,
        runs there and costs what it costs on any database. Anything else
        is for a server that answers for the whole database to take
        apart."""
        kind, args = statement.kind, statement.args
        if kind == codec.PREPARED:
            _, inner, given = args
            return EVERY if inner is None else self.route(inner, given)
        if kind == codec.BATCH:
            route: Route = ANY
            for item, _ in args[0]:
                route = together(route, self.route(item))
            return route
        if kind == codec.QUERY:
            return self._with_inner(self._of_query(args[0], params), statement, params)
        if kind in (codec.UPDATE, codec.DELETE):
            return self._with_inner(self._written(args[0].rows, params), statement, params)
        if kind == codec.INSERT:
            return self._with_inner(self._inserted(args[0], params), statement, params)
        if kind in (codec.DESCRIBE, codec.NOW, codec.PING):
            return ANY
        return EVERY

    def _fixed(self, split: Split, range_: ast.KeyRangeSpec, params: Sequence[Any]) -> Optional[int]:
        """The shard a run of keys falls in, if the range says so: its
        bounds begin with the same values for every column of the shard
        key, each given as it is or as a parameter."""
        if range_.lower.kind == 0 or range_.upper.kind == 0:
            return None
        key = self._given(split, range_.lower.values, params)
        if key is None:
            return None
        # A run of one key, as a lookup by it is, has the same bounds.
        if range_.upper.values is range_.lower.values:
            return self.shard_of(key)
        upper = self._given(split, range_.upper.values, params)
        return self.shard_of(key) if upper is not None and _written(upper) == _written(key) else None

    def _given(self, split: Split, exprs: Sequence[ast.ExprNode], params: Sequence[Any]) -> Optional[List[Any]]:
        """The values the first of ``exprs`` give the columns of a shard key."""
        if len(exprs) < len(split.key):
            return None
        key: List[Any] = []
        for (_, ty), expr in zip(split.key, exprs):
            value = stored(ty, _known(expr, params))
            if value is None:
                return None
            key.append(value)
        return key

    def _of_query(self, q: ast.QuerySpec, params: Sequence[Any]) -> Route:
        """Where the rows one query reads are, by its way in, or by its
        filter where it names none."""
        if not q.table:
            return ANY
        split = self.tables.get(q.table)
        if split is None:
            return EVERY
        if not split.key:
            return ANY
        if _unnamed(q.access):
            key = _keyed_by_filter(q, split, params)
            shard = None if key is None else self.shard_of(key)
            return EVERY if shard is None else frozenset({shard})
        ranges = _key_ranges(split, q.access)
        if ranges is None:
            return EVERY
        shards: Set[int] = set()
        for range_ in ranges:
            shard = self._fixed(split, range_, params)
            if shard is None:
                return EVERY
            shards.add(shard)
        return frozenset(shards) if shards else EVERY

    def _written(self, rows: ast.QuerySpec, params: Sequence[Any]) -> Route:
        """Where an update or a delete of these rows runs: a reference
        table is written on every shard."""
        route = self._of_query(rows, params)
        return EVERY if route == ANY else route

    def _inserted(self, insert: ast.InsertSpec, params: Sequence[Any]) -> Route:
        shards = self.rows_of(insert, params)
        return frozenset(shards) if shards else EVERY

    def rows_of(self, insert: ast.InsertSpec, params: Sequence[Any]) -> Optional[List[int]]:
        """The shard each row of an insert into a table that is split falls
        in, if every row gives its shard key: each column of it as a value
        of the column's type, written out or as a parameter."""
        split = self.tables.get(insert.table)
        if split is None or not split.key or insert.query is not None:
            return None
        places: List[int] = []
        for column, _ in split.key:
            if column not in insert.columns:
                return None
            places.append(insert.columns.index(column))
        shards: List[int] = []
        for row in insert.rows:
            key: List[Any] = []
            for (_, ty), at in zip(split.key, places):
                value = stored(ty, _known(row[at], params)) if at < len(row) else None
                if value is None:
                    return None
                key.append(value)
            shard = self.shard_of(key)
            if shard is None:
                return None
            shards.append(shard)
        return shards

    def _with_inner(self, route: Route, statement: ast.Request, params: Sequence[Any]) -> Route:
        """``route``, held to the queries inside the statement: each must be
        on a reference table, on the one shard the statement is for, or on
        the shard of the statement's own row, whichever that is."""
        own: Optional[ast.QuerySpec] = None
        if statement.kind == codec.QUERY:
            own = statement.args[0]
        elif statement.kind in (codec.UPDATE, codec.DELETE):
            own = statement.args[0].rows
        queries: List[ast.QuerySpec] = []
        inner_queries(statement, queries.append)
        if not queries:
            return route
        # Every other table the statement reads: a column of the
        # statement's own table is known for one only if none of these
        # has a column of its name.
        others = [q.table for q in queries]
        for q in queries:
            inner = self._of_query(q, params)
            if inner == EVERY and own is not None and self._follows(q, own, others):
                inner = ANY
            route = together(route, inner)
        return route

    def _follows(self, inner: ast.QuerySpec, own: ast.QuerySpec, others: Sequence[str]) -> bool:
        """Whether the rows ``inner`` reads are in the shard of the row of
        ``own`` it is read for: both tables are split by keys of the same
        types, and ``inner`` names its shard key by the columns of
        ``own``'s shard key, in order. A join on the shard key is this."""
        theirs, ours = self.tables.get(inner.table), self.tables.get(own.table)
        if theirs is None or ours is None:
            return False
        if not theirs.key or len(theirs.key) != len(ours.key) or any(their[1] != our[1] for their, our in zip(theirs.key, ours.key)):
            return False
        ranges = _key_ranges(theirs, inner.access)
        if ranges is None:
            return False

        # A column of the statement's own table, and of no other it reads:
        # the bounds of a query inside it are worked out for each of its
        # rows, before any row of the query's own is read.
        def of_own(expr: ast.ExprNode, column: str) -> bool:
            if not isinstance(expr, ast.Column) or expr.name != column:
                return False
            if expr.table is not None:
                return expr.table == (own.alias if own.alias is not None else own.table)

            def has(other: str) -> bool:
                split = self.tables.get(other)
                return split is None or any(name == column for name, _ in split.columns)

            return not any(other != inner.table and has(other) for other in others)

        def begins(exprs: Sequence[ast.ExprNode]) -> bool:
            return len(exprs) >= len(ours.key) and all(of_own(expr, column) for expr, (column, _) in zip(exprs, ours.key))

        return bool(ranges) and all(r.lower.kind != 0 and r.upper.kind != 0 and begins(r.lower.values) and begins(r.upper.values) for r in ranges)


def inner_queries(statement: ast.Request, f: Callable[[ast.QuerySpec], None]) -> None:
    """Calls ``f`` with every query inside a statement beside the one that
    names its rows: those it joins, and those in its expressions, at any
    depth."""

    def selects(items: Sequence[ast.Select]) -> None:
        for select in items:
            _in_expr(select.expr, f)

    kind, args = statement.kind, statement.args
    if kind == codec.QUERY:
        _inside(args[0], f)
    elif kind == codec.UPDATE:
        update: ast.UpdateSpec = args[0]
        _inside(update.rows, f)
        for assign in update.set:
            _in_expr(assign.value, f)
        selects(update.returning)
    elif kind == codec.DELETE:
        delete: ast.DeleteSpec = args[0]
        _inside(delete.rows, f)
        selects(delete.returning)
    elif kind == codec.INSERT:
        insert: ast.InsertSpec = args[0]
        if insert.query is None:
            for row in insert.rows:
                for e in row:
                    _in_expr(e, f)
        else:
            f(insert.query)
            _inside(insert.query, f)
        if insert.on_conflict.kind == 2:
            for assign in insert.on_conflict.set:
                _in_expr(assign.value, f)
            if insert.on_conflict.filter is not None:
                _in_expr(insert.on_conflict.filter, f)
        selects(insert.returning)


def _inside(q: ast.QuerySpec, f: Callable[[ast.QuerySpec], None]) -> None:
    """The queries inside a query: see ``inner_queries``."""
    exprs: List[Optional[ast.ExprNode]] = []
    access = q.access
    if isinstance(access, (ast.Primary, ast.Index)):
        for range_ in access.ranges:
            for bound in (range_.lower, range_.upper):
                if bound.kind != 0:
                    exprs.extend(bound.values)
    elif isinstance(access, ast.Walk):
        exprs.extend(e for start in access.start for e in start)
        exprs += [access.prune, access.stop]
    elif isinstance(access, ast.Search):
        exprs += [*access.prefix, access.query]
    for e in exprs:
        if e is not None:
            _in_expr(e, f)
    for join in q.joins:
        f(join.query)
        _inside(join.query, f)
    rest = [q.unnest.expr if q.unnest is not None else None, q.filter, *q.group_by, q.having, *(order.expr for order in q.order_by), *(select.expr for select in q.select)]
    for e in rest:
        if e is not None:
            _in_expr(e, f)


def _in_expr(expr: ast.ExprNode, f: Callable[[ast.QuerySpec], None]) -> None:
    def found(e: ast.ExprNode) -> None:
        if isinstance(e, ast.Subquery):
            f(e.query)
            _inside(e.query, f)

    _visit(expr, found)


#: The expressions directly inside one, by its type: one look-up where a
#: chain of ``isinstance`` would be several, for every node of every
#: statement routed.
_PARTS: Dict[type, Callable[[Any], Sequence[Optional[ast.ExprNode]]]] = {
    ast.Not: lambda e: (e.expr,),
    ast.IsNull: lambda e: (e.expr,),
    ast.Neg: lambda e: (e.expr,),
    ast.Cast: lambda e: (e.expr,),
    ast.And: lambda e: e.parts,
    ast.Or: lambda e: e.parts,
    ast.ListOf: lambda e: e.items,
    ast.Call: lambda e: e.args,
    ast.Cmp: lambda e: (e.left, e.right),
    ast.Arith: lambda e: (e.left, e.right),
    ast.In: lambda e: (e.expr, e.list),
    ast.Like: lambda e: (e.expr, e.pattern),
    ast.Case: lambda e: (*(part for branch in e.branches for part in branch), e.otherwise),
    ast.Agg: lambda e: (e.arg, e.filter),
}


def _visit(e: ast.ExprNode, g: Callable[[ast.ExprNode], None]) -> None:
    """Calls ``g`` with an expression and every expression in it, but not
    those of a query inside it."""
    g(e)
    parts = _PARTS.get(type(e))
    if parts is None:
        return
    for part in parts(e):
        if part is not None:
            _visit(part, g)


def _read_map(whole: Pool) -> ShardMap:
    """The database's map, and its tables' definitions, asked of the
    database itself."""
    with whole.acquire() as conn:
        text = conn.call(codec.request(codec.SHARD, codec.SHARD_MAP))
        if text.kind != codec.R_TEXT:
            raise DbError(ErrorCode.CONNECTION, "the server answered the request for its shard map with something else")
        tables = conn.call(codec.request(codec.DESCRIBE))
        if tables.kind != codec.R_TABLES:
            raise DbError(ErrorCode.CONNECTION, "the server answered describe with something else")
    return ShardMap.parse(text.value, tables.value)


class Shards:
    """What a client keeps of the sharded database it is connected to."""

    def __init__(self, whole: Pool) -> None:
        """``whole`` holds the connections to the database itself."""
        self._whole = whole
        self._map: Optional[ShardMap] = None
        #: Held while the map is read the first time, so that it is read once.
        self._reading = threading.Lock()
        self._lock = threading.Lock()
        #: The connections to each shard this client has sent something,
        #: by the shard's number.
        self._pools: Dict[int, Pool] = {}
        #: Which shard is next asked what any shard can answer.
        self._next = itertools.count()

    def _current(self) -> ShardMap:
        """The map, read through the database itself the first time it is
        asked for. One that could not be read is read again when next
        asked for."""
        known = self._map
        if known is not None:
            return known
        with self._reading:
            if self._map is None:
                self._map = _read_map(self._whole)
            return self._map

    def read_again(self) -> None:
        """Reads the map again: a shard has said that the one kept is old."""
        self._map = _read_map(self._whole)

    def shard_for(self, request: ast.Request) -> Optional[int]:
        """The shard a request can be sent straight to, if there is one:
        the one that holds every row it names, or any shard for what
        reads only tables that every shard holds whole."""
        map_ = self._current()
        route = map_.route(request)
        if route == ANY:
            return next(self._next) % len(map_.bits)
        return one(route)

    def shard_in_transaction(self, request: ast.Request, first: Optional[int]) -> Optional[int]:
        """Where a statement of a transaction is to run: the shard that
        holds every row it names, or ``first`` (else any shard) for what
        reads only tables every shard holds whole; ``None`` where it is
        for several shards or for all of them."""
        map_ = self._current()
        route = map_.route(request)
        if route == ANY:
            return first if first is not None else next(self._next) % len(map_.bits)
        return one(route)

    def pool(self, n: int) -> Pool:
        """The connections to shard ``n``, the database ``<database>--<n>``,
        made as those to the database itself are."""
        with self._lock:
            pool = self._pools.get(n)
            if pool is None:
                pool = self._pools[n] = self._whole.another(f"{self._whole.config.database}--{n}")
            return pool

    def clear(self) -> None:
        """Closes the idle connections to the shards. Ones in use close
        when released."""
        with self._lock:
            pools = list(self._pools.values())
        for pool in pools:
            pool.clear()


def _failed() -> DbError:
    return DbError(ErrorCode.TRANSACTION_ABORTED, "an earlier statement failed: the transaction can only be rolled back")


#: The statements a shard may be begun with.
_FIRST = frozenset({codec.QUERY, codec.INSERT, codec.UPDATE, codec.DELETE, codec.PREPARED})


def _conn(lease: Lease) -> Any:
    assert lease.conn is not None
    return lease.conn


def _each(answers: List[Union[ast.Response, DbError]]) -> None:
    """Raises the first error of several answers, if any."""
    for answer in answers:
        if isinstance(answer, DbError):
            raise answer


def _unexpected(what: str) -> DbError:
    return DbError(ErrorCode.INTERNAL, f"a shard gave an unexpected answer to {what}")


_SAVEPOINTS = (codec.SAVEPOINT, codec.ROLLBACK_TO, codec.RELEASE)


class Across:
    """A transaction of a sharded database: begun on each shard a
    statement of it comes to, with the one clock, and ended on all of
    them at once.

    A statement inside it names its shard, or reads tables every shard
    holds whole. A transaction that stays on one shard is that shard's,
    and commits there as on any database. One that came to several
    commits through the database's order: each shard **seals** its part
    (ends it without committing, keeping its requests), and a server that
    answers for the database has every shard run its part again at one
    place in the order, where each request must answer as it did."""

    def __init__(self, shards: Shards, whole: Pool, kind: ast.TxnKind, lock_wait_ms: int) -> None:
        self._shards = shards
        self._whole = whole
        self._kind = kind
        self._lock_wait_ms = lock_wait_ms
        #: What ``now()`` reads in it, once it has begun somewhere.
        self._time: Optional[int] = None
        #: The shards it has begun on, each with the connection it holds,
        #: in the order it came to them.
        self._open: List[Tuple[int, Lease]] = []
        #: The ticket each shard gave an optimistic transaction when it
        #: began there, for its part once sealed: the seals go with the
        #: commit that names them.
        self._tickets: Dict[int, bytes] = {}
        #: The savepoints that stand, the oldest first: a shard it comes to
        #: later is given them before anything else.
        self._savepoints: List[str] = []
        #: It was refused a second shard, as its first shard's only
        #: writer: it can only be ended, and nothing of it takes effect.
        self._refused = False
        #: A statement of it failed: only a rollback is left.
        self._failed = False

    @property
    def spans(self) -> bool:
        """Whether it has begun on more than one shard."""
        return len(self._open) > 1

    def _shard_for(self, request: ast.Request) -> int:
        if request.kind == codec.DDL:
            raise DbError(ErrorCode.INVALID_REQUEST, "the tables of a sharded database are changed outside a transaction")
        shard = self._shards.shard_in_transaction(request, self._open[0][0] if self._open else None)
        if shard is None:
            raise DbError(
                ErrorCode.INVALID_REQUEST,
                "inside a transaction on a sharded database a statement names the shard key of its rows, or reads only reference tables: "
                "this one is for several shards, or for all of them. Send it on its own, or in a batch",
            )
        return shard

    def _second(self) -> None:
        """Refuses an exclusive transaction a second shard."""
        if self._kind == ast.TxnKind.EXCLUSIVE and self._open:
            self._refused = True
            raise DbError(
                ErrorCode.SEVERAL_SHARDS,
                "a transaction that is its shard's only writer is on one shard: this one has come to a second. "
                "Run it with `transaction`, which runs beside other writers and may span shards",
            )

    def _with_begin(self, shard: int, request: ast.Request) -> bool:
        """Whether the transaction is begun on ``shard`` with ``request``,
        its first statement there, in one round trip: where it has not
        begun there yet, is not one that only reads, which goes on past a
        statement that failed, and has no savepoint the shard must be
        given first."""
        return (
            request.kind in _FIRST
            and self._kind != ast.TxnKind.READ
            and not self._savepoints
            and all(n != shard for n, _ in self._open)
        )

    def _begin_with(self, shard: int, request: ast.Request) -> ast.Response:
        """Begins the transaction on ``shard`` with its first statement
        there, and answers what the statement does. Whatever the answer,
        the shard holds the transaction from then on, unless the
        connection was lost."""
        self._second()
        pool = self._shards.pool(shard)
        try:
            return self._first(shard, pool.acquire(), request)
        except DbError as e:
            if e.code != ErrorCode.CONNECTION:
                raise
        # As in ``_on``: the shard was let go where the connection was
        # kept, and what was sent on it was undone with it.
        pool.clear()
        return self._first(shard, pool.acquire(), request)

    def _first(self, shard: int, lease: Lease, statement: ast.Request) -> ast.Response:
        """Sends a shard the transaction's begin and its first statement
        there."""
        conn = lease.conn
        assert conn is not None
        try:
            if self._kind == ast.TxnKind.OPTIMISTIC:
                answers = conn.call_batch(codec.request(codec.SHARD, codec.SHARD_BEGIN_WITH, self._time, statement), 3)
            else:
                answers = [conn.call(codec.request(codec.BEGIN_WITH, self._kind, self._lock_wait_ms, statement))]
        except DbError as e:
            # Lost, the connection took the transaction with it; otherwise
            # the shard holds it, to be ended.
            if e.code == ErrorCode.CONNECTION:
                lease.release()
            else:
                self._held(shard, lease)
            raise
        except BaseException:
            lease.release()
            raise
        self._held(shard, lease)
        if self._kind != ast.TxnKind.OPTIMISTIC:
            return answers[0]
        self._begun(shard, answers)
        return answers[2]

    def _begun(self, shard: int, answers: List[ast.Response]) -> None:
        """Takes the time and the ticket a shard answered an optimistic
        transaction's beginning with."""
        time, ticket = answers[0], answers[1]
        if time.kind != codec.R_TIME or ticket.kind != codec.R_CHUNK:
            raise _unexpected("the beginning of a transaction")
        self._time = time.value
        self._tickets[shard] = ticket.value

    def _held(self, shard: int, lease: Lease) -> None:
        """Notes a connection that holds the transaction on its shard."""
        lease.held = True
        self._open.append((shard, lease))

    def _on(self, shard: int) -> Lease:
        """The transaction's connection to a shard, begun there if it has
        not been."""
        for n, lease in self._open:
            if n == shard:
                return lease
        self._second()
        pool = self._shards.pool(shard)
        lease = pool.acquire()
        try:
            try:
                self._begin(shard, lease)
            except DbError as e:
                if e.code != ErrorCode.CONNECTION:
                    raise
                # The shard's server closed the connection: the shard was
                # let go there, as a move does, and the connections kept to
                # it are no good. Nothing of the transaction was on it; it
                # is begun again on a new connection, which finds the shard
                # where it is now.
                lease.release()
                pool.clear()
                lease = pool.acquire()
                self._begin(shard, lease)
            assert lease.conn is not None
            for name in self._savepoints:
                lease.conn.call(codec.request(codec.SAVEPOINT, name))
        except BaseException:
            # Still held, the connection is closed, and the shard ends
            # what it began.
            lease.release()
            raise
        self._open.append((shard, lease))
        return lease

    def _begin(self, shard: int, lease: Lease) -> None:
        """Begins the transaction on a shard's connection."""
        conn = lease.conn
        assert conn is not None
        if self._kind == ast.TxnKind.OPTIMISTIC:
            self._begun(shard, conn.call_batch(codec.request(codec.SHARD, codec.SHARD_BEGIN_WITH, self._time, None), 2))
        else:
            answer = conn.call(codec.request(codec.BEGIN, self._kind, self._lock_wait_ms))
            if answer.kind != codec.R_OK:
                raise _unexpected("the beginning of a transaction")
        lease.held = True

    def _savepoint(self, request: ast.Request) -> ast.Response:
        """A savepoint made, gone back to or let go of: on every shard the
        transaction has begun on."""
        (name,) = request.args
        if request.kind == codec.SAVEPOINT:
            self._savepoints.append(name)
        else:
            if name not in self._savepoints:
                raise DbError(ErrorCode.NOT_FOUND, f"no savepoint {name!r}")
            at = len(self._savepoints) - 1 - self._savepoints[::-1].index(name)
            del self._savepoints[at + 1 if request.kind == codec.ROLLBACK_TO else at :]
        _each(call_each([(_conn(lease), request) for _, lease in self._open]))
        return ast.Response(codec.R_OK)

    def call(self, request: ast.Request) -> ast.Response:
        # After a statement that failed, only a rollback is left, to the
        # transaction's beginning or to a savepoint: as on one database,
        # where the server holds to it. Here a statement can fail before
        # any shard is sent it, and no shard knows.
        if self._failed and request.kind != codec.ROLLBACK_TO:
            raise _failed()
        if request.kind in _SAVEPOINTS:
            answer = self._savepoint(request)
            # Every savepoint that stands was made before anything failed:
            # back at one, nothing has.
            if request.kind == codec.ROLLBACK_TO:
                self._failed = False
            return answer
        try:
            return self._statement(request)
        except BaseException:
            # One that only reads has nothing to commit, and goes on.
            if self._kind != ast.TxnKind.READ:
                self._failed = True
            raise

    def _statement(self, request: ast.Request) -> ast.Response:
        shard = self._shard_for(request)
        try:
            if self._with_begin(shard, request):
                return self._begin_with(shard, request)
            return _conn(self._on(shard)).call(request)
        except DbError as e:
            if e.code != ErrorCode.WRONG_SHARD:
                raise
        # The shards changed under it: nothing was run, and the
        # transaction can be run again by the map as it is now.
        self._shards.read_again()
        raise DbError(ErrorCode.CONFLICT, "the shards of the database changed while the transaction ran: nothing of it took effect, and it can be run again")

    def finish(self, commit: bool) -> None:
        """Commits the transaction, or rolls it back, on every shard it
        has begun on."""
        failed_before = commit and self._failed and not self._refused
        refused = commit and self._refused
        # Refused a second shard, what it did on the first is undone: also
        # for whoever goes on to commit regardless.
        commit = commit and not self._refused and not self._failed
        open_, self._open = self._open, []

        def end(leases: List[Lease], kind: int) -> Optional[DbError]:
            # Each shard at once; whatever the answer, the shard has ended
            # it. The first error, if any.
            answers = call_each([(_conn(lease), codec.request(kind)) for lease in leases])
            for lease in leases:
                lease.held = False
                lease.release()
            for answer in answers:
                if isinstance(answer, DbError):
                    return answer
                if answer.kind != codec.R_OK:
                    return _unexpected("the end of a transaction")
            return None

        if not commit or len(open_) < 2 or self._kind != ast.TxnKind.OPTIMISTIC:
            outcome = end([lease for _, lease in open_], codec.COMMIT if commit else codec.ROLLBACK)
            if refused:
                raise DbError(ErrorCode.TRANSACTION_ABORTED, "the transaction was refused a second shard: nothing of it took effect")
            if failed_before:
                raise _failed()
            if outcome is not None:
                raise outcome
            return
        # On several shards: each seals its part, under the ticket it gave
        # the transaction when it began there, and the database is asked to
        # commit the parts, at one place in its order or none of them: all
        # at once. A shard brought the commit before the seal waits for it.
        try:
            parts = [(shard, self._tickets[shard]) for shard, _ in open_]
            whole = self._whole.acquire()
        except BaseException:
            # Where nothing can be asked, each shard's part is rolled back
            # and its connection given back.
            end([lease for _, lease in open_], codec.ROLLBACK)
            raise
        with whole as conn:
            answers = call_each([*((_conn(lease), codec.request(codec.SHARD, codec.SHARD_SEAL)) for _, lease in open_), (conn, codec.request(codec.SHARD, codec.SHARD_COMMIT, parts))])
        committed = answers.pop()
        failed: Optional[DbError] = None
        unsealed: List[Lease] = []
        for (_, lease), answer in zip(open_, answers):
            if isinstance(answer, ast.Response) and answer.kind == codec.R_CHUNK:
                lease.held = False
                lease.release()
                continue
            failed = failed or (answer if isinstance(answer, DbError) else _unexpected("the sealing of a transaction"))
            unsealed.append(lease)
        if failed is not None:
            # A part not sealed is not committed: the database's answer
            # says so, and the seal's says why. What was not sealed is
            # rolled back.
            end(unsealed, codec.ROLLBACK)
            raise failed
        if isinstance(committed, DbError):
            raise committed
        if committed.kind != codec.R_OK:
            raise _unexpected("the commit of a transaction")
