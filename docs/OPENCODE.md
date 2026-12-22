# OpenCode backend

Burrow can run a thread on **[OpenCode](https://opencode.ai)** (`opencode`) instead of Claude Code. Each thread is a real OpenCode session, so it can also be continued with `opencode --session <id>`, and sessions you started in OpenCode show up in Burrow.

OpenCode talks to many providers (OpenRouter, OpenAI, GitHub Copilot, its own OpenCode Zen, local servers...), so the model list can run to hundreds. Burrow doesn't ship a list for it. It takes the list from OpenCode and shows a model picker with search, grouped by provider.

**Status: new, tested against OpenCode 2.5.1** (new sessions, permission cards, transcript, live model and agent changes, resume, Burrow's MCP tools, branches from the last turn, naming, mirroring, deleting).

## Setup

1. Install OpenCode and connect at least one provider (`opencode auth login`, or the desktop app).
2. Check what Burrow found:

   ```bash
   burrowd doctor
   ```

3. If `opencode` isn't on the daemon's PATH, in `~/.opencode/bin` or in `~/.local/bin`, point `~/.local/share/burrow/config.toml` at it:

   ```toml
   [opencode]
   bin = "/path/to/opencode"   # BURROW_OPENCODE_BIN or --opencode-bin win over this
   # enabled = false           # turns the backend off (also: burrowd serve --no-opencode)
   ```

4. In Burrow, open the agent pill in the composer (it lists every agent the daemon has) and pick OpenCode, or make it the default in Settings. Settings also has "OpenCode agent" (Build or Plan) and "OpenCode model".

## Models

- When the daemon starts, it opens one throwaway ACP session in a temp folder, reads the `model` config option (every model of every connected provider, as "Provider / Model"), and deletes the session again. Every live session updates the list too. The daemon sends it to the windows as `ServerEvent::AgentModels` (and in `Snapshot.agent_models`).
- The picker has a search field (it matches the id, name and provider). With no search it shows one row per provider with its count, and a provider opens to its models. With a search it shows up to 60 matches grouped by provider, plus "N more — refine your search".
- "OpenCode's default" sends no model, so OpenCode's own config (`model` in `opencode.json`) decides.
- ACP serves the models of OpenCode's standalone provider set. If the desktop app's background service lists more (`opencode models`), only the ACP ones are offered.

## How it works

`burrow-adapter/src/opencode/` drives `opencode acp` over the [Agent Client Protocol](https://agentclientprotocol.com), one process per active thread.

| Burrow | OpenCode |
|---|---|
| New session / resume | `session/new` / `session/load` (its history replay is skipped). |
| Branch, checkpoint, bring-back | `session/fork`, which copies the whole session. A branch can therefore only start in the session's **last turn**; an earlier passage is refused with a message saying so. |
| Send / interrupt | `session/prompt` / `session/cancel`. |
| Steering (a queued reply's "Send now") | `_session/steering {sessionId, prompt}`, offered as `_meta.steering.supported` in `initialize` (2.2.7+). `{"outcome": "injected"}`: the message joins the turn at its next step, and is stored as a user message there; `{"outcome": "promptRequired", "reason": "noRunningTurn"}` when no turn runs, and the reply then goes out as usual. Verified live on 2.6.7. |
| Streaming | `agent_message_chunk` and `agent_thought_chunk`. Live blocks are `oc-live-N` and are replaced when the session's records arrive. |
| Context use | The ACP `usage_update` (`used`, `size`) after each turn (2.6.7); a subagent's (tagged `opencode/child-session`) is skipped. From the store: the last assistant message's `tokens` (input, output, reasoning, cache reads and writes); it has no window, so after a daemon restart the meter shows the count alone until the next turn. |
| Tool calls | `tool_call` only names the tool; its input comes in the first `tool_call_update`, so the call is shown once it has its input. Names are mapped to Burrow's in `tools.rs` (`shell` → `bash`, `read` → `view`, `apply_patch` with its files, ...). |
| Permission prompts | `session/request_permission` → Burrow's permission card (allow once / reject once). |
| Questions | `initialize` advertises `elicitation.form`, so the `question` tool arrives as `elicitation/create`: `q0`, `q1`, ... with the header as `title`, the question as `description`, `oneOf` (one choice) or `items.anyOf` (several), and a write-in `qN_custom`. The shared `acp_form.rs` turns it into Burrow's questions card and the answers into `accept` (a typed answer goes in `qN_custom`); Skip is `decline`. In the transcript the tool shows as `AskUserQuestion`. The request shape was checked live on 2.6.7. |
| Permission mode | OpenCode's primary agent, the `mode` config option, setting `opencode_permission_mode`: **OpenCode's default**, **Build**, **Plan**. |
| Model | The `model` config option. |
| Effort | The `effort` config option (category `thought_level`, OpenCode 2.6+), offered only while the model has variants: its values are that model's variant ids plus `default`, and they differ per model (`low`..`max` for Claude, `none`..`xhigh` or `max` for GPT, `low`/`high`/`max` for GLM, `persistent` for GPT-6.3 Astra; 12 of 79 models on 2026-12-22 have none). The adapter reports them (`EffortsReported` → `Thread::efforts`, not stored) and the picker lists them; a model without variants hides it. A model change drops OpenCode back to `default`, and the answer to `session/set_config_option` carries the new options (no `config_option_update` comes), so the adapter reads that answer and sets Burrow's level again where the new model offers it. A level the model lacks is kept for a later model, not sent; Burrow's "Default" is sent as `default`. Before a session has reported any (a new session, or one whose process hasn't run since the daemon started), the levels come from the daemon's model probe: its throwaway session switches through every model once (79 in about half a second) and lists each one's levels on `AgentModel::efforts`, and marks the model new sessions start on (`AgentModel::default`). OpenCode opens new sessions on the model a session last used, so the probe ends on the model it started on; otherwise it would change the user's default. Verified live on 2.6.7 (`tests/live_opencode.rs`). |
| Tree MCP tools | ACP `mcpServers` (stdio). |
| Transcript | `transcript.rs` reads OpenCode's SQLite store `~/.local/share/opencode/opencode.db` read-only: `session_v2`, `session_message` and `session_part`. |
| Plan (SPEC §6.8g) | Completed `todowrite` calls (`todos: [{content, status, priority}]`; `cancelled` steps are left out), live and from `session_part`, as OpenCode's own sidebar shows it. OpenCode 2.6.7 offers `todowrite` only with `"experimental": {"todo": true}` in `opencode.jsonc` (or `OPENCODE_FLAGS=todo`); Burrow leaves that to you. It sends no ACP `plan` update (handled if it does). |
| Mirroring | Top-level, unarchived sessions with at least one prompt are listed. The data folder is watched; a change re-reads only the sessions updated since. |
| Subagents | The client sets `opencode/child-session-updates` in `clientCapabilities._meta`; OpenCode then sends the child sessions' updates as `opencode/session/child_update` notifications (a status, or a session update of the child) instead of mixing them into the parent's stream. They become tasks in the tasks panel, the child session id as task id. Verified live on 2.6.7. |
| Subagent trace | The child session from the store (only a session with a parent). |
| Thread naming | `opencode run --standalone --archived --format json --model <a small model>`. |
| Deleting | `opencode session delete --standalone <id>` (ACP's `session/delete` left the session in place on 2.5.1). |

## Limits

- **Branches from earlier turns** aren't possible (see above). Editing a sent prompt makes a branch, so it works on the last prompt only.
- **Deny messages and edited input** don't reach the agent: ACP answers a permission request with an option only.
- **No ultracode.** Effort levels depend on the model (see above); a new session's picker shows those the probe listed for its model, so a level can be picked before the first message. A change to OpenCode's config (new variants) shows after a daemon restart, and after `opencode service restart`.
- **A subagent can't be stopped alone**: ACP has no call for it. Interrupt stops the whole turn.

`RUST_LOG=burrow_adapter=debug burrowd serve` logs the CLI's stderr.

## Tests

- `cargo test -p burrow-adapter opencode`: the store reader, tool mapping, ACP translation and fork rules (no CLI needed).
- `BURROW_REAL_OPENCODE=1 cargo test -p burrow-adapter --test live_opencode`: effort on a new session, kept across a model change, and back to `default`, against the real CLI (no turns, so no usage; the session is deleted). Also the probe: models with levels, one default, and that default unchanged after probing.
- `cargo test -p burrow-client opencode`: grouping, search and labels of the model list.
- `cd crates/burrowd/web && node --test tests/`: the web client's agent list and model search.
