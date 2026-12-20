"""The Python client for the database server.

    from hoie_database_client import *

    db = Client.connect("database://shop:secret@database:5454")
    db.create_table_if_not_exists(
        TableDef("users")
        .column(ColumnDef("id", Type.UUID).default_random_uuid())
        .column(ColumnDef("username", Type.TEXT))
        .column(ColumnDef("created", Type.TIMESTAMP).default_now())
        .primary_key(["id"])
        .unique("users_username_key", ["username"])
    )
    user_id = db.insert(Insert.into("users").set("username", "ann").returning(["id"])).one()["id"]
    ann = db.query_opt(Query.table("users").index("users_username_key", KeyRange.eq(["ann"])))

There is no SQL: a query says which key or index to read and in what
range, and the server does exactly that. A query that says neither is
given a range by the server where its filter is one, and answers the
same either way. ``docs/CLIENT.md`` in
the repository describes the vocabulary (for the Rust client, which this
one follows name for name); ``docs/PROTOCOL.md`` is the wire protocol.
"""

from . import ast
from .ast import AggFunc, ArithOp, CmpOp, Direction, Func, JoinKind, OnDelete, SubqueryKind, TextConfig, TxnKind, Type
from .builders import (
    ALL,
    PRIMARY,
    Bound,
    ColumnDef,
    Delete,
    Expr,
    IndexDef,
    Insert,
    KeyRange,
    Order,
    Query,
    TableDef,
    TableDelete,
    TableQuery,
    TableUpdate,
    Update,
    all_,
    any_,
    avg,
    call,
    case,
    coalesce,
    col,
    collect,
    concat,
    count,
    days,
    depth,
    excluded,
    exists,
    greatest,
    hours,
    least,
    like_escape,
    list_,
    list_of,
    max_,
    min_,
    minutes,
    now,
    null,
    old,
    param,
    rank,
    scalar,
    seconds,
    sum_,
    val,
    when,
)
from .client import Admin, Batch, Client, Db, Explained, Held, LockGuard, Moment, Prepared, Rights, RoleRights, Roles, Row, Rows, Sink, Source, Statement, Transaction, move_database
from .codec import MAX_FRAME, PROTOCOL_VERSION
from .conn import DEFAULT_PORT, Config, Connector, Tls, Transport
from .errors import DbError, ErrorCode
from .values import Date, Json, Timestamp

__version__ = "0.2.0"

__all__ = [
    "ALL",
    "Admin",
    "AggFunc",
    "ArithOp",
    "Batch",
    "Bound",
    "Client",
    "CmpOp",
    "ColumnDef",
    "Config",
    "Connector",
    "DEFAULT_PORT",
    "Date",
    "Db",
    "DbError",
    "Delete",
    "Direction",
    "ErrorCode",
    "Explained",
    "Expr",
    "Func",
    "Held",
    "IndexDef",
    "Insert",
    "JoinKind",
    "Json",
    "KeyRange",
    "LockGuard",
    "MAX_FRAME",
    "Moment",
    "OnDelete",
    "Order",
    "PRIMARY",
    "PROTOCOL_VERSION",
    "Prepared",
    "Query",
    "Rights",
    "RoleRights",
    "Roles",
    "Row",
    "Rows",
    "Sink",
    "Source",
    "Statement",
    "SubqueryKind",
    "TableDef",
    "TableDelete",
    "TableQuery",
    "TableUpdate",
    "TextConfig",
    "Timestamp",
    "Tls",
    "Transaction",
    "Transport",
    "TxnKind",
    "Type",
    "Update",
    "all_",
    "any_",
    "ast",
    "avg",
    "call",
    "case",
    "coalesce",
    "col",
    "collect",
    "concat",
    "count",
    "days",
    "depth",
    "excluded",
    "exists",
    "greatest",
    "hours",
    "least",
    "like_escape",
    "list_",
    "list_of",
    "max_",
    "min_",
    "minutes",
    "move_database",
    "now",
    "null",
    "old",
    "param",
    "rank",
    "scalar",
    "seconds",
    "sum_",
    "val",
    "when",
]
