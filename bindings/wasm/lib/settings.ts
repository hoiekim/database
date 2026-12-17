// How a directory is opened: a server's settings, as `@hoie/database`
// takes them, read the same way under Node (`index.ts`) and in a browser
// (`browser.ts`), and handed to the module (`module.ts`).
//
// The worker loads this file, and a worker has no import map: it imports
// nothing but this package's own files (`worker.ts`). So a setting that
// cannot be is a `Coded`, which `index.ts` and `browser.ts` make the
// `DbError` the application is given.

import type { ErrorCode } from "@hoie/database-client";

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
   * process's standard error (in a browser, the worker's console), with
   * what it read. None is, unless given.
   */
  slowStatement?: number | null;
  /** Whether a query that names no way in has one chosen for it: `true`. `false`: it reads its whole table. */
  plan?: boolean | null;
  /**
   * A directory to keep the log in beyond its checkpoints, so that a
   * database can be restored as it stood at a moment. None, unless given.
   * Under Node only: a browser has no directory for it, and refuses it.
   */
  archive?: string | null;
  /** With an archive: the longest a commit waits before its log file is copied there, 60; 0 leaves it to the ordinary checkpoints. */
  archiveEvery?: number | null;
  /** With an archive: how far back it restores to, 7 days; 0 keeps everything, for ever. At most 36500 days. */
  archiveKeep?: number | null;
}

/** Every setting, as the module is given them: a server's defaults where none was given. */
export interface Read {
  cacheMb: number;
  sync: boolean;
  lockWait: number;
  slowStatement: number | null;
  plan: boolean;
  archive: string | null;
  archiveEvery: number;
  archiveKeep: number;
}

/** The longest an archive keeps commits for, short of for ever, in days. */
const ARCHIVE_KEEP_DAYS = 36_500;

/**
 * The largest page cache the module can address, in MB: it is built for
 * wasm32, whose memory is at most 4 GiB.
 */
const LARGEST_CACHE_MB = 4095;

/** `ErrorCode.InvalidRequest`, whose value is not imported here: its type says it is that code. */
export const INVALID_REQUEST: (typeof ErrorCode)["InvalidRequest"] = 8;

/**
 * An error that reaches the application as a `DbError` with `code`, made
 * where `DbError` cannot be: in a file the worker loads.
 */
export class Coded extends Error {
  constructor(
    readonly code: ErrorCode,
    message: string,
  ) {
    super(message);
  }
}

export function badSetting(why: string): Coded {
  return new Coded(INVALID_REQUEST, `invalid setting of the directory: ${why}`);
}

/**
 * `settings` with a server's defaults for what is not given, or a
 * `Coded` error for a setting that cannot be. The keys in `others` are not
 * settings of the directory, and are passed over.
 */
export function readSettings(settings: OpenSettings, others: readonly string[] = []): Read {
  if (typeof settings !== "object" || settings === null) throw badSetting("the settings are not an object");
  const out: Read = { cacheMb: 32, sync: true, lockWait: 30, slowStatement: null, plan: true, archive: null, archiveEvery: 60, archiveKeep: 7 * 86_400 };
  for (const [key, value] of Object.entries(settings)) {
    if (value === null || value === undefined || others.includes(key)) continue;
    switch (key) {
      case "cacheMb":
        if (!Number.isSafeInteger(value) || value < 0) throw badSetting(`cacheMb is not a whole number of megabytes from 0 up: ${String(value)}`);
        if (value > LARGEST_CACHE_MB) throw badSetting(`a page cache of ${value} MB is more than this machine can address`);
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
