// The client model: `apply` folds daemon events into `S` (a port of
// burrow_client::Model), and the functions below derive what the views draw
// (burrow_client::view). No DOM here.

import { folderName, oneLine, words } from "./util.js";

/** `text` as a Markdown blockquote: every line behind `> ` (quote_block). */
export const quoteBlock = (text) =>
  text
    .trim()
    .split("\n")
    .map((l) => (l.trimEnd() ? `> ${l.trimEnd()}` : ">"))
    .join("\n");

/** A draft with a comment's quote after it, and room below for the remark. */
export const withQuote = (draft, text) => {
  const d = draft.trimEnd();
  return `${d ? `${d}\n\n` : ""}${quoteBlock(text)}\n\n`;
};

export const MAX_UPLOAD_BYTES = 32 * 1024 * 1024;
export const MAX_AUDIO_BYTES = 24 * 1024 * 1024;

/** [id, family, version], newest first per family (view::MODELS). */
export const MODELS = [
  ["claude-fable-5-2", "Fable", "5.2"],
  ["claude-fable-5-1", "Fable", "5.1"],
  ["claude-fable-5", "Fable", "5"],
  ["claude-opus-5-6", "Opus", "5.6"],
  ["claude-opus-5-5", "Opus", "5.5"],
  ["claude-opus-5", "Opus", "5"],
  ["claude-opus-4-8", "Opus", "4.8"],
  ["claude-opus-4-7", "Opus", "4.7"],
  ["claude-opus-4-6", "Opus", "4.6"],
  ["claude-sonnet-5-6", "Sonnet", "5.6"],
  ["claude-sonnet-5-5", "Sonnet", "5.5"],
  ["claude-sonnet-5", "Sonnet", "5"],
  ["claude-sonnet-4-6", "Sonnet", "4.6"],
  ["claude-haiku-5-5", "Haiku", "5.5"],
  ["claude-haiku-4-5", "Haiku", "4.5"],
];
/** Families and Claude Code's alias for each one's latest model. */
export const FAMILIES = [
  ["Fable", "fable"],
  ["Opus", "opus"],
  ["Sonnet", "sonnet"],
  ["Haiku", "haiku"],
];
/** [id, label]: the models GitHub Copilot offers (view::COPILOT_MODELS). */
export const COPILOT_MODELS = [
  ["auto", "Auto"],
  ["claude-sonnet-5.5", "Claude Sonnet 5.5"],
  ["claude-fable-5.2", "Claude Fable 5.2"],
  ["claude-opus-5.5", "Claude Opus 5.5"],
  ["claude-haiku-5.5", "Claude Haiku 5.5"],
  ["gpt-6.2-sol", "GPT-6.2 Sol"],
  ["gpt-6.2-astra", "GPT-6.2 Astra"],
  ["gpt-6.1-terra", "GPT-6.1 Terra"],
  ["gpt-6-luna", "GPT-6 Luna"],
  ["gpt-5.3-codex", "GPT-5.3-Codex"],
  ["gemini-4-argon", "Gemini 4 Argon"],
  ["gemini-3.8-flash", "Gemini 3.8 Flash"],
  ["mai-code-2", "MAI Code 2"],
  ["mai-code-2-flash", "MAI Code 2 Flash"],
];
/** [caption, id prefix, label prefix] (view::copilot_model_groups). */
const COPILOT_GROUPS = [
  ["", "auto", ""],
  ["Claude", "claude-", "Claude "],
  ["GPT", "gpt-", "GPT-"],
  ["Gemini", "gemini-", "Gemini "],
  ["MAI", "mai-", "MAI "],
];
/** [id, label] models into rows by `groups` ([caption, id prefix, label
 * prefix]), in the order they first appear, the rest under "Other"
 * (view::grouped). `unparen`: "(Neon)" reads "Neon". */
function grouped(models, groups, unparen = false) {
  const out = [];
  for (const [id, label] of models) {
    const g = groups.find(([, p]) => id.startsWith(p));
    const caption = g ? g[0] : "Other";
    let short = g && label.startsWith(g[2]) ? label.slice(g[2].length) : label;
    if (unparen) short = short.replace(/^\((.*)\)$/, "$1");
    let row = out.find((r) => r[0] === caption);
    if (!row) out.push((row = [caption, []]));
    row[1].push([id, short, label]);
  }
  return out;
}
/** The [id, label] models a picker offers for Copilot, Codex or
 * Antigravity (view::agent_models): the ones the agent listed itself
 * (docs/MODELS.md), else Burrow's own list. */
export function agentModelList(backend) {
  const listed = agentModels(backend);
  if (listed.length) return listed.map((m) => [m.id, m.name || m.id]);
  return backend === "copilot" ? COPILOT_MODELS : backend === "codex" ? CODEX_MODELS : backend === "antigravity" ? ANTIGRAVITY_MODELS : [];
}
/** [[caption, [[id, short, label]]]], "Auto" first on its own. */
export const copilotGroups = (models = agentModelList("copilot")) => grouped(models, COPILOT_GROUPS);
/** [id, label]: the models Codex offers (view::CODEX_MODELS), its default
 * first. */
export const CODEX_MODELS = [
  ["gpt-6.2-sol", "GPT-6.2 Sol"],
  ["gpt-6.3-astra", "GPT-6.3 Astra"],
  ["gpt-6.2-astra", "GPT-6.2 Astra"],
  ["gpt-6.1-terra", "GPT-6.1 Terra"],
  ["gpt-6.1-sol", "GPT-6.1 Sol"],
  ["gpt-6-astra", "GPT-6 Astra"],
  ["gpt-6-sol", "GPT-6 Sol"],
  ["gpt-6-luna", "GPT-6 Luna"],
  ["gpt-5.6-luna", "GPT-5.6 Luna"],
];
/** CODEX_MODELS for a picker, like copilotGroups: one row of GPT models
 * (view::codex_model_groups). */
export const codexGroups = (models = agentModelList("codex")) => grouped(models, [["GPT", "gpt-", "GPT-"]]);
/** [id, label]: the models Antigravity offers (view::ANTIGRAVITY_MODELS). */
export const ANTIGRAVITY_MODELS = [
  ["gemini-4-neon", "Gemini 4 Neon"],
  ["gemini-4-carbon", "Gemini 4 Carbon"],
  ["gemini-4-hydrogen", "Gemini 4 Hydrogen"],
  ["gemini-pro-orchestrator-neon", "Orchestrator (Neon)"],
  ["gemini-pro-orchestrator", "Orchestrator (Carbon)"],
  ["gemini-pro-orchestrator-argon", "Orchestrator (Argon)"],
  ["claude-opus-5-5", "Claude Opus 5.5"],
  ["claude-sonnet-5-5", "Claude Sonnet 5.5"],
];
/** [caption, id prefix, label prefix] (view::antigravity_model_groups). */
const ANTIGRAVITY_GROUPS = [
  ["Gemini", "gemini-4", "Gemini "],
  ["Orchestrator", "gemini-pro-orchestrator", "Orchestrator "],
  ["Claude", "claude-", "Claude "],
];
/** ANTIGRAVITY_MODELS for a picker: rows of Gemini, Orchestrator and Claude
 * models (view::antigravity_model_groups). */
export const antigravityGroups = (models = agentModelList("antigravity")) => grouped(models, ANTIGRAVITY_GROUPS, true);
/** Claude Code's picker rows, [[family, alias, [[id, version]]]], versions
 * newest first (view::claude_families): from the list Claude Code gave the
 * daemon ("Opus 5.6"), else MODELS. */
export function claudeFamilies() {
  const listed = agentModels("claude");
  if (!listed.length) return FAMILIES.map(([fam, alias]) => [fam, alias, MODELS.filter((m) => m[1] === fam).map((m) => [m[0], m[2]])]);
  const out = [];
  for (const x of listed) {
    const name = x.name || x.id;
    const mm = name.match(/^(.*) (\d\S*)$/);
    const fam = mm ? mm[1] : name;
    let f = out.find((r) => r[0] === fam);
    if (!f) out.push((f = [fam, fam.toLowerCase(), []]));
    f[2].push([x.id, mm ? mm[2] : name]);
  }
  const key = (v) => v.split(".").map((n) => parseInt(n, 10) || 0);
  const newer = (a, b) => {
    const x = key(a[1]);
    const y = key(b[1]);
    for (let i = 0; i < Math.max(x.length, y.length); i++) {
      const d = (y[i] ?? -1) - (x[i] ?? -1);
      if (d) return d;
    }
    return 0;
  };
  for (const f of out) f[2].sort(newer);
  return out;
}
/** The model rows of a picker for a backend other than Claude Code
 * (view::model_groups); [] for Claude. */
export const modelGroups = (backend) =>
  backend === "copilot"
    ? copilotGroups()
    : backend === "codex"
      ? codexGroups()
      : backend === "antigravity"
        ? antigravityGroups()
        : backend === "opencode"
          ? agentModelGroups(agentModels("opencode"))
          : [];
/** The models an agent lists at run time (backends::lists_models: OpenCode),
 * [{id, name, provider}]; [] until the daemon has them. */
export const agentModels = (backend) => S.agentModels[backend] ?? [];
/** "OpenRouter / Claude Opus 5" (AgentModel::full_name). */
export const fullModelName = (m) => (m.provider ? `${m.provider} / ${m.name}` : m.name);
/** The provider caption of a listed model: its name, else its id's prefix. */
const providerOf = (m) => m.provider || (m.id.includes("/") ? m.id.split("/")[0] : "Other");
/** `models` in modelGroups' shape, one row per provider in the order they
 * first appear: [[provider, [[id, name, full name]]]]. */
export function agentModelGroups(models) {
  const out = new Map();
  for (const m of models) {
    const p = providerOf(m);
    if (!out.has(p)) out.set(p, []);
    out.get(p).push([m.id, m.name || m.id, fullModelName(m)]);
  }
  return [...out];
}
/** The models matching `query`: every word in the id, name or provider
 * (case-insensitive), at most `cap`, grouped by provider. `more` counts the
 * matches left out. An empty query matches nothing (the picker shows the
 * providers instead). */
export function searchModels(models, query, cap = 60) {
  const ws = query.toLowerCase().split(/\s+/).filter(Boolean);
  if (!ws.length) return { groups: [], more: 0 };
  const hits = models.filter((m) => {
    const hay = `${m.id} ${m.name} ${m.provider ?? ""}`.toLowerCase();
    return ws.every((w) => hay.includes(w));
  });
  return { groups: agentModelGroups(hits.slice(0, cap)), more: Math.max(0, hits.length - cap) };
}
/** Claude Code's effort levels (view::EFFORTS). */
export const EFFORTS = [
  ["low", "Low"],
  ["medium", "Medium"],
  ["high", "High"],
  ["xhigh", "Extra high"],
  ["max", "Max"],
];
/** The effort levels a backend takes (backends::efforts): Codex adds
 * `ultra`; Antigravity stops at `xhigh`; OpenCode's depend on the model
 * (see threadEfforts). */
export const effortsOf = (backend) =>
  backend === "codex"
    ? [...EFFORTS, ["ultra", "Ultra"]]
    : backend === "antigravity"
      ? EFFORTS.slice(0, 4)
      : backend === "opencode"
        ? []
        : EFFORTS;

/** A level's label (backends::effort_name): Burrow's own, else the value
 * capitalised (`minimal` → "Minimal"). */
export const effortName = (v) => {
  const known = effortsOf("codex").find((x) => x[0] === v)?.[1];
  if (known) return known;
  const w = v.replace(/[_-]/g, " ");
  return w.charAt(0).toUpperCase() + w.slice(1);
};

/** The effort levels a thread offers now (backends::thread_efforts): the
 * backend's, or for OpenCode those its model reported (`Thread::efforts`). */
export const threadEfforts = (backend, reported) =>
  backend === "opencode" ? (reported ?? []).map((v) => [v, effortName(v)]) : effortsOf(backend);

/** The effort levels the composer offers (view::offered_efforts):
 * threadEfforts, or for an OpenCode session that has reported none yet
 * those the daemon's probe listed for `model` (none: the model new sessions
 * start on). */
export const offeredEfforts = (backend, reported, model) => {
  if (backend !== "opencode" || reported?.length) return threadEfforts(backend, reported);
  const want = model?.trim();
  const m = agentModels(backend).find((x) => (want ? x.id === want : x.default));
  return threadEfforts(backend, m?.efforts);
};

/** Everything the client knows: daemon state, then UI state. */
export const S = {
  threads: new Map(),
  settings: new Map(),
  features: [],
  /** backend → [{id, name, provider}]: the models agents list at run time
   * (Snapshot `agent_models`, `agent_models` events). */
  agentModels: {},
  /** backend → {backend, checked_at, limits, error}: the agents' quota
   * use (Snapshot `usage`, `agent_usage` events). */
  usage: {},
  topics: [],
  /** thread → {messages, loaded, sent}; only for threads with a pane (the
   * conversation keeps a few). `sent` is a prompt sent from here whose
   * record hasn't arrived yet (one the daemon queued shows in the queue). */
  transcripts: new Map(),
  /** "thread/task" → {messages, loaded, ver}: the subagent trace open
   * (SPEC §6.8b), read with ReadTrace. */
  traces: new Map(),
  /** thread → streaming blocks [{id, kind, text, done}], for every thread
   * (one opened mid-reply shows the whole block), until their records
   * arrive or the turn ends. */
  live: new Map(),
  /** branch → the conclusion whose "Refines the conclusion" chip was
   * closed (a new conclusion shows it again). */
  noRefine: new Map(),
  /** User messages whose Burrow note is unfolded. */
  openNotes: new Set(),
  importable: null,
  /** The navigator's state (docs/NAVIGATOR.md) while its view shows. */
  navigator: null,
  /** Bumped on every thread change (memoises `kids`). */
  ver: 0,
  connected: false,

  focus: null,
  /** A branch waiting for its first message: {parent, uuid, start, end,
   * quote} for a passage, {parent, checkpoint: true, at?} for a checkpoint
   * (`at`: a reply ending the turn to branch after; none: the latest). */
  branch: null,
  /** A new session being written: its folder, and the options picked
   * (model/effort null: the Settings defaults). */
  newRoot: null,
  newOpts: { model: null, effort: null, ultracode: false },
  /** The validated selection under the Branch bar. */
  selection: null,
  /** [thread, uuid] of the prompt being edited. */
  editing: null,
  /** A new session or branch sent and not answered yet, shown at once:
   * {title, prompt, quote}. Going elsewhere drops it. */
  opening: null,
  attachments: [],
  openActivity: new Set(),
  /** Tool steps unfolded to their whole command: "<activity key>#<index>". */
  openSteps: new Set(),
  expanded: new Set(),
  /** Topic key → shown open (true) or folded (false), where the user chose;
   * otherwise hot topics and the loose sessions are open. */
  topicFolds: new Map(),
  /** Topics listing all their trees. */
  allTopics: new Set(),
  quietOpen: false,
  /** Topics a search shows all matches of. */
  allMatches: new Set(),
  archivedOpen: false,
  filter: "",
};

/** The key of subagent `task`'s trace in `thread` (`burrow_client::trace_key`). */
export const traceKey = (thread, task) => `${thread}/${task}`;

/** A workflow agent's trace id: its workflow task and label
 * (`tasks::workflow_agent_id`). */
export const workflowAgentId = (workflow, label) => `${workflow}/${label}`;

/** The task of a trace; for a workflow agent, its workflow and the agent. */
export function taskOf(thread, task) {
  const tasks = S.threads.get(thread)?.tasks || [];
  const t = tasks.find((x) => x.id === task);
  if (t) return { task: t };
  const i = task.indexOf("/");
  if (i < 0) return null;
  const flow = tasks.find((x) => x.id === task.slice(0, i));
  if (!flow) return null;
  const label = task.slice(i + 1);
  return { task: flow, agent: (flow.agents || []).find((a) => a.label === label) || { label, state: "finished" } };
}

/** Whether the agent stops one background task alone (`backends::can_stop_task`). */
export const canStopTask = (backend) => backend === "claude" || backend === "codex";

/** Actions app.js registers, so modules can navigate without import cycles. */
export const A = {};

/** A setting's value; the Snapshot carries every one, defaults included. */
export const setting = (k) => S.settings.get(k) ?? "";
export const hasFeature = (f) => S.features.includes(f);

/** `id`'s transcript entry, made (empty, not loaded) when missing. */
export function transcript(id) {
  let t = S.transcripts.get(id);
  if (!t) S.transcripts.set(id, (t = { messages: [], loaded: false }));
  return t;
}

/** `id`'s streaming blocks. */
export const liveOf = (id) => S.live.get(id) || [];

/** Live blocks whose record is among `messages` are dropped, and so are
 * blocks done streaming once any record arrives: the daemon reads the
 * transcript after a block ends, so its record, if it has one, is among
 * them. Some never match one (Copilot's reasoning, its "Info:" lines). */
function dropArrived(id, messages) {
  const live = S.live.get(id);
  if (!live || !messages.length) return;
  const arrived = new Set();
  for (const m of messages) if (m.api_id != null) arrived.add(`${m.api_id}#${m.block_index}`);
  const left = live.filter((l) => !l.done && !arrived.has(l.id));
  if (left.length) S.live.set(id, left);
  else S.live.delete(id);
}

/** Applies one daemon event; returns cues ([kind, thread]) for the UI:
 * needs_input, finished, failed, flash, and reload (send OpenThread). */
export function apply(ev) {
  const cues = [];
  const tr = S.transcripts.get(ev.thread);
  switch (ev.type) {
    case "snapshot":
      S.features = ev.features || [];
      S.agentModels = Object.fromEntries((ev.agent_models || []).map((l) => [l.backend, l.models]));
      S.usage = Object.fromEntries((ev.usage || []).map((u) => [u.backend, u]));
      S.topics = ev.topics || [];
      S.threads = new Map(ev.threads.map((t) => [t.id, t]));
      S.settings = new Map(ev.settings);
      S.ver++;
      // Kept for display, reloaded on the next OpenThread.
      for (const t of S.transcripts.values()) t.loaded = false;
      S.live.clear();
      break;
    case "agent_models":
      S.agentModels[ev.backend] = ev.models || [];
      break;
    case "agent_usage":
      S.usage = Object.fromEntries((ev.usage || []).map((u) => [u.backend, u]));
      break;
    case "topics":
      S.topics = ev.topics;
      break;
    case "navigator":
      S.navigator = ev.state;
      break;
    case "threads_removed":
      for (const id of ev.threads) S.threads.delete(id);
      S.ver++;
      break;
    case "thread_updated": {
      const prev = S.threads.get(ev.thread.id);
      S.threads.set(ev.thread.id, ev.thread);
      S.ver++;
      // Sent as the turn began: the daemon queued it, and the queue shows it.
      const sent = S.transcripts.get(ev.thread.id);
      if (sent?.sent != null && ev.thread.queued?.some((q) => q.text === sent.sent)) sent.sent = null;
      if (prev?.state !== "needs_input" && ev.thread.state === "needs_input")
        cues.push(["needs_input", ev.thread.id]);
      break;
    }
    case "transcript": {
      const t = transcript(ev.thread);
      t.messages = ev.messages;
      t.loaded = true;
      t.opening = false;
      if (t.messages.some((m) => m.role === "user" && m.markdown === t.sent)) t.sent = null;
      // A new thread's prompt shows until Claude has written it.
      if (t.seeded && t.messages.some((m) => m.role === "user" && m.kind === "text")) t.sent = t.seeded = null;
      dropArrived(ev.thread, ev.messages);
      break;
    }
    case "trace": {
      const t = S.traces.get(traceKey(ev.thread, ev.task));
      if (!t) break;
      // Out of step (the trace was read again from its start meanwhile):
      // read it whole.
      if (ev.from > t.messages.length) {
        cues.push(["retrace", ev.thread, ev.task]);
        break;
      }
      t.messages.length = ev.from;
      t.messages.push(...ev.messages);
      t.loaded = true;
      t.ver++;
      break;
    }
    case "messages_appended":
      dropArrived(ev.thread, ev.messages);
      if (!tr) break;
      for (const m of ev.messages) {
        const i = tr.messages.findLastIndex((x) => x.uuid === m.uuid);
        if (i >= 0) tr.messages[i] = m;
        else tr.messages.push(m);
        if (m.role === "user" && m.kind === "text") tr.sent = null;
      }
      break;
    case "transcript_tail":
      dropArrived(ev.thread, ev.messages);
      if (!tr) break;
      // Out of step: reloaded by an OpenThread (one is on its way already
      // when the transcript wasn't loaded).
      if (ev.from > tr.messages.length) {
        if (tr.loaded) cues.push(["reload", ev.thread]);
        tr.loaded = false;
      } else {
        tr.messages.length = ev.from;
        tr.messages.push(...ev.messages);
        if (ev.messages.some((m) => m.role === "user" && m.kind === "text")) tr.sent = null;
      }
      break;
    case "delta": {
      const live = liveOf(ev.thread);
      const l = live.find((x) => x.id === ev.live_id);
      if (l) l.text += ev.text;
      else S.live.set(ev.thread, [...live, { id: ev.live_id, kind: ev.kind, text: ev.text, done: false }]);
      break;
    }
    case "live_html": {
      // The finished paragraphs of a streaming text block, rendered.
      const l = liveOf(ev.thread).find((x) => x.id === ev.live_id);
      if (l && ev.len <= l.text.length) Object.assign(l, { html: ev.html, htmlLen: ev.len });
      break;
    }
    case "streaming":
      // The blocks streaming when the transcript just opened was read, with
      // their text so far: what was held of them may lack their start.
      S.live.set(
        ev.thread,
        ev.blocks.map((b) => ({ id: b.live_id, kind: b.kind, text: b.text, done: !!b.done })),
      );
      break;
    case "message_complete": {
      const l = liveOf(ev.thread).find((x) => x.id === ev.live_id);
      if (l) l.done = true;
      break;
    }
    case "turn_complete":
      S.live.delete(ev.thread);
      cues.push([ev.is_error ? "failed" : "finished", ev.thread]);
      break;
    case "importable":
      S.importable = ev.projects;
      break;
    case "settings":
      S.settings = new Map(ev.settings);
      break;
    case "error":
      if (ev.code === "overlap" && ev.thread) cues.push(["flash", ev.thread]);
      break;
  }
  return cues;
}

// -- threads

let kidsVer = -1;
let kidsMap = new Map();
/** Children of `id`, from an index rebuilt once per thread change. */
export function kids(id) {
  if (kidsVer !== S.ver) {
    kidsMap = new Map();
    for (const t of S.threads.values()) {
      if (t.parent_id == null) continue;
      const v = kidsMap.get(t.parent_id);
      if (v) v.push(t);
      else kidsMap.set(t.parent_id, [t]);
    }
    kidsVer = S.ver;
  }
  return kidsMap.get(id) || [];
}

/** `parent`'s branches marked for it (docs/CONCLUSIONS.md), oldest first. */
export function markedKids(parent) {
  return kids(parent)
    .filter((t) => t.marked)
    .sort((a, b) => a.created_at - b.created_at);
}

/** Its conclusion is still to come: a message to the parent waits. */
export const conclusionPending = (t) => t.marked && ["waiting", "writing"].includes(t.concluding?.state);

/** A message sent in `t` now refines its conclusion (the chip wasn't closed). */
export const refining = (t) =>
  !!t?.conclusion && !t.conclusion.stale && S.noRefine.get(t.id) !== t.conclusion.message_uuid;

/** A branch (not a session continued on another agent). */
export const isBranch = (t) => !!t?.anchor && !t.anchor.handover;

/** Archived itself or below an archived thread: left out of the drawer,
 * Active and the unread counts (view::is_archived). */
export function isArchived(t) {
  for (let n = 0; t && n < 256; n++, t = S.threads.get(t.parent_id)) if (t.archived) return true;
  return false;
}

export const isBusy = (t) => t?.state === "running" || t?.state === "needs_input";
/** A failed thread whose session exists, so a message resumes it
 * (Thread::can_continue). A branch that failed before it started has none. */
export const canContinue = (t) =>
  t?.state === "error" && !!t.session_id && (!t.anchor || !!t.anchor.fork_at_uuid);
/** What Continue sends (CONTINUE_PROMPT). */
export const CONTINUE_PROMPT = "Continue.";
export const doneUnread = (t) => t.unread && t.state === "idle";

/** Highlight state (SPEC §6.3): running, needs, error or done. An idle
 * thread that never finished (no colour yet) still looks pending. */
export function hlKind(t) {
  if (t.archived) return "archived";
  if (t.state === "needs_input") return "needs";
  if (t.state === "error") return "error";
  return t.state === "idle" && t.color ? "done" : "running";
}

/** A thread's colour as CSS: its identity once done, else its state's. */
export function colorVar(t) {
  if (t.state === "idle" && t.color) return `var(--c-${t.color})`;
  return t.state === "error" ? "var(--c-error)" : "var(--c-pending)";
}

/** Passage highlights in `thread`'s transcript: uuid → [{child, start,
 * end, t}] sorted by start (view::highlights). */
export function highlights(thread) {
  const out = new Map();
  for (const c of kids(thread)) {
    const a = c.anchor;
    if (!a || a.checkpoint) continue;
    const v = out.get(a.message_uuid) || [];
    v.push({ child: c.id, start: a.start, end: a.end, t: c });
    out.set(a.message_uuid, v);
  }
  for (const v of out.values()) v.sort((x, y) => x.start - y.start);
  return out;
}

/** How a thread is named: by the name its agent or the user gave it; else a
 * branch by its quote, a checkpoint branch by its question, a root by its
 * title (view::label). */
export function label(t, n) {
  const a = t?.anchor;
  if (named(t)) return a?.checkpoint ? `⑂ ${words(t.title, n + 1)}` : words(t.title, n + 1);
  if (a?.checkpoint) return `⑂ ${words(t.question || t.title || "checkpoint", n)}`;
  if (a) return `“${words(a.quote, n)}”`;
  return t?.title ? words(t.title, n + 1) : "Untitled";
}

/** Named by its agent or the user, not after its first message or quote. */
const named = (t) => !!t?.title?.trim() && !!t.title_source && t.title_source !== "derived";

const byCreation = (a, b) => a.created_at - b.created_at || (a.id < b.id ? -1 : 1);

/** The message after which a checkpoint's branch point is drawn: the last
 * message of its anchor's turn. */
function checkpointAfter(tr, a) {
  const turn = tr.messages.find((m) => m.uuid === a.message_uuid)?.turn;
  if (turn == null) return null;
  return tr.messages.findLast((m) => m.turn === turn)?.uuid ?? null;
}

/** Checkpoint branches of `thread` by the message they follow ("" when it
 * isn't loaded), each group in creation order (view::checkpoints). */
export function checkpoints(thread) {
  const tr = S.transcripts.get(thread);
  const out = new Map();
  for (const k of kids(thread).filter((c) => c.anchor?.checkpoint).sort(byCreation)) {
    const after = (tr && checkpointAfter(tr, k.anchor)) || "";
    const v = out.get(after) || [];
    v.push(k);
    out.set(after, v);
  }
  return out;
}

/** The replies a checkpoint branch can start after: the last assistant
 * text of each turn, except a turn still running (view::reply_fork_points). */
export function replyForkPoints(thread) {
  const tr = S.transcripts.get(thread);
  const out = new Set();
  if (!tr) return out;
  const state = S.threads.get(thread)?.state;
  const busy = state === "running" || state === "needs_input";
  const lastTurn = tr.messages.at(-1)?.turn;
  const seen = new Set();
  for (let i = tr.messages.length - 1; i >= 0; i--) {
    const m = tr.messages[i];
    if (m.role !== "assistant" || m.kind !== "text" || m.unanchorable != null) continue;
    if ((busy && m.turn === lastTurn) || seen.has(m.turn)) continue;
    seen.add(m.turn);
    out.add(m.uuid);
  }
  return out;
}

/** The message a reply question's option sends (view::reply_choice): the
 * option, or, when the reply asks several questions with options, the
 * question quoted above it. */
export function replyChoice(questions, qi, option) {
  const several = questions.filter((q) => q.options?.length).length > 1;
  const q = questions[qi];
  return several && q ? `> ${q.title.trim().replaceAll("\n", "\n> ")}\n\n${option}` : option;
}

/** How editing user message `uuid` goes (view::edit_target): a new branch,
 * {parent, at} for a checkpoint, {cwd} for a new session, or null when it
 * can't be edited. */
export function editTarget(thread, uuid) {
  const t = S.threads.get(thread);
  const msgs = S.transcripts.get(thread)?.messages || [];
  const i = msgs.findIndex((m) => m.uuid === uuid);
  if (!t || i < 0 || msgs[i].role !== "user" || msgs[i].kind !== "text") return null;
  const prev = msgs
    .slice(0, i)
    .findLast((m) => m.kind === "text" && m.unanchorable == null);
  if (prev) return { parent: thread, at: prev.uuid };
  if (t.anchor?.checkpoint) return { parent: t.anchor.parent_id, at: t.anchor.message_uuid };
  return t.anchor ? null : { cwd: t.cwd };
}

/** A queued reply's send button: "Send now" adds it to the running turn
 * when the thread's agent takes messages during a turn (`steerable`, set by
 * the daemon), else "Stop and send" stops the turn first. */
export function sendNowButton(thread) {
  return thread?.steerable ? { label: "Send now", icon: "send" } : { label: "Stop and send", icon: "stop" };
}

// -- main line (SPEC §6.2d)

/** The checkpoint branch `thread`'s main line goes on in, if one was made
 * main and is still there to show (view::main_branch). */
export function mainBranch(thread) {
  const id = S.threads.get(thread)?.main_branch;
  const b = id && S.threads.get(id);
  return b && !b.archived && b.parent_id === thread && b.anchor?.checkpoint && !b.anchor.handover ? b : null;
}

/** What opening `thread` shows: the thread its main line ends in. */
export function mainLine(thread) {
  let cur = thread;
  for (let i = 0; i < 64; i++) {
    const b = mainBranch(cur);
    if (!b) break;
    cur = b.id;
  }
  return cur;
}

/** Whether `thread` is its parent's main line. */
export function isMain(thread) {
  const p = S.threads.get(thread)?.parent_id;
  return !!p && mainBranch(p)?.id === thread;
}

/** Where the main line `thread` is on starts (view::main_top). */
export function mainTop(thread) {
  let cur = thread;
  for (let i = 0; i < 64 && isMain(cur); i++) cur = S.threads.get(cur).parent_id;
  return cur;
}

/** The earlier parts of the main line `thread` is on, top first
 * (view::main_earlier): {thread, upto (null while loading), after, next}. */
export function mainEarlier(thread) {
  const out = [];
  let cur = thread;
  while (out.length < 64 && isMain(cur)) {
    const t = S.threads.get(cur);
    const tr = S.transcripts.get(t.parent_id);
    let upto = null;
    let after = null;
    if (tr && (tr.loaded || tr.messages.length)) {
      after = checkpointAfter(tr, t.anchor);
      if (after) upto = tr.messages.findIndex((m) => m.uuid === after) + 1;
      else if (tr.loaded) upto = 0;
    }
    out.push({ thread: t.parent_id, upto, after, next: cur });
    cur = t.parent_id;
  }
  return out.reverse();
}

/** The first prompt of `thread` after record `after` (view::prompt_after). */
export function promptAfter(thread, after) {
  const msgs = S.transcripts.get(thread)?.messages || [];
  const i = msgs.findIndex((m) => m.uuid === after);
  if (i < 0) return null;
  return msgs.slice(i + 1).find((m) => m.role === "user" && m.kind === "text")?.markdown ?? null;
}

// -- transcript items

function toolName(raw) {
  const m = /^mcp__(.+?)__(.+)$/.exec(raw);
  return m ? [m[1], m[2]] : [null, raw];
}

/** Messages, with runs of thinking and tool steps folded into one activity
 * ({key, steps}) each (view::transcript_items). A step is {text} for
 * thinking or {tool, server, detail, files, result: [preview, isError] | null}. */
export function items(messages) {
  const out = [];
  let ids = [];
  for (const m of messages) {
    const last = out[out.length - 1];
    if (m.kind === "text" || m.kind === "notice") {
      out.push({ m });
      ids = [];
      continue;
    }
    if (m.kind === "tool_result") {
      if (!last?.steps) continue;
      last.last = m.uuid;
      let p = ids.indexOf(m.tool_use_id);
      if (p < 0) p = last.steps.findLastIndex((s) => s.tool && !s.result);
      const s = last.steps[p];
      if (s?.tool) s.result = [oneLine(m.markdown, 220), m.is_error];
      if (m.images?.length) (last.shown ??= []).push(m);
      continue;
    }
    let step;
    let id = null;
    if (m.kind === "thinking") step = { text: m.markdown };
    else {
      const [server, tool] = toolName(m.name);
      // The summary holds one line of a long command; `detail` all of it.
      let d = m.detail ?? m.markdown;
      if (m.detail == null && d.startsWith(m.name)) d = d.slice(m.name.length).replace(/^:/, "");
      step = { tool, server, detail: d.trim(), files: m.files || [], result: null };
      id = m.tool_use_id;
    }
    // `last`: its latest record, where a checkpoint row after it goes.
    if (last?.steps) {
      last.steps.push(step);
      last.last = m.uuid;
    } else {
      ids = [];
      out.push({ key: m.uuid, last: m.uuid, steps: [step] });
    }
    ids.push(id);
  }
  return out;
}

/** A command's first line, " …" marking the lines it leaves out
 * (view::first_line). */
export function firstLine(s) {
  const t = s.trim();
  const n = t.indexOf("\n");
  return n < 0 ? t : `${t.slice(0, n).trimEnd()} …`;
}

/** `path` as seen from the folder `cwd` (view::relative_to). */
export function relativeTo(path, cwd) {
  const c = (cwd || "").replace(/\/+$/, "");
  return c && path.startsWith(c + "/") && path.length > c.length + 1 ? path.slice(c.length + 1) : path;
}

/** "Used 4 tools · kagi_search, navigate" (Activity::summary). */
export function activitySummary(a) {
  const names = [...new Set(a.steps.filter((s) => s.tool).map((s) => s.tool))];
  const n = a.steps.filter((s) => s.tool).length;
  if (!n) return "Thought";
  const verb = a.steps.some((s) => !s.tool) ? "Thought, used" : "Used";
  const more = names.length > 3 ? ", …" : "";
  return `${verb} ${n === 1 ? "1 tool" : `${n} tools`} · ${names.slice(0, 3).join(", ")}${more}`;
}

/** The tool call still waiting for its result, if any. */
export const runningStep = (a) => a.steps.findLast((s) => s.tool && !s.result);

// -- left bar (§6.5)

function node(t) {
  const ch = kids(t.id).filter((c) => !c.archived).sort(byCreation).map(node);
  return {
    t,
    ch,
    latest: ch.reduce((m, c) => Math.max(m, c.latest), t.updated_at),
    running: t.state === "running" || ch.some((c) => c.running),
    needs: t.state === "needs_input" || ch.some((c) => c.needs),
    unread: ch.reduce((n, c) => n + c.unread + (doneUnread(c.t) ? 1 : 0), 0),
    // Pinned in this subtree, itself included.
    todo: (t.todo ? 1 : 0) + ch.reduce((n, c) => n + c.todo, 0),
  };
}

/** One entry per tree: those with something pinned first, then most
 * recently active first (view::trees). */
export function trees() {
  const roots = [...S.threads.values()].filter((t) => t.parent_id == null && !t.archived).map(node);
  return roots.sort(
    (a, b) =>
      (b.todo > 0) - (a.todo > 0) ||
      b.latest - a.latest ||
      b.t.created_at - a.t.created_at ||
      (b.t.id < a.t.id ? -1 : 1),
  );
}

/** The Claude desktop app's folder-less chats, which share no folder. */
const isScratch = (cwd) => cwd.includes("/scratch-workspaces/");

/** Done & unread threads in a tree, its root included. */
const treeUnread = (n) => n.unread + (doneUnread(n.t) ? 1 : 0);

/** Something in it runs, waits on the user, is unread or pinned: it shows
 * however old it is (TreeNode::wants_attention). */
export const wantsAttention = (n) => n.running || n.needs || n.todo > 0 || treeUnread(n) > 0;

/** Trees a topic shows before "Show all" (view::TOPIC_TREES). */
export const TOPIC_TREES = 3;
const DAY = 24 * 60 * 60 * 1000;
/** No activity for this long makes a topic quiet. */
const QUIET_MS = 14 * DAY;
/** Topics active this recently are hot, this many at most; after some days
 * away the latest few still are. */
const HOT_MS = 3 * DAY;
const HOT_MAX = 6;
const HOT_MIN = 3;

function group(kind, key, name, latest) {
  return { kind, key, name, trees: [], latest, running: false, needs: false, unread: 0, todo: 0, hot: false, quiet: false };
}

function push(g, n) {
  g.trees.push(n);
  g.latest = Math.max(g.latest, n.latest);
  g.running ||= n.running;
  g.needs ||= n.needs;
  g.unread += treeUnread(n);
  g.todo += n.todo;
}

/** A group's trees to list: the latest `first` and all that want attention,
 * or every one (`all`) (TopicGroup::shown_first). */
export const shownTrees = (g, all, first = TOPIC_TREES) => g.trees.filter((n, i) => all || i < first || wantsAttention(n));

/** Every topic, most recently active first, the quiet ones after the rest;
 * then the loose sessions and the imported ones, when there are any
 * (view::topics). Each is {kind: "topic" | "loose" | "imported", key, name,
 * trees, latest, running, needs, unread, todo, hot, quiet}. */
export function topicGroups(now = Date.now()) {
  const out = S.topics.map((t) => group("topic", t.id, t.name, 0));
  const at = new Map(S.topics.map((t, i) => [t.id, out[i]]));
  const loose = group("loose", "loose", "Loose", 0);
  const imported = group("imported", "imported", "Imported", 0);
  // By recency alone: what is pinned shows anyway.
  for (const n of trees().sort((a, b) => b.latest - a.latest)) {
    const g = at.get(n.t.topic);
    // A colour: it ran a turn here since.
    if (g) push(g, n);
    else if (n.t.imported && !n.t.color && !n.ch.length && !wantsAttention(n)) push(imported, n);
    else push(loose, n);
  }
  // Being made isn't activity: filing makes topics for old sessions.
  S.topics.forEach((t, i) => {
    const g = out[i];
    if (!g.trees.length) g.latest = t.created_at;
    g.quiet = now - g.latest > QUIET_MS && !g.trees.some(wantsAttention);
  });
  out.sort((a, b) => a.quiet - b.quiet || b.latest - a.latest);
  out.forEach((g, i) => (g.hot = !g.quiet && i < (now - g.latest < HOT_MS ? HOT_MAX : HOT_MIN)));
  return [...out, ...[loose, imported].filter((g) => g.trees.length)];
}

/** The header of a session being started, filed under `topic` when given. */
export const newSessionTitle = (cwd, topic) => {
  const name = S.topics.find((t) => t.id === topic)?.name;
  return name ? `New session in ${name}` : "New session";
};

/** The folder a new session in topic `id` starts in: that of its latest
 * session, else the default folder. */
export function topicFolder(id) {
  let best = null;
  for (const t of S.threads.values())
    if (t.parent_id == null && t.topic === id && !t.archived && (!best || t.updated_at > best.updated_at)) best = t;
  return best?.cwd || setting("default_folder") || null;
}

/** The trees whose title, topic, branch quotes, questions and last answer
 * lines, or folder hold every word of `query`, under their topics: in each
 * the most recently active first, and the topics by their latest match
 * (view::search_groups). */
export function searchGroups(query) {
  const ws = query.toLowerCase().split(/\s+/).filter(Boolean);
  const names = new Map(S.topics.map((t) => [t.id, t.name]));
  const hay = (n) => [n.t.title, n.t.question, n.t.anchor?.quote, n.t.last_answer_line, ...n.ch.map(hay)].filter(Boolean).join("\n");
  const groups = new Map();
  for (const n of trees().sort((a, b) => b.latest - a.latest)) {
    const name = names.get(n.t.topic);
    const s = `${n.t.cwd}\n${name ?? ""}\n${hay(n)}`.toLowerCase();
    if (!ws.every((w) => s.includes(w))) continue;
    const key = name == null ? "" : n.t.topic;
    // The first one in is its latest, so the groups are in order too.
    if (!groups.has(key)) groups.set(key, { key, name: name ?? "Loose", trees: [] });
    groups.get(key).trees.push(n);
  }
  return [...groups.values()];
}

/** Running, needs input, or done & unread, across all trees, newest first. */
export function activeRows() {
  return [...S.threads.values()]
    .filter((t) => (isBusy(t) || t.unread) && !isArchived(t))
    .sort((a, b) => b.updated_at - a.updated_at)
    .map((t) => ({
      t,
      label: t.anchor && !t.anchor.checkpoint && !named(t) ? words(t.anchor.quote, 6) : t.anchor ? label(t, 6) : t.title || "",
      tree: S.threads.get(t.tree_id)?.title || "Untitled",
    }));
}

// -- navigation cues (§6.7)

/** Root → … → `id`. */
export function breadcrumb(id) {
  const out = [];
  for (let t = S.threads.get(id); t && out.length < 256; t = S.threads.get(t.parent_id)) out.unshift(t);
  return out;
}

/** Done & unread threads below `id` (the Up badge). */
export const unreadBelow = (id) =>
  kids(id).reduce((n, c) => n + (c.archived ? 0 : (doneUnread(c) ? 1 : 0) + unreadBelow(c.id)), 0);

/** Done & unread threads anywhere: "(n) Burrow". */
export function unreadTotal() {
  let n = 0;
  for (const t of S.threads.values()) if (doneUnread(t) && !isArchived(t)) n++;
  return n;
}

/** Where a root sits: its topic, or its folder when it is loose. */
export const rootContext = (t) =>
  S.topics.find((x) => x.id === t.topic)?.name ??
  (isScratch(t.cwd) ? "Scratch chats" : t.cwd.replace(/\/+$/, "").split("/").pop() || t.cwd);

/** Where a thread sits, for a row outside the trees: a root's topic or
 * folder, a branch's tree (view::context). */
const context = (t) => (t.parent_id == null ? rootContext(t) : S.threads.get(t.tree_id)?.title || "Untitled");

/** Threads archived themselves, most recently archived first, with where
 * they sit (view::archived_rows). */
export function archivedRows() {
  return [...S.threads.values()]
    .filter((t) => t.archived)
    .sort((a, b) => b.updated_at - a.updated_at || (b.id < a.id ? -1 : 1))
    .map((t) => ({ t, context: context(t) }));
}

/** Pinned threads, archived ones aside, oldest first (view::todo_rows). */
export function todoRows() {
  return [...S.threads.values()]
    .filter((t) => t.todo && !isArchived(t))
    .sort((a, b) => a.created_at - b.created_at || (a.id < b.id ? -1 : 1))
    .map((t) => ({ t, context: context(t) }));
}

/** The five threads the user last opened or wrote in, branches on their
 * own, latest first (view::recent_rows). */
export function recentRows() {
  return [...S.threads.values()]
    .filter((t) => t.visited_at && !isArchived(t))
    .sort((a, b) => b.visited_at - a.visited_at || (b.id < a.id ? -1 : 1))
    .slice(0, 5)
    .map((t) => ({ t, context: context(t) }));
}

// -- models

/** "Opus 5.5", "Opus (latest)", "Default model" (view::model_label). */
export function modelLabel(id) {
  id = (id || "").trim();
  if (!id) return "Default model";
  const m = MODELS.find((x) => x[0] === id);
  if (m) return `${m[1]} ${m[2]}`;
  const c =
    COPILOT_MODELS.find((x) => x[0] === id) ??
    CODEX_MODELS.find((x) => x[0] === id) ??
    ANTIGRAVITY_MODELS.find((x) => x[0] === id);
  if (c) return c[1];
  const f = FAMILIES.find((x) => x[1] === id.toLowerCase());
  if (f) return `${f[0]} (latest)`;
  for (const list of Object.values(S.agentModels)) {
    const a = list.find((x) => x.id === id);
    if (a) return a.name || a.id;
  }
  // An OpenCode id not listed (yet): the model part of provider/model.
  return id.includes("/") ? id.slice(id.indexOf("/") + 1) : id;
}

/** The agents new sessions can run on, in the order the composer's pill
 * cycles through them (view::offered_backends). Claude Code is left out on
 * a host that doesn't have it (`no_claude`), unless nothing else is there. */
export const offeredBackends = () => {
  const others = ["copilot", "codex", "antigravity", "opencode"].filter((b) => hasFeature(b));
  return hasFeature("no_claude") && others.length ? others : ["claude", ...others];
};
/** The agent after `b` in the list, back to the first after the last
 * (view::next_backend). */
export function nextBackend(b) {
  const all = offeredBackends();
  const i = all.indexOf(b);
  return all[i < 0 ? 0 : (i + 1) % all.length];
}
/** The agent new sessions run on: the setting when offered, else the first
 * offered (view::default_backend). */
export const defaultBackend = () => {
  const want = setting("default_backend");
  const all = offeredBackends();
  return all.includes(want) ? want : all[0];
};
/** The navigator sides Settings lets the user configure, with each side's
 * allowed agents, effective backend and effective model. */
export function navigatorSides() {
  if (!hasFeature("navigator")) return [];
  const workWindow = hasFeature("work_window");
  const defs = workWindow
    ? [["work", "navigator_work_backend", "navigator_work_model"]]
    : hasFeature("profiles")
      ? [
          ["hobby", "navigator_backend", "navigator_model"],
          ["work", "navigator_work_backend", "navigator_work_model"],
        ]
      : [["", "navigator_backend", "navigator_model"]];
  const all = offeredBackends();
  return defs.map(([side, backendKey, modelKey]) => {
    let agents = all;
    if (side === "work" && !workWindow) {
      const cleared = all.filter((b) => hasFeature(`cleared:${b}`));
      if (cleared.length) agents = cleared;
    }
    const want = setting(backendKey);
    const backend = agents.includes(want) ? want : agents.includes("claude") ? "claude" : agents[0] || "claude";
    const model = setting(modelKey) || (backend === "claude" ? "opus" : "");
    return { side, backendKey, modelKey, agents, backend, model };
  });
}
/** A length of time in words: "under a minute", "45 min", "3 h 20 min",
 * "2 d 4 h" (view::span_words). */
const spanWords = (ms) => {
  const m = Math.floor(ms / 60000);
  if (m < 1) return "under a minute";
  if (m < 60) return `${m} min`;
  if (m < 1440) return m % 60 ? `${Math.floor(m / 60)} h ${m % 60} min` : `${m / 60} h`;
  const h = Math.floor(m / 60) % 24;
  return h ? `${Math.floor(m / 1440)} d ${h} h` : `${Math.floor(m / 1440)} d`;
};

/** `backend`'s quota use (view::usage_summary): `line` in a few words
 * ("5h 2% · week 17%"), `detail` one line per limit with its reset, and
 * `maxUsed`; null when the daemon reports none. A limit reset since it
 * was read counts as unused. */
export function usageSummary(backend, now = Date.now()) {
  const u = S.usage[backend];
  if (!u) return null;
  const used = (l) => (l.resets_at != null && l.resets_at <= now ? 0 : l.used);
  const parts = [];
  const detail = [];
  let group = null;
  for (const l of u.limits) {
    const g = l.group || "";
    const pct = `${Math.round(used(l))}%`;
    parts.push(group !== g && g ? `${g} ${l.window} ${pct}` : `${l.window} ${pct}`);
    group = g;
    const reset =
      l.resets_at == null ? "" : l.resets_at > now ? `, resets in ${spanWords(l.resets_at - now)}` : " (reset since)";
    detail.push(`${g ? `${g} ${l.window}` : l.window}: ${pct} used${reset}`);
  }
  const line = parts.length ? parts.join(" · ") : u.error ? `Usage unknown: ${u.error}` : "No limits reported";
  if (u.checked_at > 0) detail.push(`Checked ${spanWords(Math.max(0, now - u.checked_at))} ago`);
  if (u.error && u.limits.length) detail.push(`Last check failed: ${u.error}`);
  return { line, detail: detail.join("\n"), maxUsed: Math.max(0, ...u.limits.map(used)) };
}

/** The agent a new session in `cwd` starts on: that of the last session
 * started there (imported ones aside: their agent wasn't picked here), or,
 * for one filed under a `topic` with sessions, that of its last one,
 * whatever the folder; else the Settings default (view::default_backend_for). */
export function defaultBackendFor(topic, cwd) {
  const offered = offeredBackends();
  const norm = (p) => p.trim().replace(/\/+$/, "");
  const last = (keep) => {
    let best = null;
    for (const t of S.threads.values()) if (!t.imported && keep(t) && (!best || t.created_at > best.created_at)) best = t;
    return best && offered.includes(best.backend) ? best.backend : null;
  };
  return (
    (topic != null && last((t) => t.topic === topic)) ||
    (cwd != null && last((t) => t.parent_id == null && norm(t.cwd) === norm(cwd))) ||
    defaultBackend()
  );
}
export const backendLabel = (b) =>
  ({ copilot: "GitHub Copilot", codex: "Codex", antigravity: "Google Antigravity", opencode: "OpenCode" })[b] ?? "Claude Code";
/** "Claude", "Copilot", "Codex", "Antigravity", "OpenCode" (backends::short_label). */
export const backendShortLabel = (b) =>
  ({ copilot: "Copilot", codex: "Codex", antigravity: "Antigravity", opencode: "OpenCode" })[b] ?? "Claude";
/** The setting holding a backend's model for new sessions
 * (backends::model_setting). */
export const modelSetting = (b) =>
  ["copilot", "codex", "antigravity", "opencode"].includes(b) ? `${b}_default_model` : "default_model";
/** Each agent's permission modes, [value, label] (backends::permission_modes). */
export const PERMISSION_MODES = {
  claude: [
    ["inherit", "Claude's default"],
    ["default", "Ask"],
    ["acceptEdits", "Accept edits"],
    ["auto", "Auto"],
    ["plan", "Plan"],
  ],
  copilot: [
    ["inherit", "Copilot's default"],
    ["manual", "Ask"],
    ["assisted", "Assisted"],
    ["allow-all", "Allow all"],
  ],
  codex: [
    ["inherit", "Codex's default"],
    ["read-only", "Read only"],
    ["ask", "Ask"],
    ["auto", "Workspace"],
    ["auto-review", "Auto-review"],
    ["full-access", "Full access"],
  ],
  antigravity: [
    ["inherit", "Antigravity's default"],
    ["default", "Ask"],
    ["accept-edits", "Accept edits"],
    ["auto", "Auto"],
    ["plan", "Plan"],
  ],
  // OpenCode's primary agents (its `mode` option).
  opencode: [
    ["inherit", "OpenCode's default"],
    ["build", "Build"],
    ["plan", "Plan"],
  ],
};
/** Copilot's agent modes, [value, label] (backends::COPILOT_AGENT_MODES). */
export const COPILOT_AGENT_MODES = [
  ["agent", "Interactive"],
  ["plan", "Plan"],
  ["autopilot", "Autopilot"],
];
/** A Copilot thread's permission mode: agent mode and permissions in one
 * value (backends::copilot_mode). */
export const copilotMode = (agent, perms) => {
  perms ||= "inherit";
  return !agent || agent === "agent" ? perms : `${agent}+${perms}`;
};
/** [agent mode, permissions] of a Copilot value (backends::split_copilot_mode). */
export function splitCopilotMode(v) {
  if (!v) return ["agent", "inherit"];
  if (v === "plan") return ["plan", "manual"];
  if (v === "autopilot") return ["autopilot", "allow-all"];
  const i = v.indexOf("+");
  return i < 0 ? ["agent", v] : [v.slice(0, i), v.slice(i + 1)];
}
/** The mode a new session on `backend` gets from Settings, as the daemon
 * picks it ("inherit": the agent's own; view::default_permission_mode). */
export function defaultPermissionMode(backend) {
  const key = ["copilot", "codex", "antigravity"].includes(backend)
    ? `${backend}_permission_mode`
    : "default_permission_mode";
  let d = setting(key);
  if (backend === "copilot") d = copilotMode(setting("copilot_agent_mode"), d);
  return d || "inherit";
}
/** A permission mode as the composer's pill shows it ("Plan", "Autopilot ·
 * Assisted"), null for the agent's own default (backends::permission_label). */
export function permissionLabel(backend, v) {
  const modes = PERMISSION_MODES[backend] ?? PERMISSION_MODES.claude;
  const of = (p) => (p && p !== "inherit" ? (modes.find((m) => m[0] === p)?.[1] ?? null) : null);
  if (backend !== "copilot") return of(v);
  const [agent, perms] = splitCopilotMode(v);
  const a = agent !== "agent" ? (COPILOT_AGENT_MODES.find((m) => m[0] === agent)?.[1] ?? null) : null;
  const p = of(perms);
  return a && p ? `${a} · ${p}` : (a ?? p);
}
/** The command that continues a session in a terminal
 * (backends::resume_command). */
export const resumeCommand = (t) =>
  t.backend === "codex"
    ? `codex resume ${t.session_id}`
    : t.backend === "opencode"
      ? `opencode --session ${t.session_id}`
      : `${{ copilot: "copilot", antigravity: "agy" }[t.backend] ?? "claude"} --resume ${t.session_id}`;

export const effortLabel = (e) => effortsOf("codex").find((x) => x[0] === e)?.[1] ?? null;
