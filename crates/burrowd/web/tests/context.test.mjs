// The context meter (burrow_client::context's twin).
// Run: node --test 'crates/burrowd/web/tests/*.test.mjs'

import assert from "node:assert/strict";
import { test } from "node:test";
import { contextMeter, tokens } from "../context.js";

test("labels, shares and levels", () => {
  assert.equal(contextMeter(undefined), null);
  assert.equal(contextMeter({ used: 0, window: 200000 }), null);
  const m = contextMeter({ used: 84000, window: 200000 });
  assert.equal(m.label, "84k of 200k tokens");
  assert.equal(m.fraction, 0.42);
  assert.equal(m.level, "");
  assert.equal(contextMeter({ used: 140000, window: 200000 }).level, "warn");
  assert.equal(contextMeter({ used: 180000, window: 200000 }).level, "full");
  assert.equal(contextMeter({ used: 300000, window: 200000 }).fraction, 1);
  assert.deepEqual(contextMeter({ used: 15389 }), { fraction: null, label: "15k tokens", level: "" });
  assert.equal(contextMeter({ used: 30216, window: 1048576 }).label, "30k of 1M tokens");
});

test("token counts", () => {
  assert.equal(tokens(950), "950");
  assert.equal(tokens(258400), "258k");
  assert.equal(tokens(999600), "1M");
  assert.equal(tokens(1500000), "1.5M");
});
