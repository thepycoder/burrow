// Images in prompts, tool results and replies. A transcript lists each message's
// images (media types only); the bytes stay in the agent's session file and
// come from the daemon by message and index (`get_image`), scaled down: a
// prompt's as square thumbnails, a tool result's (a screenshot, an image
// file Claude read) as larger previews at their own shape.
// An image file a message shows with `![alt](path)` comes from the daemon's
// disk (`get_linked_image`) and is drawn in the text.
// A prompt not yet written shows its local copies (object URLs).

import { request, whenOpen } from "./conn.js";
import { h } from "./util.js";

/** Thumbnail edge asked of the daemon, in CSS pixels. */
const THUMB_PX = 160;
/** Longest edge asked for a tool result's previews, in CSS pixels. */
const PREVIEW_PX = 360;
/** Images kept as data URLs, at most (the oldest go first). */
const KEEP = 120;
/** How long an image load waits for a dropped socket to come back. */
const RECONNECT_WAIT_MS = 15000;
/** Attempts for an image request when the connection drops mid-flight. */
const RETRIES = 3;

const cache = new Map();
/** Elements whose image load failed due to a dropped connection, to retry
 * once the socket comes back. */
const pendingRetries = new Map();

/** A data URL of image `index` of message `uuid` (`px`: scaled to fit). */
const load = (thread, uuid, index, px) =>
  fetched(`${thread}\n${uuid}\n${index}\n${px ?? ""}`, { type: "get_image", thread, message: uuid, index, max_px: px });

/** A data URL of the image file `src` in the text of message `uuid`. Kept
 * per message: a later one may show the file as written again. */
const loadLinked = (thread, uuid, src, px) =>
  fetched(`${thread}\n${uuid}\n${src}\n${px ?? ""}`, { type: "get_linked_image", thread, src, max_px: px });

/** Sends an image request, waiting for a dropped socket and retrying on
 * connection loss. */
async function fetchImage(msg) {
  for (let tries = RETRIES; ; ) {
    if (!(await whenOpen(RECONNECT_WAIT_MS))) throw { message: "Not connected to burrowd.", lost: true };
    try {
      const ev = await request(msg);
      return `data:${ev.media_type};base64,${ev.data}`;
    } catch (e) {
      if (!e?.lost || !--tries) throw e;
    }
  }
}

/** The answer to `msg` as a data URL, asked once per `key`. */
function fetched(key, msg) {
  let p = cache.get(key);
  if (!p) {
    p = fetchImage(msg);
    p.catch(() => cache.delete(key));
    cache.set(key, p);
    if (cache.size > KEEP) cache.delete(cache.keys().next().value);
  }
  return p;
}

/** Re-tries any still-mounted images whose load failed when the connection
 * dropped; called after a reconnect. */
export function retryImages() {
  const entries = [...pendingRetries.entries()];
  pendingRetries.clear();
  for (const [el, run] of entries) if (el.isConnected) run();
}

/** Runs `loadFn` for `el`: on success calls `onOk(url)`; on failure calls
 * `onErr(e)` (default: marks `.err`) and, when the failure was a dropped
 * connection, remembers `el` so `retryImages()` tries again after reconnect. */
function bindImage(el, loadFn, onOk, onErr) {
  const run = () => {
    el.classList.remove("err");
    pendingRetries.delete(el);
    loadFn().then(onOk, (e) => {
      if (onErr) onErr(e);
      else el.classList.add("err");
      if (e?.lost) pendingRetries.set(el, run);
    });
  };
  run();
}

/** The images of message `m` of `thread`, as a row of thumbnails; a tap
 * shows one whole. Null without images. */
export function imageStrip(thread, m) {
  if (!m.images?.length) return null;
  const px = Math.round(THUMB_PX * Math.min(window.devicePixelRatio || 1, 3));
  return h(
    "div.imgs",
    null,
    m.images.map((_, i) => {
      const img = h("img", { alt: `Image ${i + 1}`, decoding: "async" });
      const b = h("button.thumb", { type: "button", "aria-label": `Show image ${i + 1}`, onclick: () => show(load(thread, m.uuid, i)) }, img);
      bindImage(b, () => load(thread, m.uuid, i, px), (src) => (img.src = src));
      return b;
    }),
  );
}

/** The images in the tool results `msgs` of `thread`, as previews; a tap
 * shows one whole. */
export function toolImages(thread, msgs) {
  const px = Math.round(PREVIEW_PX * Math.min(window.devicePixelRatio || 1, 2));
  return h(
    "div.imgs.tool",
    null,
    msgs.flatMap((m) =>
      m.images.map((_, i) => {
        const img = h("img", { alt: `Image ${i + 1}`, decoding: "async" });
        const b = h("button.preview", { type: "button", "aria-label": `Show image ${i + 1}`, onclick: () => show(load(thread, m.uuid, i)) }, img);
        bindImage(b, () => load(thread, m.uuid, i, px), (src) => (img.src = src));
        return b;
      }),
    ),
  );
}

/** Puts the image files shown in the text `md` of message `uuid` in their
 * place, over their alt text (which stays when one can't be had); a tap
 * shows one whole. */
export function linkedImages(thread, uuid, md) {
  const px = Math.round(Math.min(window.innerWidth, 720) * Math.min(window.devicePixelRatio || 1, 2));
  for (const a of md.querySelectorAll("a.image[data-src]")) {
    if (a.classList.contains("shown") || a.dataset.imgBound) continue;
    a.dataset.imgBound = "1";
    const src = a.dataset.src;
    bindImage(
      a,
      () => loadLinked(thread, uuid, src, px),
      (url) => {
        if (a.classList.contains("shown")) return;
        const alt = a.textContent;
        const img = h("img", { src: url, alt, decoding: "async" });
        const open = (e) => {
          e.stopPropagation();
          show(loadLinked(thread, uuid, src));
        };
        a.prepend(h("button.linked", { type: "button", "aria-label": `Show ${alt}`, onclick: open }, img));
        a.classList.add("shown");
      },
    );
  }
}

/** Strips `<a class="ref-img" data-src="…">` markers emitted by burrowd::html
 * from `md` and loads each local image into a compact preview strip below the
 * message. Missing files fail silently without placeholders; a tap shows one
 * whole. When `strip` and `seen` are passed (streaming live HTML), appends any
 * newly seen references to `strip` in place. */
export function referencedImages(thread, uuid, md, skip = false, strip = null, seen = null) {
  const markers = [...md.querySelectorAll("a.ref-img[data-src]")];
  const srcs = markers.map((a) => a.dataset.src);
  for (const a of markers) a.remove();
  if (skip || !srcs.length) return strip;
  const px = Math.round(PREVIEW_PX * Math.min(window.devicePixelRatio || 1, 2));
  const out = strip ?? h("div.imgs.tool.ref", { hidden: true });
  for (const src of srcs) {
    if (seen) {
      if (seen.has(src)) continue;
      seen.add(src);
    }
    const name = src.split("/").pop() || "image";
    const img = h("img", { alt: name, decoding: "async" });
    const b = h(
      "button.preview",
      {
        type: "button",
        hidden: true,
        "aria-label": `Show ${name}`,
        onclick: () => show(loadLinked(thread, uuid, src)),
      },
      img,
    );
    out.append(b);
    bindImage(
      b,
      () => loadLinked(thread, uuid, src, px),
      (url) => {
        img.src = url;
        b.hidden = false;
        out.hidden = false;
      },
      (e) => {
        if (!e?.lost) {
          b.remove();
          if (!strip && !out.children.length) out.remove();
        }
      },
    );
  }
  return out;
}

/** A prompt on its way: `text` and the local thumbnails `urls`. */
export function pendingPrompt(text, urls) {
  return h(
    "div.msg.user.pending",
    null,
    h(
      "div.bubble",
      null,
      urls?.length && h("div.imgs", null, urls.map((src) => h("span.thumb", null, h("img", { src, alt: "" })))),
      text && h("div.md", null, h("p.plain", { text })),
    ),
  );
}

/** One image, whole, over everything; a tap or Escape closes it. */
function show(src) {
  const img = h("img", { alt: "" });
  const close = () => {
    box.remove();
    removeEventListener("keydown", esc);
  };
  const esc = (e) => e.key === "Escape" && close();
  const box = h("div.lightbox", { role: "dialog", "aria-label": "Image", onclick: close }, img);
  addEventListener("keydown", esc);
  document.body.append(box);
  src.then(
    (s) => (img.src = s),
    () => close(),
  );
}
