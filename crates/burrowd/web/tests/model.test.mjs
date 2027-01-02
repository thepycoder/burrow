// TranscriptTail in the client model: a splice when in step, a reload when
// not. Run: node --test 'crates/burrowd/web/tests/*.test.mjs'

import assert from "node:assert/strict";
import { beforeEach, test } from "node:test";
import { S, apply, canContinue, conclusionPending, markedKids, refining, editTarget, isMain, mainEarlier, mainLine, mainTop, promptAfter, firstLine, items, relativeTo, replyChoice, replyForkPoints, sendNowButton, transcript, withQuote } from "../model.js";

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

test("a streaming block takes the HTML of its finished paragraphs", () => {
  apply({ type: "delta", thread: "t", live_id: "m1#0", kind: "text", text: "**Hi**\n\nmore" });
  apply({ type: "live_html", thread: "t", live_id: "m1#0", len: 8, html: "<p><strong>Hi</strong></p>" });
  const l = S.live.get("t")[0];
  assert.equal(l.htmlLen, 8);
  assert.equal(l.html, "<p><strong>Hi</strong></p>");
  // HTML for more text than held (a block whose start it lacks) is left out.
  apply({ type: "live_html", thread: "t", live_id: "m1#0", len: 99, html: "<p>x</p>" });
  assert.equal(S.live.get("t")[0].htmlLen, 8);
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

test("archived threads leave the drawer, Active and the counts", async () => {
  const { activeRows, archivedRows, topicGroups, trees, unreadBelow, unreadTotal } = await import("../model.js");
  const th = (id, parent, extra = {}) => ({
    id,
    parent_id: parent,
    tree_id: "r",
    backend: "claude",
    session_id: `s-${id}`,
    cwd: "/w/proj",
    title: id === "r" ? "Root" : undefined,
    state: "idle",
    created_at: 1,
    updated_at: 1,
    anchor: parent ? { parent_id: parent, message_uuid: "m", start: 0, end: 1, quote: id } : undefined,
    ...extra,
  });
  S.threads.clear();
  for (const t of [th("r", null), th("a", "r", { unread: true, archived: true, updated_at: 5 }), th("c", "a", { unread: true }), th("b", "r", { state: "running" })])
    apply({ type: "thread_updated", thread: t });
  assert.deepEqual(trees()[0].ch.map((n) => n.t.id), ["b"]);
  assert.deepEqual(activeRows().map((r) => r.t.id), ["b"]);
  assert.equal(unreadBelow("r"), 0);
  assert.equal(unreadTotal(), 0);
  assert.deepEqual(archivedRows().map((r) => [r.t.id, r.context]), [["a", "Root"]]);

  apply({ type: "thread_updated", thread: th("r", null, { archived: true }) });
  assert.deepEqual(topicGroups(), []);
  assert.deepEqual(activeRows(), []);
  assert.deepEqual(archivedRows().map((r) => [r.t.id, r.context]), [["a", "Root"], ["r", "proj"]]);
  S.threads.clear();
});

test("pinned trees come first, and are listed above the topics (view::todo_rows)", async () => {
  const { todoRows, trees } = await import("../model.js");
  const th = (id, parent, extra = {}) => ({
    id,
    parent_id: parent,
    tree_id: parent ? "r" : id,
    backend: "claude",
    session_id: `s-${id}`,
    cwd: "/w/proj",
    title: parent ? undefined : id,
    state: "idle",
    created_at: 1,
    updated_at: 1,
    anchor: parent ? { parent_id: parent, message_uuid: "m", start: 0, end: 1, quote: id } : undefined,
    ...extra,
  });
  S.threads.clear();
  for (const t of [th("r", null, { updated_at: 10 }), th("a", "r"), th("old", null), th("x", null, { cwd: "/w/other", updated_at: 50 })])
    apply({ type: "thread_updated", thread: t });
  assert.deepEqual(trees().map((n) => n.t.id), ["x", "r", "old"]);
  assert.deepEqual(todoRows(), []);

  apply({ type: "thread_updated", thread: th("old", null, { todo: true }) });
  apply({ type: "thread_updated", thread: th("a", "r", { todo: true }) });
  assert.deepEqual(trees().map((n) => n.t.id), ["r", "old", "x"]);
  assert.deepEqual(todoRows().map((r) => [r.t.id, r.context]).sort(), [["a", "r"], ["old", "proj"]]);

  apply({ type: "thread_updated", thread: th("r", null, { archived: true }) });
  assert.deepEqual(todoRows().map((r) => r.t.id), ["old"]);
  S.threads.clear();
});

test("an edit is a new branch, which can be made the main line (view::edit_target, view::main_earlier)", () => {
  const th = (id, extra = {}) => ({ id, backend: "claude", cwd: "/w", parent_id: null, anchor: null, ...extra });
  const prompt = (uuid, turn) => msg(uuid, { role: "user", turn });
  const snapshot = (threads) => apply({ type: "snapshot", threads, settings: [], features: ["main_branch"] });
  const root = th("r");
  const cp = { parent_id: "r", message_uuid: "a1", checkpoint: true };
  const kid = th("k", { parent_id: "r", anchor: cp });
  snapshot([root, kid]);
  apply({
    type: "transcript",
    thread: "r",
    messages: [prompt("p1", 0), msg("a1", { turn: 0 }), prompt("p2", 1), msg("a2", { turn: 1 })],
  });
  assert.deepEqual(editTarget("r", "p1"), { cwd: "/w" });
  assert.deepEqual(editTarget("r", "p2"), { parent: "r", at: "a1" });
  assert.equal(editTarget("r", "a1"), null);
  assert.equal(mainLine("r"), "r");
  assert.deepEqual(mainEarlier("k"), []);
  // k made main: opening r shows it, r's first turn above it.
  snapshot([{ ...root, main_branch: "k" }, kid]);
  apply({
    type: "transcript",
    thread: "r",
    messages: [prompt("p1", 0), msg("a1", { turn: 0 }), prompt("p2", 1), msg("a2", { turn: 1 })],
  });
  assert.equal(mainLine("r"), "k");
  assert.equal(isMain("k"), true);
  assert.equal(mainTop("k"), "r");
  assert.deepEqual(mainEarlier("k"), [{ thread: "r", upto: 2, after: "a1", next: "k" }]);
  assert.equal(promptAfter("r", "a1"), "p2");
  // Archived, or a passage branch: not shown in its parent's place.
  snapshot([{ ...root, main_branch: "k" }, { ...kid, archived: true }]);
  assert.equal(mainLine("r"), "r");
  snapshot([{ ...root, main_branch: "k" }, { ...kid, anchor: { ...cp, checkpoint: false } }]);
  assert.equal(mainLine("r"), "r");
  S.threads.clear();
  S.transcripts.clear();
});

test("Codex is a third agent: pill order, defaults, labels and modes (view::offered_backends)", async () => {
  const m = await import("../model.js");
  const snapshot = (features, settings = []) => apply({ type: "snapshot", threads: [], settings, features });
  snapshot([], [["default_backend", "codex"]]);
  assert.deepEqual(m.offeredBackends(), ["claude"]);
  assert.equal(m.defaultBackend(), "claude", "only an agent the daemon offers");
  assert.equal(m.nextBackend("claude"), "claude");
  snapshot(["copilot", "codex"], [["default_backend", "codex"]]);
  assert.equal(m.defaultBackend(), "codex");
  assert.deepEqual(["claude", "copilot", "codex"].map(m.nextBackend), ["copilot", "codex", "claude"]);
  snapshot(["codex"]);
  assert.equal(m.nextBackend("claude"), "codex");
  assert.equal(m.nextBackend("copilot"), "claude");
  // A host without Claude Code offers only what it has, never nothing.
  snapshot(["no_claude", "codex"]);
  assert.deepEqual(m.offeredBackends(), ["codex"]);
  assert.equal(m.defaultBackend(), "codex");
  snapshot(["no_claude"]);
  assert.deepEqual(m.offeredBackends(), ["claude"]);
  assert.equal(m.backendLabel("codex"), "Codex");
  assert.equal(m.backendShortLabel("codex"), "Codex");
  assert.equal(m.backendShortLabel("claude"), "Claude");
  assert.equal(m.resumeCommand({ backend: "codex", session_id: "s1" }), "codex resume s1");
  assert.equal(m.resumeCommand({ backend: "copilot", session_id: "s1" }), "copilot --resume s1");
  assert.equal(m.modelSetting("codex"), "codex_default_model");
  assert.equal(m.modelLabel("gpt-6-luna"), "GPT-6 Luna");
  assert.equal(m.modelLabel("gpt-5.6-luna"), "GPT-5.6 Luna");
  assert.equal(m.modelLabel("gpt-6.3-astra"), "GPT-6.3 Astra");
  assert.deepEqual(m.codexGroups()[0][1][0], ["gpt-6.2-sol", "6.2 Sol", "GPT-6.2 Sol"]);
  assert.equal(m.modelGroups("codex")[0][1].length, m.CODEX_MODELS.length);
  assert.deepEqual(m.modelGroups("claude"), []);
  // Codex's efforts go one beyond Claude Code's.
  assert.deepEqual(m.effortsOf("codex").at(-1), ["ultra", "Ultra"]);
  assert.ok(!m.effortsOf("claude").some(([e]) => e === "ultra"));
  assert.equal(m.effortLabel("ultra"), "Ultra");
  assert.deepEqual(
    m.PERMISSION_MODES.codex.map(([v]) => v),
    ["inherit", "read-only", "ask", "auto", "auto-review", "full-access"],
  );
  snapshot([]);
});

test("OpenCode is a fifth agent, its models listed by the daemon", async () => {
  const m = await import("../model.js");
  const models = [
    { id: "openai/gpt-6-luna", name: "GPT-6 Luna", provider: "OpenAI" },
    { id: "openrouter/anthropic/claude-opus-5", name: "Claude Opus 5", provider: "OpenRouter" },
    { id: "openrouter/google/gemini-4-neon", name: "Gemini 4 Neon", provider: "OpenRouter" },
    { id: "local/x", name: "X" },
  ];
  apply({
    type: "snapshot",
    threads: [],
    settings: [["default_backend", "opencode"]],
    features: ["copilot", "codex", "antigravity", "opencode"],
    agent_models: [{ backend: "opencode", models }],
  });
  assert.deepEqual(m.offeredBackends(), ["claude", "copilot", "codex", "antigravity", "opencode"]);
  assert.equal(m.defaultBackend(), "opencode");
  assert.equal(m.backendLabel("opencode"), "OpenCode");
  assert.equal(m.backendShortLabel("opencode"), "OpenCode");
  assert.equal(m.resumeCommand({ backend: "opencode", session_id: "ses_1" }), "opencode --session ses_1");
  assert.equal(m.modelSetting("opencode"), "opencode_default_model");
  assert.deepEqual(
    m.PERMISSION_MODES.opencode.map(([v]) => v),
    ["inherit", "build", "plan"],
  );
  assert.deepEqual(m.effortsOf("opencode"), []);
  // Its levels are the ones its model reported.
  assert.deepEqual(m.threadEfforts("opencode", ["none", "xhigh", "persistent"]), [
    ["none", "None"],
    ["xhigh", "Extra high"],
    ["persistent", "Persistent"],
  ]);
  assert.deepEqual(m.threadEfforts("opencode", undefined), []);
  assert.equal(m.threadEfforts("claude", ["none"]).length, 5);
  assert.equal(m.agentModels("opencode").length, 4);
  assert.equal(m.modelLabel("openrouter/anthropic/claude-opus-5"), "Claude Opus 5");
  // Not listed (yet): the model part of the id.
  assert.equal(m.modelLabel("nebius/qwen/qwen4-coder"), "qwen/qwen4-coder");
  // By provider, in first-seen order; no provider name: the id's prefix.
  assert.deepEqual(
    m.modelGroups("opencode").map(([p, items]) => [p, items.length]),
    [
      ["OpenAI", 1],
      ["OpenRouter", 2],
      ["local", 1],
    ],
  );
  assert.deepEqual(m.modelGroups("opencode")[1][1][0], ["openrouter/anthropic/claude-opus-5", "Claude Opus 5", "OpenRouter / Claude Opus 5"]);
  // Every word must match, in the id, name or provider.
  assert.deepEqual(
    m.searchModels(models, "openrouter OPUS").groups,
    [["OpenRouter", [["openrouter/anthropic/claude-opus-5", "Claude Opus 5", "OpenRouter / Claude Opus 5"]]]],
  );
  assert.deepEqual(m.searchModels(models, "  ").groups, []);
  const r = m.searchModels(models, "o", 2);
  assert.equal(r.groups.flatMap(([, i]) => i).length, 2);
  assert.equal(r.more, 2);
  // An event replaces that agent's list.
  apply({ type: "agent_models", backend: "opencode", models: models.slice(0, 1) });
  assert.equal(m.agentModels("opencode").length, 1);
  assert.equal(m.modelLabel("openrouter/google/gemini-4-neon"), "google/gemini-4-neon");
  apply({ type: "snapshot", threads: [], settings: [], features: [] });
  assert.deepEqual(m.agentModels("opencode"), []);
});

test("Antigravity is a fourth agent: pill order, labels, models and modes", async () => {
  const m = await import("../model.js");
  const snapshot = (features, settings = []) => apply({ type: "snapshot", threads: [], settings, features });
  snapshot(["copilot", "codex", "antigravity"], [["default_backend", "antigravity"]]);
  assert.deepEqual(m.offeredBackends(), ["claude", "copilot", "codex", "antigravity"]);
  assert.equal(m.defaultBackend(), "antigravity");
  assert.equal(m.nextBackend("codex"), "antigravity");
  assert.equal(m.nextBackend("antigravity"), "claude");
  assert.equal(m.backendLabel("antigravity"), "Google Antigravity");
  assert.equal(m.backendShortLabel("antigravity"), "Antigravity");
  assert.equal(m.resumeCommand({ backend: "antigravity", session_id: "s1" }), "agy --resume s1");
  assert.equal(m.modelSetting("antigravity"), "antigravity_default_model");
  assert.equal(m.modelLabel("gemini-4-carbon"), "Gemini 4 Carbon");
  const groups = m.modelGroups("antigravity");
  assert.deepEqual(groups.map(([c]) => c), ["Gemini", "Orchestrator", "Claude"]);
  assert.deepEqual(groups[0][1][0], ["gemini-4-neon", "4 Neon", "Gemini 4 Neon"]);
  assert.equal(groups[1][1][0][1], "Neon");
  assert.deepEqual(m.effortsOf("antigravity").at(-1), ["xhigh", "Extra high"]);
  assert.deepEqual(
    m.PERMISSION_MODES.antigravity.map(([v]) => v),
    ["inherit", "default", "accept-edits", "auto", "plan"],
  );
  snapshot([]);
});

test("permission modes: the picker's values, defaults and pill labels", async () => {
  const m = await import("../model.js");
  const snapshot = (settings = []) => apply({ type: "snapshot", threads: [], settings, features: ["copilot", "codex"] });
  snapshot([
    ["copilot_agent_mode", "autopilot"],
    ["copilot_permission_mode", "assisted"],
    ["codex_permission_mode", "auto-review"],
  ]);
  assert.equal(m.defaultPermissionMode("copilot"), "autopilot+assisted");
  assert.equal(m.defaultPermissionMode("codex"), "auto-review");
  assert.equal(m.defaultPermissionMode("claude"), "inherit");
  assert.equal(m.copilotMode("agent", "manual"), "manual");
  assert.equal(m.copilotMode("plan", ""), "plan+inherit");
  for (const [a] of m.COPILOT_AGENT_MODES)
    for (const [p] of m.PERMISSION_MODES.copilot) assert.deepEqual(m.splitCopilotMode(m.copilotMode(a, p)), [a, p]);
  assert.deepEqual(m.splitCopilotMode("autopilot"), ["autopilot", "allow-all"]);
  assert.equal(m.permissionLabel("claude", "plan"), "Plan");
  assert.equal(m.permissionLabel("claude", "inherit"), null);
  assert.equal(m.permissionLabel("claude", null), null);
  assert.equal(m.permissionLabel("codex", "auto"), "Workspace");
  assert.equal(m.permissionLabel("copilot", "autopilot+assisted"), "Autopilot · Assisted");
  assert.equal(m.permissionLabel("copilot", "plan+inherit"), "Plan");
  assert.equal(m.permissionLabel("copilot", "allow-all"), "Allow all");
  snapshot();
});

test("a prompt the daemon queued leaves the end of the transcript for the queue", () => {
  const tr = transcript("t");
  tr.sent = "later";
  const thread = { id: "t", state: "running" };
  apply({ type: "thread_updated", thread });
  assert.equal(tr.sent, "later");
  apply({ type: "thread_updated", thread: { ...thread, queued: [{ id: "q1", text: "later" }] } });
  assert.equal(tr.sent, null);
});

test("a queued reply's button says whether it steers or stops the turn", () => {
  assert.deepEqual(sendNowButton({ id: "t", steerable: true }), { label: "Send now", icon: "send" });
  assert.deepEqual(sendNowButton({ id: "t" }), { label: "Stop and send", icon: "stop" });
  assert.deepEqual(sendNowButton(undefined), { label: "Stop and send", icon: "stop" });
});

// Marked branches (docs/CONCLUSIONS.md).
test("a parent's marked branches, those it waits for, and whether a message refines", () => {
  S.threads = new Map(
    [
      { id: "root" },
      { id: "a", parent_id: "root", anchor: {}, created_at: 2, marked: true, concluding: { state: "writing" } },
      { id: "b", parent_id: "root", anchor: {}, created_at: 1, marked: true, conclusion: { message_uuid: "m", stale: false } },
      { id: "c", parent_id: "root", anchor: {}, created_at: 3 },
    ].map((t) => [t.id, t]),
  );
  S.ver++;
  assert.deepEqual(markedKids("root").map((t) => t.id), ["b", "a"]);
  assert.deepEqual(markedKids("root").filter(conclusionPending).map((t) => t.id), ["a"]);
  const b = S.threads.get("b");
  assert.equal(refining(b), true);
  S.noRefine.set("b", "m");
  assert.equal(refining(b), false, "its chip was closed");
  b.conclusion = { message_uuid: "n", stale: false };
  assert.equal(refining(b), true, "a new conclusion shows it again");
  b.conclusion.stale = true;
  assert.equal(refining(b), false);
});

test("a new thread's seeded prompt stays until Claude has written it", () => {
  const tr = transcript("n");
  Object.assign(tr, { sent: "hello", seeded: true });
  apply({ type: "transcript", thread: "n", messages: [] });
  assert.equal(tr.sent, "hello");
  apply({ type: "transcript", thread: "n", messages: [msg("u", { role: "user", markdown: "hello there" })] });
  assert.equal(tr.sent, null);
});

test("Continue is offered for a failed thread with a session, not a branch that never started", () => {
  const t = { state: "error", session_id: "s" };
  assert.equal(canContinue(t), true);
  assert.equal(canContinue({ ...t, state: "idle" }), false);
  assert.equal(canContinue({ ...t, session_id: "" }), false);
  assert.equal(canContinue({ ...t, anchor: { fork_at_uuid: "u" } }), true);
  assert.equal(canContinue({ ...t, anchor: {} }), false);
});

test("a comment quotes every line after the draft, with room for the remark", () => {
  assert.equal(withQuote("", "  one\n\ntwo  \n"), "> one\n>\n> two\n\n");
  assert.equal(withQuote("Notes:\n", "x"), "Notes:\n\n> x\n\n");
});

test("each finished turn's last reply is a fork point", () => {
  const u = (uuid, turn) => msg(uuid, { role: "user", turn });
  apply({ type: "thread_updated", thread: { id: "f", state: "idle" } });
  apply({ type: "transcript", thread: "f", messages: [u("p1", 0), msg("a1"), msg("b1"), u("p2", 1), msg("a2", { turn: 1 })] });
  assert.deepEqual([...replyForkPoints("f")].sort(), ["a2", "b1"]);
  apply({ type: "thread_updated", thread: { id: "f", state: "running" } });
  assert.deepEqual([...replyForkPoints("f")], ["b1"], "not the turn still running");
});

test("a tool step has the whole command, or the summary's line of it", () => {
  const call = (extra) => items([msg("c", { kind: "tool_use", name: "Bash", tool_use_id: "t", markdown: "Bash: cd /w", ...extra })])[0].steps[0].detail;
  const whole = `cd /w\necho ${"x".repeat(5000)}`;
  assert.equal(call({ detail: whole }), whole);
  assert.equal(call({}), "cd /w");
});

test("matches are grouped by topic, the latest first (view::search_groups)", async () => {
  const { searchGroups, recentRows } = await import("../model.js");
  const th = (id, topic, at, extra = {}) => ({
    id, topic, tree_id: id, backend: "claude", session_id: `s-${id}`, cwd: "/w/proj",
    title: id, state: "idle", created_at: 1, updated_at: at, ...extra,
  });
  S.threads.clear();
  const topics = ["house", "garden"].map((id) => ({ id, name: id, created_at: 0 }));
  const threads = [
    th("bed a", "house", 10, { todo: true, visited_at: 3 }),
    th("bed b", "house", 40),
    th("roof", "house", 90, { visited_at: 9 }),
    th("bed c", "garden", 50),
    th("bed d", undefined, 45),
  ];
  apply({ type: "snapshot", threads, settings: [], topics });
  const found = (q) => searchGroups(q).map((g) => [g.name, g.trees.map((n) => n.t.id)]);
  assert.deepEqual(found("bed"), [["garden", ["bed c"]], ["Loose", ["bed d"]], ["house", ["bed b", "bed a"]]]);
  assert.deepEqual(found("GARDEN bed"), [["garden", ["bed c"]]]);
  apply({ type: "topics", topics: [{ id: "house", name: "home", created_at: 0 }] });
  assert.deepEqual(found("home roof"), [["home", ["roof"]]]);
  // Recent: what the user opened, by when.
  assert.deepEqual(recentRows().map((r) => r.t.id), ["roof", "bed a"]);
  S.threads.clear();
});

test("a reply question's option sends itself, quoting the question when there are several", () => {
  const one = [{ title: "Which design?", options: ["Front", "Both"] }, { title: "Bed size?" }];
  assert.equal(replyChoice(one, 0, "Both"), "Both");
  const two = [{ title: "Which design?", options: ["Front"] }, { title: "Tea\nor coffee?", options: ["Tea"] }];
  assert.equal(replyChoice(two, 1, "Tea"), "> Tea\n> or coffee?\n\nTea");
});

test("a folded tool step shows a command's first line and paths from its folder", () => {
  assert.equal(firstLine("  ls -la \n"), "ls -la");
  assert.equal(firstLine("python3 - <<'PY'\nprint(1)\nPY"), "python3 - <<'PY' …");
  assert.equal(relativeTo("/home/me/p/a/b.md", "/home/me/p/"), "a/b.md");
  assert.equal(relativeTo("/home/me/pq/b.md", "/home/me/p"), "/home/me/pq/b.md");
  assert.equal(relativeTo("/etc/hosts", undefined), "/etc/hosts");
});

test("a tool step keeps the files it names", () => {
  const [a] = items([{ uuid: "u1", kind: "tool_use", name: "Edit", tool_use_id: "t1", markdown: "Edit: /w/a.md", files: ["/w/a.md"] }]);
  assert.deepEqual(a.steps[0].files, ["/w/a.md"]);
});

test("folded steps know their last record, where a turn cut short keeps its checkpoint chips", () => {
  const list = items([
    msg("r"),
    msg("c", { kind: "tool_use", name: "Bash", tool_use_id: "t", markdown: "Bash: make" }),
    msg("o", { role: "user", kind: "tool_result", tool_use_id: "t", markdown: "" }),
  ]);
  assert.equal(list[1].last, "o");
});

test("the drawer lists topics as the desktop's left bar does (view::topics)", async () => {
  const { topicGroups, shownTrees, topicFolder, newSessionTitle } = await import("../model.js");
  const DAY = 24 * 60 * 60 * 1000;
  const now = 100 * DAY;
  const th = (id, topic, days, extra = {}) => ({
    id, topic, tree_id: id, parent_id: null, backend: "claude", session_id: `s-${id}`, cwd: `/w/${id}`,
    title: id, state: "idle", created_at: 1, updated_at: now - days * DAY, color: "c1", ...extra,
  });
  S.threads.clear();
  const names = ["a", "b", "c", "d", "e", "f", "g", "old", "empty"];
  const topics = names.map((id) => ({ id, name: id.toUpperCase(), created_at: id === "empty" ? now - DAY / 2 : 0 }));
  const threads = [
    ...["a", "b", "c", "d", "e", "f", "g"].map((t, i) => th(`${t}1`, t, i * 0.1 + 1)),
    th("a2", "a", 2), th("a3", "a", 3), th("a4", "a", 4), th("a5", "a", 50, { todo: true }),
    th("old1", "old", 30), th("loose1", undefined, 5),
    th("imp", undefined, 1, { imported: true, color: undefined }),
  ];
  apply({ type: "snapshot", threads, settings: [["default_folder", "/home"]], topics });
  const gs = topicGroups(now);
  const view = gs.map((g) => [g.name, g.hot, g.quiet, g.trees.length]);
  assert.deepEqual(view, [
    ["EMPTY", true, false, 0],
    ["A", true, false, 5],
    ["B", true, false, 1],
    ["C", true, false, 1],
    ["D", true, false, 1],
    ["E", true, false, 1],
    ["F", false, false, 1],
    ["G", false, false, 1],
    ["OLD", false, true, 1],
    ["Loose", false, false, 1],
    ["Imported", false, false, 1],
  ]);
  const a = gs[1];
  assert.equal(a.todo, 1);
  // The latest three, and the pinned one however old.
  assert.deepEqual(shownTrees(a, false).map((n) => n.t.id), ["a1", "a2", "a3", "a5"]);
  assert.equal(shownTrees(a, true).length, 5);
  // A new session in a topic starts where its latest one ran.
  assert.equal(topicFolder("a"), "/w/a1");
  assert.equal(topicFolder("empty"), "/home");
  assert.equal(newSessionTitle("/w/x", "a"), "New session in A");
  assert.equal(newSessionTitle("/w/x", null), "New session");
  S.threads.clear();
  S.topics = [];
});

test("a new session starts on the agent last used in its topic, else its folder (view::default_backend_for)", async () => {
  const { defaultBackendFor } = await import("../model.js");
  const th = (id, backend, created_at, extra = {}) => ({
    id, tree_id: id, parent_id: null, backend, session_id: `s-${id}`, cwd: "/w", title: id, state: "idle",
    created_at, updated_at: created_at, ...extra,
  });
  const threads = [
    th("a", "claude", 1, { topic: "work" }),
    th("b", "copilot", 2, { topic: "work", cwd: "/elsewhere" }),
    th("c", "codex", 3, { cwd: "/w/" }),
    th("d", "claude", 4, { topic: "home", cwd: "/x" }),
    th("e", "copilot", 9, { imported: true }),
  ];
  apply({ type: "snapshot", threads, settings: [["default_backend", "claude"]], features: ["copilot", "codex"], topics: [] });
  assert.equal(defaultBackendFor("work", "/w"), "copilot");
  assert.equal(defaultBackendFor("home", "/w"), "claude");
  assert.equal(defaultBackendFor("empty", "/w"), "codex");
  assert.equal(defaultBackendFor(null, "/w"), "codex");
  assert.equal(defaultBackendFor(null, "/new"), "claude");
  // An agent the daemon no longer offers isn't picked.
  apply({ type: "snapshot", threads, settings: [], features: [], topics: [] });
  assert.equal(defaultBackendFor("work", "/w"), "claude");
  S.threads.clear();
});

test("threads that left this window's side are dropped", async () => {
  const { trees } = await import("../model.js");
  const th = (id) => ({ id, tree_id: id, backend: "codex", session_id: id, cwd: "/w/proj", title: id, state: "idle", created_at: 1, updated_at: 1 });
  apply({ type: "snapshot", threads: [th("x"), th("y")], settings: [], features: ["profiles"], topics: [] });
  apply({ type: "threads_removed", threads: ["x"] });
  assert.deepEqual(trees().map((n) => n.t.id), ["y"]);
  S.threads.clear();
});

test("pickers follow the models an agent listed itself", async () => {
  const m = await import("../model.js");
  const saved = m.S.agentModels;
  m.S.agentModels = {};
  // Nothing listed yet: Burrow's own lists.
  assert.equal(m.claudeFamilies()[0][0], "Fable");
  assert.equal(m.agentModelList("codex"), m.CODEX_MODELS);
  m.S.agentModels = {
    claude: [
      { id: "claude-opus-5-6", name: "Opus 5.6" },
      { id: "claude-fable-5-2", name: "Fable 5.2" },
      { id: "claude-opus-5", name: "Opus 5" },
      { id: "claude-opus-5-5", name: "Opus 5.5" },
    ],
    codex: [{ id: "gpt-7-nova", name: "GPT-7 Nova" }],
  };
  const f = m.claudeFamilies();
  assert.deepEqual(f.map((x) => x[0]), ["Opus", "Fable"]);
  assert.equal(f[0][1], "opus");
  assert.deepEqual(f[0][2].map((v) => v[1]), ["5.6", "5.5", "5"]);
  assert.equal(m.modelLabel("claude-opus-5-6"), "Opus 5.6");
  assert.deepEqual(m.modelGroups("codex"), [["GPT", [["gpt-7-nova", "7 Nova", "GPT-7 Nova"]]]]);
  assert.equal(m.agentModelList("copilot"), m.COPILOT_MODELS);
  m.S.agentModels = saved;
});

test("navigatorSides picks allowed agents, defaults, and work clearance", async () => {
  const { navigatorSides } = await import("../model.js");
  apply({ type: "snapshot", threads: [], settings: [], features: [] });
  assert.deepEqual(navigatorSides(), []);

  apply({ type: "snapshot", threads: [], settings: [], features: ["navigator", "codex"] });
  assert.deepEqual(navigatorSides(), [
    {
      side: "",
      backendKey: "navigator_backend",
      modelKey: "navigator_model",
      agents: ["claude", "codex"],
      backend: "claude",
      model: "opus",
    },
  ]);

  apply({
    type: "snapshot",
    threads: [],
    settings: [
      ["navigator_backend", "codex"],
      ["navigator_model", "gpt-5.4"],
    ],
    features: ["navigator", "codex", "profiles", "cleared:codex"],
  });
  assert.deepEqual(navigatorSides(), [
    {
      side: "hobby",
      backendKey: "navigator_backend",
      modelKey: "navigator_model",
      agents: ["claude", "codex"],
      backend: "codex",
      model: "gpt-5.4",
    },
    {
      side: "work",
      backendKey: "navigator_work_backend",
      modelKey: "navigator_work_model",
      agents: ["codex"],
      backend: "codex",
      model: "",
    },
  ]);

  apply({
    type: "snapshot",
    threads: [],
    settings: [["navigator_work_model", "gpt-5.4"]],
    features: ["navigator", "codex", "no_claude", "profiles", "work_window"],
  });
  assert.deepEqual(navigatorSides(), [
    {
      side: "work",
      backendKey: "navigator_work_backend",
      modelKey: "navigator_work_model",
      agents: ["codex"],
      backend: "codex",
      model: "gpt-5.4",
    },
  ]);
});
