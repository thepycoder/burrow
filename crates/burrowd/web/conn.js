// The WebSocket to burrowd: the token, HTML on from the first message,
// large messages compressed, reconnecting with backoff, numbered requests
// whose answers (Ack, Error, Uploaded, Transcription) settle a promise, and
// checks that the socket still carries anything (a phone or laptop that
// slept may keep a dead one open).

import { store } from "./util.js";

const KEY = "burrow.token";
/** A handshake still going after this long is given up and retried. */
const CONNECT_MS = 10000;
/** A check unanswered after this long: the socket is dead, open another. */
const CHECK_MS = 5000;
/** How often the socket is checked while the page is visible. */
const HEARTBEAT_MS = 30000;
/** A no-op the daemon acknowledges: no thread has this id, and closing a
 * thread that isn't open is harmless. */
const PING = { type: "close_thread", thread: "-" };
/** Whether this browser inflates raw DEFLATE (Chrome 103, Safari 16.4):
 * only then does it ask for compressed messages. */
const INFLATE = (() => {
  try {
    new DecompressionStream("deflate-raw");
    return true;
  } catch {
    return false;
  }
})();
let token = null;
let ws = null;
let req = 0;
let retry = 0;
let timer = 0;
let checking = false;
let handlers = null;
/** req → {resolve, reject} for `request`. */
const waiting = new Map();
/** Called with true when a socket opens (`whenOpen`). */
let onOpen = [];

/** Takes `?token=` from the address (stored, then removed from the bar),
 * else the stored one. */
function initToken() {
  const url = new URL(location.href);
  const t = url.searchParams.get("token");
  if (t) {
    store.set(KEY, t);
    url.searchParams.delete("token");
    history.replaceState(history.state, "", url.pathname + url.search + url.hash);
  }
  token = t || store.get(KEY);
}

/** `handlers`: {event(msg, settled, first), status(state)}; `settled` says
 * a `request` took the message as its answer, `first` that it is the
 * socket's first message (its Snapshot; a later Snapshot is the daemon
 * catching up a connection that fell behind, and fresh copies of the
 * transcripts it has open follow). State is "connecting", "reconnecting",
 * "open", "token" (none yet) or "refused". */
export function connect(h) {
  handlers = h;
  initToken();
  open();
  // Phones drop sockets in the background, or keep dead ones: come back at
  // once.
  addEventListener("online", now);
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "visible") now();
  });
  setInterval(() => document.visibilityState === "visible" && check(), HEARTBEAT_MS);
}

function now() {
  if (!token) return;
  if (ws) return check();
  retry = 0;
  open();
}

/** Pings the daemon; a socket that doesn't answer in time is replaced. */
function check() {
  if (!isOpen() || checking) return;
  checking = true;
  const sock = ws;
  const dead = setTimeout(() => {
    if (ws !== sock) return;
    retry = 0;
    open();
  }, CHECK_MS);
  const done = () => {
    clearTimeout(dead);
    checking = false;
  };
  request(PING).then(done, done);
}

/** Requests in flight on a socket that is gone fail (`lost`: never
 * answered, perhaps not even received): those numbered `reqs`, or all. */
function failWaiting(reqs = [...waiting.keys()]) {
  for (const r of reqs) {
    const w = waiting.get(r);
    waiting.delete(r);
    w?.reject({ message: "The connection was lost.", lost: true });
  }
}

/** Drops the current socket, if any, without reconnecting. */
function drop() {
  const s = ws;
  ws = null;
  if (s) {
    s.onmessage = null;
    s.close();
    failWaiting();
  }
}

function open() {
  clearTimeout(timer);
  drop();
  if (!token) return handlers.status("token");
  handlers.status(retry ? "reconnecting" : "connecting");
  const proto = location.protocol === "https:" ? "wss" : "ws";
  // html=1: messages carry their HTML from the first one (the Snapshot) on;
  // z=1: large ones come compressed, in binary frames.
  // profile=work: a work window (`/?profile=work`, docs/PROFILES.md).
  const work = new URL(location.href).searchParams.get("profile") === "work";
  const query = `/ws?token=${encodeURIComponent(token)}&html=1${INFLATE ? "&z=1" : ""}${work ? "&profile=work" : ""}`;
  const sock = new WebSocket(`${proto}://${location.host}${query}`);
  sock.binaryType = "arraybuffer";
  ws = sock;
  let opened = false;
  // A handshake that hangs (the network went away) fails, and is retried.
  const stuck = setTimeout(() => sock.close(), CONNECT_MS);
  sock.onopen = () => {
    opened = true;
    retry = 0;
    clearTimeout(stuck);
    // For a daemon that doesn't read html=1. It answers with a second
    // Snapshot, applied like the first; one that did read it just acks.
    sock.send(JSON.stringify({ type: "hello", last_seq: null, html: true }));
    for (const f of onOpen) f(true);
  };
  let first = true;
  const take = inOrder((m) => {
    deliver(sock, m, first);
    first = false;
  });
  sock.onmessage = (e) => take(e.data);
  sock.onclose = () => {
    clearTimeout(stuck);
    if (ws !== sock) return;
    ws = null;
    // Answers that came before the close may still wait behind a
    // compressed message being inflated: they settle their requests first.
    const asked = [...waiting.keys()];
    take.drained().then(() => failWaiting(asked));
    handlers.status("reconnecting");
    if (opened) return schedule();
    // Never opened. Over plain HTTP /ws answers 401 only for a wrong token;
    // anything else (a network blip, the daemon restarting) is retried.
    fetch(query, { cache: "no-store" })
      .then((r) => (r.status === 401 ? handlers.status("refused") : schedule()))
      .catch(schedule);
  };
}

function schedule() {
  const ms = Math.min(15000, 500 * 2 ** retry++) * (0.8 + Math.random() * 0.4);
  timer = setTimeout(open, ms);
}

/** Takes a socket's frames as they arrive (text, or an ArrayBuffer of
 * compressed text) and hands their messages to `handle` in that order,
 * null for one that doesn't decode. A compressed frame starts inflating at
 * once; only its handling waits for the frames before it. */
export function inOrder(handle) {
  let last = Promise.resolve();
  const take = (data) => {
    const msg = typeof data === "string" ? parse(data) : inflate(data).then(parse, () => null);
    // One message failing doesn't hold up the ones after it.
    last = last.then(() => msg).then(handle).catch((err) => reportError(err));
  };
  /** Resolves once every frame taken so far is handled. */
  take.drained = () => last;
  return take;
}

/** A message's JSON, or null when it isn't JSON. */
function parse(text) {
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
}

/** A binary frame's text: JSON compressed with raw DEFLATE (z=1). */
function inflate(buf) {
  return new Response(new Response(buf).body.pipeThrough(new DecompressionStream("deflate-raw"))).text();
}

/** The socket whose Snapshot was handled last. */
let heard = null;

/** Handles a message from `sock`; `first`: its first one. */
function deliver(sock, m, first) {
  // A socket that is closing or was replaced takes its last events with
  // it: the next one starts over with a Snapshot. Its answers still count:
  // the daemon took those requests. So do the thread and settings updates
  // sent before them (a new session an Ack names), until that Snapshot,
  // which holds them too, replaces them.
  if (ws !== sock || sock.readyState !== WebSocket.OPEN) {
    if (m && heard === sock && (m.type === "thread_updated" || m.type === "settings"))
      handlers.event(m, false, false);
    else if (m) settle(m);
    return;
  }
  // Undecodable: whatever it said is lost, so start over.
  if (!m) return sock.close();
  if (first) heard = sock;
  handlers.event(m, settle(m), first);
}

/** Settles the `request` that `m` answers; false when none waits. */
function settle(m) {
  const w = m.req != null && waiting.get(m.req);
  if (!w) return false;
  waiting.delete(m.req);
  if (m.type === "error") w.reject(m);
  else w.resolve(m);
  return true;
}

export const isOpen = () => ws?.readyState === WebSocket.OPEN;

/** Sends a message; returns its req id, or 0 when not connected. */
export function send(msg) {
  if (!isOpen()) return 0;
  ws.send(JSON.stringify({ req: ++req, ...msg }));
  return req;
}

/** Sends a message and resolves with its answer (rejects with the Error
 * event, or with `lost` set when not connected). */
export function request(msg) {
  const r = send(msg);
  if (!r) return Promise.reject({ message: "Not connected to burrowd.", lost: true });
  return new Promise((resolve, reject) => waiting.set(r, { resolve, reject }));
}

/** Resolves true once a socket is open (at once if one is), false after
 * `ms`. */
export function whenOpen(ms) {
  if (isOpen()) return Promise.resolve(true);
  return new Promise((resolve) => {
    const done = (ok) => {
      clearTimeout(t);
      onOpen = onOpen.filter((f) => f !== done);
      resolve(ok);
    };
    const t = setTimeout(() => done(false), ms);
    onOpen.push(done);
  });
}

/** Bytes queued on the socket, for upload progress. */
export const buffered = () => ws?.bufferedAmount || 0;

/** A token pasted on the token screen (or a whole `…?token=` link). */
export function useToken(text) {
  const t = text.trim();
  let v = t;
  try {
    v = new URL(t).searchParams.get("token") || t;
  } catch {}
  token = v;
  store.set(KEY, v);
  retry = 0;
  open();
}

export function forgetToken() {
  store.set(KEY, null);
  token = null;
  drop();
  handlers.status("token");
}
