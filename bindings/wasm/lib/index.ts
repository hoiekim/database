// The database held in the application's process, built for WebAssembly:
// the client of `@hoie/database-client`, the one an application connects
// to a server with, on a data directory it holds itself. As the package
// `@hoie/database`, with one module for every platform Node runs on in
// place of a native one for each.
//
//     import { open, ColumnDef, TableDef, Type } from "@hoie/database-wasm";
//
//     const here = await open("./data");
//     const db = await here.database("shop");   // a `Client`; the database is created if it is not there
//     await db.createTableIfNotExists(new TableDef("items").column(new ColumnDef("id", Type.Int)).primaryKey(["id"]));
//     await here.close();
//
// Each of the client's connections is a connection of the directory, in
// place of a socket: the client writes the frames it writes to a server,
// and the module answers them as a server would, in this process, on the
// application's own thread. README.md has what differs from
// `@hoie/database`.

import { mkdirSync } from "node:fs";
import { resolve } from "node:path";

import { Client, type Config, DbError, type ErrorCode, config } from "@hoie/database-client";

import { Instance } from "./module.js";

export * from "@hoie/database-client";

/** What a client of `Embedded.database` may be given, as in a `Config`. Times are in seconds. */
export type Settings = Partial<Pick<Config, "poolSize" | "statementTimeout" | "lockWait">>;

/**
 * Opens the databases of the directory at `path`, creating it if it is
 * not there and recovering each database, as a server does when it
 * starts. One process is to hold a directory at a time: WebAssembly has
 * no locks on files, so it is not held against another, as `@hoie/database`
 * holds it.
 */
export async function open(path: string): Promise<Embedded> {
  const at = resolve(path);
  mkdirSync(at, { recursive: true });
  const instance = await Instance.of(at);
  return new Embedded(instance, instance.open());
}

/** The databases of one data directory, open in this process. */
export class Embedded {
  /** The clients made here, to be closed with the directory, and their databases. */
  private made: { client: WeakRef<Client>; database: number }[] = [];

  constructor(
    private readonly instance: Instance,
    private readonly directory: number,
  ) {}

  /**
   * A client of the database `name`, as its owner: the database is
   * created if there is none of that name. It is a client of the
   * database as it is now: if the database is dropped, or restored
   * over, ask again.
   */
  async database(name: string, settings: Settings = {}): Promise<Client> {
    return this.client(this.instance.database(this.directory, name), name, settings);
  }

  /** A client on no database: for creating, dropping and listing them, and restoring. */
  async admin(): Promise<Client> {
    return this.client(this.instance.database(this.directory, null), "", {});
  }

  /**
   * Writes a checkpoint of every database, so that the next opening has
   * nothing to replay, and closes the clients made here. Not calling
   * this loses nothing: what was committed is in the log, and the next
   * opening replays it.
   */
  async close(): Promise<void> {
    for (const { client, database } of this.made) {
      client.deref()?.close();
      // Kept, so that what the client is still asked is refused as
      // closed; it goes with the instance.
      this.instance.release(database);
    }
    this.made = [];
    const refused = this.instance.close(this.directory);
    if (refused) throw new DbError(refused.code as ErrorCode, refused.message);
  }

  private async client(database: number, name: string, settings: Settings): Promise<Client> {
    const base = config("", 0, name, "");
    try {
      const client = await Client.connect(
        {
          ...base,
          poolSize: settings.poolSize ?? base.poolSize,
          statementTimeout: settings.statementTimeout ?? base.statementTimeout,
          lockWait: settings.lockWait ?? base.lockWait,
        },
        () => this.instance.connect(database),
      );
      // The databases of clients that are gone are let go of.
      this.made = this.made.filter(({ client, database }) => {
        if (client.deref() !== undefined) return true;
        this.instance.free(database);
        return false;
      });
      this.made.push({ client: new WeakRef(client), database });
      return client;
    } catch (e) {
      this.instance.free(database);
      throw e;
    }
  }
}
