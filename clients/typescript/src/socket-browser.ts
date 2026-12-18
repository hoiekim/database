// What stands in for `socket.ts` where the package is built for a browser
// (the `browser` condition of `#socket` in package.json): a browser has no
// sockets, so a client there reaches no server. It connects to a database
// held in its own page, by a `Connector` (`@hoie/database-wasm`), and
// everything else of the client is the same.

import type { Config, SecureContext, Stream, Tls } from "./conn.js";
import { DbError, ErrorCode } from "./errors.js";

function socketless(): DbError {
  return new DbError(ErrorCode.Connection, "a browser has no sockets to reach a database server with: connect to a database held in the page (@hoie/database-wasm)");
}

export function tlsContext(how: Tls): SecureContext {
  // A browser reads no file it is not handed: a certificate to trust is
  // named by its path.
  if (how.cert !== undefined) throw new DbError(ErrorCode.Connection, "a browser cannot read a certificate file (tls_cert): connect to a database held in the page (@hoie/database-wasm)");
  throw socketless();
}

export async function dial(config: Config, _context?: SecureContext): Promise<Stream> {
  if (config.socket != null) throw new DbError(ErrorCode.Connection, "a browser has no Unix domain sockets (socket): connect to a database held in the page (@hoie/database-wasm)");
  if (config.tls) tlsContext(config.tls);
  throw socketless();
}
