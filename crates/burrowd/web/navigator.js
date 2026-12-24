// The navigator on the phone (docs/NAVIGATOR.md): a full-screen view over
// the conversation with the breadcrumb of the open thread, the goal outline,
// the navigator's changes and latest reply, and a bar to talk to it. The
// daemon sends its state while the view is open (WatchNavigator).

import * as composer from "./composer.js";
import { request, send } from "./conn.js";
import { A, S, hasFeature, label } from "./model.js";
import { h, icon, toast } from "./util.js";

const $ = (id) => document.getElementById(id);

/** "now", "5m", "3h", "2d". */
function ago(ms) {
  const m = Math.max(0, Math.floor((Date.now() - ms) / 60000));
  if (m < 1) return "now";
  if (m < 60) return `${m}m`;
  if (m < 48 * 60) return `${Math.floor(m / 60)}h`;
  return `${Math.floor(m / 1440)}d`;
}

let shown = false;
/** The scope picker shows (also when no scope is chosen yet). */
let picking = false;
/** Ticked in the picker, while it shows. */
let ticked = null;
/** Node id → folded (true) or open (false), where the user chose. */
const folds = new Map();
let dormantOpen = false;
let logOpen = false;
let chatAll = false;
let replyOpen = true;

const GLYPH = { open: "○", active: "▶", blocked: "⛔", waiting: "?", done: "✓", parked: "⏸", dropped: "✕" };
const LIVE = new Set(["active", "blocked", "waiting"]);
const REST = new Set(["done", "parked", "dropped"]);

export const available = () => hasFeature("navigator");

/** Opens or closes the view. */
export function toggle(on = !shown) {
  shown = on;
  $("nav").hidden = !on;
  delete $("nav-body").dataset.placed;
  send({ type: "watch_navigator", on });
  if (on) render();
}

/** After a (re)connect: the daemon is asked again while the view shows. */
export function reconnected() {
  if (shown) send({ type: "watch_navigator", on: true });
}

/** A `navigator` event. */
export function changed() {
  if (shown) render();
}

let followed = null;
/** The thread open in Burrow changed: the breadcrumb and "you are here"
 * follow it. */
export function follow(id) {
  if (id === followed) return;
  followed = id;
  if (!shown) return;
  delete $("nav-body").dataset.placed;
  render();
}

// -- the graph

function nodes() {
  return S.navigator?.nodes || [];
}

function childrenOf(id) {
  return nodes()
    .filter((n) => (n.parent ?? null) === id)
    .sort((a, b) => a.order - b.order || a.created_at - b.created_at);
}

function subtree(n) {
  const out = [n];
  for (const c of childrenOf(n.id)) out.push(...subtree(c));
  return out;
}

/** 04:00 today (a day starts then, as the daemon counts). */
function dayStart() {
  const d = new Date();
  if (d.getHours() < 4) d.setDate(d.getDate() - 1);
  d.setHours(4, 0, 0, 0);
  return d.getTime();
}

function dormant(root) {
  const all = subtree(root);
  return !all.some((n) => LIVE.has(n.state)) && Math.max(...all.map((n) => n.updated_at)) < dayStart();
}

function folded(n) {
  if (folds.has(n.id)) return folds.get(n.id);
  const below = subtree(n).slice(1);
  return below.length > 0 && below.every((x) => REST.has(x.state)) && REST.has(n.state);
}

/** The node of the thread open in Burrow: the deepest naming it, else the
 * nearest thread above it that one names. */
function here() {
  let id = S.focus;
  while (id) {
    const on = nodes().filter((n) => n.threads.includes(id));
    if (on.length) return on.sort((a, b) => path(b).length - path(a).length)[0];
    id = S.threads.get(id)?.parent_id;
  }
  return null;
}

function path(n) {
  const out = [];
  for (let cur = n; cur; cur = nodes().find((x) => x.id === cur.parent)) {
    if (out.includes(cur)) break;
    out.unshift(cur);
  }
  return out;
}

function openThread(n) {
  const id = n.threads.find((t) => S.threads.has(t));
  if (!id) return toast("Its thread isn't here any more.");
  toggle(false);
  A.open(id);
}

// -- drawing

function render() {
  const st = S.navigator;
  $("nav-agent").textContent = st?.agent || "";
  const body = $("nav-body");
  body.replaceChildren();
  if (!st) {
    body.append(h("p.nav-empty", { text: "Loading…" }));
    renderFoot();
    return;
  }
  body.append(crumbs());
  if (picking || !st.scope.length) body.append(picker(st));
  else body.append(outline(), log(st));
  body.append(reply(st));
  renderFoot();
  const mark = body.querySelector(".nn.here");
  if (mark && !body.dataset.placed) {
    mark.scrollIntoView({ block: "center" });
    body.dataset.placed = "1";
  }
}

function crumbs() {
  const n = here();
  const box = h("div.nav-crumbs");
  if (!S.focus) return box;
  if (!n) {
    box.append(
      h("span.muted", { text: "Not placed yet" }),
      !S.navigator.busy &&
        h("button.btn.sm", { type: "button", onclick: () => ask({ do: "place", thread: S.focus }) }, "Place"),
    );
    return box;
  }
  path(n).forEach((p, i, all) => {
    if (i) box.append(icon("right"));
    box.append(
      h(
        `button.ncrumb${i === all.length - 1 ? ".last" : ""}`,
        { type: "button", onclick: () => openThread(p) },
        h(`span.g.${p.state}`, { text: GLYPH[p.state] }),
        h("span", { text: p.title }),
      ),
    );
  });
  return box;
}

function outline() {
  const box = h("div.nav-outline");
  const roots = childrenOf(null);
  const at = here();
  const live = roots.filter((r) => !dormant(r) || (at && subtree(r).includes(at)));
  const asleep = roots.filter((r) => !live.includes(r));
  if (!roots.length)
    box.append(h("p.nav-empty", { text: "No goals yet. Press Update to have the navigator read your sessions." }));
  for (const r of live) box.append(...rows(r, 0, at));
  if (asleep.length) {
    box.append(section(`Dormant (${asleep.length})`, dormantOpen, () => (dormantOpen = !dormantOpen)));
    if (dormantOpen) for (const r of asleep) box.append(...rows(r, 0, at));
  }
  return box;
}

function rows(n, depth, at) {
  const kids = childrenOf(n.id);
  const onPath = at && path(at).some((p) => p.id === n.id) && at.id !== n.id;
  const shut = kids.length && folded(n) && !onPath;
  const isHere = at?.id === n.id;
  const row = h(
    `div.nn.k-${n.kind}.s-${n.state}${isHere ? ".here" : ""}`,
    { style: `--d:${depth}` },
    kids.length
      ? h(
          "button.fold",
          {
            type: "button",
            "aria-label": shut ? "Unfold" : "Fold",
            onclick: (e) => {
              e.stopPropagation();
              folds.set(n.id, !shut);
              render();
            },
          },
          icon(shut ? "right" : "down"),
        )
      : h("span.fold"),
    h(
      "button.nmain",
      { type: "button", onclick: () => openThread(n) },
      h("span.nline", null,
        h(`span.g.${n.state}`, { text: GLYPH[n.state] }),
        n.kind === "blocker" && h("span.tag.blocker", { text: "BLOCKER" }),
        n.kind === "question" && h("span.tag.question", { text: "FOR YOU" }),
        h(`span.nt${depth ? "" : ".root"}`, { text: n.title }),
        isHere && h("span.here-tag", { text: "you are here" }),
        h("span.age", { text: ago(n.updated_at) }),
      ),
      n.note && h("span.nnote", { text: n.note }),
      n.threads.length > 1 &&
        h("span.nthreads", null, ...n.threads.filter((t) => S.threads.has(t)).map((t) => h("span", { text: label(S.threads.get(t), 5) }))),
    ),
  );
  const out = [row];
  if (n.suggest) out.push(h("div.nsuggest", { style: `--d:${depth}` }, "→ ", n.suggest));
  if (!shut) for (const c of kids) out.push(...rows(c, depth + 1, at));
  return out;
}

function section(title, open, flip) {
  return h(
    "button.nsec",
    {
      type: "button",
      onclick: () => {
        flip();
        render();
      },
    },
    icon(open ? "down" : "right"),
    h("span", { text: title }),
  );
}

function log(st) {
  const box = h("div.nav-log");
  if (!st.log.length) return box;
  box.append(section(`Changes (${st.log.length})`, logOpen, () => (logOpen = !logOpen)));
  if (logOpen)
    for (const e of st.log.slice(0, 20))
      box.append(
        h(
          `div.nlog${e.undone ? ".undone" : ""}`,
          null,
          h("span.nlt", { text: e.text }),
          h("span.age", { text: ago(e.at) }),
          !e.undone && h("button.btn.sm", { type: "button", onclick: () => ask({ do: "undo", entry: e.id }) }, "Undo"),
        ),
      );
  return box;
}

function picker(st) {
  ticked ??= new Set(st.scope);
  const box = h(
    "div.nav-pick",
    null,
    h("p.muted", { text: "Which sessions should the navigator look at? Tick a few you know well to try it." }),
  );
  if (!st.candidates.length) box.append(h("p.nav-empty", { text: "No sessions of the last two weeks." }));
  for (const c of st.candidates)
    box.append(
      h(
        "label.npick",
        null,
        h("input", {
          type: "checkbox",
          checked: ticked.has(c.thread),
          onchange: (e) => (e.target.checked ? ticked.add(c.thread) : ticked.delete(c.thread)),
        }),
        h("span.nt", { text: c.title }),
        h("span.age", { text: [c.topic, ago(c.updated_at)].filter(Boolean).join(" · ") }),
      ),
    );
  box.append(
    h(
      "div.row.end",
      null,
      st.scope.length > 0 &&
        h("button.btn.ghost", { type: "button", onclick: () => ((picking = false), (ticked = null), render()) }, "Cancel"),
      h(
        "button.btn.primary",
        {
          type: "button",
          onclick: async () => {
            await ask({ do: "set_scope", trees: [...ticked] });
            picking = false;
            ticked = null;
          },
        },
        "Save",
      ),
    ),
  );
  return box;
}

function reply(st) {
  const box = h("div.nav-reply");
  const theirs = st.chat.filter((m) => m.from === "navigator");
  const last = theirs.at(-1);
  if (st.error) box.append(h("p.nerr", { text: st.error }));
  if (st.busy) box.append(h("p.nbusy.pulse", { text: st.activity ? `Working: ${st.activity}` : "Working…" }));
  if (!st.chat.length) return box;
  box.append(
    h(
      "div.nrhead",
      null,
      h("button.nsec", { type: "button", onclick: () => ((replyOpen = !replyOpen), render()) }, icon(replyOpen ? "down" : "right"), h("span", { text: "Navigator" })),
      last && h("span.age", { text: ago(last.at) }),
      h("button.btn.ghost.sm", { type: "button", onclick: () => ((chatAll = !chatAll), render()) }, chatAll ? "Latest only" : "Whole conversation"),
    ),
  );
  if (!replyOpen) return box;
  const msgs = chatAll ? st.chat : last ? [last] : [];
  for (const m of msgs) box.append(h(`div.nmsg.${m.from}`, null, ...markdown(m.text)));
  return box;
}

/** Plain text with **bold** and `code`, kept as text nodes (no HTML). */
function markdown(text) {
  const out = [];
  for (const part of text.split(/(\*\*[^*]+\*\*|`[^`]+`)/)) {
    if (part.startsWith("**") && part.endsWith("**") && part.length > 4) out.push(h("b", { text: part.slice(2, -2) }));
    else if (part.startsWith("`") && part.endsWith("`") && part.length > 2) out.push(h("code", { text: part.slice(1, -1) }));
    else if (part) out.push(part);
  }
  return out;
}

function renderFoot() {
  const st = S.navigator;
  const busy = !!st?.busy;
  const n = st?.changed || 0;
  $("nav-update").textContent = n ? `Update (${n})` : "Update";
  $("nav-update").hidden = busy;
  $("nav-stop").hidden = !busy;
  $("nav-mic").hidden = !hasFeature("dictation");
  $("nav-send").disabled = !$("nav-input").value.trim();
}

// -- asking

async function ask(req) {
  try {
    await request({ type: "navigator", request: req });
  } catch (e) {
    toast(e.message || "The navigator couldn't do that.");
  }
}

function say() {
  const ta = $("nav-input");
  const text = ta.value.trim();
  if (!text) return;
  ta.value = "";
  composer.grow(ta);
  renderFoot();
  ask({ do: "say", text });
}

export function init() {
  $("navbtn").onclick = () => toggle();
  $("nav-close").onclick = () => toggle(false);
  $("nav-scope").onclick = () => {
    picking = !picking;
    ticked = null;
    render();
  };
  $("nav-update").onclick = () => ask({ do: "update" });
  $("nav-stop").onclick = () => ask({ do: "stop" });
  $("nav-send").onclick = say;
  const ta = $("nav-input");
  ta.addEventListener("input", () => {
    composer.grow(ta);
    renderFoot();
  });
  ta.addEventListener("keydown", (e) => {
    if (e.key === "Enter" && !e.shiftKey && A.enterSends()) {
      e.preventDefault();
      say();
    }
  });
  $("nav-mic").onclick = () =>
    composer.dictateInto(
      (text) => {
        ta.value = ta.value.trim() ? `${ta.value.trimEnd()} ${text}` : text;
        composer.grow(ta);
        renderFoot();
      },
      (state, label) => {
        $("nav-mic").classList.toggle("rec", state === "rec");
        $("nav-dict").hidden = state === "idle";
        $("nav-dict").textContent = label;
      },
    );
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape" && shown && $("sheet").hidden) toggle(false);
  });
}
