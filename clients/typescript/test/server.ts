// A real server for the integration tests: the `database` binary on an
// empty data directory and a free port, stopped and removed afterwards.
//
// The binary is `$DATABASE_BIN` if that is set, and otherwise
// `target/debug/database` of this repository (`cargo build -p hoie-database
// --features tls,cluster`, since the tests ask TLS of it, and a hold, a
// move, a cluster's attach and detach and a sharded database). With
// neither there, the tests that need a server
// are skipped; with `DATABASE_BIN` set to something that is not there,
// they fail, so that CI cannot pass by testing nothing.
//
// With `DATABASE_TEST_EMBEDDED` set there is no server: the same tests
// run against a directory held in this process by the package `@hoie/database`,
// built in `bindings/node` (`npm ci && npm run native` there), and the
// tests about what only a server has are skipped. Set to `wasm`, the
// directory is held by `@hoie/database-wasm`, built in `bindings/wasm`
// (`npm ci && npm run wasm && npm run build` there); set to
// `wasm-browser`, by the same package as a browser's page holds it, in a
// worker, kept in the origin private file system, here a stand-in for
// those under Node (`bindings/wasm/test/page.ts`).

import { type ChildProcess, spawn } from "node:child_process";
import { existsSync, mkdtempSync, openSync, readFileSync, rmSync } from "node:fs";
import * as net from "node:net";
import { tmpdir } from "node:os";
import { isAbsolute, join } from "node:path";
import { pathToFileURL } from "node:url";

import { Client, type Config, type Tls, config } from "../src/index.js";
import { REPOSITORY } from "./describe.js";

export const EMBEDDED = Boolean(process.env.DATABASE_TEST_EMBEDDED);

/** What the tests use of the package `@hoie/database`'s `Embedded`. */
interface Held {
  database(name: string, settings?: Partial<Config>): Promise<Client>;
  admin(): Promise<Client>;
  close(): Promise<void>;
}

export const ADMIN_PASSWORD = "admin-password";
export const PASSWORD = "test-password";

export function binary(): string | null {
  const named = process.env.DATABASE_BIN;
  if (named) {
    if (!existsSync(named)) throw new Error(`DATABASE_BIN names ${named}, which is not there`);
    return named;
  }
  const built = join(REPOSITORY, "target", "debug", "database");
  return existsSync(built) ? built : null;
}

const FIRST_PORT = 20_000;
const PORTS = 10_000;
let given = 0;

/**
 * A port for a server, which is told its port before it starts. Not one the
 * system gives when asked for any (port 0): those it also gives to every
 * connection a client makes, so one asked for and given up could be taken
 * again before the server bound it. These are below the range the system
 * gives from (32768 up on Linux, 49152 up on macOS), each is given once in a
 * process, and a process begins where its number puts it.
 */
async function freePort(): Promise<number> {
  for (let tried = 0; tried < PORTS; tried++) {
    const port = FIRST_PORT + ((process.pid * 7919 + given++) % PORTS);
    // Something else on this machine may hold it.
    const free = await new Promise<boolean>((resolve) => {
      const probe = net.createServer();
      probe.once("error", () => resolve(false));
      probe.listen(port, "127.0.0.1", () => probe.close(() => resolve(true)));
    });
    if (free) return port;
  }
  throw new Error(`no port between ${FIRST_PORT} and ${FIRST_PORT + PORTS} is free`);
}

/**
 * A file of `protocol/fixtures/tls`: the test authority `ca.pem`, the
 * server's `server.pem` and `server.key` signed by it, and a stranger's;
 * and `chain-ca.pem`, which issued `intermediate-ca.pem`, which issued
 * `intermediate`, `common-name` and `partial-wildcard` (each `.pem` holds
 * the intermediate's certificate after its own).
 */
export function fixture(name: string): string {
  return join(REPOSITORY, "protocol", "fixtures", "tls", name);
}

const sleep = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

/** What a server is started with besides its data and its port. */
export interface Options {
  /** With this, the server serves TLS with the fixtures' certificate, and connections in the clear only where TLS is `optional`. */
  tls?: "required" | "optional" | null;
  /** With `tls`, the fixtures' certificate and key the server serves with (`intermediate` for `intermediate.pem` and `intermediate.key`), or those of a full path without its `.pem` and `.key`, in place of `server`; the server's own clients then trust exactly that certificate. */
  certificate?: string;
  /** The server listens on a Unix domain socket too, at `Server.socket`. */
  socket?: boolean;
  /** A directory to keep the log in beyond its checkpoints (`DATABASE_ARCHIVE`). */
  archive?: string;
  /** A directory the servers of a cluster share (`DATABASE_CLUSTER`): the server is one of them, and named by its address. */
  cluster?: string;
}

export class Server {
  private child!: ChildProcess;
  /** With `DATABASE_TEST_EMBEDDED`, the directory that stands in for the server. */
  private here: Held | null = null;

  private constructor(
    private readonly path: string,
    private readonly dir: string,
    readonly port: number,
    private readonly tls: "required" | "optional" | null,
    private readonly options: Options = {},
  ) {}

  /**
   * With `tls`, the server serves TLS with the fixtures' certificate, and
   * connections in the clear only where TLS is `optional`.
   */
  static async start(path: string, tls: "required" | "optional" | null | Options = null): Promise<Server> {
    const options = typeof tls === "object" && tls !== null ? tls : { tls };
    const server = new Server(path, mkdtempSync(join(tmpdir(), "database-typescript-test-")), await freePort(), options.tls ?? null, options);
    await server.run();
    return server;
  }

  /** The certificate the server serves with, under TLS, as `Options.certificate` names it. */
  private get certificate(): string {
    return this.options.certificate ?? "server";
  }

  /** What its clients trust by default: the fixtures' authority, or exactly the certificate `Options.certificate` names. */
  private get trust(): Tls {
    return this.options.certificate === undefined ? { ca: fixture("ca.pem") } : { cert: this.served(".pem") };
  }

  /** The file of the certificate the server serves with, `.pem`, or of its key, `.key`. */
  private served(extension: ".pem" | ".key"): string {
    return isAbsolute(this.certificate) ? `${this.certificate}${extension}` : fixture(`${this.certificate}${extension}`);
  }

  /** The Unix domain socket the server listens on, with `socket`. */
  get socket(): string {
    return join(this.dir, "database.sock");
  }

  /** The server's directory, where its data and its log are. */
  get directory(): string {
    return this.dir;
  }

  /** No server: the directory of one, held in this process by the package `@hoie/database`. */
  static async hold(): Promise<Server> {
    const which = process.env.DATABASE_TEST_EMBEDDED;
    const embedded =
      which === "wasm-browser"
        ? join(REPOSITORY, "bindings", "wasm", "dist", "test", "page.js")
        : join(REPOSITORY, "bindings", which === "wasm" ? "wasm" : "node", "dist", "lib", "index.js");
    const { open } = (await import(pathToFileURL(embedded).href)) as { open(path: string): Promise<Held> };
    const server = new Server("", mkdtempSync(join(tmpdir(), "database-typescript-test-")), 0, null);
    server.here = await open(join(server.dir, "data"));
    return server;
  }

  private environment(): NodeJS.ProcessEnv {
    return {
      ...process.env,
      DATABASE_ADMIN_PASSWORD: ADMIN_PASSWORD,
      DATABASE_DATA: join(this.dir, "data"),
      DATABASE_LISTEN: `127.0.0.1:${this.port}`,
      ...(this.tls ? { DATABASE_TLS_CERT: this.served(".pem"), DATABASE_TLS_KEY: this.served(".key"), DATABASE_TLS: this.tls } : {}),
      ...(this.options.socket ? { DATABASE_SOCKET: this.socket } : {}),
      ...(this.options.archive ? { DATABASE_ARCHIVE: this.options.archive } : {}),
      ...(this.options.cluster ? { DATABASE_CLUSTER: this.options.cluster, DATABASE_NODE: `127.0.0.1:${this.port}`, DATABASE_IDLE_SECONDS: "0" } : {}),
    };
  }

  private async run(): Promise<void> {
    const log = openSync(join(this.dir, "server.log"), "a");
    this.child = spawn(this.path, ["serve"], {
      env: this.environment(),
      stdio: ["ignore", log, log],
    });
    const deadline = Date.now() + 60_000;
    for (;;) {
      try {
        (await this.admin()).close();
        return;
      } catch (e) {
        if (this.child.exitCode !== null || Date.now() > deadline) {
          const output = readFileSync(join(this.dir, "server.log"), "utf8");
          await this.stop();
          throw new Error(`the server did not start: ${String(e)}; its log:\n${output}`);
        }
        await sleep(50);
      }
    }
  }

  /**
   * Over TLS, verified against the fixtures' authority, if the server
   * serves it; `tls` says otherwise, and `null` is in the clear.
   */
  config(database = "", password = PASSWORD, tls: Tls | null = this.tls ? this.trust : null): Config {
    return { ...config("127.0.0.1", this.port, database, database === "" ? ADMIN_PASSWORD : password), ...(tls ? { tls } : {}) };
  }

  /** A client with the administrator's password, on no database. */
  admin(): Promise<Client> {
    return this.here ? this.here.admin() : Client.connect(this.config());
  }

  /** A client on the named database, which is created if it is not there yet. */
  async client(database: string, settings: Partial<Config> = {}): Promise<Client> {
    if (this.here) return this.here.database(database, settings);
    const admin = await this.admin();
    await admin.admin.createDatabaseIfNotExists(database, PASSWORD);
    admin.close();
    return Client.connect({ ...this.config(database), ...settings });
  }

  private async stopProcess(): Promise<void> {
    const child = this.child;
    if (child.exitCode !== null || child.signalCode !== null) return;
    const exited = new Promise<void>((resolve) => child.once("exit", () => resolve()));
    child.kill("SIGTERM");
    const killer = setTimeout(() => child.kill("SIGKILL"), 30_000);
    await exited;
    clearTimeout(killer);
  }

  /** Stops the server and starts it again on the same files and port: every connection made before is closed. */
  async restart(): Promise<void> {
    await this.stopProcess();
    await this.run();
  }

  async stop(): Promise<void> {
    if (this.here) await this.here.close();
    else await this.stopProcess();
    rmSync(this.dir, { recursive: true, force: true });
  }
}
