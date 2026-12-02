// The order messages are handled in, compressed or not (z=1).
// Run: node --test 'crates/burrowd/web/tests/*.test.mjs'

import assert from "node:assert/strict";
import { test } from "node:test";
import { deflateRawSync } from "node:zlib";
import { inOrder } from "../conn.js";

/** A binary frame as the daemon sends it with z=1. */
function deflated(msg) {
  const b = deflateRawSync(JSON.stringify(msg));
  return b.buffer.slice(b.byteOffset, b.byteOffset + b.length);
}

/** Feeds `frames` to inOrder and resolves with what it handed on. */
function run(frames, handle = () => {}) {
  return new Promise((resolve) => {
    const out = [];
    const take = inOrder((m) => {
      out.push(m);
      handle(m);
      if (out.length === frames.length) resolve(out);
    });
    for (const f of frames) take(f);
  });
}

test("text and compressed frames are handled in arrival order", async () => {
  // A large compressed message first takes longest to inflate; nothing may
  // overtake it.
  const frames = [deflated({ seq: 1, text: "x".repeat(2_000_000) })];
  for (let seq = 2; seq <= 300; seq++)
    frames.push(seq % 3 ? JSON.stringify({ seq }) : deflated({ seq, text: "y".repeat(seq * 40) }));
  const out = await run(frames);
  assert.deepEqual(
    out.map((m) => m.seq),
    Array.from({ length: 300 }, (_, i) => i + 1),
  );
  assert.equal(out[0].text.length, 2_000_000);
});

test("a frame that doesn't decode is handed on as null, in its place", async () => {
  const garbage = new TextEncoder().encode("not deflate at all").buffer;
  const out = await run([JSON.stringify({ seq: 1 }), garbage, "{not json", deflated({ seq: 4 })]);
  assert.deepEqual(out, [{ seq: 1 }, null, null, { seq: 4 }]);
});

test("a handler that throws doesn't stop the ones after it", async () => {
  // The browser's reportError, which Node lacks.
  const reported = [];
  globalThis.reportError = (e) => reported.push(e.message);
  try {
    const out = await run([JSON.stringify({ seq: 1 }), deflated({ seq: 2 }), JSON.stringify({ seq: 3 })], (m) => {
      if (m.seq === 1) throw new Error("boom");
    });
    assert.deepEqual(
      out.map((m) => m.seq),
      [1, 2, 3],
    );
    assert.deepEqual(reported, ["boom"]);
  } finally {
    delete globalThis.reportError;
  }
});
