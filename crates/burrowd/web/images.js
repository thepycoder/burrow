// Images in prompts and tool results. A transcript lists each message's
// images (media types only); the bytes stay in the agent's session file and
// come from the daemon by message and index (`get_image`), scaled down: a
// prompt's as square thumbnails, a tool result's (a screenshot, an image
// file Claude read) as larger previews at their own shape.
// A prompt not yet written shows its local copies (object URLs).

import { request } from "./conn.js";
import { h } from "./util.js";

/** Thumbnail edge asked of the daemon, in CSS pixels. */
const THUMB_PX = 160;
/** Longest edge asked for a tool result's previews, in CSS pixels. */
const PREVIEW_PX = 360;
/** Images kept as data URLs, at most (the oldest go first). */
const KEEP = 120;

const cache = new Map();

/** A data URL of image `index` of message `uuid` (`px`: scaled to fit). */
function load(thread, uuid, index, px) {
  const key = `${thread}\n${uuid}\n${index}\n${px ?? ""}`;
  let p = cache.get(key);
  if (!p) {
    p = request({ type: "get_image", thread, message: uuid, index, max_px: px ?? undefined }).then(
      (ev) => `data:${ev.media_type};base64,${ev.data}`,
    );
    p.catch(() => cache.delete(key));
    cache.set(key, p);
    if (cache.size > KEEP) cache.delete(cache.keys().next().value);
  }
  return p;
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
      load(thread, m.uuid, i, px).then(
        (src) => (img.src = src),
        () => b.classList.add("err"),
      );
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
        load(thread, m.uuid, i, px).then(
          (src) => (img.src = src),
          () => b.classList.add("err"),
        );
        return b;
      }),
    ),
  );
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
