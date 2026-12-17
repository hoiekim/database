// `serial` over a transport that begins serial transactions, scripted
// here: what reaches the caller when `work` throws and the rollback that
// follows fails. The rollback waits for what `work` read to reach the
// disk; if that fails, the caller is told so, and not what `work` made of
// commits that may never have been.

import assert from "node:assert/strict";
import { test } from "node:test";

import { Client, DbError, ErrorCode, type Transport, config } from "../src/index.js";
import { load, unhex } from "./describe.js";

const vectors = new Map(load().vectors.map((v) => [v.name, v]));

/** The frame of a response of the golden vectors, its length first. */
function answer(name: string): Uint8Array {
  const payload = unhex(vectors.get(name)!.hex);
  const frame = new Uint8Array(4 + payload.length);
  new DataView(frame.buffer).setUint32(0, payload.length, true);
  frame.set(payload, 4);
  return frame;
}

/** The tag of the request in `frame`: after its length and its `timeout_ms`. */
function tag(frame: Uint8Array): number {
  let at = 4;
  while (frame[at]! & 0x80) at++;
  return frame[at + 1]!;
}

const HELLO = 1;
const ROLLBACK = 5;

/**
 * A client of one connection, which begins serial transactions and
 * answers a rollback with `rollback`, a response of the golden vectors;
 * the tags of the requests it is sent, and "serial" for each serial
 * transaction begun, go to `asked`.
 */
async function scripted(rollback: string, asked: (number | "serial")[]): Promise<Client> {
  const transport: Transport = {
    call: async (frame) => {
      const kind = tag(frame);
      asked.push(kind);
      if (kind === HELLO) return answer("response.hello");
      return answer(kind === ROLLBACK ? rollback : "response.ok");
    },
    beginSerial: async () => {
      asked.push("serial");
      return answer("response.ok");
    },
    close: () => {},
  };
  return Client.connect({ ...config("", 0, "test", ""), poolSize: 1 }, () => transport);
}

test("serial gives the rollback's error, not work's, when the rollback after work fails", async () => {
  const asked: (number | "serial")[] = [];
  const db = await scripted("response.error.Io", asked);
  try {
    const failed = await db.serial(async () => {
      throw new Error("insufficient funds");
    }).then(
      () => assert.fail("it did not fail"),
      (e: unknown) => e,
    );
    assert.ok(failed instanceof DbError, String(failed));
    assert.equal(failed.code, ErrorCode.Io, failed.message);
    assert.deepEqual(asked.slice(-2), ["serial", ROLLBACK]);
  } finally {
    db.close();
  }
});

test("serial gives work's error when the rollback after it is answered", async () => {
  const asked: (number | "serial")[] = [];
  const db = await scripted("response.ok", asked);
  try {
    await assert.rejects(
      db.serial(async () => {
        throw new Error("insufficient funds");
      }),
      /insufficient funds/,
    );
    assert.deepEqual(asked.slice(-2), ["serial", ROLLBACK]);
  } finally {
    db.close();
  }
});
