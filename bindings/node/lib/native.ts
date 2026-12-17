// The native module, `src/lib.rs`: built for this machine in this
// directory (`npm run native`), or else the package of prebuilt modules
// for this platform, one of the package's optional dependencies.

import { createRequire } from "node:module";

import type { Transport } from "@hoie/database-client";

import { PLATFORMS, platform } from "./platform.js";

export interface NativeDirectory {
  database(name: string): Promise<NativeDatabase>;
  admin(): Promise<NativeDatabase>;
  /** Why the last checkpoint could not be written, if it could not. */
  close(): Promise<{ code: number; message: string } | null>;
}

export interface NativeDatabase {
  connect(): Transport;
  release(): void;
}

/** How the module is told to open a directory: `Settings`, read. Times in seconds. */
export interface NativeSettings {
  cacheMb?: number;
  sync?: boolean;
  lockWait?: number;
  slowStatement?: number;
  plan?: boolean;
  archive?: string;
  archiveEvery?: number;
  archiveKeep?: number;
}

interface Native {
  open(path: string, settings?: NativeSettings): Promise<NativeDirectory>;
}

function load(): Native {
  const here = platform();
  if (!(PLATFORMS as readonly string[]).includes(here)) throw new Error(`@hoie/database has no native module for ${here}, only for ${PLATFORMS.join(", ")}`);
  const require = createRequire(import.meta.url);
  try {
    return require(`../../hoie-database.${here}.node`) as Native;
  } catch (e) {
    if ((e as NodeJS.ErrnoException).code !== "MODULE_NOT_FOUND") throw e;
  }
  return require(`@hoie/database-${here}`) as Native;
}

export const native = load();
