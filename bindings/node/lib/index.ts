// The database held in the application's process: the client of
// `@hoie/database-client`, the one an application connects to a server with, on a
// data directory it holds itself.
//
//     import { open, ColumnDef, TableDef, Type } from "@hoie/database";
//
//     const here = await open("./data");
//     const db = await here.database("shop");   // a `Client`; the database is created if it is not there
//     await db.createTableIfNotExists(new TableDef("items").column(new ColumnDef("id", Type.Int)).primaryKey(["id"]));
//     await here.close();
//
// Each of the client's connections is a connection of the directory, in
// place of a socket: the client writes the frames it writes to a server,
// and the module answers them as a server would, in this process, on
// threads of its own. docs/CLIENT.md in the repository has what is the
// same as with a server and what is not.

import { Client, DbError, type Config, type ErrorCode, config } from "@hoie/database-client";

import { type NativeDatabase, type NativeDirectory, native } from "./native.js";

export * from "@hoie/database-client";

/** What a client of `Embedded.database` may be given, as in a `Config`. Times are in seconds. */
export type Settings = Partial<Pick<Config, "poolSize" | "statementTimeout" | "lockWait">>;

/**
 * Opens the databases of the directory at `path`, creating it if it is
 * not there and recovering each database, as a server does when it
 * starts. One process has a directory at a time: while this one holds
 * it, another process, or a server, cannot open it.
 */
export async function open(path: string): Promise<Embedded> {
  return new Embedded(await native.open(path));
}

/** The databases of one data directory, open in this process. */
export class Embedded {
  /** The clients made here, to be closed with the directory. */
  private made: { client: WeakRef<Client>; database: WeakRef<NativeDatabase> }[] = [];

  constructor(private readonly directory: NativeDirectory) {}

  /**
   * A client of the database `name`, as its owner: the database is
   * created if there is none of that name. It is a client of the
   * database as it is now: if the database is dropped, or restored
   * over, ask again.
   */
  async database(name: string, settings: Settings = {}): Promise<Client> {
    return this.client(await this.directory.database(name), name, settings);
  }

  /** A client on no database: for creating, dropping and listing them, and restoring. */
  async admin(): Promise<Client> {
    return this.client(await this.directory.admin(), "", {});
  }

  /**
   * Writes a checkpoint of every database, so that the next opening has
   * nothing to replay, and closes the clients made here. A transaction
   * or a lock still held keeps the files open until it ends. Not calling
   * this loses nothing: what was committed is in the log, and the next
   * opening replays it.
   */
  async close(): Promise<void> {
    for (const { client, database } of this.made) {
      client.deref()?.close();
      database.deref()?.release();
    }
    this.made = [];
    const refused = await this.directory.close();
    if (refused) throw new DbError(refused.code as ErrorCode, refused.message);
  }

  private async client(database: NativeDatabase, name: string, settings: Settings): Promise<Client> {
    const base = config("", 0, name, "");
    const client = await Client.connect(
      {
        ...base,
        poolSize: settings.poolSize ?? base.poolSize,
        statementTimeout: settings.statementTimeout ?? base.statementTimeout,
        lockWait: settings.lockWait ?? base.lockWait,
      },
      () => database.connect(),
    );
    this.made = this.made.filter(({ client }) => client.deref() !== undefined);
    this.made.push({ client: new WeakRef(client), database: new WeakRef(database) });
    return client;
  }
}
