// The plan panel (SPEC §6.8g), above the composer with the background
// tasks: the agent's to-do list (`thread.plan`). Folded, "Plan done/total"
// and the step it is at; unfolded by its header, every step: a check when
// done, a pulsing ring while it runs, an empty circle still to come. Hidden
// without a plan; once all is done and no turn runs, it stays folded.

import { h, icon } from "./util.js";

/** Panels unfolded or folded by hand, by thread (else folded). */
const opened = new Map();

const busy = (t) => t?.state === "running" || t?.state === "needs_input";

/** [done, total] (as `plan_progress`). */
export function progress(plan) {
  return [plan.filter((s) => s.status === "completed").length, plan.length];
}

/** The step the plan is at: the first in progress, else the first pending
 * (as `plan_current`). */
export function current(plan) {
  return plan.find((s) => s.status === "in_progress") || plan.find((s) => s.status === "pending") || null;
}

/** What a step shows: its running form while it runs (`PlanStep::label`). */
export function stepLabel(s) {
  return s.status === "in_progress" && s.active?.trim() ? s.active : s.text;
}

/** Whether thread `t`'s plan shows every step. */
export function isOpen(t, hand = opened.get(t.id)) {
  const [done, total] = progress(t.plan || []);
  return !(done === total && !busy(t)) && !!hand;
}

function step(s) {
  const mark = s.status === "completed" ? icon("check") : h("i.pmark");
  return h(`div.pstep.${s.status}`, null, mark, h("span", { text: stepLabel(s) }));
}

/** Draws thread `t`'s plan into `box`; `redraw` draws it again (a fold). */
export function renderPlan(box, t, redraw) {
  const plan = t?.plan || [];
  if (!plan.length) {
    box.replaceChildren();
    return;
  }
  const open = isOpen(t);
  const [done, total] = progress(plan);
  const head = h(
    "button.toggle",
    {
      type: "button",
      "aria-expanded": String(open),
      onclick: () => {
        opened.set(t.id, !open);
        redraw();
      },
    },
    icon(open ? "down" : "right"),
    h("span", { text: "Plan" }),
    h("small", { text: `${done}/${total}` }),
  );
  const now = current(plan);
  const body = open ? [h("div.psteps", null, plan.map(step))] : now ? [step(now)] : [];
  box.replaceChildren(head, ...body);
}
