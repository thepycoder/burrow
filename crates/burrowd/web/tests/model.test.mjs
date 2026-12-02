// TranscriptTail in the client model: a splice when in step, a reload when
// not. Run: node --test 'crates/burrowd/web/tests/*.test.mjs'

import assert from "node:assert/strict";
import { beforeEach, test } from "node:test";
import { S, apply, transcript } from "../model.js";

const msg = (uuid, extra = {}) => ({ uuid, role: "assistant", kind: "text", markdown: uuid, turn: 0, ...extra });

beforeEach(() => {
  S.transcripts.clear();
  S.live.clear();
});

test("a tail in step replaces the end of the transcript", () => {
  const tr = transcript("t");
  apply({ type: "transcript", thread: "t", messages: ["a", "b", "c"].map((u) => msg(u)) });
  const cues = apply({ type: "transcript_tail", thread: "t", from: 1, messages: [msg("b2"), msg("c2"), msg("d")] });
  assert.deepEqual(
    tr.messages.map((m) => m.uuid),
    ["a", "b2", "c2", "d"],
  );
  assert.equal(tr.loaded, true);
  assert.deepEqual(cues, []);
});

test("a tail past the end asks once for the thread again", () => {
  const tr = transcript("t");
  apply({ type: "transcript", thread: "t", messages: [msg("a")] });
  assert.deepEqual(apply({ type: "transcript_tail", thread: "t", from: 5, messages: [msg("f")] }), [["reload", "t"]]);
  assert.equal(tr.loaded, false);
  // Already reloading: no second request.
  assert.deepEqual(apply({ type: "transcript_tail", thread: "t", from: 6, messages: [msg("g")] }), []);
  apply({ type: "transcript", thread: "t", messages: ["a", "b", "c", "d", "e", "f", "g"].map((u) => msg(u)) });
  assert.equal(tr.loaded, true);
});

test("the blocks streaming when a thread was opened replace what was held of them", () => {
  // Connected mid-block: only the words since.
  apply({ type: "delta", thread: "t", live_id: "m2#0", kind: "text", text: "across the reconnect" });
  const before = S.live.get("t")[0];
  apply({ type: "transcript", thread: "t", messages: [msg("a")] });
  apply({ type: "streaming", thread: "t", blocks: [{ live_id: "m2#0", kind: "text", text: "A reply streaming across the reconnect" }] });
  apply({ type: "delta", thread: "t", live_id: "m2#0", kind: "text", text: ", whole." });
  const live = S.live.get("t");
  assert.equal(live.length, 1);
  assert.equal(live[0].text, "A reply streaming across the reconnect, whole.");
  // A new block object: the pane draws it again rather than append to it.
  assert.notEqual(live[0], before);
});

test("a transcript arriving ends the wait for it", () => {
  const tr = transcript("t");
  tr.opening = true;
  apply({ type: "transcript", thread: "t", messages: [msg("a")] });
  assert.equal(tr.opening, false);
});

test("a tail for a transcript still loading asks for nothing", () => {
  transcript("t");
  assert.deepEqual(apply({ type: "transcript_tail", thread: "t", from: 3, messages: [msg("d")] }), []);
});

test("a tail drops the streamed blocks whose records it carries", () => {
  transcript("t");
  apply({ type: "transcript", thread: "t", messages: [msg("a")] });
  apply({ type: "delta", thread: "t", live_id: "m1#0", kind: "text", text: "Hel" });
  apply({ type: "delta", thread: "t", live_id: "m1#0", kind: "text", text: "lo" });
  assert.equal(S.live.get("t")[0].text, "Hello");
  apply({ type: "transcript_tail", thread: "t", from: 1, messages: [msg("b", { api_id: "m1", block_index: 0 })] });
  assert.equal(S.live.has("t"), false);
});

// Bring back (SPEC §6.8): one card per branch, and a summary asked for
// here is cued so it can go into the composer.
const ready = (child, summary) => ({
  type: "bring_back_ready",
  parent: "root",
  chip: { child_id: child, color: null, quote_excerpt: "q", summary },
});

test("a summary asked for here is cued, and replaces the branch's older one", () => {
  S.chips.clear();
  S.bringing.clear();
  assert.deepEqual(apply(ready("a", "one")), [], "not asked from here: just a card");
  S.bringing.set("a", { parent: "root", dismissed: false });
  assert.deepEqual(apply(ready("a", "two")), [["summary", "root", "a"]]);
  assert.deepEqual(
    S.chips.get("root").map((c) => c.summary),
    ["two"],
  );
  assert.equal(S.bringing.size, 0);
});

test("a dismissed or failed summary leaves nothing", () => {
  S.chips.clear();
  S.bringing.clear();
  S.bringing.set("a", { parent: "root", dismissed: true });
  assert.deepEqual(apply(ready("a", "late")), []);
  assert.equal(S.chips.get("root"), undefined);
  S.bringing.set("b", { parent: "root", dismissed: false });
  apply({ type: "error", code: "backend", message: "Bring back failed", thread: "b" });
  assert.equal(S.bringing.size, 0);
});

test("a new thread's seeded prompt stays until Claude has written it", () => {
  const tr = transcript("n");
  Object.assign(tr, { sent: "hello", seeded: true });
  apply({ type: "transcript", thread: "n", messages: [] });
  assert.equal(tr.sent, "hello");
  apply({ type: "transcript", thread: "n", messages: [msg("u", { role: "user", markdown: "hello there" })] });
  assert.equal(tr.sent, null);
});
