// Image loading and reconnect retries in images.js against a fake WebSocket
// and minimal DOM. Run: node --test 'crates/burrowd/web/tests/*.test.mjs'

import assert from "node:assert/strict";
import { test } from "node:test";

const task = (f = () => {}) => new Promise((resolve) => setImmediate(() => resolve(f())));
const sockets = [];

class FakeSocket {
  static CONNECTING = 0;
  static OPEN = 1;
  static CLOSING = 2;
  static CLOSED = 3;
  readyState = FakeSocket.CONNECTING;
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
  opened() {
    this.readyState = FakeSocket.OPEN;
    this.onopen?.();
  }
  frame(msg) {
    this.onmessage?.({ data: JSON.stringify(msg) });
  }
  closed() {
    this.readyState = FakeSocket.CLOSED;
    this.onclose?.({});
  }
}

class FakeEl {
  constructor(tag) {
    this.tagName = tag.toUpperCase();
    this.dataset = {};
    this.children = [];
    this.attrs = {};
    this.isConnected = true;
    this.textContent = "";
    this._cls = new Set();
    this.classList = {
      add: (c) => this._cls.add(c),
      remove: (c) => this._cls.delete(c),
      contains: (c) => this._cls.has(c),
    };
  }
  set className(v) {
    this._cls = new Set(String(v).split(/\s+/).filter(Boolean));
  }
  setAttribute(k, v) {
    this.attrs[k] = String(v);
  }
  get hidden() {
    return "hidden" in this.attrs;
  }
  set hidden(v) {
    if (v) this.attrs.hidden = "";
    else delete this.attrs.hidden;
  }
  addEventListener() {}
  append(...kids) {
    for (const k of kids) {
      if (k && typeof k === "object") k.parent = this;
      this.children.push(k);
    }
  }
  prepend(...kids) {
    for (const k of kids) if (k && typeof k === "object") k.parent = this;
    this.children.unshift(...kids);
  }
  remove() {
    if (this.parent) {
      this.parent.children = this.parent.children.filter((c) => c !== this);
      this.parent = null;
    }
    this.isConnected = false;
  }
}

globalThis.WebSocket = FakeSocket;
globalThis.window = { innerWidth: 390, devicePixelRatio: 2 };
globalThis.location = new URL("http://burrow.test/?token=t");
globalThis.history = { state: null, replaceState() {} };
globalThis.addEventListener = () => {};
globalThis.document = {
  visibilityState: "visible",
  addEventListener() {},
  createElement: (tag) => new FakeEl(tag),
};
const kept = new Map();
Object.defineProperty(globalThis, "localStorage", {
  configurable: true,
  value: { getItem: (k) => kept.get(k) ?? null, setItem: (k, v) => kept.set(k, String(v)), removeItem: (k) => kept.delete(k) },
});
const setInterval0 = setInterval;
globalThis.setInterval = (f, ms) => setInterval0(f, ms).unref();

const { connect, forgetToken } = await import("../conn.js");
const { linkedImages, referencedImages } = await import("../images.js");

connect({ event() {}, status() {} });

async function nextSocket(n) {
  for (let i = 0; sockets.length < n && i < 200; i++) await new Promise((r) => setTimeout(r, 20));
  const s = sockets[n - 1];
  assert.ok(s, "the client opened no socket");
  s.opened();
  return s;
}

async function waitFor(pred) {
  for (let i = 0; !pred() && i < 200; i++) await new Promise((r) => setTimeout(r, 15));
  assert.ok(pred(), "condition timed out");
}

function makeMd(src, alt = "Meetkegel") {
  const a = new FakeEl("a");
  a.className = "image";
  a.dataset.src = src;
  a.textContent = alt;
  return {
    a,
    md: { querySelectorAll: () => [a] },
  };
}

test("linkedImages retries when the socket drops mid-request and avoids duplicates", async () => {
  const s1 = await nextSocket(1);
  const { a, md } = makeMd("file:///home/victor/Projects/anemometer/solidcraft/Meetkegel.png");
  linkedImages("t1", "u1", md);
  // Calling again (e.g. live_html growth) doesn't bind a second load.
  linkedImages("t1", "u1", md);

  await waitFor(() => s1.sent.some((m) => m.type === "get_linked_image"));
  assert.equal(s1.sent.filter((m) => m.type === "get_linked_image").length, 1);

  // Drop the socket before answering: the retry waits for the next socket.
  await task(() => s1.closed());
  const s2 = await nextSocket(2);
  await waitFor(() => s2.sent.some((m) => m.type === "get_linked_image"));
  const { req } = s2.sent.find((m) => m.type === "get_linked_image");
  await task(() => s2.frame({ seq: 2, type: "linked_image", req, media_type: "image/png", data: "AAAA" }));

  await waitFor(() => a.classList.contains("shown"));
  assert.equal(a.classList.contains("err"), false);
  assert.equal(a.children.length, 1);
  assert.equal(a.children[0].children[0].attrs.src, "data:image/png;base64,AAAA");
});

test("linkedImages does not retry on a non-lost daemon error", async () => {
  const s = sockets.at(-1);
  const { a, md } = makeMd("file:///missing.png", "Missing");
  linkedImages("t1", "u2", md);

  await waitFor(() => s.sent.some((m) => m.type === "get_linked_image" && m.src === "file:///missing.png"));
  const { req } = s.sent.find((m) => m.type === "get_linked_image" && m.src === "file:///missing.png");
  await task(() => s.frame({ seq: 3, type: "error", req, code: "not_found", message: "image file not found" }));

  await waitFor(() => a.classList.contains("err"));
  assert.equal(a.classList.contains("shown"), false);
  assert.equal(s.sent.filter((m) => m.src === "file:///missing.png").length, 1);
});

test("referencedImages strips markers, shows loaded previews, and hides missing files silently", async () => {
  const s = sockets.at(-1);
  const md = new FakeEl("div");
  const m1 = new FakeEl("a");
  m1.className = "ref-img";
  m1.dataset.src = "file:///w/ok.png";
  const m2 = new FakeEl("a");
  m2.className = "ref-img";
  m2.dataset.src = "file:///w/missing2.png";
  md.append(m1, m2);
  md.querySelectorAll = (sel) => (sel.includes("ref-img") ? [m1, m2] : []);

  const strip = referencedImages("t1", "u3", md);
  assert.equal(md.children.length, 0, "markers removed from md DOM");
  assert.equal(strip.hidden, true, "hidden until an image loads");
  assert.equal(strip.children.length, 2);

  await waitFor(
    () =>
      s.sent.some((m) => m.src === "file:///w/ok.png") &&
      s.sent.some((m) => m.src === "file:///w/missing2.png"),
  );
  const okReq = s.sent.find((m) => m.src === "file:///w/ok.png").req;
  const missReq = s.sent.find((m) => m.src === "file:///w/missing2.png").req;
  await task(() =>
    s.frame({ seq: 4, type: "error", req: missReq, code: "not_found", message: "not found" }),
  );
  await waitFor(() => strip.children.length === 1);
  assert.equal(strip.hidden, true, "still hidden after only a missing file");

  await task(() =>
    s.frame({ seq: 5, type: "linked_image", req: okReq, media_type: "image/png", data: "BBBB" }),
  );
  await waitFor(() => strip.hidden === false);
  assert.equal(strip.children.length, 1);
  assert.equal(strip.children[0].hidden, false);
  assert.equal(strip.children[0].children[0].src, "data:image/png;base64,BBBB");
  forgetToken();
});
