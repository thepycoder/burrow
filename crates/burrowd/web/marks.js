// Between DOM positions in a message's HTML and byte offsets into its
// Markdown, both ways, through the spans burrowd::html writes:
// `<span data-s=S>` holds the source bytes from S verbatim, and
// `<span data-s=S data-e=E>` stands for S..E as a whole (atomic).

import { decode, u16at, u8len, utf8 } from "./util.js";

const SPAN = "span[data-s]";

const spanEnd = (sp) => (sp.dataset.e != null ? +sp.dataset.e : +sp.dataset.s + u8len(sp.textContent));

/** Byte offset of the boundary point (node, off) in message element `md`.
 * Inside an atomic span a start snaps to its start and an end to its end;
 * on an element boundary a start takes the next span's start and an end
 * the previous span's end. null when no span is on that side. */
function offsetAt(md, node, off, isEnd) {
  const host = node.nodeType === 1 ? node : node.parentElement;
  const sp = host.closest(SPAN);
  const r = document.createRange();
  if (sp && md.contains(sp)) {
    if (sp.dataset.e != null) return isEnd ? +sp.dataset.e : +sp.dataset.s;
    r.setStart(sp, 0);
    r.setEnd(node, off);
    return +sp.dataset.s + u8len(r.toString());
  }
  r.setStart(node, off);
  const spans = md.querySelectorAll(SPAN);
  if (!isEnd) {
    for (const s of spans) if (r.comparePoint(s, 0) >= 0) return +s.dataset.s;
    return null;
  }
  let last = null;
  for (const s of spans) {
    if (r.comparePoint(s, s.childNodes.length) > 0) break;
    last = s;
  }
  return last && spanEnd(last);
}

/** A DOM range inside one message as a branchable passage: {uuid, start,
 * end, quote}, trimmed of whitespace like selection::trim; null when it
 * doesn't map (no spans, empty). */
export function rangeToPassage(range, md, markdown) {
  let { endContainer: en, endOffset: eo } = range;
  // A selection dragged just past the message (a paragraph's end on a
  // phone) ends at the message's end unless it reaches into another
  // message's text. Controls, chips and activity lines in between don't
  // count.
  if (!md.contains(en)) {
    const rest = range.cloneRange();
    rest.setStart(md, md.childNodes.length);
    if (reachesAnotherMessage(rest, md)) return null;
    [en, eo] = [md, md.childNodes.length];
  }
  let start = offsetAt(md, range.startContainer, range.startOffset, false);
  let end = offsetAt(md, en, eo, true);
  if (start == null || end == null || end <= start) return null;
  const bytes = utf8.encode(markdown);
  const text = decode(bytes.subarray(start, end));
  start += u8len(text) - u8len(text.trimStart());
  end -= u8len(text) - u8len(text.trimEnd());
  if (end <= start) return null;
  return { uuid: md.dataset.uuid, start, end, quote: decode(bytes.subarray(start, end)) };
}

/** Whether `range` holds text of a message other than `md`. */
function reachesAnotherMessage(range, md) {
  for (const other of document.querySelectorAll(".md")) {
    if (other === md || !range.intersectsNode(other)) continue;
    const part = document.createRange();
    part.selectNodeContents(other);
    if (range.compareBoundaryPoints(Range.START_TO_START, part) > 0) part.setStart(range.startContainer, range.startOffset);
    if (range.compareBoundaryPoints(Range.END_TO_END, part) < 0) part.setEnd(range.endContainer, range.endOffset);
    if (part.toString().trim()) return true;
  }
  return false;
}

/** Paints highlights onto message element `md`: `hls` is [{child, start,
 * end, cls, color}] sorted by start. The marks are rebuilt only when the
 * ranges change; states only change classes. */
export function paint(md, hls) {
  const sig = hls.map((x) => `${x.child}:${x.start}:${x.end}`).join();
  if (md._hl !== sig) {
    for (const m of md.querySelectorAll("mark")) {
      const p = m.parentNode;
      m.replaceWith(...m.childNodes);
      p.normalize();
    }
    md._hl = sig;
    md._marks = new Map();
    const spans = hls.length ? md.querySelectorAll(SPAN) : [];
    for (const x of hls) md._marks.set(x.child, wrap(spans, x.start, x.end, x.child));
  }
  for (const x of hls) {
    const ms = md._marks.get(x.child) || [];
    ms.forEach((m, i) => {
      m.className = `hl ${x.cls}${i === ms.length - 1 ? " end" : ""}`;
      m.style.setProperty("--hc", x.color);
    });
  }
}

/** Wraps the text of bytes start..end in <mark>s, one per span touched:
 * a normal span's text is split at the UTF-8 boundaries (as UTF-16
 * indices), an atomic span is wholly in or out. */
function wrap(spans, start, end, child) {
  const out = [];
  const mark = (nodes) => {
    const m = document.createElement("mark");
    m.dataset.child = child;
    nodes[0].before(m);
    m.append(...nodes);
    out.push(m);
  };
  for (const sp of spans) {
    const s = +sp.dataset.s;
    if (s >= end) break;
    if (sp.dataset.e != null) {
      if (+sp.dataset.e > start && sp.firstChild) mark([...sp.childNodes]);
      continue;
    }
    let pos = s;
    for (const n of [...sp.childNodes]) {
      const t = n.textContent;
      const len = u8len(t);
      if (n.nodeType === 3 && pos < end && pos + len > start) {
        const a = u16at(t, Math.max(0, start - pos));
        const b = u16at(t, Math.min(len, end - pos));
        if (a < b) {
          let tn = n;
          if (b < t.length) tn.splitText(b);
          if (a > 0) tn = tn.splitText(a);
          mark([tn]);
        }
      }
      pos += len;
    }
  }
  return out;
}
