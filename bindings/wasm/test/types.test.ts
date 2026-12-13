// The package's types as a browser project reads them: no Node types, its
// libraries checked as well, with the `browser` condition and without
// (types-test/). A type of Node's anywhere in them fails here.

import { execFileSync } from "node:child_process";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { test } from "node:test";

const tsc = createRequire(import.meta.url).resolve("typescript/bin/tsc");
const here = fileURLToPath(new URL("../../types-test/", import.meta.url));

for (const project of ["tsconfig.json", "tsconfig.browser.json"]) {
  test(`a browser project type-checks against the package (${project})`, () => {
    execFileSync(process.execPath, [tsc, "-p", here + project], { stdio: "pipe" });
  });
}
