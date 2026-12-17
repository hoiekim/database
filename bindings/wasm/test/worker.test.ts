// The worker a page makes loads without a bundler: a module worker has no
// import map, so every module it loads imports nothing but this package's
// own files, by relative paths. Walked here in the compiled files, as the
// browser loads them, so that a bare import is caught without a browser.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { ErrorCode } from "@hoie/database-client";

import { INVALID_REQUEST } from "../lib/settings.js";

const ts = createRequire(import.meta.url)("typescript") as typeof import("typescript");

/** Every module `entry` loads, itself among them, with what each imports that is not a relative path. */
function graph(entry: URL): Map<string, string[]> {
  const seen = new Map<string, string[]>();
  const walk = (at: URL): void => {
    const path = fileURLToPath(at);
    if (seen.has(path)) return;
    const bare: string[] = [];
    seen.set(path, bare);
    // Static imports, re-exports and dynamic imports alike.
    const { importedFiles } = ts.preProcessFile(readFileSync(at, "utf8"), true, true);
    for (const { fileName } of importedFiles) {
      if (fileName.startsWith("./") || fileName.startsWith("../")) walk(new URL(fileName, at));
      else bare.push(fileName);
    }
  };
  walk(entry);
  return seen;
}

test("the worker's modules import only this package's own files", () => {
  const loaded = graph(new URL("../lib/worker.js", import.meta.url));
  // The worker, what it serves with, and the module and its storage.
  for (const name of ["worker.js", "serve.js", "module.js", "settings.js", "opfs.js", "tree.js", "wasi.js"]) {
    assert.ok([...loaded.keys()].some((path) => path.endsWith(`/lib/${name}`)), `the worker does not load ${name}: ${[...loaded.keys()].join(", ")}`);
  }
  const bare = [...loaded].filter(([, imports]) => imports.length > 0).map(([path, imports]) => `${path}: ${imports.join(", ")}`);
  assert.deepEqual(bare, [], "a module the worker loads imports what a page without a bundler cannot resolve");
});

test("the walk finds a bare import", () => {
  // The page's side imports the client: found, as one the worker's would be.
  const loaded = graph(new URL("../lib/browser.js", import.meta.url));
  assert.ok([...loaded.values()].some((imports) => imports.includes("@hoie/database-client")));
});

test("a setting refused in the worker's files carries the client's code", () => {
  assert.equal(INVALID_REQUEST, ErrorCode.InvalidRequest);
});
