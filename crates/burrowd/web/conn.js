// The WebSocket to burrowd: the token, Hello{html} first, reconnecting with
// backoff, numbered requests whose answers (Ack, Error, Uploaded,
// Transcription) settle a promise, and checks that the socket still carries
// anything (a phone or laptop that slept may keep a dead one open).

import { store } from "./util.js";

const KEY = "burrow.token";
/** A handshake still going after this long is given up and retried. */
const CONNECT_MS = 10000;
/** A check unanswered after this long: the socket is dead, open another. */
const CHECK_MS = 5000;
/** How often the socket is checked while the page is visible. */
const HEARTBEAT_MS = 30000;
/** A no-op the daemon acknowledges: it doesn't act on CloseThread, and no
 * thread has this id. */
const PING = { type: "close_thread", thread: "-" };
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

/** `handlers`: {event(msg, settled), status(state)}; `settled` says a
 * `request` took the message as its answer. State is "connecting",
 * "reconnecting", "open", "token" (none yet) or "refused". */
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
 * answered, perhaps not even received). */
function failWaiting() {
  for (const w of waiting.values()) w.reject({ message: "The connection was lost.", lost: true });
  waiting.clear();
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
  const query = `/ws?token=${encodeURIComponent(token)}`;
  const sock = new WebSocket(`${proto}://${location.host}${query}`);
  ws = sock;
  let opened = false;
  // A handshake that hangs (the network went away) fails, and is retried.
  const stuck = setTimeout(() => sock.close(), CONNECT_MS);
  sock.onopen = () => {
    opened = true;
    retry = 0;
    clearTimeout(stuck);
    // First, so every message after it carries its HTML.
    sock.send(JSON.stringify({ type: "hello", last_seq: null, html: true }));
    for (const f of onOpen) f(true);
  };
  // burrowd greets each socket with a Snapshot, then answers Hello with
  // another: only that one is used, so a reconnect loads the open
  // transcript once.
  let greeted = false;
  sock.onmessage = (e) => {
    const m = JSON.parse(e.data);
    if (!greeted) {
      greeted = true;
      if (m.type === "snapshot") return;
    }
    handlers.event(m, settle(m));
  };
  sock.onclose = () => {
    clearTimeout(stuck);
    if (ws !== sock) return;
    ws = null;
    failWaiting();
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
