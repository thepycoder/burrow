# The navigator

A window beside Burrow that shows what you are trying to get done: your goals, the steps under them, what blocks what, and where you are now. An agent, the navigator, keeps it. You can talk to it. It replaces the map (docs/CANVAS.md), which is off by default now but still in the code.

Agreed in a grilling session on 2026-12-24. It started as a kanban board of tasks pulled out of threads and became this.

## Why

Work goes deep: a goal needs a fix, the fix is blocked by something, and solving that needs something else. Down there you forget what it was for. The navigator keeps the chain from the goal down to the step you're on, across sessions and branches, so you can zoom out at a glance. When a blocker is solved it shows where to go back to.

## The agent

- The navigator is an agent with a strong model: Claude on `opus` unless Settings says otherwise (`navigator_backend` / `navigator_model`, and `navigator_work_*` for the work side), configurable on both desktop and phone. Changing the model applies on the next turn (and changing the agent starts a fresh session on the new one with the graph primer once idle, clearing any model saved for the previous agent).
- It runs as a Burrow thread whose working folder is `.burrow-navigator` in Burrow's data folder. That thread is hidden everywhere else: snapshots, thread events, the left bar, the waiting judge, gists, filing and the MCP tools all skip it. Only its window shows it, through `ServerEvent::Navigator`.
- There is one navigator per side (work and hobby), and a new session each day. A day starts at 04:00. The first message of a day, and the first after an update of Burrow that changed the instructions, carries the instructions (`navigator::INSTRUCTIONS`), the whole graph, and the last 7 days' summaries. Older days can be read with `burrow_read_thread`.
- It reads with the Burrow MCP tools. Its permission requests are answered by the daemon: reading and Burrow's own tools are allowed, everything else is refused. It organizes but never acts: it doesn't send anything into your threads.
- In v1 it only runs when asked: **Update**, a message from you, or **Place**.

## What it is sent

Each request starts with a `<burrow-update>` block: the threads that changed since the last update. For each: id, title, whether it is a session, a passage branch (with the passage) or a checkpoint branch, its topic, its state (running, waiting on you with the reason, failed), when it was last active, whether it has a conclusion, whether you gave it its title, your latest message in it, and how the last answer starts. After that comes your message, or "Update the graph", or "Place this thread".

## What it answers

A short reply, then a fenced block:

    ```navigator
    {"nodes": [...], "remove": [...], "file": [...], "rename": [...], "day_summary": "..."}
    ```

- **nodes** are upserts by id, and only the fields given change: `title`, `parent`, `kind` (goal, step, blocker, question, note), `state` (open, active, blocked, waiting, done, parked, dropped), `threads`, `note`, `suggest`, `order`. Unknown thread ids are dropped, and parents that are missing or loop are cut. Burrow keeps the rest consistent: a node that gets done or dropped loses its `suggest`, and a blocked parent whose last blocker is solved becomes open, unless the reply says otherwise. A new node is dated by the last activity of its threads, so old work doesn't show up as today's.
- **remove**: wrong nodes. Their children move up.
- **file** and **rename** change Burrow itself. Each goes in the log with **Undo**.
- **day_summary** is rewritten every turn, so the next day's session has it. That is a change from the grilling, where the summary was written when the day ends; this way no extra turn is needed at the switch.

Without a block, nothing changes. A block that can't be read shows as an error in the window.

## What it looks at

Every session of its side; there is nothing to choose. (During the trial, 24 and 25 December 2026, it only saw sessions you ticked.)

- It starts with the last 14 days (`BACKLOG_MS`, counted from its first turn). An older thread comes in once something happens in it.
- Sessions Burrow only found on disk count once you opened one of the tree. Most are agents' own runs (benchmarks, tests) or Codex's copies of Claude's sessions.
- A turn describes at most 40 threads (`DELTA_MAX`), the trees with the latest activity first. **Update** goes on by itself, turn after turn, until it has had everything that had changed when you pressed it; **Stop** ends that. A message from you takes the first 40 along and leaves the rest for Update. **Place** sends only that thread.
- A thread counts as seen once the turn that was told of it went well. After a turn that failed or was stopped, or a restart in the middle, it is told again.

## The window

The window is crates/burrow-navigator, behind burrow-ui's `navigator` feature (on by default). The map's `canvas` feature is off by default.

From top to bottom:

1. **Breadcrumb**: the path from the goal to the node of the thread open in Burrow. A thread that isn't on any node yet shows "Not placed yet" and a **Place** button.
2. **Outline**: goals touched today, or with work still going below them, are unfolded. Older ones are folded under Dormant. Kinds and states have fixed icons. The BLOCKER and FOR YOU labels go away once the node is done or dropped. A `suggest` shows as a highlighted line on its node. Follow (on by default) unfolds and marks the node of the thread you open in Burrow. Clicking a node opens its main thread in Burrow and gives Burrow the focus.
3. **Log**: the navigator's latest changes to Burrow, each with Undo.
4. **Reply strip**: its latest reply, which can be folded, with the whole day's conversation behind a toggle.
5. **Input bar**: type to it (Enter sends). **Update** shows how many threads changed since the last update.

## On the phone

The phone client (crates/burrowd/web/navigator.js) has the same view, full screen over the conversation. It opens from the compass button in the top bar. It has the breadcrumb of the open thread, the outline with "you are here", the changes with Undo, the latest reply or the whole conversation, and the input bar with Update, Send and the mic (the phone's own dictation, aimed at this box). Tapping a node closes the view and opens its thread.

## Protocol

- `ClientMsg::WatchNavigator { on }`: answered with the state, then sent on every change.
- `ClientMsg::Navigator { request }` (`NavRequest`): `Update`, `Say { text }`, `Place { thread }`, `Undo { entry }`, `Stop`.
- `ServerEvent::Navigator { state }` (`NavigatorState`): nodes, log, today's chat, busy and what it is doing, error, the last update, the count of threads changed since, and the agent.
- `features::NAVIGATOR`.

Kept in burrow.db's `navigator` table: one JSON document per side (`navigator::Doc`) with the graph, the log with what undo needs, the days (session, summary, chat), and when it last heard of each thread.

## Not yet

- Updates on their own (after turns, every few minutes).
- The breadcrumb in the Burrow window itself, and a hotkey to talk to it.
- Marking branches for their parent: marking starts a conclusion turn, which is an action.
- Linking goals across sides.
