// The plan panel's helpers, as the desktop's (`burrow_protocol`'s
// `plan_progress`, `plan_current`, `PlanStep::label`).
// Run: node --test 'crates/burrowd/web/tests/*.test.mjs'

import assert from "node:assert/strict";
import { test } from "node:test";
import { current, isOpen, progress, stepLabel } from "../plan.js";

const plan = [
  { text: "Read", status: "completed" },
  { text: "Fix", status: "in_progress", active: "Fixing" },
  { text: "Test", status: "pending" },
];

test("progress and the current step", () => {
  assert.deepEqual(progress(plan), [1, 3]);
  assert.equal(stepLabel(current(plan)), "Fixing");
  const rest = plan.map((s, i) => (i === 1 ? { ...s, status: "completed" } : s));
  assert.equal(stepLabel(current(rest)), "Test");
  assert.equal(current(plan.map((s) => ({ ...s, status: "completed" }))), null);
  assert.equal(stepLabel({ text: "Pending", status: "pending", active: "Pending-ing" }), "Pending");
});

test("folded at first; folded once all is done and no turn runs", () => {
  const t = { id: "t", state: "running", plan };
  assert.equal(isOpen(t), false);
  assert.equal(isOpen(t, true), true);
  const done = plan.map((s) => ({ ...s, status: "completed" }));
  assert.equal(isOpen({ ...t, plan: done }, true), true, "still running");
  assert.equal(isOpen({ ...t, plan: done, state: "idle" }, true), false);
});
