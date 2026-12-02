// The conversation (SPEC §6.2–6.3): one pane per thread, the last few kept
// so going back is instant. A pane is patched in place: one node per
// transcript item, keyed by uuid and rebuilt only when its content changes;
// streaming blocks grow by appending text; highlights are painted onto the
// daemon's HTML without re-rendering it.

import { request } from "./conn.js";
import { paint } from "./marks.js";
import {
  A,
  S,
  activitySummary,
  checkpoints,
  colorVar,
  editTarget,
  highlights,
  hlKind,
  items,
  label,
  liveOf,
  runningStep,
} from "./model.js";
import { h, icon, oneLine, words } from "./util.js";

export const el = document.getElementById("conv");
const panes = new Map();
/** Panes (and their transcripts) kept besides the one on screen. */
const KEEP = 4;

/** Puts `id`'s pane on screen (created on first use) and returns it. The
 * least recently shown pane beyond KEEP is dropped with its transcript. */
export function show(id) {
  const cur = el.firstChild?._pane;
  if (cur) cur.scroll = el.scrollTop;
  let p = panes.get(id);
  if (p) panes.delete(id);
  else {
    p = { id, nodes: new Map(), lives: new Map(), scroll: null };
    p.pin = h("div");
    p.list = h("div.list");
    p.live = h("div.list");
    p.tail = h("div.list");
    p.el = h("div.pane", null, p.pin, p.list, p.live, p.tail);
    p.el._pane = p;
  }
  panes.set(id, p);
  for (const old of panes.keys()) {
    if (panes.size <= KEEP + 1) break;
    panes.delete(old);
    S.transcripts.delete(old);
  }
  if (el.firstChild !== p.el) el.replaceChildren(p.el);
  return p;
}

/** Shows nothing (a new session being written, or no thread yet). */
export function clear(note) {
  const cur = el.firstChild?._pane;
  if (cur) cur.scroll = el.scrollTop;
  el.replaceChildren(note);
}

export const atBottom = () => el.scrollHeight - el.scrollTop - el.clientHeight < 80;
export const toBottom = () => {
  el.scrollTop = el.scrollHeight;
};
export const paneOf = (id) => panes.get(id);

/** Scrolls a child's highlight (or checkpoint chip) to the middle and
 * flashes it; false when it isn't drawn. */
export function scrollToChild(child) {
  const t = el.querySelector(`[data-child="${CSS.escape(child)}"]`);
  if (!t) return false;
  t.scrollIntoView({ block: "center" });
  flash(child);
  return true;
}

export function flash(child) {
  for (const t of el.querySelectorAll(`[data-child="${CSS.escape(child)}"]`)) {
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
  pin(p, t);
  if (!tr) return;
  const err = t?.state === "error" ? t.error || "" : null;
  const cps = checkpoints(id);
  const running = t?.state === "running";
  const editing = S.editing?.[0] === id ? S.editing[1] : null;
  const want = [];
  // Whether an anchorable text precedes: then a prompt can be edited
  // (view::edit_target, without its rescans).
  let prev = false;
  const list = items(tr.messages);
  // Only the last activity can be the running one.
  const lastAct = running ? list.findLastIndex((x) => x.steps) : -1;
  list.forEach((it, i) => {
    if (it.steps) {
      const live = i === lastAct;
      const sig = `${it.steps.length}/${it.steps.filter((s) => s.result).length}/${live}`;
      want.push(["a" + it.key, sig, () => activity(it, live)]);
      return;
    }
    const m = it.m;
    if (m.kind === "notice") {
      // A failed turn's notice shows once, in the error block.
      if (!err?.includes(m.markdown.trim())) want.push(["n" + m.uuid, m.markdown, () => notice(m)]);
    } else {
      const editable = m.role === "user" && (prev || !t?.anchor || !!t.anchor.checkpoint);
      const ed = editing === m.uuid;
      const sig = `${m.role}${editable}${ed}${m.html ?? m.markdown}`;
      want.push(["m" + m.uuid, sig, () => (ed ? editor(id, m) : message(m, editable))]);
      if (m.unanchorable == null) prev = true;
    }
    const c = cps.get(m.uuid);
    if (c) want.push(["c" + m.uuid, cpSig(c), () => cpRow(c)]);
  });
  if (!want.length) {
    const note = !tr.loaded ? "Loading…" : running ? "Starting…" : "Nothing here yet.";
    want.push(["note", note, () => h("p.note", { text: note })]);
  }
  reconcile(p.list, p.nodes, want);
  const hl = highlights(id);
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

/** Makes `parent`'s children match `want` ([key, sig, make]): a node is
 * kept while its signature holds, so unchanged messages are never rebuilt. */
function reconcile(parent, nodes, want) {
  const keep = new Map();
  let cur = parent.firstChild;
  for (const [key, sig, make] of want) {
    let n = nodes.get(key);
    if (!n || n._sig !== sig) {
      if (n) {
        if (n === cur) cur = n.nextSibling;
        n.remove();
      }
      n = make();
      n._sig = sig;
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
    p.sentNode =
      tr.sent && h("div.msg.user.pending", null, h("div.bubble", null, h("div.md", null, h("p.plain", { text: tr.sent }))));
    if (p.sentNode) p.live.append(p.sentNode);
  }
  for (const l of live) {
    let n = p.lives.get(l.id);
    if (!n) {
      n = liveNode(l.kind);
      p.lives.set(l.id, n);
      p.live.append(n);
    }
    n._set(l.text);
  }
  // Sent mid-turn, it waits for that turn to end: what still streams is
  // the reply before it.
  if (p.sentNode && tr.queued && p.live.lastChild !== p.sentNode) p.live.append(p.sentNode);
  const t = S.threads.get(id);
  p.tail.querySelector(".typing")?.toggleAttribute("hidden", !!live.length || t?.state !== "running");
}

function liveNode(kind) {
  if (kind === "thinking") {
    const out = h("div.th-tail");
    const n = h("div.thinking", null, h("div.th-head", null, icon("spark"), h("span.pulse", { text: "Thinking…" })), out);
    n._set = (text) => {
      out.textContent = Array.from(oneLine(text.slice(-600), 600)).slice(-180).join("");
    };
    return n;
  }
  const t = document.createTextNode("");
  const n = h("div.msg.asst", null, h("div.md.stream", null, h("p", null, t)));
  let len = 0;
  n._set = (text) => {
    if (text.length > len) t.appendData(text.slice(len));
    len = text.length;
  };
  return n;
}

/** A prompt (in a bubble, with Edit) or a reply, as the daemon's HTML. */
function message(m, editable) {
  const md = h("div.md", { dataset: { uuid: m.uuid } });
  if (m.html != null) md.innerHTML = m.html;
  // Without HTML the text is its own source: one span from offset 0.
  else md.append(h("p.plain", null, h("span", { dataset: { s: 0 }, text: m.markdown })));
  const n =
    m.role === "user"
      ? h(
          "div.msg.user",
          null,
          h("div.bubble", null, md),
          editable &&
            h("button.edit", { type: "button", dataset: { edit: m.uuid }, "aria-label": "Edit this message" }, icon("pencil"), "Edit"),
        )
      : h("div.msg.asst", null, md);
  n._md = md;
  return n;
}

/** Editing a sent prompt: sending makes a new branch from the turn before
 * it (or a new session for a first prompt); the original stays. */
function editor(id, m) {
  const fresh = !!editTarget(id, m.uuid)?.cwd;
  const ta = h("textarea.grow", { "aria-label": "Edit message", rows: 2, value: m.markdown });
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
      h("p.note", {
        text: fresh
          ? "Starts a new session in the same folder; this one stays as it is."
          : "Branches from the reply before this message; this thread stays as it is.",
      }),
      h(
        "div.row.end",
        null,
        h("button.btn.ghost", { type: "button", onclick: () => A.editCancel() }, "Cancel"),
        h("button.btn.primary", { type: "button", onclick: send }, icon("branch"), fresh ? "Send as new session" : "Send as new branch"),
      ),
    ),
  );
}

const notice = (m) => h("div.notice", null, h("span", { text: oneLine(m.markdown, 160) }));

/** A run of thinking and tool steps, folded to one line; the steps are
 * built when first opened. */
function activity(a, running) {
  const run = running && runningStep(a);
  const sum = run ? `${run.tool} · ${oneLine(run.detail, 80)}` : activitySummary(a);
  const d = h("details.act", { open: S.openActivity.has(a.key) });
  d.append(
    h("summary", null, icon(a.steps.some((s) => s.tool) ? "tool" : "spark"), h(run ? "span.sum.pulse" : "span.sum", { text: sum })),
  );
  const fill = () => {
    if (d.open && !d._steps) d.append((d._steps = steps(a)));
  };
  d.addEventListener("toggle", () => {
    if (d.open) S.openActivity.add(a.key);
    else S.openActivity.delete(a.key);
    fill();
  });
  fill();
  return d;
}

function steps(a) {
  return h(
    "div.steps",
    null,
    a.steps.map((s) =>
      s.tool
        ? h(
            "div.step",
            null,
            h("div.st-head", null, h("strong", { text: s.tool }), s.server && h("small", { text: s.server })),
            s.detail && h("code.st-detail", { text: oneLine(s.detail, 300) }),
            s.result
              ? h(
                  s.result[1] ? "div.st-res.err" : "div.st-res",
                  null,
                  icon(s.result[1] ? "close" : "check"),
                  h("span", { text: s.result[0] || "(no output)" }),
                )
              : h("div.st-res.pulse", { text: "running…" }),
          )
        : h(
            "div.step",
            null,
            h("div.st-head", null, icon("spark"), h("small", { text: "Thinking" })),
            h("div.st-think", { text: s.text.trim() }),
          ),
    ),
  );
}

/** A checkpoint branch's question (its title when the daemon hasn't read
 * the branch since it started). */
const ask = (k) => k.question || k.title || "branch";
const cpSig = (list) => list.map((k) => `${k.id}${k.state}${k.color}${k.unread}${ask(k)}`).join("|");

/** A branch point after a turn: one chip per checkpoint branch (§6.2b). */
function cpRow(list) {
  const chips = list.map((k) => {
    const kind = hlKind(k);
    const b = h(
      `button.chip.${kind}`,
      { type: "button", dataset: { child: k.id }, "aria-label": `Open branch: ${ask(k)}` },
      h("i.dot"),
      h("span", { text: words(ask(k), 7) }),
      k.state === "needs_input" && h("small", { text: "needs input" }),
      kind === "done" && k.unread && h("i.udot"),
    );
    b.style.setProperty("--hc", colorVar(k));
    return b;
  });
  return h("div.cps", null, icon("branch"), h("div.chips", null, chips));
}

/** What a branch came from, pinned above its conversation; tapping it goes
 * back to the passage. */
function pin(p, t) {
  const a = t?.anchor;
  const parent = a && S.threads.get(a.parent_id);
  const sig = a ? `${a.quote}|${colorVar(t)}|${label(parent, 8)}` : "";
  if (p.pinSig === sig) return;
  p.pinSig = sig;
  if (!a) return p.pin.replaceChildren();
  const b = h(
    "button.pin",
    { type: "button", "aria-label": "Back to the passage in the parent" },
    h("small", null, icon("branch"), a.checkpoint ? "Checkpoint branch" : "Branched from"),
    h("span.q", { text: a.checkpoint ? `Continues from the end of ${label(parent, 8)}` : a.quote }),
  );
  b.style.setProperty("--hc", colorVar(t));
  b.onclick = () => A.up();
  p.pin.replaceChildren(b);
}

/** After the conversation: checkpoints of an unloaded turn, the pending
 * permission or question, the turn's error, and the working dots. The
 * pending card keeps its node (and what was typed) while it is pending. */
function tail(p, id, t, tr, endCps) {
  const pend = t?.pending;
  const err = t?.state === "error" ? t.error || "The turn failed." : null;
  const sig = `${endCps ? cpSig(endCps) : ""}|${pend?.id}|${err}|${t?.state}`;
  if (p.tailSig === sig) return;
  p.tailSig = sig;
  if (!pend) p.card = null;
  else if (p.card?._id !== pend.id) {
    p.card = pend.is_question ? question(id, pend) : permission(id, pend);
    p.card._id = pend.id;
  }
  const typing = h("div.typing", { "aria-label": "Claude is working", hidden: t?.state !== "running" || !!liveOf(id).length }, h("i"), h("i"), h("i"));
  p.tail.replaceChildren(
    ...[endCps && cpRow(endCps), p.card, err && h("div.turn-err", { role: "alert" }, icon("warning"), h("span", { text: err })), typing].filter(Boolean),
  );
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

function permission(id, p) {
  const card = h(
    "div.card.ask",
    null,
    h("div.ask-head", null, icon("tool"), h("strong", { text: "Claude wants to run a tool" })),
    h("pre.ask-sum", { text: p.summary }),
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
