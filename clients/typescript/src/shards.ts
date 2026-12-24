// A sharded database, as its client sees it: one database, whose
// statements the client sends each to the shard that has its rows.
//
// A sharded database is made of shards, each a database on some server
// of a cluster. A connection that names the database itself reaches a
// server that answers for all of it, at the price of that server sending
// each statement on. So a client that is told the database is sharded
// (the server's name in its answer to the greeting says so) asks once for
// its map, which says how many shards there are and which columns of
// each table decide a row's shard, and from then on sends a statement
// that names those columns straight to its shard: it then costs what it
// costs on any database. Whatever names no one shard still goes to a
// server that answers for the whole database. A transaction is begun on
// each shard a statement of it comes to, and its statements go straight
// to their shards too (`Across`, below).
//
// A shard that is sent a row that is not its own, or a statement for
// rows by a key that is not its own, refuses it (`ErrorCode.WrongShard`):
// the map changed, as a split changes it. The client reads the map
// again, and the statement goes by the long way that once.
//
// Which shard a statement is for is decided here as the servers decide
// it (`protocol/src/shard.rs`; docs/PROTOCOL.md, "The shard map"). Where
// that cannot be said, the statement goes to the database itself, which
// is always right, only slower.

import type * as ast from "./ast.js";
import { Writer, putValue } from "./codec.js";
import type { Lease, Pool } from "./conn.js";
import { DbError, ErrorCode } from "./errors.js";
import type { WireValue } from "./values.js";

/** The bytes a shard key's values have on the wire, one after another. */
function written(key: readonly WireValue[]): Uint8Array {
  const w = new Writer();
  for (const value of key) putValue(w, value);
  return w.bytes();
}

/**
 * The hash of a shard key: FNV-1a over the bytes its values have on the
 * wire, then mixed, so that keys that differ only in their last byte
 * (numbers in a row) do not share their low bits. All of it modulo 2^32.
 */
export function hash(key: readonly WireValue[]): number {
  let h = 0x811c9dc5;
  for (const byte of written(key)) h = Math.imul(h ^ byte, 0x01000193);
  h ^= h >>> 16;
  h = Math.imul(h, 0x85ebca6b);
  h ^= h >>> 13;
  h = Math.imul(h, 0xc2b2ae35);
  return (h ^ (h >>> 16)) >>> 0;
}

/** The low `bits` bits of a number. */
function low(bits: number): number {
  return bits >= 32 ? 0xffff_ffff : 2 ** bits - 1;
}

/**
 * Whether the shard of this number, which holds the keys whose hash ends
 * in the low `bits` bits of its number, holds a key of this hash.
 */
export function holds(number: number, bits: number, hash: number): boolean {
  const mask = low(bits);
  return (hash & mask) >>> 0 === (number & mask) >>> 0;
}

/**
 * The shard that holds a key of this hash, among shards that each hold
 * the low `bits[n]` bits of their number `n`.
 */
export function shardOf(bits: readonly number[], hash: number): number | null {
  for (let n = 0; n < bits.length; n++) if (holds(n, bits[n]!, hash)) return n;
  return null;
}

/** The types a column of a shard key may be of: those whose values have one form on the wire. */
const KEY_TYPES: ReadonlySet<string> = new Set(["bool", "int", "text", "bytes", "uuid", "timestamp", "date"]);

/** Whether a column of this type may be part of a shard key. */
export function keys(type: ast.Type): boolean {
  return KEY_TYPES.has(type.kind);
}

/**
 * The value a column of a shard key holds when it is given `value`, if
 * that can be said without the server: a value of the column's own type.
 * Any other is for the server to make of what it can, and no client can
 * say which shard it falls in; and one that cannot be written at all is
 * for the server to refuse.
 */
export function stored(type: ast.Type, value: WireValue): WireValue | null {
  if (!keys(type) || type.kind !== value.kind) return null;
  try {
    putValue(new Writer(), value);
  } catch {
    return null;
  }
  return value;
}

/**
 * Where a statement of a sharded database is to run: on `any` one shard
 * (it reads reference tables alone, or no table); on these `shards`,
 * which hold every row it names; or on `every` shard (it does not say
 * which rows it is for by their shard key, or it writes a reference
 * table).
 */
export type Route = { kind: "any" } | { kind: "shards"; shards: ReadonlySet<number> } | { kind: "every" };

const ANY: Route = { kind: "any" };
const EVERY: Route = { kind: "every" };

/** Where two statements of one batch run together, or a statement and a query inside it. */
export function together(a: Route, b: Route): Route {
  if (a.kind === "any") return b;
  if (b.kind === "any") return a;
  if (a.kind === "shards" && b.kind === "shards") return { kind: "shards", shards: new Set([...a.shards, ...b.shards]) };
  return EVERY;
}

/** The one shard a statement is for, if it is for one. */
export function one(route: Route): number | null {
  return route.kind === "shards" && route.shards.size === 1 ? [...route.shards][0]! : null;
}

/** How one table of a sharded database is split. */
export interface Split {
  /** The columns of its shard key, the first of its primary key, with their types. None for a reference table, which every shard holds whole. */
  readonly key: readonly (readonly [string, ast.Type])[];
  /** Its indexes whose first columns are the shard key's. */
  readonly leading: readonly string[];
  /** All its columns, with their types. */
  readonly columns: readonly (readonly [string, ast.Type])[];
}

const U64_MAX = (1n << 64n) - 1n;

const fromUtf8 = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });

function sameKey(a: readonly WireValue[], b: readonly WireValue[]): boolean {
  const [x, y] = [written(a), written(b)];
  return x.length === y.length && x.every((byte, at) => byte === y[at]);
}

function sameType(a: ast.Type, b: ast.Type): boolean {
  if (a.kind === "list" && b.kind === "list") return sameType(a.of, b.of);
  if (a.kind === "decimal" && b.kind === "decimal") return a.precision === b.precision && a.scale === b.scale;
  return a.kind === b.kind;
}

/** The ranges of a query's way in that can fix a shard key: of the primary key, or of an index that begins with the shard key. */
function keyRanges(split: Split, access: ast.AccessSpec): readonly ast.KeyRangeSpec[] | null {
  if (access.kind === "primary") return access.ranges;
  if (access.kind === "index" && split.leading.includes(access.index)) return access.ranges;
  return null;
}

/** A sharded database's shard map: its shards, and how each of its tables is split. */
export class ShardMap {
  constructor(
    /** One more with each change of the tables' keys or of the shards. */
    readonly version: bigint,
    /** For each shard, by its number: how many low bits of a key's hash say that the key is its own. */
    readonly bits: readonly number[],
    readonly tables: ReadonlyMap<string, Split>,
  ) {}

  /**
   * Reads the answer to `Shard::Map`: a line `map <version>`, a line
   * `shards <bits>,<bits>,...`, and for each table a line `table <columns
   * of its shard key> <its name, in hexadecimal>`; and takes from the
   * tables' definitions what the map needs of them. A line whose first
   * word is not one of these is what a later version says, and this one
   * does not need.
   */
  static parse(text: string, tables: readonly ast.TableSpec[]): ShardMap {
    const bad = (): DbError => new DbError(ErrorCode.InvalidRequest, "the shard map is not one this client can read");
    // A count as the map writes it: digits, up to `most`.
    const counted = (text: string, most: bigint): bigint => {
      if (!/^\+?\d+$/.test(text) || BigInt(text) > most) throw bad();
      return BigInt(text);
    };
    let version = 0n;
    let bits: number[] = [];
    const split = new Map<string, Split>();
    const lines = text.split("\n");
    if (lines[lines.length - 1] === "") lines.pop();
    for (const ended of lines) {
      const line = ended.endsWith("\r") ? ended.slice(0, -1) : ended;
      const space = line.indexOf(" ");
      if (space < 0) throw bad();
      const rest = line.slice(space + 1);
      switch (line.slice(0, space)) {
        case "map":
          version = counted(rest, U64_MAX);
          break;
        case "shards":
          bits = rest.split(",").map((each) => Number(counted(each, 255n)));
          break;
        case "table": {
          const gap = rest.indexOf(" ");
          if (gap < 0) throw bad();
          const key = Number(counted(rest.slice(0, gap), U64_MAX));
          const hex = rest.slice(gap + 1);
          if (!/^(?:[0-9a-fA-F]{2})*$/.test(hex)) throw bad();
          let name: string;
          try {
            name = fromUtf8.decode(Uint8Array.from(hex.match(/../g) ?? [], (pair) => parseInt(pair, 16)));
          } catch {
            throw bad();
          }
          // A table the definitions do not hold was dropped, or made,
          // between the two answers: it is found when the map is read
          // again.
          const def = tables.find((def) => def.name === name);
          if (def === undefined) break;
          const columns = def.primaryKey.slice(0, key);
          const typed = columns.map((column) => {
            const found = def.columns.find((c) => c.name === column);
            if (found === undefined) throw bad();
            return [column, found.type] as const;
          });
          const leading = def.indexes
            .filter((index) => index.index.kind === "ordered" && index.keys.length >= key && columns.every((column, at) => {
              const k = index.keys[at]!;
              return !k.each && k.expr.kind === "column" && k.expr.table === null && k.expr.name === column;
            }))
            .map((index) => index.name);
          split.set(name, { key: typed, leading, columns: def.columns.map((column) => [column.name, column.type] as const) });
          break;
        }
        default:
          break;
      }
    }
    if (bits.length === 0) throw bad();
    return new ShardMap(version, bits, split);
  }

  /** The shard that holds the rows whose shard key has these values. */
  shardOf(key: readonly WireValue[]): number | null {
    return shardOf(this.bits, hash(key));
  }

  /**
   * Where a statement is to run. A statement that names its shard by the
   * key of the rows it is for, with every query inside it either on a
   * reference table or on the same shard by its own key, runs there and
   * costs what it costs on any database. Anything else is for a server
   * that answers for the whole database to take apart.
   */
  route(statement: ast.Request, params: readonly WireValue[] = []): Route {
    switch (statement.kind) {
      case "prepared":
        return statement.statement === null ? EVERY : this.route(statement.statement, statement.params);
      case "batch":
        return statement.items.reduce((route, item) => together(route, this.route(item.statement)), ANY);
      case "query":
        return this.withInner(this.ofQuery(statement.query, params), statement, params);
      case "update":
        return this.withInner(this.written(statement.update.rows, params), statement, params);
      case "delete":
        return this.withInner(this.written(statement.delete.rows, params), statement, params);
      case "insert":
        return this.withInner(this.inserted(statement.insert, params), statement, params);
      case "describe":
      case "now":
      case "ping":
        return ANY;
      default:
        return EVERY;
    }
  }

  /**
   * The shard a run of keys falls in, if the range says so: its bounds
   * begin with the same values for every column of the shard key, each
   * given as it is or as a parameter.
   */
  private fixed(split: Split, range: ast.KeyRangeSpec, params: readonly WireValue[]): number | null {
    if (range.lower.kind === "unbounded" || range.upper.kind === "unbounded") return null;
    const key = this.given(split, range.lower.values, params);
    if (key === null) return null;
    const upper = this.given(split, range.upper.values, params);
    return upper !== null && sameKey(upper, key) ? this.shardOf(key) : null;
  }

  /** The values the first of `exprs` give the columns of a shard key. */
  private given(split: Split, exprs: readonly ast.ExprNode[], params: readonly WireValue[]): WireValue[] | null {
    if (exprs.length < split.key.length) return null;
    const key: WireValue[] = [];
    for (const [at, [, type]] of split.key.entries()) {
      const value = known(exprs[at]!, params);
      const kept = value === null ? null : stored(type, value);
      if (kept === null) return null;
      key.push(kept);
    }
    return key;
  }

  /** Where the rows one query reads are, by its way in, or by its filter where it names none. */
  private ofQuery(q: ast.QuerySpec, params: readonly WireValue[]): Route {
    if (q.table === "") return ANY;
    const split = this.tables.get(q.table);
    if (split === undefined) return EVERY;
    if (split.key.length === 0) return ANY;
    if (unnamed(q.access)) {
      const key = keyedByFilter(q, split, params);
      const shard = key === null ? null : this.shardOf(key);
      return shard === null ? EVERY : { kind: "shards", shards: new Set([shard]) };
    }
    const ranges = keyRanges(split, q.access);
    if (ranges === null) return EVERY;
    const shards = new Set<number>();
    for (const range of ranges) {
      const shard = this.fixed(split, range, params);
      if (shard === null) return EVERY;
      shards.add(shard);
    }
    return shards.size > 0 ? { kind: "shards", shards } : EVERY;
  }

  /** Where an update or a delete of these rows runs: a reference table is written on every shard. */
  private written(rows: ast.QuerySpec, params: readonly WireValue[]): Route {
    const route = this.ofQuery(rows, params);
    return route.kind === "any" ? EVERY : route;
  }

  private inserted(insert: ast.InsertSpec, params: readonly WireValue[]): Route {
    const shards = this.rowsOf(insert, params);
    return shards !== null && shards.length > 0 ? { kind: "shards", shards: new Set(shards) } : EVERY;
  }

  /**
   * The shard each row of an insert into a table that is split falls in,
   * if every row gives its shard key: each column of it as a value of the
   * column's type, written out or as a parameter.
   */
  rowsOf(insert: ast.InsertSpec, params: readonly WireValue[]): number[] | null {
    const split = this.tables.get(insert.table);
    if (split === undefined || split.key.length === 0 || insert.source.kind !== "values") return null;
    const places: number[] = [];
    for (const [column] of split.key) {
      const at = insert.columns.indexOf(column);
      if (at < 0) return null;
      places.push(at);
    }
    const shards: number[] = [];
    for (const row of insert.source.rows) {
      const key: WireValue[] = [];
      for (const [i, at] of places.entries()) {
        const expr = row[at];
        const value = expr === undefined ? null : known(expr, params);
        const kept = value === null ? null : stored(split.key[i]![1], value);
        if (kept === null) return null;
        key.push(kept);
      }
      const shard = this.shardOf(key);
      if (shard === null) return null;
      shards.push(shard);
    }
    return shards;
  }

  /**
   * `route`, held to the queries inside the statement: each must be on a
   * reference table, on the one shard the statement is for, or on the
   * shard of the statement's own row, whichever that is.
   */
  private withInner(route: Route, statement: ast.Request, params: readonly WireValue[]): Route {
    const own = statement.kind === "query" ? statement.query : statement.kind === "update" ? statement.update.rows : statement.kind === "delete" ? statement.delete.rows : null;
    // Every other table the statement reads: a column of the
    // statement's own table is known for one only if none of these has
    // a column of its name.
    const others: string[] = [];
    innerQueries(statement, (q) => others.push(q.table));
    let all = route;
    innerQueries(statement, (q) => {
      let inner = this.ofQuery(q, params);
      if (inner.kind === "every" && own !== null && this.follows(q, own, others)) inner = ANY;
      all = together(all, inner);
    });
    return all;
  }

  /**
   * Whether the rows `inner` reads are in the shard of the row of `own`
   * it is read for: both tables are split by keys of the same types, and
   * `inner` names its shard key by the columns of `own`'s shard key, in
   * order. A join on the shard key is this.
   */
  private follows(inner: ast.QuerySpec, own: ast.QuerySpec, others: readonly string[]): boolean {
    const theirs = this.tables.get(inner.table);
    const ours = this.tables.get(own.table);
    if (theirs === undefined || ours === undefined) return false;
    if (theirs.key.length === 0 || theirs.key.length !== ours.key.length || theirs.key.some(([, type], at) => !sameType(type, ours.key[at]![1]))) return false;
    const ranges = keyRanges(theirs, inner.access);
    if (ranges === null) return false;
    // A column of the statement's own table, and of no other it reads:
    // the bounds of a query inside it are worked out for each of its
    // rows, before any row of the query's own is read.
    const ofOwn = (expr: ast.ExprNode, column: string): boolean => {
      if (expr.kind !== "column" || expr.name !== column) return false;
      if (expr.table !== null) return expr.table === (own.alias ?? own.table);
      return !others.some((other) => other !== inner.table && (this.tables.get(other)?.columns.some(([name]) => name === column) ?? true));
    };
    const begins = (exprs: readonly ast.ExprNode[]): boolean => exprs.length >= ours.key.length && ours.key.every(([column], at) => ofOwn(exprs[at]!, column));
    return ranges.length > 0 && ranges.every(({ lower, upper }) => lower.kind !== "unbounded" && upper.kind !== "unbounded" && begins(lower.values) && begins(upper.values));
  }
}

/** Whether a query names no way in: the whole of its primary key, in order, as a query that leaves the way in to the server asks. */
function unnamed(access: ast.AccessSpec): boolean {
  if (access.kind !== "primary" || access.reverse || access.ranges.length !== 1) return false;
  const [range] = access.ranges;
  return range!.lower.kind === "unbounded" && range!.upper.kind === "unbounded";
}

/**
 * The shard key a query names by its filter alone, where it names no way
 * in: its filter is a comparison, or an `and` of comparisons, each of a
 * column of its table with a value of that column's own type, written out
 * or given as a parameter, and some say each column of the shard key `=`
 * one value. Such a filter fails on no row, so the rows of other shards,
 * which it would leave out, are not read for it. A query that joins is
 * left to every shard.
 */
function keyedByFilter(q: ast.QuerySpec, split: Split, params: readonly WireValue[]): WireValue[] | null {
  if (split.key.length === 0 || !unnamed(q.access) || q.joins.length > 0 || q.unnest !== null || q.filter === null) return null;
  const conds: ast.ExprNode[] = [];
  const all = [q.filter];
  for (let expr = all.pop(); expr !== undefined; expr = all.pop()) {
    if (expr.kind === "and") all.push(...expr.parts);
    else conds.push(expr);
  }
  // Each condition, as the column it compares, how, and with what: a
  // column of this table only, not one of a query it is inside.
  const own = (expr: ast.ExprNode): string | null => (expr.kind === "column" && (expr.table === null || expr.table === q.table || expr.table === q.alias) ? expr.name : null);
  const compared: { op: ast.CmpOp | null; column: string; value: WireValue }[] = [];
  for (const cond of conds) {
    let compare: { op: ast.CmpOp | null; column: string; value: WireValue };
    if (cond.kind === "cmp") {
      const [left, right] = [own(cond.left), own(cond.right)];
      if ((left === null) === (right === null)) return null;
      const value = known(left === null ? cond.left : cond.right, params);
      if (value === null) return null;
      compare = { op: cond.op, column: (left ?? right)!, value };
    } else if (cond.kind === "is_null") {
      const column = own(cond.expr);
      if (column === null) return null;
      compare = { op: null, column, value: { kind: "null" } };
    } else {
      return null;
    }
    const type = split.columns.find(([name]) => name === compare.column)?.[1];
    if (type === undefined) return null;
    if (compare.value.kind !== "null" && stored(type, compare.value) === null && !(type.kind === "float" && compare.value.kind === "float")) return null;
    compared.push(compare);
  }
  const key: WireValue[] = [];
  for (const [column, type] of split.key) {
    const found = compared.find(({ op, column: name }) => (op === "eq" || op === "is_not_distinct_from") && name === column);
    const value = found === undefined ? null : stored(type, found.value);
    if (value === null) return null;
    key.push(value);
  }
  return key;
}

/** The value an expression gives without a row: one written in the statement, or the one given for a parameter. */
function known(expr: ast.ExprNode, params: readonly WireValue[]): WireValue | null {
  if (expr.kind === "value") return expr.value;
  if (expr.kind === "param") return params[expr.n] ?? null;
  return null;
}

/**
 * Calls `f` with every query inside a statement beside the one that names
 * its rows: those it joins, and those in its expressions, at any depth.
 */
function innerQueries(statement: ast.Request, f: (q: ast.QuerySpec) => void): void {
  const selects = (selects: readonly ast.SelectSpec[]): void => selects.forEach((select) => inExpr(select.expr, f));
  switch (statement.kind) {
    case "query":
      return inside(statement.query, f);
    case "update":
      inside(statement.update.rows, f);
      statement.update.set.forEach((assign) => inExpr(assign.value, f));
      return selects(statement.update.returning);
    case "delete":
      inside(statement.delete.rows, f);
      return selects(statement.delete.returning);
    case "insert": {
      const insert = statement.insert;
      if (insert.source.kind === "values") {
        for (const row of insert.source.rows) row.forEach((e) => inExpr(e, f));
      } else {
        f(insert.source.query);
        inside(insert.source.query, f);
      }
      if (insert.onConflict.kind === "do_update") {
        insert.onConflict.set.forEach((assign) => inExpr(assign.value, f));
        if (insert.onConflict.filter !== null) inExpr(insert.onConflict.filter, f);
      }
      return selects(insert.returning);
    }
    default:
      return;
  }
}

/** The queries inside a query: see `innerQueries`. */
function inside(q: ast.QuerySpec, f: (q: ast.QuerySpec) => void): void {
  const bounds = (ranges: readonly ast.KeyRangeSpec[]): void => {
    for (const range of ranges) {
      for (const bound of [range.lower, range.upper]) if (bound.kind !== "unbounded") bound.values.forEach((e) => inExpr(e, f));
    }
  };
  const access = q.access;
  switch (access.kind) {
    case "primary":
    case "index":
      bounds(access.ranges);
      break;
    case "walk":
      for (const e of [...access.start.flat(), access.prune, access.stop]) if (e !== null) inExpr(e, f);
      break;
    case "search":
      for (const e of [...access.prefix, access.query]) inExpr(e, f);
      break;
    case "whole":
      break;
  }
  for (const join of q.joins) {
    f(join.query);
    inside(join.query, f);
  }
  const exprs = [q.unnest?.expr ?? null, q.filter, ...q.groupBy, q.having, ...q.orderBy.map((order) => order.expr), ...q.select.map((select) => select.expr)];
  for (const e of exprs) if (e !== null) inExpr(e, f);
}

function inExpr(expr: ast.ExprNode, f: (q: ast.QuerySpec) => void): void {
  visit(expr, (e) => {
    if (e.kind === "subquery") {
      f(e.query);
      inside(e.query, f);
    }
  });
}

/** Calls `g` with an expression and every expression in it, but not those of a query inside it. */
function visit(e: ast.ExprNode, g: (e: ast.ExprNode) => void): void {
  g(e);
  switch (e.kind) {
    case "not":
    case "is_null":
    case "neg":
    case "cast":
      return visit(e.expr, g);
    case "and":
    case "or":
      return e.parts.forEach((part) => visit(part, g));
    case "list":
      return e.items.forEach((item) => visit(item, g));
    case "call":
      return e.args.forEach((arg) => visit(arg, g));
    case "cmp":
    case "arith":
      visit(e.left, g);
      return visit(e.right, g);
    case "in":
      visit(e.expr, g);
      return visit(e.list, g);
    case "like":
      visit(e.expr, g);
      return visit(e.pattern, g);
    case "case":
      for (const branch of e.branches) {
        visit(branch.when, g);
        visit(branch.then, g);
      }
      if (e.otherwise !== null) visit(e.otherwise, g);
      return;
    case "agg":
      if (e.arg !== null) visit(e.arg, g);
      if (e.filter !== null) visit(e.filter, g);
      return;
    default:
      return;
  }
}

/** The database's map, and its tables' definitions, asked of the database itself. */
function readMap(whole: Pool): Promise<ShardMap> {
  return whole.with(async (conn) => {
    const map = await conn.call({ kind: "shard", shard: { kind: "map" } });
    if (map.kind !== "text") throw new DbError(ErrorCode.Connection, "the server answered the request for its shard map with something else");
    const tables = await conn.call({ kind: "describe" });
    if (tables.kind !== "tables") throw new DbError(ErrorCode.Connection, "the server answered describe with something else");
    return ShardMap.parse(map.text, tables.tables);
  });
}

/** What a client keeps of the sharded database it is connected to. */
export class Shards {
  /** The map, once it is being read. */
  private map: Promise<ShardMap> | null = null;
  /** The connections to each shard this client has sent something, by the shard's number. */
  private readonly pools = new Map<number, Pool>();
  /** Which shard is next asked what any shard can answer. */
  private next = 0;

  /** `whole` holds the connections to the database itself. */
  constructor(private readonly whole: Pool) {}

  /** The map, read through the database itself the first time it is asked for. */
  private current(): Promise<ShardMap> {
    if (this.map === null) {
      const reading = readMap(this.whole);
      this.map = reading;
      // One that could not be read is read again when next asked for.
      reading.catch(() => {
        if (this.map === reading) this.map = null;
      });
    }
    return this.map;
  }

  /** Reads the map again: a shard has said that the one kept is old. */
  async readAgain(): Promise<void> {
    const map = await readMap(this.whole);
    this.map = Promise.resolve(map);
  }

  /**
   * The shard a request can be sent straight to, if there is one: the one
   * that holds every row it names, or any shard for what reads only
   * tables that every shard holds whole.
   */
  async shardFor(request: ast.Request): Promise<number | null> {
    const map = await this.current();
    const route = map.route(request);
    if (route.kind === "any") return this.next++ % map.bits.length;
    return one(route);
  }

  /**
   * Where a statement of a transaction is to run: the shard that holds
   * every row it names, or `first` (else any shard) for what reads only
   * tables every shard holds whole; `null` where it is for several shards
   * or for all of them.
   */
  async shardInTransaction(request: ast.Request, first: number | null): Promise<number | null> {
    const map = await this.current();
    const route = map.route(request);
    if (route.kind === "any") return first ?? this.next++ % map.bits.length;
    return one(route);
  }

  /** The connections to shard `n`, the database `<database>--<n>`, made as those to the database itself are. */
  pool(n: number): Pool {
    let pool = this.pools.get(n);
    if (pool === undefined) {
      pool = this.whole.another(`${this.whole.config.database}--${n}`);
      this.pools.set(n, pool);
    }
    return pool;
  }

  /** Closes the idle connections to the shards. Ones in use close when released. */
  clear(): void {
    for (const pool of this.pools.values()) pool.clear();
  }
}

function failedBefore(): DbError {
  return new DbError(ErrorCode.TransactionAborted, "an earlier statement failed: the transaction can only be rolled back");
}

function unexpected(what: string): DbError {
  return new DbError(ErrorCode.Internal, `a shard gave an unexpected answer to ${what}`);
}

/**
 * A transaction of a sharded database: begun on each shard a statement
 * of it comes to, with the one clock, and ended on all of them at once.
 *
 * A statement inside it names its shard, or reads tables every shard
 * holds whole. A transaction that stays on one shard is that shard's,
 * and commits there as on any database. One that came to several
 * commits through the database's order: each shard **seals** its part
 * (ends it without committing, keeping its requests), and a server that
 * answers for the database has every shard run its part again at one
 * place in the order, where each request must answer as it did.
 */
export class Across {
  /** What `now()` reads in it, once it has begun somewhere. */
  private time: bigint | null = null;
  /** The shards it has begun on, each with the connection it holds, in the order it came to them. */
  private readonly open: [number, Lease][] = [];
  /** The ticket each shard gave an optimistic transaction when it began there, for its part once sealed: the seals go with the commit that names them. */
  private readonly tickets = new Map<number, Uint8Array>();
  /** The savepoints that stand, the oldest first: a shard it comes to later is given them before anything else. */
  private readonly savepoints: string[] = [];
  /** It was refused a second shard, as its first shard's only writer: it can only be ended, and nothing of it takes effect. */
  private refused = false;
  /** A statement of it failed: only a rollback is left. */
  private failed = false;

  constructor(
    private readonly shards: Shards,
    private readonly whole: Pool,
    private readonly txn: ast.TxnKind,
    private readonly lockWaitMs: bigint,
  ) {}

  /** Whether it has begun on more than one shard. */
  get spans(): boolean {
    return this.open.length > 1;
  }

  /** The shard a request of the transaction is for. */
  private async shardFor(request: ast.Request): Promise<number> {
    if (request.kind === "ddl") throw new DbError(ErrorCode.InvalidRequest, "the tables of a sharded database are changed outside a transaction");
    const shard = await this.shards.shardInTransaction(request, this.open[0]?.[0] ?? null);
    if (shard === null) {
      throw new DbError(
        ErrorCode.InvalidRequest,
        "inside a transaction on a sharded database a statement names the shard key of its rows, or reads only reference tables: this one is for several shards, or for all of them. Send it on its own, or in a batch",
      );
    }
    return shard;
  }

  /** Refuses an exclusive transaction a second shard. */
  private second(): void {
    if (this.txn === "exclusive" && this.open.length > 0) {
      this.refused = true;
      throw new DbError(
        ErrorCode.SeveralShards,
        "a transaction that is its shard's only writer is on one shard: this one has come to a second. Run it with `transaction`, which runs beside other writers and may span shards",
      );
    }
  }

  /**
   * Whether the transaction is begun on `shard` with `request`, its first
   * statement there, in one round trip: where it has not begun there yet,
   * is not one that only reads, which goes on past a statement that
   * failed, and has no savepoint the shard must be given first.
   */
  private withBegin(shard: number, request: ast.Request): boolean {
    const statement = request.kind === "query" || request.kind === "insert" || request.kind === "update" || request.kind === "delete" || request.kind === "prepared";
    return statement && this.txn !== "read" && this.savepoints.length === 0 && !this.open.some(([n]) => n === shard);
  }

  /**
   * Begins the transaction on `shard` with its first statement there, and
   * answers what the statement does. Whatever the answer, the shard holds
   * the transaction from then on, unless the connection was lost.
   */
  private async beginWith(shard: number, request: ast.Request): Promise<ast.Response> {
    this.second();
    const pool = this.shards.pool(shard);
    try {
      return await this.first(shard, await pool.acquire(), request);
    } catch (e) {
      if (!lost(e)) throw e;
      // As in `on`: the shard was let go where the connection was kept,
      // and what was sent on it was undone with it.
      pool.clear();
      return await this.first(shard, await pool.acquire(), request);
    }
  }

  /** Sends a shard the transaction's begin and its first statement there. */
  private async first(shard: number, lease: Lease, statement: ast.Request): Promise<ast.Response> {
    let answers: ast.Response[];
    try {
      answers =
        this.txn === "optimistic"
          ? await lease.conn.callAnswered({ kind: "shard", shard: { kind: "begin_with", at: this.time, statement } }, 3)
          : [await lease.conn.call({ kind: "begin_with", txn: this.txn, lockWaitMs: this.lockWaitMs, statement })];
    } catch (e) {
      // Lost, the connection took the transaction with it; otherwise
      // the shard holds it, to be ended.
      if (lost(e)) lease.release();
      else this.held(shard, lease);
      throw e;
    }
    this.held(shard, lease);
    if (this.txn !== "optimistic") return answers[0]!;
    this.begun(shard, answers);
    return answers[2]!;
  }

  /** Takes the time and the ticket a shard answered an optimistic transaction's beginning with. */
  private begun(shard: number, answers: ast.Response[]): void {
    const [time, ticket] = answers;
    if (time?.kind !== "time" || ticket?.kind !== "chunk") throw unexpected("the beginning of a transaction");
    this.time = time.micros;
    this.tickets.set(shard, ticket.bytes);
  }

  /** Notes a connection that holds the transaction on its shard. */
  private held(shard: number, lease: Lease): void {
    lease.held = true;
    this.open.push([shard, lease]);
  }

  /** The transaction's connection to a shard, begun there if it has not been. */
  private async on(shard: number): Promise<Lease> {
    const open = this.open.find(([n]) => n === shard);
    if (open !== undefined) return open[1];
    this.second();
    const pool = this.shards.pool(shard);
    let lease = await pool.acquire();
    try {
      try {
        await this.begin(shard, lease);
      } catch (e) {
        if (!lost(e)) throw e;
        // The shard's server closed the connection: the shard was let go
        // there, as a move does, and the connections kept to it are no
        // good. Nothing of the transaction was on it; it is begun again
        // on a new connection, which finds the shard where it is now.
        lease.release();
        pool.clear();
        lease = await pool.acquire();
        await this.begin(shard, lease);
      }
      for (const name of this.savepoints) await lease.conn.call({ kind: "savepoint", name });
    } catch (e) {
      // Still held, the connection is closed, and the shard ends what it began.
      lease.release();
      throw e;
    }
    this.open.push([shard, lease]);
    return lease;
  }

  /** Begins the transaction on a shard's connection. */
  private async begin(shard: number, lease: Lease): Promise<void> {
    if (this.txn === "optimistic") {
      this.begun(shard, await lease.conn.callAnswered({ kind: "shard", shard: { kind: "begin_with", at: this.time, statement: null } }, 2));
    } else {
      const answer = await lease.conn.call({ kind: "begin", txn: this.txn, lockWaitMs: this.lockWaitMs });
      if (answer.kind !== "ok") throw unexpected("the beginning of a transaction");
    }
    lease.held = true;
  }

  /** A savepoint made, gone back to or let go of: on every shard the transaction has begun on. */
  private async savepoint(request: ast.Request & { kind: "savepoint" | "rollback_to" | "release" }): Promise<ast.Response> {
    if (request.kind === "savepoint") {
      this.savepoints.push(request.name);
    } else {
      const at = this.savepoints.lastIndexOf(request.name);
      if (at < 0) throw new DbError(ErrorCode.NotFound, `no savepoint ${JSON.stringify(request.name)}`);
      this.savepoints.length = request.kind === "rollback_to" ? at + 1 : at;
    }
    await all(this.open.map(([, lease]) => lease.conn.call(request)));
    return { kind: "ok" };
  }

  async call(request: ast.Request): Promise<ast.Response> {
    // After a statement that failed, only a rollback is left, to the
    // transaction's beginning or to a savepoint: as on one database,
    // where the server holds to it. Here a statement can fail before any
    // shard is sent it, and no shard knows.
    if (this.failed && request.kind !== "rollback_to") throw failedBefore();
    if (request.kind === "savepoint" || request.kind === "rollback_to" || request.kind === "release") {
      const answer = await this.savepoint(request);
      // Every savepoint that stands was made before anything failed:
      // back at one, nothing has.
      if (request.kind === "rollback_to") this.failed = false;
      return answer;
    }
    try {
      return await this.statement(request);
    } catch (e) {
      // One that only reads has nothing to commit, and goes on.
      if (this.txn !== "read") this.failed = true;
      throw e;
    }
  }

  private async statement(request: ast.Request): Promise<ast.Response> {
    const shard = await this.shardFor(request);
    try {
      if (this.withBegin(shard, request)) return await this.beginWith(shard, request);
      return await (await this.on(shard)).conn.call(request);
    } catch (e) {
      if (!(e instanceof DbError && e.code === ErrorCode.WrongShard)) throw e;
      // The shards changed under it: nothing was run, and the
      // transaction can be run again by the map as it is now.
      await this.shards.readAgain();
      throw new DbError(ErrorCode.Conflict, "the shards of the database changed while the transaction ran: nothing of it took effect, and it can be run again");
    }
  }

  /** Commits the transaction, or rolls it back, on every shard it has begun on. */
  async finish(commit: boolean): Promise<void> {
    const failedEarlier = commit && this.failed && !this.refused;
    const refused = commit && this.refused;
    // Refused a second shard, what it did on the first is undone: also
    // for whoever goes on to commit regardless.
    commit = commit && !this.refused && !this.failed;
    const open = this.open.splice(0);
    // Whatever the answer, the shard has ended it.
    const end = async (lease: Lease, kind: "commit" | "rollback"): Promise<void> => {
      try {
        const answer = await lease.conn.call({ kind });
        if (answer.kind !== "ok") throw unexpected(`a ${kind}`);
      } finally {
        lease.held = false;
        lease.release();
      }
    };
    if (!commit || open.length < 2 || this.txn !== "optimistic") {
      // Each shard ends its part at once.
      const outcome = await all(open.map(([, lease]) => end(lease, commit ? "commit" : "rollback"))).then(
        () => null,
        (e: unknown) => e,
      );
      if (refused) throw new DbError(ErrorCode.TransactionAborted, "the transaction was refused a second shard: nothing of it took effect");
      if (failedEarlier) throw failedBefore();
      if (outcome !== null) throw outcome;
      return;
    }
    // On several shards: each seals its part, under the ticket it gave
    // the transaction when it began there, and the database is asked to
    // commit the parts, at one place in its order or none of them: all at
    // once. A shard brought the commit before the seal waits for it.
    const parts = open.map(([shard]): [number, Uint8Array] => {
      const ticket = this.tickets.get(shard);
      if (ticket === undefined) throw unexpected("the beginning of a transaction");
      return [shard, ticket];
    });
    const sealed = Promise.allSettled(
      open.map(async ([, lease]) => {
        try {
          const answer = await lease.conn.call({ kind: "shard", shard: { kind: "seal" } });
          if (answer.kind !== "chunk") throw unexpected("the sealing of a transaction");
          lease.held = false;
          lease.release();
        } catch (e) {
          // A part not sealed is not committed: the database's answer
          // says so, and the seal's says why. This one is rolled back.
          await end(lease, "rollback").catch(() => undefined);
          throw e;
        }
      }),
    );
    const committed = this.whole.with((conn) => conn.call({ kind: "shard", shard: { kind: "commit", parts } })).then(ok);
    const [seals, committing] = await Promise.all([sealed, committed.then(() => null, (e: unknown) => ({ e }))]);
    for (const one of seals) if (one.status === "rejected") throw one.reason;
    if (committing !== null) throw committing.e;
  }
}

/** Waits for every one of `promises`, and throws the first error of them, if any: one request to each of several shards takes the time of the slowest, not of all. */
async function all(promises: Promise<unknown>[]): Promise<void> {
  for (const one of await Promise.allSettled(promises)) if (one.status === "rejected") throw one.reason;
}

/** Whether `e` says the connection was lost: whatever was sent on it was undone with it. */
function lost(e: unknown): boolean {
  return e instanceof DbError && e.code === ErrorCode.Connection;
}

function ok(answer: ast.Response): void {
  if (answer.kind !== "ok") throw unexpected("the commit of a transaction");
}
