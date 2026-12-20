// The TypeScript client for the database server.
//
//     import { Client, ColumnDef, Insert, KeyRange, Query, TableDef, Type } from "@hoie/database-client";
//
//     const db = await Client.connect("database://shop:secret@database:5454");
//     await db.createTableIfNotExists(
//       new TableDef("users")
//         .column(new ColumnDef("id", Type.Uuid).defaultRandomUuid())
//         .column(new ColumnDef("username", Type.Text))
//         .column(new ColumnDef("created", Type.Timestamp).defaultNow())
//         .primaryKey(["id"])
//         .unique("users_username_key", ["username"]),
//     );
//     const id = (await db.insert(Insert.into("users").set("username", "ann").returning(["id"]))).one().get("id");
//     const ann = await db.queryOpt(Query.table("users").index("users_username_key", KeyRange.eq(["ann"])));
//
// There is no SQL: a query says which key or index to read and in what
// range, and the server does exactly that. A query that says neither is
// given a range by the server where its filter is one, and answers the
// same either way. docs/CLIENT.md in
// the repository describes the vocabulary (for the Rust client, which
// this one follows name for name); docs/PROTOCOL.md is the wire protocol.

export * as ast from "./ast.js";
export type { AggFunc, ArithOp, CmpOp, Direction, Func, JoinKind, OnDelete, SubqueryKind, TextConfig, TxnKind } from "./ast.js";
export {
  ALL,
  Bound,
  ColumnDef,
  Delete,
  Expr,
  IndexDef,
  Insert,
  KeyRange,
  NULL,
  Order,
  PRIMARY,
  Query,
  TableDef,
  TableDelete,
  TableQuery,
  TableUpdate,
  Type,
  Update,
  all,
  any,
  avg,
  call,
  cases,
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
  likeEscape,
  list,
  listOf,
  max,
  min,
  minutes,
  Moment,
  node,
  now,
  old,
  param,
  rank,
  Rights,
  scalar,
  seconds,
  sum,
  val,
  when,
} from "./builders.js";
export type { Arg } from "./builders.js";
export { Admin, Batch, Client, Db, Held, LockGuard, Prepared, Roles, Row, Rows, Transaction, moveDatabase } from "./client.js";
export type { Explained, RoleRights, Statement } from "./client.js";
export { MAX_FRAME, PROTOCOL_VERSION } from "./codec.js";
export { DEFAULT_PORT, address, config, configFromUrl } from "./conn.js";
export type { Config, Connector, Tls, Transport } from "./conn.js";
export { DbError, ErrorCode, errorCodeName } from "./errors.js";
export type { ErrorCodeName } from "./errors.js";
export { CalendarDate, Decimal, Float, Json, Timestamp, Uuid, float, fromWire, json, toWire } from "./values.js";
export type { JsonValue, ReadValue, Value, WireValue } from "./values.js";
