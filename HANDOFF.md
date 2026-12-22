# Handoff: state of the build (2026-12-02, laptop session)

The first version (M0–M2, plus M3's MCP tools and web transport) is feature-complete on the desktop. A cloud session built the backend and a UI skeleton; a laptop session (with a screen and a Claude login) finished the UI, ran the M0 checks that needed hardware, and added checkpoint branches (SPEC D13, §6.2b). Read [SPEC.md](SPEC.md) first, then [M0-CHECKLIST.md](M0-CHECKLIST.md) for what is still open, and [docs/RUNE-NOTES.md](docs/RUNE-NOTES.md) when touching the UI.

## Summary

- **M1 (daemon + Claude adapter) is done**, with tests. It was verified against the real `claude` (2.1.331 on the laptop, 2.1.333 in the cloud), both through the mock Messages API and with a real login (haiku).
- **M2 (the v1 UI) is done** on Rune: every item of SPEC §6 except mobile polish (details under "UI" below). The window runs natively on Wayland (KDE Plasma).
- **Mirroring Claude Code (new, D14).** Every Claude Code session shows in Burrow as a tree, grouped by project, and stays in sync (new sessions, titles, recency, and open transcripts live), so switching between Claude Code and Burrow is instant. See the performance measurements below.
- **Look and feel (new).** A warm, layered theme (`ui/theme.rs`): darker sidebars, lighter cards and inputs, soft text tones, one orange accent from the app icon for primary actions. An icon set (`ui/icons.rs`), serif replies (setting), a Claude-style composer with attachments and a model picker, and tool calls folded into collapsible activity blocks.
- **Checkpoint branches (new, D13).** Fork from the end of a turn without a highlight, keeping the parent as it is. This works in the protocol, store, daemon, debug client and UI.
- **Phone web client (new).** `burrowd` serves a small HTML/CSS/JS client at `/` (no framework, no build step, ~131 KB, ~43 KB gzipped), with Markdown rendered to HTML on the daemon so selections map to exact source offsets. See "Phone web client" below.
- **Voice dictation (new).** A mic in the desktop composer and in the phone client. The daemon sends the recording to an OpenAI-compatible speech-to-text API (OpenAI or Mistral by default). See "Dictation" below.
- **M3:** the MCP tree tools are done. The Rune web transport is written but not compiled for wasm (no `wasm32` target on the laptop); the phone client above makes it optional.
- **M0:** checks 1–5 (desktop) and 6a passed on the laptop. 6b (whether Burrow sessions show in `claude --resume` and the desktop app) and 5b (phone) need you.

![v1 demo scene](docs/screenshots/v1-demo-dark.png)

## Performance

Measurements compare the pre-optimization commit `33255f1` with the reviewed
speedups at `971607e`. Results are from three alternating runs per build on the
same machine.

- On a copy of 232 sessions with fake-claude and the database on tmpfs, cold
  mirroring went from about 1.33 s to 0.15 s. Settled daemon RSS after a cold
  start fell from 51 MB to 18 MB. Mirroring on warm restart took about 14 ms
  with the saved summaries.
- During the 75 s replay of a growing session with its transcript open,
  the daemon sent about 60 KB per run, down from 4.5–6.4 MB. It sent zero
  full transcript replacements in those runs.
- In headless Chromium at a phone viewport and 4× CPU throttling, drawing the
  first transcript took 653–672 ms, down from 1,827–1,910 ms.
- The headless desktop replay used a 1,451-message conversation. A view commit
  triggered by an unrelated thread update fell from 47.0 million to 13.4 million
  instructions. A streaming commit fell from 61.9 million to 25.1 million
  instructions at 60 updates per virtual second. Typing fell from 47.8 million
  to 11.4 million instructions per key. A running child caused 38 view commits
  over five virtual seconds, down from 300. First-open timing varied between
  runs, with overlapping ranges of 68–88 ms before and 67–81 ms after.
- In the desktop app under headless Wayland, a loopback server replayed the same
  transcript and streamed at 25 updates per second. Median app CPU during
  focused streaming fell from 30.7% to 14.7% of one core. While a child thread
  was running, CPU fell from 54.3% to 5.0% and redraws fell from 62 to 15 per
  second. Idle RSS rose from about 121 MiB to 123 MiB in this compositor test.
  The WebSocket threads made zero voluntary context switches per second in
  the idle samples, down from about 47 before.
- After browsing 20 conversations and switching to an empty one, the desktop
  retained four transcripts, down from 21. The estimated retained transcript
  data fell from 6.5 MB to 0.7 MB. Whole-process RSS in this replay stayed
  close to 120 MiB on both builds.

## GitHub Copilot backend (2026-12-02)

Threads can run on the GitHub Copilot CLI instead of Claude Code (SPEC D15). Everything is in [docs/COPILOT.md](docs/COPILOT.md): setup, how each Burrow feature maps onto ACP, the limits, and the tests (`BURROW_REAL_COPILOT=1` runs the adapter against the real CLI).

- Adapter: `burrow-adapter/src/copilot/` (`acp.rs` driver, `events.rs` parser, `fork.rs` fork writer, `mod.rs` store and launch). `claude::incremental::IncrementalReader` is generic over a `LineFeed` now, so both parsers read session files incrementally.
- Daemon: `Daemon::agent(backend)` picks the adapter per thread. `DaemonConfig::copilot` is `None` except in `burrowd serve` (`--copilot-bin`, `--no-copilot`, `[copilot]` in config.toml), so tests never read `~/.copilot`. Copilot sessions are mirrored and watched like Claude's.
- Protocol: `NewSession.backend`, `features::COPILOT`, settings `default_backend` and `copilot_default_model`, `backends::{label, resume_command}`.
- UIs: a Claude/Copilot pill on a new session's composer, Copilot's models in the pickers (`view::COPILOT_MODELS`, mirrored in `web/model.js`), Settings rows, no Ultracode for Copilot threads, `copilot --resume` in "copy resume command".

## Codex backend (2026-12-02)

Threads can also run on OpenAI's Codex CLI (SPEC D17). Everything is in [docs/CODEX.md](docs/CODEX.md): setup, how each Burrow feature maps onto `codex app-server`, the rollout format, the limits, and the tests (`BURROW_REAL_CODEX=1` runs the adapter against the real CLI).

- Adapter: `burrow-adapter/src/codex/` (`app_server.rs` driver, `rollout.rs` parser, `mod.rs` store index, `history_base` joins and launch). Forks, edits in place and bring-back's throwaway fork are Codex's own `thread/fork` (`lastTurnId`, `ephemeral`) and `thread/revert`.
- Daemon: `DaemonConfig::codex` is `None` except in `burrowd serve` (`--codex-bin`, `--no-codex`, `[codex]` in config.toml). `backends::{can_rewind, assigns_session_ids, efforts, model_setting}` replace the Claude/Copilot special cases; `EditMessage` works on Codex threads.
- Protocol: `features::CODEX`, `backends::CODEX`, settings `codex_default_model` and `codex_permission_mode`.
- UIs: the composer's agent pill steps through the agents the daemon offers, Codex's models in the pickers (`view::CODEX_MODELS`, mirrored in `web/model.js`), the Ultra effort for Codex threads, Settings rows, `codex resume` in "copy resume command".

## Layout

| Crate | What | Tests |
|---|---|---|
| `burrow-protocol` | Wire types (SPEC §8), the colour palette and assignment rules (§6.4), and the fork-prompt format (§5.4). serde only, so it builds for wasm. | 13 |
| `burrow-adapter` | `AgentAdapter` trait plus the Claude implementation: the `claude -p` stream-json driver (start, resume, fork, permissions over stdio, interrupt), a JSONL transcript parser, and the fork-point rules of §5.3. | 46 unit + 4 live |
| `fake-claude` | Test double for the CLI, modelled on observed 2.1.333 behaviour. Prompt directives `[[long]] [[slow]] [[tool:CMD]] [[question]] [[thinking]] [[reply:…]] [[error]] [[crash]]`. | via others |
| `burrowd` | Daemon. SQLite tree store (with an idempotent migration), thread manager, WebSocket API, the phone client (`web/`, `src/web.rs`, `src/html.rs`), dictation (`src/dictation.rs`), `burrowd mcp`, `doctor`, `token --qr`. | 47 unit + 42 integration |
| `burrow-client` | UI-agnostic model and logic (details below). No I/O; builds for wasm. | 37 |
| `burrow-debug` | Terminal client: `tree`, `new`, `send`, `show`, `fork`, `checkpoint`, `allow`/`deny`, `bring-back`, `import`, `watch`, `upload`, `transcribe`, … | manual e2e |
| `burrow-ui` | Rune app, in **its own workspace** (Rune pins Rust 1.99.1 and needs `[patch.crates-io]`; it also builds with Arch's system Rust 1.100). Native window, web transport (`src/web.rs`, wasm only), synthesized cue sound (`src/chime.rs`), dictation recorder (`src/dictation.rs`). | 5 unit + 3 connection + 55 headless |
| `tools/mock-anthropic` | Messages API mock for driving the real `claude` without a login. | — |

`burrow-client` covers:

- **Reducer:** merges streaming blocks into their records once they arrive.
- **`view::*`:** trees, projects (grouping, scratch chats, name clashes), search, Active rows, labels, breadcrumb, highlight styles and paint, checkpoint branch points, right-bar cards, right-bar scroll sync maths, window title, unread counts.
- **`selection`:** validates a selection (overlap, unanchorable text) and builds the Fork request.
- **`locate`:** maps a rendered-text selection (or a click point) back to Markdown source offsets.
- **`nav`:** Up, open from Active, return-to-parent.

```bash
cargo test
```

Runs the root Rust workspace tests, using fake-claude. Two of them are the real-`claude` smoke tests, which skip unless `BURROW_REAL_CLAUDE` is set.

Cargo 1.9x moved test binaries out of `target/<profile>/deps/`; `burrow_adapter::testing::fake_claude_bin` now asks cargo for the fake-claude path (`--message-format=json`) instead of guessing it.

```bash
cd crates/burrow-ui && cargo test
```

Runs the headless Rune tests: selection → Fork, overlap flash, highlight click → open, checkpoint from the composer, checkpoint chips, the AskUserQuestion form, tree disclosure, the phone layout, right-bar scroll sync, and the dictation mic (with a fake recorder). No GPU needed.

```bash
cargo clippy --workspace --all-targets
```

This is clean, in both workspaces (`cd crates/burrow-ui && cargo clippy --all-targets`).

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

Takes a headless screenshot. Scenes: `demo`, `demo-split`.

```bash
cd crates/burrow-ui && BURROW_DATA_DIR=/tmp/burrow-dev/data cargo run -- --addr 127.0.0.1:7979 --live --realtime --at 3 --settle --snap out.png
```

`--live` keeps the daemon connection on under Rune's tooling, so this screenshots the real app against a running daemon. Add `--script s.json` to drive it: Rune input scripts take element keys, e.g. `[{"t": 1.5, "type": "click", "key": "checkpoint", "wait_s": 3}, {"t": 2, "type": "type", "text": "next"}, {"t": 3, "type": "key", "name": "Enter"}]`. Useful keys: `hl-<child id>` (a highlight or checkpoint chip), `card-<child id>`, `checkpoint`, `send`, `new-session`, `dir-<cwd>`, `import`, `settings`, `toggle-<tree id>`, `q<i>-<label>`, `q-submit`, `up`, `bring-back`.

For real use on Linux, `scripts/install-desktop.sh` installs release builds and a desktop launcher (see README). The launcher, `scripts/burrow`, starts `burrowd serve` detached if nothing listens on the configured address, then opens `burrow-ui`. The window's Wayland app id is `burrow`, matching `burrow.desktop`.

Or by hand:

```bash
cargo run -p burrowd -- serve
```

This uses your `claude` and `~/.claude`, and prints the token on first run. `burrowd token --qr` shows the link as a QR code for the phone (see "Phone web client").

## How the backend behaves (things the UI relies on)

**Threads.** Each thread is a real Claude Code session, created with a pre-assigned `--session-id`. Forks run `--resume <parent> --fork-session --resume-session-at <last record of the anchored turn> --session-id <new>`. The first message is `> quote\n\nquestion`.

**What a thread shows.** A fork's view shows only what comes **after** its fork point. The daemon strips the quote from the fork's first prompt and sets `is_fork_prompt`; the UI pins the quote above the conversation instead.

**Cut point.** It is fixed when the user clicks Branch. If the anchored turn is the parent's *running* turn, the child starts in `running` with `anchor.fork_at_uuid = null`. The daemon launches it when the parent's turn ends. A message sent to a busy thread is held until the turn ends; nothing is queued into a running turn.

**Checkpoints.** `Checkpoint { parent, at, text }` forks at the end of the turn of `at` (default: the latest text message). The anchor has `checkpoint = true`, offsets 0 and no quote; the first message is the question as typed, so nothing is stripped from the child's view. A checkpoint on a running parent waits for its turn to end, like a passage fork.

**Mirroring.** With `DaemonConfig::mirror_sessions` (default on) and the `mirror_sessions` setting (default `"true"`), `Daemon::sync_sessions` imports every Claude Code session with a prompt as an `imported` root. It runs at startup (in the background) and, debounced by 750 ms, after a write to a session file or a new project dir under `~/.claude/projects` (the watcher ignores opens and reads, Burrow's own included). It uses `ClaudeAdapter::scan_sessions` in `spawn_blocking`, whose per-file summaries are cached by path and used while the inode, size and mtime stay the same (not the device number, which can change across a reboot). Those summaries are also stored in burrow.db (`session_summary`; `Store::load_summaries`, `Store::apply_summary_changes`), so a restart reads only the session files that changed while burrowd was down; bump `burrow_adapter::claude::SUMMARY_FORMAT` when what a summary holds changes. Mirrored roots follow Claude Code's title (custom-title) unless renamed in Burrow (`State::synced_titles`), and their `updated_at`, but are never unread. The startup refresh and the watcher's full refresh skip mirrored roots unless a client has opened them. Sessions Burrow started are already threads and are never mirrored twice. A mirrored root whose session file is gone (Claude Code deletes sessions older than `cleanupPeriodDays`) is put in the Error state with a message saying so, and back to Idle if the file returns.

**Anchors.** `start`/`end` are byte offsets into `Message.markdown` exactly as the daemon sends it. The daemon re-checks the quote against its own copy, rejects overlaps (`ErrorCode::Overlap` plus the existing child's id, which the UI should flash) and rejects unanchorable text: thinking, tool output, text before a `/compact`, and messages sent mid-turn.

**Streaming.**
- `Delta { live_id = "<api msg id>#<block index>" }` carries the text of a block that is still streaming.
- `MessageComplete` marks a block done.
- `MessagesAppended` delivers the finished records; each carries `api_id`/`block_index`, so `burrow-client` swaps the live block for the record.
- `TranscriptTail` replaces a changed suffix of the transcript. `Streaming`
  follows a freshly opened transcript when a reply is in flight, so the client
  can resume drawing the reply with the text already received by burrowd.
- Transcript events are scoped to clients that opened that thread. The desktop
  and web clients close subscriptions when threads leave the view.
- The web client requests HTML with `html=1` at connection time and requests
  raw DEFLATE frames with `z=1` when the browser supports decoding them.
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
- **Model, effort and ultracode change a live `claude` without a restart.** `SetModel`, `SetEffort` and `SetUltracode` are sent to a running process as control requests: `set_model`, and one `apply_flag_settings` each for `effortLevel` and `ultracode` (`SessionControl::set_model` / `apply_settings`, request ids `burrow-opt-…`). Only what changed is sent.
  - An idle process gets them at once, a busy one when its turn ends. Held messages wait for claude's answer, or up to 30 s (`OPTION_ANSWER_TIMEOUT`).
  - Going back to "no model" restarts the process, because `set_model(null)` ignores the user's settings.
  - A refused model or effort change also restarts it, so the next message resumes with the new flags. A refused ultracode change is undone on the thread.
  - Refusals and timeouts reach clients as `Error { req: None, code: Backend, thread }`.
- **Ultracode** (Claude Code's standing multi-agent workflow mode) is per thread: `Thread.ultracode`, an `ultracode` column, `SetUltracode`, `NewSession.ultracode`.
  - Every launch passes `--settings {"ultracode":<bool>}`, so Burrow's switch wins over user and project settings.
  - Passage forks and checkpoints inherit it. Mirrored and imported threads, and bring-back's summary fork, never have it.
- **New sessions:** in `NewSession`, a missing `model`/`effort` means the Settings default, and `""` means Claude Code's own default.
- **Uploads** (for clients that don't share the daemon's disk):
  - `Upload { name, data }` carries standard base64, at most `MAX_UPLOAD_BYTES` (32 MiB) decoded. `crates/burrowd/src/uploads.rs` stores it at `<data_dir>/uploads/<ULID>/<cleaned name>`.
  - The answer is `Uploaded { req, name, path }`, to the requester only (no Ack).
  - Every spawned `claude` gets `--add-dir <data_dir>/uploads`, so it reads uploads without a permission prompt. Folders older than 30 days are deleted at start.
  - `/ws` accepts messages up to about 46.7 MiB (`WS_MAX_MESSAGE`). A larger one closes the connection, so clients check `MAX_UPLOAD_BYTES` first.
- **Watching.** The daemon watches `~/.claude/projects`, so sessions continued in `claude --resume` refresh live.
- **Features.** `Snapshot.features` lists what this daemon offers: `upload` always, `dictation` when a speech-to-text provider was found at start. Clients hide the matching buttons otherwise.
- **Slow requests** (`Upload`, `Transcribe`) run in their own task per connection and answer through it, so events keep flowing meanwhile.

**Phone web client.** Without `--web-root`, `burrowd` serves the embedded client from `crates/burrowd/web/` (`src/web.rs`; files are `include_bytes!`, so rebuild burrowd after editing them, and add new modules to `FILES`). Assets carry a weak ETag, `no-cache` and gzip (compressed once, on first request). `/palette.css` is generated from `burrow_protocol::palette` (`--c-<colour key>`, plus `--c-pending` and `--c-error`). The page needs no token; the WebSocket does. A plain `GET /ws` answers 401 for a wrong token, so the client can tell a refused token from a network problem.
- Modules: `app.js` (navigation, history, top bar, Branch bar, sheets, render flush), `model.js` (the burrow_client reducer and the view.rs derivations, **mirrored by hand**: update it when `view::transcript_items`, `edit_target`, `projects`, `active_rows`, `label` or `MODELS` change), `conn.js` (socket, backoff, heartbeat, `request()`), `conv.js` (panes, keyed reconciliation, live blocks, cards), `marks.js` (DOM position ↔ byte offset, highlight painting), `composer.js` (composer, model sheet, uploads, dictation), `drawer.js`, `util.js`.
- Fast iteration: put symlinks to `web/*` and a copy of `/palette.css` in a folder and run `burrowd serve --web-root <folder>`.
- Not done on the phone: the Import browser (mirroring covers it), split panes and the right bar on wide screens, sound cues, a service worker. Not yet tried on a real phone or iOS.

**Rendered HTML (`Message.html`).** A client that sends `Hello { html: true }` (first, before `OpenThread`) gets `Message.html` on text messages in `Transcript` and `MessagesAppended` (`src/html.rs`, the module docs hold the full contract). It uses the same pulldown-cmark options as `burrow_client::locate`. Every text node sits in `<span data-s="S">` (its text is exactly the source bytes from `S`) or, when the text differs from the source (entities, breaks, escaped pipes), an atomic `<span data-s="S" data-e="E">`. Spans never nest and run in source order, so a DOM selection maps to byte offsets without any alignment. Only safe tags are produced; links keep `http(s)`/`mailto` only and images become links; an image file on the daemon's machine becomes `<a class="image" data-src="path">`, which `images.js` swaps for the picture (`GetLinkedImage`). Streaming `Delta` text has no HTML; the record that replaces it does.

**Dictation.** `Transcribe { audio (base64), mime? }` → `Transcription { req, text }`, to the requester only. `src/dictation.rs` posts the audio to `<url>/audio/transcriptions` (OpenAI-compatible multipart, `response_format=json`, `language` from the `dictation_language` setting when set) with ureq + rustls in `spawn_blocking`; 60 s overall, 10 s to connect. At most `MAX_AUDIO_BYTES` (24 MiB). The provider comes from, per field, `[dictation]` in config.toml, then `BURROW_STT_URL` / `BURROW_STT_MODEL` / `BURROW_STT_API_KEY`, then `OPENAI_API_KEY` (gpt-4o-mini-transcribe) or `MISTRAL_API_KEY` (voxtral-mini-latest). Only `burrowd serve` reads the environment, so test daemons never pick up a developer's key. A key is never logged, and never sent over plain http to another machine. `burrowd doctor` prints the resolved provider. Measured: a 13 s clip took about 2 s with gpt-4o-mini-transcribe.

## Deviations from SPEC

- `anchor.fork_at_uuid` is nullable (§4 says NOT NULL): it is null while a fork waits for its parent's turn.
- `Thread` on the wire carries derived fields: `anchor`, `question`, `last_answer_line`, `pending`, `error`. They save the UI a transcript read for cards and rows.
- Protocol additions:
  - client: `CloseThread`, `SetTitle`, `Hello` (with `html`), `SetModel`, `SetEffort`, `SetUltracode`, `Upload`, `Transcribe`;
  - server: `MessagesAppended`, `TurnComplete`, `Importable`, `Settings`, `Ack`, `Uploaded`, `Transcription`; `Snapshot.features`; `Message.html`;
  - `Error` carries `code` and `thread`.
- `seq` is per connection, not global. There is no replay in v1, so a global sequence bought nothing and was racy.
- No `CLAUDE_CODE_ENTRYPOINT` is set by default; records say `sdk-cli`. Whether the sessions list in `claude --resume` is M0-CHECKLIST 6b. `BURROW_CLAUDE_ENTRYPOINT` overrides it.
- **`SetModel` / `SetEffort` / `SetUltracode`** store the option and change the live `claude` in place (see "Other behaviour"). Settings `reply_font` (`serif`/`sans`) is UI-only.
- **Mirroring (D14)** was added on the user's request: the `mirror_sessions` setting, `DaemonConfig::mirror_sessions` (the integration tests turn it off, except `mirrors_claude_code_sessions`), and `Daemon::snapshot_threads`.
- **Checkpoint branches (D13)** were added on the user's request: `ClientMsg::Checkpoint { parent, at, text }`, `Anchor.checkpoint` (wire field omitted when false), an `anchor.checkpoint` column, and the unique-passage index made partial (`WHERE checkpoint = 0`). `Store::open` migrates older databases.
- A transcript's display unit is one **record**, i.e. one content block. A selection that crosses two assistant text blocks is not one anchor. In practice a reply's prose is a single text block.

## UI

Code: `crates/burrow-ui/src/` — `lib.rs` (state, navigation, cues, the animation `poll`), `ui/mod.rs` (layout, header, shared widgets), `ui/conv.rs` (conversation panes, highlights, checkpoint rows, permission and question cards), `ui/composer.rs`, `ui/left.rs`, `ui/right.rs`, `ui/overlays.rs` (Branch toolbar; New session, Import and Settings pages), `chime.rs`, `web.rs`, plus `conn.rs` in the binary.

**Done** (SPEC section in brackets):

- Layout, Active rows (open the *parent* at the highlight, with a flash), breadcrumb with Up and unread count, Rename, re-roll colour, Bring back with editable chips [§6.1, §6.5, §6.7, §6.8].
- Trees collapsed by default with a disclosure toggle. A collapsed tree pulses if anything inside runs, shows a ring if anything needs input, and counts its unread branches [§6.5].
- Highlight states: running (alpha pulse driven by `poll`), needs input (border), error (red ring), done (colour), done & unread (a dot at the end of the highlight). Flash on overlap and on navigation [§6.3].
- **Clicking a highlight opens its thread.** Rune draws each highlight line as a mark element keyed with the highlight's key, so a click resolves the child from that key. If that fails, the text offset is mapped through `locate::locate_point` [§6.3].
- Split (parent pane on the left, keeping its scroll position) or full child, per setting [§6.1].
- Right-bar cards in document order, scrolling in sync with the conversation through a `Live` offset set from the conversation's `on_scroll_offset` [§6.6].
- Opening a thread scrolls to the latest message, or to the target highlight once its transcript has arrived (`State::pending_scroll`).
- New session (recent directories from Claude Code's projects, or a typed path), Import browser, Settings page (theme `dark`/`light`/`system`, the latter following `cx.system_dark()`) [§6.5, §7].
- Cues: window title `(n) Burrow`; a subtle synthesized chime when a thread that isn't on screen finishes or needs input (setting) [§6.7].
- AskUserQuestion form. The answer shape `updated_input = {...input, answers: {question: label}}` was **verified against real `claude` 2.1.331**: it replied "Your questions have been answered: …".
- Checkpoint branches: ⑂ Branch from here, branch-point rows with chips, cards, labels [§6.2b].
- Theme (`ui/theme.rs`): `theme(dark)` gives layered surfaces (`app` < `bg` < `card` < `raised`), three text tones and an accent. Controls are `primary` (accent fill), `secondary` (outlined), `ghost`, `icon_button`, `send_button` and `pill`. `markdown(theme, serif)` styles messages through a `Kit` built from the palette, so tables and code blocks match. Colours are sRGB hex converted with `rune::color::hex` (Rune works in linear light).
- Activity blocks: `view::transcript_items` folds runs of thinking and tool calls into one `Activity`, pairs each call with its result by `tool_use_id`, shortens `mcp__server__tool` to `tool`, and previews results with whitespace collapsed (no more lone `[`). Blocks are collapsed by default (`State::open_activity`); while a turn runs, the block shows the running step.
- Composer: rounded card with the attach paperclip in the input row, a model and effort pill, an Ultracode switch, Branch from here, Stop and a round Send button.
  - Attachments: picked files and files dropped anywhere over the conversation, header or composer go through `State::attach_files` (absolute paths, no duplicates). They are sent as paths for Claude to read with its tools. The composer card lights up while files hover (`State::drop_hover`). Native only.
  - The picker lists a "Latest" alias chip and the exact versions per family from `view::MODELS` / `MODEL_FAMILIES` (family, alias), and the effort levels Claude Code accepts. `ui::model_rows` and `ui::effort_row` build these rows for both the composer menu and Settings.
  - It sends `ClientMsg::SetModel` / `SetEffort` / `SetUltracode` for a thread, or sets the model, effort and ultracode of a new session (`new_model`, `new_effort`, `new_ultracode`, reset by `begin_new_root`).
  - The options follow `State::options_thread()`: a pending branch's parent, else the focused thread (a branch inherits its parent's options).
  - On narrow windows Branch from here, Stop and Ultracode become icons and the hint line is hidden, so the controls fit at 360 pt.
  - Settings `default_model` and `default_effort` apply to new sessions; the Settings page offers the same model and effort rows and scrolls inside the modal.
- Left bar: each project row has a "+" (key `new-in-<cwd>`) that starts a new session in that folder. It shows on hover or keyboard focus, always on touch screens (`left::bar(.., touch)`), and never on Scratch chats.
- Tooltips: Rune's `El::help()` (the "+", the paperclip, Ultracode). Use it for other icon-only controls.
- Editing a sent prompt (hover → Edit, SPEC §6.2c): `view::edit_target` returns `InPlace` for Claude Code threads, and `State::submit_edit` sends `EditMessage`. The daemon (`Daemon::edit_message`) resumes the process if needed, sends `rewind_conversation` (`SessionControl::rewind`, answered as `AgentEvent::RewindAnswered`), then the new prompt. Messages sent meanwhile wait (`Live::rewinding`). Edits that can't be done in place (branches anchored further down, a checkpoint branch's first prompt, Copilot, an older daemon) still become a checkpoint branch, or a new session for a first prompt.
- Links in messages open in the browser (`Markdown::on_link_tx` → `tx.open_url`).
- The right bar only shows when the focused thread has branches; its cards are tinted with each thread's colour.
- Fonts: the app's sans family list is "Noto Sans, Inter" (setting `ui_font`, applied with `tx.set_font_families`). Replies use the same sans unless `reply_font` is `serif`.
- Sign-in problems: the daemon's startup check result is re-checked whenever a window connects and shown as a banner. A turn failing with an auth error gets "run `claude auth login`" appended. API-error notices are not repeated under the error block.
- Left bar for hundreds of sessions: a filter box (titles, branch questions and quotes, folders) and trees grouped by project. Only the focused project is open by default, showing 8 trees with "Show all n" [§6.5, D14].
- "Copy resume command" in the header copies `cd <cwd> && claude --resume <id>`, to continue the same session in a terminal.
- Phone layout below 760 pt: no right bar, left bar as a drawer, highlights open children full screen [§6.10].
- Error banner for daemon errors; failed turns show their error under the conversation.
- Dictation mic at the end of the input row, shown when the daemon lists `dictation` and a recorder is found (`BURROW_RECORDER`, a command line with `{file}`, else pw-record, parecord or arecord, as 16 kHz mono WAV). Click or Ctrl+Shift+Space to start and stop, × or Escape to cancel, 2-minute cap. The words go in at the caret. Recordings go to a fresh 0600 file in `$XDG_RUNTIME_DIR` and are deleted after sending. Settings has a "Dictation language" row and the phone setup note. Screenshot scene: `demo-dictation`.

**Bugs fixed on the way:** every scroll container was an `el()` (a row), so its child was stretched to the viewport height and the conversation could never scroll. Scroll containers are columns now.

**Still open:**

1. **Rune web build.** `src/web.rs` (WebSocket transport, token from `?token=`, reconnect with backoff) is written but not compiled: the laptop's system Rust has no `wasm32` target (`sudo pacman -S rust-wasm`), and `wasm-bindgen-cli` 0.2.130 is needed (M0-CHECKLIST 5b). The phone uses the embedded web client instead.
2. **Mobile:** the phone web client was tested in Chromium with touch emulation only. Long-press selection handles, the recorder fallback and the keyboard on a real Android phone, and iOS (it needs a PNG touch icon), are untested.
3. **A11y polish:** controls have roles and labels; Rune's debug-build warnings were not audited.
4. **Sound on the web:** `chime.rs` is native only.
5. **Mirroring gaps.**
   - A session that is mid-turn in the desktop app shows as idle in Burrow.
   - Sending to it from Burrow at the same moment would run two `claude` processes on one session. Burrow could detect "active elsewhere" from recent writes without a finished turn.
   - Desktop forks and `/clear` (`derived-from` records) appear as separate trees rather than nested.
6. Checkpoints can only be taken from the latest turn in the UI.
7. **Attachments** from the Rune app are file paths, so they only work where the daemon runs (the desktop). Other clients use `Upload` (stored under `<data_dir>/uploads`).
8. **Window icon:** Rune has no window-icon API. On Wayland KWin finds `burrow.desktop` through the app id `burrow` (checked: KWin reports `desktopFileName=burrow`).
   - A KWin running since before the install doesn't see icon folders created after login, so the icon name `burrow` didn't resolve.
   - The install now writes the icon as an absolute path in `burrow.desktop`, plus PNG sizes. The protocol's `at` supports earlier turns; a per-turn ⑂ affordance could expose it.

**Selection mapping** (`burrow_client::locate`) aligns the toolkit's rendered selection text against a pulldown-cmark projection of the source. It ignores whitespace and Rune's inline-code padding, and handles inline markup, lists, code and tables. When the selected text occurs more than once, it uses the top-level block index from Rune's element path (`b{i}`) as a hint. If you meet a case it gets wrong, add a unit test in `locate.rs`. The headless tests in `crates/burrow-ui/tests/headless.rs` show how to drive a real drag, clicks and wheel scrolling. Mutate state there through `rt.update(..)`, not `rt.state` directly, or the view won't re-run.

## Backend: known gaps

- **No thread deletion or archiving.** Not in v1 spec, but trees will pile up.
- **No sidechain (subagent) display.** Hidden by design.
- **No `/compact` handling while live.** Pre-compact text is marked unanchorable from the JSONL; untested against a real compaction.
- **Mid-turn queued messages** (`queue-operation`/`queued_command`) are parsed, but Burrow never creates them itself.
- **Transcripts are read incrementally** (`claude/incremental.rs`): session files only grow, so after the first read only appended lines are parsed (`LineState::feed`), and the chain is rebuilt cheaply (`LineState::finish`). A file that shrinks or is replaced is read from the start. A 28 MB session being written live took ~1 core with full re-parses and takes ~3% now. Open threads refresh at most every 150 ms.
- **Bring-back's summary prompt is a first draft:** `burrowd/src/core.rs` `BRING_BACK_PROMPT`.
- **MCP server:** read-only, stdio, scoped to the thread's own tree.
