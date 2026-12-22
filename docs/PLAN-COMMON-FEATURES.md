# Plan: five features every agent has and Burrow lacked (2026-12-22)

A survey of the agents' changelogs since Burrow started (Claude Code 2.1.331 → 2.1.353, Codex 0.172 → 0.179, Copilot 1.0.109 → 1.0.129, Antigravity 1.5.25 → 1.6.1, OpenCode 2.5.1 → 2.6.x) found five things that several agents now offer and Burrow does not show. Quota use per agent is already in (`9b0d677`). The tag `pre-common` marks the version before this work.

Each feature works on both clients (desktop `burrow-ui` and the phone web client in `crates/burrowd/web`) and on every agent that offers it; an agent that doesn't simply shows nothing new.

## Shared groundwork (commit "Groundwork for plans, context use and steering")

- `Thread::plan: Vec<PlanStep>` (`text`, `status`: pending / in_progress / completed, optional `active` text) and `Thread::context: Option<ContextUsage>` (`used` tokens, optional `window`). Neither is stored; both go out with `ThreadUpdated`, like `tasks` and `queued`.
- `AgentEvent::Plan(Vec<PlanStep>)` (the whole list, replacing the last) and `AgentEvent::ContextUsage(ContextUsage)`. The daemon puts them on the thread (`Daemon::volatile`) and tells clients only when something changed.
- `SessionControl::steer(&Prompt)`: add a message to the running turn. The default refuses.

## 1. Subagent view

What: every agent's subagents in the background tasks panel, and a click on one opens its trace (what it was asked, its thinking, tool calls and reply) in place of the conversation, with a strip naming it and leading back. A running subagent can be stopped from the panel where the agent allows it.

- Start from branch `copilot-subagent-tasks` (`88d9675`, never merged): `ClientMsg::ReadTrace` / `ServerEvent::Trace`, `features::TASK_TRACE`, `AgentAdapter::read_subagent`, Copilot's subagent runtime events turned into Claude-shaped `system/task_*` events, the desktop trace view (`ui/trace.rs`), `burrow-debug trace`, the `demo-trace` scene. Rebase it onto this branch.
- Claude Code: `<session>/subagents/agent-<id>.jsonl` (already in that branch). Stop: the `stop_task` control request (`ClientMsg::StopTask { thread, task }`, feature `stop_task`).
- Codex: `collabAgentToolCall` items (`receiverThreadIds`, `agentsStates`, `prompt`, `model`) and `subAgentActivity` items (`agentThreadId`, `kind`: started / interacted / interrupted / completed) become task events; the trace is the child thread's rollout (mirroring skips subagent rollouts today, keep that).
- OpenCode: subagent sessions (`_meta["opencode/child-session-updates"]` updates, tagged child / parent / depth), and the child session for the trace.
- Antigravity: `INVOKE_SUBAGENT` steps, where the log says enough.
- Phone: the web client lists subagents already; it gets the trace view too.

## 2. Plan list

What: a "Plan 3/7" panel above the composer (with the tasks panel), folded to its header and the current step, unfolding to every step with a check, a spinner or an empty circle.

- Claude Code: the input of each `TodoWrite` call (`todos: [{content, status, activeForm}]`), live from the stream and, after a restart or for a mirrored session, from the transcript's last call. Check the transcripts on this machine for newer task-list tools (`TaskCreate` / `TaskUpdate` / ...) and read those too.
- Codex: `turn/plan/updated` (`plan: [{step, status}]`, `explanation`); it is in `OPT_OUT` today, take it out.
- Copilot, Antigravity, OpenCode: ACP `session/update` with `sessionUpdate: "plan"` (`entries: [{content, priority, status}]`).
- The panel hides when the plan is empty, and when every step is done and the turn is over (it then shows folded until the next turn).

## 3. Steering

What: a queued reply's "Send now" adds it to the running turn when the agent can take it, instead of stopping the turn. Falls back to today's stop-then-send when it can't.

- Daemon: `SendQueuedNow` takes the entry out of the queue and calls `steer`; on `Err`, today's behaviour. The message then shows in the transcript as the agent records it.
- Codex: `turn/steer` `{threadId, expectedTurnId, input}`.
- Copilot: `_session/steering {sessionId, prompt}` when `initialize` answers `_meta.steering.supported` (1.0.125+).
- OpenCode: `_session/steering`, same shape (check).
- Antigravity: a second `session/prompt` while one runs steers it (check that it does).
- Claude Code: a user message written to stream-json stdin while a turn runs (check whether 2.1.353 takes it in at the next step, as the terminal does, or holds it until the turn ends; only steer if it really joins the turn).
- Clients: the queued card's button says what it will do: "Send now" (steer) or "Stop and send" when the thread's agent can't. A `Thread`-level or backend-level flag tells them (`backends::can_steer`, or a feature).

## 4. Context meter

What: a small ring in the composer's footer, beside the model picker, filling as the context window fills (amber from 70 %, red from 90 %), with "84k of 200k tokens" on hover (desktop) or tap (phone).

- Claude Code: each assistant message's `usage` (`input_tokens + cache_read_input_tokens + cache_creation_input_tokens + output_tokens`) on the stream and in the transcript; the window from the `result`'s `modelUsage.<model>.contextWindow`, or from the model (1M for `[1m]` models). After a restart, from the transcript's last assistant record.
- Codex: `thread/tokenUsage/updated` (`last`, `total`, `modelContextWindow`), in `OPT_OUT` today.
- ACP agents: `session/update` `usage_update` (`used`, `size`) where sent (OpenCode, Antigravity; check Copilot, which also has an `assistant.usage` runtime event).

## 5. Questions forms

What: when an agent asks the user a multiple-choice question, Burrow shows its questions card (the one `AskUserQuestion` uses) instead of refusing the question or dropping the choices.

- A shared ACP form module (`burrow-adapter/src/acp_form.rs`): an `elicitation/create` request with a `requestedSchema` → a `PermissionRequest` with `is_question` and Claude's `AskUserQuestion` input shape, and the card's answers → the elicitation `accept` content; Skip → `decline`. Advertise `clientCapabilities.elicitation.form`.
- Antigravity: an unfinished version lives as uncommitted changes in the main checkout (2026-12-10; `ask_question` forms, `q1` / `q1_other`, `oneOf`, `items.anyOf`). Port it onto the shared module.
- Copilot: drop `--no-ask-user`, advertise the capability; its `ask_user` tool then arrives as `elicitation/create` (1.0.115+).
- OpenCode: its `question` tool, same way.
- Codex: `request_user_input` (refused today) → the questions card; and `agentMessage.questions` (`[{title, options}]`, `delivery: "async"`), which the rollout parser drops today: show the choices under the reply as buttons that send the chosen option as the next message.

## Order of work

The groundwork goes first. The five features are built side by side on their own branches from it, then merged one by one into `common-features`, tested together (`cargo test`, the UI's headless tests, `node --test` for the web client), pushed to `main` and installed.

## Status (2026-12-22): built

All five are in, specified in SPEC §6.8b (subagents) and §6.8d–g, with per-agent detail in the agents' docs. Checked against the real CLIs except where noted:

| | Claude Code | Codex | Copilot | Antigravity | OpenCode |
|---|---|---|---|---|---|
| Subagents + trace | yes, stop too | yes, stop (unit-tested) | yes | after the call, no live progress, no stop | yes, no stop |
| Plan | task tools (switched on with `CLAUDE_CODE_ENABLE_TODO_TOOLS=1`) | `update_plan` (switched on per thread) | `session.db` todos (not live-tested) | `update_steps` | `todowrite` (needs OpenCode's experimental flag) |
| Steering | yes | yes | from 1.0.125 (not live-tested); 1.0.118 stops and sends | yes | yes |
| Context meter | yes | yes | yes | count, window live only | count, window live only |
| Questions | already had | `request_user_input` and async questions (unit-tested) | yes (not live-tested: quota) | yes | yes |

Copilot's live checks were blocked by a used-up monthly quota.

## Not in this round

Messaging a subagent or changing its model (Claude Code's `send_task_message` / `set_task_model`: internal, shapes unverified), Codex goals and review mode, Antigravity branching from any turn, auto mode's blocked calls, held messages from other sessions, model lists from `initialize`.
