// A subagent's trace (SPEC §6.8b), opened from the tasks panel in a sheet:
// what it was asked, its activity and reply. It is read with ReadTrace, and
// read again from its last message as its task changes.

import { send } from "./conn.js";
import { traceNodes } from "./conv.js";
import { A, S, taskOf, traceKey } from "./model.js";
import { formatElapsed } from "./tasks.js";
import { h } from "./util.js";

/** The trace open: {thread, task, key, seen (its task as last read)}. */
let open = null;

const sig = (thread, task) => JSON.stringify(taskOf(thread, task));

function read(from) {
  if (open) open.req = send({ type: "read_trace", thread: open.thread, task: open.task, from });
}

/** Opens subagent `task`'s trace of `thread`, or a workflow agent's
 * (`workflow/label`). */
export function openTrace(thread, task) {
  const of = taskOf(thread, task);
  const name = of?.agent?.label || of?.task.name || "Subagent";
  A.sheet(name, (body) => {
    const key = traceKey(thread, task);
    S.traces.set(key, { messages: [], loaded: false, ver: 0 });
    open = { thread, task, key, seen: sig(thread, task) };
    read(0);
    const about = h("small.tabout");
    const list = h("div.trace");
    body.append(about, list);
    let drawn = -1;
    const update = () => {
      const of = taskOf(thread, task);
      const t = of?.task;
      const parts = [];
      if (of?.agent) parts.push(t.workflow || t.name, of.agent.state === "running" ? "running" : "finished");
      else if (t) {
        if (t.agent_type) parts.push(t.agent_type);
        const e = formatElapsed((t.ended_at ?? Date.now()) - t.started_at);
        parts.push({ running: "running", completed: "done", failed: "failed", stopped: "stopped" }[t.status] + ` · ${e}`);
      }
      about.textContent = parts.join(" · ");
      const tr = S.traces.get(key);
      if (!tr || tr.ver === drawn) return;
      drawn = tr.ver;
      const running = of?.agent ? of.agent.state === "running" : t?.status === "running";
      const nodes = traceNodes(thread, tr.messages, running);
      if (!nodes.length)
        nodes.push(h("p.note", { text: tr.failed || (tr.loaded ? "Nothing here yet." : "Loading…") }));
      list.replaceChildren(...nodes);
    };
    update();
    return update;
  });
}

/** The sheet closed (or another opened): the trace is let go. */
export function closeTrace() {
  if (open) S.traces.delete(open.key);
  open = null;
}

/** Follows the open trace: read whole on a new connection, from its last
 * message (which may still change) when its task changed. */
export function followTrace(ev, cues) {
  if (!open) return;
  if (ev.type === "snapshot") return read(0);
  // No trace to read (its transcript is gone, or not written yet).
  if (ev.type === "error" && ev.req != null && ev.req === open.req) {
    const tr = S.traces.get(open.key);
    if (tr && !tr.loaded) {
      tr.failed = ev.message;
      tr.ver++;
      A.invalidate("sheet");
    }
    return;
  }
  for (const [kind, thread, task] of cues)
    if (kind === "retrace" && thread === open.thread && task === open.task) read(0);
  if (ev.type !== "thread_updated" || ev.thread.id !== open.thread) return;
  const now = sig(open.thread, open.task);
  if (now === open.seen) return;
  open.seen = now;
  const held = S.traces.get(open.key)?.messages.length || 0;
  read(Math.max(0, held - 1));
}
