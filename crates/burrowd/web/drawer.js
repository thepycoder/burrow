// The sessions drawer (SPEC §6.5): Active, Pinned, Recent, a filter, the
// topics with their latest trees, as in the desktop's left bar; and the New session and Settings sheets it opens. A permanent left
// column on wide screens.

import { forgetToken, send } from "./conn.js";
import { effortRow, modelRows, choice, resetModelSearch } from "./composer.js";
import {
  A,
  PERMISSION_MODES,
  COPILOT_AGENT_MODES,
  S,
  activeRows,
  archivedRows,
  todoRows,
  colorVar,
  doneUnread,
  backendLabel,
  hasFeature,
  hlKind,
  rootContext,
  navigatorSides,
  offeredBackends,
  label,
  shownTrees,
  topicGroups,
  recentRows,
  searchGroups,
  setting,
} from "./model.js";
import { ago, folderName, h, icon, memo } from "./util.js";

const list = document.getElementById("dlist");
/** Trees "Show all" lists at most: the search finds the rest. */
const ALL_TREES = 100;

/** A state marker: identity colour once done, a pulse while running, a
 * ring while it needs input, red on error. */
function marker(t, kind = hlKind(t)) {
  const d = h(`i.dot.${kind}`);
  d.style.setProperty("--hc", colorVar(t));
  return d;
}

const badge = (n) => n > 0 && h("span.badge", { text: String(n), "aria-label": `${n} unread` });
const section = (text) => h("h3.sec", { text });
/** On a pinned thread; greyer on a collapsed tree when it's a branch below
 * that is. */
const pinBadge = (own) => h("span.pinned" + (own ? "" : ".below"), { title: own ? "Pinned" : "A branch below is pinned" }, icon("pin"));

/** A thread outside the trees, with where it sits under its name. */
const threadRow = (r, ...actions) =>
  h(
    "div.trow" + (S.focus === r.t.id ? ".on" : ""),
    null,
    h(
      "button.row",
      { type: "button", onclick: () => A.open(r.t.id) },
      marker(r.t, r.t.color || r.t.state !== "idle" ? undefined : "none"),
      h("span.two", null, h("span", { text: label(r.t, 6) }), h("small", { text: r.context })),
    ),
    ...actions,
  );

/** Matches shown of each topic before "Show all". */
const TOPIC_MATCHES = 8;

/** "Show all 12" / "Show fewer", for the group `key` of the set `open`. */
const more = (open, key, n) =>
  h(
    "button.more",
    {
      type: "button",
      onclick: () => {
        if (!open.delete(key)) open.add(key);
        render();
      },
    },
    open.has(key) ? "Show fewer" : `Show all ${n}`,
  );

export function render() {
  const out = [];
  const q = S.filter.trim();
  // A search shows only its matches.
  const active = q ? [] : activeRows();
  if (active.length) out.push(section("Active"));
  for (const r of active) {
    out.push(
      h(
        "button.row.arow",
        // SPEC §6.5: opens the parent at the highlight, not the branch.
        { type: "button", onclick: () => A.openFromActive(r.t.id) },
        marker(r.t),
        // A branch says which tree it is in; a session, its topic or folder.
        h("span.two", null, h("span", { text: r.label || "Untitled" }), h("small", { text: r.t.parent_id ? r.tree : rootContext(r.t) })),
      ),
    );
  }
  // Above the topics, so a read thread can't get lost.
  const pinned = q ? [] : todoRows();
  if (pinned.length) out.push(section(`Pinned (${pinned.length})`));
  for (const r of pinned) {
    const unpin = () => send({ type: "set_todo", thread: r.t.id, todo: false });
    out.push(threadRow(r, h("button.ib.sm", { type: "button", "aria-label": "Unpin", title: "Unpin", onclick: unpin }, icon("pin"))));
  }
  // To swap between what the user is working on: also what is listed above.
  const recent = q ? [] : recentRows();
  if (recent.length) out.push(section("Recent"));
  for (const r of recent) out.push(threadRow(r));
  if (q) {
    const found = searchGroups(q);
    out.push(section(`Matches (${found.reduce((n, g) => n + g.trees.length, 0)})`));
    if (!found.length) out.push(h("p.note", { text: "No session matches." }));
    for (const g of found) {
      out.push(h("div.mtopic", null, h("span", { text: g.name }), h("small", { text: String(g.trees.length) })));
      const all = S.allMatches.has(g.key);
      for (const n of all ? g.trees : g.trees.slice(0, TOPIC_MATCHES)) out.push(tree(n, 0, ago(n.latest)));
      if (g.trees.length > TOPIC_MATCHES) out.push(more(S.allMatches, g.key, g.trees.length));
    }
  } else {
    const groups = topicGroups();
    if (!groups.length) out.push(section("Topics"), h("p.note", { text: "No sessions yet." }));
    // By recency: the topics the user is in, sessions without one, the
    // other topics, the quiet ones; the imported sessions last.
    const top = groups.filter((g) => !g.quiet && (g.hot || g.kind === "loose"));
    const earlier = groups.filter((g) => !g.quiet && !g.hot && g.kind === "topic");
    const quiet = groups.filter((g) => g.quiet);
    if (top.length) out.push(section("Hot topics"));
    out.push(top.map(topicBlock));
    if (earlier.length) out.push(section("Earlier"), earlier.map(topicBlock));
    if (quiet.length) {
      out.push(
        h(
          "button.row.archhead",
          {
            type: "button",
            "aria-expanded": String(S.quietOpen),
            onclick: () => {
              S.quietOpen = !S.quietOpen;
              render();
            },
          },
          icon(S.quietOpen ? "down" : "right"),
          h("span.grow", { text: `Quiet (${quiet.length})` }),
        ),
      );
      if (S.quietOpen) out.push(quiet.map(topicBlock));
    }
    out.push(groups.filter((g) => g.kind === "imported").map(topicBlock));
    out.push(archived());
  }
  list.replaceChildren(...out.flat(Infinity));
}

/** Archived threads, collapsed by default, each with a Restore button. */
function archived() {
  const rows = archivedRows();
  if (!rows.length) return [];
  const open = S.archivedOpen;
  const head = h(
    "button.row.archhead",
    {
      type: "button",
      "aria-expanded": String(open),
      onclick: () => {
        S.archivedOpen = !open;
        render();
      },
    },
    icon(open ? "down" : "right"),
    h("span.grow", { text: `Archived (${rows.length})` }),
  );
  if (!open) return [head];
  return [
    head,
    ...rows.map((r) =>
      h(
        "div.trow" + (S.focus === r.t.id ? ".on" : ""),
        null,
        h(
          "button.row",
          { type: "button", onclick: () => A.open(r.t.id) },
          h("span.two", null, h("span", { text: label(r.t, 6) }), h("small", { text: r.context })),
        ),
        h(
          "button.ib.sm",
          { type: "button", "aria-label": "Restore", title: "Restore", onclick: () => send({ type: "set_archived", thread: r.t.id, archived: false }) },
          icon("unarchive"),
        ),
      ),
    ),
  ];
}

/** Whether a topic's sessions show under it: unless the user folded or
 * opened it, those of hot topics and the loose ones do. */
const topicOpen = (g) => S.topicFolds.get(g.key) ?? (g.hot || g.kind === "loose");

/** A topic's row and, when open, its latest trees and those that want
 * attention, or every one after "Show all". */
function topicBlock(g) {
  const open = topicOpen(g);
  const all = S.allTopics.has(g.key);
  const toggle = () => {
    S.topicFolds.set(g.key, !open);
    render();
  };
  const status = !open && (g.needs ? h("i.dot.needs") : g.running ? h("i.dot.running") : null);
  const head = h(
    "div.prow" + (g.kind === "topic" ? "" : ".aside"),
    null,
    h(
      "button.row",
      { type: "button", "aria-expanded": String(open), onclick: toggle },
      icon(open ? "down" : "right"),
      h("span.grow", { text: g.name }),
      status,
      !open && g.todo > 0 && pinBadge(true),
      !open && badge(g.unread),
      h("small", { text: String(g.trees.length) }),
    ),
    // A new session files under the topic, in the folder of its latest one.
    g.kind === "topic" &&
      h(
        "button.ib.sm",
        {
          type: "button",
          "aria-label": `New session in ${g.name}`,
          onclick: () => A.newSession(g.key),
        },
        icon("plus"),
      ),
  );
  if (!open) return head;
  const rows = shownTrees(g, all).slice(0, ALL_TREES).map((n) => tree(n, 1));
  const folds = shownTrees(g, false).length < g.trees.length;
  return [head, ...rows, folds ? more(S.allTopics, g.key, g.trees.length) : []];
}

/** A tree entry and, when disclosed, its branches. A collapsed entry sums
 * its subtree up: a pulse if anything runs, a ring if anything needs input,
 * and how many branches are done and unread. */
function tree(n, depth, sub) {
  const t = n.t;
  const open = S.expanded.has(t.id);
  const kind = !open && n.needs ? "needs" : !open && n.running ? "running" : t.color || t.state !== "idle" ? undefined : "none";
  const row = h(
    "div.trow" + (S.focus === t.id ? ".on" : "") + (doneUnread(t) ? ".unread" : ""),
    null,
    n.ch.length
      ? h(
          "button.ib.sm",
          {
            type: "button",
            "aria-label": open ? "Collapse" : "Expand",
            "aria-expanded": String(open),
            onclick: () => {
              if (!S.expanded.delete(t.id)) S.expanded.add(t.id);
              render();
            },
          },
          icon(open ? "down" : "right"),
        )
      : h("span.sp"),
    h(
      "button.row",
      { type: "button", onclick: () => A.open(t.id) },
      marker(t, kind),
      h(
        "span.two",
        null,
        h(depth ? "span" : "span.b", { text: label(t, depth ? 5 : 6) }),
        sub && h("small", { text: sub }),
      ),
      t.todo ? pinBadge(true) : !open && n.todo > 0 && pinBadge(false),
      !open && badge(n.unread + (depth === 0 && doneUnread(t) ? 1 : 0)),
    ),
  );
  row.style.setProperty("--d", depth);
  return open ? [row, ...n.ch.map((c) => tree(c, depth + 1))] : row;
}

// -- sheets

/** New session: a typed folder, or one of Claude Code's recent ones; filed
 * under `topic` when given. */
export function newSessionSheet(body, topic = null) {
  send({ type: "list_importable" });
  const path = h("input.field", {
    type: "text",
    value: S.newRoot || "",
    placeholder: "/path/to/project",
    "aria-label": "Working directory",
    autocapitalize: "off",
    spellcheck: "false",
  });
  const go = () => path.value.trim() && A.pickFolder(path.value.trim(), topic);
  path.addEventListener("keydown", (e) => e.key === "Enter" && go());
  const recent = h("div.dirs");
  body.append(
    h("p.note", { text: "The agent runs there with your settings, instructions, skills and MCP servers." }),
    h("div.row", null, path, h("button.btn.primary", { type: "button", onclick: go }, S.newRoot ? "Use" : "Start")),
    h("h3", { text: "Recent folders" }),
    recent,
  );
  const update = memo(() => S.importable, () => {
    if (!S.importable) return recent.replaceChildren(h("p.note", { text: "Loading…" }));
    const dirs = S.importable.slice().sort((a, b) => b.updated_at - a.updated_at).slice(0, 30);
    recent.replaceChildren(
      ...dirs.map((p) =>
        h(
          "button.row.dir",
          { type: "button", onclick: () => A.pickFolder(p.cwd, topic) },
          icon("folder"),
          h("span.two", null, h("span.b", { text: folderName(p.cwd) }), h("small", { text: p.cwd })),
          h("small", { text: ago(p.updated_at) }),
        ),
      ),
    );
  });
  update();
  return update;
}

/** A setting as a row of choices; sent at once. */
function choices(name, key, opts, note) {
  return h(
    "div.set",
    null,
    h("div.two", null, h("span", { text: name }), note && h("small", { text: note })),
    h(
      "div.chs",
      null,
      opts.map(([v, l]) => choice(l, setting(key) === v, () => A.setSetting(key, v))),
    ),
  );
}

const ON_OFF = [
  ["true", "On"],
  ["false", "Off"],
];

const IDLE_TIMEOUTS = [
  ["60", "1 min"],
  ["300", "5 min"],
  ["900", "15 min"],
  ["3600", "1 h"],
];

/** "A", "A and B", "A, B and C" of the names that aren't false. */
function listed(names) {
  const n = names.filter(Boolean);
  return n.length > 1 ? `${n.slice(0, -1).join(", ")} and ${n.at(-1)}` : n.join("");
}

export function settingsSheet(body) {
  resetModelSearch();
  // Live model lists arriving while it is open redraw it.
  const update = memo(
    () =>
      JSON.stringify([
        ...S.settings,
        ...S.features,
        ...Object.entries(S.agentModels).map(([k, v]) => [k, v?.length ?? 0]),
      ]),
    () => {
    const pick = (key) => (v) => A.setSetting(key, v ?? "");
    const copilot = hasFeature("copilot");
    const codex = hasFeature("codex");
    const antigravity = hasFeature("antigravity");
    const opencode = hasFeature("opencode");
    const others = copilot || codex || antigravity || opencode;
    // Grouped like the desktop Settings page. Font, Open branches and Sound
    // are desktop-only: the phone uses the system font, always opens a
    // branch full screen and plays no chime.
    const rows = [
      section("Appearance"),
      choices("Theme", "theme", [
        ["dark", "Dark"],
        ["light", "Light"],
        ["system", "System"],
      ]),
      choices("Reply font", "reply_font", [
        ["sans", "Sans"],
        ["serif", "Serif"],
      ]),
      section("Conversations"),
      choices("Return to parent after sending", "return_to_parent", ON_OFF, "After a branch's first message, go back to its highlight and keep reading."),
      hasFeature("dictation") &&
        choices(
          "Dictation language",
          "dictation_language",
          [
            ["", "Detect"],
            ["en", "English"],
            ["nl", "Dutch"],
            ["fr", "French"],
            ["de", "German"],
            ["es", "Spanish"],
          ],
          "What you speak to the microphone. Naming it helps short clips.",
        ),
      section("New sessions"),
      others &&
        choices(
          "Agent",
          "default_backend",
          offeredBackends().map((b) => [b, backendLabel(b)]),
          "Branches always run on their parent's agent.",
        ),
      // Each agent has its own permission modes, beside its model.
      choices(
        others ? "Claude Code permissions" : "Permission mode",
        "default_permission_mode",
        PERMISSION_MODES.claude,
        "Branches inherit their parent's mode.",
      ),
      h(
        "div.set",
        null,
        h("span", { text: others ? "Claude model" : "Model" }),
        ...modelRows(setting("default_model"), pick("default_model")),
      ),
      // Copilot's two settings: how it works, and what it may do without
      // asking.
      copilot &&
        choices(
          "Copilot agent mode",
          "copilot_agent_mode",
          COPILOT_AGENT_MODES,
          "Interactive works with you turn by turn; Plan drafts a plan before it changes anything; Autopilot keeps going until the task is done.",
        ),
      copilot &&
        choices(
          "Copilot permissions",
          "copilot_permission_mode",
          PERMISSION_MODES.copilot,
          setting("copilot_agent_mode") === "autopilot"
            ? "Autopilot turns on Allow all, also under Copilot's default; pick Ask or Assisted to keep reviewing its requests."
            : "Copilot's default follows Copilot's own settings. Assisted lets Copilot's own review approve what it judges safe; Allow all approves every tool, path and URL.",
        ),
      copilot &&
        h(
          "div.set",
          null,
          h("span", { text: "Copilot model" }),
          ...modelRows(setting("copilot_default_model"), pick("copilot_default_model"), "copilot"),
        ),
      codex &&
        choices(
          "Codex permissions",
          "codex_permission_mode",
          PERMISSION_MODES.codex,
          "Codex's default follows your ~/.codex/config.toml. Workspace edits the project and asks before going outside it; Auto-review lets Codex's reviewer model answer its requests; Full access runs without a sandbox.",
        ),
      codex &&
        h(
          "div.set",
          null,
          h("span", { text: "Codex model" }),
          ...modelRows(setting("codex_default_model"), pick("codex_default_model"), "codex"),
        ),
      antigravity &&
        choices(
          "Antigravity permissions",
          "antigravity_permission_mode",
          PERMISSION_MODES.antigravity,
          "Antigravity's default follows the Antigravity CLI's own settings. Accept edits lets it change files without asking; Auto lets it decide what needs your approval; Plan drafts a plan before it changes anything.",
        ),
      antigravity &&
        h(
          "div.set",
          null,
          h("span", { text: "Antigravity model" }),
          ...modelRows(setting("antigravity_default_model"), pick("antigravity_default_model"), "antigravity"),
        ),
      opencode &&
        choices(
          "OpenCode permissions",
          "opencode_permission_mode",
          PERMISSION_MODES.opencode,
          "OpenCode's default is its own default agent. Build works on your files; Plan only reads and plans. What each may do without asking is in OpenCode's own permission settings.",
        ),
      opencode &&
        h(
          "div.set",
          null,
          h("span", { text: "OpenCode model" }),
          ...modelRows(setting("opencode_default_model"), pick("opencode_default_model"), "opencode", "opencode_default_model"),
        ),
      h("div.set", null, h("span", { text: "Effort" }), effortRow(setting("default_effort"), pick("default_effort"))),
      ...navigatorSettings(pick),
      section("System"),
      choices(`Show all ${listed(["Claude Code", copilot && "Copilot", codex && "Codex", antigravity && "Antigravity", opencode && "OpenCode"])} sessions`, "mirror_sessions", ON_OFF),
      choices("Stop idle Claude processes after", "idle_timeout_secs", IDLE_TIMEOUTS, "They resume on the next message."),
      h(
        "div.set",
        null,
        h("div.two", null, h("span", { text: "This device" }), h("small", { text: "The token is kept in this browser." })),
        h("div.chs", null, h("button.btn", { type: "button", onclick: forgetToken }, "Forget the token")),
      ),
      !isSecureContext &&
        h("p.note", {
          text: "Over plain HTTP the microphone can't record in the page. `tailscale serve --bg 7878` gives this page HTTPS.",
        }),
    ];
    body.replaceChildren(...rows.filter(Boolean));
  });
  update();
  return update;
}

/** The Navigator settings section: agent and model per side, matching desktop. */
function navigatorSettings(pick) {
  const sides = navigatorSides();
  if (!sides.length) return [];
  const rows = [section("Navigator")];
  for (const { side, backendKey, modelKey, agents, backend, model } of sides) {
    const forSide = (what) => (side ? `Navigator ${what} (${side})` : `Navigator ${what}`);
    if (agents.length > 1) {
      rows.push(
        h(
          "div.set",
          null,
          h(
            "div.two",
            null,
            h("span", { text: forSide("agent") }),
            h("small", { text: "The agent that keeps the navigator's graph. A change applies from the next turn." }),
          ),
          h(
            "div.chs",
            null,
            agents.map((b) =>
              choice(backendLabel(b), backend === b, () => {
                if (b !== backend) S.settings.set(modelKey, "");
                A.setSetting(backendKey, b);
              }),
            ),
          ),
        ),
      );
    }
    rows.push(
      h(
        "div.set",
        null,
        h(
          "div.two",
          null,
          h("span", { text: forSide("model") }),
          h("small", { text: "A strong model works out goals best. Unset, Claude runs on Opus." }),
        ),
        ...modelRows(model, pick(modelKey), backend, modelKey),
      ),
    );
  }
  return rows;
}
