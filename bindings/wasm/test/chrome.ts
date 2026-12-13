// Runs the package in a real browser: Chrome, headless, on a page served
// here, which opens a directory in the origin private file system, writes
// to it, and loads again to read what it kept, after closing it and
// after leaving it open (`chrome-page.ts`). Chrome is the one on this machine (CHROME, or
// google-chrome, chromium on the PATH); with none, this is skipped,
// unless DATABASE_TEST_BROWSER=1 asks for it to fail.
//
//     npm run test:browser

import { spawn, spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, statSync } from "node:fs";
import { type IncomingMessage, type ServerResponse, createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { extname, join, normalize, sep } from "node:path";
import { fileURLToPath } from "node:url";

/** The repository: what the page's server serves. */
const ROOT = fileURLToPath(new URL("../../../../", import.meta.url));
const LONGEST_MS = 120_000;

const TYPES: Record<string, string> = {
  ".html": "text/html",
  ".js": "text/javascript",
  ".map": "application/json",
  ".wasm": "application/wasm",
};

const PAGE = `<!doctype html>
<meta charset="utf-8">
<title>@hoie/database-wasm in a browser</title>
<script type="importmap">
{
  "imports": {
    "@hoie/database-client": "/clients/typescript/dist/src/index.js",
    "#socket": "/clients/typescript/dist/src/socket-browser.js"
  }
}
</script>
<script type="module" src="/bindings/wasm/dist/test/chrome-page.js"></script>
`;

function chrome(): string | null {
  if (process.env.CHROME) return process.env.CHROME;
  for (const name of ["google-chrome", "google-chrome-stable", "chromium", "chromium-browser"]) {
    const found = spawnSync("which", [name], { encoding: "utf8" });
    if (found.status === 0 && found.stdout.trim() !== "") return found.stdout.trim();
  }
  return null;
}

function serve(results: (result: { step: string; ok: boolean; error?: string }) => void) {
  return createServer((request: IncomingMessage, response: ServerResponse) => {
    const url = new URL(request.url ?? "/", "http://localhost");
    if (request.method === "POST" && url.pathname === "/result") {
      let body = "";
      request.on("data", (chunk) => (body += chunk));
      request.on("end", () => {
        response.end();
        results(JSON.parse(body));
      });
      return;
    }
    if (url.pathname === "/") {
      response.writeHead(200, { "content-type": TYPES[".html"]! });
      response.end(PAGE);
      return;
    }
    const path = normalize(join(ROOT, decodeURIComponent(url.pathname)));
    if (!path.startsWith(ROOT.endsWith(sep) ? ROOT : ROOT + sep) || !statSync(path, { throwIfNoEntry: false })?.isFile()) {
      response.writeHead(404);
      response.end();
      return;
    }
    response.writeHead(200, { "content-type": TYPES[extname(path)] ?? "application/octet-stream" });
    response.end(readFileSync(path));
  });
}

async function main(): Promise<number> {
  const browser = chrome();
  if (browser === null) {
    const required = process.env.DATABASE_TEST_BROWSER === "1";
    console.log(`no Chrome to run the browser test in (set CHROME to one)${required ? "" : ": skipped"}`);
    return required ? 1 : 0;
  }
  const profile = mkdtempSync(join(tmpdir(), "hoie-database-wasm-chrome-"));
  let settle!: (code: number) => void;
  const settled = new Promise<number>((resolve) => (settle = resolve));
  const server = serve((result) => {
    if (!result.ok) {
      console.error(`step ${result.step} failed in Chrome: ${result.error}`);
      settle(1);
    } else {
      console.log(`ok - step ${result.step} in Chrome`);
      if (result.step === "3") settle(0);
    }
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address() as AddressInfo;
  const output: string[] = [];
  const run = spawn(
    browser,
    ["--headless=new", "--no-sandbox", "--disable-gpu", "--no-first-run", "--no-default-browser-check", `--user-data-dir=${profile}`, `http://127.0.0.1:${port}/?step=1`],
    // In a process group of its own, to be ended with every process it starts.
    { stdio: ["ignore", "pipe", "pipe"], detached: true },
  );
  run.stdout.on("data", (chunk) => output.push(String(chunk)));
  run.stderr.on("data", (chunk) => output.push(String(chunk)));
  run.on("exit", (code) => {
    console.error(`Chrome ended (${code}) before the test did`);
    settle(1);
  });
  const timer = setTimeout(() => {
    console.error(`the test did not end in Chrome within ${LONGEST_MS / 1000} seconds`);
    settle(1);
  }, LONGEST_MS);
  const code = await settled;
  clearTimeout(timer);
  run.removeAllListeners("exit");
  try {
    process.kill(-run.pid!, "SIGKILL");
  } catch {
    // Ended already.
  }
  run.stdout.destroy();
  run.stderr.destroy();
  server.close();
  server.closeAllConnections();
  if (code !== 0) console.error(output.join("").split("\n").slice(-40).join("\n"));
  await new Promise((resolve) => setTimeout(resolve, 500));
  rmSync(profile, { recursive: true, force: true, maxRetries: 5 });
  return code;
}

// Ended here, whatever Chrome left behind.
process.exit(await main());
