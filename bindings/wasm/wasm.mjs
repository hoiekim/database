// Builds the WebAssembly module and puts it where `lib/module.ts` looks
// for it: `npm run wasm`, or with `-- --debug` for a build that is
// quicker to make and slower to run. Needs Rust's `wasm32-wasip1` target
// (`rustup target add wasm32-wasip1`).

import { execFileSync } from "node:child_process";
import { copyFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const here = fileURLToPath(new URL(".", import.meta.url));
const debug = process.argv.includes("--debug");
execFileSync("cargo", ["build", "--locked", "--target", "wasm32-wasip1", "-p", "hoie-database-wasm", ...(debug ? [] : ["--release"])], { cwd: here, stdio: "inherit" });
const target = process.env.CARGO_TARGET_DIR ?? join(here, "..", "target");
copyFileSync(join(target, "wasm32-wasip1", debug ? "debug" : "release", "hoie_database_wasm.wasm"), join(here, "hoie-database.wasm"));
