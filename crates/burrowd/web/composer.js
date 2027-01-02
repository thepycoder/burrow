// The composer, the same in every thread (SPEC §6.2 step 3): a message, a
// branch's first question, a checkpoint branch or a new session. Attach
// uploads files to the daemon; the mic records (or uses the phone's own
// recorder) and has the daemon transcribe.

import { buffered, isOpen, request, send, whenOpen } from "./conn.js";
import {
  A,
  claudeFamilies,
  MAX_AUDIO_BYTES,
  MAX_UPLOAD_BYTES,
  S,
  COPILOT_AGENT_MODES,
  PERMISSION_MODES,
  backendLabel,
  backendShortLabel,
  copilotMode,
  defaultPermissionMode,
  EFFORTS,
  offeredEfforts,
  hasFeature,
  isBusy,
  label,
  modelLabel,
  modelSetting,
  setting,
  modelGroups,
  agentModels,
  usageSummary,
  agentModelGroups,
  fullModelName,
  searchModels,
  sendNowButton,
  conclusionPending,
  markedKids,
  refining,
  defaultBackendFor,
  offeredBackends,
  permissionLabel,
  splitCopilotMode,
  newSessionTitle,
  withQuote,
} from "./model.js";
import { renderPlan } from "./plan.js";
import { renderTasks } from "./tasks.js";
import { renderContext } from "./context.js";
import { base64, decode, h, icon, memo, oneLine, store, toast, utf8, words } from "./util.js";

const $ = (id) => document.getElementById(id);
const input = $("input");
const files = $("files");
const audio = $("audiofile");
/** Uploads run one at a time: one file's base64 in memory at once. */
let uploads = Promise.resolve();
/** The mic: state idle, starting (asking for the microphone), rec or busy
 * (transcribing); `gen` tells a cancelled or replaced recording's late
 * callbacks apart. */
/** `sink`: where the text goes instead of the composer, and `onState`
 * who hears how it goes (the navigator's bar, navigator.js). */
const dict = { state: "idle", rec: null, t0: 0, gen: 0, sink: null, onState: null };

export function init() {
  input.addEventListener("keydown", (e) => {
    if (e.key === "Enter" && !e.shiftKey && !e.isComposing && A.enterSends()) {
      e.preventDefault();
      submit();
    }
  });
  input.addEventListener("input", sendState);
  // A pasted image (a screenshot) is attached, not pasted as text.
  input.addEventListener("paste", (e) => {
    const pasted = [...(e.clipboardData?.files || [])].filter((f) => f.type.startsWith("image/"));
    if (!pasted.length) return;
    e.preventDefault();
    addFiles(pasted.map((f, i) => (f.name && f.name !== "image.png" ? f : renamed(f, i))));
  });
  $("send").onclick = submit;
  $("stop").onclick = stop;
  $("cpbtn").onclick = () => {
    S.branch = { parent: S.focus, checkpoint: true };
    focus();
    render();
  };
  $("attach").onclick = () => files.click();
  files.onchange = () => {
    addFiles(files.files);
    files.value = "";
  };
  $("modelpill").onclick = () => {
    resetModelSearch();
    A.sheet("Model and effort", modelSheet);
  };
  $("ultra").onclick = toggleUltracode;
  $("backendpill").onclick = () => (S.newRoot || switchChoices(optionsThread()).length) && A.sheet("Agent", agentSheet);
  $("mic").onclick = mic;
  $("dict-cancel").onclick = cancelDictation;
  audio.onchange = () => {
    const f = audio.files[0];
    audio.value = "";
    if (f) transcribe(f, ++dict.gen);
  };
}

/** Unsent drafts by what they were written to (a thread id, or "new:" and
 * a new session's folder): switching threads keeps each one's text, files
 * and pending branch, as Claude Code does. `draftAt` is the composer's. */
const drafts = new Map();
let draftAt = null;

/** Keeps the composer as the draft of what it was writing to and brings
 * back `key`'s; called before S.focus or S.newRoot change. */
export function switchDraft(key) {
  if (key === draftAt) return;
  if (draftAt != null) {
    if (input.value.trim() || S.attachments.length || S.branch)
      drafts.set(draftAt, { text: input.value, attachments: S.attachments, branch: S.branch });
    else drafts.delete(draftAt);
  }
  draftAt = key;
  const d = drafts.get(key);
  drafts.delete(key);
  input.value = d?.text ?? "";
  S.attachments = d?.attachments ?? [];
  S.branch = d?.branch ?? null;
}

/** Keeps the current draft (text and files) under a new key: picking
 * another folder for a new session doesn't drop what is written. */
export function moveDraft(key) {
  draftAt = key;
  drafts.delete(key);
}

export function focus() {
  input.focus({ preventScroll: true });
}

/** The thread whose model, effort and ultracode the composer shows: a
 * pending branch's parent (the branch inherits them) or the focused one. */
const optionsThread = () => S.threads.get(S.branch?.parent ?? S.focus);

/** Model, effort, permission mode, ultracode and agent as the composer
 * shows them. */
function options() {
  if (S.newRoot) {
    const o = S.newOpts;
    const backend = o.backend ?? defaultBackendFor(o.topic, S.newRoot);
    const model = o.model ?? setting(modelSetting(backend));
    return {
      backend,
      model,
      effort: o.effort ?? setting("default_effort"),
      // OpenCode's depend on the model: as the daemon's probe listed them.
      efforts: offeredEfforts(backend, [], model),
      permission_mode: o.permission_mode ?? defaultPermissionMode(backend),
      ultracode: o.ultracode && backend === "claude",
    };
  }
  const sw = switchTarget();
  if (sw) {
    const model = sw.model ?? setting(modelSetting(sw.backend));
    return {
      backend: sw.backend,
      model,
      effort: sw.effort ?? setting("default_effort"),
      efforts: offeredEfforts(sw.backend, [], model),
      permission_mode: sw.permission_mode ?? defaultPermissionMode(sw.backend),
      ultracode: !!sw.ultracode && sw.backend === "claude",
    };
  }
  const t = optionsThread();
  return {
    backend: t?.backend ?? "claude",
    model: t?.model,
    effort: t?.effort,
    efforts: offeredEfforts(t?.backend ?? "claude", t?.efforts, t?.model),
    permission_mode: t?.permission_mode,
    ultracode: !!t?.ultracode,
  };
}

/** The agents `t`'s next message (or pending branch) may go to, its own
 * first: those offered here, and for a work session only those cleared
 * for work. None before it has a session, or while a turn runs unless
 * branching (a branch waits for the turn to end). */
function switchChoices(t) {
  const branching = !!S.branch && S.branch.parent === t?.id;
  if (!t || !hasFeature("continue_on") || !t.session_id || (!branching && isBusy(t))) return [];
  const all = offeredBackends();
  const v = [...all.filter((b) => b === t.backend), ...all.filter((b) => b !== t.backend && (!t.work || hasFeature(`cleared:${b}`)))];
  return v.length > 1 ? v : [];
}

/** The pending switch ({thread, backend, model, effort, permission_mode,
 * ultracode}) for the composer's thread, if one is picked and allowed. */
function switchTarget() {
  const w = S.switchTo;
  const t = optionsThread();
  return !S.newRoot && w && t && w.thread === t.id && switchChoices(t).includes(w.backend) ? w : null;
}

/** The reply a checkpoint branch starts after, on one line. */
const replyText = (b) => oneLine(S.transcripts.get(b.parent)?.messages.find((m) => m.uuid === b.at)?.markdown, 200);

export function render() {
  const t = S.threads.get(S.focus);
  const shown = !S.opening && !!(S.newRoot || t);
  $("composer").hidden = !shown;
  if (!shown) return;
  // What the message will start, with Cancel.
  const b = S.branch;
  $("cbanner").replaceChildren(
    ...(b
      ? [
          h(
            "div.banner",
            null,
            icon("branch"),
            h("span", {
              text: b.at
                ? `New branch after “${words(replyText(b), 10)}” — this thread stays as it is`
                : b.checkpoint
                  ? "New branch from the end of this conversation — this thread stays as it is"
                  : `Branch from “${words(b.quote, 12)}”`,
            }),
            h("button.btn.ghost", { type: "button", onclick: cancelBranch }, "Cancel"),
          ),
        ]
      : []),
  );
  renderPlan($("cplan"), !S.newRoot && t, render);
  renderTasks($("ctasks"), !S.newRoot && t, render);
  renderQueue(t);
  renderChips();
  renderFiles();
  input.placeholder = b
    ? "Ask about this…"
    : S.newRoot
      ? `What should ${backendShortLabel(options().backend)} work on?`
      : isBusy(t)
        ? "Queue a reply… (sent when the current turn ends)"
        : "Reply…";
  const o = options();
  // Only a level on offer: an OpenCode model without it runs on its default.
  const eff = o.efforts.find(([v]) => v === o.effort)?.[1] ?? null;
  const perm = permissionLabel(o.backend, o.permission_mode);
  const sw = switchTarget();
  $("modelpill-label").textContent = modelLabel(o.model) + (eff ? ` · ${eff}` : "") + (perm ? ` · ${perm}` : "");
  $("modelpill").hidden = false;
  $("modelpill").classList.toggle("on", !!sw);
  // How full the thread's context window is (not for a new session or switch).
  renderContext($("ctxmeter"), !S.newRoot && !sw && optionsThread());
  $("ultra").setAttribute("aria-checked", String(o.ultracode));
  // Ultracode is a Claude Code mode.
  $("ultra").hidden = o.backend !== "claude";
  // A new session, thread or pending branch picks its agent.
  $("backendpill").hidden = !(S.newRoot ? offeredBackends().length > 1 : switchChoices(optionsThread()).length);
  $("backendpill").classList.toggle("on", !!sw);
  $("backendpill-label").textContent = backendShortLabel(o.backend);
  $("backendpill").title = sw
    ? b
      ? `This branch runs on ${backendLabel(sw.backend)} with the conversation up to here; tap to pick another agent`
      : `Your next message goes to ${backendLabel(sw.backend)} with this whole conversation; tap to pick another agent`
    : b
      ? `This branch runs on ${backendLabel(o.backend)}; tap to pick another agent`
      : `Runs on ${backendLabel(o.backend)}; tap to pick another agent`;
  const tr = S.transcripts.get(S.focus);
  $("cpbtn").hidden = !!(b || S.newRoot || !tr?.messages.length);
  $("stop").hidden = !!S.newRoot || !isBusy(t);
  sendState();
  $("attach").hidden = !hasFeature("upload");
  $("mic").hidden = !hasFeature("dictation");
  renderDictation();
  grow(input);
}

/** Send is on with something to send and no upload in flight. */
function sendState() {
  const uploading = S.attachments.some((a) => a.state === "up");
  const ready = S.attachments.some((a) => a.path);
  $("send").disabled = uploading || !(input.value.trim() || ready);
}

/** Auto-growing textarea, up to 40% of the screen. */
export function grow(ta) {
  ta.style.height = "auto";
  ta.style.height = `${Math.min(ta.scrollHeight + 2, innerHeight * 0.4)}px`;
}

function cancelBranch() {
  S.branch = null;
  S.switchTo = null;
  render();
}

/** Replies sent during the turn, waiting for it to end: each goes out as a
 * turn of its own, in order. Edit takes one back into the composer; × drops
 * it, both only once the daemon confirms it hasn't gone out yet. Send now
 * adds it to the running turn where the agent takes that, else ("Stop and
 * send") stops the turn so that one goes out next. */
function renderQueue(t) {
  const list = (!S.newRoot && t?.queued) || [];
  // Held by marked branches' conclusions, not by a turn.
  const waits =
    t && !isBusy(t)
      ? markedKids(t.id)
          .filter(conclusionPending)
          .map((k) => label(k, 5))
          .join(", ")
      : "";
  const now = waits ? { label: "Send now", icon: "send" } : sendNowButton(t);
  $("cqueue").replaceChildren(
    ...list.map((q) =>
      h(
        "div.qchip",
        null,
        h("small", { text: waits ? `Waits for the conclusion of ${waits}` : "Queued" }),
        h("span", { text: words(q.text, 40) || filesNote(q.attachments), title: q.text }),
        q.text && q.attachments?.length && h("small", { text: filesNote(q.attachments) }),
        h("button.ib.sm", { type: "button", "aria-label": "Edit", onclick: () => takeBack(t.id, q, true) }, icon("pencil")),
        h("button.ib.sm", { type: "button", "aria-label": now.label, title: now.label, onclick: () => sendNow(t.id, q) }, icon(now.icon)),
        h("button.ib.sm", { type: "button", "aria-label": "Don't send", onclick: () => takeBack(t.id, q, false) }, icon("close")),
      ),
    ),
  );
}

function takeBack(thread, q, edit) {
  request({ type: "remove_queued", thread, id: q.id }).then(
    () => {
      if (edit && S.focus === thread) restore([q.text], q.attachments);
    },
    (err) => toast(err.code === "not_found" ? "Already sent." : err.message),
  );
}

function sendNow(thread, q) {
  request({ type: "send_queued_now", thread, id: q.id }).catch((err) =>
    toast(err.code === "not_found" ? "Already sent." : err.message),
  );
}

/** Stop: the daemon drops the replies queued behind the turn, so they come
 * back into the composer, as in Claude Code, to be sent again or not. */
function stop() {
  const queued = S.threads.get(S.focus)?.queued || [];
  send({ type: "interrupt", thread: S.focus });
  restore(
    queued.map((q) => q.text),
    queued.flatMap((q) => q.attachments || []),
  );
}

/** Puts replies that weren't sent back in the composer, before what is
 * being written there (they were written first), with their files (paths
 * on the daemon's machine, so they needn't be uploaded again). */
function restore(texts, paths = []) {
  texts = texts.filter(Boolean);
  if (!texts.length && !paths.length) return;
  const draft = input.value.trim();
  input.value = [...texts, ...(draft ? [draft] : [])].join("\n\n");
  const have = new Set(S.attachments.map((a) => a.path));
  for (const path of paths) {
    const url = previews.get(path) || null;
    if (!have.has(path)) S.attachments.push({ name: path.split("/").pop(), state: "done", progress: 1, path, error: "", url });
  }
  render();
}

/** Local previews of uploaded images, by their path on the daemon's
 * machine: a reply taken back from the queue shows them again. */
const previews = new Map();

/** "1 file", "3 files". */
const filesNote = (paths) => (paths?.length ? `${paths.length} ${paths.length === 1 ? "file" : "files"}` : "");

/** Marked branches (docs/CONCLUSIONS.md): what this thread will be told of
 * each with the next message; and in a concluded branch, whether the next
 * message refines its conclusion. A new session has none. */
function renderChips() {
  const parent = !S.newRoot && S.focus;
  const card = (color, ...kids) => {
    const n = h("div.bchip", null, ...kids);
    n.style.setProperty("--hc", color ? `var(--c-${color})` : "var(--sep)");
    return n;
  };
  const chips = (parent ? markedKids(parent) : []).map((b) => {
    const st = b.concluding?.state;
    const [status, redo] =
      st === "writing"
        ? ["writing its conclusion…", false]
        : st === "waiting"
          ? ["concludes after its turn", false]
          : st === "failed"
            ? ["conclusion failed", true]
            : b.conclusion?.stale
              ? ["went on after its conclusion", true]
              : b.conclusion
                ? ["conclusion ready", false]
                : ["no conclusion", true];
    return card(
      b.color,
      h("span", { text: label(b, 6) }),
      h(st === "writing" ? "small.coming" : st === "failed" ? "small.bad" : "small", { text: status }),
      redo &&
        h(
          "button.btn.ghost",
          { type: "button", onclick: () => request({ type: "conclude", thread: b.id }).catch((e) => toast(e.message)) },
          st === "failed" ? "Retry" : "Conclude",
        ),
      h(
        "button.ib.sm",
        { type: "button", "aria-label": "Unmark", onclick: () => send({ type: "set_marked", thread: b.id, on: false }) },
        icon("close"),
      ),
    );
  });
  const t = parent && S.threads.get(parent);
  if (t && refining(t))
    chips.push(
      card(
        t.color,
        h("span.muted", { text: "Refines the conclusion: its reply replaces it" }),
        h(
          "button.ib.sm",
          {
            type: "button",
            "aria-label": "Send an ordinary message instead",
            onclick: () => {
              S.noRefine.set(t.id, t.conclusion.message_uuid);
              render();
            },
          },
          icon("close"),
        ),
      ),
    );
  $("cchips").replaceChildren(...chips);
}

/** Comment: the selected text goes in as a quote, after the draft, with
 * the caret below it for the remark (and the keyboard up, with `type`);
 * nothing is sent. */
export function insertQuote(text, type = true) {
  input.value = withQuote(input.value, text);
  render();
  if (type) focus();
  input.setSelectionRange(input.value.length, input.value.length);
}

function renderFiles() {
  $("cfiles").replaceChildren(
    ...S.attachments.map((a) => {
      const state =
        a.state === "err" ? a.error : a.state === "up" ? (a.progress < 1 ? `${Math.round(a.progress * 100)}%` : "…") : "";
      return h(
        `div.file.${a.state}`,
        { title: a.path || a.name },
        a.url && a.state !== "err" ? h("img.fthumb", { src: a.url, alt: "" }) : icon(a.state === "err" ? "warning" : "file"),
        h("span", { text: a.name }),
        state && h("small", { text: state }),
        a.state === "err" &&
          a.file &&
          h("button.ib.sm", { type: "button", "aria-label": `Retry ${a.name}`, onclick: () => retryUpload(a) }, icon("refresh")),
        h("button.ib.sm", { type: "button", "aria-label": `Remove ${a.name}`, onclick: () => removeFile(a) }, icon("close")),
      );
    }),
  );
}

function removeFile(a) {
  a.removed = true;
  a.file = null;
  S.attachments = S.attachments.filter((x) => x !== a);
  render();
}

function retryUpload(a) {
  if (!a.file || a.removed) return;
  Object.assign(a, { state: "up", progress: 0, error: "" });
  uploads = uploads.then(() => upload(a, a.file));
  render();
}

/** A pasted image under a name of its own ("pasted-1.png"). */
function renamed(f, i) {
  const ext = (f.type.split("/")[1] || "png").replace("jpeg", "jpg");
  return new File([f], `pasted-${Date.now() % 100000}${i ? `-${i}` : ""}.${ext}`, { type: f.type });
}

/** Image types the daemon sends to the model as images (others go as
 * files): those get a thumbnail. */
const IMAGE_TYPE = /^image\/(png|jpeg|gif|webp|bmp|tiff)$/;

function addFiles(list) {
  for (const f of list) {
    const url = IMAGE_TYPE.test(f.type) ? URL.createObjectURL(f) : null;
    const a = { name: f.name, state: "up", progress: 0, path: null, error: "", url, file: f };
    if (f.size > MAX_UPLOAD_BYTES) Object.assign(a, { state: "err", error: "over 32 MB", file: null });
    else uploads = uploads.then(() => upload(a, f));
    S.attachments.push(a);
  }
  render();
}

/** Sends one file as Upload; progress is what has left the socket. Waits
 * for a dropped socket (e.g. Android backgrounding the tab while in the
 * file picker) and retries on connection loss. */
async function upload(a, f) {
  if (a.removed) return;
  let tick = 0;
  try {
    const data = await base64(f);
    let r;
    for (let tries = 3; !r; ) {
      if (a.removed) return;
      if (!(await whenOpen(RECONNECT_WAIT_MS))) throw { message: "Not connected to burrowd." };
      if (a.removed) return;
      a.progress = 0;
      renderFiles();
      const answer = request({ type: "upload", name: f.name, data });
      const total = buffered();
      clearInterval(tick);
      tick = setInterval(() => {
        a.progress = total ? 1 - buffered() / total : 1;
        renderFiles();
      }, 200);
      r = await answer.catch((e) => {
        clearInterval(tick);
        if (!e?.lost || !--tries) throw e;
      });
    }
    if (a.removed) return;
    a.path = r.path;
    a.state = "done";
    a.file = null;
    if (a.url) previews.set(a.path, a.url);
  } catch (e) {
    if (!a.removed) Object.assign(a, { state: "err", error: e.message || "failed" });
  } finally {
    clearInterval(tick);
  }
  render();
}

/** The Fork request for a passage (selection::fork_request); prefix and
 * suffix are ~32 characters of context. */
function forkMsg(b, text) {
  const md = S.transcripts.get(b.parent)?.messages.find((m) => m.uuid === b.uuid)?.markdown || "";
  const bytes = utf8.encode(md);
  // 160 bytes hold at least 40 characters, so the 32 kept are whole.
  const prefix = Array.from(decode(bytes.subarray(Math.max(0, b.start - 160), b.start))).slice(-32).join("");
  const suffix = Array.from(decode(bytes.subarray(b.end, b.end + 160))).slice(0, 32).join("");
  return { type: "fork", parent: b.parent, message_uuid: b.uuid, start: b.start, end: b.end, quote: b.quote, prefix, suffix, text };
}

/** Send: a new session, a branch's first message, or a reply. Uploaded
 * files go as attachments: the daemon sends images to the model as images
 * and lists the other files after the text. */
export function submit() {
  const text = input.value.trim();
  if (S.attachments.some((a) => a.state === "up")) return toast("Waiting for the uploads to finish…");
  const sent = S.attachments.filter((a) => a.path);
  const paths = sent.map((a) => a.path);
  const urls = sent.filter((a) => a.url).map((a) => a.url);
  if (!text && !paths.length) return;
  if (!isOpen()) return toast("Not connected — your message is kept.");
  const sw = switchTarget();
  let msg;
  let kind = null;
  if (S.newRoot) {
    const o = S.newOpts;
    const backend = options().backend;
    msg = {
      type: "new_session",
      cwd: S.newRoot,
      text,
      model: o.model ?? undefined,
      effort: o.effort ?? undefined,
      permission_mode: o.permission_mode ?? undefined,
      ultracode: o.ultracode && backend === "claude",
      topic: o.topic ?? undefined,
      backend,
    };
    kind = "root";
  } else if (S.branch) {
    msg = S.branch.checkpoint ? { type: "checkpoint", parent: S.branch.parent, at: S.branch.at, text } : forkMsg(S.branch, text);
    if (sw) {
      msg.backend = sw.backend;
      if (sw.model != null) msg.model = sw.model;
      if (sw.effort != null) msg.effort = sw.effort;
      if (sw.permission_mode != null) msg.permission_mode = sw.permission_mode;
      if (sw.ultracode && sw.backend === "claude") msg.ultracode = true;
      S.switchTo = null;
    }
    kind = "fork";
  } else if (sw) {
    // Opens in the old thread's place once the daemon names it.
    msg = {
      type: "continue_on",
      thread: sw.thread,
      backend: sw.backend,
      text,
      model: sw.model ?? undefined,
      effort: sw.effort ?? undefined,
      permission_mode: sw.permission_mode ?? undefined,
      ultracode: (sw.ultracode && sw.backend === "claude") || undefined,
    };
    S.switchTo = null;
    kind = "root";
  } else {
    msg = { type: "send_message", thread: S.focus, text };
    if (refining(S.threads.get(S.focus))) msg.refine = true;
  }
  if (paths.length) msg.attachments = paths;
  // Put back if the daemon doesn't take it, so a retry sends the same.
  const kept = { text: input.value, attachments: S.attachments, branch: S.branch, switchTo: sw };
  // Shown at the end until its record arrives; one sent mid-turn shows
  // in the queue above the composer instead, once the daemon lists it.
  const tr = !kind && S.transcripts.get(S.focus);
  const queued = tr && isBusy(S.threads.get(S.focus));
  if (tr) {
    if (!queued) Object.assign(tr, { sent: text, sentFiles: urls });
    A.toLatest();
  }
  // A new session, or a branch that opens on its own, shows at once.
  let opening = null;
  if (kind === "root" && S.newRoot) {
    const [cwd, opts] = [S.newRoot, { ...S.newOpts }];
    opening = { title: newSessionTitle(cwd, opts.topic), restore: () => (A.newRoot(cwd, "none", opts.topic), (S.newOpts = opts)) };
  } else if (kind === "fork" && A.opensBranch()) {
    const parent = S.branch.parent;
    opening = { title: "New branch", quote: S.branch.checkpoint ? null : S.branch.quote, restore: () => A.open(parent, { mode: "none" }) };
  }
  input.value = "";
  S.attachments = [];
  S.branch = null;
  if (opening) opening = A.opening({ ...opening, prompt: text, files: urls });
  A.afterSend(kind, request(msg), () => {
    if (tr) tr.sent = null;
    if (!input.value) {
      input.value = kept.text;
      if (!S.attachments.length) S.attachments = kept.attachments;
      if (!S.branch && S.focus === kept.branch?.parent) S.branch = kept.branch;
      if (!S.switchTo && kept.switchTo) S.switchTo = kept.switchTo;
    }
    A.invalidate("live", "composer");
  }, opening);
  A.invalidate("live", "composer");
}

/** Puts text at the caret, spaced from its neighbours (`sep` before it
 * when there is text already, e.g. a blank line for a summary). */
function insertText(text, sep = " ") {
  text = text.trim();
  if (!text) return;
  const s = input.selectionStart ?? input.value.length;
  const e = input.selectionEnd ?? s;
  const before = input.value.slice(0, s);
  const after = input.value.slice(e);
  const pre = before && !/\s$/.test(before) ? sep : "";
  const post = after && !/^\s/.test(after) ? " " : "";
  input.setRangeText(pre + text + post, s, e, "end");
  render();
}

/** New session: runs on `b` from now. Agents' models differ, so a model
 * picked for another is dropped. */
function pickBackend(b) {
  if (!S.newRoot) return;
  if (b !== options().backend) {
    S.newOpts.backend = b;
    S.newOpts.model = null;
    S.newOpts.permission_mode = null; // each agent has its own modes
    S.newOpts.ultracode = false;
  }
  render();
}

/** How much of `b`'s quota is used, red from 90%: the line (`detail`
 * on hover), or every limit with its reset time (`full`); null when the
 * daemon doesn't know. */
function usageNote(b, tag, full = false) {
  const u = usageSummary(b);
  if (!u) return null;
  const hot = u.maxUsed >= 90 ? ".hot" : "";
  return h(`${tag}.usage${hot}`, { text: full ? u.detail : u.line, title: full ? null : u.detail });
}

/** The agents the daemon offers for the new session, thread or branch,
 * the current one marked: a list rather than a pill that cycles, as there
 * can be five. */
function agentSheet(body) {
  const t = !S.newRoot && optionsThread();
  const cur = options().backend;
  const pick = (b) => {
    if (t) {
      if (b === t.backend) S.switchTo = null;
      else if (S.switchTo?.thread !== t.id || S.switchTo?.backend !== b)
        S.switchTo = { thread: t.id, backend: b, model: null, effort: null, permission_mode: null, ultracode: false };
    } else pickBackend(b);
    render();
  };
  body.replaceChildren(
    ...(t ? switchChoices(t) : offeredBackends()).map((b) =>
      h(
        "button.row.mi",
        { type: "button", "aria-pressed": String(b === cur), onclick: () => (pick(b), history.back()) },
        icon(b === cur ? "check" : "agents"),
        h("span.ag", null, h("span", { text: backendLabel(b) }), usageNote(b, "span")),
      ),
    ),
    h("p.note", {
      text: S.branch
        ? "Another agent gets the conversation up to here and runs this branch, leaving the original thread as it is."
        : t
          ? "Another agent gets this whole conversation with your next message, and takes over this thread."
          : "Pick which agent runs this new session.",
    }),
  );
}

function toggleUltracode() {
  if (S.newRoot) S.newOpts.ultracode = !S.newOpts.ultracode;
  else if (switchTarget()) S.switchTo.ultracode = !S.switchTo.ultracode;
  else {
    const t = optionsThread();
    if (!t) return;
    t.ultracode = !t.ultracode; // the daemon's ThreadUpdated confirms it
    send({ type: "set_ultracode", thread: t.id, on: t.ultracode });
  }
  render();
}

// -- model sheet

export const choice = (label, on, onclick, aria) =>
  h("button.choice", { type: "button", "aria-pressed": String(!!on), "aria-label": aria, onclick }, label);

/** Claude Code's default, then per family "Latest" (its alias) and the
 * exact versions (view::MODELS); for Copilot or Codex, the agent's default
 * and its models (by maker, for Copilot). `pick(id | null)`. */
export function modelRows(cur, pick, backend = "claude", searchId = backend) {
  cur = cur || "";
  if (backend === "opencode") return [listedModels(cur, pick, backend, searchId)];
  if (backend !== "claude") {
    const dflt = () => choice(`${backendShortLabel(backend)}'s default`, !cur, () => pick(null));
    let placed = false;
    const rows = modelGroups(backend).map(([cap, items]) => {
      const chs = items.map(([id, short, label]) => choice(short, cur === id, () => pick(id), label));
      if (!cap) {
        // No empty caption column: as Claude Code's default below.
        chs.unshift(dflt());
        placed = true;
        return h("div.chs", null, chs);
      }
      return h("div.chrow", null, h("span.cap", { text: cap }), h("div.chs", null, chs));
    });
    // No uncaptioned row (Codex's): the default gets one of its own.
    if (!placed) rows.unshift(h("div.chs", null, dflt()));
    return rows;
  }
  const rows = [h("div.chs", null, choice("Claude Code's default", !cur, () => pick(null)))];
  for (const [fam, alias, list] of claudeFamilies()) {
    const versions = list.map(([id, ver]) => choice(ver, cur === id, () => pick(id), `${fam} ${ver}`));
    rows.push(
      h(
        "div.chrow",
        null,
        h("span.cap", { text: fam }),
        h("div.chs", null, choice("Latest", cur.toLowerCase() === alias, () => pick(alias), `${fam} (latest)`), versions),
      ),
    );
  }
  return rows;
}

/** The search and the open provider of each listed-models picker; kept
 * across the sheet's rebuilds (a pick rebuilds it), reset when one opens. */
const modelSearches = new Map();
const modelSearchFor = (id) => {
  if (!modelSearches.has(id)) modelSearches.set(id, { query: "", open: null });
  return modelSearches.get(id);
};
export function resetModelSearch() {
  modelSearches.clear();
}

/** The picker for an agent listing hundreds of models (OpenCode): its
 * default, the current model, then a search box over them all, and one
 * row per provider that opens to its models, one at a time, so only the
 * open provider's models are drawn. `pick(id | null)`. */
function listedModels(cur, pick, backend, searchId = backend) {
  const modelSearch = modelSearchFor(searchId);
  const models = agentModels(backend);
  const name = backendShortLabel(backend);
  const results = h("div.lm");
  const known = models.find((m) => m.id === cur);
  const chosen = (id, label, aria) => choice(label, cur === id, () => pick(id), aria);
  const draw = () => {
    const q = modelSearch.query.trim();
    if (q) {
      const { groups, more } = searchModels(models, q);
      results.replaceChildren(
        ...groups.map(([prov, items]) =>
          h("div.lmg", null, h("span.cap", { text: prov }), h("div.chs", null, items.map(([id, n, full]) => chosen(id, n, full)))),
        ),
        !groups.length && h("p.note", { text: `No ${name} model matches “${q}”.` }),
        more > 0 && h("p.note", { text: `${more} more — refine your search.` }),
      );
      return;
    }
    results.replaceChildren(
      ...agentModelGroups(models).map(([prov, items]) => {
        const open = modelSearch.open === prov;
        const has = items.some(([id]) => id === cur);
        return h(
          "div.lmg",
          null,
          h(
            "button.row.mi.lmp",
            {
              type: "button",
              "aria-expanded": String(open),
              onclick: () => {
                modelSearch.open = open ? null : prov;
                draw();
              },
            },
            icon(open ? "down" : "right"),
            h("span", { text: prov }),
            has && h("span.lmc", { text: "current" }),
            h("span.lmn", { text: String(items.length) }),
          ),
          open && h("div.chs", null, items.map(([id, n, full]) => chosen(id, n, full))),
        );
      }),
    );
  };
  draw();
  return h(
    "div.lms",
    null,
    h(
      "div.chs",
      null,
      choice(`${name}'s default`, !cur, () => pick(null)),
      cur && chosen(cur, known ? fullModelName(known) : cur),
    ),
    models.length
      ? [
          h(
            "label.search",
            null,
            icon("search"),
            h("input", {
              type: "search",
              value: modelSearch.query,
              placeholder: `Search ${models.length} models`,
              "aria-label": `Search ${name}'s models`,
              autocomplete: "off",
              oninput: (e) => {
                modelSearch.query = e.target.value;
                draw();
              },
            }),
          ),
          results,
        ]
      : h("p.note", { text: `${name}'s models load once the daemon has asked it; pick its default meanwhile.` }),
  );
}

/** The agent's permission modes under a heading, and for Copilot its
 * agent modes before them; `pick(value)` gets a whole thread value
 * ("inherit": the agent's own; for Copilot one keeping the other half). */
export function permissionRows(cur, pick, backend = "claude") {
  cur ||= "inherit";
  const copilot = backend === "copilot";
  const [agent, perms] = copilot ? splitCopilotMode(cur) : ["agent", cur];
  const modes = PERMISSION_MODES[backend] ?? PERMISSION_MODES.claude;
  return [
    ...(copilot
      ? [
          h("h3", { text: "Agent mode" }),
          h("div.chs", null, COPILOT_AGENT_MODES.map(([m, l]) => choice(l, agent === m, () => pick(copilotMode(m, perms))))),
        ]
      : []),
    h("h3", { text: "Permissions" }),
    h("div.chs", null, modes.map(([p, l]) => choice(l, perms === p, () => pick(copilot ? copilotMode(agent, p) : p)))),
  ];
}

/** "Default" and the effort `levels` ([value, label]: offeredEfforts). */
export function effortRow(cur, pick, levels = EFFORTS) {
  return h(
    "div.chs",
    null,
    choice("Default", !cur, () => pick(null)),
    levels.map(([v, l]) => choice(l, cur === v, () => pick(v))),
  );
}

/** The model and effort sheet: applies to the composer's thread from its
 * next turn (branches inherit it), or to the new session. */
function modelSheet(body) {
  // A listed agent's models arriving while it is open redraw it.
  const update = memo(() => JSON.stringify([options(), S.newRoot, !!switchTarget(), !!S.branch, agentModels(options().backend).length, S.usage[options().backend]]), () => {
    const o = options();
    const sw = switchTarget();
    const set = (key, type) => (v) => {
      if (S.newRoot) S.newOpts[key] = v ?? "";
      else if (sw) sw[key] = v ?? "";
      else {
        const t = optionsThread();
        if (!t) return;
        t[key] = v; // the daemon's ThreadUpdated confirms it
        send({ type, thread: t.id, [key]: v });
      }
      update();
      render();
    };
    const setMode = (v) => {
      if (S.newRoot) S.newOpts.permission_mode = v;
      else if (sw) sw.permission_mode = v;
      else {
        const t = optionsThread();
        if (!t) return;
        t.permission_mode = v === "inherit" ? null : v; // ThreadUpdated confirms it
        send({ type: "set_permission_mode", thread: t.id, mode: v });
      }
      update();
      render();
    };
    body.replaceChildren(
      ...[usageNote(o.backend, "p", true)].filter(Boolean),
      ...modelRows(o.model, set("model", "set_model"), o.backend),
      ...(o.efforts.length ? [h("h3", { text: "Effort" }), effortRow(o.effort, set("effort", "set_effort"), o.efforts)] : []),
      ...permissionRows(o.permission_mode, setMode, o.backend),
      h("p.note", {
        text: S.newRoot
          ? "For this new session. Permissions decide what the agent may do without asking you."
          : sw
            ? S.branch
              ? "For this branch on the new agent; the parent thread stays as it is. Permissions decide what the agent may do without asking you."
              : "For the new session on this agent. Permissions decide what the agent may do without asking you."
            : "Takes effect from the next turn; branches started here inherit it. Higher effort thinks longer and uses more of your usage. Permissions decide what the agent may do without asking you.",
      }),
    );
  });
  update();
  return update;
}

// -- dictation

/** In-page recording needs a secure context (HTTPS or localhost); without
 * one, the phone's own recorder makes a file instead. */
const canRecord = () => isSecureContext && !!navigator.mediaDevices?.getUserMedia && "MediaRecorder" in window;

function mic() {
  if (dict.state === "rec") return dict.rec.stop();
  if (dict.state !== "idle") return;
  if (canRecord()) return record();
  if (!store.get("burrow.mic-note")) {
    store.set("burrow.mic-note", "1");
    toast("Recording in the page needs HTTPS (tailscale serve); using your phone's recorder.");
  }
  audio.click();
}

/** Starts dictating unless a dictation is already going. */
export function dictate() {
  if (dict.state === "idle") mic();
}

/** The mic of another text box: dictates into `sink(text)` instead of the
 * composer, telling `onState(state, label)` how it goes; a second tap
 * stops and transcribes. */
export function dictateInto(sink, onState) {
  if (dict.state === "rec" && dict.sink === sink) return dict.rec.stop();
  if (dict.state !== "idle") return;
  dict.sink = sink;
  dict.onState = onState;
  mic();
}

/** One recording at a time: taps while the browser asks for the
 * microphone do nothing, and a recording cancelled meanwhile never starts. */
async function record() {
  const gen = ++dict.gen;
  dict.state = "starting";
  renderDictation();
  let stream;
  try {
    stream = await navigator.mediaDevices.getUserMedia({ audio: true });
  } catch (e) {
    if (gen === dict.gen) idle();
    return toast(`No microphone: ${e.message}`);
  }
  const release = () => {
    for (const tr of stream.getTracks()) tr.stop();
  };
  if (gen !== dict.gen) return release();
  let rec;
  try {
    const opus = "audio/webm;codecs=opus";
    // 32 kbit/s: plenty for speech, and an hour (~14 MB) fits under
    // MAX_AUDIO_BYTES; browsers default to several times that.
    const opts = { audioBitsPerSecond: 32000 };
    rec = new MediaRecorder(stream, MediaRecorder.isTypeSupported(opus) ? { ...opts, mimeType: opus } : opts);
    rec.start(1000);
  } catch (e) {
    release();
    idle();
    return toast(`Can't record: ${e.message}`);
  }
  const chunks = [];
  let bytes = 0;
  rec.ondataavailable = (e) => {
    if (!e.data.size) return;
    chunks.push(e.data);
    bytes += e.data.size;
  };
  // Stops (and sends) at an hour, which also catches a forgotten microphone,
  // or just short of the size the daemon takes.
  const t0 = Date.now();
  const tick = setInterval(() => {
    if (rec.state === "recording" && (Date.now() - t0 >= 3600000 || bytes >= MAX_AUDIO_BYTES - 512 * 1024)) rec.stop();
    renderDictation();
  }, 250);
  rec.onstop = () => {
    release();
    clearInterval(tick);
    if (gen === dict.gen) transcribe(new Blob(chunks, { type: rec.mimeType }), gen);
  };
  Object.assign(dict, { state: "rec", rec, t0 });
  renderDictation();
}

/** How long a finished recording waits for a dropped connection to come
 * back (the phone was in the background) before it is given up. */
const RECONNECT_WAIT_MS = 30000;

async function transcribe(blob, gen) {
  if (blob.size > MAX_AUDIO_BYTES) {
    idle();
    return toast("That recording is too long to transcribe.");
  }
  dict.state = "busy";
  renderDictation();
  try {
    const msg = { type: "transcribe", audio: await base64(blob), mime: blob.type || undefined };
    // A socket that drops on the way gets one more go once it is back.
    let r;
    for (let tries = 2; !r; ) {
      renderDictation();
      if (!(await whenOpen(RECONNECT_WAIT_MS))) throw { message: "Not connected to burrowd; the recording was not sent." };
      if (gen !== dict.gen) return;
      renderDictation();
      r = await request(msg).catch((e) => {
        if (!e.lost || !--tries) throw e;
      });
    }
    if (gen === dict.gen) (dict.sink || insertText)(r.text);
  } catch (e) {
    if (gen === dict.gen) toast(e.message || "Transcription failed.");
  }
  if (gen === dict.gen) idle();
}

function idle() {
  dict.state = "idle";
  dict.rec = null;
  renderDictation();
  dict.sink = dict.onState = null;
}

function cancelDictation() {
  dict.gen++;
  if (dict.state === "rec") dict.rec.stop();
  idle();
}

function renderDictation() {
  const on = dict.state !== "idle";
  // Dictating into another box (the navigator): that box shows it.
  $("dict").hidden = !on || !!dict.sink;
  $("mic").classList.toggle("rec", dict.state === "rec" && !dict.sink);
  $("mic").setAttribute("aria-label", dict.state === "rec" ? "Stop and transcribe" : "Dictate");
  const s = Math.floor((Date.now() - dict.t0) / 1000);
  const label =
    dict.state === "rec"
      ? `Recording ${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`
      : dict.state === "starting"
        ? "Starting the microphone…"
        : isOpen()
          ? "Transcribing…"
          : "Waiting for burrowd…";
  dict.onState?.(dict.state, label);
  if (on) $("dict-label").textContent = label;
}
