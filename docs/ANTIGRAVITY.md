# Google Antigravity backend

Burrow can run a thread on the **Google Antigravity CLI** (`agy`) instead of Claude Code. Each thread is a real Antigravity conversation, so it can also be continued with `agy --resume <id>`, and conversations you started in `agy` show up in Burrow.

**Status: experimental, tested against Antigravity CLI 1.6.1** (new sessions, permission and question cards, transcript, live model and effort changes, resume, Burrow's MCP tools, branches from any turn, checkpoints, bring-back, mirroring, naming). Branching needs 1.5.23+ (ACP `session/fork`); branching from an earlier turn needs 1.5.28+ (`_meta.jetbrains.air.fork`). On older versions it is refused with a message saying so.

## Setup

1. Install the CLI and sign in once:

   ```bash
   curl -fsSL https://antigravity.google/cli/install.sh | bash   # puts agy in ~/.local/bin
   agy                                                           # sign in, then quit
   ```

   On a machine without a browser, `agy acp --login` prints a link and reads the code back.

2. Check what Burrow found:

   ```bash
   burrowd doctor
   ```

3. If `agy` isn't on the daemon's PATH or in `~/.local/bin`, point `~/.local/share/burrow/config.toml` at it:

   ```toml
   [antigravity]
   bin = "/path/to/agy"   # BURROW_AGY_BIN or --agy-bin win over this
   # enabled = false      # turns the backend off (also: burrowd serve --no-antigravity)
   ```

4. In Burrow, pick the agent per new session with the agent pill in the composer, or make Antigravity the default in Settings ("Agent for new sessions"). Settings also has "Antigravity permissions" and "Antigravity model". The pill and settings only appear when the daemon has the backend (`Snapshot.features` lists `antigravity`), which needs `agy` installed.

## How it works

`burrow-adapter/src/antigravity/` drives `agy acp` over the [Agent Client Protocol](https://agentclientprotocol.com) (JSON-RPC 2.0 on stdio), one process per active thread, like the Copilot adapter.

| Burrow | Antigravity |
|---|---|
| New session | `session/new`; the CLI picks the conversation id, which reaches the daemon as `SessionIdAssigned`. |
| Resume | `session/load`. Its replay of the history is skipped. |
| Branch, checkpoint, bring-back | `session/fork` (CLI 1.5.23+; 1.5.21 has none). On CLI 1.5.28+, Burrow passes `_meta.jetbrains.air.fork` with the step-keyed `messageId` (`step-<n>`) so a branch or checkpoint can start after **any** finished turn (not just the last); on 1.5.23–1.5.27, earlier turns are refused with a message saying so. The fork's log holds only its own steps, numbered on from the fork point, so a branch shows its own turns (the fork point isn't in its log; Burrow falls back to the turns since the branch was made). Bring-back's throwaway fork is deleted when its process exits. |
| Send / turn end | `session/prompt`; its response (`stopReason`) ends the turn. A turn agy fails itself (a used-up quota, HTTP 429) still ends with `end_turn`, after a reply chunk `\n⚠ <message>\n` the log doesn't keep: a turn ending on that notice is shown as an error with its message. Images go as ACP image blocks when the CLI says it takes them, else as paths. |
| Streaming | `agent_message_chunk` and `agent_thought_chunk` where the CLI sends them; thinking shows from the log either way. They carry no ids the log keeps, so live blocks are `agy-live-N` and are cleared once the turn's records arrive. |
| Interrupt | `session/cancel`; waiting permission requests and question forms are answered "cancelled". |
| Permission prompts | `session/request_permission` → Burrow's permission card (allow once / reject once). The card shows the call it belongs to, its arguments mapped to Burrow's names (`tools.rs`: `run_command`'s `CommandLine` → `command`, `TargetFile` → `path`, ...). Before 1.6, fixed-choice questions came as permission requests (`interaction_` call ids); those are declined. |
| Questions | `initialize` advertises `elicitation.form`, so `ask_question` arrives as `elicitation/create` (`q1` / `q1_other`, ...; one choice is `oneOf`, several `items.anyOf`, a write-in is `qN_other`). The shared `acp_form.rs` turns it into Burrow's questions card and the answers into `accept` with the chosen option ids (a typed answer goes in `qN_other`); Skip is `decline`. Other elicitations (URL mode) are declined. The request shape was checked live on 1.6.1. |
| Context use | The ACP `usage_update` (`used`, `size`) after each turn (1.6.1; the `used: 0` one a new session starts with is skipped). From the log: the last `PLANNER_RESPONSE` step's `input_tokens + cache_read_tokens + output_tokens`. The log has no window, so after a daemon restart the meter shows the count alone until the next turn. |
| Steering (a queued reply's "Send now") | A second `session/prompt` while one runs: agy takes the message in at the turn's next step, answers the first prompt at once (`end_turn`) and the second when the turn ends. Burrow ends the turn on the second answer only. Verified live on 1.6.1. An agy whose second prompt cancels the first instead would just run the message after the cut turn. |
| Permission mode | The session mode (`session/set_mode`), setting `antigravity_permission_mode`: **Antigravity's default** sets nothing; **Ask** (`default`), **Accept edits** (`accept-edits`), **Auto** (`auto`), **Plan** (`plan`). A mode the CLI doesn't advertise is reported and skipped. It changes live from the composer's model picker (verified on 1.5.25: the next turn asks, or doesn't, as the new mode has it); the CLI's `current_mode_update` becomes the thread's mode; back to Antigravity's default restarts the process. |
| Model | The `model` config option when the conversation has one, else `session/set_model`. |
| Effort | The `thought_level` config option (Low, Medium, High, Extra high). |
| Tree MCP tools | Passed as ACP `mcpServers` (stdio) in `session/new`, `load` and `fork`. The CLI asks permission for MCP tools even in Auto. |
| Uploads | ACP `additionalDirectories`. |
| Transcript | `transcript.rs` parses `~/.gemini/antigravity-cli/brain/<id>/.system_generated/logs/transcript_full.jsonl`: `USER_INPUT` steps (the text inside `<USER_REQUEST>`), `PLANNER_RESPONSE` steps (thinking, reply, tool calls) and tool result steps (`GENERIC`, `ASK_QUESTION`, `INVOKE_SUBAGENT`, ..., in order). Records are keyed by step: `s<n>`, `s<n>:think`, `s<n>:t<k>`. |
| Subagents | `invoke_subagent` makes a conversation of its own; ACP shows only the call. When the call completes, the subagents in `brain/<parent>/.system_generated/subagents/<id>.json` become tasks (the conversation id as task id, the role as name); one ends when its report (a `SYSTEM_MESSAGE` with `sender=<id>`) is in the parent's log, at the latest when the turn ends. Verified on 1.6.1. |
| Subagent trace | The subagent's own conversation log (without its prompt, which isn't in it). |
| Thread naming | `agy -p <prompt> --output-format json --model gemini-4-neon --effort low` in a temp folder; the conversation this makes is deleted right after. |
| Deleting | `agy conversations clean --yes <id>` removes `conversations/<id>.db` but leaves `brain/<id>`, so Burrow removes that too. |
| Plan (SPEC §6.8g) | agy's `update_steps` tool (`steps: [{title, status}]`, status `pending`, `in_progress`, `done`): from the `tool_call` as it is announced, and from the log's last call. agy 1.6.1 sends no ACP `plan` update (handled if it does). Verified live on 1.6.1. |
| Mirroring | Conversations with a log under `brain/` and a `conversations/<id>.db` are listed; their folders come from the CLI's `session/list` (one short `agy acp` run, repeated at most once a minute while one is unknown). The log folder is watched like `~/.claude/projects`. |

## Limits

- **Editing a sent prompt** makes a checkpoint branch at the turn before it (Antigravity has no ACP rewind), which requires CLI 1.5.28+ for prompts before the last turn.
- **Deny messages and edited input** don't reach the agent: ACP answers a permission request with an option only.
- **Ultracode** is Claude Code's; refused on Antigravity threads.
- **Model list.** The pickers offer the base ids the `model` config option lists (1.5.21 to 1.5.25) (Gemini 4 Neon/Carbon/Hydrogen, the Gemini Pro orchestrators, Claude Opus/Sonnet 5.5; `view::ANTIGRAVITY_MODELS`, mirrored in `web/model.js`); "Antigravity's default" follows the account.
- **Subagents have no live progress** (the files are read when the call completes and when the turn ends) and can't be stopped alone.
- **No images from tool results** in the transcript yet (the log's `media` entries are ignored).

`RUST_LOG=burrow_adapter=debug burrowd serve` logs the CLI's stderr.

## Tests

- `cargo test -p burrow-adapter antigravity`: the log parser, tool mapping, ACP translation, permission and fork rules (no CLI needed).
- `BURROW_REAL_AGY=1 cargo test -p burrow-adapter --test live_antigravity -- --nocapture`: against the signed-in `agy` (a few cheap turns on `gemini-4-neon`, or `BURROW_AGY_SMOKE_MODEL`): permission card, transcript, model and effort, resume, a client MCP tool, branching (or its refusal), naming, listing. It deletes the conversations it made.
- `cd crates/burrowd/web && node --test tests/`: the web client's agent list, labels and modes.
