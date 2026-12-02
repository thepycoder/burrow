// The socket's life in conn.js, against a stand-in for the browser's
// WebSocket that the test drives as the daemon would: answers that arrive
// just before the daemon closes the socket, and Snapshots after a socket's
// first message. Run: node --test 'crates/burrowd/web/tests/*.test.mjs'

import assert from "node:assert/strict";
import { test } from "node:test";
import { deflateRawSync } from "node:zlib";

/** Runs `f` in a task of its own, as a browser dispatches socket events. */
const task = (f = () => {}) => new Promise((resolve) => setImmediate(() => resolve(f())));

/** The sockets conn.js opened, oldest first. */
const sockets = [];

class FakeSocket {
  static CONNECTING = 0;
  static OPEN = 1;
  static CLOSING = 2;
  static CLOSED = 3;
  readyState = FakeSocket.CONNECTING;
  /** What the client sent, parsed. */
  sent = [];
  constructor(url) {
    this.url = url;
    sockets.push(this);
  }
  send(text) {
    this.sent.push(JSON.parse(text));
  }
  close() {
    if (this.readyState >= FakeSocket.CLOSING) return;
    this.readyState = FakeSocket.CLOSING;
    task(() => this.closed());
  }
  // The daemon's side.
  opened() {
    this.readyState = FakeSocket.OPEN;
    this.onopen?.();
  }
  frame(msg, { z = false } = {}) {
    const json = JSON.stringify(msg);
    if (!z) return this.onmessage?.({ data: json });
    const b = deflateRawSync(json);
    this.onmessage?.({ data: b.buffer.slice(b.byteOffset, b.byteOffset + b.length) });
  }
  closed() {
    this.readyState = FakeSocket.CLOSED;
    this.onclose?.({});
  }
}

globalThis.WebSocket = FakeSocket;
globalThis.location = new URL("http://burrow.test/?token=t");
globalThis.history = { state: null, replaceState() {} };
globalThis.addEventListener = () => {};
globalThis.document = { visibilityState: "hidden", addEventListener() {} };
const kept = new Map();
Object.defineProperty(globalThis, "localStorage", {
  configurable: true,
  value: { getItem: (k) => kept.get(k) ?? null, setItem: (k, v) => kept.set(k, String(v)), removeItem: (k) => kept.delete(k) },
});
// The 30 s heartbeat mustn't keep the test running.
const setInterval0 = setInterval;
globalThis.setInterval = (f, ms) => setInterval0(f, ms).unref();

const { connect, forgetToken, request } = await import("../conn.js");

/** [type, settled, first] for each message the client handled. */
let events = [];
connect({ event: (m, settled, first) => events.push([m.type, settled, first]), status() {} });

/** The next socket conn.js opens (it waits a moment after a close), open. */
async function nextSocket(n) {
  for (let i = 0; sockets.length < n && i < 200; i++) await new Promise((r) => setTimeout(r, 20));
  const s = sockets[n - 1];
  assert.ok(s, "the client opened no socket");
  s.opened();
  return s;
}

const snapshot = { type: "snapshot", protocol: 2, threads: [], active: [], settings: [], features: [] };
/** Text that compresses about as badly as a real transcript (~1.9 MB). */
const noise = Array.from({ length: 300_000 }, (_, i) => ((i * 2654435761) >>> 0).toString(36)).join(" ");

test("an answer that arrived before the socket closed settles its request", async () => {
  const s = await nextSocket(1);
  await task(() => s.frame({ seq: 1, ...snapshot }));
  const answered = request({ type: "send_message", thread: "t", text: "hi" });
  const { req } = s.sent.at(-1);
  const unanswered = request({ type: "mark_read", thread: "t" });
  // A large compressed message, the answer behind it, then the daemon
  // closes the socket (it is stopping) before the client inflated it.
  await task(() => s.frame({ seq: 2, type: "transcript", thread: "t", messages: [{ markdown: noise }] }, { z: true }));
  await task(() => s.frame({ seq: 3, type: "ack", req, thread: "t" }));
  await task(() => s.closed());
  assert.deepEqual(await answered, { seq: 3, type: "ack", req, thread: "t" });
  await assert.rejects(unanswered, { lost: true });
});

test("the thread update an answer names comes with it, though the socket closed", async () => {
  events = [];
  const s = await nextSocket(2);
  await task(() => s.frame({ seq: 1, ...snapshot }));
  const answered = request({ type: "new_session", cwd: "/w", text: "hi" });
  const { req } = s.sent.at(-1);
  // Behind a compressed message, the new session and the Ack naming it;
  // then the socket closes before the client inflated them.
  await task(() => s.frame({ seq: 2, type: "transcript", thread: "t", messages: [{ markdown: noise }] }, { z: true }));
  await task(() => s.frame({ seq: 3, type: "thread_updated", thread: { id: "n" } }));
  await task(() => s.frame({ seq: 4, type: "ack", req, thread: "n" }));
  await task(() => s.closed());
  assert.equal((await answered).thread, "n");
  // The update came first; the transcript went with the socket.
  assert.deepEqual(events, [
    ["snapshot", false, true],
    ["thread_updated", false, false],
  ]);
});

test("a Snapshot after the socket's first message isn't its first", async () => {
  events = [];
  const s = await nextSocket(3);
  await task(() => s.frame({ seq: 1, ...snapshot }));
  await task(() => s.frame({ seq: 2, type: "ack", req: null, thread: null }));
  // The daemon's resync of a connection that fell behind.
  await task(() => s.frame({ seq: 3, ...snapshot }));
  await task(() => s.frame({ seq: 4, type: "transcript", thread: "t", messages: [] }));
  await task();
  assert.deepEqual(events, [
    ["snapshot", false, true],
    ["ack", false, false],
    ["snapshot", false, false],
    ["transcript", false, false],
  ]);
  forgetToken();
});
