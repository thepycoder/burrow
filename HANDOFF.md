# Handoff: state of the build (2026-12-01)

Written by a cloud session with no screen, GPU or Claude login, for whoever continues the work on a laptop (most likely the UI). Read [SPEC.md](SPEC.md) first. Then read [M0-CHECKLIST.md](M0-CHECKLIST.md) (checks that need your hardware or login) and [docs/RUNE-NOTES.md](docs/RUNE-NOTES.md) (a Rune API study with file:line references).

## Summary

- **M1 is done.** The daemon, the Claude adapter, fake-claude and the debug client all work, with tests. They were also verified against the real `claude` 2.1.333 binary, talking to a local mock of the Messages API.
- **M3's MCP tree tools are done.** The real `claude` loads them.
- **M2 (the v1 UI) is a working skeleton on Rune.**
  - Done: the three-pane layout, Markdown with per-state highlights, drag selection → source offsets → Branch / Explain this → Fork, cards, permission prompts, the composer, and the native connection.
  - All UI logic lives in the toolkit-free `burrow-client` crate, so most remaining UI work is view code.
- **M0 checks 5 and 6 need your machine and login.** M0 checks 1–4 passed headlessly, with screenshots.

![demo scene](docs/screenshots/m0-demo-dark.png)

## Layout

| Crate | What | Tests |
|---|---|---|
| `burrow-protocol` | Wire types (SPEC §8), the colour palette and assignment rules (§6.4), and the fork-prompt format (§5.4). serde only, so it builds for wasm. | 10 |
| `burrow-adapter` | `AgentAdapter` trait plus the Claude implementation: the `claude -p` stream-json driver (start, resume, fork, permissions over stdio, interrupt), a JSONL transcript parser, and the fork-point rules of §5.3. | 20 unit + 3 live |
| `fake-claude` | Test double for the CLI, modelled on observed 2.1.333 behaviour. Prompt directives `[[long]] [[slow]] [[tool:CMD]] [[question]] [[thinking]] [[reply:…]] [[error]] [[crash]]`. | via others |
| `burrowd` | Daemon. SQLite tree store, thread manager, WebSocket API, `burrowd mcp`, `doctor`, `token --qr`. | 5 unit + 10 integration (+1 real-claude) |
| `burrow-client` | UI-agnostic model and logic (details below). No I/O; builds for wasm. | 24 |
| `burrow-debug` | Terminal client: `tree`, `new`, `send`, `show`, `fork`, `allow`/`deny`, `bring-back`, `import`, `watch`, … | manual e2e |
| `burrow-ui` | Rune app, in **its own workspace** (Rune pins Rust 1.99.1 and needs `[patch.crates-io]`). The native build runs; `cargo build --lib --target wasm32-unknown-unknown` compiles. | 3 headless |
| `tools/mock-anthropic` | Messages API mock for driving the real `claude` without a login. | — |

`burrow-client` covers:

- **Reducer:** merges streaming blocks into their records once they arrive.
- **`view::*`:** trees, Active rows, breadcrumb, highlight styles and paint, right-bar cards, right-bar scroll sync maths, window title, unread counts.
- **`selection`:** validates a selection (overlap, unanchorable text) and builds the Fork request.
- **`locate`:** maps a rendered-text selection back to Markdown source offsets.
- **`nav`:** Up, open from Active, return-to-parent.

```bash
cargo test
```

Runs everything except the UI: 73 tests, about 10 s, using fake-claude. Two of them are the real-`claude` smoke tests, which skip unless `BURROW_REAL_CLAUDE` is set.

```bash
cd crates/burrow-ui && cargo test
```

Runs the headless Rune tests. No GPU needed.

```bash
cargo clippy --workspace --all-targets
```

This is clean.

## Running it

```bash
scripts/dev-daemon.sh
```

Starts `burrowd` on 127.0.0.1:7979 against fake-claude, in /tmp/burrow-dev. Then:

```bash
export BURROW_DATA_DIR=/tmp/burrow-dev/data
```

```bash
cargo run -p burrow-debug -- --addr 127.0.0.1:7979 new /tmp/burrow-dev/work "Review [[long]]" --mode auto
```

```bash
cargo run -p burrow-debug -- --addr 127.0.0.1:7979 tree
```

```bash
cd crates/burrow-ui && cargo run -- --addr 127.0.0.1:7979
```

```bash
cd crates/burrow-ui && cargo run -- --demo
```

`--demo` shows canned content with every highlight state and needs no daemon.

```bash
cd crates/burrow-ui && VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json cargo run -- --snap out.png --scene demo --settle
```

Takes a headless screenshot.

For real use:

```bash
cargo run -p burrowd -- serve
```

This uses your `claude` and `~/.claude`, and prints the token on first run. `burrowd token --qr` shows the token as a QR code for the phone.

## How the backend behaves (things the UI relies on)

**Threads.** Each thread is a real Claude Code session, created with a pre-assigned `--session-id`. Forks run `--resume <parent> --fork-session --resume-session-at <last record of the anchored turn> --session-id <new>`. The first message is `> quote\n\nquestion`.

**What a thread shows.** A fork's view shows only what comes **after** its fork point. The daemon strips the quote from the fork's first prompt and sets `is_fork_prompt`; the UI pins the quote above the conversation instead.

**Cut point.** It is fixed when the user clicks Branch. If the anchored turn is the parent's *running* turn, the child starts in `running` with `anchor.fork_at_uuid = null`. The daemon launches it when the parent's turn ends. A message sent to a busy thread is held until the turn ends; nothing is queued into a running turn.

**Anchors.** `start`/`end` are byte offsets into `Message.markdown` exactly as the daemon sends it. The daemon re-checks the quote against its own copy, rejects overlaps (`ErrorCode::Overlap` plus the existing child's id, which the UI should flash) and rejects unanchorable text: thinking, tool output, text before a `/compact`, and messages sent mid-turn.

**Streaming.**
- `Delta { live_id = "<api msg id>#<block index>" }` carries the text of a block that is still streaming.
- `MessageComplete` marks a block done.
- `MessagesAppended` delivers the finished records; each carries `api_id`/`block_index`, so `burrow-client` swaps the live block for the record.
- `TurnComplete` arrives after the turn's last record.

**Ordering.** `seq` is per connection. Events a request causes arrive before its `Ack`.

**Colours and read state.**
- A thread gets its colour when it first goes running → idle. Siblings and the parent are avoided, and the least-used colour in the tree is preferred.
- `unread` is set when a turn ends.
- The UI sends `MarkRead` when it opens a thread; `nav::Target.requests` already includes it.

**Other behaviour.**
- **Interrupts** end the turn without an error state.
- **Crashes and API errors** move the thread to `error`, with `Thread.error` set.
- **Idle processes** are reaped after `idle_timeout_secs` (default 300) and resumed on the next message.
- **Bring-back** runs a throwaway fork of the child with `--no-session-persistence` and the prompt `BRING_BACK_PROMPT`. The result arrives as `BringBackReady { parent, chip }`.
- **Watching.** The daemon watches `~/.claude/projects`, so sessions continued in `claude --resume` refresh live.

## Deviations from SPEC

- `anchor.fork_at_uuid` is nullable (§4 says NOT NULL): it is null while a fork waits for its parent's turn.
- `Thread` on the wire carries derived fields: `anchor`, `question`, `last_answer_line`, `pending`, `error`. They save the UI a transcript read for cards and rows.
- Protocol additions:
  - client: `CloseThread`, `SetTitle`, `Hello`;
  - server: `MessagesAppended`, `TurnComplete`, `Importable`, `Settings`, `Ack`;
  - `Error` carries `code` and `thread`.
- `seq` is per connection, not global. There is no replay in v1, so a global sequence bought nothing and was racy.
- No `CLAUDE_CODE_ENTRYPOINT` is set by default; records say `sdk-cli`. Whether the sessions list in `claude --resume` is M0-CHECKLIST 6b. `BURROW_CLAUDE_ENTRYPOINT` overrides it.
- A transcript's display unit is one **record**, i.e. one content block. A selection that crosses two assistant text blocks is not one anchor. In practice a reply's prose is a single text block.

## UI: what's next, in order

**Done in the skeleton** (`crates/burrow-ui/src/{lib.rs,ui.rs,conn.rs}`):
- layout;
- Active rows (opens the *parent* at the highlight);
- trees;
- breadcrumb with Up and an unread count;
- pinned quote in branches;
- Markdown per message with per-state highlights and flash;
- drag selection → `locate` → `selection::check` → floating Branch / Explain this (`keeps_text_selection`);
- branch composer → Fork → return to parent;
- permission card (Allow / Deny);
- Interrupt;
- bring-back chips → composer;
- right-bar cards → open child;
- native WebSocket with reconnect.

**To do** (SPEC section in brackets; `TODO(UI)` markers in the code):

1. **Highlight click → open child (§6.3).** Wrap the message in `.on_press_tx`, then:
   1. `tx.press_point()`;
   2. `tx.element_at(..)` and `tx.text_offset_at(..)` (RUNE-NOTES §3.6);
   3. map the offset with `locate` (or snap to `view::highlight_at`).

   The cards already navigate.
2. **Live smoke test against the daemon.** `conn.rs` compiles but has never run against a window. Check that streaming deltas render (live blocks use `.streaming(true)`) and that `stick_bottom` scrolling behaves.
3. **Running pulse and unread dot (§6.3).** Pulse via `tx.wake_after` plus alpha, or a looping overlay at `cx.layout(highlight_key)`. The dot is an absolute element at the end of the highlight's last line box. `HighlightPaint.pulse` and `HighlightStyle.dot` are already computed.
4. **Split vs full child (§6.1).** `nav::Target.split_parent` is already set; render the parent pane to the left of the child.
5. **Right-bar scroll sync (§6.6).** The maths is `view::right_bar_offset`; RUNE-NOTES §4 lists two ways to wire it.
6. **Trees collapsed by default** with a disclosure toggle; pulsing or ring markers (§6.5).
7. **New session:** directory picker from `ListImportable` cwds, then `NewSession`.
8. **Import browser** (`ListImportable` / `Import`).
9. **Settings page** (`GetSettings` / `SetSetting`); theme should follow `cx.system_dark()`.
10. **Cues (§6.7):** window title `view::window_title`; optional sound on `Cue::Finished` / `Cue::NeedsInput` when the thread isn't focused.
11. **AskUserQuestion form:** `PermissionRequest.is_question`. Answer with `updated_input` containing `answers`; check the real CLI's expected shape.
12. **Re-roll colour, rename:** `RerollColor`, `SetTitle`.
13. **Web transport.** `web_sys::WebSocket` (RUNE-NOTES §2), token from the page URL `?token=`. Serve from `burrowd serve --web-root`. The wasm32 lib already compiles (`RUSTFLAGS='-C link-arg=-zstack-size=2097152 --cfg getrandom_backend="wasm_js"'`); only the transport and a `wasm_bindgen(start)` that attaches it are missing.
14. **Mobile (§6.10):** drawer instead of sidebars; long-press selection.
15. **A11y and polish:** Rune warns in debug builds about unlabelled controls.

**Selection mapping** (`burrow_client::locate`) aligns the toolkit's rendered selection text against a pulldown-cmark projection of the source. It ignores whitespace and Rune's inline-code padding, and handles inline markup, lists, code and tables. When the selected text occurs more than once, it uses the top-level block index from Rune's element path (`b{i}`) as a hint. If you meet a case it gets wrong, add a unit test in `locate.rs`. The headless test in `crates/burrow-ui/tests/headless.rs` shows how to drive a real drag.

## Backend: known gaps

- **No thread deletion or archiving.** Not in v1 spec, but trees will pile up.
- **No sidechain (subagent) display.** Hidden by design.
- **No `/compact` handling while live.** Pre-compact text is marked unanchorable from the JSONL; untested against a real compaction.
- **Mid-turn queued messages** (`queue-operation`/`queued_command`) are parsed, but Burrow never creates them itself.
- **The transcript is re-parsed in full on every refresh.** That's fine for normal sessions; make it incremental if huge sessions get slow.
- **Bring-back's summary prompt is a first draft:** `burrowd/src/core.rs` `BRING_BACK_PROMPT`.
- **MCP server:** read-only, stdio, scoped to the thread's own tree.
