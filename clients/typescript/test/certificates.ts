// Certificates made with `openssl` at test time, for the cases of
// verification the fixtures of `protocol/fixtures/tls` do not hold.

import { execFileSync } from "node:child_process";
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
    if (!existsSync(this.path(`${key}.key`))) this.openssl("genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256", "-out", `${key}.key`);
    this.openssl("req", "-new", "-key", `${key}.key`, "-subj", how.subject, "-out", `${name}.csr`);
    writeFileSync(this.path(`${name}.ext`), `${(how.extensions ?? []).join("\n")}\n`);
    const signer = by === name ? ["-key", `${key}.key`] : ["-CA", `${by}.pem`, "-CAkey", `${this.keyOf(by)}.key`];
    this.openssl("x509", "-req", "-in", `${name}.csr`, ...signer, "-set_serial", String(how.serial ?? this.serials++), "-days", String(how.days ?? 3650), "-extfile", `${name}.ext`, "-out", `${name}.pem`);
    writeFileSync(this.path(`${name}.keyname`), key);
    return this.path(`${name}.pem`);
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
