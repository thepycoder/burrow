# Google Antigravity backend

Burrow can run a thread on the **Google Antigravity CLI** (`agy`) instead of Claude Code. Each thread is a real Antigravity conversation, so it can also be continued with `agy --resume <id>`, and conversations you started in `agy` show up in Burrow.

**Status: written against Antigravity CLI 1.5.x's documentation and the Antigravity 2.0 app's logs (2.37), not yet run against a real `agy`.** The transcript parser was checked against real conversation logs from the Antigravity 2.0 app, which runs the same engine. The ACP side follows the CLI's documented `agy acp` server. Expect details to need fixing on first contact (see "What to check first").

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
| Branch, checkpoint, bring-back | `session/fork` (CLI 1.5.23+), which copies the whole conversation. A branch can therefore only start in the conversation's **last turn**; an earlier passage is refused with a message saying so. Bring-back's throwaway fork is deleted (its `brain/<id>` and `conversations/<id>.db`) when its process exits. |
| Send / turn end | `session/prompt`; its response (`stopReason`) ends the turn. Images go as ACP image blocks when the CLI says it takes them, else as paths. |
| Streaming | `agent_message_chunk` / `agent_thought_chunk`. They carry no ids the log keeps, so live blocks are `agy-live-N` and are cleared once the turn's records arrive. |
| Interrupt | `session/cancel`; waiting permission requests are answered "cancelled". |
| Permission prompts | `session/request_permission` → Burrow's permission card (allow once / reject once). The card shows the call it belongs to, its arguments mapped to Burrow's names (`tools.rs`: `run_command`'s `CommandLine` → `command`, `TargetFile` → `path`, ...). Fixed-choice questions (`interaction_` call ids) are declined, so the agent asks in its reply. |
| Permission mode | The session mode (`session/set_mode`), setting `antigravity_permission_mode`: **Antigravity's default** sets nothing; **Ask** (`default`), **Accept edits** (`accept-edits`), **Auto** (`auto`), **Plan** (`plan`). A mode the CLI doesn't advertise is reported and skipped. |
| Model | The `model` config option when the conversation has one, else `session/set_model`. |
| Effort | The `thought_level` config option (Low, Medium, High, Extra high). |
| Tree MCP tools | Passed as ACP `mcpServers` (stdio) in `session/new`, `load` and `fork`. |
| Uploads | ACP `additionalDirectories`. |
| Transcript | `transcript.rs` parses `~/.gemini/antigravity-cli/brain/<id>/.system_generated/logs/transcript_full.jsonl`: `USER_INPUT` steps (the text inside `<USER_REQUEST>`), `PLANNER_RESPONSE` steps (thinking, reply, tool calls) and `GENERIC` steps (the calls' results, in order). Records are keyed by step: `s<n>`, `s<n>:think`, `s<n>:t<k>`. |
| Mirroring | Conversations with a log under `brain/` are listed; their folders come from the CLI's `session/list` (one short `agy acp` run, repeated at most once a minute while one is unknown). The log folder is watched like `~/.claude/projects`. |

## Limits

- **Branches from earlier turns** aren't possible (see above). Editing a sent prompt makes a branch, which hits the same limit except on the last prompt.
- **Deny messages and edited input** don't reach the agent: ACP answers a permission request with an option only.
- **No questions form** (as for Copilot).
- **Ultracode** is Claude Code's; refused on Antigravity threads.
- **Model list.** The pickers offer three ids seen working (`view::ANTIGRAVITY_MODELS`, mirrored in `web/model.js`); "Antigravity's default" follows the account. The CLI's own catalog (`agy models`) may differ.
- **No thread naming by Antigravity's small model** yet: threads keep their first-message names.
- **No images from tool results** in the transcript yet (the log's `media` entries are ignored).

## What to check first

When this first meets a real `agy` (`RUST_LOG=burrow_adapter=debug burrowd serve` logs the CLI's stderr):

1. `agy acp --help` works and `burrowd doctor` reports a version ≥ 1.5.23.
2. A new session gets an id and the first turn streams; the log appears under `~/.gemini/antigravity-cli/brain/<id>/` (that path is inferred from the 2.0 app's `~/.gemini/antigravity/brain/`).
3. Tool calls get sensible names and summaries (`raw_tool_name`, `tools::normalize`), and permission cards show the command or path.
4. The mode ids (`default`, `accept-edits`, `auto`, `plan`) match what `session/new` advertises in `modes.availableModes`, and `thought_level` / `model` are among its `configOptions`.
5. `session/fork` gives a conversation whose log holds the parent's steps.

## Tests

- `cargo test -p burrow-adapter antigravity`: the log parser, tool mapping, ACP translation, permission and fork rules (no CLI needed).
- `cd crates/burrowd/web && node --test tests/`: the web client's agent list, labels and modes.
