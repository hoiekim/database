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

import { Client, type Config, DbError, ErrorCode, config } from "@hoie/database-client";

import { type NativeDatabase, type NativeDirectory, type NativeSettings, native } from "./native.js";

export * from "@hoie/database-client";

/** What a client of `Embedded.database` may be given, as in a `Config`. Times are in seconds. */
export type Settings = Partial<Pick<Config, "poolSize" | "statementTimeout" | "lockWait" | "optimisticRuns">>;

/**
 * How a directory is opened: a server's settings (`docs/OPERATIONS.md`
 * in the repository, "The server"), each a server's default where it is
 * not given, or given as `null`. Times are in seconds.
 */
export interface OpenSettings {
  /** Memory for cached pages, shared by every database, in MB: 32. */
  cacheMb?: number | null;
  /**
   * Whether a commit waits for the disk: `true`. `false` is for tests: a
   * crash can then lose the last moments of commits, never corrupt them.
   */
  sync?: boolean | null;
  /** How long a write that is not in a transaction waits for the database's write lock: 30. */
  lockWait?: number | null;
  /**
   * A statement that takes this long or longer is written to the
   * process's standard error, with what it read. None is, unless given.
   */
  slowStatement?: number | null;
  /** Whether a query that names no way in has one chosen for it: `true`. `false`: it reads its whole table. */
  plan?: boolean | null;
  /**
   * A directory to keep the log in beyond its checkpoints, so that a
   * database can be restored as it stood at a moment. None, unless given.
   */
  archive?: string | null;
  /** With an archive: the longest a commit waits before its log file is copied there, 60; 0 leaves it to the ordinary checkpoints. */
  archiveEvery?: number | null;
  /** With an archive: how far back it restores to, 7 days; 0 keeps everything, for ever. At most 36500 days. */
  archiveKeep?: number | null;
}

/** The longest an archive keeps commits for, short of for ever, in days. */
const ARCHIVE_KEEP_DAYS = 36_500;

/** How the message of a setting that cannot be begins, here and from the module. */
const INVALID_SETTING = "invalid setting of the directory: ";

function badSetting(why: string): DbError {
  return new DbError(ErrorCode.InvalidRequest, INVALID_SETTING + why);
}

/** `settings` as the module takes them, or a `DbError` for one that cannot be. */
function readSettings(settings: OpenSettings): NativeSettings {
  if (typeof settings !== "object" || settings === null) throw badSetting("the settings are not an object");
  const out: NativeSettings = {};
  for (const [key, value] of Object.entries(settings)) {
    if (value === null || value === undefined) continue;
    switch (key) {
      case "cacheMb":
        if (!Number.isSafeInteger(value) || value < 0) throw badSetting(`cacheMb is not a whole number of megabytes from 0 up: ${String(value)}`);
        out.cacheMb = value;
        break;
      case "sync":
      case "plan":
        if (typeof value !== "boolean") throw badSetting(`${key} is not true or false: ${String(value)}`);
        out[key] = value;
        break;
      case "lockWait":
      case "slowStatement":
      case "archiveEvery":
      case "archiveKeep":
        if (typeof value !== "number" || !(value >= 0 && value < 2 ** 64)) throw badSetting(`${key} is not a number of seconds from 0 up: ${String(value)}`);
        if (key === "archiveKeep" && value > ARCHIVE_KEEP_DAYS * 86_400) throw badSetting(`an archive keeps commits for at most ${ARCHIVE_KEEP_DAYS} days, or for ever (0): ${value} seconds`);
        out[key] = value;
        break;
      case "archive":
        if (typeof value !== "string" || value === "") throw badSetting("archive is not the path of a directory");
        out.archive = value;
        break;
      default:
        throw badSetting(`an unknown setting, ${key}`);
    }
  }
  return out;
}

/**
 * Opens the databases of the directory at `path`, creating it if it is
 * not there and recovering each database, as a server does when it
 * starts, with a server's settings unless `settings` says otherwise. One
 * process has a directory at a time: while this one holds it, another
 * process, or a server, cannot open it.
 */
export async function open(path: string, settings: OpenSettings = {}): Promise<Embedded> {
  const read = readSettings(settings);
  try {
    return new Embedded(await native.open(path, read));
  } catch (e) {
    // Settings only the module could tell cannot be, as a page cache
    // larger than this machine can address.
    if (e instanceof Error && e.message.startsWith(INVALID_SETTING)) throw new DbError(ErrorCode.InvalidRequest, e.message);
    throw e;
  }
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
        optimisticRuns: settings.optimisticRuns ?? base.optimisticRuns,
      },
      () => database.connect(),
    );
    this.made = this.made.filter(({ client }) => client.deref() !== undefined);
    this.made.push({ client: new WeakRef(client), database: new WeakRef(database) });
    return client;
  }
}
