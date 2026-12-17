// Certificates made with `openssl` at test time, for the cases of
// verification the fixtures of `protocol/fixtures/tls` do not hold.

import { execFileSync } from "node:child_process";
import { X509Certificate, createHash, createPrivateKey, generatePrimeSync, sign } from "node:crypto";
import { copyFileSync, existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

/**
 * Why the tests that make certificates cannot run here, or nothing if they
 * can: they take OpenSSL 3 or later, which LibreSSL (macOS's `openssl`) and
 * OpenSSL 1 are not.
 */
export function noOpenssl(): string | false {
  let version: string;
  try {
    version = execFileSync("openssl", ["version"], { stdio: "pipe", encoding: "utf8" });
  } catch {
    return "no openssl to make the certificates with";
  }
  return /^OpenSSL [3-9]\./.test(version) ? false : `the certificates are made with OpenSSL 3 or later, not ${version.trim()}`;
}

/** How one certificate is made. */
export interface Made {
  /** Its subject, as `openssl req -subj` takes it. */
  subject: string;
  /** The lines of its extensions, as `openssl x509 -extfile` takes them. */
  extensions?: string[];
  /** The name of the certificate made before that signs it; itself when left out. */
  by?: string;
  /** The name of its key (`<key>.key`, made if it is not there yet); its own name when left out. */
  key?: string;
  serial?: number;
  /** How long it is valid from now; -1 for a certificate that expired a day ago. */
  days?: number;
  /** How its key is made, where it is not made yet, as `openssl genpkey` takes it; an EC key on P-256 when left out. */
  keyType?: string[];
  /** How it is signed, as `openssl x509` takes it (`-sha1`, `-sigopt ...`); SHA-256 when left out. */
  signing?: string[];
  /** How the point of its EC key is written, where its key is made here and not uncompressed. */
  point?: "compressed" | "hybrid";
}

/** The extensions of a server's certificate for `localhost` and `127.0.0.1`. */
export const SERVER = ["subjectAltName=DNS:localhost,IP:127.0.0.1", "basicConstraints=CA:FALSE", "extendedKeyUsage=serverAuth"];
/** The extensions of an authority. */
export const AUTHORITY = ["basicConstraints=critical,CA:TRUE", "keyUsage=critical,keyCertSign,cRLSign"];

/** A directory of certificates, each `<name>.pem` with its key `<key>.key`. */
export class Certificates {
  readonly dir = mkdtempSync(join(tmpdir(), "database-typescript-certificates-"));
  private serials = 1;

  private openssl(...args: string[]): void {
    execFileSync("openssl", args, { cwd: this.dir, stdio: "pipe" });
  }

  /** Whether `<name>.pem` is of version 1. */
  private ofVersion1(name: string): boolean {
    return execFileSync("openssl", ["x509", "-in", `${name}.pem`, "-noout", "-text"], { cwd: this.dir, encoding: "utf8" }).includes("Version: 1 (0x0)");
  }

  /** The full path of a file here. */
  path(file: string): string {
    return join(this.dir, file);
  }

  /** Makes `<name>.pem`; returns its path. */
  make(name: string, how: Made): string {
    const key = how.key ?? name;
    const by = how.by ?? name;
    if (!existsSync(this.path(`${key}.key`))) {
      this.openssl("genpkey", ...(how.keyType ?? ["-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256"]), "-out", `${key}.key`);
      if (how.point !== undefined) this.openssl("ec", "-in", `${key}.key`, "-conv_form", how.point, "-out", `${key}.key`);
    }
    this.openssl("req", "-new", "-key", `${key}.key`, "-subj", how.subject, "-out", `${name}.csr`);
    writeFileSync(this.path(`${name}.ext`), `${(how.extensions ?? []).join("\n")}\n`);
    const serial = how.serial ?? this.serials++;
    if ((how.days ?? 3650) < 0) {
      if (how.signing !== undefined) throw new Error(`${name}: an expired certificate is signed with SHA-256 only`);
      this.expired(name, key, by, serial);
    } else {
      const signer = by === name ? ["-key", `${key}.key`] : ["-CA", `${by}.pem`, "-CAkey", `${this.keyOf(by)}.key`];
      this.openssl("x509", "-req", "-in", `${name}.csr`, ...signer, ...(how.signing ?? []), "-set_serial", String(serial), "-days", String(how.days ?? 3650), "-extfile", `${name}.ext`, "-out", `${name}.pem`);
      if ((how.extensions ?? []).length === 0 && !this.ofVersion1(name)) {
        // OpenSSL 3.2 and later make every certificate of `x509` one of
        // version 3, with key identifiers; `req -x509v1`, which they add,
        // makes one of version 1.
        writeFileSync(this.path("version-1.cnf"), "[req]\ndistinguished_name = dn\n[dn]\n");
        const issuer = by === name ? ["-key", `${key}.key`] : ["-CA", `${by}.pem`, "-CAkey", `${this.keyOf(by)}.key`];
        this.openssl("req", "-x509", "-x509v1", "-config", "version-1.cnf", "-in", `${name}.csr`, ...issuer, ...(how.signing ?? []), "-set_serial", String(serial), "-days", String(how.days ?? 3650), "-out", `${name}.pem`);
        if (!this.ofVersion1(name)) throw new Error(`${name} is not of version 1`);
      }
    }
    writeFileSync(this.path(`${name}.keyname`), key);
    return this.path(`${name}.pem`);
  }

  /**
   * Signs `<name>.pem` again, made signed by `by` with RSA and SHA-256,
   * with the NULL parameters of that algorithm left out, in what is signed
   * and beside it, as some issuers write it.
   */
  withoutParameters(name: string, by: string): void {
    const named = Buffer.from("300d06092a864886f70d01010b0500", "hex");
    const unnamed = Buffer.from("300b06092a864886f70d01010b", "hex");
    this.resign(name, by, (signed) => {
      const at = signed.indexOf(named);
      return Buffer.concat([signed.subarray(0, at), unnamed, signed.subarray(at + named.length)]);
    }, unnamed);
  }

  /**
   * Signs `<name>.pem` again, made signed by `by` with SHA-256, as of
   * `version` (1 or 2) with its extensions kept: what `openssl` makes of
   * no other version but 3 where there are extensions.
   */
  version(name: string, by: string, version: 1 | 2): void {
    const three = Buffer.from("a003020102", "hex");
    this.resign(name, by, (signed) => {
      if (!signed.subarray(0, three.length).equals(three)) throw new Error(`${name} is not of version 3`);
      return version === 1 ? signed.subarray(three.length) : Buffer.concat([Buffer.from("a003020101", "hex"), signed.subarray(three.length)]);
    });
  }

  /** Signs `<name>.pem` again with the key of `by` and SHA-256, its key `key` (a whole DER subjectPublicKeyInfo). */
  withKey(name: string, by: string, key: Buffer): void {
    const own = new X509Certificate(readFileSync(this.path(`${name}.pem`))).publicKey.export({ type: "spki", format: "der" });
    this.resign(name, by, (signed) => {
      const at = signed.indexOf(own);
      return Buffer.concat([signed.subarray(0, at), key, signed.subarray(at + own.length)]);
    });
  }

  /**
   * Signs `<name>.pem` again, as signed with RSA and SHA-256, by `signer`:
   * given what PKCS#1 v1.5 makes of the hash, the signature, or nothing
   * where it can make none. Returns whether it made one.
   */
  signedBy(name: string, signer: (encoded: bigint) => bigint | undefined): boolean {
    let signed = true;
    this.resign(name, "", (tbs) => tbs, undefined, (tbs) => {
      const hash = Buffer.concat([Buffer.from("3031300d060960864801650304020105000420", "hex"), createHash("sha256").update(tbs).digest()]);
      const signature = signer(BigInt(`0x0001${"ff".repeat(256 - 3 - hash.length)}00${hash.toString("hex")}`));
      signed = signature !== undefined;
      return Buffer.from((signature ?? 0n).toString(16).padStart(512, "0"), "hex");
    });
    return signed;
  }

  /**
   * Signs `<name>.pem` again with the key of `by` and SHA-256 (or by
   * `signer`), what is signed changed by `edit` (given its content), and
   * its signature's algorithm `algorithm` where given.
   */
  private resign(name: string, by: string, edit: (signed: Buffer) => Buffer, algorithm?: Buffer, signer?: (tbs: Buffer) => Buffer): void {
    const der = new X509Certificate(readFileSync(this.path(`${name}.pem`))).raw;
    /** Where the content of the element at `at` begins, and where it ends. */
    const element = (at: number): [number, number] => {
      const short = der[at + 1]!;
      if ((short & 0x80) === 0) return [at + 2, at + 2 + short];
      const bytes = short & 0x7f;
      return [at + 2 + bytes, at + 2 + bytes + der.readUIntBE(at + 2, bytes)];
    };
    const wrap = (tag: number, content: Buffer): Buffer => {
      const length = content.length < 0x80 ? Buffer.from([content.length]) : Buffer.from([0x82, content.length >> 8, content.length & 0xff]);
      return Buffer.concat([Buffer.from([tag]), length, content]);
    };
    const [content, end] = element(element(0)[0]);
    const tbs = wrap(0x30, edit(der.subarray(content, end)));
    const signature = signer?.(tbs) ?? sign("sha256", tbs, createPrivateKey(readFileSync(this.path(`${this.keyOf(by)}.key`))));
    const certificate = wrap(0x30, Buffer.concat([tbs, algorithm ?? der.subarray(end, element(end)[1]), wrap(0x03, Buffer.concat([Buffer.from([0]), signature]))]));
    writeFileSync(this.path(`${name}.pem`), `-----BEGIN CERTIFICATE-----\n${certificate.toString("base64").match(/.{1,64}/g)!.join("\n")}\n-----END CERTIFICATE-----\n`);
  }

  /**
   * Signs `<name>.csr` valid from two days ago to a day ago. `openssl x509`
   * takes `-days -1` in OpenSSL 3.0 but newer versions refuse it, and 3.0
   * takes no start date there; `openssl ca` takes both dates in each.
   */
  private expired(name: string, key: string, by: string, serial: number): void {
    const day = 24 * 60 * 60 * 1000;
    const date = (at: number): string => new Date(at).toISOString().replace(/[-:T]/g, "").slice(0, 14) + "Z";
    writeFileSync(this.path(`${name}.ca`), `[ca]\ndefault_ca = d\n[d]\ndatabase = ${name}.index\nserial = ${name}.serial\nnew_certs_dir = .\nunique_subject = no\npolicy = p\n[p]\ncommonName = optional\n`);
    writeFileSync(this.path(`${name}.index`), "");
    writeFileSync(this.path(`${name}.serial`), `${serial.toString(16).padStart(2, "0")}\n`);
    const signer = by === name ? ["-selfsign", "-keyfile", `${key}.key`] : ["-cert", `${by}.pem`, "-keyfile", `${this.keyOf(by)}.key`];
    const now = Date.now();
    this.openssl("ca", "-batch", "-notext", "-preserveDN", "-config", `${name}.ca`, "-in", `${name}.csr`, ...signer, "-md", "sha256", "-startdate", date(now - 2 * day), "-enddate", date(now - day), "-extfile", `${name}.ext`, "-out", `${name}.pem`);
  }

  private keyOf(name: string): string {
    return readFileSync(this.path(`${name}.keyname`), "latin1");
  }

  /**
   * A file of these certificates, one after another, named `<file>.pem`;
   * the key of the first beside it as `<file>.key`, so that a server can
   * serve it. Returns the path without its extension.
   */
  bundle(file: string, ...names: string[]): string {
    writeFileSync(this.path(`${file}.pem`), names.map((name) => readFileSync(this.path(`${name}.pem`), "latin1")).join(""));
    copyFileSync(this.path(`${this.keyOf(names[0]!)}.key`), this.path(`${file}.key`));
    return this.path(file);
  }

  remove(): void {
    rmSync(this.dir, { recursive: true, force: true });
  }
}

/** `base` to the power `exponent`, modulo `modulus`. */
function power(base: bigint, exponent: bigint, modulus: bigint): bigint {
  let result = 1n;
  for (base %= modulus; exponent > 0n; exponent >>= 1n, base = (base * base) % modulus) if (exponent & 1n) result = (result * base) % modulus;
  return result;
}

/** A DER INTEGER of `value`'s content as written (`written`, in hex) or as DER writes it. */
function integer(value: bigint, written?: string): string {
  let hex = value.toString(16);
  if (hex.length % 2) hex = `0${hex}`;
  if (parseInt(hex.slice(0, 2), 16) >= 0x80) hex = `00${hex}`;
  return der("02", written ?? hex);
}

function der(tag: string, hex: string): string {
  const length = hex.length / 2;
  const bytes = length < 0x80 ? [length] : length < 0x100 ? [0x81, length] : [0x82, length >> 8, length & 0xff];
  return `${tag}${Buffer.from(bytes).toString("hex")}${hex}`;
}

/**
 * An RSA modulus of 2048 bits whose two primes are known, each 3 modulo
 * 4 and sharing no factor with `odd` less one, so that keys of any odd
 * exponent dividing `odd`, or twice one, can sign: keys OpenSSL makes
 * none of.
 */
export class Factored {
  readonly primes: [bigint, bigint];
  readonly modulus: bigint;
  constructor(odd: bigint) {
    const prime = (): bigint => {
      for (;;) {
        const p = generatePrimeSync(1024, { bigint: true, add: 4n, rem: 3n });
        if (inverse(odd, p - 1n) !== undefined) return p;
      }
    };
    do this.primes = [prime(), prime()];
    while ((this.modulus = this.primes[0] * this.primes[1]) < 1n << 2047n);
  }

  /** Its subjectPublicKeyInfo with exponent `exponent`, written as `written` (the INTEGER's content, in hex) where given. */
  key(exponent: bigint, written?: string): Buffer {
    const rsa = der("30", integer(this.modulus) + integer(exponent, written));
    return Buffer.from(der("30", `300d06092a864886f70d0101010500${der("03", `00${rsa}`)}`), "hex");
  }

  /**
   * The signature of `encoded` for `exponent`: by each prime, its root
   * of the exponent's odd part, then its square root where the exponent is
   * even and there is one, joined; nothing where there is none.
   */
  sign(encoded: bigint, exponent: bigint): bigint | undefined {
    const squared = exponent % 2n === 0n;
    const roots: bigint[] = [];
    for (const p of this.primes) {
      let root = power(encoded, inverse(squared ? exponent / 2n : exponent, p - 1n)!, p);
      if (squared) {
        if (power(root, (p - 1n) / 2n, p) !== 1n) return undefined;
        root = power(root, (p + 1n) / 4n, p);
      }
      roots.push(root);
    }
    const [p, q] = this.primes;
    const [rp, rq] = roots as [bigint, bigint];
    return (rq + q * (((rp - rq) * inverse(q, p)!) % p + p)) % this.modulus;
  }
}

/** The inverse of `value` modulo `modulus`, or nothing where the two share a factor. */
function inverse(value: bigint, modulus: bigint): bigint | undefined {
  let [a, b, x, y] = [value % modulus, modulus, 1n, 0n];
  while (b !== 0n) {
    const quotient = a / b;
    [a, b, x, y] = [b, a - quotient * b, y, x - quotient * y];
  }
  return a === 1n ? ((x % modulus) + modulus) % modulus : undefined;
}
