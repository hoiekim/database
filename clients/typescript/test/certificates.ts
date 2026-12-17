// Certificates made with `openssl` at test time, for the cases of
// verification the fixtures of `protocol/fixtures/tls` do not hold.

import { execFileSync } from "node:child_process";
import { X509Certificate, createPrivateKey, sign } from "node:crypto";
import { copyFileSync, existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

/** Why the tests that make certificates cannot run here, or nothing if they can. */
export function noOpenssl(): string | false {
  try {
    execFileSync("openssl", ["version"], { stdio: "pipe" });
    return false;
  } catch {
    return "no openssl to make the certificates with";
  }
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
    const signer = by === name ? ["-key", `${key}.key`] : ["-CA", `${by}.pem`, "-CAkey", `${this.keyOf(by)}.key`];
    this.openssl("x509", "-req", "-in", `${name}.csr`, ...signer, ...(how.signing ?? []), "-set_serial", String(how.serial ?? this.serials++), "-days", String(how.days ?? 3650), "-extfile", `${name}.ext`, "-out", `${name}.pem`);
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

  /**
   * Signs `<name>.pem` again with the key of `by` and SHA-256, what is
   * signed changed by `edit` (given its content), and its signature's
   * algorithm `algorithm` where given.
   */
  private resign(name: string, by: string, edit: (signed: Buffer) => Buffer, algorithm?: Buffer): void {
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
    const signature = sign("sha256", tbs, createPrivateKey(readFileSync(this.path(`${this.keyOf(by)}.key`))));
    const certificate = wrap(0x30, Buffer.concat([tbs, algorithm ?? der.subarray(end, element(end)[1]), wrap(0x03, Buffer.concat([Buffer.from([0]), signature]))]));
    writeFileSync(this.path(`${name}.pem`), `-----BEGIN CERTIFICATE-----\n${certificate.toString("base64").match(/.{1,64}/g)!.join("\n")}\n-----END CERTIFICATE-----\n`);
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
