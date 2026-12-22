// The context meter beside the model picker (burrow_client::context): a
// ring that fills as the thread's context window fills, amber from 70%,
// red from 90%; a tap says "84k of 200k tokens".

import { toast } from "./util.js";

/** A token count in a few characters: "950", "84k", "1M", "1.5M". */
export function tokens(n) {
  if (n < 1000) return String(n);
  if (n < 999_500) return `${Math.round(n / 1000)}k`;
  return `${(n / 1e6).toFixed(1).replace(/\.0$/, "")}M`;
}

/** A thread's `context` ({used, window}) → {fraction, label, level}:
 * `fraction` 0 to 1 or null without a window, `level` "", "warn" or
 * "full"; null while unknown. */
export function contextMeter(c) {
  if (!c || !c.used) return null;
  const w = c.window > 0 ? c.window : null;
  const fraction = w ? Math.min(c.used / w, 1) : null;
  return {
    fraction,
    label: w ? `${tokens(c.used)} of ${tokens(w)} tokens` : `${tokens(c.used)} tokens`,
    level: fraction == null ? "" : fraction >= 0.9 ? "full" : fraction >= 0.7 ? "warn" : "",
  };
}

/** Shows thread `t`'s meter in button `el` (hidden while unknown). */
export function renderContext(el, t) {
  const m = contextMeter(t?.context);
  el.hidden = !m;
  if (!m) return;
  el.className = `ctx ${m.level}`.trim();
  // The ring's circle is 100 long (pathLength): its dash is the share.
  const p = Math.round((m.fraction ?? 0) * 100);
  const fill = el.querySelector(".fill");
  fill.style.strokeDasharray = `${p} 100`;
  fill.style.visibility = p > 0 ? "" : "hidden";
  el.title = m.label;
  el.setAttribute("aria-label", `Context: ${m.label}`);
  el.onclick = () => toast(m.label);
}
