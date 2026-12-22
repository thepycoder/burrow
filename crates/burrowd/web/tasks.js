// The background tasks panel (SPEC §6.8b), above the composer: a thread's
// subagents, background commands and workflow runs (`thread.tasks`). A
// header counts them and folds the list; it is open while something runs,
// unless folded. Running tasks count their seconds. A subagent (or a
// workflow's running agent) opens its trace; a running task may be stopped
// alone where the agent can.

import { send } from "./conn.js";
import { A, canStopTask, hasFeature, workflowAgentId } from "./model.js";
import { h, icon, words } from "./util.js";

/** Panels opened or folded by hand, by thread. */
const opened = new Map();
let ticking = 0;

/** "4s", "2m 05s", "1h 03m" (as `tasks::format_elapsed`). */
export function formatElapsed(ms) {
  const s = Math.max(0, Math.floor(ms / 1000));
  const pad = (n) => String(n).padStart(2, "0");
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.floor(s / 60)}m ${pad(s % 60)}s`;
  return `${Math.floor(s / 3600)}h ${pad(Math.floor((s % 3600) / 60))}m`;
}

const running = (t) => t.status === "running";

/** What comes next: the first phase nothing has started in (once one has
 * started), else the first queued agent (as `BackgroundTask::up_next`). */
export function upNext(t) {
  if (!running(t)) return null;
  const phases = t.phases || [];
  const idle = (p) => !p.done && !p.running;
  const next = phases.some((p) => !idle(p)) && phases.find(idle);
  if (next) return next.title;
  return (t.agents || []).find((a) => a.state === "queued")?.label || null;
}

function counts(tasks) {
  const n = (s) => tasks.filter((t) => t.status === s).length;
  return [
    [n("running"), "running"],
    [n("completed"), "done"],
    [n("failed"), "failed"],
    [n("stopped"), "stopped"],
  ]
    .filter(([k]) => k)
    .map(([k, w]) => `${k} ${w}`)
    .join(" · ");
}

function status(t) {
  const e = formatElapsed((t.ended_at ?? Date.now()) - t.started_at);
  return { running: e, completed: `Done · ${e}`, failed: `Failed · ${e}`, stopped: `Stopped · ${e}` }[t.status] || e;
}

const GLYPH = { bash: "terminal", workflow: "agents", agent: "spark", other: "tool" };

/** What a card offers besides showing its task: {thread, traces, stop}. */
export function cardOpts(thread) {
  return {
    thread: thread.id,
    traces: hasFeature("task_trace"),
    stop: hasFeature("stop_task") && canStopTask(thread.backend),
  };
}

function card(t, o) {
  const about = [];
  if (t.workflow || t.agent_type) about.push(t.workflow || t.agent_type);
  if (t.summary) about.push(words(t.summary, 30));
  else if (t.last_tool && running(t)) about.push(`using ${t.last_tool}`);
  if (t.tool_uses) about.push(`${t.tool_uses} tool ${t.tool_uses === 1 ? "use" : "uses"}`);
  const st = h(`small.tstatus.${t.status}`, { text: status(t) });
  st._task = t;
  const next = upNext(t);
  const stop =
    o.stop &&
    running(t) &&
    h(
      "button.tstop",
      {
        type: "button",
        "aria-label": "Stop this task",
        onclick: (e) => {
          e.stopPropagation();
          send({ type: "stop_task", thread: o.thread, task: t.id });
        },
      },
      icon("stop"),
    );
  const opens = o.traces && t.kind === "agent";
  return h(
    `div.task.${t.status}${opens ? ".opens" : ""}`,
    opens ? { role: "button", tabindex: "0", onclick: () => A.openTrace(o.thread, t.id) } : null,
    h("div.thead", null, icon(GLYPH[t.kind] || "tool"), h("span", { text: t.name }), st, stop),
    about.length > 0 && h("small.tabout", { text: about.join(" · ") }),
    t.phases?.length > 0 &&
      h(
        "div.phases",
        null,
        t.phases.map((p) => {
          let label = `${p.title} ${p.done}/${p.total}`;
          if (p.running) label += ` · ${p.running} running`;
          if (p.failed) label += ` · ${p.failed} failed`;
          const finished = p.total > 0 && p.done >= p.total;
          const cls = p.failed ? "failed" : p.running ? "running" : finished ? "finished" : "";
          return h(`span.phase${cls ? "." + cls : ""}`, null, finished && icon("check"), label);
        }),
      ),
    (t.agents || [])
      .filter((a) => a.state === "running")
      .slice(0, 4)
      .map((a) => {
        const text = a.activity ? `${a.label} — ${a.activity}` : a.label;
        if (!o.traces) return h("small.tagent", { text });
        // A workflow agent opens its own trace.
        const open = () => A.openTrace(o.thread, workflowAgentId(t.id, a.label));
        return h("small.tagent.opens", { text, role: "button", tabindex: "0", onclick: open });
      }),
    next && h("small.tabout", { text: `Up next: ${next}` }),
  );
}

/** Draws thread `t`'s panel into `box`; `redraw` draws it again (a fold). */
export function renderTasks(box, t, redraw) {
  const tasks = t?.tasks || [];
  const live = tasks.some(running);
  const open = tasks.length > 0 && (opened.has(t.id) ? opened.get(t.id) : live);
  if (!tasks.length) {
    box.replaceChildren();
    tick(false);
    return;
  }
  const head = h(
    "button.thead.toggle",
    {
      type: "button",
      "aria-expanded": String(open),
      onclick: () => {
        opened.set(t.id, !open);
        redraw();
      },
    },
    icon(open ? "down" : "right"),
    h("span", { text: "Background tasks" }),
    h("small", { text: counts(tasks) }),
  );
  // Running first (newest first), then the finished (newest first).
  const list = tasks.slice().reverse().sort((a, b) => running(b) - running(a));
  const o = cardOpts(t);
  box.replaceChildren(head, ...(open ? [h("div.tlist", null, list.map((x) => card(x, o)))] : []));
  tick(open && live, box);
}

/** Running tasks' elapsed times, once a second while shown. */
function tick(on, box) {
  clearInterval(ticking);
  ticking = 0;
  if (!on) return;
  ticking = setInterval(() => {
    for (const n of box.querySelectorAll(".tstatus.running")) n.textContent = status(n._task);
  }, 1000);
}
