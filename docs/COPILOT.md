# GitHub Copilot backend

Burrow can run a thread on the **GitHub Copilot CLI** instead of Claude Code. Branching, checkpoints, bring-back, permissions, model and effort changes, the tree MCP tools and mirroring all work the same way; only the agent differs. Each thread is a real Copilot session (`~/.copilot/session-state/<id>/`), so it can also be continued with `copilot --resume <id>`, and Copilot sessions you started elsewhere (the CLI, VS Code's agent host) show up in Burrow.

Verified against Copilot CLI 1.0.109 on Linux (2026-12-02), with real turns on Claude Haiku 5.5.

## Setup

1. Install the CLI and sign in once:

   ```bash
   gh copilot -- --version
   ```

   (`gh copilot` downloads the CLI to `~/.local/share/gh/copilot/copilot`, where Burrow looks for it; `npm install -g @github/copilot` works too.) Then run `copilot login`, or start `copilot` and type `/login`.

2. Check what Burrow found:

   ```bash
   burrowd doctor
   ```

   It prints the Copilot version, binary and sign-in state alongside Claude's.

3. If `copilot` isn't on the daemon's PATH (the desktop launcher may not see your shell profile), point `~/.local/share/burrow/config.toml` at it:

   ```toml
   [copilot]
   bin = "/path/to/copilot"   # BURROW_COPILOT_BIN or --copilot-bin win over this
   # enabled = false          # turns the backend off (also: burrowd serve --no-copilot)
   ```

4. In Burrow, pick the agent per new session with the **Claude / Copilot** pill in the composer, or make Copilot the default in Settings ("Agent for new sessions"). Settings also has "Copilot agent mode", "Copilot permissions" and "Copilot model for new sessions", beside Claude Code's own. Branches always run on their parent's agent, in their parent's permission mode.

The pill and settings only appear when the daemon has the Copilot backend (`Snapshot.features` lists `copilot`).

## How it works

`burrow-adapter/src/copilot/` drives `copilot --acp --no-auto-update` over the [Agent Client Protocol](https://agentclientprotocol.com) (JSON-RPC 2.0 on stdio), one process per active thread, like the Claude adapter's `claude -p`.

| Burrow | Copilot |
|---|---|
| New session | `session/new`; Copilot picks the session id, which reaches the daemon as `SessionIdAssigned` before the first message is sent. |
| Resume | `session/load`. It replays the whole history as `session/update` notifications before answering; those are skipped. |
| Fork at a record (passage branch, checkpoint, bring-back) | ACP has no fork call. `copilot/fork.rs` writes the fork's folder itself, as Copilot's own `/fork` does: the parent's `events.jsonl` up to the cut event (same event ids), the new id in `session.start`, a `session.info` fork note; then `session/load`. The parent is never touched. |
| Send / turn end | `session/prompt`; its response (`stopReason`) ends the turn. |
| Streaming | `agent_message_chunk` / `agent_thought_chunk` carry the `messageId` of the `assistant.message` event the CLI writes, so a live block is `messageId#1` (text) or `#0` (thinking), matching the records the parser makes. |
| Interrupt | `session/cancel`; waiting permission requests and question forms are answered "cancelled". |
| Context use | The ACP `usage_update` (`used`, `size`) Copilot sends before each model call (1.0.118; its `session.usage_info`: what the call will take in, of the model's token limit). From `events.jsonl`: the main agent's last `session.usage_record` (`inputTokens + outputTokens`, cached parts included, of `maxPromptTokens`), or a later compaction's `postCompactionTokens` of `tokenLimit`. |
| Steering (a queued reply's "Send now") | `_session/steering {sessionId, prompt}` when `initialize` answers `_meta.steering.supported` (Copilot 1.0.125+); `{"outcome": "injected"}` means it went into the turn. 1.0.118 answers no `_meta`, so there the button reads "Stop and send". Not tried live on 1.0.125. |
| Permission prompts | `session/request_permission` → Burrow's permission card. Allow picks `allow_once`, Deny `reject_once`. The request itself names only what it asks about (a shell command's path arrives as a `read` of that path), so the card shows the call it belongs to (the `tool_call` with the same `toolCallId`), the whole command behind a fold arrow, and what Burrow subscribes to as the `permission.requested` runtime event, sent just before: the call's intention, what exactly needs approval ("Path permission needed: …") and, under Assisted, the review's verdict and rationale (`assistedApprovalAssessment`) with the model that made it. |
| Model, effort | `session/set_config_option` (`model`, `reasoning_effort`) at launch and live. |
| Agent mode | The `mode` config option (setting `copilot_agent_mode`, `backends::COPILOT_AGENT_MODES`): **Interactive** (ACP's `agent`), **Plan** or **Autopilot**. Set before `allow_all`: switching to Autopilot turns `allow_all` on and back to Agent turns it off. |
| Questions | `initialize` advertises `elicitation.form`, so Copilot offers its `ask_user` tool, which arrives as `elicitation/create` (1.0.115+). The model writes the form's schema itself: any keys, `oneOf` choices, plain strings for text. The shared `acp_form.rs` turns it into Burrow's questions card, keeping the keys' order and showing the request's `message` above the questions, and the answers into `accept` with the chosen `const` values (a typed answer to a choice goes in the choice itself, as in Copilot's own UI); Skip is `decline`. Not yet checked against a live turn (the account's monthly quota was used up). |
| Permissions | The `allow_all` config option (setting `copilot_permission_mode`, `backends::permission_modes("copilot")`): **Copilot's default** sets nothing, so Copilot's settings (`defaultPermissionMode`) or a loaded session's own state decide (under Autopilot: Allow all); **Ask** is `off`; **Assisted** is `auto` (Copilot 1.0.118+: an LLM review approves what it judges safe and asks about the rest); **Allow all** is `on`. A thread stores both in `permission_mode` as `<agent mode>+<permissions>` (the permissions alone for Interactive), and branches inherit it. Older values still work: `plan` is Plan + Ask, `autopilot` Autopilot + Allow all, and `accept-edits` asks but Burrow approves `edit` requests itself. Both change live from the composer's model picker (`mode`, then `allow_all`); back to Copilot's default restarts the process, and the loaded session keeps the values it had. |
| `task_complete` | Autopilot ends a turn with a `task_complete` call whose `summary` is the answer. Burrow shows the summary as the turn's reply (a text record with the call's uuid and block), hides the call's result, and shows no running tool for it live. |
| Tree MCP tools | `--additional-mcp-config @<data>/mcp/<thread>.json` (Copilot reads Claude Code's `mcpServers` format). |
| Uploads | `--add-dir <data>/uploads`. |
| Transcript | `copilot/events.rs` parses `events.jsonl` (incrementally) into the same `ParsedSession` as Claude's JSONL; titles come from `workspace.yaml`. |
| Plan (SPEC §6.8g) | Copilot keeps its to-do list in the `todos` table of the session's `session.db` (its `sql` tool; `pending`, `in_progress`, `done`, `blocked`). Burrow reads it with `events.jsonl`, so it follows each re-read after a message; a fork's folder has none. An ACP `plan` update would count too. Not verified live (the account's quota was used up): read from the sessions of 1.0.118 on disk. |
| Subagents | Listed in the tasks panel from the `subagent.*` runtime events; their trace is their events in `events.jsonl`. ACP has no call to stop one alone. |
| Mirroring | Sessions under `~/.copilot/session-state` are mirrored and watched like `~/.claude/projects`, under the same "Show all sessions" setting. |

## Limits and differences

- **Assisted needs Copilot 1.0.118.** Older versions have no `allow_all: auto` over ACP; picking Assisted there reports that the option couldn't be set, and the session runs as Copilot's settings have it. Copilot itself lets read-only shell commands through without asking.
- **Deny messages and edited input** don't reach Copilot: ACP answers a permission request with an option only.
- **Ultracode** is Claude Code's. The pill is hidden for Copilot threads and the daemon refuses `SetUltracode` on them.
- **Going back to "Copilot's default" model** live sets nothing new: a loaded session keeps the model it last used.
- **Background shells** (`mode: "async"`) keep a turn running until they finish, because the `session/prompt` response waits for them.
- **ACP `mcpServers` are ignored by Copilot 1.0.109** (checked: it never starts them), hence `--additional-mcp-config`.
- **Model list.** The pickers offer the models Copilot CLI 1.0.109 listed for one account (`view::COPILOT_MODELS`, mirrored in `web/model.js`); which ones work depends on the Copilot plan.
- **Throwaway forks** (bring-back's summary) are written with `client_name: burrow-throwaway` and deleted when their process exits; the session list skips them meanwhile.

## Tests

- `cargo test -p burrow-adapter copilot`: the parser, fork writer, ACP translation and store listing (no CLI needed).
- `cargo test -p burrowd --test daemon backends`: backend selection in the daemon.
- `cd crates/burrow-ui && cargo test a_new_session_can_run_on_copilot`: the composer pill and model picker.
- Against the real CLI (uses your sign-in, about four premium requests on Claude Haiku 5.5, deletes the sessions it makes):

  ```bash
  BURROW_REAL_COPILOT=1 cargo test -p burrow-adapter --test live_copilot -- --nocapture
  ```

There is no fake Copilot yet, so the daemon's integration tests run Claude threads only; a `fake-copilot` speaking ACP and writing `events.jsonl` would let them cover Copilot threads too.
