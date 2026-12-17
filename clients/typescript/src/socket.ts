// The socket a connection to a server is, under Node: `node:net`, and
// `node:tls` over it when the client asks for TLS. Imported as `#socket`
// (package.json): where the package is built for a browser,
// `socket-browser.ts` stands in for this file, since a browser has no
// sockets and a client there connects only to a database held in its own
// page (a `Connector`).

import { X509Certificate } from "node:crypto";
import { readFileSync } from "node:fs";
import * as net from "node:net";
import * as tls from "node:tls";

import { address, type Config, type SecureContext, type Stream, type Tls } from "./conn.js";
import { DbError, ErrorCode } from "./errors.js";

/** The longest a timer waits: Node fires one set for longer at once. */
const LONGEST_TIMER_MS = 0x7fff_ffff;

/**
 * What a client's connections are verified against when it asks for TLS:
 * made once for the client, so the authorities are read once. The server
 * speaks TLS 1.3 and nothing older.
 */
export function tlsContext(how: Tls): SecureContext {
  const invalid = (what: string): DbError => new DbError(ErrorCode.Connection, `TLS cannot be set up: ${what}`);
  try {
    if (how.ca !== undefined && how.cert !== undefined) throw new DbError(ErrorCode.InvalidRequest, "TLS takes one of ca and cert, not both");
    if (how.cert !== undefined) {
      // The one certificate the server may present: no authority, name
      // or date is looked at, only that it is this certificate and that
      // the server holds its key, which the handshake proves.
      const pem = /-----BEGIN CERTIFICATE-----[^-]*-----END CERTIFICATE-----/.exec(readFileSync(how.cert, "latin1"));
      if (!pem) throw invalid(`${how.cert} holds no certificate`);
      let certificate: Buffer;
      try {
        certificate = new X509Certificate(pem[0]).raw;
      } catch (e) {
        throw invalid(`${how.cert}: ${e instanceof Error ? e.message : String(e)}`);
      }
      return opaque({ context: tls.createSecureContext({ minVersion: "TLSv1.3" }), certificate });
    }
    if (how.ca === undefined) return opaque({ context: tls.createSecureContext({ minVersion: "TLSv1.3" }), certificate: null });
    const ca = readFileSync(how.ca);
    // Node takes a file without a certificate for no authorities at all,
    // and every handshake then fails without a word about the file.
    if (!ca.includes("-----BEGIN CERTIFICATE-----")) throw invalid(`${how.ca} holds no certificate`);
    // Authorities given here replace the ones Node trusts.
    return opaque({ context: tls.createSecureContext({ minVersion: "TLSv1.3", ca }), certificate: null });
  } catch (e) {
    throw e instanceof DbError ? e : invalid(e instanceof Error ? e.message : String(e));
  }
}

/** What a connection is verified against: the authorities in `context`, or, when `certificate` is given, that certificate alone. */
interface Trust {
  context: tls.SecureContext;
  certificate: Buffer | null;
}

/** The context as the rest of the client holds it, unnamed. */
function opaque(trust: Trust): SecureContext {
  return trust as unknown as SecureContext;
}

/** The handshake, over a connection just opened. Resolves once the server's certificate and its name are verified. */
function secure(socket: net.Socket, config: Config, how: Tls, context: SecureContext): Promise<tls.TLSSocket> {
  const where = address(config);
  const name = how.name ?? config.host.replace(/^\[|\]$/g, "");
  const trust = context as unknown as Trust;
  const failed = (why: string): DbError => new DbError(ErrorCode.Connection, `the TLS handshake with the database at ${where} failed: ${why}`);
  return new Promise<tls.TLSSocket>((resolve, reject) => {
    // The certificate is checked against `host`, a name or an address;
    // only a name may be sent to the server as the one asked for. A
    // certificate given to trust is compared once the handshake is done.
    const secured = tls.connect({
      socket,
      secureContext: trust.context,
      host: name,
      ...(net.isIP(name) ? {} : { servername: name }),
      rejectUnauthorized: trust.certificate === null,
    });
    const settle = (): void => {
      clearTimeout(timer);
      secured.off("secureConnect", verified);
      secured.off("error", refused);
      secured.off("close", closed);
    };
    const fail = (why: string): void => {
      settle();
      // The socket may yet report an error of its own.
      secured.on("error", () => {});
      secured.destroy();
      reject(failed(why));
    };
    const verified = (): void => {
      if (trust.certificate !== null && !trust.certificate.equals(secured.getPeerCertificate().raw ?? Buffer.alloc(0))) {
        return fail("the server presented a certificate other than the one given to trust");
      }
      settle();
      resolve(secured);
    };
    // A server that does not serve TLS takes the handshake for a frame
    // too large to be a greeting, and closes.
    const hint = "the server closed the connection, as one that does not serve TLS does";
    const refused = (e: NodeJS.ErrnoException): void => fail(e.code === "ECONNRESET" ? `${e.message}: ${hint}` : e.message);
    const closed = (): void => fail(hint);
    const timer = setTimeout(() => fail("no answer in time"), Math.min(config.connectTimeout * 1000, LONGEST_TIMER_MS));
    secured.once("secureConnect", verified);
    secured.once("error", refused);
    secured.once("close", closed);
  });
}

/**
 * A socket to the server `config` names, connected, and over TLS if it
 * asks for that; `context` is what `tlsContext` made of `config.tls`.
 */
export async function dial(config: Config, context?: SecureContext): Promise<Stream> {
  const where = address(config);
  if (config.socket != null && process.platform === "win32") throw new DbError(ErrorCode.Connection, "this system has no Unix domain sockets: connect by host and port");
  if (config.tls) context ??= tlsContext(config.tls);
  const plain = await new Promise<net.Socket>((resolve, reject) => {
    const socket = config.socket != null ? net.connect({ path: config.socket }) : net.connect({ host: config.host.replace(/^\[|\]$/g, ""), port: config.port });
    const timer = setTimeout(() => {
      socket.destroy();
      reject(new DbError(ErrorCode.Connection, `timed out connecting to the database at ${where}`));
    }, Math.min(config.connectTimeout * 1000, LONGEST_TIMER_MS));
    socket.once("connect", () => {
      clearTimeout(timer);
      socket.removeAllListeners("error");
      resolve(socket);
    });
    socket.once("error", (e) => {
      clearTimeout(timer);
      reject(new DbError(ErrorCode.Connection, `cannot reach the database at ${where}: ${e.message}`));
    });
  });
  // Requests are small and each waits for its answer: never delay one
  // to batch it with the next.
  if (config.socket == null) plain.setNoDelay(true);
  // Nothing is sent before the server is known to be the server: the
  // greeting carries the password.
  return config.tls ? await secure(plain, config, config.tls, context!) : plain;
}
