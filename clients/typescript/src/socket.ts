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
 * The certificates of a PEM file, in its order: only its CERTIFICATE
 * blocks are read, so the file may hold others too, such as
 * the key, as the Rust client reads it.
 */
function certificates(path: string, invalid: (what: string) => DbError): X509Certificate[] {
  const text = readFileSync(path, "latin1");
  const found: X509Certificate[] = [];
  for (const block of text.matchAll(/-----BEGIN CERTIFICATE-----([A-Za-z0-9+/=\s]*)-----END CERTIFICATE-----/g)) {
    try {
      found.push(new X509Certificate(Buffer.from(block[1]!.replace(/\s/g, ""), "base64")));
    } catch (e) {
      throw invalid(`${path}: ${e instanceof Error ? e.message : String(e)}`);
    }
  }
  if (found.length === 0) throw invalid(`${path} holds no certificate`);
  return found;
}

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
      // The one certificate the server may present, the file's first: no
      // authority, name or date is looked at, only that it is this
      // certificate and that the server holds its key, which the
      // handshake proves.
      const certificate = certificates(how.cert, invalid)[0]!.raw;
      return opaque({ context: tls.createSecureContext({ minVersion: "TLSv1.3" }), certificate, authorities: null });
    }
    if (how.ca === undefined) return opaque({ context: tls.createSecureContext({ minVersion: "TLSv1.3" }), certificate: null, authorities: null });
    const authorities = certificates(how.ca, invalid);
    // Authorities given here replace the ones Node trusts, and each is
    // one by itself: an intermediate is trusted without the root above it
    // (Node 22.9 and 20.18 on; an older Node ignores the option and
    // refuses a chain that ends at an intermediate).
    const ca = authorities.map((authority) => authority.toString());
    return opaque({ context: tls.createSecureContext({ minVersion: "TLSv1.3", ca, allowPartialTrustChain: true }), certificate: null, authorities });
  } catch (e) {
    throw e instanceof DbError ? e : invalid(e instanceof Error ? e.message : String(e));
  }
}

/**
 * What a connection is verified against: the authorities in `context`
 * (`authorities` being those of tls_ca), or, when `certificate` is given,
 * that certificate alone.
 */
interface Trust {
  context: tls.SecureContext;
  certificate: Buffer | null;
  authorities: X509Certificate[] | null;
}

/** The context as the rest of the client holds it, unnamed. */
function opaque(trust: Trust): SecureContext {
  return trust as unknown as SecureContext;
}

/**
 * Why a certificate verified against authorities is not for `name`, or
 * nothing if it is: only its subjectAltName names and addresses count,
 * never its subject's common name; a `*` is the whole leftmost label and
 * stands for exactly one label, and is never for an address. As the
 * Rust client (webpki) reads a certificate.
 */
function notFor(name: string, raw: Buffer): string | undefined {
  const certificate = new X509Certificate(raw);
  const matched = net.isIP(name)
    ? certificate.checkIP(name)
    : certificate.checkHost(name, { subject: "never", wildcards: true, partialWildcards: false, multiLabelWildcards: false, singleLabelSubdomains: false });
  return matched === undefined ? `the server's certificate is not for ${name}: only the names and addresses of its subjectAltName are` : undefined;
}

/** Whether `issuer` issued `certificate`: its name, and its key's signature. */
function issued(certificate: X509Certificate, issuer: X509Certificate): boolean {
  return certificate.checkIssued(issuer) && certificate.verify(issuer.publicKey);
}

/**
 * The DER element at `at` of `der`: where its content begins and where it
 * ends. Only what a certificate that parsed is made of is read.
 */
function element(der: Buffer, at: number): { content: number; end: number } {
  let length = der[at + 1]!;
  let content = at + 2;
  if (length & 0x80) {
    const bytes = length & 0x7f;
    length = 0;
    for (let i = 0; i < bytes; i++) length = length * 256 + der[content++]!;
  }
  return { content, end: content + length };
}

/**
 * Whether a certificate signed itself, as the Rust client takes one of
 * tls_ca for its own authority: its issuer is its subject, byte for byte,
 * and its own key made its signature. Not what the uses of its key say:
 * an authority is not asked them.
 */
function selfSigned(certificate: X509Certificate): boolean {
  const der = certificate.raw;
  const tbs = element(der, element(der, 0).content);
  let at = tbs.content;
  // The version, where there is one, then the serial and the signature's algorithm.
  if (der[at] === 0xa0) at = element(der, at).end;
  at = element(der, element(der, at).end).end;
  const issuer = der.subarray(at, (at = element(der, at).end));
  at = element(der, at).end;
  const subject = der.subarray(at, element(der, at).end);
  return issuer.equals(subject) && certificate.verify(certificate.publicKey);
}

/**
 * Why a chain the authorities of tls_ca verified is not one, or nothing
 * if it is. Each certificate of the file is trusted only as the issuer
 * of one in the chain: Node, told to trust a certificate by itself,
 * takes the server's own for verified when the file holds it, where the
 * Rust client still asks for its issuer.
 */
function unanchored(chain: X509Certificate[], authorities: X509Certificate[]): string | undefined {
  const leaf = chain[0];
  if (leaf === undefined) return "the server presented no certificate";
  if (!authorities.some((authority) => authority.raw.equals(leaf.raw))) return undefined;
  // The server's own certificate is in the file: it is verified only if
  // it signed itself, or an authority of the file issued it, or one the
  // server presented above it that one issued.
  if (selfSigned(leaf)) return undefined;
  let current = leaf;
  for (const seen = new Set<X509Certificate>([leaf]); ; ) {
    if (authorities.some((authority) => issued(current, authority))) return undefined;
    const above = chain.find((candidate) => !seen.has(candidate) && issued(current, candidate));
    if (above === undefined) return "the server's own certificate is no authority: none of the file issued it";
    seen.add(above);
    current = above;
  }
}

/** The certificates the server presented, its own first, as Node links them. */
function presented(socket: tls.TLSSocket): X509Certificate[] {
  const chain: X509Certificate[] = [];
  // A certificate that issued itself is its own issuer here.
  for (let at: tls.DetailedPeerCertificate | undefined = socket.getPeerCertificate(true); at?.raw; at = at.issuerCertificate) {
    const raw = at.raw;
    if (chain.some((certificate) => certificate.raw.equals(raw))) break;
    chain.push(new X509Certificate(raw));
  }
  return chain;
}

/**
 * The name the server's certificate is verified for: `tls_name`, or the
 * host. An empty one (no host, or `[]`) is no name a certificate can be
 * for, and is refused before anything is dialed, as the Rust client
 * refuses it, whatever is trusted.
 */
function serverName(config: Config, how: Tls): string {
  const name = how.name ?? config.host.replace(/^\[|\]$/g, "");
  if (name === "") throw new DbError(ErrorCode.Connection, `TLS cannot be set up: ${JSON.stringify(name)} is not a name a certificate can be for`);
  return name;
}

/** The handshake, over a connection just opened, for `name`. Resolves once the server's certificate and its name are verified. */
function secure(socket: net.Socket, config: Config, name: string, context: SecureContext): Promise<tls.TLSSocket> {
  const where = address(config);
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
      // Node's own check takes a subject's common name, and a wildcard
      // within a label; a certificate given to trust is for any name.
      checkServerIdentity: (_host: string, certificate: tls.PeerCertificate) => {
        if (trust.certificate !== null) return undefined;
        const why = notFor(name, certificate.raw);
        return why === undefined ? undefined : new Error(why);
      },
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
      const unverified = trust.authorities !== null ? unanchored(presented(secured), trust.authorities) : undefined;
      if (unverified !== undefined) return fail(unverified);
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
  // The files are read first, then the name looked at, as the Rust
  // client does: both before anything is dialed.
  if (config.tls) context ??= tlsContext(config.tls);
  const name = config.tls ? serverName(config, config.tls) : undefined;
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
  return name !== undefined ? await secure(plain, config, name, context!) : plain;
}
