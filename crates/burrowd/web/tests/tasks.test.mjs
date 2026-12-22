// The background tasks panel's helpers, as the desktop's
// (`burrow_protocol::tasks`), and the subagent traces it opens.
// Run: node --test 'crates/burrowd/web/tests/*.test.mjs'

import assert from "node:assert/strict";
import { test } from "node:test";
import { S, apply, canStopTask, taskOf, traceKey } from "../model.js";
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

const msg = (uuid) => ({ uuid, role: "assistant", kind: "text", markdown: uuid, turn: 0 });

test("a trace is read in parts, and read whole when out of step", () => {
  S.traces.clear();
  // Not open: nothing is kept.
  apply({ type: "trace", thread: "t", task: "a1", from: 0, messages: [msg("x")] });
  assert.equal(S.traces.size, 0);
  const tr = { messages: [], loaded: false, ver: 0 };
  S.traces.set(traceKey("t", "a1"), tr);
  apply({ type: "trace", thread: "t", task: "a1", from: 0, messages: [msg("a"), msg("b")] });
  apply({ type: "trace", thread: "t", task: "a1", from: 1, messages: [msg("b2"), msg("c")] });
  assert.deepEqual(
    tr.messages.map((m) => m.uuid),
    ["a", "b2", "c"],
  );
  assert.equal(tr.loaded, true);
  assert.equal(tr.ver, 2);
  const cues = apply({ type: "trace", thread: "t", task: "a1", from: 7, messages: [msg("z")] });
  assert.deepEqual(cues, [["retrace", "t", "a1"]]);
  assert.equal(tr.messages.length, 3);
});

test("a workflow agent's trace belongs to its workflow", () => {
  const flow = { id: "w1", name: "Review", agents: [{ label: "verify:fork", state: "running" }] };
  S.threads = new Map([["t", { id: "t", tasks: [{ id: "a1", name: "Find" }, flow] }]]);
  assert.equal(taskOf("t", "a1").task.id, "a1");
  const of = taskOf("t", "w1/verify:fork");
  assert.equal(of.task, flow);
  assert.equal(of.agent.state, "running");
  assert.equal(taskOf("t", "w1/gone").agent.state, "finished");
  assert.equal(taskOf("t", "nope"), null);
  assert.ok(canStopTask("claude") && canStopTask("codex"));
  assert.ok(!canStopTask("copilot") && !canStopTask("opencode") && !canStopTask("antigravity"));
});
