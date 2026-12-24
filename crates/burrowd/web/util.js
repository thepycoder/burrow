// DOM and text helpers shared by the modules.

/** `h("button.ib.on", {onclick, "aria-label": "…"}, child, …)`: an element
 * with classes, attributes, listeners and children. Strings become text
 * nodes, so only `html` (the daemon's sanitised message HTML) is parsed. */
export function h(tag, props, ...kids) {
  const [name, ...cls] = tag.split(".");
  const el = document.createElement(name || "div");
  if (cls.length) el.className = cls.join(" ");
  for (const k in props) {
    const v = props[k];
    if (v == null || v === false) continue;
    if (k.startsWith("on")) el.addEventListener(k.slice(2), v);
    else if (k === "text") el.textContent = v;
    else if (k === "html") el.innerHTML = v;
    else if (k === "dataset") Object.assign(el.dataset, v);
    else if (k === "value") el.value = v;
    else el.setAttribute(k, v === true ? "" : v);
  }
  for (const c of kids.flat()) if (c != null && c !== false) el.append(c);
  return el;
}

/** Outline glyphs (24 units, 1.8 stroke), the desktop app's icon set. */
const ICONS = {
  send: '<path d="M12 19V5.5"/><path d="M6.5 11 12 5.5l5.5 5.5"/>',
  branch:
    '<circle cx="6" cy="5.5" r="2.2"/><circle cx="18" cy="5.5" r="2.2"/><circle cx="12" cy="18.5" r="2.2"/><path d="M6 7.7v.8a3 3 0 0 0 3 3h6a3 3 0 0 0 3-3v-.8M12 11.5v4.8"/>',
  plus: '<path d="M12 5.5v13M5.5 12h13"/>',
  clip: '<path d="M19.5 11.3 12 18.8a4.8 4.8 0 0 1-6.8-6.8l7.9-7.9a3.2 3.2 0 0 1 4.5 4.5l-7.9 7.9a1.6 1.6 0 0 1-2.3-2.3l7.3-7.3"/>',
  mic: '<rect x="9" y="3.5" width="6" height="11" rx="3"/><path d="M5.8 11.2a6.2 6.2 0 0 0 12.4 0M12 17.4v3.1"/>',
  sliders:
    '<path d="M4.5 7.5h9M17.5 7.5h2M4.5 16.5h3M11.5 16.5h8"/><circle cx="15.5" cy="7.5" r="2"/><circle cx="9.5" cy="16.5" r="2"/>',
  search: '<circle cx="11" cy="11" r="6"/><path d="m19.5 19.5-4.2-4.2"/>',
  folder:
    '<path d="M3.5 7.5a2 2 0 0 1 2-2h3.8l2 2.2h7.2a2 2 0 0 1 2 2v7.8a2 2 0 0 1-2 2h-13a2 2 0 0 1-2-2z"/>',
  right: '<path d="m9.5 6.5 5.5 5.5-5.5 5.5"/>',
  down: '<path d="m6.5 9.5 5.5 5.5 5.5-5.5"/>',
  stop: '<rect x="7" y="7" width="10" height="10" rx="2.2" fill="currentColor"/>',
  up: '<path d="M17 17 7.5 7.5M7.5 15V7.5H15"/>',
  pencil: '<path d="m14.5 6 3.5 3.5L9 18.5H5.5V15z"/><path d="m12.5 8 3.5 3.5"/>',
  refresh: '<path d="M19 12a7 7 0 1 1-2.05-4.95"/><path d="M19 4.8v4.5h-4.5"/>',
  check: '<path d="m5.5 12.5 4.2 4.2 8.8-9.2"/>',
  close: '<path d="m7 7 10 10M17 7 7 17"/>',
  terminal: '<path d="m5.5 7.5 4.5 4.5-4.5 4.5"/><path d="M12.5 16.5h6"/>',
  comment:
    '<path d="M5 6.5A2 2 0 0 1 7 4.5h10a2 2 0 0 1 2 2v7.5a2 2 0 0 1-2 2h-6.5L6.5 19.5v-3.5H7a2 2 0 0 1-2-2z"/><path d="M8.5 9h7M8.5 12h4.5"/>',
  spark:
    '<path d="M12 4.5 13.6 9a2 2 0 0 0 1.4 1.4l4.5 1.6-4.5 1.6a2 2 0 0 0-1.4 1.4L12 19.5 10.4 15A2 2 0 0 0 9 13.6L4.5 12 9 10.4A2 2 0 0 0 10.4 9z"/>',
  agents:
    '<circle cx="12" cy="5.8" r="2.3"/><circle cx="5.8" cy="17.6" r="2.3"/><circle cx="18.2" cy="17.6" r="2.3"/><path d="M10.8 7.8 7 15.6M13.2 7.8l3.8 7.8M8.1 17.6h7.8"/>',
  archive:
    '<rect x="3.5" y="4.5" width="17" height="4" rx="1"/><path d="M5 8.5v9.5a1.5 1.5 0 0 0 1.5 1.5h11a1.5 1.5 0 0 0 1.5-1.5V8.5M10 12.5h4"/>',
  unarchive:
    '<rect x="3.5" y="4.5" width="17" height="4" rx="1"/><path d="M5 8.5v9.5a1.5 1.5 0 0 0 1.5 1.5h11a1.5 1.5 0 0 0 1.5-1.5V8.5M12 17v-5.5M9.5 14 12 11.5l2.5 2.5"/>',
  pin: '<path d="M9 4.5h6M10 4.5v5.2L7 13.5h10l-3-3.8V4.5M12 13.5v6"/>',
  compass: '<circle cx="12" cy="12" r="8.5"/><path d="m15.5 8.5-2 5-5 2 2-5z"/>',
  menu: '<path d="M4.5 7h15M4.5 12h15M4.5 17h15"/>',
  more: '<circle cx="6" cy="12" r="1.2"/><circle cx="12" cy="12" r="1.2"/><circle cx="18" cy="12" r="1.2"/>',
  file: '<path d="M7 3.8h6.8l4.7 4.7v11a.8.8 0 0 1-.8.8H7a1 1 0 0 1-1-1V4.8a1 1 0 0 1 1-1z"/><path d="M13.5 3.8v4.9h5"/>',
  back: '<path d="M7 4.5v6a4 4 0 0 0 4 4h8"/><path d="m15.5 11 3.5 3.5-3.5 3.5"/>',
  warning:
    '<path d="M10.3 5.2a2 2 0 0 1 3.4 0l6.4 11.1a2 2 0 0 1-1.7 3H5.6a2 2 0 0 1-1.7-3z"/><path d="M12 10v3.6M12 16.6v.1"/>',
  tool: '<path d="M14.6 6.3a3.8 3.8 0 0 0 4.9 4.9l.2-.2-2.3-2.3.6-2.2 2.2-.6 2.3 2.3a3.8 3.8 0 0 1-5.6 4.4l-7.4 7.4a2 2 0 0 1-2.8-2.8l7.4-7.4a3.8 3.8 0 0 1 .5-3.5z"/>',
};

export function icon(name) {
  const s = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  s.setAttribute("viewBox", "0 0 24 24");
  s.setAttribute("class", "i");
  s.setAttribute("aria-hidden", "true");
  s.innerHTML = `<g fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">${ICONS[name]}</g>`;
  return s;
}

/** UTF-8 length of a string: anchors are byte offsets into the Markdown. */
export function u8len(s) {
  let n = 0;
  for (let i = 0; i < s.length; i++) {
    const c = s.charCodeAt(i);
    if (c < 0x80) n += 1;
    else if (c < 0x800) n += 2;
    else if (c >= 0xd800 && c < 0xdc00 && (s.charCodeAt(i + 1) & 0xfc00) === 0xdc00) {
      n += 4;
      i++;
    } else n += 3;
  }
  return n;
}

/** The UTF-16 index in `s` where its first `bytes` UTF-8 bytes end. */
export function u16at(s, bytes) {
  let n = 0;
  let i = 0;
  while (i < s.length && n < bytes) {
    const c = s.charCodeAt(i);
    if (c >= 0xd800 && c < 0xdc00 && (s.charCodeAt(i + 1) & 0xfc00) === 0xdc00) {
      n += 4;
      i += 2;
    } else {
      n += c < 0x80 ? 1 : c < 0x800 ? 2 : 3;
      i++;
    }
  }
  return i;
}

export const utf8 = new TextEncoder();
export const decode = (bytes) => new TextDecoder().decode(bytes);

/** First `n` words of `s`, with an ellipsis if cut (view::words). */
export function words(s, n) {
  const w = (s || "").split(/\s+/).filter(Boolean);
  return w.length <= n ? w.join(" ") : `${w.slice(0, n).join(" ")}…`;
}

/** Whitespace collapsed, cut at `max` characters (view::one_line). */
export function oneLine(s, max) {
  const flat = (s || "").split(/\s+/).filter(Boolean).join(" ");
  const cs = Array.from(flat);
  return cs.length <= max ? flat : `${cs.slice(0, max - 1).join("")}…`;
}

export function folderName(cwd) {
  return cwd.replace(/\/+$/, "").split("/").pop() || cwd;
}

/** `s` as one POSIX shell word. */
export function shellQuote(s) {
  return /^[\w/.\-+,:@%]+$/.test(s) ? s : `'${s.replaceAll("'", "'\\''")}'`;
}

export function ago(ms) {
  const m = Math.max(0, Math.floor((Date.now() - ms) / 60000));
  if (m < 1) return "just now";
  if (m < 60) return `${m} min ago`;
  if (m < 48 * 60) return `${Math.floor(m / 60)} h ago`;
  return `${Math.floor(m / 1440)} d ago`;
}

const DAYS = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/** When a prompt was sent (Unix ms), as the desktop shows it: "14:32"
 * today, "Mon 14:32" in the last week, "21 Dec 14:32" this year,
 * "21 Dec 2025 14:32" before. */
export function sentAt(ms, now = new Date()) {
  const d = new Date(ms);
  const hm = `${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`;
  const day = (x) => Date.UTC(x.getFullYear(), x.getMonth(), x.getDate());
  const days = Math.round((day(now) - day(d)) / 864e5);
  if (days === 0) return hm;
  if (days > 0 && days < 7) return `${DAYS[d.getDay()]} ${hm}`;
  const dm = `${d.getDate()} ${MONTHS[d.getMonth()]}`;
  return d.getFullYear() === now.getFullYear() ? `${dm} ${hm}` : `${dm} ${d.getFullYear()} ${hm}`;
}

/** An update function that runs `build` only when `sig()` changed: a sheet
 * rebuilt under a finger would swallow the tap. */
export function memo(sig, build) {
  let last = {};
  return () => {
    const s = sig();
    if (s === last) return;
    last = s;
    build();
  };
}

let toastTimer = 0;
/** A short status line at the bottom of the screen. */
export function toast(msg) {
  const t = document.getElementById("toast");
  t.textContent = msg;
  t.classList.add("on");
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => t.classList.remove("on"), 2600);
}

/** localStorage that may be missing (private windows): never throws. */
export const store = {
  get(k) {
    try {
      return localStorage.getItem(k);
    } catch {
      return null;
    }
  },
  set(k, v) {
    try {
      if (v == null) localStorage.removeItem(k);
      else localStorage.setItem(k, v);
    } catch {}
  },
};

/** A File or Blob as standard base64 (no data: prefix). */
export function base64(blob) {
  return new Promise((resolve, reject) => {
    const r = new FileReader();
    r.onload = () => resolve(r.result.slice(r.result.indexOf(",") + 1));
    r.onerror = () => reject(r.error);
    r.readAsDataURL(blob);
  });
}
