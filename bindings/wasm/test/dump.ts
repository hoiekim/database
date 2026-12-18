// A dump, as `database dump` writes one (engine/src/dump.rs), made here:
// the module dumps nothing (a dump is a server's, streamed to a
// connection), and a restore is to be given one. One database of one
// table, `accounts` (`id` and `balance`, both of type int, keyed by `id`),
// with the rows given.

import { crc32 } from "../lib/opfs.js";

class Writer {
  readonly bytes: number[] = [];

  u8(v: number): this {
    this.bytes.push(v);
    return this;
  }

  varint(v: number): this {
    while (v >= 0x80) {
      this.bytes.push((v & 0x7f) | 0x80);
      v = Math.floor(v / 128);
    }
    this.bytes.push(v);
    return this;
  }

  zigzag(v: number): this {
    return this.varint(v < 0 ? -2 * v - 1 : 2 * v);
  }

  str(v: string): this {
    const bytes = new TextEncoder().encode(v);
    this.varint(bytes.length);
    this.bytes.push(...bytes);
    return this;
  }

  /** A column of type int, not null, with no default. */
  intColumn(name: string): this {
    return this.str(name).u8(2).u8(0).u8(0).u8(0);
  }
}

const DATABASE = 1;
const TABLE = 2;
const ROWS = 3;
const CLOSE = 4;
const END = 5;
const TAG_INT = 3;

/** The dump of the database `name` whose accounts are `rows`, `[id, balance]` each. */
export function dump(name: string, rows: [number, number][]): Uint8Array {
  const out: number[] = [...new TextEncoder().encode("DBDUMP01")];
  const record = (kind: number, payload: Writer): void => {
    const body = new Uint8Array([kind, ...payload.bytes]);
    const sums = new DataView(new ArrayBuffer(8));
    sums.setUint32(0, payload.bytes.length, true);
    sums.setUint32(4, crc32(body), true);
    out.push(kind, ...new Uint8Array(sums.buffer, 0, 4), ...payload.bytes, ...new Uint8Array(sums.buffer, 4, 4));
  };
  // The database, with no note: no password.
  record(DATABASE, new Writer().str(name).varint(0));
  // The table: its columns, its key, and no indexes, foreign keys or
  // checks; kept across restarts; no numbering columns.
  record(TABLE, new Writer().str("accounts").varint(2).intColumn("id").intColumn("balance").varint(1).str("id").varint(0).varint(0).varint(0).u8(0).varint(0));
  if (rows.length > 0) {
    const batch = new Writer().str("accounts").varint(rows.length);
    for (const [id, balance] of rows) batch.u8(TAG_INT).zigzag(id).u8(TAG_INT).zigzag(balance);
    record(ROWS, batch);
  }
  record(CLOSE, new Writer().varint(rows.length));
  record(END, new Writer().varint(1));
  return new Uint8Array(out);
}
