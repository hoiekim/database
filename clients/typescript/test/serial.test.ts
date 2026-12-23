// `serial` over a transport that begins serial transactions, scripted
// here: what reaches the caller when `work` throws and the rollback that
// follows fails. The rollback waits for what `work` read to reach the
// disk; if that fails, the caller is told so, and not what `work` made of
// commits that may never have been.
//
// And `transaction` over a transport that answers as a sharded database
// answers a transaction on two of its shards: the run as the only writer
// is refused, and the runs after it are beside the others.

import assert from "node:assert/strict";
import { test } from "node:test";

import { Client, DbError, ErrorCode, Query, type Transaction, type Transport, config } from "../src/index.js";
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

/** Where the request in `frame` begins: after its length and its `timeout_ms`. */
function start(frame: Uint8Array): number {
  let at = 4;
  while (frame[at]! & 0x80) at++;
  return at + 1;
}

/** The tag of the request in `frame`. */
function tag(frame: Uint8Array): number {
  return frame[start(frame)]!;
}

const HELLO = 1;
const COMMIT = 4;
const ROLLBACK = 5;
const BEGIN_WITH = 20;
/** The kind of a transaction that is the only writer, which follows the tag of a `begin_with`. */
const EXCLUSIVE = 1;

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

test("a transaction refused as the only writer because it spans shards is run beside the others, 24 runs in all", async () => {
  for (const refusedAt of ["statement", "commit", "statement, which the work answers with an error of its own"]) {
    const begun: string[] = [];
    // Whether the transaction the connection is in is the only writer.
    let only = false;
    const transport: Transport = {
      call: async (frame) => {
        const kind = tag(frame);
        if (kind === HELLO) return answer("response.hello");
        if (kind === BEGIN_WITH) {
          only = frame[start(frame) + 1] === EXCLUSIVE;
          begun.push(only ? "only writer" : "beside");
          return answer(only && refusedAt !== "commit" ? "response.error.SeveralShards" : "response.rows.empty");
        }
        // One beside the others conflicts every time.
        if (kind === COMMIT) return answer(only ? "response.error.SeveralShards" : "response.error.Conflict");
        return answer("response.ok");
      },
      close: () => {},
    };
    const db = await Client.connect({ ...config("", 0, "test", ""), poolSize: 1 }, () => transport);
    try {
      const work = (tx: Transaction) =>
        refusedAt.endsWith("of its own")
          ? tx.query(Query.table("t").planned()).catch((e: unknown) => {
              throw new Error("the work could not read", { cause: e });
            })
          : tx.query(Query.table("t").planned());
      const failed = await db.transaction(work).then(
        () => assert.fail("it did not fail"),
        (e: unknown) => e,
      );
      assert.ok(failed instanceof DbError, String(failed));
      assert.equal(failed.code, ErrorCode.Conflict, failed.message);
      // The two runs of the setting, the run as the only writer, and 21 more.
      assert.deepEqual(begun, ["beside", "beside", "only writer", ...Array<string>(21).fill("beside")], refusedAt);
    } finally {
      db.close();
    }
  }
});
