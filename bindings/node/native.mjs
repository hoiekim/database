// Builds the native module for this machine and puts it where
// `lib/native.ts` looks first: `npm run native`, or with `-- --debug` for
// a build that is quicker to make and slower to run.

import { execFileSync } from "node:child_process";
import { copyFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

import { platform } from "./dist/lib/platform.js";

const here = fileURLToPath(new URL(".", import.meta.url));
const debug = process.argv.includes("--debug");
execFileSync("cargo", ["build", "--locked", "-p", "hoie-database-node", ...(debug ? [] : ["--release"])], { cwd: here, stdio: "inherit" });
const target = process.env.CARGO_TARGET_DIR ?? join(here, "..", "target");
const built = join(target, debug ? "debug" : "release", `libhoie_database_node.${process.platform === "darwin" ? "dylib" : "so"}`);
copyFileSync(built, join(here, `hoie-database.${platform()}.node`));
