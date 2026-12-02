// The background tasks panel's helpers, as the desktop's
// (`burrow_protocol::tasks`). Run: node --test 'crates/burrowd/web/tests/*.test.mjs'

import assert from "node:assert/strict";
import { test } from "node:test";
import { formatElapsed, upNext } from "../tasks.js";

test("elapsed times read like the desktop's", () => {
  assert.equal(formatElapsed(4_200), "4s");
  assert.equal(formatElapsed(125_000), "2m 05s");
  assert.equal(formatElapsed(3_780_000), "1h 03m");
  assert.equal(formatElapsed(-5), "0s");
});

test("up next: the first phase not started, else the first queued agent", () => {
  const phase = (title, done, running) => ({ title, done, running, total: 3 });
  const flow = (phases, agents = []) => ({ status: "running", phases, agents });
  assert.equal(upNext(flow([phase("Scout", 1, 1), phase("Fix", 0, 0)])), "Fix");
  // Nothing started yet: nothing is "next".
  assert.equal(upNext(flow([phase("Scout", 0, 0), phase("Fix", 0, 0)])), null);
  assert.equal(upNext(flow([phase("Scout", 1, 1)], [{ label: "scout:c", state: "queued" }])), "scout:c");
  assert.equal(upNext({ ...flow([phase("Scout", 1, 0), phase("Fix", 0, 0)]), status: "completed" }), null);
});
