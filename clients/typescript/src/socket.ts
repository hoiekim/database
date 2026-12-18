// The socket a connection to a server is, under Node: `node:net`, and
// `node:tls` over it when the client asks for TLS. Imported as `#socket`
// (package.json): where the package is built for a browser,
// `socket-browser.ts` stands in for this file, since a browser has no
// sockets and a client there connects only to a database held in its own
// page (a `Connector`).

import { X509Certificate, createHash } from "node:crypto";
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

/** Where each element within the content of the element at `at` begins. */
function within(der: Buffer, at: number): number[] {
  const found: number[] = [];
  const { content, end } = element(der, at);
  for (let inner = content; inner < end; inner = element(der, inner).end) found.push(inner);
  return found;
}

/** The dotted form of the object identifier at `at`. */
function oid(der: Buffer, at: number): string {
  const { content, end } = element(der, at);
  const arcs: number[] = [];
  for (let i = content, arc = 0; i < end; i++) {
    arc = arc * 128 + (der[i]! & 0x7f);
    if ((der[i]! & 0x80) === 0) {
      arcs.push(arc);
      arc = 0;
    }
  }
  const first = arcs.shift()!;
  const top = Math.min(Math.floor(first / 40), 2);
  return [top, first - top * 40, ...arcs].join(".");
}

/** What of a certificate is read here, beyond what `X509Certificate` reads. */
interface Read {
  der: Buffer;
  /** Its version: 1 where it names none, else the one it names plus one, as said (0 where that is more than a byte). */
  version: number;
  /** The content of the AlgorithmIdentifier of its signature, in hex. */
  algorithm: string;
  issuer: Buffer;
  subject: Buffer;
  /** Its subjectPublicKeyInfo, whole. */
  spki: Buffer;
  /** Its public key's bits, as its subjectPublicKeyInfo holds them. */
  key: Buffer;
  /** Its extensions by object identifier: whether each is critical, and where its value's content begins in `der`. */
  extensions: Map<string, { critical: boolean; value: number }>;
  /** Whether its basicConstraints say it is an authority's (cA), whatever the uses of its key. */
  authority: boolean;
}

function read(certificate: X509Certificate): Read {
  const der = certificate.raw;
  const [tbs, signature] = within(der, 0) as [number, number];
  const fields = within(der, tbs);
  // The version, where there is one, then the serial, the signature's
  // algorithm, the issuer, the dates, the subject and the key, then what
  // is optional.
  let version = 1;
  if (der[fields[0]!] === 0xa0) {
    const number = element(der, element(der, fields.shift()!).content);
    version = number.end - number.content === 1 ? der[number.content]! + 1 : 0;
  }
  const [, , issuer, , subject, publicKey, ...optional] = fields as [number, number, number, number, number, number, ...number[]];
  const extensions = new Map<string, { critical: boolean; value: number }>();
  for (const at of optional.filter((at) => der[at] === 0xa3)) {
    for (const extension of within(der, element(der, at).content)) {
      const [id, ...rest] = within(der, extension) as [number, ...number[]];
      const critical = rest.length === 2 && der[element(der, rest[0]!).content] !== 0;
      extensions.set(oid(der, id), { critical, value: element(der, rest[rest.length - 1]!).content });
    }
  }
  const constraints = extensions.get("2.5.29.19");
  const cA = constraints === undefined ? undefined : within(der, constraints.value)[0];
  const bits = element(der, within(der, publicKey)[1]!);
  const algorithm = element(der, signature);
  return {
    der,
    version,
    algorithm: der.subarray(algorithm.content, algorithm.end).toString("hex"),
    issuer: der.subarray(issuer, element(der, issuer).end),
    subject: der.subarray(subject, element(der, subject).end),
    spki: der.subarray(publicKey, element(der, publicKey).end),
    key: der.subarray(bits.content + 1, bits.end),
    extensions,
    authority: cA !== undefined && der[cA] === 0x01 && der[element(der, cA).content] !== 0,
  };
}

/**
 * Whether a certificate signed itself, as the Rust client takes one of
 * tls_ca for its own authority: its issuer is its subject, byte for byte,
 * and its own key made its signature. Not what the uses of its key say:
 * an authority is not asked them.
 */
function selfSigned(certificate: X509Certificate): boolean {
  const { issuer, subject } = read(certificate);
  return issuer.equals(subject) && certificate.verify(certificate.publicKey);
}

/**
 * The algorithms a certificate below the authority may be signed with,
 * as the Rust client (webpki, with ring) takes them: the content of each
 * AlgorithmIdentifier, byte for byte. RSA with SHA-256, -384 or -512, its
 * parameters NULL or left out; RSA-PSS with the same hash for the mask
 * and a salt as long as the hash; ECDSA with SHA-256 or SHA-384; Ed25519.
 */
const SIGNED_WITH = new Set([
  ...["0b", "0c", "0d"].flatMap((rsa) => [`06092a864886f70d0101${rsa}0500`, `06092a864886f70d0101${rsa}`]),
  ...[
    ["01", "20"],
    ["02", "30"],
    ["03", "40"],
  ].map(([sha, salt]) => `06092a864886f70d01010a3034a00f300d06096086480165030402${sha}0500a11c301a06092a864886f70d010108300d06096086480165030402${sha}0500a2030201${salt}`),
  "06082a8648ce3d040302",
  "06082a8648ce3d040303",
  "06032b6570",
]);

/** The extensions a certificate below the authority may mark critical, as webpki reads them. */
const CRITICAL = new Set(["2.5.29.15", "2.5.29.17", "2.5.29.19", "2.5.29.30", "2.5.29.31", "2.5.29.37"]);

const SERVING = "1.3.6.1.5.5.7.3.1";

/**
 * The SHA-256 of each subjectPublicKeyInfo webpki distrusts wherever it is
 * in a path, the authority's included: those of eMudhra's G3 TLS and code
 * signing authorities (webpki's DISTRUSTED_SPKIS).
 */
const DISTRUSTED = new Set([
  "ebed6475c2c2d80fcb199f3fe8dd6e6b3ce60b77eb15d4e42c3dec0c6f5b5105",
  "49dd353dc2b919a3770645117d0e60c16115e7d1bc259eefe734b00ea434fe5f",
  "e0254c7fcdc265e2f0f8a428dabb75ab4ae039b4872d62f5ee57f0877d5a8a41",
  "5c0660a2b164910d8ff589c18e14552e9e0ec237dcefe2cb736d41a4811f81a0",
  "ec4ffa1ad0ac88081314b7aaffef6a91f97cd57291bb5ba686c5415f5eb4f6b6",
  "92c063d67e8f14db71d288e11266ffdaf69cbf115f7bab14f3bc2f68d25e0e30",
  "43bffa19d6ef651451f6841e019931e96f6f2eaeff28ab4b6f1ce4576de2717b",
  "63ecefee431d49523bc1136c4e72d0206a477086caf606cd5cf025686c109cf8",
]);

/** The most certificates webpki takes between the server's and the authority. */
const INTERMEDIATES = 6;

/**
 * Why a key cannot verify a signature as the Rust client (webpki, with
 * ring) verifies it, or nothing if it can: RSA of 2048 to 8192 bits with
 * an odd exponent of 3 to 2^33-1, both written as DER writes a
 * non-negative integer (no needless leading zero, never negative), EC on
 * P-256 or P-384 with its point uncompressed, or Ed25519.
 */
function unusable(certificate: X509Certificate, key: Buffer): string | undefined {
  const type = certificate.publicKey.asymmetricKeyType;
  const details = certificate.publicKey.asymmetricKeyDetails ?? {};
  if (type === "rsa" && details.modulusLength! >= 2048 && details.modulusLength! <= 8192) {
    const exponent = details.publicExponent!;
    const unwritten = within(key, 0).some((at) => {
      const { content, end } = element(key, at);
      return end === content || key[content]! >= 0x80 || (key[content] === 0 && end - content > 1 && key[content + 1]! < 0x80);
    });
    if (unwritten) return "an RSA key whose modulus or exponent is not written as DER writes a non-negative integer";
    return exponent % 2n === 1n && exponent >= 3n && exponent < 2n ** 33n ? undefined : `an RSA key of exponent ${exponent}, where only an odd one of 3 to 2^33-1 is`;
  }
  if (type === "ec" && (details.namedCurve === "prime256v1" || details.namedCurve === "secp384r1")) {
    return key[0] === 0x04 && key.length === (details.namedCurve === "prime256v1" ? 65 : 97) ? undefined : "an EC key whose point is not uncompressed, where only an uncompressed one is";
  }
  if (type === "ed25519") return undefined;
  const what = type === "rsa" ? `an RSA key of ${details.modulusLength} bits` : type === "ec" ? `an EC key on ${details.namedCurve}` : `a key of type ${type}`;
  return `${what}, where only RSA of 2048 to 8192 bits, EC on P-256 or P-384, and Ed25519 are`;
}

/**
 * Why the path from the server's certificate up to the authority that
 * vouches for it is not one the Rust client (webpki) verifies, or nothing
 * if it is. OpenSSL has verified it (dates, signatures, path lengths, and
 * that each certificate above the server's is an authority), and what it
 * allows beyond webpki is asked here: no more than `INTERMEDIATES`
 * between the server's and the authority; and of each certificate below
 * the authority, and of the server's own where it is its own authority:
 * of version 3; signed with an algorithm of `SIGNED_WITH`; no extension
 * critical but those of `CRITICAL`; serving itself among the uses of its
 * key, where it names them (neither any use nor Server Gated Cryptography
 * stands for it); the server's own not an authority's by its
 * basicConstraints, whatever the uses of its key. Every key of the path,
 * the authority's too, is one webpki verifies with, and none one it
 * distrusts (`DISTRUSTED`). The authority is not
 * asked its own extensions, unless it is the server's own: webpki holds
 * that one to the names it constrains, which nothing here would, so it
 * is refused if it constrains any.
 */
export function unlike(path: X509Certificate[]): string | undefined {
  const anchor = path.length - 1;
  if (anchor - 1 > INTERMEDIATES) return `the server's chain has ${anchor - 1} certificates between its own and the authority, where at most ${INTERMEDIATES} are taken`;
  for (const [at, certificate] of path.entries()) {
    const which = at === 0 ? "the server's certificate" : `the certificate of ${certificate.subject.split("\n").join(", ")} in the server's chain`;
    const { der, version, algorithm, spki, key, extensions, authority } = read(certificate);
    const unfit = unusable(certificate, key);
    if (unfit !== undefined) return `${which} has ${unfit}`;
    if (DISTRUSTED.has(createHash("sha256").update(spki).digest("hex"))) return `${which} has a key webpki distrusts`;
    if (at === anchor && at > 0) break;
    if (version !== 3) return `${which} is of version ${version}, where only version 3 is taken`;
    if (!SIGNED_WITH.has(algorithm)) return `${which} is signed with an algorithm the client does not verify`;
    for (const [id, { critical }] of extensions) if (critical && !CRITICAL.has(id)) return `${which} has a critical extension the client does not know, ${id}`;
    const uses = extensions.get("2.5.29.37");
    if (uses !== undefined && !within(der, uses.value).some((use) => oid(der, use) === SERVING)) return `${which} is not for serving: the uses of its key do not name it`;
    if (at === 0 && authority) return `${which} is an authority's`;
    if (at === anchor && extensions.has("2.5.29.30")) return `${which} is its own authority, and constrains the names it is for`;
  }
  return undefined;
}

/**
 * The path from the server's certificate up to the authority that vouches
 * for it, or why there is none. With tls_ca, up to the first certificate
 * of the chain that the file holds, or that one of the file issued, the
 * server's own being one only if it signed itself: Node, told to trust a
 * certificate by itself, takes the server's own for verified when the
 * file holds it, where the Rust client still asks for its issuer. With
 * the system's authorities, the whole chain, which Node ends at the one
 * that vouched for it.
 */
function anchored(chain: X509Certificate[], authorities: X509Certificate[] | null): X509Certificate[] | string {
  if (chain[0] === undefined) return "the server presented no certificate";
  if (authorities === null) return chain;
  for (const [at, certificate] of chain.entries()) {
    if (authorities.some((authority) => authority.raw.equals(certificate.raw)) && (at > 0 || selfSigned(certificate))) return chain.slice(0, at + 1);
    const issuer = authorities.find((authority) => !authority.raw.equals(certificate.raw) && issued(certificate, authority));
    if (issuer !== undefined) return [...chain.slice(0, at + 1), issuer];
  }
  return authorities.some((authority) => authority.raw.equals(chain[0]!.raw)) ? "the server's own certificate is no authority: none of the file issued it" : "no certificate of the file vouches for the server's";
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
      if (trust.certificate === null) {
        const path = anchored(presented(secured), trust.authorities);
        const unverified = typeof path === "string" ? path : unlike(path);
        if (unverified !== undefined) return fail(unverified);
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
