# Codex backend

Burrow can run a thread on OpenAI's **Codex CLI** instead of Claude Code. Branching, checkpoints, bring-back, editing a sent prompt in place, permissions, model and effort changes, the tree MCP tools and mirroring all work as they do for Claude Code; only the agent differs. Each thread is a real Codex thread (a rollout under `~/.codex/sessions/`), so it can also be continued with `codex resume <id>` or in the Codex desktop app, and Codex sessions you started elsewhere show up in Burrow.

Verified against Codex CLI 0.172.0 on Linux (2026-12-02), with real turns on GPT-6 Luna.

## Setup

1. Install the CLI and sign in once:

   ```bash
   npm install -g @openai/codex   # or your distribution's package
   codex login
   ```

2. Check what Burrow found:

   ```bash
   burrowd doctor
   ```

   It prints the Codex version, binary and sign-in state alongside Claude's and Copilot's.

3. If `codex` isn't on the daemon's PATH (the desktop launcher may not see your shell profile), point `~/.local/share/burrow/config.toml` at it:

   ```toml
   [codex]
   bin = "/path/to/codex"   # BURROW_CODEX_BIN or --codex-bin win over this
   # enabled = false        # turns the backend off (also: burrowd serve --no-codex)
   ```

4. In Burrow, pick the agent per new session with the agent pill in the composer (it steps through Claude, Copilot and Codex), or make Codex the default in Settings ("Agent for new sessions"). Settings also has "Codex permissions" and "Codex model". Branches always run on their parent's agent, in their parent's permission mode.

The pill and settings only appear when the daemon has the Codex backend (`Snapshot.features` lists `codex`).

## How it works

`burrow-adapter/src/codex/` drives `codex app-server` (Codex's JSON-RPC protocol on stdio, the one its IDE extension and desktop app use), one process per active thread, like the Claude adapter's `claude -p`.

| Burrow | Codex |
|---|---|
| New session | `thread/start`; Codex picks the thread id, which reaches the daemon as `SessionIdAssigned` before the first message is sent. |
| Resume | `thread/resume` with the thread's options (Codex doesn't keep the sandbox across processes). |
| Fork at a record (passage branch, checkpoint) | `thread/fork` with `lastTurnId`: the turn holding the fork point, inclusive. The fork's history keeps the parent's item ids, so a branch shows only its own part. |
| Bring-back's summary | An `ephemeral` fork: Codex writes nothing for it. |
| Send / turn end | `turn/start`; the `turn/completed` notification ends the turn (`completed`, `interrupted` or `failed`). The turn's last agent message is its result. |
| Streaming | `item/agentMessage/delta` and `item/reasoning/summaryTextDelta` carry their item's id, which is also the id of the item in the rollout: a live block is `<item id>#0`, matching the record the parser makes. |
| Tool steps | `item/started` / `item/completed` of `commandExecution` (`shell`), `fileChange` (`apply_patch`), `mcpToolCall` (`mcp__<server>__<tool>`), `webSearch`, … |
| Context use | `thread/tokenUsage/updated` after each model call: `last.totalTokens` (cached input included) of `modelContextWindow`. From the rollout, the last `token_count` event (`last_token_usage.total_tokens`, `model_context_window`). Verified on 0.179. |
| Interrupt | `turn/interrupt`. Waiting approvals are answered `cancel`. An interrupt sent as the turn starts can be missed by Codex, so it is repeated on the turn's next activity until the turn ends. |
| Permission prompts | `item/commandExecution/requestApproval`, `item/fileChange/requestApproval`, `item/permissions/requestApproval` → Burrow's permission card. Allow is `accept`, Deny `decline`. MCP elicitations are declined. |
| Questions | `item/tool/requestUserInput` (`request_user_input`, Plan mode) → Burrow's questions card, one choice per question, "Other" always offered; the answers go back as `{answers: {<id>: {answers: [..]}}}`. Skip and an interrupt answer no answers. Questions asked without waiting (`request_user_input_async`: an `agentMessage` with `questions: [{title, options}]` and `delivery: "async"`) stay on the reply as `Message::questions`, and the clients show each question's options under the reply, in the last turn, as buttons that send the option (with the question quoted when there are several). |
| Steering (a queued reply's "Send now") | `turn/steer {threadId, expectedTurnId, input}` with the running turn's id: the input becomes a `userMessage` item of that turn (shown as a mid-turn message), read at the model's next step. Refused once the turn has ended ("no active turn to steer"), and for a turn that takes none (a review, a compaction); the reply then goes out as before (after a stop, or next if the turn has ended). Verified live on 0.179. |
| Model, effort | `turn/start` overrides, so a change applies from the next turn without a restart. Efforts are Claude's five plus `ultra`. |
| Edit a sent prompt in place | `thread/revert` to just before the prompt's turn, then the new prompt. Codex starts a new generation of the rollout for the reverted history. |
| Permissions | One of Codex's presets (setting `codex_permission_mode`, `backends::permission_modes("codex")`): **Codex's default** sets nothing, so `~/.codex/config.toml` decides; **Read only** is the `read-only` sandbox, asking on request; **Ask** is `workspace-write` with the `untrusted` approval policy (asks before anything but known-safe reads); **Workspace** is `workspace-write`, asking on request (edits and commands inside the project run freely); **Auto-review** is Workspace with Codex's reviewer model answering its requests (`approvalsReviewer: auto_review`); **Full access** is `danger-full-access`, never asking. Changed in the composer's model picker, it goes with the next `turn/start` (`approvalPolicy`, `approvalsReviewer`, and `sandboxPolicy` only when the sandbox changes, which then loses `config.toml`'s `sandbox_workspace_write` extras until the next restart); back to Codex's default restarts the process. Verified live on 0.173. |
| Tree MCP tools | `-c mcp_servers.burrow={command=…, args=[…]}` on the `codex app-server` command line. |
| Uploads | Nothing extra: every Codex sandbox can read the whole disk. Images go to the model as `localImage` inputs. |
| Transcript | `codex/rollout.rs` parses rollouts (incrementally) into the same `ParsedSession` as Claude's JSONL; titles come from `session_index.jsonl`. |
| Directives | Codex's prompts and skills have the model write some things as `:name{attrs}` / `::name[label]{attrs}`, which its own app draws as chips. `codex/directives.rs` turns them into Markdown when replies are read from the rollout: `codex-file-citation` → a file link (with sheet, range or page), `browser-complete` → an italic *Browser: …* line, `created-thread` → *Started a new thread* with its id, `code-comment` → bold title, a link to its lines, its text, `page-preview` → a link to the ChatGPT Spaces page, `artifact-template` → the template linked to its skill folder, and the visualize skill's `visualize{"path":…}` line (or `codex-inline-vis`) → a link to its HTML. Any other `::name{…}` shows as an italic line naming it (a link when it has a `path`). Inside code and when malformed they stay as written. While a reply streams in, the raw text shows until the message completes. |
| Plan (SPEC §6.8g) | `turn/plan/updated` (`plan: [{step, status}]`) live. Codex 0.179 offers its `update_plan` tool only when asked, so Burrow passes `tools.update_plan.enabled = true` in the thread's `config`. The rollout keeps no plan event: read back, the plan is the last `update_plan` call, a `function_call` or, in code mode, the `tools.update_plan({plan: [...]})` inside an `exec` call's JavaScript (scanned for `step` and `status`). Verified live on 0.179. |
| Mirroring | Rollouts under `~/.codex/sessions` are mirrored and watched like `~/.claude/projects`, under the same "Show all sessions" setting. Subagent sessions (guardian reviews, spawned agents) are skipped. |
| Subagents | Listed in the tasks panel, the child thread id as task id. The parent's `subAgentActivity` items (`started`, `interacted`, `interrupted`, `completed`) and `collabAgentToolCall` items (`spawnAgent`, `wait`, with `agentsStates`) start and end them; the child threads' own notifications, which come on the same connection with the child's `threadId`, give their tool calls and last reply. Verified live on 0.179. |
| Subagent trace | The child thread's rollout. Its task prompt is encrypted there (`multi_agent_version` 2), so the trace starts at its first step. |
| Stop one subagent | `turn/interrupt` on the child thread's running turn. Unit-tested on captured shapes, not tried live. |

### The rollout format

- Current sessions (`history_mode: "paginated"`) record what the user sees as `event_msg/item_completed` lines, whose items (`UserMessage`, `AgentMessage`, `Reasoning`, `CommandExecution`, `FileChange`, `McpToolCall`, …) carry the ids the app-server uses.
- Older (`legacy`) sessions have no items: prompts are `event_msg/user_message`, replies `agent_message`, reasoning `agent_reasoning`, and tool calls their `response_item`s. Their records get ids `<turn id>:<n>`, which a fork (a copy of the lines) keeps.
- A paginated fork, and a thread after a revert, don't copy their history: `session_meta.history_base` names the rollout they continue and its length in bytes. The parser joins that prefix on (cached).
- A revert writes a new generation, `rollout-<time>-<thread id>_<generation id>.jsonl`; the newest is the thread's history.
- Codex compresses old rollouts (`.jsonl.zst`); they are read whole.

## Limits and differences

- **Deny messages and edited input** don't reach Codex: an approval is answered with a decision only.
- **Ultracode** is Claude Code's. The pill is hidden for Codex threads and the daemon refuses `SetUltracode` on them.
- **Going back to "Codex's default" model** restarts the thread's process; Codex may keep the model the thread last used. Going back to the default effort keeps the last one until the process restarts.
- **Edit in place needs a paginated thread.** Codex's `thread/revert` only works on current-format threads; on an old one Burrow reports Codex's error.
- **Model list.** The pickers offer the models Codex CLI 0.177 listed for one account (`view::CODEX_MODELS`, mirrored in `web/model.js`); which ones work depends on the plan.
- **First mirror scan.** The first scan after the daemon starts parses every rollout once (a few seconds for a few hundred sessions); later scans only read files that changed.

## Tests

- `cargo test -p burrow-adapter codex`: the parser (both formats, history bases, generations, zstd), the app-server translation and the permission presets (no CLI needed).
- `cargo test -p burrowd --lib mirrors_and_lists`: Codex sessions mirrored beside Claude's and Copilot's.
- `cd crates/burrow-ui && cargo test a_new_session_can_run_on_codex`: the agent pill and model picker.
- Against the real CLI (uses your sign-in, about six short turns on GPT-6 Luna at low effort, deletes the threads it makes):

  ```bash
  BURROW_REAL_CODEX=1 cargo test -p burrow-adapter --test live_codex -- --nocapture
  ```
