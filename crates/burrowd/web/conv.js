// The conversation (SPEC §6.2–6.3): one pane per thread, the last few kept
// (hidden) so going back is instant. A pane is patched in place: one node
// per transcript item, keyed by uuid and rebuilt only when its content
// changes, and laid out only near the screen when far above the end
// (app.css); streaming blocks grow by appending text; highlights are
// painted onto the daemon's HTML without re-rendering it.

import { request, send } from "./conn.js";
import { imageStrip, linkedImages, pendingPrompt, referencedImages, toolImages } from "./images.js";
import { paint } from "./marks.js";
import {
  A,
  CONTINUE_PROMPT,
  S,
  activitySummary,
  backendShortLabel,
  canContinue,
  checkpoints,
  colorVar,
  editTarget,
  firstLine,
  hasFeature,
  highlights,
  hlKind,
  items,
  isBranch,
  isBusy,
  isMain,
  label,
  liveOf,
  mainBranch,
  mainEarlier,
  promptAfter,
  relativeTo,
  replyChoice,
  replyForkPoints,
  runningStep,
} from "./model.js";
import { h, icon, oneLine, sentAt, words } from "./util.js";

export const el = document.getElementById("conv");
const panes = new Map();
/** Panes (and their transcripts) kept besides the one on screen. */
const KEEP = 4;

const atBottom = () => el.scrollHeight - el.scrollTop - el.clientHeight < 80;
export const toBottom = () => {
  el.scrollTop = el.scrollHeight;
};

// The view stays on the latest message while the conversation grows (a
// reply streaming in) and while the composer or the on-screen keyboard
// changes its height. Sizes are observed after layout, so following the
// end costs no layout of its own.
let pinned = true;
el.addEventListener("scroll", () => (pinned = atBottom()), { passive: true });
const follow = new ResizeObserver(() => pinned && toBottom());
follow.observe(el);
/** After placing the view (at a highlight, or where it was): the scroll
 * event saying so comes a frame later, and a composer of another height
 * resizing the view before that must not send it to the bottom. */
export const placed = () => (pinned = atBottom());

/** The pane on screen, if any. */
let shown = null;

/** Notes where the view is in the pane on screen, before it is hidden:
 * the scroll offset, and the first item not wholly above the view with
 * how far below the view's top it starts. Below every item (in a reply
 * streaming in, or a card after them), the last item holds the place: the
 * record that replaces a streamed block comes right after it. */
function leave() {
  if (!shown) return;
  shown.scroll = el.scrollTop;
  const items = shown.list.children;
  const top = el.getBoundingClientRect().top;
  let lo = 0;
  let hi = items.length;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (items[mid].getBoundingClientRect().bottom <= top) lo = mid + 1;
    else hi = mid;
  }
  const n = items[Math.min(lo, items.length - 1)];
  shown.anchor = n?._key ? { key: n._key, at: n.getBoundingClientRect().top - top } : null;
}

/** Puts the view back where it was when `p` was left: that item at the
 * same height, else the same offset. The offset alone is off when items
 * above changed height meanwhile: messages that arrived while the pane was
 * hidden push items into on-demand layout (app.css), where they have only
 * an estimated height until they come near the screen. */
export function restore(p) {
  const n = p.anchor && p.nodes.get(p.anchor.key);
  if (n) el.scrollTop += n.getBoundingClientRect().top - el.getBoundingClientRect().top - p.anchor.at;
  else el.scrollTop = p.scroll;
  placed();
}

/** Puts `id`'s pane on screen (created on first use) and returns it. The
 * least recently shown pane beyond KEEP is dropped with its transcript,
 * and the daemon stops sending that thread's updates. */
export function show(id) {
  leave();
  let p = panes.get(id);
  if (p) panes.delete(id);
  else {
    p = { id, nodes: new Map(), lives: new Map(), scroll: null };
    p.pin = h("div");
    p.list = h("div.list.items");
    p.live = h("div.list");
    p.tail = h("div.list");
    p.el = h("div.pane", null, p.pin, p.list, p.live, p.tail);
    p.el._pane = p;
    el.append(p.el);
    follow.observe(p.el);
  }
  panes.set(id, p);
  for (const [old, q] of panes) {
    if (panes.size <= KEEP + 1) break;
    panes.delete(old);
    follow.unobserve(q.el);
    q.el.remove();
    S.transcripts.delete(old);
    send({ type: "close_thread", thread: old });
  }
  onScreen(p.el);
  shown = p;
  return p;
}

/** Shows nothing (a new session being written, or no thread yet). */
export function clear(note) {
  leave();
  shown = null;
  el.append(note);
  onScreen(note);
}

/** Puts `node` on screen. The other panes stay in the page, hidden: an
 * item drawn on demand remembers its size only while it is in the page,
 * so a pane comes back exactly where it was. */
function onScreen(node) {
  for (const c of [...el.children]) {
    if (c === node) c.hidden = false;
    else if (c._pane) c.hidden = true;
    else c.remove();
  }
}

export const paneOf = (id) => panes.get(id);

/** Whether a thread update changes what the conversation draws of that
 * thread: in its own pane the pin, error, card and working dots; in its
 * parent's, its highlight or chip; in a child's pin, its label. Most
 * updates (times, options, a mirrored session's progress) change none. */
export function redraws(was, t) {
  return (
    !was ||
    was.state !== t.state ||
    was.error !== t.error ||
    was.color !== t.color ||
    was.unread !== t.unread ||
    was.title !== t.title ||
    was.question !== t.question ||
    was.pending?.id !== t.pending?.id ||
    was.main_branch !== t.main_branch ||
    JSON.stringify(was.anchor) !== JSON.stringify(t.anchor)
  );
}

/** Scrolls a child's highlight (or checkpoint chip) to the middle and
 * flashes it; false when it isn't drawn. */
export function scrollToChild(child) {
  const t = shown?.el.querySelector(`[data-child="${CSS.escape(child)}"]`);
  if (!t) return false;
  t.scrollIntoView({ block: "center" });
  flash(child);
  return true;
}

/** Flashes a child's highlight in the pane on screen (a hidden pane would
 * have to be laid out to restart the animation). */
export function flash(child) {
  for (const t of shown?.el.querySelectorAll(`[data-child="${CSS.escape(child)}"]`) ?? []) {
    t.removeAttribute("data-flash");
    void t.offsetWidth; // restart the animation
    t.setAttribute("data-flash", "");
    setTimeout(() => t.removeAttribute("data-flash"), 1300);
  }
}

/** Brings `id`'s pane up to date with the model (cheap when little
 * changed: unchanged items keep their nodes). */
export function render(id) {
  const p = panes.get(id);
  const tr = S.transcripts.get(id);
  if (!p) return;
  const t = S.threads.get(id);
  // A main line (SPEC §6.2d) shows the turns it goes on from above its
  // own, in place of the pin.
  const earlier = mainEarlier(id);
  pin(p, t, earlier.length > 0);
  if (!tr) return;
  const err = t?.state === "error" ? t.error || "" : null;
  const cps = checkpoints(id);
  const forks = replyForkPoints(id);
  const running = t?.state === "running";
  const editing = S.editing?.[0] === id ? S.editing[1] : null;
  const want = [];
  for (const e of earlier) earlierItems(want, e);
  // Whether an anchorable text precedes: then a prompt can be edited
  // (view::edit_target, without its rescans).
  let prev = false;
  const list = items(tr.messages);
  // Questions asked with a reply are answered from the last turn only.
  const lastTurn = tr.messages.at(-1)?.turn;
  // Only the last activity can be the running one.
  const lastAct = running ? list.findLastIndex((x) => x.steps) : -1;
  // A branch's conclusion is badged; its latest reply offers "Use as
  // conclusion" (docs/CONCLUSIONS.md).
  const concl = isBranch(t) ? t.conclusion : null;
  const lastReply =
    isBranch(t) && !running ? tr.messages.findLast((m) => m.role === "assistant" && m.kind === "text")?.uuid : null;
  list.forEach((it, i) => {
    if (it.steps) {
      const live = i === lastAct;
      const sig = `${it.steps.length}/${it.steps.filter((s) => s.result).length}/${live}`;
      want.push(["a" + it.key, sig, "", () => activity(it, live, t?.cwd)]);
      // What its tools showed Claude stays in view when it is folded.
      if (it.shown) {
        const imgs = it.shown.map((m) => `${m.uuid}:${m.images.length}`).join("|");
        want.push(["i" + it.key, imgs, "", () => toolImages(id, it.shown)]);
      }
      // A turn cut short ends in its steps: its checkpoints go after them.
      const c = cps.get(it.last);
      if (c) want.push(["c" + it.last, cpSig(c), "", () => cpRow(c)]);
      return;
    }
    const m = it.m;
    if (m.kind === "notice") {
      // A failed turn's notice shows once, in the error block.
      if (!err?.includes(m.markdown.trim())) want.push(["n" + m.uuid, m, "", () => notice(m)]);
    } else {
      const editable = m.role === "user" && (prev || !t?.anchor || !!t.anchor.checkpoint);
      const ed = editing === m.uuid;
      const cs =
        concl?.message_uuid === m.uuid ? (concl.stale ? "outdated" : "is") : m.uuid === lastReply ? "offer" : "";
      want.push(["m" + m.uuid, m, `${editable}/${ed}/${cs}`, () => (ed ? editor(id, m) : message(id, m, editable, cs))]);
      if (m.unanchorable == null) prev = true;
    }
    if (m.questions?.length && m.turn === lastTurn)
      want.push(["q" + m.uuid, JSON.stringify(m.questions), "", () => replyQuestions(id, m)]);
    if (forks.has(m.uuid)) want.push(["f" + m.uuid, "fork", "", () => forkRow(m.uuid)]);
    const c = cps.get(m.uuid);
    if (c) want.push(["c" + m.uuid, cpSig(c), "", () => cpRow(c)]);
  });
  // A new thread's prompt shows (as sent) until Claude has written it.
  if (!want.length && tr.sent == null) {
    const note = !tr.loaded ? "Loading…" : running ? "Starting…" : "Nothing here yet.";
    want.push(["note", note, "", () => h("p.note", { text: note })]);
  }
  reconcile(p.list, p.nodes, want);
  const hl = new Map([...earlier.flatMap((e) => [...highlights(e.thread)]), ...highlights(id)]);
  for (const [key, n] of p.nodes) {
    if (!n._md) continue;
    const spans = hl.get(key.slice(1)) || [];
    paint(
      n._md,
      spans.map((x) => {
        const kind = hlKind(x.t);
        const unread = kind === "done" && x.t.unread ? " unread" : "";
        return { child: x.child, start: x.start, end: x.end, cls: kind + unread, color: colorVar(x.t) };
      }),
    );
  }
  renderLive(id);
  tail(p, id, t, tr, cps.get(""));
}

/** The earlier turns of a main line, read-only: `e.thread`'s messages up
 * to the fork, where its own line is a chip beside the other branches
 * from there. Message nodes are keyed by uuid as the branch's own are:
 * the fork's records come after its point. */
function earlierItems(want, e) {
  const tr = S.transcripts.get(e.thread);
  if (!tr || e.upto == null) return;
  const cwd = S.threads.get(e.thread)?.cwd;
  const cps = checkpoints(e.thread);
  for (const it of items(tr.messages.slice(0, e.upto))) {
    let at;
    if (it.steps) {
      const sig = `${it.steps.length}/${it.steps.filter((s) => s.result).length}/false`;
      want.push(["a" + it.key, sig, "", () => activity(it, false, cwd)]);
      at = it.last;
    } else {
      const m = it.m;
      if (m.kind === "notice") want.push(["n" + m.uuid, m, "", () => notice(m)]);
      else want.push(["m" + m.uuid, m, "earlier", () => message(e.thread, m, false)]);
      at = m.uuid;
    }
    const c = cps.get(at) || [];
    if (at === e.after) {
      const others = c.filter((k) => k.id !== e.next);
      const words7 = words(promptAfter(e.thread, at) || "nothing after this", 7);
      want.push(["c" + at, `orig|${words7}|${cpSig(others)}`, "", () => cpRow(others, originalChip(e.thread, words7))]);
    } else if (c.length) want.push(["c" + at, cpSig(c), "", () => cpRow(c)]);
  }
}

/** The chip of `thread`'s own line from the fork on: opens the thread
 * itself, not its main line. */
function originalChip(thread, text) {
  const t = S.threads.get(thread);
  const b = h(
    "button.chip.done",
    { type: "button", "aria-label": `Open the original line: ${text}`, title: "The line this thread had before a branch was made main" },
    h("i.dot"),
    h("small", { text: "Original" }),
    h("span", { text }),
  );
  b.style.setProperty("--hc", colorVar(t));
  b.onclick = () => A.openExact(thread);
  return b;
}

/** A subagent's trace (`messages`): its prompt, replies and folded
 * activity, read-only; the last activity runs while the task does. */
export function traceNodes(thread, messages, running) {
  const list = items(messages);
  const lastAct = running ? list.findLastIndex((x) => x.steps) : -1;
  return list.map((it, i) => {
    if (it.steps) return activity(it, i === lastAct);
    return it.m.kind === "notice" ? notice(it.m) : message(thread, it.m, false);
  });
}

/** Makes `parent`'s children match `want` ([key, what, how, make]): a node
 * is kept while it shows the same `what` (a message, or a signature
 * string) the same `how`, so unchanged messages are never rebuilt. */
function reconcile(parent, nodes, want) {
  const keep = new Map();
  let cur = parent.firstChild;
  for (const [key, what, how, make] of want) {
    let n = nodes.get(key);
    if (!n || n._how !== how || !shows(n, what)) {
      if (n) {
        if (n === cur) cur = n.nextSibling;
        n.remove();
      }
      n = make();
      n._key = key;
      n._what = what;
      n._how = how;
    }
    keep.set(key, n);
    if (n === cur) cur = cur.nextSibling;
    else parent.insertBefore(n, cur);
  }
  while (cur) {
    const next = cur.nextSibling;
    cur.remove();
    cur = next;
  }
  nodes.clear();
  for (const [k, n] of keep) nodes.set(k, n);
}

/** Whether node `n` shows `what`. Usually the very same message; a copy
 * that says the same (a transcript loaded again) is taken over, so the
 * next check is by identity again. */
function shows(n, what) {
  const was = n._what;
  if (was === what) return true;
  if (typeof what !== "object" || was.role !== what.role || (was.html ?? was.markdown) !== (what.html ?? what.markdown)) return false;
  n._what = what;
  return true;
}

/** Streaming blocks: plain text, appended as it arrives, until their
 * records replace them. */
export function renderLive(id) {
  const p = panes.get(id);
  const tr = S.transcripts.get(id);
  if (!p || !tr) return;
  const live = liveOf(id);
  const ids = new Set(live.map((l) => l.id));
  for (const [k, n] of p.lives) {
    if (!ids.has(k)) {
      n.remove();
      p.lives.delete(k);
    }
  }
  // A prompt sent from here, shown until its record arrives, before the
  // reply to it.
  if (p.sent !== tr.sent) {
    p.sentNode?.remove();
    p.sent = tr.sent;
    p.sentNode = tr.sent != null && pendingPrompt(tr.sent, tr.sentFiles);
    if (p.sentNode) p.live.append(p.sentNode);
  }
  for (const l of live) {
    let n = p.lives.get(l.id);
    // Not the block it was drawn from: its text was replaced (a Streaming
    // event brought the start it lacked), so it is drawn again.
    if (n && n._l !== l) {
      const again = liveNode(id, l.kind);
      n.replaceWith(again);
      n = again;
      p.lives.set(l.id, n);
    }
    if (!n) {
      n = liveNode(id, l.kind);
      p.lives.set(l.id, n);
      p.live.append(n);
    }
    n._l = l;
    n._set(l);
  }
  const t = S.threads.get(id);
  p.tail.querySelector(".typing")?.toggleAttribute("hidden", !!live.length || t?.state !== "running");
}

function liveNode(thread, kind) {
  if (kind === "thinking") {
    const out = h("div.th-tail");
    const n = h("div.thinking", null, h("div.th-head", null, icon("spark"), h("span.pulse", { text: "Thinking…" })), out);
    n._set = ({ text }) => {
      out.textContent = Array.from(oneLine(text.slice(-600), 600)).slice(-180).join("");
    };
    return n;
  }
  // The finished paragraphs as the daemon's HTML (`live_html`), then the
  // rest as plain text: a block per line, each ending with its line break,
  // so new words lay out only the last line again.
  const done = h("div");
  const md = h("div.stream");
  const refs = h("div.imgs.tool.ref", { hidden: true });
  const seenRefs = new Set();
  let t;
  const line = () => md.append(h("p", null, (t = document.createTextNode(""))));
  let len = 0; // characters of the text shown
  let html = null; // the HTML shown, and the characters it stands for
  let from = 0;
  const n = h("div.msg.asst", null, h("div.md", null, done, md), refs);
  n._set = (l) => {
    const text = l.text;
    if (l.html != null && l.html !== html) {
      done.innerHTML = html = l.html;
      linkedImages(thread, l.id, done);
      referencedImages(thread, l.id, done, false, refs, seenRefs);
      from = l.htmlLen;
      md.replaceChildren();
      line();
      len = from;
    } else if (!t) line();
    if (text.length <= len) return;
    for (let i = text.indexOf("\n", len); i >= 0; i = text.indexOf("\n", len)) {
      t.appendData(text.slice(len, i + 1));
      len = i + 1;
      line();
    }
    t.appendData(text.slice(len));
    len = text.length;
  };
  return n;
}

/** A prompt (in a bubble, with its images, Burrow's note and Edit) or a
 * reply, as the daemon's HTML. `cs`: a branch reply's conclusion state
 * ("is", "outdated", "offer" to use it, or ""). */
function message(thread, m, editable, cs = "") {
  const md = h("div.md", { dataset: { uuid: m.uuid } });
  let refs = null;
  if (m.html != null) {
    md.innerHTML = m.html;
    linkedImages(thread, m.uuid, md);
    refs = referencedImages(thread, m.uuid, md, m.role === "user" && !!m.images?.length);
  }
  // Without HTML the text is its own source: one span from offset 0.
  else md.append(h("p.plain", null, h("span", { dataset: { s: 0 }, text: m.markdown })));
  const n =
    m.role === "user"
      ? h(
          "div.msg.user",
          null,
          h("div.bubble", null, imageStrip(thread, m), m.markdown && md, refs),
          m.note && noteFold(m.note),
          h(
            "div.foot",
            null,
            m.timestamp != null && h("time.sent", { text: sentAt(m.timestamp), title: new Date(m.timestamp).toLocaleString() }),
            editable &&
              h("button.edit", { type: "button", dataset: { edit: m.uuid }, "aria-label": "Edit this message" }, icon("pencil"), "Edit"),
          ),
        )
      : h(
          "div.msg.asst",
          null,
          md,
          refs,
          (cs === "is" || cs === "outdated") &&
            h("div.concl", { title: "What the thread above is told of this branch" }, icon("check"), cs === "is" ? "Conclusion" : "Conclusion · outdated"),
          cs === "offer" &&
            h(
              "button.edit.use-concl",
              { type: "button", onclick: () => A.useAsConclusion(thread, m.uuid) },
              icon("check"),
              "Use as conclusion",
            ),
        );
  n._md = md;
  return n;
}

/** Burrow's note in front of a prompt (docs/CONCLUSIONS.md), folded: what
 * the agent was told of marked branches, or a branch's scope. */
function noteFold(note) {
  const n = (note.match(/\n- Branch /g) || []).length;
  const what = n === 0 ? "Burrow's note" : n === 1 ? "1 marked branch" : `${n} marked branches`;
  return h("details.note", null, h("summary", { text: what }), h("pre", { text: note }));
}

/** Editing a sent prompt: sending makes a new branch from the turn before
 * it, or a new session for a first prompt; the original stays (SPEC
 * §6.2c). */
function editor(id, m) {
  const tgt = editTarget(id, m.uuid);
  const [note, label] = tgt?.cwd
    ? ["Starts a new session in the same folder; this one stays as it is.", "Send as new session"]
    : [
        "Branches from the reply before this message; this thread stays as it is. Make the branch main to open it in this thread's place.",
        "Send as new branch",
      ];
  const ta = h("textarea.grow", { "aria-label": "Edit message", rows: 2, value: S.editing?.[2] ?? m.markdown });
  const send = () => A.editSend(ta.value);
  ta.addEventListener("keydown", (e) => {
    if (e.key === "Escape") A.editCancel();
    else if (e.key === "Enter" && !e.shiftKey && A.enterSends()) {
      e.preventDefault();
      send();
    }
  });
  requestAnimationFrame(() => {
    ta.focus();
    ta.dispatchEvent(new Event("input"));
  });
  return h(
    "div.msg.user",
    null,
    h(
      "div.bubble.editor",
      null,
      ta,
      h("p.note", { text: note }),
      h(
        "div.row.end",
        null,
        h("button.btn.ghost", { type: "button", onclick: () => A.editCancel() }, "Cancel"),
        h("button.btn.primary", { type: "button", onclick: send }, icon("branch"), label),
      ),
    ),
  );
}

const notice = (m) => h("div.notice", null, h("span", { text: oneLine(m.markdown, 160) }));

/** A run of thinking and tool steps, folded to one line; the steps are
 * built when first opened. */
function activity(a, running, cwd) {
  const run = running && runningStep(a);
  const sum = run ? `${run.tool} · ${oneLine(run.detail, 80)}` : activitySummary(a);
  const d = h("details.act", { open: S.openActivity.has(a.key) });
  d.append(
    h("summary", null, icon(a.steps.some((s) => s.tool) ? "tool" : "spark"), h(run ? "span.sum.pulse" : "span.sum", { text: sum })),
  );
  const fill = () => {
    if (d.open && !d._steps) d.append((d._steps = steps(a, cwd)));
  };
  d.addEventListener("toggle", () => {
    if (d.open) S.openActivity.add(a.key);
    else S.openActivity.delete(a.key);
    fill();
  });
  fill();
  return d;
}

function steps(a, cwd) {
  return h(
    "div.steps",
    null,
    a.steps.map((s, i) => (s.tool ? toolStep(s, `${a.key}#${i}`, cwd) : thinkingStep(s))),
  );
}

const thinkingStep = (s) =>
  h(
    "div.step",
    null,
    h("div.st-head", null, icon("spark"), h("small", { text: "Thinking" })),
    h("div.st-think", { text: s.text.trim() }),
  );

/** One tool step (conv.rs tool_step). Folded: its name, the first line of
 * what it was called with, and a line of its result; a tap on its head
 * unfolds the whole command and result. */
function toolStep(s, key, cwd) {
  const files = s.files.map((f) => relativeTo(f, cwd));
  const box = h("div.step.tool");
  const fill = () => {
    const open = S.openSteps.has(key);
    box.classList.toggle("open", open);
    const head = h(
      "button.st-head",
      { type: "button", "aria-expanded": String(open), onclick: () => (S.openSteps.has(key) ? S.openSteps.delete(key) : S.openSteps.add(key), fill()) },
      h("strong", { text: s.tool }),
      s.server && h("small", { text: s.server }),
      h("span.st-line", { text: !files.length && !open ? firstLine(s.detail) : "" }),
      icon(open ? "down" : "right"),
    );
    const kids = [
      head,
      ...files.map((f) => h("code.st-file", { text: f })),
      !files.length && open && s.detail && h("code.st-detail", { text: s.detail }),
      s.result
        ? h(
            s.result[1] ? "div.st-res.err" : "div.st-res",
            null,
            icon(s.result[1] ? "close" : "check"),
            h("span", { text: s.result[0] || "(no output)" }),
          )
        : h("div.st-res.pulse", { text: "running…" }),
    ];
    box.replaceChildren(...kids.filter(Boolean));
  };
  fill();
  return box;
}

/** A checkpoint branch's question (its title when the daemon hasn't read
 * the branch since it started). */
const ask = (k) => k.question || k.title || "branch";
const cpSig = (list) => list.map((k) => `${k.id}${k.state}${k.color}${k.unread}${ask(k)}`).join("|");

/** A branch point after a turn: one chip per checkpoint branch (§6.2b),
 * after `original` (a main line's chip of the line it left, §6.2d). */
function cpRow(list, original = null) {
  const chips = list.map((k) => {
    const kind = hlKind(k);
    const parent = k.parent_id && S.threads.get(k.parent_id);
    const b = h(
      `button.chip.${kind}`,
      { type: "button", dataset: { child: k.id }, "aria-label": `Open branch: ${ask(k)}` },
      h("i.dot"),
      h("span", { text: words(ask(k), 7) }),
      parent && parent.backend !== k.backend && h("small", { text: backendShortLabel(k.backend) }),
      k.state === "needs_input" && h("small", { text: "needs input" }),
      kind === "done" && k.unread && h("i.udot"),
    );
    b.style.setProperty("--hc", colorVar(k));
    return b;
  });
  return h("div.cps", null, icon("branch"), h("div.chips", null, original, chips));
}

/** The options of the questions a reply asks without waiting (Codex's
 * `request_user_input_async`): each sends itself as the next message. */
function replyQuestions(thread, m) {
  const box = h("div.reply-qs");
  const several = m.questions.filter((q) => q.options?.length).length > 1;
  m.questions.forEach((q, qi) => {
    if (!q.options?.length) return;
    if (several) box.append(h("small", { text: q.title }));
    const opts = h("div.opts", { role: "group", "aria-label": q.title });
    for (const o of q.options) {
      const b = h("button.opt", { type: "button" }, h("span", { text: o }));
      b.onclick = () => sendChoice(thread, replyChoice(m.questions, qi, o), box);
      opts.append(b);
    }
    box.append(opts);
  });
  return box;
}

/** Sends a reply question's option, shown at the end until its record
 * arrives (in the queue when the thread is busy). */
function sendChoice(thread, text, box) {
  const buttons = [...box.querySelectorAll("button")];
  for (const b of buttons) b.disabled = true;
  const tr = S.transcripts.get(thread);
  if (tr && !isBusy(S.threads.get(thread))) tr.sent = text;
  A.toLatest();
  request({ type: "send_message", thread, text }).catch((e) => {
    for (const b of buttons) b.disabled = false;
    if (tr?.sent === text) tr.sent = null;
    A.showError(e.message);
    A.invalidate("live");
  });
  A.invalidate("live");
}

/** Under the reply that ends a turn: branch from there. */
function forkRow(uuid) {
  return h(
    "div.reply-acts",
    null,
    h(
      "button.ib.sm.fork",
      { type: "button", dataset: { fork: uuid }, "aria-label": "Branch from this reply", title: "Branch from this reply" },
      icon("branch"),
    ),
  );
}

/** What a branch came from, pinned above its conversation (tapping it
 * goes back to the passage), unless its earlier turns show (`earlier`, a
 * main line). A checkpoint branch can be made main; a thread whose main
 * line is a branch says so (SPEC §6.2d). */
function pin(p, t, earlier) {
  const a = t?.anchor;
  const parent = a && S.threads.get(a.parent_id);
  const main = t && mainBranch(t.id);
  const canMain = !!a?.checkpoint && !a.handover && hasFeature("main_branch");
  const on = canMain && isMain(t.id);
  const cross = parent && parent.backend !== t.backend ? backendShortLabel(t.backend) : "";
  const sig = `${a ? `${a.quote}|${colorVar(t)}|${label(parent, 8)}|${cross}` : ""}|${earlier}|${canMain}/${on}|${main ? main.id + ask(main) : ""}`;
  if (p.pinSig === sig) return;
  p.pinSig = sig;
  const parts = [];
  if (main) {
    parts.push(
      h(
        "div.orig-banner",
        null,
        h("span", { text: `The original line. Opening this thread shows the main branch “${words(ask(main), 7)}”.` }),
        h("button.btn.ghost", { type: "button", onclick: () => A.openChild(main.id) }, "Open main"),
        h("button.btn.ghost", { type: "button", onclick: () => A.setMain(main.id, false) }, "Make this main"),
      ),
    );
  }
  // A thread continued on another agent shows the earlier part instead.
  if (a && !a.handover && !earlier) {
    const kind = a.checkpoint ? "Checkpoint branch" : "Branched from";
    const b = h(
      "button.pin",
      { type: "button", "aria-label": "Back to the passage in the parent" },
      h("small", null, icon("branch"), cross ? `${kind} · ${cross}` : kind),
      h("span.q", { text: a.checkpoint ? `Continues from the end of ${label(parent, 8)}` : a.quote }),
    );
    b.style.setProperty("--hc", colorVar(t));
    b.onclick = () => A.up();
    parts.push(b);
    if (canMain)
      parts.push(
        h(
          "button.btn.ghost.make-main",
          { type: "button", onclick: () => A.setMain(t.id, !on) },
          icon("branch"),
          on ? "Stop being main" : "Make main",
        ),
      );
  }
  p.pin.replaceChildren(...parts);
}

/** After the conversation: checkpoints of an unloaded turn, the pending
 * permission or question, the turn's error, and the working dots. The
 * pending card keeps its node (and what was typed) while it is pending. */
function tail(p, id, t, tr, endCps) {
  const pend = t?.pending;
  const err = t?.state === "error" ? t.error || "The turn failed." : null;
  const sig = `${endCps ? cpSig(endCps) : ""}|${pend?.id}|${err}|${t?.state}|${t?.backend}`;
  if (p.tailSig === sig) return;
  p.tailSig = sig;
  if (!pend) p.card = null;
  else if (p.card?._id !== pend.id) {
    p.card = pend.is_question ? question(id, pend) : permission(id, pend, backendShortLabel(t.backend));
    p.card._id = pend.id;
  }
  const typing = h("div.typing", { "aria-label": `${backendShortLabel(t?.backend)} is working`, hidden: t?.state !== "running" || !!liveOf(id).length }, h("i"), h("i"), h("i"));
  p.tail.replaceChildren(
    ...[endCps && cpRow(endCps), p.card, err && errBlock(id, t, err), typing].filter(Boolean),
  );
}

/** The failed turn, with Continue when its session can go on: it sends a
 * message, which resumes the session where it stopped. */
function errBlock(id, t, err) {
  const go = canContinue(t) && h("button.btn", { type: "button" }, "Continue");
  if (go)
    go.onclick = () => {
      go.disabled = true;
      request({ type: "send_message", thread: id, text: CONTINUE_PROMPT }).catch((e) => {
        go.disabled = false;
        A.showError(e.message);
      });
    };
  return h("div.turn-err", { role: "alert" }, icon("warning"), h("span", { text: err }), go);
}

/** Sends the answer; the card waits, disabled, for the daemon to take it.
 * If the daemon doesn't (the connection dropped, or it refused), the card
 * is built again so it can be answered again. */
function answer(card, thread, req, allow, extra) {
  card.classList.add("sent");
  for (const b of card.querySelectorAll("button")) b.disabled = true;
  request({ type: "answer_permission", thread, req_id: req, allow, ...extra }).catch((e) => {
    const p = panes.get(thread);
    if (p?.card === card) p.card = p.tailSig = null;
    A.showError(e.message);
    A.invalidate("conv");
  });
}

/** A tool call waiting for approval: what the agent says it is for, the
 * call (unfolding to the whole command), what exactly is asked, and the
 * agent's own review of it (Copilot's Assisted mode). */
function permission(id, p, agent) {
  const call = p.detail
    ? h(
        "details.ask-call",
        null,
        h("summary.ask-sum", { title: "Show the whole command" }, h("span.ask-line", { text: p.summary }), h("span.ask-whole", { text: "Whole command" })),
        h("pre.ask-sum", { text: p.detail }),
      )
    : h("pre.ask-sum", { text: p.summary });
  const r = p.review;
  const card = h(
    "div.card.ask",
    null,
    h("div.ask-head", null, icon("tool"), h("strong", { text: `${agent} wants to run a tool` })),
    p.intention && h("p.ask-why", { text: p.intention }),
    call,
    p.reason && h("small.ask-reason", { text: p.reason }),
    r &&
      h(
        r.approve ? "div.ask-review.ok" : "div.ask-review",
        null,
        icon(r.approve ? "check" : "warning"),
        h(
          "div",
          null,
          h("strong", { text: r.approve ? "Assisted review: looks safe" : "Assisted review: needs your approval" }),
          h("p", { text: r.rationale }),
          r.model && h("small", { text: r.model }),
        ),
      ),
  );
  card.append(
    h(
      "div.row",
      null,
      h("button.btn.primary", { type: "button", onclick: () => answer(card, id, p.id, true) }, icon("check"), "Allow"),
      h("button.btn", { type: "button", onclick: () => answer(card, id, p.id, false) }, icon("close"), "Deny"),
    ),
  );
  return card;
}

/** AskUserQuestion: options (one or several), an "Other" answer each; the
 * answers go back as `updated_input = {...input, answers: {question:
 * label(s)}}`, as the tool expects. */
function question(id, p) {
  const qs = (p.input?.questions || []).slice(0, 4);
  const picks = qs.map(() => new Set());
  const others = qs.map(() => h("input.other", { type: "text", placeholder: "Other…", "aria-label": "Other answer" }));
  const submit = h("button.btn.primary", { type: "button", disabled: true }, icon("check"), "Answer");
  const ready = () => {
    submit.disabled = !qs.every((_, i) => picks[i].size || others[i].value.trim());
  };
  const card = h("div.card.ask");
  // What the agent says about its questions (Copilot's `ask_user` message).
  if (p.intention) card.append(h("p.ask-why", { text: p.intention }));
  qs.forEach((q, i) => {
    const opts = h("div.opts", { role: q.multiSelect ? "group" : "radiogroup", "aria-label": q.question });
    for (const o of q.options || []) {
      const b = h("button.opt", { type: "button", "aria-pressed": "false" }, h("span", { text: o.label }), o.description && h("small", { text: o.description }));
      b.onclick = () => {
        const on = !picks[i].has(o.label);
        if (!q.multiSelect) {
          picks[i].clear();
          for (const x of opts.children) x.setAttribute("aria-pressed", "false");
        }
        if (on) picks[i].add(o.label);
        else picks[i].delete(o.label);
        b.setAttribute("aria-pressed", String(on));
        ready();
      };
      opts.append(b);
    }
    others[i].addEventListener("input", ready);
    card.append(
      h(
        "div.q",
        null,
        q.header && h("small.cap", { text: q.header }),
        h("p", { text: q.question }),
        q.multiSelect && h("small", { text: "Pick any" }),
        opts,
        others[i],
      ),
    );
  });
  submit.onclick = () => {
    const answers = {};
    qs.forEach((q, i) => {
      answers[q.question] = others[i].value.trim() || [...picks[i]].join(", ");
    });
    answer(card, id, p.id, true, { updated_input: { ...p.input, answers } });
  };
  const skip = () => answer(card, id, p.id, false, { message: "The user chose not to answer." });
  card.append(h("div.row", null, submit, h("button.btn.ghost", { type: "button", onclick: skip }, "Skip")));
  return card;
}
