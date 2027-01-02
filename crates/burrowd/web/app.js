// Burrow's phone client (SPEC §6.10): connects to the daemon that served
// it, keeps the model, and wires navigation, the top bar, the Branch bar
// and the overlays. Rendering is batched once per frame; the conversation
// patches itself in place (conv.js).

import * as composer from "./composer.js";
import { connect, request, send, useToken } from "./conn.js";
import * as conv from "./conv.js";
import * as drawer from "./drawer.js";
import * as nav from "./navigator.js";
import { pendingPrompt, retryImages } from "./images.js";
import { rangeToPassage } from "./marks.js";
import { closeTrace, followTrace, openTrace } from "./trace.js";
import {
  A,
  S,
  apply,
  backendLabel,
  breadcrumb,
  colorVar,
  editTarget,
  hasFeature,
  isBranch,
  isBusy,
  isMain,
  kids,
  label,
  mainEarlier,
  mainLine,
  mainTop,
  newSessionTitle,
  offeredBackends,
  resumeCommand,
  setting,
  topicFolder,
  transcript,
  unreadBelow,
  unreadTotal,
} from "./model.js";
import { folderName, h, icon, shellQuote, store, toast } from "./util.js";

const $ = (id) => document.getElementById(id);
const root = document.documentElement;
root.dataset.theme = store.get("burrow.theme") || "dark";

const wide = matchMedia("(min-width: 900px)");
const lightPref = matchMedia("(prefers-color-scheme: light)");
/** Enter sends where there is a keyboard; on touch it starts a new line. */
A.enterSends = () => matchMedia("(hover: hover) and (pointer: fine)").matches;

// -- rendering

const dirty = new Set();
let frame = 0;
/** Streamed words alone are drawn at most every LIVE_MS (about 15-20 times
 * a second with the frame's wait): a phone needn't lay out every word. */
const LIVE_MS = 50;
/** When the conversation was last drawn, and the wait for the next
 * live-only frame. */
let liveAt = -LIVE_MS;
let later = 0;
/** Scroll to do once the focused transcript is drawn: {id, hl} (hl: a
 * child to centre and flash; none: the latest message), or {id, restore}
 * (a kept pane reloaded: where it was left). */
let pendingScroll = null;

/** Marks parts for the next frame: conv, live, top, composer, drawer,
 * sheet. */
function invalidate(...parts) {
  for (const p of parts) dirty.add(p);
  if (frame) return;
  const wait = parts.every((p) => p === "live") ? liveAt + LIVE_MS - performance.now() : 0;
  if (wait > 0) {
    later ||= setTimeout(() => {
      later = 0;
      frame ||= requestAnimationFrame(flush);
    }, wait);
    return;
  }
  clearTimeout(later);
  later = 0;
  frame = requestAnimationFrame(flush);
}
A.invalidate = invalidate;

function flush() {
  frame = 0;
  if (dirty.has("conv")) syncEarlier();
  if (S.focus && !S.newRoot && !S.opening && (dirty.has("conv") || dirty.has("live"))) {
    if (dirty.has("conv")) conv.render(S.focus);
    else conv.renderLive(S.focus);
    liveAt = performance.now();
    if (pendingScroll?.id === S.focus && S.transcripts.get(S.focus)?.loaded) {
      if (pendingScroll.restore) conv.restore(pendingScroll.restore);
      else if (!pendingScroll.hl || !conv.scrollToChild(pendingScroll.hl)) conv.toBottom();
      pendingScroll = null;
      conv.placed();
    }
  }
  if (!S.focus && !S.newRoot && !S.opening && dirty.has("conv")) conv.clear(empty());
  if (dirty.has("top")) renderTop();
  if (dirty.has("composer")) composer.render();
  if (dirty.has("drawer") && (wide.matches || $("drawer").classList.contains("open"))) drawer.render();
  // Sheets follow the model, not every streamed word.
  if (!$("sheet").hidden && (dirty.size > 1 || !dirty.has("live"))) sheetUpdate?.();
  dirty.clear();
  const n = unreadTotal();
  // A work window (docs/PROFILES.md): blue sidebars, and said in the title.
  const work = hasFeature("work_window");
  if (work !== root.hasAttribute("data-work")) {
    root.toggleAttribute("data-work", work);
    applySettings();
  }
  const name = work ? "Burrow · Work" : "Burrow";
  document.title = n ? `(${n}) ${name}` : name;
}

const ALL = ["conv", "top", "composer", "drawer"];

/** The threads whose earlier turns show above the focused main line (SPEC
 * §6.2d): loaded with it, and let go once it is gone (unless a pane of
 * their own keeps them). */
let earlierOpen = new Set();
function syncEarlier() {
  const want = new Set(S.focus ? mainEarlier(S.focus).map((e) => e.thread) : []);
  for (const id of want) if (!S.transcripts.get(id)?.loaded) load(id);
  for (const id of earlierOpen) {
    if (want.has(id) || conv.paneOf(id)) continue;
    S.transcripts.delete(id);
    send({ type: "close_thread", thread: id });
  }
  earlierOpen = want;
}
const shownAbove = (id) => earlierOpen.has(id);

/** No thread yet: a way to start one. */
function empty() {
  return h(
    "div.empty",
    null,
    h("img", { src: "icon.svg", alt: "", width: 64, height: 64 }),
    h("h2", { text: "Burrow" }),
    h("p", { text: S.connected ? "Start a session, or pick one from the list." : "Connecting to burrowd…" }),
    S.connected &&
      h("button.btn.primary", { type: "button", onclick: () => A.newSession() }, icon("plus"), "New session"),
  );
}

/** The next frame shows the latest message (after sending one). */
A.toLatest = () => {
  pendingScroll = { id: S.focus };
};

// -- events

function onEvent(m, settled, first) {
  const was = m.type === "thread_updated" ? S.threads.get(m.thread.id) : null;
  const cues = apply(m);
  followTrace(m, cues);
  const focused = m.thread === S.focus;
  switch (m.type) {
    case "snapshot":
      S.connected = true;
      status("open");
      applySettings();
      // A later Snapshot on the same socket (the daemon catching up a
      // connection that fell behind) is followed by fresh copies of the
      // transcripts it has open: asking again would load them twice.
      if (first) {
        // The requests of the socket before are gone with it.
        for (const tr of S.transcripts.values()) tr.opening = false;
        reopen();
      } else markRead();
      nav.reconnected();
      retryImages();
      invalidate(...ALL);
      break;
    case "navigator":
      nav.changed();
      break;
    case "thread_updated": {
      const t = m.thread;
      if (t.id === S.focus) markRead();
      const near = t.id === S.focus || t.parent_id === S.focus || t.id === S.branch?.parent;
      invalidate("top", "drawer", ...(near ? ["composer"] : []), ...(t.id === S.focus ? ["live"] : []));
      // The focused thread, a child (its highlight) or the parent (the pin).
      const drawn = near || t.id === S.threads.get(S.focus)?.parent_id;
      if (drawn && conv.redraws(was, t)) invalidate("conv");
      break;
    }
    case "topics":
      // A rename, or a topic made or dropped; a new session's header names it.
      invalidate("drawer", "top");
      break;
    case "transcript":
      // Only threads with a pane keep their transcript, and those shown
      // above the focused main line.
      if (shownAbove(m.thread)) invalidate("conv");
      else if (!conv.paneOf(m.thread)) S.transcripts.delete(m.thread);
      else if (focused) invalidate("conv", "composer");
      break;
    case "messages_appended":
    case "transcript_tail":
    case "turn_complete":
      if (focused) invalidate("conv", "composer");
      else if (shownAbove(m.thread)) invalidate("conv");
      break;
    case "delta":
    case "live_html":
    case "streaming":
    case "message_complete":
      if (focused) invalidate("live");
      break;
    case "trace":
      invalidate("sheet");
      break;
    case "settings":
      applySettings();
      invalidate(...ALL);
      break;
    case "importable":
      invalidate("sheet");
      break;
    case "agent_models":
      // Model names in the composer's pill, the pickers.
      invalidate("composer", "sheet");
      break;
    case "agent_usage":
      // The agent and model sheets show it.
      invalidate("sheet");
      break;
    case "error":
      // A request's own error is reported by whoever sent it.
      if (!settled && m.code !== "overlap") showError(m.message);
      // An open that failed: the next show asks again.
      for (const tr of S.transcripts.values()) if (m.req != null && tr.opening === m.req) tr.opening = false;
      break;
  }
  for (const [kind, id] of cues) {
    if (kind === "flash") conv.flash(id);
    // Bring the permission or question card into view.
    if (kind === "needs_input" && id === S.focus) pendingScroll = { id };
    if (kind === "reload" && conv.paneOf(id)) load(id);
  }
}

/** Asks for `id`'s transcript, unless it is on its way already (going
 * A → B → A while A loads): it is read and sent whole each time. `opening`
 * holds the request's number until the transcript (or an error) answers. */
function load(id) {
  const tr = transcript(id);
  if (!tr.opening) tr.opening = send({ type: "open_thread", thread: id });
}

/** After a (re)connect: what was on screen is loaded again. */
function reopen() {
  if (S.focus) {
    load(S.focus);
    markRead();
    return;
  }
  const t = history.state?.t;
  if (t && S.threads.has(t)) return show(t, { mode: "none", hl: history.state.hl, visit: false });
  if (S.newRoot || S.opening) return;
  const first = [...S.threads.values()]
    .filter((x) => x.parent_id == null)
    .sort((a, b) => b.updated_at - a.updated_at)[0];
  if (first) show(mainLine(first.id), { mode: "replace", visit: false });
  else invalidate(...ALL);
}

function markRead() {
  const t = S.threads.get(S.focus);
  if (t?.unread && document.visibilityState === "visible") send({ type: "mark_read", thread: t.id });
}
document.addEventListener("visibilitychange", markRead);

function applySettings() {
  const s = setting("theme");
  const light = s === "light" || (s === "system" && lightPref.matches);
  root.dataset.theme = light ? "light" : "dark";
  store.set("burrow.theme", root.dataset.theme);
  const work = hasFeature("work_window");
  document.querySelector('meta[name="theme-color"]').content = work
    ? light ? "#e3ebf7" : "#16213a"
    : light ? "#f0eee9" : "#1d1c1a";
  document.body.classList.toggle("serif", setting("reply_font") === "serif");
}
lightPref.addEventListener("change", applySettings);

A.setSetting = (key, value) => {
  send({ type: "set_setting", key, value });
  S.settings.set(key, value);
  applySettings();
  invalidate(...ALL);
};

function showError(msg) {
  $("banner-text").textContent = msg;
  $("banner").hidden = false;
}
A.showError = showError;

// -- navigation

/** History entries are {t: thread, hl?: child to show, nr?: new-session
 * folder, ov?: an overlay}; Android's back walks them. */
function go(state, mode) {
  if (history.state?.ov) {
    closeOverlays();
    if (mode === "push") mode = "replace";
  }
  if (mode === "push") history.pushState(state, "");
  else if (mode === "replace") history.replaceState(state, "");
}

/** Shows a thread: `hl` scrolls to that child's highlight with a flash;
 * `mode` is how history records it (push, replace or none); `visit` is
 * false when the page opens it, not the user. */
function show(id, { hl = null, mode = "push", visit = true } = {}) {
  if (!S.threads.has(id)) return;
  if (visit && hasFeature("visits")) send({ type: "visit", thread: id });
  go(hl ? { t: id, hl } : { t: id }, mode);
  composer.switchDraft(id);
  if (S.branch && S.branch.parent !== id) S.branch = null;
  S.focus = id;
  S.newRoot = null;
  S.opening = null;
  S.editing = null;
  setSelection(null);
  const p = conv.show(id);
  // Drawn at once, "Loading…" until the transcript arrives.
  const tr = transcript(id);
  if (!tr.loaded) load(id);
  markRead();
  conv.render(id);
  if (hl || p.scroll == null) pendingScroll = { id, hl };
  else {
    conv.restore(p);
    // Reloading (a Snapshot came since: a reconnect), it keeps the place
    // it was left at, not the end.
    if (!tr.loaded) pendingScroll = { id, restore: p };
  }
  invalidate(...ALL);
}

/** A thread from the lists: its main line (SPEC §6.2d), which is itself
 * unless a branch of it was made main. */
A.open = (id, opts) => show(mainLine(id), opts);
/** The thread itself: a main branch's chip of the original line. */
A.openExact = (id) => show(id);
A.openTrace = openTrace;

/** A highlight or checkpoint chip: the child (or its main line), with
 * back returning to this passage (SPEC §6.10). */
function openChild(child) {
  if (!S.threads.has(child)) return;
  if (S.focus) history.replaceState({ t: S.focus, hl: child }, "");
  show(mainLine(child));
}
A.openChild = openChild;

/** Makes checkpoint branch `id` its parent's main line, or gives the line
 * back to the parent (SPEC §6.2d). */
A.setMain = (id, on) => request({ type: "set_main", thread: id, on }).catch((e) => showError(e.message));

/** Active rows open the parent at the highlight, not the branch (§6.5). */
A.openFromActive = (id) => {
  const t = S.threads.get(id);
  if (t?.parent_id) show(t.parent_id, { hl: id });
  else show(id);
};

/** Marks a branch for its parent, or unmarks it (docs/CONCLUSIONS.md). */
A.toggleMark = (id) => {
  const t = S.threads.get(id);
  if (t) request({ type: "set_marked", thread: id, on: !t.marked }).catch((e) => showError(e.message));
};

/** Asks a branch for its conclusion. */
A.conclude = (id) => request({ type: "conclude", thread: id }).catch((e) => showError(e.message));

/** Makes reply `uuid` the branch's conclusion. */
A.useAsConclusion = (id, uuid) =>
  request({ type: "set_conclusion", thread: id, message: uuid }).catch((e) => showError(e.message));

/** Up: the parent at the highlight; from a main line, as from the thread
 * it is opened from. */
A.up = () => {
  const t = S.threads.get(S.focus && mainTop(S.focus));
  if (t?.parent_id) show(t.parent_id, { hl: t.id });
};

/** "New session", or a topic's "+": composes it in the topic's latest
 * folder or the usual default_folder, falling back to the folder sheet
 * only when neither is set (matches desktop `begin_new_session`). */
A.newSession = (topic = null) => {
  const cwd = topic ? topicFolder(topic) : setting("default_folder") || null;
  if (cwd) A.newRoot(cwd, "push", topic);
  else A.sheet("New session", (body) => drawer.newSessionSheet(body, topic));
};

function newRootEmpty(cwd, topic) {
  return h(
    "div.empty",
    null,
    h("img", { src: "icon.svg", alt: "", width: 56, height: 56 }),
    h("h2", { text: newSessionTitle(cwd, topic) }),
    h("p", { text: cwd }),
    h("p.note", { text: "The agent runs in this folder with your usual settings, instructions, skills and MCP servers." }),
  );
}

/** The folder picker's choice: moves the session being composed there as
 * it is, or starts a new one (matches desktop `pick_folder`). */
A.pickFolder = (cwd, topic = null) => {
  cwd = cwd.trim();
  if (!cwd) return;
  if (S.newRoot == null) return A.newRoot(cwd, "push", topic);
  go({ t: S.focus, nr: cwd, tp: S.newOpts.topic }, "replace");
  composer.moveDraft(`new:${cwd}`);
  S.newRoot = cwd;
  conv.clear(newRootEmpty(cwd, S.newOpts.topic));
  invalidate(...ALL);
  composer.focus();
};

/** Writing the first message of a new session in `cwd`, filed under
 * `topic` when given; `mode` as for `show`. */
A.newRoot = (cwd, mode = "push", topic = null) => {
  go({ t: S.focus, nr: cwd, tp: topic }, mode);
  composer.switchDraft(`new:${cwd}`);
  S.newRoot = cwd;
  S.opening = null;
  S.newOpts = { model: null, effort: null, ultracode: false, backend: null, topic };
  S.branch = null;
  setSelection(null);
  conv.clear(newRootEmpty(cwd, topic));
  invalidate(...ALL);
  composer.focus();
};

addEventListener("popstate", (e) => {
  const st = e.state || {};
  closeOverlays();
  if (st.ov) history.replaceState({ ...st, ov: undefined }, "");
  if (st.nr) {
    if (S.newRoot !== st.nr || S.newOpts.topic !== (st.tp ?? null)) A.newRoot(st.nr, "none", st.tp ?? null);
    return;
  }
  const leftNew = S.newRoot != null;
  if (leftNew) composer.switchDraft(S.focus);
  S.newRoot = null;
  if (st.t && (st.t !== S.focus || leftNew)) show(st.t, { hl: st.hl, mode: "none" });
  else invalidate(...ALL);
});

/** What happens once a request from the composer is answered: open the new
 * session, or go back to the parent at the new highlight (setting "Return
 * to parent after sending"), else into the branch. */
A.afterSend = (kind, answer, failed, opening = null) => {
  answer.then(
    (ack) => {
      const id = ack.thread;
      if (!id || !kind) return;
      if (opening) {
        // Gone elsewhere meanwhile: the thread is in the list, no jump.
        if (S.opening !== opening) return;
        S.opening = null;
        // It opens on the prompt, not on "Loading…".
        const tr = transcript(id);
        if (!tr.loaded && !tr.messages.length) Object.assign(tr, { sent: opening.prompt, sentFiles: opening.files, seeded: true });
      }
      if (kind === "root") return show(id, { mode: "replace" });
      const parent = S.threads.get(id)?.parent_id;
      if (kind === "fork" && setting("return_to_parent") !== "false") {
        if (parent === S.focus) {
          pendingScroll = { id: parent, hl: id };
          invalidate("conv");
        } else if (parent) show(parent, { hl: id });
      } else if (parent) openChild(id);
      else show(id);
    },
    (err) => {
      if (err.code === "overlap" && err.thread) conv.flash(err.thread);
      else showError(err.message);
      // Still on screen: what was being written comes back.
      const back = opening && S.opening === opening;
      if (back) {
        S.opening = null;
        opening.restore?.();
        invalidate(...ALL);
      }
      if (!opening || back) failed?.();
    },
  );
};

/** A new session or branch is on its way: its prompt shows at once, with
 * the working dots, until the daemon names the thread. `o` is {title,
 * prompt, quote, restore}; `restore` brings back what was being written if
 * the daemon refuses. Returns `o` for `afterSend`. */
A.opening = (o) => {
  S.opening = o;
  S.newRoot = null;
  S.branch = null;
  S.editing = null;
  setSelection(null);
  const q =
    o.quote &&
    h("div.pin", { style: "--hc: var(--accent)" }, h("small", null, icon("branch"), "Branched from"), h("span.q", { text: o.quote }));
  const prompt = pendingPrompt(o.prompt, o.files);
  const dots = h("div.typing", { "aria-label": "Starting" }, h("i"), h("i"), h("i"));
  conv.clear(h("div.pane.opening", null, q, h("div.list", null, prompt), h("div.list", null, dots)));
  invalidate(...ALL);
  return o;
};

/** "Without return to parent", a branch opens on its own (`afterSend`). */
A.opensBranch = () => setting("return_to_parent") === "false";

// -- editing

A.editCancel = () => {
  S.editing = null;
  invalidate("conv");
};

/** An edited prompt goes out as a new branch from the turn before it (or
 * a new session for a first prompt), the original staying (SPEC §6.2c). */
A.editSend = (text) => {
  const [thread, uuid] = S.editing || [];
  const tgt = thread && editTarget(thread, uuid);
  text = text.trim();
  if (!tgt || !text) return;
  const t = S.threads.get(thread);
  const msg = tgt.cwd
    ? {
        type: "new_session",
        cwd: tgt.cwd,
        text,
        model: t.model || "",
        effort: t.effort || "",
        permission_mode: t.permission_mode,
        ultracode: !!t.ultracode,
        backend: t.backend,
      }
    : { type: "checkpoint", parent: tgt.parent, at: tgt.at, text };
  const o = A.opening({
    title: tgt.cwd ? `New session in ${folderName(tgt.cwd)}` : "New branch",
    prompt: text,
    restore: () => {
      show(thread, { mode: "none" });
      S.editing = [thread, uuid, text];
    },
  });
  A.afterSend("edit", request(msg), null, o);
};

// -- selection → Branch

/** The selected text, as shown, while the Comment button is up. */
let commentText = "";

let selTimer = 0;
document.addEventListener("selectionchange", () => {
  clearTimeout(selTimer);
  selTimer = setTimeout(checkSelection, 200);
});

const WHY = {
  pre_compact: "This text is from before the last /compact; Claude Code can't branch from there.",
  mid_turn: "This message was sent mid-turn; branch from the reply after it.",
  not_text: "Only prompts and replies can be branched from.",
};

/** A selection inside one message maps to a passage; one overlapping a
 * highlight flashes it instead (D11). Any selected text can be commented. */
function checkSelection() {
  const sel = getSelection();
  if (!sel.rangeCount || sel.isCollapsed || !S.focus || S.newRoot) return setSelection(null);
  const r = sel.getRangeAt(0);
  const start = r.startContainer.nodeType === 1 ? r.startContainer : r.startContainer.parentElement;
  const md = start?.closest(".md[data-uuid]");
  if (!md || !conv.el.contains(md)) return setSelection(null);
  const text = sel.toString().trim() ? sel.toString() : "";
  const msg = S.transcripts.get(S.focus)?.messages.find((m) => m.uuid === md.dataset.uuid);
  if (!msg) return setSelection(null, null, text);
  if (msg.unanchorable) return setSelection(null, WHY[msg.unanchorable], text);
  const p = rangeToPassage(r, md, msg.markdown);
  if (!p) return setSelection(null, null, text);
  const clash = kids(S.focus).find(
    (c) => c.anchor && !c.anchor.checkpoint && c.anchor.message_uuid === p.uuid && p.start < c.anchor.end && c.anchor.start < p.end,
  );
  if (clash) {
    conv.flash(clash.id);
    return setSelection(null, "This passage already has a branch.", text);
  }
  setSelection({ parent: S.focus, ...p }, null, text);
}

function setSelection(sel, hint, comment = "") {
  S.selection = sel;
  commentText = comment;
  const bar = $("selbar");
  bar.hidden = !sel && !hint && !commentText;
  $("sel-hint").textContent = hint || "";
  $("sel-hint").hidden = !hint;
  $("sel-branch-split").hidden = !sel;
  $("sel-comment-split").hidden = !commentText;
  // Each has a narrow mic part: the same action, then dictation.
  $("sel-branch-voice").hidden = $("sel-comment-voice").hidden = !hasFeature("dictation");
}

$("selbar").addEventListener("pointerdown", (e) => e.preventDefault()); // keep the selection

/** Branch: the passage becomes the composer's pending branch. By voice,
 * recording starts for its question instead of the keyboard coming up. */
function branchSelection(voice) {
  if (!S.selection) return;
  S.branch = S.selection;
  getSelection().removeAllRanges();
  setSelection(null);
  composer.render();
  if (voice) composer.dictate();
  else composer.focus();
}

/** Comment: the passage is quoted into the composer, for a remark typed or
 * dictated below it. */
function commentSelection(voice) {
  const text = commentText;
  if (!text) return;
  getSelection().removeAllRanges();
  setSelection(null);
  composer.insertQuote(text, !voice);
  if (voice) composer.dictate();
}

$("sel-branch").onclick = () => branchSelection(false);
$("sel-branch-voice").onclick = () => branchSelection(true);
$("sel-comment").onclick = () => commentSelection(false);
$("sel-comment-voice").onclick = () => commentSelection(true);

// -- the conversation's controls

conv.el.addEventListener("click", (e) => {
  const t = e.target;
  const edit = t.closest("[data-edit]");
  if (edit) {
    S.editing = [S.focus, edit.dataset.edit];
    return invalidate("conv");
  }
  const fork = t.closest("[data-fork]");
  if (fork) {
    S.branch = { parent: S.focus, checkpoint: true, at: fork.dataset.fork };
    composer.render();
    return composer.focus();
  }
  // A link opens; the rest of its highlight opens the branch.
  if (t.closest("a[href]")) return;
  const hit = t.closest("[data-child]");
  // A tap that ends a selection is not a tap on the highlight.
  if (hit && getSelection().isCollapsed) openChild(hit.dataset.child);
});

document.addEventListener("input", (e) => {
  if (e.target.matches?.("textarea.grow, #input")) composer.grow(e.target);
});

// -- top bar

function renderTop() {
  $("navbtn").hidden = !nav.available();
  nav.follow(S.focus);
  const n = unreadTotal();
  $("menu-badge").textContent = n ? String(n) : "";
  $("menu-badge").hidden = !n;
  const crumbs = $("crumbs");
  const t = S.threads.get(S.focus);
  $("up").hidden = $("more").hidden = true;
  if (S.opening) return crumbs.replaceChildren(h("span.title", { text: S.opening.title }));
  if (S.newRoot) {
    crumbs.replaceChildren(
      h("span.title", null, h("span", { text: newSessionTitle(S.newRoot, S.newOpts.topic) })),
      h(
        "button.btn.ghost.folder-btn",
        {
          type: "button",
          title: `Runs in ${S.newRoot}. Tap to pick another folder.`,
          onclick: () => A.sheet("Folder", (body) => drawer.newSessionSheet(body, S.newOpts.topic)),
        },
        icon("folder"),
        h("span", { text: folderName(S.newRoot) }),
      ),
      h("button.btn.ghost", { type: "button", onclick: () => history.back() }, "Cancel"),
    );
    return;
  }
  if (!t) return crumbs.replaceChildren(h("span.title", { text: "Burrow" }));
  const trail = breadcrumb(t.id);
  const shown = wide.matches ? trail : trail.slice(-2);
  crumbs.replaceChildren(
    ...shown.flatMap((c, i) => {
      const last = i === shown.length - 1;
      const dot = c.color && h("i.dot.done");
      dot?.style.setProperty("--hc", colorVar(c));
      const crumb = last
        ? h("span.title", null, dot, h("span", { text: label(c, 6) }))
        : h("button.crumb", { type: "button", onclick: () => show(c.id) }, dot, h("span", { text: label(c, 3) }));
      return i ? [icon("right"), crumb] : [crumb];
    }),
  );
  $("more").hidden = false;
  if (S.threads.get(mainTop(t.id))?.parent_id) {
    const below = unreadBelow(t.id);
    $("up").hidden = false;
    $("up-count").textContent = below ? String(below) : "";
  }
}

$("up").onclick = () => A.up();
$("menu").onclick = openDrawer;
$("more").onclick = () => A.sheet("This thread", threadMenu);
$("banner-close").onclick = () => ($("banner").hidden = true);
wide.addEventListener("change", () => {
  closeOverlays();
  invalidate(...ALL);
});

/** Rename, re-roll the colour, regenerate the name, mark for parent, conclude, continue in a terminal, pin,
 * do, and archive or restore. */
function threadMenu(body) {
  const t = S.threads.get(S.focus);
  if (!t) return;
  const item = (glyph, text, onclick) => h("button.row.mi", { type: "button", onclick }, icon(glyph), h("span", { text }));
  const close = (f) => () => {
    dismiss();
    f();
  };
  // Left out: the items that don't apply (`false`, `undefined`, "").
  body.append(
    ...[
      item("pencil", "Rename", () => A.sheet("Rename", rename)),
      t.color && item("refresh", "New colour", close(() => send({ type: "reroll_color", thread: t.id }))),
      t.session_id && item("refresh", "Regenerate name", close(() => send({ type: "regenerate_title", thread: t.id }))),
      isBranch(t) &&
        item(
          "back",
          t.marked ? "Unmark for parent" : "Mark for parent (the thread above hears its conclusion)",
          close(() => A.toggleMark(t.id)),
        ),
      t.anchor?.checkpoint &&
        !t.anchor.handover &&
        hasFeature("main_branch") &&
        item(
          "branch",
          isMain(t.id) ? "Give the main line back to the thread above" : "Make main (opens in place of the thread above)",
          close(() => A.setMain(t.id, !isMain(t.id))),
        ),
      isBranch(t) &&
        !["waiting", "writing"].includes(t.concluding?.state) &&
        item("check", t.conclusion ? "Conclude again" : "Conclude", close(() => A.conclude(t.id))),
      isBranch(t) &&
        !t.archived &&
        item(
          "archive",
          "Mark and archive",
          close(() => {
            send({ type: "set_marked", thread: t.id, on: true });
            send({ type: "set_archived", thread: t.id, archived: true });
          }),
        ),
      t.session_id &&
        item(
          "terminal",
          "Copy the command that resumes it in a terminal",
          close(() => copy(`cd ${shellQuote(t.cwd)} && ${resumeCommand(t)}`)),
        ),
      !t.archived &&
        item(
          "pin",
          t.todo ? "Unpin" : "Pin",
          close(() => send({ type: "set_todo", thread: t.id, todo: !t.todo })),
        ),
      hasFeature("profiles") &&
        (hasFeature("work_window")
          ? item(
              "back",
              "Move to hobby",
              close(() => {
                send({ type: "set_work", thread: t.id, work: false });
                toast("Moved to hobby: it's in the normal window now.");
              }),
            )
          : item(
              "back",
              "Move to work",
              close(() => {
                send({ type: "set_work", thread: t.id, work: true });
                toast("Moved to work: it's in Burrow Work now.");
              }),
            )),
      t.archived
        ? item("unarchive", "Restore to the lists", close(() => send({ type: "set_archived", thread: t.id, archived: false })))
        : item(
            "archive",
            t.parent_id ? "Archive this branch" : "Archive this session and its branches",
            close(() => {
              send({ type: "set_archived", thread: t.id, archived: true });
              toast("Archived. Restore it from the bottom of the session list.");
            }),
          ),
    ].filter(Boolean),
  );
}

function rename(body) {
  const t = S.threads.get(S.focus);
  const f = h("input.field", { type: "text", value: t?.title || "", "aria-label": "Title" });
  const save = () => {
    const title = f.value.trim();
    if (title && t) send({ type: "set_title", thread: t.id, title });
    dismiss();
  };
  f.addEventListener("keydown", (e) => e.key === "Enter" && save());
  body.append(h("div.row", null, f, h("button.btn.primary", { type: "button", onclick: save }, "Save")));
  requestAnimationFrame(() => f.select());
}

/** Clipboard, also over plain HTTP (no Clipboard API there); shows the
 * text when neither works. */
function copy(text) {
  const legacy = () => {
    const ta = h("textarea", { value: text, readonly: true });
    document.body.append(ta);
    ta.select();
    const ok = document.execCommand("copy");
    ta.remove();
    toast(ok ? "Copied." : text);
  };
  if (navigator.clipboard && isSecureContext) navigator.clipboard.writeText(text).then(() => toast("Copied."), legacy);
  else legacy();
}

// -- overlays

let sheetUpdate = null;

function openDrawer() {
  if (wide.matches) return;
  history.pushState({ ...history.state, ov: "drawer" }, "");
  $("drawer").classList.add("open");
  $("scrim").hidden = false;
  drawer.render();
  $("drawer").querySelector("button")?.focus({ preventScroll: true });
}

/** A bottom sheet; `build(body)` fills it and may return an update
 * function, run on every frame with changes while it is open. */
A.sheet = (title, build) => {
  closeTrace();
  const st = { ...history.state, ov: "sheet" };
  if (history.state?.ov) history.replaceState(st, "");
  else history.pushState(st, "");
  $("drawer").classList.remove("open");
  $("sheet-title").textContent = title;
  const body = $("sheet-body");
  body.replaceChildren();
  sheetUpdate = build(body) || null;
  $("sheet").hidden = false;
  $("scrim").hidden = false;
  body.querySelector("input, button")?.focus({ preventScroll: true });
};

function closeOverlays() {
  $("drawer").classList.remove("open");
  $("sheet").hidden = true;
  $("scrim").hidden = true;
  sheetUpdate = null;
  closeTrace();
}

/** Closing an overlay from the page walks back over its history entry. */
function dismiss() {
  if (history.state?.ov) history.back();
  else closeOverlays();
}

$("scrim").onclick = dismiss;
$("sheet-close").onclick = dismiss;
$("sheet").addEventListener("click", (e) => e.target === $("sheet") && dismiss());
$("drawer-close").onclick = dismiss;
$("new").onclick = () => A.newSession();
$("settings").onclick = () => A.sheet("Settings", drawer.settingsSheet);
function filter() {
  S.filter = $("filter").value;
  $("filter-clear").hidden = !S.filter;
  drawer.render();
}
$("filter").addEventListener("input", filter);
$("filter-clear").onclick = () => {
  $("filter").value = "";
  filter();
  $("filter").focus();
};
addEventListener("keydown", (e) => {
  if (e.key !== "Escape") return;
  if (!$("sheet").hidden || $("drawer").classList.contains("open")) dismiss();
  else if (S.branch) {
    S.branch = null;
    composer.render();
  }
});

// -- connection

/** Connection state: a calm line while reconnecting, the token screen
 * when there is no token or the daemon refused it. */
function status(s) {
  S.connected = s === "open";
  const line = $("conn");
  line.hidden = s === "open" || s === "token" || s === "refused";
  line.textContent = s === "connecting" ? "Connecting…" : "Reconnecting…";
  const screen = $("token");
  screen.hidden = s !== "token" && s !== "refused";
  $("token-why").textContent =
    s === "refused"
      ? "burrowd refused this token. Paste the link `burrowd token` prints, or just its token."
      : "Paste the link `burrowd token` prints (or scan `burrowd token --qr`), or just its token.";
  if (!screen.hidden) $("token-input").focus();
}

$("token-form").addEventListener("submit", (e) => {
  e.preventDefault();
  const v = $("token-input").value;
  if (v.trim()) useToken(v);
});

// Visual viewport: the composer stays above the on-screen keyboard where
// the browser doesn't resize the layout for it (iOS). Not while zoomed in.
const vv = visualViewport;
vv?.addEventListener("resize", () => {
  if (Math.abs(vv.scale - 1) < 0.01) root.style.setProperty("--app-h", `${vv.height}px`);
});

for (const el of document.querySelectorAll("[data-i]")) el.prepend(icon(el.dataset.i));
composer.init();
nav.init();
invalidate(...ALL);
connect({ event: onEvent, status });
