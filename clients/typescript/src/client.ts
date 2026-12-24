// The client: statements, transactions, named locks, administration.

import type * as ast from "./ast.js";
import { ColumnDef, Delete, IndexDef, Insert, Query, RIGHT_NAMES, type Rights, TableDef, TableDelete, TableQuery, TableUpdate, Update, rightsBits, type Arg } from "./builders.js";
import { type Config, type Conn, type Connector, type Lease, Pool, configFromUrl } from "./conn.js";
import { DbError, ErrorCode } from "./errors.js";
import { Across, Shards } from "./shards.js";
import { type ReadValue, Timestamp, type Value, type WireValue, fromWire, toWire } from "./values.js";

function unexpected(what: string): DbError {
  return new DbError(ErrorCode.Connection, `the server answered ${what} with something else`);
}

function count(n: bigint): number {
  if (n > BigInt(Number.MAX_SAFE_INTEGER)) throw new DbError(ErrorCode.Connection, "a count beyond what a number can hold");
  return Number(n);
}

/** One row of a result: its values in order, also read by column name. */
export class Row {
  constructor(
    readonly columns: readonly string[],
    readonly values: readonly ReadValue[],
  ) {}

  /** The value of the named column. Throws if the result has no such column. */
  get(name: string): ReadValue {
    const at = this.columns.indexOf(name);
    if (at < 0) throw new DbError(ErrorCode.NotFound, `no column ${JSON.stringify(name)} in the result`);
    return this.values[at]!;
  }

  /** The value at a position, counting from 0. */
  at(index: number): ReadValue {
    if (index < 0 || index >= this.values.length) throw new DbError(ErrorCode.NotFound, `no column ${index} in the result`);
    return this.values[index]!;
  }

  /** An int column as a number. Throws if it is not an int, or one too large for a number to hold exactly. */
  int(name: string): number {
    const v = this.get(name);
    if (typeof v !== "number" || !Number.isSafeInteger(v)) throw new DbError(ErrorCode.TypeMismatch, `column ${JSON.stringify(name)} is not an int a number can hold`);
    return v;
  }

  /** An int column as a bigint, whatever its size. */
  bigint(name: string): bigint {
    const v = this.get(name);
    if (typeof v === "bigint") return v;
    if (typeof v === "number" && Number.isSafeInteger(v)) return BigInt(v);
    throw new DbError(ErrorCode.TypeMismatch, `column ${JSON.stringify(name)} is not an int`);
  }

  toObject(): Record<string, ReadValue> {
    return Object.fromEntries(this.columns.map((name, i) => [name, this.values[i]!]));
  }
}

/** The rows a statement returned, and how many rows it touched. */
export class Rows implements Iterable<Row> {
  readonly columns: readonly string[];
  readonly rows: readonly Row[];
  /** Rows a write inserted, updated or deleted, whether or not it returned them; rows a read returned. */
  readonly affected: number;
  /** For a query built `withTotal`: how many rows there are before offset and limit. */
  readonly total: number | null;

  constructor(set: ast.RowSet) {
    this.columns = set.columns;
    this.rows = set.rows.map((row) => new Row(set.columns, row.map(fromWire)));
    this.affected = count(set.affected);
    this.total = set.total === null ? null : count(set.total);
  }

  get length(): number {
    return this.rows.length;
  }

  [Symbol.iterator](): Iterator<Row> {
    return this.rows[Symbol.iterator]();
  }

  /** The first row, if there is one. */
  opt(): Row | null {
    return this.rows[0] ?? null;
  }

  /** The only row. An error if there is none or more than one. */
  one(): Row {
    if (this.rows.length === 1) return this.rows[0]!;
    if (this.rows.length === 0) throw new DbError(ErrorCode.NotFound, "expected one row, got none");
    throw new DbError(ErrorCode.InvalidRequest, "expected one row, got several");
  }

  /** One column of every row: the first, or the one named. */
  column(name?: string): ReadValue[] {
    return this.rows.map((row) => (name === undefined ? row.at(0) : row.get(name)));
  }

  objects(): Record<string, ReadValue>[] {
    return this.rows.map((row) => row.toObject());
  }
}

function rows(response: ast.Response): Rows {
  if (response.kind !== "rows") throw unexpected("a statement");
  return new Rows(response);
}

function ok(response: ast.Response): void {
  if (response.kind !== "ok") throw unexpected("a command");
}

/** Names as a refusal lists them: `["customer", "n"]`. */
function listed(names: readonly string[]): string {
  return `[${names.map((name) => JSON.stringify(name)).join(", ")}]`;
}

function spec<S>(statement: { spec: S } | S): S {
  if (statement instanceof TableQuery || statement instanceof TableUpdate || statement instanceof TableDelete) {
    throw new TypeError(`${statement.constructor.name} has no access method; choose key(), range(), index(), whole(), planned(), etc.`);
  }
  return statement instanceof Query ||
    statement instanceof Insert ||
    statement instanceof Update ||
    statement instanceof Delete ||
    statement instanceof TableDef ||
    statement instanceof ColumnDef ||
    statement instanceof IndexDef
    ? (statement.spec as S)
    : (statement as S);
}

/**
 * What a `Client` and a `Transaction` have in common, so code that reads
 * and writes can be handed either.
 *
 * On a `Client` each statement is its own transaction: it takes effect
 * whole or not at all, and is durable when the call returns.
 */
export abstract class Db {
  /** Sends one request and returns its answer. The other methods are built on this. */
  abstract call(request: ast.Request): Promise<ast.Response>;

  /** Runs a query. */
  async query(query: Query | ast.QuerySpec): Promise<Rows> {
    return rows(await this.call({ kind: "query", query: spec(query) }));
  }

  /** Runs a query and gives its first row, if it has one. */
  async queryOpt(query: Query | ast.QuerySpec): Promise<Row | null> {
    return (await this.query(query)).opt();
  }

  /** Runs a query that must give exactly one row. */
  async queryOne(query: Query | ast.QuerySpec): Promise<Row> {
    return (await this.query(query)).one();
  }

  /** The row with this primary key. */
  get(table: string, key: Iterable<Arg>): Promise<Row | null> {
    return this.queryOpt(Query.table(table).key(key));
  }

  /**
   * Inserts rows. The result holds what `returning` asked for and, as
   * `affected`, how many rows were inserted or updated.
   */
  async insert(insert: Insert | ast.InsertSpec): Promise<Rows> {
    return rows(await this.call({ kind: "insert", insert: spec(insert) }));
  }

  async update(update: Update | ast.UpdateSpec): Promise<Rows> {
    return rows(await this.call({ kind: "update", update: spec(update) }));
  }

  async delete(del: Delete | ast.DeleteSpec): Promise<Rows> {
    return rows(await this.call({ kind: "delete", delete: spec(del) }));
  }

  /**
   * Runs a query and says what it made the server read, instead of
   * giving its rows: see `Explained`. For finding out why a query is
   * slow, or whether one will be when the table has grown.
   */
  async explain(query: Query | ast.QuerySpec): Promise<Explained> {
    return explained(await this.call({ kind: "explain", statement: { kind: "query", query: spec(query) } }));
  }

  /** The same for a prepared query run with these values. */
  async explainPrepared(prepared: Prepared, params: Iterable<Value> = []): Promise<Explained> {
    return explained(await this.call({ kind: "explain", statement: preparedRun(prepared, params) }));
  }

  /**
   * Runs a prepared statement with a value for each of its `param`s, in
   * order: see `Prepared`. The result is what the statement gives when
   * run as it is: a query's rows, or what a write returns.
   */
  async execute(prepared: Prepared, params: Iterable<Value> = []): Promise<Rows> {
    return rows(await this.call(preparedRun(prepared, params)));
  }

  private async ddl(ddl: ast.Ddl): Promise<void> {
    ok(await this.call({ kind: "ddl", ddl }));
  }

  /** Creates a table. An error if one of that name exists. */
  createTable(def: TableDef | ast.TableSpec): Promise<void> {
    return this.ddl({ kind: "create_table", def: spec(def), ifNotExists: false });
  }

  /** Creates a table unless one of that name exists. Does not compare the definitions. */
  createTableIfNotExists(def: TableDef | ast.TableSpec): Promise<void> {
    return this.ddl({ kind: "create_table", def: spec(def), ifNotExists: true });
  }

  dropTable(name: string): Promise<void> {
    return this.ddl({ kind: "drop_table", name, ifExists: false });
  }

  dropTableIfExists(name: string): Promise<void> {
    return this.ddl({ kind: "drop_table", name, ifExists: true });
  }

  /** Adds a column. Existing rows read its default, or NULL. */
  addColumn(table: string, column: ColumnDef | ast.ColumnSpec): Promise<void> {
    return this.ddl({ kind: "add_column", table, column: spec(column), ifNotExists: false });
  }

  addColumnIfNotExists(table: string, column: ColumnDef | ast.ColumnSpec): Promise<void> {
    return this.ddl({ kind: "add_column", table, column: spec(column), ifNotExists: true });
  }

  dropColumn(table: string, column: string): Promise<void> {
    return this.ddl({ kind: "drop_column", table, column, ifExists: false });
  }

  dropColumnIfExists(table: string, column: string): Promise<void> {
    return this.ddl({ kind: "drop_column", table, column, ifExists: true });
  }

  /** Adds an index and fills it from the rows already there. */
  createIndex(table: string, index: IndexDef | ast.IndexSpec): Promise<void> {
    return this.ddl({ kind: "create_index", table, index: spec(index), ifNotExists: false });
  }

  createIndexIfNotExists(table: string, index: IndexDef | ast.IndexSpec): Promise<void> {
    return this.ddl({ kind: "create_index", table, index: spec(index), ifNotExists: true });
  }

  dropIndex(table: string, index: string): Promise<void> {
    return this.ddl({ kind: "drop_index", table, index, ifExists: false });
  }

  dropIndexIfExists(table: string, index: string): Promise<void> {
    return this.ddl({ kind: "drop_index", table, index, ifExists: true });
  }

  /** Every table's definition as the server holds it. */
  async describe(): Promise<ast.TableSpec[]> {
    const response = await this.call({ kind: "describe" });
    if (response.kind !== "tables") throw unexpected("describe");
    return response.tables;
  }

  /** One table's definition, if the table exists. */
  async describeTable(name: string): Promise<ast.TableSpec | null> {
    return (await this.describe()).find((t) => t.name === name) ?? null;
  }

  /** The server's clock. Inside a transaction, the moment it began. */
  async now(): Promise<Timestamp> {
    const response = await this.call({ kind: "now" });
    if (response.kind !== "time") throw unexpected("now");
    return new Timestamp(response.micros);
  }
}

/**
 * What a query made the server read: the answer of `Db.explain`.
 *
 * A query reads the range it names, in order, and filters what that
 * gives; one that names none reads a range the server chose from its
 * filter, or the whole table. What can be wrong with either is that far
 * more is read than the query returns, and these figures say so, with
 * the way in that was taken.
 */
export interface Explained {
  /** Entries read from indexes: those of an ordered index's range, the children a tree walk found, a search's hits. */
  readonly indexEntries: number;
  /** Rows read from tables: in key order, through an index, and by joins and subqueries. */
  readonly rowsRead: number;
  /** Rows the query returned. */
  readonly rowsReturned: number;
  /** How long the server took over it, in seconds. */
  readonly took: number;
  /**
   * The way into each table: the query's own if it named one, then each
   * the server chose, for the query or for a join or subquery of it,
   * marked `chosen`. For example `"mails" by index "mails_user_date",
   * chosen`, or `"mails" by the whole table, chosen` where nothing fit.
   */
  readonly way: string;
}

function explained(response: ast.Response): Explained {
  const row = rows(response).one();
  // A figure below zero is none: the server counts up from nothing.
  const figure = (name: string): number => {
    const n = row.bigint(name);
    return n < 0n ? 0 : count(n);
  };
  const way = row.get("way");
  if (typeof way !== "string") throw unexpected("explain");
  return { indexEntries: figure("index_entries"), rowsRead: figure("rows_read"), rowsReturned: figure("rows_returned"), took: figure("micros") / 1e6, way };
}

/** A query, an insert, an update or a delete, as a builder: what can be prepared, and what a batch holds. */
export type Statement = Query | Insert | Update | Delete;

function statementRequest(statement: Statement): ast.Request {
  if (statement instanceof Query) return { kind: "query", query: statement.spec };
  if (statement instanceof Insert) return { kind: "insert", insert: statement.spec };
  if (statement instanceof Update) return { kind: "update", update: statement.spec };
  if (statement instanceof Delete) return { kind: "delete", delete: statement.spec };
  throw new TypeError("expected a Query, an Insert, an Update or a Delete");
}

/** The values to run a prepared statement with, as the wire holds them. */
function paramValues(params: Iterable<Value>): WireValue[] {
  if (typeof params === "string" || params === null || typeof (params as Iterable<Value>)?.[Symbol.iterator] !== "function") {
    throw new TypeError("expected a list of values; one value is written [value]");
  }
  return Array.from(params, (value) => {
    if (value === undefined) throw new TypeError("undefined is not a value; use null for NULL");
    return toWire(value);
  });
}

/** The request that runs `prepared` with these values. The statement goes along; a connection that has sent it before leaves it out. */
function preparedRun(prepared: Prepared, params: Iterable<Value>): ast.Request {
  if (!(prepared instanceof Prepared)) throw new TypeError("expected a Prepared");
  return { kind: "prepared", id: prepared.id, statement: prepared.statement, params: paramValues(params) };
}

/** What a prepared statement is known by: unlike any other's in this process. */
let nextPrepared = 1n;

/**
 * A statement to run many times with different values, as a prepared
 * statement is in SQL. Where the values go it says `param(0)`,
 * `param(1)`, and so on; `Db.execute` then runs it with a value for each.
 *
 * Each connection sends the statement to the server once, which keeps it
 * as it is decoded; after that only its number and the values travel.
 * That is most of what a small request costs either side, so it is worth
 * doing for whatever an application runs often: build each such
 * statement once, when the application starts, and keep it.
 *
 * ```ts
 * const byToken = new Prepared(Query.table("sessions").index("sessions_token", KeyRange.eq([param(0)])));
 * const session = (await db.execute(byToken, [tokenHash])).opt();
 * ```
 *
 * It belongs to no client or connection, and may be used with any,
 * inside a transaction or not.
 */
export class Prepared {
  /** What connections know it by. */
  readonly id: bigint;
  /** The statement as it is sent. */
  readonly statement: ast.Request;

  constructor(statement: Statement) {
    this.statement = statementRequest(statement);
    this.id = nextPrepared++;
  }
}

/**
 * Statements to run as one transaction, sent to the server whole: see
 * `Client.batch`. Each method gives a new batch, as the builders do.
 */
export class Batch {
  readonly items: readonly ast.BatchItemSpec[];

  constructor(items: readonly ast.BatchItemSpec[] = []) {
    this.items = items;
  }

  /** Adds a statement, to run after those added before it. */
  add(statement: Statement): Batch {
    return new Batch([...this.items, { statement: statementRequest(statement), expect: null }]);
  }

  /** Adds a prepared statement with the values to run it with. */
  addPrepared(prepared: Prepared, params: Iterable<Value> = []): Batch {
    return new Batch([...this.items, { statement: preparedRun(prepared, params), expect: null }]);
  }

  /**
   * Says how many rows the statement added last must affect (a query:
   * return). If it affects any other number the batch stops there with
   * `ErrorCode.Unmet`, and nothing of it takes effect. This is how a
   * later statement is made to depend on an earlier one: debit an
   * account `filter`ed on its balance and `expect(1)`, and the credit
   * after it happens only if the debit did.
   */
  expect(rows: number | bigint): Batch {
    if (typeof rows === "number" ? !Number.isSafeInteger(rows) || rows < 0 : typeof rows !== "bigint" || rows < 0n || rows > 0xffff_ffff_ffff_ffffn) {
      throw new RangeError(`${String(rows)} is not a number of rows`);
    }
    if (this.items.length === 0) throw new TypeError("a batch with no statement has none to expect rows of");
    const last = this.items[this.items.length - 1]!;
    return new Batch([...this.items.slice(0, -1), { ...last, expect: BigInt(rows) }]);
  }

  get length(): number {
    return this.items.length;
  }

  get isEmpty(): boolean {
    return this.items.length === 0;
  }
}

function ended(): DbError {
  return new DbError(ErrorCode.TransactionAborted, "the transaction has already ended");
}

/**
 * An open transaction. Statements run through it see each other's
 * effects; nobody else sees them until `commit`. It occupies one pooled
 * connection until it is committed or rolled back (in a sharded
 * database, one to each shard it has come to): end every transaction
 * that is begun, or use `Client.transaction`, which does.
 *
 * After a statement fails, the transaction can only be rolled back, or
 * rolled back to a savepoint taken before the failure.
 */
export class Transaction extends Db {
  private lease: Lease | null;
  /** In a sharded database: the transaction as it is on each shard it has come to, in place of `lease`. */
  private across: Across | null = null;
  private queue: Promise<unknown> = Promise.resolve();
  private didConflict = false;
  private didSpanShards = false;
  private didSpan = false;
  /**
   * How to begin it, while it has not begun on the server: its first
   * statement takes the begin along.
   */
  private pending: { txn: ast.TxnKind; lockWaitMs: bigint } | null;

  constructor(lease: Lease | null, pending: { txn: ast.TxnKind; lockWaitMs: bigint } | null = null, across: Across | null = null) {
    super();
    this.lease = lease;
    this.pending = pending;
    this.across = across;
  }

  /**
   * Whether the server has ended the transaction because a commit made
   * beside it changed something it had read: it can be run again. Only
   * an optimistic transaction ever is.
   */
  get conflicted(): boolean {
    return this.didConflict;
  }

  /**
   * Whether the server has refused the transaction a second shard of a
   * sharded database, as the only writer of the first: nothing of it
   * took effect, and it can be run beside the other writers.
   */
  get cameToSeveralShards(): boolean {
    return this.didSpanShards;
  }

  /** Whether, in a sharded database, it has come to more than one shard. */
  get spansShards(): boolean {
    return this.didSpan;
  }

  get ended(): boolean {
    return this.lease === null && this.across === null;
  }

  /** One request at a time, in the order they were made. */
  private inTurn<T>(work: () => Promise<T>): Promise<T> {
    const result = this.queue.then(work);
    this.queue = result.catch(() => undefined);
    return result;
  }

  private note(e: unknown): never {
    if (e instanceof DbError && e.code === ErrorCode.Conflict) this.didConflict = true;
    if (e instanceof DbError && e.code === ErrorCode.SeveralShards) this.didSpanShards = true;
    throw e;
  }

  call(request: ast.Request): Promise<ast.Response> {
    return this.inTurn(async () => {
      const across = this.across;
      if (across !== null) {
        try {
          return await across.call(request).catch((e) => this.note(e));
        } finally {
          this.didSpan ||= across.spans;
        }
      }
      const lease = this.lease;
      if (!lease) throw ended();
      const begin = this.pending;
      if (begin === null) return lease.conn.call(request).catch((e) => this.note(e));
      // Its first statement: the server begins the transaction and runs
      // the statement in it. Whatever it answers, the connection then
      // carries a transaction that has to be ended.
      this.pending = null;
      lease.held = true;
      try {
        return await lease.conn.call({ kind: "begin_with", txn: begin.txn, lockWaitMs: begin.lockWaitMs, statement: request });
      } catch (e) {
        if (lease.conn.neverLeft) {
          // Refused here, before it was sent: the server has begun
          // nothing. The transaction is still to begin, with whatever
          // statement comes next; were it taken for begun, that
          // statement would go out alone.
          this.pending = begin;
          lease.held = false;
        }
        return this.note(e);
      }
    });
  }

  private finish(kind: "commit" | "rollback"): Promise<void> {
    return this.inTurn(async () => {
      const across = this.across;
      if (across !== null) {
        this.across = null;
        await across.finish(kind === "commit").catch((e) => this.note(e));
        return;
      }
      const lease = this.lease;
      if (!lease) throw ended();
      this.lease = null;
      if (this.pending !== null) {
        // It ran no statement, so it never began: there is nothing on
        // the server to end.
        this.pending = null;
        lease.release();
        return;
      }
      try {
        // Whatever the answer, the server has ended the transaction: an
        // error on commit means it was rolled back.
        ok(await lease.conn.call({ kind }).catch((e) => this.note(e)));
      } finally {
        lease.held = false;
        lease.release();
      }
    });
  }

  /** Makes the transaction's changes permanent and visible. When this resolves they are on disk. */
  commit(): Promise<void> {
    return this.finish("commit");
  }

  rollback(): Promise<void> {
    return this.finish("rollback");
  }

  /** Marks a point to return to with `rollbackTo`. */
  async savepoint(name: string): Promise<void> {
    ok(await this.call({ kind: "savepoint", name }));
  }

  /**
   * Undoes everything since the savepoint, which stays in place. Also
   * clears the failed state a statement error left behind.
   */
  async rollbackTo(name: string): Promise<void> {
    ok(await this.call({ kind: "rollback_to", name }));
  }

  /** Forgets the savepoint, keeping what was done since. */
  async release(name: string): Promise<void> {
    ok(await this.call({ kind: "release", name }));
  }

  /** Rolls back if the transaction is still open, and never throws. */
  async abandon(): Promise<void> {
    if (!this.ended) await this.rollback().catch(() => undefined);
  }
}

/** A named lock held on the server. See `Client.lock`. */
export class LockGuard {
  private lease: Lease | null;

  constructor(
    lease: Lease,
    readonly name: string,
  ) {
    this.lease = lease;
  }

  /** Gives the lock up. */
  async unlock(): Promise<void> {
    const lease = this.lease;
    this.lease = null;
    if (!lease) return;
    try {
      ok(await lease.conn.call({ kind: "unlock", name: this.name }));
      lease.held = false;
    } finally {
      // Still held, the connection is closed, which gives the lock up too.
      lease.release();
    }
  }
}

/**
 * How many runs `Client.transaction` makes in all of a transaction that
 * spans the shards of a sharded database, where it cannot be the only
 * writer, before it gives the conflict of the last.
 */
const RUNS_ACROSS = 24;

/** The requests that go straight to a shard of a sharded database, where they are for one. */
const ROUTED: ReadonlySet<ast.Request["kind"]> = new Set(["query", "insert", "update", "delete", "prepared", "batch"]);

/** A handle on the database. It keeps a small pool of connections and opens them as they are needed. */
export class Client extends Db {
  private readonly pool: Pool;
  /** What the client keeps of a sharded database, from when a server says the database is one. */
  private readonly shards: Shards;

  private constructor(readonly config: Config, connector?: Connector) {
    super();
    const runs = config.optimisticRuns as number | null | undefined;
    if (runs != null && (!Number.isSafeInteger(runs) || runs < 0)) throw new RangeError(`optimisticRuns must be a whole number of runs, not ${String(runs)}`);
    // A configuration without the setting, as one made before it was: the default.
    this.pool = new Pool(runs == null ? { ...config, optimisticRuns: 2 } : config, connector);
    this.shards = new Shards(this.pool);
  }

  /**
   * Builds a client from a `database://` URL or a `Config` without
   * opening a connection. A malformed URL still throws here; connections
   * open on the first request, so a service can start while the database
   * is temporarily unreachable.
   */
  static lazy(target: string | Config, connector?: Connector): Client {
    return new Client(typeof target === "string" ? configFromUrl(target) : target, connector);
  }

  /**
   * Connects to a `database://` URL or a `Config`, checking the address
   * and the password with one connection. With a `connector`, the
   * connections are the ones it opens, and the address is not used.
   */
  static async connect(target: string | Config, connector?: Connector): Promise<Client> {
    const client = Client.lazy(target, connector);
    await client.ping();
    return client;
  }

  async call(request: ast.Request): Promise<ast.Response> {
    if (this.pool.sharded) {
      const answers = await this.onItsShard(request, 1);
      if (answers !== null) return answers[0]!;
    }
    return this.pool.with((conn) => conn.call(request));
  }

  /**
   * Sends a statement or a batch of a sharded database straight to the
   * shard that holds every row it names, or to any shard if it reads
   * only reference tables, and gives the answers of its `statements`.
   * Gives `null` where there is no such shard: the request then goes to
   * the database itself.
   */
  private async onItsShard(request: ast.Request, statements: number): Promise<ast.Response[] | null> {
    if (!ROUTED.has(request.kind)) return null;
    const shard = await this.shards.shardFor(request);
    if (shard === null) return null;
    try {
      return await this.shards.pool(shard).with((conn) => (request.kind === "batch" ? conn.callBatch(request, statements) : conn.call(request).then((answer) => [answer])));
    } catch (e) {
      if (!(e instanceof DbError && e.code === ErrorCode.WrongShard)) throw e;
      // The map this client keeps is old: it is read again, and the
      // request, which the shard did not run, goes the long way this
      // once.
      await this.shards.readAgain();
      return null;
    }
  }

  /** Whether the server answers. */
  async ping(): Promise<void> {
    ok(await this.call({ kind: "ping" }));
  }

  /**
   * In a sharded database: creates a table whose rows are split between
   * the shards by `keyColumns`, the first columns of its primary key.
   * Rows that agree on them are in one shard, and a statement that names
   * them runs on that shard alone. Columns that are not the first of the
   * primary key, or none, are refused before anything is sent.
   */
  async createShardedTable(def: TableDef | ast.TableSpec, keyColumns: Iterable<string>): Promise<void> {
    if (typeof keyColumns === "string") throw new TypeError("expected a list of column names");
    const table = spec(def);
    const key = Array.from(keyColumns);
    if (key.length === 0 || key.some((column, at) => column !== table.primaryKey[at])) {
      throw new DbError(ErrorCode.InvalidRequest, `the shard key of table ${JSON.stringify(table.name)} is the first columns of its primary key ${listed(table.primaryKey)}: not ${listed(key)}`);
    }
    ok(await this.call({ kind: "shard", shard: { kind: "create_table", def: table, key: key.length, ifNotExists: false } }));
  }

  /**
   * In a sharded database: creates a reference table, copied whole into
   * every shard. For small tables read beside the others and seldom
   * written: every statement finds it on its own shard, and a write to
   * it is made on all of them at once.
   */
  async createReferenceTable(def: TableDef | ast.TableSpec): Promise<void> {
    ok(await this.call({ kind: "shard", shard: { kind: "create_table", def: spec(def), key: 0, ifNotExists: false } }));
  }

  /**
   * Closes the idle connections now, and the ones in use as they are
   * released. The client can still be used and will reconnect.
   */
  close(): void {
    this.pool.clear();
    this.shards.clear();
  }

  // ---- transactions

  private async beginWith(txn: ast.TxnKind): Promise<Transaction> {
    const lease = await this.pool.acquire();
    if (this.pool.sharded) {
      lease.release();
      return this.across(txn);
    }
    try {
      ok(await lease.conn.call({ kind: "begin", txn, lockWaitMs: BigInt(Math.trunc(this.config.lockWait * 1000)) }));
    } catch (e) {
      lease.release();
      throw e;
    }
    lease.held = true;
    return new Transaction(lease);
  }

  /**
   * A transaction that begins on the server with its first statement:
   * the two travel as one request. Until then nothing has been sent, and
   * it reads and holds nothing.
   */
  private async beginLater(txn: ast.TxnKind): Promise<Transaction> {
    const lease = await this.pool.acquire();
    if (this.pool.sharded) {
      lease.release();
      return this.across(txn);
    }
    return new Transaction(lease, { txn, lockWaitMs: BigInt(Math.trunc(this.config.lockWait * 1000)) });
  }

  /**
   * A transaction of a sharded database, which has begun nowhere: it
   * begins on each shard its statements come to, and on none before.
   */
  private across(txn: ast.TxnKind): Transaction {
    return new Transaction(null, null, new Across(this.shards, this.pool, txn, BigInt(Math.trunc(this.config.lockWait * 1000))));
  }

  /**
   * Starts a transaction that is the database's only writer until it
   * ends. It waits for any other writer to finish, and every other
   * writer then waits for it: keep it short. Its commit cannot conflict.
   * In a sharded database it is on one shard: a statement of it for a
   * second is refused with `ErrorCode.SeveralShards`.
   */
  begin(): Promise<Transaction> {
    return this.beginWith("exclusive");
  }

  /**
   * Starts a transaction that may write and holds nobody up: it runs
   * beside other writers, on a copy of the database that only it sees.
   * Its `commit` checks that no commit made meanwhile has changed
   * anything it was told; if one has, the commit fails with
   * `ErrorCode.Conflict`, nothing of the transaction takes effect, and
   * it can be run again. `transaction` does all of that.
   */
  beginOptimistic(): Promise<Transaction> {
    return this.beginWith("optimistic");
  }

  /**
   * Starts a transaction that only reads. It sees the database as of
   * this moment whatever is written meanwhile, and blocks nobody.
   */
  beginRead(): Promise<Transaction> {
    return this.beginWith("read");
  }

  /**
   * Runs `work(tx)` in a writing transaction: commits if it resolves,
   * rolls back if it throws. The result is as if nothing else had
   * written while it ran.
   *
   * `work` may be called more than once. It runs first beside other
   * writers (see `beginOptimistic`), so that it holds nobody up while it
   * waits for its statements' answers. If another writer's commit then
   * proves to have changed something it read, that run is undone whole
   * and `work` is called again: once more the same way, and after that
   * as the database's only writer, which cannot fail so. `work` should
   * therefore do nothing but talk to the database through the
   * transaction it is given; use `exclusive` for work that must run
   * exactly once.
   *
   * How many runs it gets beside the others is `optimisticRuns` of the
   * configuration (`?optimistic_runs=`), 2 unless set. While more than a
   * third of this client's transactions conflict on their first run, a
   * second such run would mostly conflict again, and a transaction that
   * conflicts goes straight to the write lock instead; and only one
   * transaction in eight is then run beside the others at all, which is
   * enough to notice when the conflicts are over.
   *
   * In a sharded database a transaction that comes to several shards
   * cannot be the only writer. Once a run has come to several, or a run
   * as the only writer is refused a second shard with
   * `ErrorCode.SeveralShards`, `work` is run beside the others again for
   * as long as it conflicts, up to 24 runs in all, and the conflict of
   * the last is then thrown.
   *
   * The transaction begins on the server with its first statement, not
   * when `work` is called: the two are sent as one request. What it sees
   * of the database is as of that statement. (For statements that need
   * no answers from each other, `batch` sends the whole transaction as
   * one.)
   */
  async transaction<T>(work: (tx: Transaction) => Promise<T>): Promise<T> {
    // Where conflicts are the rule, a run beside the others mostly
    // conflicts: a second such run is not made, and of the first runs
    // only enough to notice when that is over.
    const first = this.pool.firstRun();
    // Once the run as the only writer was refused because the
    // transaction spans shards, every run is beside the others.
    let across = false;
    let conflict: unknown;
    for (let run = 0; !across || run < RUNS_ACROSS; run++) {
      // Runs across shards after the second wait a moment, more each
      // time up to 10 ms, for the commits they conflict with to be over.
      if (across && run > 1) await new Promise((resolve) => setTimeout(resolve, Math.min(run, 10)));
      if (!across && (run >= this.pool.config.optimisticRuns || (run === 0 ? first === null : this.pool.contended()))) {
        const tx = await this.beginLater("exclusive");
        let value: T;
        try {
          value = await work(tx);
        } catch (e) {
          // By what the transaction was told, not by what `work`
          // throws, which may be an error of its own making.
          const several = tx.cameToSeveralShards;
          await tx.abandon();
          if (!several) throw e;
          across = true;
          continue;
        }
        try {
          await tx.commit();
        } catch (e) {
          if (!(e instanceof DbError && e.code === ErrorCode.SeveralShards) && !tx.cameToSeveralShards) throw e;
          across = true;
          continue;
        }
        return value;
      }
      const tx = await this.beginLater("optimistic");
      let value: T;
      try {
        value = await work(tx);
      } catch (e) {
        const conflicted = tx.conflicted;
        await tx.abandon();
        if (!conflicted) throw e;
        if (run === 0) this.pool.noteFirstRun(true, 1);
        // One that came to several shards cannot be their only writer.
        across ||= tx.spansShards;
        conflict = e;
        continue;
      }
      try {
        await tx.commit();
      } catch (e) {
        if (!(e instanceof DbError && e.code === ErrorCode.Conflict)) throw e;
        if (run === 0) this.pool.noteFirstRun(true, 1);
        across ||= tx.spansShards;
        conflict = e;
        continue;
      }
      if (run === 0) this.pool.noteFirstRun(false, first ?? 1);
      return value;
    }
    throw conflict;
  }

  /**
   * Runs the statements of `batch` as one transaction, in one request:
   * all of them take effect or none does, nothing else is written
   * between them, and they are on disk when this resolves. Gives one
   * result for each statement, in order.
   *
   * This is for a transaction whose statements need nothing from each
   * other's answers. Where `transaction` talks to the server once per
   * statement and may be run again after a conflict, a batch is one
   * round trip and runs once, as the database's only writer for the
   * moment it takes. A statement can still be made a condition of the
   * rest: see `Batch.expect`. A batch of queries alone reads one moment
   * of the database and holds nobody up.
   */
  async batch(batch: Batch): Promise<Rows[]> {
    if (!(batch instanceof Batch)) throw new TypeError("expected a Batch");
    const statements = batch.items.length;
    if (statements === 0) return [];
    const request: ast.Request & { kind: "batch" } = { kind: "batch", items: [...batch.items] };
    const answers = (this.pool.sharded ? await this.onItsShard(request, statements) : null) ?? (await this.pool.with((conn) => conn.callBatch(request, statements)));
    return answers.map(rows);
  }

  /**
   * Runs `work(tx)`, once, in a transaction that is the database's only
   * writer while it runs (see `begin`). It becomes the writer with its
   * first statement, which is when it begins on the server.
   */
  async exclusive<T>(work: (tx: Transaction) => Promise<T>): Promise<T> {
    const tx = await this.beginLater("exclusive");
    let value: T;
    try {
      value = await work(tx);
    } catch (e) {
      await tx.abandon();
      throw e;
    }
    await tx.commit();
    return value;
  }

  /**
   * Runs `work(tx)`, once, in a transaction that is the database's only
   * writer while it runs, as `exclusive` does, but without first waiting
   * for the commits before it to reach the disk: for transactions that
   * queue for the same rows.
   *
   * An `exclusive` transaction shows `work` only what is on disk, so each
   * begins by waiting for the sync of the one before it, and a queue of
   * them moves at one sync apiece. Here `work` reads the newest commit as
   * it stands, which a crash in the next moment may still take back, and
   * nothing leaves this call until that cannot happen: the value `work`
   * resolves with, or what it throws, is given to the caller only once
   * every commit the transaction read is on disk, and its own with them.
   * The transactions then follow each other as fast as they run and share
   * the syncs. If that never comes to pass, because the disk fails first,
   * the call fails with the disk's error whatever `work` did.
   *
   * The price is a rule for `work`: it must do nothing but talk to the
   * database through the transaction it is given, since whatever else it
   * did with what it read could be about a commit that, after a crash,
   * was never made. What the call returns is safe to act on.
   *
   * Only a database held in this process (the packages `@hoie/database`
   * and `@hoie/database-wasm`, under Node and in a browser) has such
   * transactions. Over a connection to a server this is `exclusive`.
   */
  async serial<T>(work: (tx: Transaction) => Promise<T>): Promise<T> {
    const lease = await this.pool.acquire();
    let begun: boolean;
    try {
      begun = await lease.conn.beginSerial(Math.trunc(this.config.lockWait * 1000));
    } catch (e) {
      lease.release();
      throw e;
    }
    if (!begun) {
      lease.release();
      // Over a server: `exclusive`, which begins with work's first statement.
      return this.exclusive(work);
    }
    lease.held = true;
    const tx = new Transaction(lease);
    let value: T;
    try {
      value = await work(tx);
    } catch (e) {
      // What `work` threw may rest on what it read, so it is the caller's
      // only once that is on disk, which is what the rollback waits for.
      // If the wait fails (the disk did), the caller is told that, and
      // not what `work` made of a commit that may never have been. A
      // transaction `work` ended itself has waited already.
      if (!tx.ended) await tx.rollback();
      throw e;
    }
    await tx.commit();
    return value;
  }

  /** The same for a transaction that only reads: `work` sees one moment of the database, that of its first statement. */
  async read<T>(work: (tx: Transaction) => Promise<T>): Promise<T> {
    const tx = await this.beginLater("read");
    try {
      return await work(tx);
    } finally {
      await tx.abandon();
    }
  }

  // ---- named locks

  /**
   * Takes the named lock, waiting as long as it takes. The lock belongs
   * to the guard, not to a transaction: it is held until `unlock`. For
   * work that only one process should do at a time, such as migrations.
   */
  async lock(name: string): Promise<LockGuard> {
    for (;;) {
      // Wait in slices, so a statement timeout cannot cut the wait.
      const guard = await this.lockFor(name, 5_000n);
      if (guard) return guard;
    }
  }

  /** Takes the named lock if nobody holds it. */
  tryLock(name: string): Promise<LockGuard | null> {
    return this.lockFor(name, 0n);
  }

  private async lockFor(name: string, waitMs: bigint): Promise<LockGuard | null> {
    const lease = await this.pool.acquire();
    try {
      const response = await lease.conn.call({ kind: "lock", name, waitMs });
      if (response.kind !== "flag") throw unexpected("lock");
      if (response.value) {
        lease.held = true;
        return new LockGuard(lease, name);
      }
    } catch (e) {
      lease.release();
      throw e;
    }
    lease.release();
    return null;
  }

  /** Server-wide operations. Most need the administrator's password. */
  get admin(): Admin {
    return new Admin(this.pool);
  }

  /**
   * The roles of this client's database: who else may connect to it, and
   * what they may do. For a client that connected with the database's
   * own password or the administrator's, not as a role.
   */
  get roles(): Roles {
    return new Roles(this.pool);
  }
}

/** What a role of the database may do: one entry of `Roles.list`. */
export interface RoleRights {
  readonly role: string;
  /** The table the rights are on; `null` for the rights the role holds on every table, which every role is listed with, held or not. */
  readonly table: string | null;
  readonly rights: Rights;
}

/**
 * The roles of a database. See `Client.roles`.
 *
 * A role is a name with a password of its own and rights on tables. A
 * client connects as one by naming it (`role` in the configuration,
 * `?role=` in the URL) with the role's password, and each of its
 * statements is then refused unless the role holds the right for
 * everything the statement would read or change.
 */
export class Roles {
  constructor(private readonly pool: Pool) {}

  private call(admin: ast.AdminRequest): Promise<ast.Response> {
    return this.pool.with((conn) => conn.call({ kind: "admin", admin }));
  }

  /** Makes a role, which may do nothing until it is granted rights. */
  async create(name: string, password: string): Promise<void> {
    ok(await this.call({ kind: "create_role", name, password, ifNotExists: false }));
  }

  /** Makes a role unless there is one of that name, which is left as it is, password and rights. */
  async createIfNotExists(name: string, password: string): Promise<void> {
    ok(await this.call({ kind: "create_role", name, password, ifNotExists: true }));
  }

  /** Removes a role and its rights. Its connections are refused from their next statement on. */
  async drop(name: string): Promise<void> {
    ok(await this.call({ kind: "drop_role", name, ifExists: false }));
  }

  async dropIfExists(name: string): Promise<void> {
    ok(await this.call({ kind: "drop_role", name, ifExists: true }));
  }

  /** Changes a role's password. Connections already open stay open. */
  async setPassword(name: string, password: string): Promise<void> {
    ok(await this.call({ kind: "set_role_password", name, password }));
  }

  /** Gives a role rights on one table. */
  async grant(role: string, rights: Rights, table: string): Promise<void> {
    ok(await this.call({ kind: "grant", role, table: tableName(table), rights: rightsBits(rights) }));
  }

  /** Gives a role rights on every table of the database, those made later included. `Rights.SCHEMA` so given is also the right to create tables. */
  async grantEverywhere(role: string, rights: Rights): Promise<void> {
    ok(await this.call({ kind: "grant", role, table: null, rights: rightsBits(rights) }));
  }

  /**
   * Takes rights on one table from a role. Fails, having changed
   * nothing, if the role holds one of them on every table: such a right
   * is taken with `revokeEverywhere`.
   */
  async revoke(role: string, rights: Rights, table: string): Promise<void> {
    ok(await this.call({ kind: "revoke", role, table: tableName(table), rights: rightsBits(rights) }));
  }

  /** Takes rights from a role on every table, however they were granted. When this resolves, no statement that begins runs by them. */
  async revokeEverywhere(role: string, rights: Rights): Promise<void> {
    ok(await this.call({ kind: "revoke", role, table: null, rights: rightsBits(rights) }));
  }

  /** Every role and what it may do, by role and then by table. */
  async list(): Promise<RoleRights[]> {
    return rows(await this.call({ kind: "list_roles" })).rows.map((row) => {
      const [role, table, names] = row.values;
      if (typeof role !== "string" || (table !== null && typeof table !== "string") || !Array.isArray(names)) throw unexpected("list roles");
      let rights = 0;
      for (const name of names) {
        const bit = RIGHT_NAMES.find(([, known]) => known === name);
        if (!bit) throw new DbError(ErrorCode.Connection, `the server listed a right this client does not know: ${JSON.stringify(name)}`);
        rights |= bit[0];
      }
      return { role, table, rights };
    });
  }
}

/** A table's name for `grant` and `revoke`, which name every table with the methods that say so. */
function tableName(table: string): string {
  if (typeof table !== "string") throw new TypeError("expected a table's name; every table is granted with grantEverywhere and revokeEverywhere");
  return table;
}

/** Server-wide operations. See `Client.admin`. */
export class Admin {
  constructor(private readonly pool: Pool) {}

  private call(admin: ast.AdminRequest, conn?: Conn): Promise<ast.Response> {
    const request: ast.Request = { kind: "admin", admin };
    return conn ? conn.call(request) : this.pool.with((conn) => conn.call(request));
  }

  async createDatabase(name: string, password: string): Promise<void> {
    ok(await this.call({ kind: "create_database", name, password, ifNotExists: false }));
  }

  async createDatabaseIfNotExists(name: string, password: string): Promise<void> {
    ok(await this.call({ kind: "create_database", name, password, ifNotExists: true }));
  }

  /** Removes a database and its files. */
  async dropDatabase(name: string): Promise<void> {
    ok(await this.call({ kind: "drop_database", name, ifExists: false }));
  }

  async dropDatabaseIfExists(name: string): Promise<void> {
    ok(await this.call({ kind: "drop_database", name, ifExists: true }));
  }

  async setPassword(name: string, password: string): Promise<void> {
    ok(await this.call({ kind: "set_password", name, password }));
  }

  async listDatabases(): Promise<string[]> {
    const response = await this.call({ kind: "list_databases" });
    if (response.kind !== "names") throw unexpected("list databases");
    return response.names;
  }

  /** Moves everything the log holds into the data file. */
  async checkpoint(): Promise<void> {
    ok(await this.call({ kind: "checkpoint" }));
  }

  /**
   * Verifies the files of the connection's database, or of every
   * database on an administering connection. Returns a report; throws if
   * anything is wrong.
   */
  async check(): Promise<string> {
    return text(await this.call({ kind: "check" }), "check");
  }

  async stats(): Promise<string> {
    return text(await this.call({ kind: "stats" }), "stats");
  }

  /**
   * Writes a base of the named databases, or of all of them when none is
   * named, to the server's archive: the data file as of a checkpoint,
   * which the archived log after it brings to any later moment. The
   * server writes one by itself where the archive has none; a newer one
   * makes a restore shorter, and lets what is older be removed from the
   * archive. Returns a line for each base.
   */
  async base(databases: Iterable<string> = []): Promise<string> {
    return text(await this.call({ kind: "base", databases: names(databases) }), "base");
  }

  /**
   * Reads the server's archive and reports what it holds of the
   * histories `history` names: a database's name, one history's name, or
   * `""` for all of them. An error if one is not whole: a base or a log
   * file is damaged or missing. With `commits`, the report has a line
   * for every commit: its position in the log, as `Moment.position`
   * takes it, and its time.
   */
  async archive(history = "", commits = false): Promise<string> {
    return text(await this.call({ kind: "archive", history, commits: Boolean(commits) }), "archive");
  }

  /**
   * Makes the database `target` what `from` held at the moment `to`,
   * from the server's archive. `from` is a database's name, or the name
   * of one history in the archive. `target` must not exist unless
   * `replace` is given; replaced, it keeps its password, and new, it
   * takes `password`. The server is as it was if this fails.
   */
  async recover(from: string, to: ast.MomentSpec, target: string, replace = false, password = ""): Promise<string> {
    if (to === null || typeof to !== "object" || !["end", "time", "position"].includes(to.kind)) throw new TypeError("expected a Moment: Moment.End, Moment.time(at) or Moment.position(generation, offset)");
    return text(await this.call({ kind: "recover", from, to, target, replace: Boolean(replace), password }), "recover");
  }

  /**
   * Holds the named database for a move to another server: once this
   * resolves it takes no write, and a dump taken from then on holds
   * every commit it ever acknowledged. Reads go on. The hold lasts until
   * the guard is released or drops the database, or is lost with its
   * connection or with the server; the database then takes writes
   * again. See `moveDatabase`. Only a server built with `cluster` holds.
   */
  async hold(name: string): Promise<Held> {
    const lease = await this.pool.acquire();
    // Closed when the guard goes, never used again by another.
    lease.held = true;
    try {
      ok(await this.call({ kind: "hold", name }, lease.conn));
    } catch (e) {
      lease.release();
      throw e;
    }
    return new Held(lease, name);
  }

  /**
   * Asks a server of a cluster to have the named database, restoring it
   * from the cluster's archive if no server has it. With `force`, also
   * when another server has it: for a server that is gone for good, at
   * the price of what it committed since its last log file reached the
   * archive.
   */
  async attach(name: string, force = false): Promise<void> {
    ok(await this.call({ kind: "attach", name, force: Boolean(force) }));
  }

  /**
   * Asks a server of a cluster to let the named database go: all of it
   * is then in the cluster's archive, and the next connection to it has
   * it restored on whichever server is given it.
   */
  async detach(name: string): Promise<void> {
    ok(await this.call({ kind: "detach", name }));
  }

  /**
   * Asks a server of a cluster to make a sharded database: one database
   * to whoever connects to it by its name, split into `shards` shards, a
   * power of two from 1 to 1024, which the cluster spreads over its
   * servers. Its tables are made with `Client.createShardedTable` and
   * `Client.createReferenceTable`.
   */
  async createShardedDatabase(name: string, password: string, shards: number): Promise<void> {
    ok(await this.call({ kind: "create_sharded", name, password, shards, ifNotExists: false }));
  }

  /** The same, unless a database of that name exists, which is left as it is. */
  async createShardedDatabaseIfNotExists(name: string, password: string, shards: number): Promise<void> {
    ok(await this.call({ kind: "create_sharded", name, password, shards, ifNotExists: true }));
  }

  /**
   * Asks a server of a cluster to make database `name` sharded where it
   * is, of at least `shards` shards, with nothing copied and writes
   * refused only for moments (`docs/SCALING.md`, section 7). A database
   * that is not sharded names each of its tables in `tables` with the
   * columns it is split by, the first of its primary key, or none for a
   * reference table: `[["accounts", ["id"]], ["items", []]]`, or a `Map`
   * of the same. A table that may not be what that makes it is refused
   * by name, and nothing is changed. Of a sharded database, `tables` is
   * empty, and shards are split until there are `shards`.
   */
  async shardDatabase(name: string, shards: number, tables: Iterable<readonly [string, Iterable<string>]> = []): Promise<void> {
    ok(await this.call({ kind: "shard", name, shards, tables: keys(tables) }));
  }

  /**
   * Hands a dump of the named databases, or of all of them when none is
   * named, to `write`, piece by piece. The dump is each database as of
   * one moment, taken without stopping writers. Returns the bytes written.
   */
  dump(write: (chunk: Uint8Array) => void | Promise<void>, databases: Iterable<string> = []): Promise<number> {
    const named = names(databases);
    return this.pool.with(async (conn) => {
      await conn.send({ kind: "admin", admin: { kind: "dump", databases: named } });
      let written = 0;
      for (;;) {
        const response = await conn.receive();
        if (response.kind === "chunk") {
          await write(response.bytes);
          written += response.bytes.length;
        } else if (response.kind === "ok") {
          conn.settle();
          return written;
        } else if (response.kind === "error") {
          conn.settle();
          throw response.error;
        } else {
          throw unexpected("dump");
        }
      }
    });
  }

  /**
   * Loads a dump from `source`: its bytes, or pieces of it as they come
   * (a file's read stream is such a source). Each database in it is
   * created; one that already exists is an error unless `replace`, which
   * swaps it for the dump's. Nothing is changed unless the whole dump is
   * read and verified.
   */
  async restore(source: Uint8Array | Iterable<Uint8Array> | AsyncIterable<Uint8Array>, replace = false): Promise<void> {
    const pieces = source instanceof Uint8Array ? [source] : source;
    const lease = await this.pool.acquire();
    try {
      // Until the restore ends, the connection holds a half-loaded dump.
      lease.held = true;
      ok(await this.call({ kind: "restore_begin", replace }, lease.conn));
      for await (const piece of pieces) {
        for (let at = 0; at < piece.length; at += 1 << 20) {
          ok(await this.call({ kind: "restore_chunk", bytes: piece.subarray(at, at + (1 << 20)) }, lease.conn));
        }
      }
      try {
        ok(await this.call({ kind: "restore_end" }, lease.conn));
      } finally {
        lease.held = false;
      }
    } finally {
      lease.release();
    }
  }
}

function text(response: ast.Response, what: string): string {
  if (response.kind !== "text") throw unexpected(what);
  return response.text;
}

/** The databases a request names. One name alone is written [name]: a string would be taken letter by letter. */
function names(databases: Iterable<string>): string[] {
  if (typeof databases === "string" || databases === null || typeof (databases as Iterable<string>)?.[Symbol.iterator] !== "function") {
    throw new TypeError("expected a list of database names; one is written [name]");
  }
  return Array.from(databases, (name) => {
    if (typeof name !== "string") throw new TypeError("a database's name is a string");
    return name;
  });
}

/** The tables `Admin.shardDatabase` names, each with its columns. A string, of tables or of columns, would be taken letter by letter. */
function keys(tables: Iterable<readonly [string, Iterable<string>]>): [string, string[]][] {
  if (typeof tables === "string" || tables === null || typeof (tables as Iterable<unknown>)?.[Symbol.iterator] !== "function") {
    throw new TypeError("expected a list of tables, each [name, columns]");
  }
  return Array.from(tables, ([table, columns]) => {
    if (typeof table !== "string") throw new TypeError("a table's name is a string");
    if (typeof columns === "string" || columns === null || typeof (columns as Iterable<unknown>)?.[Symbol.iterator] !== "function") {
      throw new TypeError(`expected a list of column names for table ${JSON.stringify(table)}`);
    }
    return [
      table,
      Array.from(columns, (column) => {
        if (typeof column !== "string") throw new TypeError("a column's name is a string");
        return column;
      }),
    ];
  });
}

/**
 * A database held for a move: see `Admin.hold`. Release it, or drop the
 * database through it: until one or the other, the database takes no
 * write and the connection that holds it stays open.
 */
export class Held {
  private lease: Lease | null;

  constructor(
    lease: Lease,
    readonly name: string,
  ) {
    this.lease = lease;
  }

  /**
   * Drops the held database, on the connection that holds it. If the
   * hold was lost meanwhile (the server restarted, the connection
   * broke), so was the connection, and nothing is dropped: a database
   * that took writes since it was copied is never removed by this.
   */
  async dropDatabase(): Promise<void> {
    const lease = this.lease;
    if (!lease) throw new DbError(ErrorCode.InvalidRequest, `database ${JSON.stringify(this.name)} is no longer held`);
    this.lease = null;
    try {
      ok(await lease.conn.call({ kind: "admin", admin: { kind: "drop_database", name: this.name, ifExists: false } }));
    } finally {
      // Still marked held: the connection is closed, not pooled.
      lease.release();
    }
  }

  /** Lets go of the database, which takes writes again: its connection is closed. */
  release(): void {
    const lease = this.lease;
    this.lease = null;
    lease?.release();
  }
}

/** A stream of bytes from a dump to a restore that holds at most `room` of them: a dump runs no further ahead of the restore than that. */
class Pipe implements AsyncIterable<Uint8Array> {
  private readonly pieces: Uint8Array[] = [];
  private held = 0;
  private ended = false;
  private stopped = false;
  private wake: (() => void) | null = null;

  constructor(private readonly room: number) {}

  private notify(): void {
    const wake = this.wake;
    this.wake = null;
    wake?.();
  }

  private wait(): Promise<void> {
    return new Promise((resolve) => (this.wake = resolve));
  }

  /** Takes a piece, once there is room for it. Throws once the reader has stopped, so that the writer stops too instead of waiting for it. */
  async write(piece: Uint8Array): Promise<void> {
    while (!this.stopped && this.held >= this.room) await this.wait();
    if (this.stopped) throw new DbError(ErrorCode.Io, "the restore stopped reading the dump");
    this.pieces.push(piece);
    this.held += piece.length;
    this.notify();
  }

  /** The end of the stream, which the reader waits for. */
  end(): void {
    this.ended = true;
    this.notify();
  }

  /** The reader is done: a writer waiting for room, or writing later, is refused. */
  stop(): void {
    this.stopped = true;
    this.notify();
  }

  async *[Symbol.asyncIterator](): AsyncIterator<Uint8Array> {
    for (;;) {
      const piece = this.pieces.shift();
      if (piece) {
        this.held -= piece.length;
        this.notify();
        yield piece;
      } else if (this.ended) {
        return;
      } else {
        await this.wait();
      }
    }
  }
}

/**
 * Moves a database from one server to another, with everything it holds:
 * tables, rows, counters, roles and its password. `source` and
 * `destination` are clients with each server's administrator's password.
 * Returns the bytes copied. Both servers must be built with `cluster`.
 *
 * The database takes no write from the moment the move begins: a write
 * is answered `Unavailable`, and reads go on. It is then copied as it
 * stands, and dropped from the source only once the destination holds
 * all of it. So every commit acknowledged before the move is at the
 * destination after it, and none was acknowledged during it. A move that
 * fails, or is cut off, before the destination has been sent the end of
 * the restore leaves the database on the source, taking writes again, and
 * nothing at the destination.
 *
 * The outcomes that are not one of those two come after that. The
 * connection to the source lost while it is asked to drop the database:
 * whether it did is then not known here. The connection to the
 * destination lost once it has been sent the end of the restore: whether
 * the destination put the database in place is not known here. Either
 * error says so and what to look at, and nothing is removed. And a move
 * cut off once the destination has been sent that end (the caller gone,
 * its process or the source killed) may leave the database on both; the
 * source's then takes writes again and is the one to keep.
 */
export async function moveDatabase(source: Client, destination: Client, name: string): Promise<number> {
  if ((await destination.admin.listDatabases()).includes(name)) {
    throw new DbError(ErrorCode.AlreadyExists, `the destination already has a database ${JSON.stringify(name)}: nothing was moved`);
  }
  const held = await source.admin.hold(name);
  let bytes: number;
  try {
    const pipe = new Pipe(1 << 20);
    const dump = source.admin.dump((piece) => pipe.write(piece), [name]).finally(() => pipe.end());
    // When the restore ends early, the dump stops at its next write
    // instead of waiting for a reader.
    const restore = destination.admin.restore(pipe).finally(() => pipe.stop());
    const [dumped, restored] = await Promise.allSettled([dump, restore]);
    // A restore that failed stopped the dump too: its reason is the one.
    if (restored.status === "rejected" && restored.reason instanceof DbError && restored.reason.code === ErrorCode.Connection) {
      // Lost on the way, the restore's end may have reached the
      // destination, which then put the database in place.
      throw new DbError(
        ErrorCode.Connection,
        `database ${JSON.stringify(name)} was not moved: the connection to the destination was lost (${restored.reason.message}); it takes writes again here; ` +
          `if the destination now has ${JSON.stringify(name)} (\`database list\` there), drop it there`,
      );
    }
    if (restored.status === "rejected") throw notMoved(restored.reason, `database ${JSON.stringify(name)} was not moved: the destination did not take it`);
    if (dumped.status === "rejected") {
      // The restore ended on a stream that did: it loaded nothing, or it
      // would have failed. Nothing is left to chance.
      await destination.admin.dropDatabaseIfExists(name).catch(() => undefined);
      throw notMoved(dumped.reason, `database ${JSON.stringify(name)} was not moved: the source did not give it whole`);
    }
    bytes = dumped.value;
  } catch (e) {
    held.release();
    throw e;
  }
  try {
    await held.dropDatabase();
    return bytes;
  } catch (e) {
    if (!(e instanceof DbError)) throw e;
    if (e.code === ErrorCode.Connection) {
      throw new DbError(
        ErrorCode.Connection,
        `database ${JSON.stringify(name)} was copied to the destination, and the connection to the source was lost as it was asked to drop it: ${e.message}. ` +
          `Look at the source (\`database list\`). If it no longer has ${JSON.stringify(name)}, the move is done. If it has, it takes writes again and is the one to keep: drop the copy at the destination`,
      );
    }
    // The source refused, and keeps the database: the copy goes.
    let copy = "the copy at the destination was removed";
    try {
      await destination.admin.dropDatabase(name);
    } catch (cleaning) {
      copy = `the copy at the destination could not be removed (${cleaning instanceof Error ? cleaning.message : String(cleaning)}): drop it there`;
    }
    throw new DbError(e.code, `database ${JSON.stringify(name)} was not moved: the source would not drop it (${e.message}); it takes writes again, and ${copy}`);
  }
}

function notMoved(reason: unknown, what: string): unknown {
  return reason instanceof DbError ? new DbError(reason.code, `${what}: ${reason.message}`) : reason;
}
