// What stands in for `socket.ts` where the package is built for a browser
// (the `browser` condition of `#socket` in package.json): a browser has no
// sockets, so a client there reaches no server. It connects to a database
// held in its own page, by a `Connector` (`@hoie/database-wasm`), and
// everything else of the client is the same.

import type { Config, Stream, Tls } from "./conn.js";
import { DbError, ErrorCode } from "./errors.js";

/** Nothing: no context is ever made here. */
export type SecureContext = never;

function socketless(): DbError {
  return new DbError(ErrorCode.Connection, "a browser has no sockets to reach a database server with: connect to a database held in the page (@hoie/database-wasm)");
}

export function tlsContext(_how: Tls): SecureContext {
  throw socketless();
}

export function dial(_config: Config, _context?: SecureContext): Promise<Stream> {
  return Promise.reject(socketless());
}
