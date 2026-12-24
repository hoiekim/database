// Where the server is, one connection to it, and the pool that shares a few.

// The socket, from `socket.ts` under Node and `socket-browser.ts` in a
// browser (package.json's `imports`): nothing else of the client is Node's.
import { dial, tlsContext } from "#socket";

import type * as ast from "./ast.js";
import { MAX_FRAME, PROTOCOL_VERSION, ProtocolError, decodeResponse, encodeRequest } from "./codec.js";
import { DbError, ErrorCode } from "./errors.js";

export const DEFAULT_PORT = 5454;

declare const secured: unique symbol;

/**
 * What `tlsContext` makes of a client's TLS settings, for each of its
 * connections. Opaque here: under Node it is a `tls.SecureContext`, and
 * declaring it as one would put `node:tls` into the types a browser
 * project reads.
 */
export interface SecureContext {
  readonly [secured]: true;
}

/** A pooled connection that sat idle this long is pinged before it is trusted with a request. */
const IDLE_CHECK_MS = 20_000;

/** The longest a timer waits: Node fires one set for longer at once. */
const LONGEST_TIMER_MS = 0x7fff_ffff;

/**
 * Bytes received and not yet read above which the socket stops reading,
 * so that a server sending faster than the caller takes (a dump handed to
 * a slow `write`) waits instead of filling this process's memory. A read
 * that needs a larger frame lets it read on.
 */
const HIGH_WATER = 1 << 20;

function lost(what: unknown): DbError {
  return new DbError(ErrorCode.Connection, `connection to the database lost: ${what instanceof Error ? what.message : String(what)}`);
}

/**
 * How a client that connects over TLS knows the server. A client that
 * asks for TLS always verifies whom it reached: there is no setting that
 * encrypts without verifying, and none that falls back to an open
 * connection, since either would let whoever sits between the two hosts
 * read the password.
 */
export interface Tls {
  /**
   * A file of PEM certificates: the authorities whose word is taken for
   * the server's certificate, and no other. Without it (and without
   * `cert`), the authorities Node trusts.
   */
  ca?: string;
  /**
   * A file of PEM certificates, the first of which the server must
   * present exactly. Nobody else's word is taken, and the certificate's
   * name and dates are not looked at: holding the file is knowing the
   * server. Not with `ca`.
   */
  cert?: string;
  /**
   * The name the certificate must be for. Without it, the host the
   * client connects to; set when that is not a name the certificate
   * carries (an address, or a name that only resolves inside a container
   * network). With `cert`, only the name the client asks the server for.
   */
  name?: string;
}

/** Where the server is and how to talk to it. Times are in seconds. */
export interface Config {
  host: string;
  port: number;
  /**
   * A Unix domain socket the server listens on (its `DATABASE_SOCKET`).
   * When set, connections go through it and `host` and `port` are not
   * used: for a client on the server's own host, where it saves each
   * request the trip through the network stack. A Unix domain socket is
   * never encrypted, so a configuration with both this and `tls` is
   * refused. Without it, or with `null`, connections go to the host and
   * port.
   */
  socket?: string | null;
  /**
   * Whether connections are encrypted, and how the server is then known
   * to be the server. Without it everything is sent in the clear, the
   * password included, which is right only on a network nobody else can
   * listen on. A server may refuse such a connection (its `DATABASE_TLS`).
   */
  tls?: Tls;
  /** Empty for a connection that only administers the server. */
  database: string;
  /**
   * The role of the database to connect as, if any: `password` is then
   * the role's, and the client may do what the role was granted and
   * nothing else. Without it, or with `null`, the client connects with
   * the database's own password, which may do anything in it.
   */
  role?: string | null;
  password: string;
  /** Connections kept at most. A transaction or a held lock occupies one until it ends. */
  poolSize: number;
  connectTimeout: number;
  /** How long the server may spend on one statement. Zero for no limit beyond the server's own. */
  statementTimeout: number;
  /** How long a write waits for the database's write lock before it fails with `LockTimeout`. */
  lockWait: number;
  /**
   * How many times `Client.transaction` runs its work beside other
   * writers before it runs it as the database's only writer: 2 unless
   * set. With 1 a transaction goes straight to the write lock after its
   * first conflict, which is right where conflicts are the rule (many
   * transactions changing the same row): a second run beside the others
   * would only conflict again. With 0 every transaction takes the lock
   * from the start.
   */
  optimisticRuns: number;
  /** Sent to the server in the greeting. */
  name: string;
}

export function config(host: string, port = DEFAULT_PORT, database = "", password = ""): Config {
  return { host, port, database, password, poolSize: 8, connectTimeout: 10, statementTimeout: 60, lockWait: 30, optimisticRuns: 2, name: "" };
}

/** Where connections go, for messages: the socket's path, or the host and port. */
export function address(config: Config): string {
  return config.socket != null ? config.socket : `${config.host}:${config.port}`;
}

/**
 * Refuses a configuration that cannot be connected with as it says,
 * before anything is connected to: a Unix domain socket under TLS, and a
 * certificate to trust beside authorities to trust.
 */
function check(config: Config): void {
  if (config.tls && config.socket != null) throw new DbError(ErrorCode.InvalidRequest, "a Unix domain socket is not encrypted: configure a socket or TLS, not both");
  if (config.tls?.ca !== undefined && config.tls.cert !== undefined) throw new DbError(ErrorCode.InvalidRequest, "TLS takes one of ca and cert, not both");
}

/** What stands between a database's name and a role's in the greeting: `shop/reader`. */
const ROLE_SEPARATOR = "/";

/** What the server's name in its answer to the greeting ends in, on a connection to a sharded database. */
const SHARDED = " (sharded)";

/** What the greeting names: the database, and the role after it if the connection is a role's. */
function greetingDatabase(config: Config): string {
  return config.role == null ? config.database : `${config.database}${ROLE_SEPARATOR}${config.role}`;
}

function bad(why: string): DbError {
  return new DbError(ErrorCode.InvalidRequest, `invalid database URL: ${why}`);
}

function decode(text: string): string {
  if (/%(?![0-9a-fA-F]{2})/.test(text)) throw bad("a bad % escape");
  try {
    return decodeURIComponent(text);
  } catch {
    throw bad("not UTF-8");
  }
}

/**
 * Reads `database://<database>:<password>@<host>[:<port>][/<database>]`
 * with optional `?pool=8&connect_timeout=10&statement_timeout=60&lock_wait=30&name=app`
 * (times in seconds), `&socket=/run/database/database.sock` to connect
 * through the server's Unix domain socket instead of the host and port,
 * `&optimistic_runs=1` (see `Config.optimisticRuns`), and `&role=reader`
 * to connect as a role of the database, with the role's password in the
 * password's place. `&tls=on` encrypts the connection and verifies the
 * server against the authorities Node trusts; `&tls_ca=<file>` against
 * the authorities in that file instead; `&tls_cert=<file>` by its being
 * exactly that certificate; `&tls_name=<name>` names what the
 * certificate must be for, where that is not the host. Each of the last
 * three turns TLS on by itself, and `&tls=off` is the default: see
 * `Config.tls`. The database may be named before the password or as the
 * path; an administrator's URL names none (`database://<password>@<host>`),
 * and so can name no role. Percent-encoding is decoded in the database,
 * the password and the settings.
 */
export function configFromUrl(url: string): Config {
  const prefix = "database://";
  if (!url.startsWith(prefix)) throw bad("it must start with database://");
  const whole = url.slice(prefix.length);
  const mark = whole.indexOf("?");
  const rest = mark < 0 ? whole : whole.slice(0, mark);
  const query = mark < 0 ? "" : whole.slice(mark + 1);
  const at = rest.lastIndexOf("@");
  if (at < 0) throw bad("no password before the host");
  const userinfo = rest.slice(0, at);
  const address = rest.slice(at + 1);
  const colon = userinfo.indexOf(":");
  const user = colon < 0 ? "" : userinfo.slice(0, colon);
  const password = colon < 0 ? userinfo : userinfo.slice(colon + 1);
  const slash = address.indexOf("/");
  const hostport = slash < 0 ? address : address.slice(0, slash);
  const path = slash < 0 ? "" : address.slice(slash + 1);
  const portAt = hostport.lastIndexOf(":");
  let host = hostport;
  let port = DEFAULT_PORT;
  if (portAt >= 0) {
    host = hostport.slice(0, portAt);
    const text = hostport.slice(portAt + 1);
    if (!/^\d{1,5}$/.test(text) || Number(text) > 65535) throw bad("the port is not a number");
    port = Number(text);
  }
  if (host === "") throw bad("no host");
  const out = config(host, port, decode(path === "" ? user : path), decode(password));
  let on: boolean | null = null;
  const how: Tls = {};
  for (const pair of query.split("&")) {
    if (pair === "") continue;
    const eq = pair.indexOf("=");
    if (eq < 0) throw bad("a setting without a value");
    const key = pair.slice(0, eq);
    const value = decode(pair.slice(eq + 1));
    const seconds = (): number => {
      const s = /^[+]?(\d+\.?\d*|\.\d+)([eE][+-]?\d+)?$/.test(value.trim()) ? Number(value) : NaN;
      if (!(s >= 0 && s < 2 ** 64)) throw bad("a time that is not a number of seconds");
      return s;
    };
    switch (key) {
      case "pool":
        if (!/^\d+$/.test(value) || Number(value) === 0) throw bad("pool must be a positive number");
        out.poolSize = Number(value);
        break;
      case "connect_timeout":
        out.connectTimeout = seconds();
        break;
      case "statement_timeout":
        out.statementTimeout = seconds();
        break;
      case "lock_wait":
        out.lockWait = seconds();
        break;
      case "optimistic_runs":
        // As Rust reads a count: digits, after an optional `+`, below 2^64.
        if (!/^\+?\d+$/.test(value) || BigInt(value) > (1n << 64n) - 1n) throw bad("optimistic_runs must be a number");
        // More runs than a number holds exactly are as many as ever run.
        out.optimisticRuns = Math.min(Number(value), Number.MAX_SAFE_INTEGER);
        break;
      case "socket":
        if (value === "") throw bad("socket must be a path");
        out.socket = value;
        break;
      case "name":
        out.name = value;
        break;
      case "tls":
        if (value !== "on" && value !== "off") throw bad("tls must be on or off");
        on = value === "on";
        break;
      case "tls_ca":
      case "tls_cert":
        if (value === "" || how.ca !== undefined || how.cert !== undefined) throw bad("one of tls_ca and tls_cert, which must be a path");
        if (key === "tls_ca") how.ca = value;
        else how.cert = value;
        break;
      case "tls_name":
        if (value === "") throw bad("tls_name must be a name");
        how.name = value;
        break;
      case "role":
        if (value === "" || out.database === "") throw bad("role must be the name of a role, of a database the URL names");
        out.role = value;
        break;
      default:
        throw bad("an unknown setting");
    }
  }
  // A setting that says how to verify the server is not one to drop
  // quietly: with `tls=off` beside it, the URL contradicts itself.
  const verifies = how.ca !== undefined || how.cert !== undefined || how.name !== undefined;
  if (on === false && verifies) throw bad("tls=off beside a setting that only TLS uses");
  if (on === true || verifies) out.tls = how;
  if (out.tls && out.socket != null) throw bad("a Unix domain socket is not encrypted: give socket or TLS, not both");
  return out;
}

/**
 * A connection to the database that is not a socket to a server: the
 * database held in this process, as the package `@hoie/database` gives it. A
 * request goes in as the bytes a client writes to a socket, its frame
 * after the frame's length, and the answer comes back as the bytes a
 * server writes back: one frame or several, each after its length.
 */
export interface Transport {
  call(frame: Uint8Array): Promise<Uint8Array>;
  /**
   * Begins a serial transaction (`Client.serial`), waiting up to
   * `lockWaitMs` for the write lock: answered as a request that began it
   * would be, with the frame of `ok` or of the error. A transport without
   * it has no such transactions, and `serial` is `exclusive` there.
   */
  beginSerial?(lockWaitMs: number): Promise<Uint8Array>;
  /**
   * Ends the connection: its transaction is rolled back and its named
   * locks are let go of, as a server does when a socket closes.
   */
  close(): void;
}

/** Opens a `Transport` for each connection a client makes, in place of a socket to a server. */
export type Connector = () => Transport | Promise<Transport>;

/**
 * What a connection writes to and reads from: what it uses of a socket of
 * Node (`net.Socket`, `tls.TLSSocket`), which `Answered` is too.
 */
export interface Stream {
  write(bytes: Uint8Array, done: (error?: Error | null) => void): unknown;
  on(event: "data", listener: (chunk: Uint8Array) => void): unknown;
  on(event: "error", listener: (error: Error) => void): unknown;
  on(event: "close", listener: () => void): unknown;
  pause(): unknown;
  resume(): unknown;
  isPaused(): boolean;
  destroy(): unknown;
  /** A socket's: whether it keeps the process from ending. */
  ref?(): unknown;
  unref?(): unknown;
}

/**
 * A `Transport` as the stream a connection writes and reads: each frame
 * written is answered before the next is taken, and its answer is read
 * as a socket's data is, held back while the stream is paused.
 */
class Answered implements Stream {
  private readonly listeners: { data: ((chunk: Uint8Array) => void)[]; error: ((error: Error) => void)[]; close: (() => void)[] } = { data: [], error: [], close: [] };
  /** Answers not yet read: the stream was paused when they came. */
  private readonly held: Uint8Array[] = [];
  private paused = false;
  private destroyed = false;
  /** The write under way: the next waits for it. */
  private writing: Promise<void> = Promise.resolve();

  constructor(private readonly transport: Transport) {}

  on(event: "data", listener: (chunk: Uint8Array) => void): this;
  on(event: "error", listener: (error: Error) => void): this;
  on(event: "close", listener: () => void): this;
  on(event: "data" | "error" | "close", listener: (arg: never) => void): this {
    (this.listeners[event] as ((arg: never) => void)[]).push(listener);
    return this;
  }

  write(bytes: Uint8Array, done: (error?: Error | null) => void): boolean {
    return this.ask(() => this.transport.call(bytes), done);
  }

  /** Whether the transport begins serial transactions: see `Transport.beginSerial`. */
  get serial(): boolean {
    return this.transport.beginSerial !== undefined;
  }

  /** Begins a serial transaction, its answer read as a written request's is. */
  beginSerial(lockWaitMs: number, done: (error?: Error | null) => void): boolean {
    return this.ask(() => this.transport.beginSerial!(lockWaitMs), done);
  }

  private ask(answering: () => Promise<Uint8Array>, done: (error?: Error | null) => void): boolean {
    this.writing = this.writing.then(async () => {
      if (this.destroyed) return done(new Error("the connection was closed"));
      let answer: Uint8Array;
      try {
        answer = await answering();
      } catch (e) {
        const error = e instanceof Error ? e : new Error(String(e));
        done(error);
        for (const listener of this.listeners.error) listener(error);
        this.destroy();
        return;
      }
      done();
      if (this.destroyed) return;
      this.held.push(answer);
      this.flow();
    });
    return true;
  }

  private flow(): void {
    while (!this.paused && !this.destroyed && this.held.length > 0) {
      const chunk = this.held.shift()!;
      for (const listener of this.listeners.data) listener(chunk);
    }
  }

  pause(): this {
    this.paused = true;
    return this;
  }

  resume(): this {
    this.paused = false;
    this.flow();
    return this;
  }

  isPaused(): boolean {
    return this.paused;
  }

  destroy(): this {
    if (this.destroyed) return this;
    this.destroyed = true;
    this.held.length = 0;
    this.transport.close();
    for (const listener of this.listeners.close) listener();
    return this;
  }
}

/** One connection: a socket, or a `Transport`, that carries one request at a time. */
export class Conn {
  /**
   * Set while the stream cannot be trusted to be between two requests:
   * after an I/O error, a timeout, or a caller that went away before the
   * answer was read.
   */
  broken = false;
  /**
   * Set when the server answered `Unavailable`: the database this
   * connection was opened on was dropped, replaced or moved to another
   * server, or takes no requests for now. The connection is not kept for
   * another request: the next one opens its own, which finds the
   * database where it now is.
   */
  gone = false;
  /** Whether the server's answer to the greeting said the database is a sharded one. */
  sharded = false;
  lastUsed = Date.now();

  /**
   * The prepared statements the server keeps for this connection, by
   * number: named again, one is sent without the statement itself.
   */
  private readonly kept = new Set<bigint>();
  /**
   * Whether the last call ended without its request having left: it was
   * refused here, before a byte of it was written.
   */
  private unsent = false;

  private readonly chunks: Uint8Array[] = [];
  private buffered = 0;
  private failure: DbError | null = null;
  private waiting: (() => void) | null = null;
  /** How many bytes the read under way waits to have. */
  private wanted = 0;
  private readonly statementTimeoutMs: number;
  /** The server enforces the statement's deadline; this outer limit only catches a server gone silent. */
  private readonly patienceMs: number;

  private constructor(
    private readonly socket: Stream,
    config: Config,
    /**
     * Whether the other side keeps prepared statements. A database in
     * this process, over a `Transport`, keeps none: each request brings
     * its statement, which is the client's own and costs nothing to send.
     */
    private readonly keeps: boolean,
  ) {
    this.statementTimeoutMs = Math.trunc(config.statementTimeout * 1000);
    this.patienceMs = config.statementTimeout === 0 ? 86_400_000 : (config.statementTimeout + config.lockWait + 10) * 1000;
    socket.on("data", (chunk) => {
      this.chunks.push(chunk);
      this.buffered += chunk.length;
      if (this.buffered >= Math.max(HIGH_WATER, this.wanted)) socket.pause();
      this.wake();
    });
    socket.on("error", (e) => this.fail(lost(e)));
    socket.on("close", () => this.fail(lost("the server closed the connection")));
  }

  /** `context` is what `tlsContext` made of `config.tls`, for a caller that opens more than one connection. */
  static async open(config: Config, context?: SecureContext): Promise<Conn> {
    return Conn.greet(await dial(config, context), config, true);
  }

  /** A connection over `transport` in place of a socket. The address in `config` is not used. */
  static over(transport: Transport, config: Config): Promise<Conn> {
    return Conn.greet(new Answered(transport), config, false);
  }

  private static async greet(socket: Stream, config: Config, keeps: boolean): Promise<Conn> {
    const conn = new Conn(socket, config, keeps);
    try {
      const hello: ast.Request = { kind: "hello", version: PROTOCOL_VERSION, database: greetingDatabase(config), password: config.password, client: config.name };
      const [answer] = await conn.exchange(hello, 1, Date.now() + config.connectTimeout * 1000);
      if (answer?.kind !== "hello") throw lost("unexpected answer to the greeting");
      conn.sharded = answer.server.endsWith(SHARDED);
      return conn;
    } catch (e) {
      conn.close();
      throw e;
    }
  }

  close(): void {
    this.broken = true;
    this.socket.destroy();
  }

  /** Whether the connection, while it waits in the pool, keeps the process from ending. */
  keepsProcessAlive(keeps: boolean): void {
    // A transport between requests holds nothing that could.
    if (keeps) this.socket.ref?.();
    else this.socket.unref?.();
  }

  private wake(): void {
    const waiting = this.waiting;
    this.waiting = null;
    waiting?.();
  }

  private fail(error: DbError): void {
    this.failure ??= error;
    this.broken = true;
    this.wake();
  }

  private async read(n: number, deadline: number): Promise<Uint8Array> {
    while (this.buffered < n) {
      if (this.failure) throw this.failure;
      const left = deadline - Date.now();
      if (left <= 0) throw lost("no answer in time");
      this.wanted = n;
      if (this.socket.isPaused()) this.socket.resume();
      await new Promise<void>((resolve) => {
        // A longer wait is taken in pieces.
        const timer = setTimeout(resolve, Math.min(left, LONGEST_TIMER_MS));
        this.waiting = () => {
          clearTimeout(timer);
          resolve();
        };
      });
      this.waiting = null;
    }
    const out = new Uint8Array(n);
    let filled = 0;
    while (filled < n) {
      const head = this.chunks[0]!;
      const take = Math.min(head.length, n - filled);
      out.set(head.subarray(0, take), filled);
      filled += take;
      if (take === head.length) this.chunks.shift();
      else this.chunks[0] = head.subarray(take);
    }
    this.buffered -= n;
    this.wanted = 0;
    if (this.buffered < HIGH_WATER && this.socket.isPaused()) this.socket.resume();
    return out;
  }

  async send(request: ast.Request): Promise<void> {
    this.unsent = true;
    const payload = encodeRequest(request, this.statementTimeoutMs);
    if (payload.length > MAX_FRAME) throw new DbError(ErrorCode.InvalidRequest, `a request of ${payload.length} bytes is larger than the ${MAX_FRAME} allowed`);
    // An earlier call that was abandoned midway left its answer unread:
    // the next answer read would be that one.
    if (this.broken) throw this.failure ?? lost("an earlier request on this connection was abandoned before its answer was read");
    this.broken = true;
    this.unsent = false;
    const frame = new Uint8Array(4 + payload.length);
    new DataView(frame.buffer).setUint32(0, payload.length, true);
    frame.set(payload, 4);
    await new Promise<void>((resolve, reject) => {
      this.socket.write(frame, (e) => (e ? reject(lost(e)) : resolve()));
    });
  }

  /**
   * Begins a serial transaction (`Client.serial`) if the connection is
   * one that can: to a database held in this process, over a `Transport`
   * with `beginSerial`. Resolves with whether it did; an error that
   * refused it is thrown, and leaves the connection usable.
   */
  async beginSerial(lockWaitMs: number): Promise<boolean> {
    const socket = this.socket;
    if (!(socket instanceof Answered) || !socket.serial) return false;
    if (this.broken) throw this.failure ?? lost("an earlier request on this connection was abandoned before its answer was read");
    this.broken = true;
    await new Promise<void>((resolve, reject) => {
      socket.beginSerial(lockWaitMs, (e) => (e ? reject(lost(e)) : resolve()));
    });
    const response = await this.receive();
    this.settle();
    if (response.kind === "error") {
      if (response.error.code === ErrorCode.Unavailable) this.gone = true;
      throw response.error;
    }
    if (response.kind !== "ok") throw lost("unexpected answer to the beginning of a serial transaction");
    return true;
  }

  /**
   * Reads one frame. The connection stays marked broken until the caller
   * has read the last frame of the answer and calls `settle`.
   */
  async receive(deadline: number = Date.now() + this.patienceMs): Promise<ast.Response> {
    const head = await this.read(4, deadline);
    const length = new DataView(head.buffer).getUint32(0, true);
    if (length > MAX_FRAME) throw lost("the server sent a frame larger than allowed");
    const frame = await this.read(length, deadline);
    try {
      return decodeResponse(frame);
    } catch (e) {
      throw e instanceof ProtocolError ? lost(e) : e;
    }
  }

  settle(): void {
    this.broken = false;
    this.lastUsed = Date.now();
  }

  /**
   * Whether the last call's request never left this side: refused here,
   * before a byte of it was written (too large, or a value it could not
   * be written with). The server knows nothing of it, and the connection
   * is as it was before.
   */
  get neverLeft(): boolean {
    return this.unsent;
  }

  /**
   * Reads one whole answer: a result that came in several frames is put
   * back together. An error the server answered is returned like any
   * other answer.
   */
  private async answer(deadline: number): Promise<ast.Response> {
    let merged: (ast.Response & { kind: "rows" }) | null = null;
    for (;;) {
      const response = await this.receive(deadline);
      if (response.kind === "rows") {
        // A result in several frames: the first frame's head, every frame's rows.
        if (merged) for (const row of response.rows) merged.rows.push(row);
        else merged = response;
        if (response.more) continue;
        return { ...merged, more: false };
      }
      return response;
    }
  }

  /** Sends a request and reads the answers of its `statements`, settling the connection after the last or after an error. */
  private async exchange(request: ast.Request, statements: number, deadline: number): Promise<ast.Response[]> {
    await this.send(request);
    const answers: ast.Response[] = [];
    while (answers.length < statements) {
      const answer = await this.answer(deadline);
      if (answer.kind === "error") {
        // A batch that failed is answered with its error and nothing else.
        this.settle();
        throw answer.error;
      }
      answers.push(answer);
    }
    this.settle();
    return answers;
  }

  /**
   * Sends a request whose answer is that of `statements` statements, and
   * reads them all. The prepared statements the server keeps for this
   * connection go by their numbers alone; if it no longer keeps one, the
   * request is sent again with them.
   */
  private async exchangeKept(request: ast.Request, statements: number): Promise<ast.Response[]> {
    const short = this.kept.size > 0 ? withoutKept(request, this.kept) : request;
    let sent = short;
    let result: ast.Response[];
    try {
      try {
        result = await this.exchange(short, statements, Date.now() + this.patienceMs);
      } catch (e) {
        let heldBack = false;
        forEachPrepared(short, (id, statement) => void (statement === null && this.kept.has(id) && (heldBack = true)));
        if (!(heldBack && e instanceof DbError && e.code === ErrorCode.NotPrepared)) throw e;
        // The server keeps fewer statements than this connection
        // thought: they are all sent again.
        sent = request;
        forEachPrepared(short, (id, statement) => void (statement === null && this.kept.delete(id)));
        result = await this.exchange(request, statements, Date.now() + this.patienceMs);
      }
    } catch (e) {
      if (e instanceof DbError && e.code === ErrorCode.Unavailable) this.gone = true;
      this.noteKept(sent, e);
      throw e;
    }
    this.noteKept(sent, null);
    return result;
  }

  /**
   * Remembers which statements the server now keeps: those sent with a
   * request that it took in. A request refused as it stood, before its
   * statements were looked at, proves nothing; nor does one that never
   * left.
   */
  private noteKept(sent: ast.Request, error: unknown): void {
    if (!this.keeps) return;
    if (error !== null) {
      if (!(error instanceof DbError) || this.unsent) return;
      const nothing: number[] = [ErrorCode.Connection, ErrorCode.InvalidRequest, ErrorCode.NotPrepared, ErrorCode.Unavailable];
      if (nothing.includes(error.code)) return;
    }
    forEachPrepared(sent, (id, statement) => {
      if (statement === null) return;
      if (this.kept.size >= REMEMBERED_STATEMENTS) this.kept.clear();
      this.kept.add(id);
    });
  }

  /**
   * Sends a request and reads its whole answer. An error from the server
   * is thrown and leaves the connection usable.
   */
  async call(request: ast.Request): Promise<ast.Response> {
    return (await this.exchangeKept(request, 1))[0]!;
  }

  /** Sends a batch of `statements` and reads the answer of each. An error from the server is thrown and leaves the connection usable. */
  callBatch(request: ast.Request & { kind: "batch" }, statements: number): Promise<ast.Response[]> {
    return this.exchangeKept(request, statements);
  }

  /** Sends a request answered with `answers` responses, such as a shard's begin with a statement, and reads them all. */
  callAnswered(request: ast.Request, answers: number): Promise<ast.Response[]> {
    return this.exchangeKept(request, answers);
  }
}

/**
 * How many prepared statements a connection remembers having sent the
 * server to keep, before it forgets them all and sends each again when
 * next used. The server keeps 256, and says so when asked for one it let
 * go.
 */
const REMEMBERED_STATEMENTS = 4 * 256;

/** Calls `f` with each prepared statement a request holds: itself, a transaction's first statement (on a shard too), an explained one, the statements of a batch. */
export function forEachPrepared(request: ast.Request, f: (id: bigint, statement: ast.Request | null) => void): void {
  switch (request.kind) {
    case "prepared":
      return f(request.id, request.statement);
    case "begin_with":
    case "explain":
      return forEachPrepared(request.statement, f);
    case "shard":
      if (request.shard.kind === "begin_with" && request.shard.statement !== null) forEachPrepared(request.shard.statement, f);
      return;
    case "batch":
      for (const item of request.items) forEachPrepared(item.statement, f);
      return;
    default:
      return;
  }
}

/** The request with the prepared statements the server keeps for the connection named by their numbers alone. */
export function withoutKept(request: ast.Request, kept: ReadonlySet<bigint>): ast.Request {
  switch (request.kind) {
    case "prepared":
      return request.statement !== null && kept.has(request.id) ? { ...request, statement: null } : request;
    case "begin_with":
    case "explain":
      return { ...request, statement: withoutKept(request.statement, kept) };
    case "shard":
      return request.shard.kind === "begin_with" && request.shard.statement !== null
        ? { ...request, shard: { ...request.shard, statement: withoutKept(request.shard.statement, kept) } }
        : request;
    case "batch":
      return { ...request, items: request.items.map((item) => ({ ...item, statement: withoutKept(item.statement, kept) })) };
    default:
      return request;
  }
}

/**
 * A connection out of the pool. Released, it goes back, unless it is
 * broken or still holds a transaction or a lock, in which case it is
 * closed and the server undoes what it held.
 */
export class Lease {
  /** The server holds state for this connection: an open transaction or a named lock. */
  held = false;
  private released = false;

  constructor(
    private readonly pool: Pool,
    readonly conn: Conn,
    private readonly generation: number,
  ) {}

  release(): void {
    if (this.released) return;
    this.released = true;
    this.pool.giveBack(this.conn, !this.conn.broken && !this.conn.gone && !this.held, this.generation);
  }
}

/**
 * The count of conflicts at which the pool finds the database contended.
 * A conflict adds 2 and a commit takes 1 off, so the count climbs while
 * more than a third of first runs conflict.
 */
const CONFLICTS_MANY = 8;
/** The most the count of conflicts reaches, so that it comes down again soon after the contention ends. */
const CONFLICTS_MOST = 16;
/** While the database is contended, one transaction in this many still begins optimistically, to find when the contention ends. */
const PROBE_EVERY = 8;

export class Pool {
  private idle: Conn[] = [];
  private free: number;
  /** Counts the calls of `clear`: a connection leased before one is closed when it comes back. */
  private generation = 0;
  private readonly waiters: (() => void)[] = [];
  private context: SecureContext | undefined;
  /**
   * How contended `transaction` finds the database, from 0 to
   * `CONFLICTS_MOST`: a first run that ended in a conflict adds 2, one
   * that committed takes off what it stood for.
   */
  private conflicts = 0;
  /** How many transactions began while the pool found the database contended: every `PROBE_EVERY`th of them still begins optimistically. */
  private begunContended = 0;
  /** Whether a server has said that the database is a sharded one (`shards.ts`). */
  sharded = false;

  /** With a `connector`, the connections are the ones it opens and the address in `config` is not used. */
  constructor(
    readonly config: Config,
    private readonly connector?: Connector,
  ) {
    this.free = Math.max(1, config.poolSize);
  }

  private async open(): Promise<Conn> {
    if (this.connector) return Conn.over(await this.connector(), this.config);
    check(this.config);
    if (this.config.tls) this.context ??= tlsContext(this.config.tls);
    return Conn.open(this.config, this.context);
  }

  /** Connections to the database `database`, made as this pool's are: to the same server, as the same role, with the same settings. */
  another(database: string): Pool {
    return new Pool({ ...this.config, database }, this.connector);
  }

  /**
   * Whether `transaction` should begin optimistically, and what its first
   * run stands for in the count of conflicts: `null` while more than a
   * third of first runs conflict, for all but one transaction in
   * `PROBE_EVERY`, which goes on trying and stands for that many.
   */
  firstRun(): number | null {
    if (!this.contended()) return 1;
    return this.begunContended++ % PROBE_EVERY === 0 ? PROBE_EVERY : null;
  }

  /** Whether more than a third of the transactions' first runs lately ended in a conflict. */
  contended(): boolean {
    return this.conflicts >= CONFLICTS_MANY;
  }

  /** Counts how a transaction's first optimistic run ended, for `firstRun`. */
  noteFirstRun(conflicted: boolean, standsFor: number): void {
    if (conflicted) this.conflicts = Math.min(this.conflicts + 2, CONFLICTS_MOST);
    else this.conflicts = Math.max(this.conflicts - standsFor, 0);
  }

  async acquire(): Promise<Lease> {
    if (this.free > 0) this.free--;
    else await new Promise<void>((resolve) => this.waiters.push(resolve));
    try {
      for (;;) {
        const conn = this.idle.pop();
        if (!conn) {
          const generation = this.generation;
          const opened = await this.open();
          if (opened.sharded) this.sharded = true;
          return new Lease(this, opened, generation);
        }
        // The server closed it while it waited (a restart, say).
        if (conn.broken) {
          conn.close();
          continue;
        }
        conn.keepsProcessAlive(true);
        if (Date.now() - conn.lastUsed > IDLE_CHECK_MS) {
          try {
            await conn.call({ kind: "ping" });
          } catch {
            conn.close();
            continue;
          }
        }
        return new Lease(this, conn, this.generation);
      }
    } catch (e) {
      this.freeSlot();
      throw e;
    }
  }

  private freeSlot(): void {
    const next = this.waiters.shift();
    if (next) next();
    else this.free++;
  }

  giveBack(conn: Conn, keep: boolean, generation: number): void {
    if (keep && generation === this.generation) {
      // An idle connection does not keep the process from ending.
      conn.keepsProcessAlive(false);
      this.idle.push(conn);
    } else {
      conn.close();
    }
    this.freeSlot();
  }

  /** Runs `work` with a connection that goes back to the pool afterwards. */
  async with<T>(work: (conn: Conn) => Promise<T>): Promise<T> {
    const lease = await this.acquire();
    try {
      return await work(lease.conn);
    } finally {
      lease.release();
    }
  }

  /** Closes the idle connections. Ones in use close when released. */
  clear(): void {
    this.generation++;
    const idle = this.idle;
    this.idle = [];
    for (const conn of idle) conn.close();
  }
}
