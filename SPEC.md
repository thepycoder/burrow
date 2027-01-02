# Burrow — specification

Status: agreed design, 2026-12-01. Supersedes the opencode-plugin idea in `README.md` / `SPIKE.md` (see §11, step 0).

## 1. What Burrow is

Claude Code, but branching. You read an agent's reply, **select any passage, and fork a full new session from that point** with the quote as its anchor. Forks nest without limit. The highlighted passage stays in the parent text, clickable, and its look tells you the fork's state. You keep reading the parent while forks work in the background, and jump into a fork when it's done.

Why: one answer usually raises several follow-up questions that go in different directions. Asking them all in one prompt breaks flow; a thread attached to the passage that spawned it keeps each question in its own context.

### Goals

- Native-fast UI (Rust, GPU-rendered), no Electron.
- Uses the user's **own Claude subscription through the unmodified `claude` binary**, with their full Claude Code setup (settings, CLAUDE.md, skills, MCP servers, hooks, auto permission mode).
- Every Burrow thread is a real Claude Code session: it can also be continued with `claude --resume` or in the Claude desktop app, and existing Claude Code sessions can be opened and branched in Burrow.
- Backend-agnostic: Codex next, others (e.g. antigravity) later, behind one adapter trait.
- Desktop first; phone via the web build over Tailscale; Android APK later.

### Non-goals (v1)

- System-wide / push notifications.
- Codex adapter, per-branch git worktrees (v2). The canvas view became the map window (docs/CANVAS.md).
- NAS hosting, multiple threads per passage, multi-user, auth beyond a local token.
- Syncing Burrow's branch structure back into Claude Code (Claude Code only sees plain sessions).

## 2. Decisions (with rationale)

| # | Decision | Why |
|---|---|---|
| D1 | Primary use is thinking/research; code editing later. | Branches that write to the same dir conflict; worktrees solve that in v2. |
| D2 | A fork is a **true fork**: full parent history up to and including the anchored message, plus the quote. | The model knows what "this" refers to; shared prefix hits the prompt cache. |
| D3 | Branches are independent and stay on their passage. **Marking** a branch for its parent is explicit: the branch writes its own conclusion as a visible turn, and the parent is told it with the user's next message (docs/CONCLUSIONS.md). (Bring back's summary in the composer until 2026-12-23.) | No surprise context pollution; branches stay cheap. |
| D4 | Navigation is by highlights (Google-Docs-comment style), not tabs. The map window (docs/CANVAS.md) is an extra on a second screen. | The text that spawned a thread is the best handle for it. |
| D5 | Local Rust daemon + clients. Desktop is the primary host (it has the files, browser, `claude` login). Phone reaches it over Tailscale. | Agent capabilities live where the daemon runs. |
| D6 | Transcripts are owned by each CLI's own store (`~/.claude/projects/...`). Burrow's DB only stores tree, anchors, colours, read state. | Two-way with Claude Code for free; backend-agnostic. |
| D7 | Build our own backend (not opencode). | opencode's Claude provider disables Claude Code's own tools/CLAUDE.md/skills/MCP/hooks and owns history in its DB; its API churns weekly. |
| D8 | Claude driver: our own thin Rust adapter around `claude -p` stream-json. | No Rust Agent SDK; we need `--fork-session` / `--resume-session-at` / permission-over-stdio control. |
| D9 | UI: **Rune** (anomalyco/rune) everywhere, decided after a 1-day prototype; fallback Tauri 2 + SolidJS with the same daemon. | Rune's Markdown already supports cross-block selection, source-range highlights, selection rects; targets Linux, web (WebGPU), Android. |
| D10 | Permissions: forks inherit the parent's mode (user runs auto mode almost always). The composer's model picker also changes a thread's mode, live from its next turn, on every agent (Claude Code `set_permission_mode`, Codex `turn/start` overrides, Copilot `session/set_config_option`, Antigravity `session/set_mode`); back to the agent's own default restarts the process. A mode the agent enters by itself (Claude Code leaving plan mode when its plan is approved) becomes the thread's. (Live changes added 2026-12-11.) | User's call to loosen/tighten. |
| D11 | Any text (assistant's or user's own) can be highlighted. **One thread per passage**; overlapping selections are refused. | Keep UX simple; revisit if needed. |
| D12 | No OS notifications. In-app cues + an optional subtle sound (never the only cue). | |
| D14 | **Mirror Claude Code**: every Claude Code session shows in Burrow, grouped by project, and stays in sync (setting, on by default). (Added 2026-12-01.) | Switching between Claude Code and Burrow should be instant, with no import step. |
| D15 | **GitHub Copilot backend**: a thread runs on Claude Code or the Copilot CLI (`Thread.backend`), chosen per new session (setting `default_backend`); branches keep their parent's. Copilot is driven over ACP (`copilot --acp`), and forks are written as Copilot's own `/fork` writes them. (Added 2026-12-02, see `docs/COPILOT.md`.) | The user wanted Copilot's models and quota for branching; the adapter trait (§5) made it a second implementation. |
| D17 | **Codex backend**: a third agent, OpenAI's Codex CLI, driven over its own app-server protocol (`codex app-server`). Forks are Codex's own `thread/fork` at a turn, edits in place its `thread/revert`; its sessions are mirrored like Claude Code's. (Added 2026-12-02, see `docs/CODEX.md`.) | The user wanted Codex as another backend; its app-server covers every operation Burrow needs natively. |
| D16 | **Many windows, one daemon**: the desktop app is deliberately *not* single-instance. Every launch (app menu, tray icon, `burrow`) opens a new window on the same daemon. (Added 2026-12-02.) | The user works on many sessions in parallel, one window each. Don't add single-instance locking or "raise the existing window" behaviour. |
| D17 | **Remote hosts over SSH**: a desktop window can be on another machine's daemon (`burrow-ui --remote <host>`). The app uploads a static `burrowd` named after its build hash, runs `burrowd remote-up` there (which starts a daemon if none runs and reports its address, token and the agent CLIs), and tunnels to it with `ssh -L`. The system `ssh` is used, never a library. Files go to that daemon as `Upload`s. Only backends whose CLI is installed are offered. (Added 2026-12-03.) | The user's agents and code often live on other machines (cluster login nodes, a GPU box). Opening a window there should take a host name and nothing else. |
| D18 | **Code review window** (experimental): a separate read-only review window (`burrow-ui --review`) on the same daemon: digest and tour of a diff or PR, line comments answered as normal branches, markdown export. Lives behind a `review` cargo feature with its own `review.db`. (Added 2026-12-03, see `docs/REVIEW-SPEC.md`.) | The user wanted agent help while reviewing colleagues' PRs, without turning Burrow into a coding tool or bloating it. |
| D19 | **Google Antigravity backend** (experimental): a fourth agent, the Antigravity CLI driven over ACP (`agy acp`), its conversation logs parsed for transcripts. Branches are `session/fork` (agy 1.5.23+), with per-turn `_meta.jetbrains.air.fork` (`step-<n>`, agy 1.5.28+) to branch after any finished turn. Tested on agy 1.6.1. (Added 2026-12-08, see `docs/ANTIGRAVITY.md`.) | The user asked for Antigravity as a backend; its CLI's ACP server covers sessions, resume, fork, modes and models. |
| D13 | **Checkpoint branches**: a fork with no highlight, taken at the end of a turn (normally the latest). The parent stays as it is; any number of checkpoints may share one turn. (Added 2026-12-01.) | A reply often reaches a good overview state. Branching off in several directions from there keeps that reply as an index of the work so far. |

## 3. Architecture

```
┌────────────── clients ───────────────┐
│ burrow-ui (Rune)                     │  desktop (Wayland/X11)
│   same crate → web (WebGPU/WASM)     │  phone browser via Tailscale
│   later → Android APK                │
└──────────────┬───────────────────────┘
               │ WebSocket (JSON, burrow-protocol crate) + HTTP for static/web build
┌──────────────┴───────────────────────┐
│ burrowd (Rust, tokio + axum)         │
│  ├─ tree store (SQLite, rusqlite/sqlx)│
│  ├─ session index (reads CLI stores) │
│  ├─ adapters: ClaudeAdapter (v1),    │
│  │            CodexAdapter (v2)      │
│  ├─ MCP server: burrow_tree tools    │
│  └─ event bus → clients              │
└──────────────┬───────────────────────┘
               │ spawns, stdin/stdout stream-json
        claude -p … (unmodified binary, user's login)
               │ writes
        ~/.claude/projects/<cwd-slug>/<session-id>.jsonl
```

Cargo workspace:

- `crates/burrow-protocol` — serde types for every client↔daemon message and event. The only contract between UI and daemon; keeps the UI swappable (Rune ↔ Tauri).
- `crates/burrowd` — daemon binary.
- `crates/burrow-adapter` — `AgentAdapter` trait + `claude` implementation (+ `codex` in v2).
- `crates/burrow-ui` — Rune client.
- `crates/fake-claude` — test double that speaks the `claude -p` stream-json protocol and writes JSONL like the real CLI (see §9).

Daemon binds `127.0.0.1` by default; `--listen` to expose on the Tailscale interface. A random token (stored in config, shown on first run / as a QR code) is required on the WebSocket. The daemon also serves the web build of the UI.

## 4. Data model

Transcript content is **never copied** into Burrow's DB; it's read from the CLI store and cached in memory.

```sql
-- One row per Burrow-known session (native or imported)
CREATE TABLE thread (
  id            TEXT PRIMARY KEY,      -- Burrow ULID
  backend       TEXT NOT NULL,         -- 'claude' | 'codex' ...
  session_id    TEXT NOT NULL,         -- backend session id (Claude UUID)
  cwd           TEXT NOT NULL,
  tree_id       TEXT NOT NULL,         -- id of root thread
  parent_id     TEXT REFERENCES thread(id),  -- NULL for roots
  title         TEXT,
  title_source  TEXT,                  -- derived (first prompt / quote) | generated | user
  color         TEXT,                  -- palette key, assigned when first done; NULL while not yet done
  state         TEXT NOT NULL,         -- idle | running | needs_input | error
  unread        INTEGER NOT NULL DEFAULT 0, -- finished since last viewed
  model         TEXT, effort TEXT, permission_mode TEXT,
  imported      INTEGER NOT NULL DEFAULT 0,
  created_at    INTEGER NOT NULL, updated_at INTEGER NOT NULL
);

-- The highlight in the parent that spawned a child. 1:1 with non-root threads.
CREATE TABLE anchor (
  child_id          TEXT PRIMARY KEY REFERENCES thread(id),
  parent_id         TEXT NOT NULL REFERENCES thread(id),
  message_uuid      TEXT NOT NULL,     -- uuid of the JSONL record containing the passage
  fork_at_uuid      TEXT NOT NULL,     -- record passed to --resume-session-at (last record of that turn, see §5.3)
  start_offset      INTEGER NOT NULL,  -- byte offsets into the message's markdown source
  end_offset        INTEGER NOT NULL,
  quote             TEXT NOT NULL,     -- exact selected source text (for re-anchoring)
  prefix            TEXT NOT NULL,     -- ~32 chars before, ~32 after (text-quote selector)
  suffix            TEXT NOT NULL,
  checkpoint        INTEGER NOT NULL DEFAULT 0  -- D13: no passage (offsets 0, empty quote)
);
CREATE UNIQUE INDEX one_thread_per_passage ON anchor(parent_id, message_uuid, start_offset, end_offset)
  WHERE checkpoint = 0;

CREATE TABLE setting (key TEXT PRIMARY KEY, value TEXT NOT NULL);
```

Rules:

- **No overlap**: creating an anchor whose `[start,end)` overlaps an existing anchor on the same `(parent_id, message_uuid)` is rejected (daemon-side check, UI also prevents it).
- **Re-anchoring**: offsets are primary; if the source at those offsets no longer equals `quote` (shouldn't happen — messages are immutable), fall back to text-quote search with prefix/suffix.
- **Colour** (§6.4) is assigned the first time the thread reaches `idle` after running, and never changes unless the user re-rolls it.

## 5. Agent adapter

### 5.1 Trait

```rust
#[async_trait]
trait AgentAdapter {
    async fn list_sessions(&self) -> Result<Vec<SessionSummary>>;            // for the import browser
    async fn read_session(&self, id: &SessionId) -> Result<Transcript>;      // parsed messages, stable uuids
    async fn start(&self, cwd: &Path, opts: RunOpts) -> Result<LiveSession>; // new root session
    async fn fork(&self, parent: &SessionId, at: &MessageUuid, opts: RunOpts) -> Result<LiveSession>;
    // LiveSession: send(user_msg), interrupt(), answer_permission(..), events() -> Stream<AgentEvent>
}
```

`AgentEvent`: `TextDelta`, `MessageComplete{uuid}`, `ToolUse`, `ToolResult`, `PermissionRequest{id, tool, input}`, `AskUser{..}`, `TurnComplete{usage}`, `Error`, `SessionIdAssigned`.

### 5.2 Claude implementation

One long-lived process per *active* thread, killed after N minutes idle and resumed on the next message:

```
claude -p \
  --input-format stream-json --output-format stream-json --verbose \
  --include-partial-messages \
  --permission-mode <inherited, default: user's default> \
  [--resume <session-id>] [--fork-session --resume-session-at <uuid>] \
  --permission-prompt-tool stdio         # always: the mode can change live to one that asks
```

- Run with the thread's `cwd` as working directory, the user's normal environment and `~/.claude` (do **not** pass `--strict-mcp-config`, `--tools ""`, `--safe-mode` etc. — the point is the full setup; contrast rabbithole's bridge, which isolates on purpose).
- Set `CLAUDE_CODE_ENTRYPOINT` (value: check what makes `claude --resume` and the desktop app list the session; slopus/happy `sdk/query.ts` sets it) so Burrow sessions show up in Claude Code's own session list.
- Parse `stream_event` deltas for streaming; `assistant`/`user` records for completed messages with uuids; `result` for turn end; permission requests over stdio.
- Sign-in check: `claude auth status`. Never read, copy or proxy the OAuth token (Anthropic's terms forbid it; running the unmodified binary with the user's own login is the allowed pattern).
- Pin a minimum `claude` version and verify the flags exist at startup (`claude --help`); fail with a clear message.

### 5.3 Forking — verified quirks (from serban-cercelescu/Agentree `electron/fork.ts`, crmapache/amazing-claude-code)

- `--resume-session-at <uuid>` only works in print (`-p`) mode; interactive mode ignores it. (Undocumented flag — the prototype must confirm it on the installed version.)
- Anchor the fork on the **last record of the turn** that contains the passage (after any tool results that belong to it), not the first.
- Fix the cut point at the moment the user presses Branch. If the parent is still streaming, the fork must not include later turns.
- You cannot fork from before the last `/compact` boundary; disable Branch on text above it (show a tooltip).
- A message steered into a turn (a `queued_command` attachment) can't be a fork point; on 2.1.353 it survives a plain resume. Don't queue into a parent being forked.
- The fork gets a new session id; record it from the first `system`/`init` event.

### 5.4 The fork's first message

The child starts with the parent history (via `--resume-session-at`) and then receives the user's question as a normal user message, prefixed with the anchor:

```
> [selected passage, verbatim]

<user's question>
```

"Explain this" (no longer offered by the clients) sends a fixed question ("Explain this passage in more depth, in the context of the conversation so far.").

### 5.4b Thread names

- A thread starts out named after its first message (a branch: after its quote). After its first finished turn, its own agent's small model names it in 2–4 words, in a one-off run that keeps no session: Claude Code `claude -p --model haiku`, Codex `codex exec --ephemeral -m gpt-6-luna`, Copilot `copilot -p --model claude-haiku-5.5` (whose session is deleted after). A model the account can't use falls back to the agent's default. There is no cross-agent fallback: a Copilot-only machine never needs Claude Code.
- The model sees the branch's quote and the thread's text (the first two messages and the last four, cut short).
- Rows, crumbs and trees show that name; until it arrives, a branch shows its quote. A name typed by the user is never replaced, except by "Regenerate name" in the thread menu (right-click), which renames from what the thread says now. Mirrored roots keep their backend's title unless the user asks.
- Naming doesn't count as activity: the thread keeps its place in the lists.

### 5.5 Session JSONL reading / import

- Location: `~/.claude/projects/<cwd with non-alphanumerics replaced by '-'>/<session-id>.jsonl` (respect `$CLAUDE_CONFIG_DIR`).
- Records are linked by `uuid` / `parentUuid`; handle `logicalParentUuid` across compact boundaries, sidechains (subagents — hide), `queue-operation` records, summary records. Port the parser logic from Agentree `electron/transcripts.ts` (MIT).
- Watch files (notify crate) so sessions continued outside Burrow refresh live.
- Importing never modifies the original: branching from an imported session is a fork; continuing the root itself just resumes it (same as Claude Code would).
- **Mirroring (D14, on by default).** Every Claude Code session with at least one prompt is a tree in Burrow, so you can switch between Claude Code and Burrow at any moment.
  - burrowd imports them at startup and whenever a new session file appears (debounced ~0.75 s after writes).
  - Mirrored roots follow Claude Code's title (`custom-title`: `/rename` and the desktop app's titles) and recency.
  - A rename made in Burrow is kept until the title changes in Claude Code.
  - Mirrored sessions are never unread: only Burrow's own turns count.
  - Full transcript refreshes happen only for threads a client has open; the rest get metadata from cached per-file summaries, so ~700 MB of sessions sync in ~3 s once and cheaply after that.
  - Subagent transcripts (`<session>/subagents/*.jsonl`) are not sessions.

## 6. UI specification

Dark theme first. All text in conversations is rendered Markdown (code with syntax highlighting, tables, math if Rune supports it).

**Look:** soft and layered, like Claude's apps.
- Warm greys: sidebars darker than the conversation, cards and inputs lighter.
- Soft text tones and icons throughout.
- One clean sans font throughout (Google's Noto Sans, else the bundled Inter); replies optionally in a serif. Prompts sit in a bubble.
- One accent colour for primary actions: Send, Branch, Allow.
- Runs of thinking and tool calls fold into one collapsible activity row per run ("Used 3 tools · …"), each step folded to one line of what it ran (the command's first line, or the path, query, …) and one line of its result. A click on a step unfolds the whole command, however long, and the whole result preview; an error's result shows whole either way. Files are named relative to the session's folder, and long words (URLs) break instead of running out of the card.
- The composer has attach, a model, effort and permissions picker (exact versions per family; the agent's own permission modes), Branch from here, Stop and Send.
- Each thread (and the New session page) keeps its own draft: text, attachments and a pending branch typed but not sent stay with it when you switch to another thread, and come back when you return. Drafts live in the client, not the daemon.
- A long prompt scrolls inside the input once it reaches 40% of the window height. Past that point, a Maximize button lets the composer fill the centre column. The conversation is collapsed, keeping its scroll position, and it is restored when the message is sent or the button is pressed again.
- Links in messages open in the browser. Links to files (`src/a.rs`, `src/a.rs:12`, `#L12`, `~/…`, `file://`) open in the code editor at their line (§6.8c); pictures, documents, 3D models and archives in their default app. Relative ones are looked for where the agent works, then in the session's folder. Codex's file citations (`:codex-file-citation{path=… purpose=…}`, which its document skills write instead of a link) show as such a link, named by the file name and the sheet, range or page they point at. Its other directives show as Markdown too: the end of browser work (`::browser-complete{title=…}`) as an italic status line, review comments (`::code-comment{…}`) as a title, a link to their lines and their text, a started thread, a ChatGPT page, a skill template and an inline visual as a line or a link, and a `::name{…}` Burrow doesn't know as an italic line naming it (docs/CODEX.md). Inside code they stay as written.

### 6.1 Layout (desktop)

```
┌───────────┬──────────────────────────────────────┬──────────────┐
│ Left bar  │ Breadcrumb:  Tree ▸ "quote…" ▸ "…"  ↑│ Right bar    │
│ (collaps.)│──────────────────────────────────────│ thread cards │
│ ACTIVE    │                                      │ for this     │
│  ● …      │   conversation (highlights inline)   │ thread, in   │
│ TREES     │                                      │ document     │
│  ▸ tree A │                                      │ order        │
│  ▸ tree B │──────────────────────────────────────│              │
│ + New     │ composer (identical in every thread) │              │
└───────────┴──────────────────────────────────────┴──────────────┘
```

Opening a child: **split** (parent left, child right of it) or **full screen**, per a setting; the right bar belongs to whichever thread has focus.

### 6.2 Making a fork

1. Select text (any message, assistant or user). A floating **Branch** button appears near the selection (Rune `Cx::selection_rects()`), plus **Comment** (2b). Where dictation works, each has a narrow mic part on its right end: the same action, then recording starts for the branch's question or the comment's remark (stopped like any dictation; Send while recording sends once the words are in).
2. If the selection overlaps an existing highlight, no Branch button; the existing highlight flashes.
2b. **Comment** (any selected text, even where Branch isn't offered) marks the passage in the text with the grey wash of a branch still on its first turn, ringed in the text colour (white in the dark theme), and a badge in the right margin, and opens a small popover anchored to it (below, or above near the end; it scrolls with the text) for a remark (Enter or Done keeps it, Escape or Cancel drops a new one, Remove deletes it; its mic dictates the remark). Hovering the badge shows the remark; clicking the badge or the marked text opens the popover again. The composer shows one grey pill per comment (× removes it). Nothing is sent and no branch starts, so notes on several passages are gathered into one message: on send, each passage goes before the typed text as a Markdown quote (`> ` lines) with its remark under it, and the marks go. Comments belong to the composer's draft, like its files. A passage that can't be mapped back to its message's source gets a pill only. (Desktop; the web client still quotes into the composer.)
3. Branch opens the child view: quote pinned at the top, cursor in the composer. The composer is **the same full composer as any session** (model, attachments, slash commands, everything) — never a reduced "branch box".
4. On send, the fork starts. Setting **"Return to parent after sending"** (default on) jumps back to the parent at the highlight so the user keeps reading.
5. A thread being started opens at once. On send, a new session (or a branch, with "Return to parent after sending" off, or an edited message) shows its prompt and the working dots before the daemon answers; the thread replaces that view when the daemon's Ack names it, still showing the prompt until Claude has written it. If the daemon refuses, what was being written comes back (the new-session composer, the pending branch or the editor) with the prompt and the error. Going elsewhere first drops the view; the thread still appears in the left bar.

### 6.2b Checkpoint branches (D13)

1. **⑂ Branch from here** next to the composer starts a pending checkpoint branch of the current thread. The composer says so ("New branch from the end of this conversation — this thread stays as it is"); Cancel drops it. A **⑂ icon** under the last reply of each finished turn does the same from the end of that turn, even after later turns ("New branch after “…” — this thread stays as it is").
2. On send, the child forks at the end of the parent's latest turn (or the chosen turn). Its anchor records a text message of that turn and `checkpoint = 1`. If that turn is still running, the fork waits for it to end, as a passage fork does (§5.3). The first message is the question as typed: there is no quote.
3. In the parent, a **branch-point row** after that turn shows one chip per checkpoint branch, in creation order. A chip shows the state or colour dot, the question, and the unread dot; clicking it opens the branch. Checkpoint branches also get right-bar cards (after the highlights of that turn), Active rows and tree entries, labelled "⑂ question".
4. In the child, a pinned line ("⑂ Checkpoint branch — continues from the end of …") takes the place of the quote.
5. Checkpoints never overlap passages, so highlights in the same turn are unaffected.

### 6.2c Editing a sent message

Hovering your own message shows **Edit**. An edit is a new branch from the end of the turn before the message: a checkpoint (§6.2b) that appears as a chip just above the original and opens at once, both versions staying. For a session's first prompt it is a new session in the same folder. A checkpoint branch's first prompt branches again from its parent. A passage branch's question stays tied to its highlight and isn't editable. (Revised 2027-01-02: from 2026-12-02 an edit rewrote the thread in place where the agent could rewind; the daemon still takes `EditMessage`, but the clients no longer send it.) To carry on in the edited version as if it were the thread, make it main (§6.2d).

### 6.2d Main line

Any checkpoint branch can be made its parent's **main line**: **Make main** on its pinned line, or in its thread menu (also on the arrow beside Mark for parent). The parent stores it (`Thread::main_branch`, `ClientMsg::SetMain`); only one branch per parent is main, and nothing is rewritten.

1. Opening the parent from anywhere that opens a thread as such (left bar, search, overview, a chip or highlight in the thread above) opens the main branch instead, following main branches down.
2. The main branch then shows the parent's turns up to the fork above its own, in place of its pinned line. At the fork, the branch-point row starts with an **Original** chip: the parent's own continuation, named by its next prompt. It opens the parent itself. The other checkpoints there keep their chips. On desktop those earlier turns work as in the parent itself; on the phone they are read-only, though their highlights still open. Split layout shows the parent beside the branch instead.
3. The parent opened through the Original chip shows a banner: **Open main**, and **Make this main** to give the line back.
4. Up from a main line goes where Up from the parent would go.
5. An archived branch stops being shown in its parent's place.

### 6.3 Highlight states

| State | Look |
|---|---|
| running | muted grey underline/background, slow pulse |
| needs_input (permission/question) | muted grey + visible border |
| error | muted grey + red-ish border (only exception to "no colour before done") |
| done | the thread's identity colour (§6.4) |
| done & unread | identity colour + small dot at the end of the highlight |

Clicking a highlight opens its thread. Highlights must survive restarts (offsets from §4) and partial re-renders while the parent is still streaming.

### 6.4 Colour identity

- Palette: large set of **distinct hues, no shades of one hue** — base it on Kelly's 22 colours of maximum contrast minus black/white, tuned for legibility on the dark background (and a light-theme variant).
- On first completion, pick at random among colours **not used by the parent or siblings**; prefer least-used within the tree. Reuse is fine once exhausted.
- The colour is the thread's identity everywhere: highlight, child header tint, breadcrumb chip, right-bar card, left-bar child dot. Users can re-roll it.

### 6.5 Left sidebar

- **Active** section at the top: one row per thread that is running, needs input, or done & unread — across all trees. Row: state/colour swatch, a few words of the quote, tree title.
  - **Clicking a row opens the *parent* thread scrolled to the highlight, with a short flash — it does not open the child.** (Deliberate UX experiment: re-reading the context before entering the branch.) The user then clicks the highlight.
  - A row leaves Active once its thread has been opened.
- **Pinned** section: the threads the user pinned (header button or menu), roots and branches alike, oldest first. (Called "To do" at first; the code and the wire still say `todo`.)
- **Recent** section: the 5 threads the user last opened or wrote in, latest first, to swap between what they are working on. A branch has its own row, and a thread that is also Active or Pinned shows in both. The daemon keeps the time (`visited_at`, sent as `Visit`), so every client has the same list; what an agent does doesn't change it.
- **Search** box at the top, with a button to clear it: searches titles, topics, branch questions and quotes, last answer lines and folders across all trees. The matches are grouped by topic, each with its age: the latest first in a topic, and the topics by their latest match. A topic shows 8 before "Show all".
- **Topics** section: see §6.5b. (It replaced the Projects section of D14, which grouped trees by folder.)
- **Trees**: **one entry per tree** (root session). Collapsed by default; clicking the disclosure reveals the nested children with their colours. A tree entry shows a pulsing dot if anything inside is running, a ring if anything needs input.
- **New session**: starts composing at once, in the usual folder (§6.5b).
- **Import**: browse existing Claude Code sessions by project; opening one makes it a tree.

### 6.5b Topics and the overview

- A **topic** is a name sessions are filed under, whatever folder they run in. A tree has one topic or none (*loose*); there are no topics inside topics. The left bar lists topics where it used to list folders.
- Topics are ordered by recency alone: their last message. Reading, renaming or marking a session, or changing its model, isn't activity (`updated_at` stays).
- **Hot topics** are those active in the last 3 days, 6 at most; the 3 latest always are. The overview gives each a panel, across and then down, and the left bar shows their sessions. The others are a line each under "Earlier" (the overview's line says where the topic stands) and open in place.
- A topic shows its 3 latest trees, plus every tree that is running, needs input, is unread or is pinned. "Show all" has the rest. A topic with no activity for 14 days and nothing that wants attention is **quiet**: folded away under "Quiet".
- Loose sessions come after the topics. Loose sessions started in another app and never continued here are kept apart, folded, under "Imported".
- The **overview** shows whenever no thread is open: at startup, from its button, or with Ctrl+Shift+O. A panel shows each session with its agent, age and last answer line, and its branches. Loose sessions form one wide panel under the topics, in as many columns as the panels above, read down each column and then the next: the latest are all in the leftmost.
- The overview's **search** (Ctrl+Shift+O puts the cursor there) keeps the topics and sessions that match every word: a topic's name, or a session's title, folder, branch quotes and questions, or last answer line. Matching quiet and imported sessions show as panels too. Enter opens the first match, Escape clears it. The left bar's search matches the same way.
- **New session** starts in the `default_folder` setting (unset: `~/Projects`, or else the home folder); the folder shows as a small button that changes it. A topic's **+** files the session there and starts it on the agent last used in that topic.
- A thread's menu has "Move to topic…", and a topic's menu has New session, Rename and Remove. Removing a topic keeps its sessions.
- **Filing**: after its first finished turn (and its naming) a loose session is filed by its own agent's small model (`burrowd::filing`), in a one-off run like the one that names it. It goes into a topic that fits, or into a new one together with at least one other loose session of the last 30 days; otherwise it stays loose. The model picks from numbered lists, and any answer that isn't exactly in the asked form is dropped. Once per database, the loose sessions of the last 30 days are filed in one go.
- Filing leaves alone what the user moved (`Thread::topic_set`), including sessions taken out of a topic and those of a topic the user removed. It never moves a session that has a topic. Imported sessions never continued here, and archived ones, aren't filed.
- **Status**: a topic's panel opens with a short brief in plain sentences: one when all is done ("Done: the boiler is fixed"), two or three when something is under way or waits for the user (what, and the next step the chats name), four at most. Each sentence opens the session it is about. The small model of the agent used most in the topic writes it (`burrowd::status`), from the latest messages of its latest 8 sessions; if it can't, the next agent used there does. Sentences that don't name a session shown are dropped. An "Earlier" row shows the first sentence.
- Statuses are written only while a client shows the overview (`WatchStatuses`): those of topics active in the last 14 days where something was said since the last one (a digest of the text tells), when the overview opens and when a turn ends. The stored one shows meanwhile. While a turn runs in a topic, a status under 10 minutes old isn't rewritten.
- **Reading rule**: Copilot and Codex sessions are work (`backends::is_work`). Claude and Antigravity aren't told their titles, nor the names of topics that hold only such sessions or that Copilot or Codex named (`Topic::named_by`, cleared when the user renames it). Copilot and Codex may be told everything, but file only each other's sessions. A status that Claude or Antigravity writes leaves work sessions out and says how many.
- The phone's drawer lists the topics as the left bar does (hot ones open, then Earlier, Quiet folded, Imported), and its search groups by topic. It has no overview yet. Having no folder button, a topic's **+** there starts in the folder of the topic's latest session (none: `default_folder`); a new session there also starts on the agent last used in its topic or folder.

Next steps are in `docs/TOPICS.md`.

### 6.6 Right sidebar (desktop)

- Shown only when the focused thread has branches.
- One card per child thread of the **currently focused thread**, in document order of their highlights, tinted with the thread's colour. Card: colour/state, the user's question, first line of the latest answer. Click = same as clicking the highlight.
- No collapsing. If the list is taller than the bar, it **scrolls in sync with the main conversation** so cards for the highlights nearest the viewport's middle sit around the middle of the bar.

### 6.7 Navigation and cues

- Breadcrumb from tree root to current thread, each crumb tinted with its colour; **Up** button/shortcut goes to the parent, scrolled to this thread's highlight. On a session's main thread, Up (in the same place) goes to the overview.
- Up/breadcrumb shows a count of done & unread descendants.
- **What waits below shows on the way to it.** A branch whose descendants (not itself) need input or are done & unread carries a grey cue in its parent: a ring (something needs input) or a dot (something new) after its highlight or checkpoint chip, and "needs input below" / "n new below" on its right-bar card. Every level repeats it, so the cues lead from any thread down to the one that needs you. In the left bar's open trees a done & unread branch shows a dot in its colour. Archived branches show none.
- Window/tab title `(n) Burrow` with n = done & unread threads.
- Optional subtle sound when a thread finishes or needs input and is not the focused one. Never the only cue. Setting to disable.
- No OS notifications in v1.

### 6.8 Marking and conclusions

Replaces Bring back (2026-12-23); the whole design is in `docs/CONCLUSIONS.md`. In short: every branch is told it is a side branch on its passage (or a checkpoint following one direction), so it leaves the parent's open tasks alone. "Mark for parent" in a branch's header is a toggle: while on, each message the user sends in the thread above carries a `<burrow>` note naming the branch, with its conclusion in full the first time it is new. The conclusion is a reply of the branch itself (Conclude, or "Use as conclusion"); marking a branch without one asks for it, and a message to the parent waits for a conclusion still to come. Both clients fold the note into a pill.

### 6.8b Background tasks

Claude Code runs subagents, background commands and workflow runs after its turn's reply, and reports them on stream-json as `system` events (`task_started`, `task_progress` with `workflow_progress`, `task_updated`, `task_notification`, `background_tasks_changed`). The daemon keeps each thread's tasks (`Thread::tasks`: running ones, and the last 20 finished; not stored) and both clients show them in a panel above the composer: a header with counts that folds the list (open while something runs), then per task its kind, name, elapsed time or how it ended, what it does now or its outcome, and for a workflow its phases with agents done/total, its running agents and what is up next. The tasks die with their `claude`, so the idle reaper doesn't stop a process while one runs. When a task ends, Claude Code starts a turn of its own to report it (a new `system/init`): the thread runs until that turn's `result`, so messages sent meanwhile wait in the queue.

GitHub Copilot's subagents are listed the same way: its `subagent.started`, `tool.execution_start`, `assistant.message` and `subagent.completed`/`failed` runtime events (they carry the subagent's `agentId`) are turned into the `system` task events Claude Code would send, the `agentId` as task id. Their streamed text and reasoning, which ACP sends like the main agent's, is not shown in the conversation.

Codex's subagents (multi-agent, 0.179) are listed from its app-server: the parent's `subAgentActivity` items (started, interacted, interrupted, completed) and `collabAgentToolCall` items (`spawnAgent`, `wait`, with each agent's state and last message) start and end the tasks, and the notifications of the child threads, which arrive on the same connection with the child's `threadId`, give their progress (tool calls) and outcome (their last reply). The child thread id is the task id. The child's own messages are not shown in the conversation.

OpenCode's subagents (the `task` tool) are listed from its child sessions: the client advertises `opencode/child-session-updates` in `clientCapabilities._meta`, and OpenCode then sends the child sessions' updates as `opencode/session/child_update` notifications (a status: created, running, completed, interrupted, failed; or a session update of the child), not mixed into the parent's stream. The child session id is the task id.

Antigravity's subagents (`invoke_subagent`) are separate conversations; ACP shows only the call. They are listed from the parent's `brain/<parent>/.system_generated/subagents/<id>.json` when the call completes, and ended when their report (a system message from them in the parent's log) is there, at the latest when the turn ends. They have no live progress.

A subagent's trace (what it was asked, its thinking, tool calls and reply) opens from its task in the panel, in place of the conversation, with a strip above it that names the subagent and leads back; the panel stays, to go from one subagent to the next. A workflow's running agents open theirs too, asked for as `<workflow task id>/<label>`. `ReadTrace { thread, task, from }` reads it from the session store, answered with `Trace` to that connection only:

- Claude Code: `<session>/subagents/agent-<task id>.jsonl`; a workflow agent's is in `<session>/subagents/workflows/<run id>/`, the one whose `.meta.json` description is its label (the run id is the `runId` of the Workflow call's result);
- Copilot: the subagent's events in `events.jsonl`;
- Codex: the child thread's rollout (its prompt is encrypted there, so the trace starts at its first step);
- OpenCode: the child session (a session with a parent);
- Antigravity: the subagent's own conversation log (without its prompt).

The client asks again, from its last message, whenever the task's progress changes. A trace is read-only: it can be copied from, not branched from. Daemons that answer it list the `task_trace` feature. The phone shows a trace in a sheet.

`StopTask { thread, task }` stops one running task and leaves the turn and the other tasks running. Claude Code: a `stop_task` control request (the task ends as `stopped`); Codex: `turn/interrupt` on the child thread's running turn. Copilot, OpenCode and Antigravity have no equivalent, so their tasks have no stop button (`backends::can_stop_task`). Daemons that take it list the `stop_task` feature; the panel shows a small stop button on running tasks where both hold.

### 6.8c Open in editor
- The header's editor button (Ctrl+Shift+E) opens the folder the thread's agent works in and names it, as agents move between folders. Its arrow first offers the apps to open it with: the editors installed and the file manager (for 3D models and the like). Picking one opens the folder in it and is kept for that project, its worktrees included, so the button does the same from then on; its icon shows code or files. Below are the other folders (a worktree's main project, the other projects the agent worked in, where the session started), each opening in the app kept for it, and the last files the agent changed.
- Where an agent works (`Thread::workspace`) comes from its tool calls, for every agent: they all name the files they read and change, and most the folder they are in. Nothing is asked of the agent in a prompt, so mirrored and older sessions have it too. It is the project of the last file changed, or of the folder the agent moved to since (or its commands `cd` to, when it edits no files with its tools); else of the last file read, else of the session's folder. A project is a git root; outside git, the session's folder, or the folder right under a folder of projects (one with three or more repositories in it, like `~/Projects`, which is never a project itself). Files in no project don't count. The daemon looks on disk for this in the background: a folder on a network share can take seconds.
- Files in tool steps open on a click, at the line read or first changed.
- The editor for files, and for folders no app was picked for, is this computer's choice (Settings; `~/.config/burrow-ui/editor`, the picks beside it in `open-with.json`), among those on PATH: VS Code, Cursor, VSCodium, Windsurf, Zed, Sublime Text, Kate, Neovim in a terminal. In a remote window, VS Code and its relatives and Zed open the host's files over SSH, and the file manager over SFTP; the others say they can't.

### 6.8d Questions

When an agent asks the user multiple-choice questions and waits, both clients show a questions card under the conversation: per question its header, the question, its options (one or several picks) and an "Other" field; then Answer and Skip. Claude Code's `AskUserQuestion` comes as a permission request answered with `updated_input = {...input, answers: {question: answer}}`. The other agents' questions are turned into that same request by their adapters: ACP forms (`elicitation/create` with a `requestedSchema`: Antigravity's `ask_question`, Copilot's `ask_user`, OpenCode's `question`) by the shared `burrow-adapter/src/acp_form.rs`, whose answers go back as the form's `accept` content (Skip is `decline`, an interrupt `cancel`), and Codex's `request_user_input` by its app-server client. What the agent says with its questions (Copilot's `message`) shows above them, as the card's intention.

Codex can also ask without waiting (`request_user_input_async`): its reply lists the questions, and `Message::questions` keeps them (`[{title, options}]`). Under the last turn's reply, each question's options show as buttons; one sends the option as the next message, with the question quoted above it when the reply asks several with options. Free-text questions are answered from the composer.

### 6.8e Context meter
- The composer's footer shows, beside the model picker, a small ring that fills as the thread's context window fills: quiet below 70 %, amber from 70 %, red from 90 %. Hovering it (desktop) or tapping it (phone) says "84k of 200k tokens", or "84k tokens" when the window isn't known (the ring then stays empty). It is hidden until the agent has said, and for a new session.
- `Thread::context` (`used`, `window`) isn't stored: adapters report it as `AgentEvent::ContextUsage` after a model call, and the daemon tells clients when it changed. After a daemon restart, or for a mirrored session, it comes from the session file when the thread is read (`ParsedSession::context`), where the file keeps it; a running process's own report is newer and stays. A file without the window keeps the one known before.
- Claude Code: each top-level assistant message's `usage` (input, cache reads and writes, output), once per API message (one message comes as a record per content block); the window from the turn's `result` (`modelUsage.<model>.contextWindow`, remembered per model while the daemon runs), or 1M for a `[1m]` model; a compaction's `post_tokens`. The transcript has the usage (the active conversation's last call, or a later `compact_boundary`'s `postTokens`), not the window. Codex, Copilot, Antigravity and OpenCode: see their docs.

### 6.8f Queued replies and steering

A reply sent while a turn runs waits on the thread (`Thread::queued`; not stored), shown in both clients as a "Queued" card above the input with Edit, × (don't send) and a send button. Queued replies go out one turn each, in order, when the turn ends. Stop drops the queue; the client that pressed it puts the texts back into its composer.

The send button steers when the thread's agent can (`Thread::steerable`, set by the daemon from the live process): "Send now" takes the reply out of the queue and adds it to the running turn, which goes on; the agent reads it at its next step, and the transcript shows it once the agent records it. Where the agent can't, or refuses (the turn has just ended), it reads "Stop and send": the reply moves to the front of the queue and the turn is stopped, so it goes out next.

| Agent | How it steers |
|---|---|
| Claude Code | A stream-json user message written during the turn joins it after the next tool result, recorded as a `queued_command` attachment (shown as a mid-turn message; it survives a resume). Sent during the final reply, it gets a turn of its own right after; the adapter folds that turn into the running one, so Burrow sees one turn. Verified on 2.1.353. |
| Codex | `turn/steer {threadId, expectedTurnId, input}`; the input becomes a `userMessage` item of the turn. Verified on 0.179. |
| GitHub Copilot | `_session/steering {sessionId, prompt}` when `initialize` answers `_meta.steering.supported` (1.0.125+); 1.0.118 doesn't, so it stops and sends. |
| OpenCode | `_session/steering`, as Copilot; answers `{"outcome": "injected"}`, or `promptRequired` with no turn running. Verified on 2.6.7. |
| Antigravity | A second `session/prompt` during the turn: agy answers the first at once and the second when the turn ends; only the second ends Burrow's turn. Verified on 1.6.1. |

### 6.8g The plan

When the agent keeps a to-do list for its work, both clients show it in a panel above the composer, above the background tasks and styled like them: a header "Plan done/total" that folds it, and below it the step the agent is at (the first in progress, else the first pending; while it runs, its running form, Claude Code's `activeForm`). Unfolded, it lists every step: a check when done, a pulsing ring while it runs, an empty circle when still to come. It starts folded and stays as the user left it, except that once every step is done and no turn runs it shows folded. No plan: no panel.

The plan is `Thread::plan` (`PlanStep`: text, status, running form), not stored. Adapters send the whole list as `AgentEvent::Plan` each time it changes, and the transcript parsers put the last one in `ParsedSession::plan`; the daemon sets it from the transcript whenever it reads one (after a restart, for mirrored sessions, and for agents whose plan only their session files keep), unless the thread's running process has sent one itself. Per agent (`burrow-adapter/src/plan.rs`):

- Claude Code: `TodoWrite` (the whole list; live from stream-json) and the task tools `TaskCreate` / `TaskUpdate` (one task a call, replayed along the transcript's chain, so a rewound branch drops its updates). 2.1.353 offers no to-do tool unless `CLAUDE_CODE_ENABLE_TODO_TOOLS` is set; Burrow sets it.
- Codex: `turn/plan/updated` live; from the rollout, the last `update_plan` call (in code mode, inside an `exec` call's JavaScript). 0.179 offers `update_plan` only with `tools.update_plan.enabled`, which Burrow passes.
- Copilot: the `todos` table of the session's `session.db`, read with `events.jsonl` (re-read after every message).
- Antigravity: `update_steps` calls, live and from the log.
- OpenCode: completed `todowrite` calls, live and from the database (2.6.7 offers the tool only with `experimental.todo`).
- ACP's `plan` session update, from any ACP agent that sends one (none of these three did when checked).

### 6.9 Agent tree tools (MCP)

`burrowd` exposes a small read-only MCP server (stdio or HTTP) that every Burrow-launched `claude` gets via `--mcp-config` *in addition to* the user's own servers:

- `burrow_search(query, agent?, folder?, topic?, state?, since_days?, limit?, full_text?)` → threads whose title, summary, folder, topic or (by default) transcript holds every word, latest first, with a snippet. Transcripts read: the latest 400 within 90 days unless `since_days` says otherwise.
- `burrow_sessions(agent?, folder?, topic?, state?, since_days?, limit?)` → recent sessions across topics and agents.
- `burrow_tree(id?)` → a thread's tree (this thread's by default): ids, agent, parent, quote, title, state, colour.
- `burrow_read_thread(id, max_chars?, offset?, tools?)` → any thread's transcript as text (assistant/user messages; tool calls summarised), in pages: the end by default, from `offset` on when given.
- `burrow_topics()` → the topics, latest first: id, name, sessions, last active, brief; this thread's marked.
- `burrow_topic(topic?)` → a topic's sessions (this thread's topic by default; an id or a name; `"none"` for sessions without one): each root's id, title, agent, state, last answer and branches, and the topic's brief.

Lets the user say "combine what the three branches under this reply found", or start a new session on a topic and have the agent gather what earlier sessions did. The reading rule (docs/PROFILES.md) holds: agents that aren't cleared for work (all but Copilot and Codex by default) aren't shown work sessions, work topics, nor their briefs. With work windows on, the lists keep to the caller's own profile unless `profile` asks for `work`, `hobby` or `all`; that argument only exists then.

`burrowd mcp --agent <backend> [--profile work|hobby]` serves the same tools without a thread, for an agent started in a terminal.

### 6.10 Mobile (web build first, APK later)

- No sidebars; **highlights are the primary navigation**. Tapping a highlight pushes the child view; swipe/back returns to the parent at the highlight.
- Left bar becomes a drawer with the same Active + Trees sections. Right bar is omitted.
- Selection uses native-feeling long-press + handles; Branch button floats above.

## 7. Settings (v1)

Show all Claude Code sessions (on, D14) · font (Noto Sans, else Inter) · reply font (sans/serif) · model and effort for new sessions · return to parent after sending (on) · open child as split/full (split on desktop) · sound (on, subtle) · default permission mode (inherit) · idle process timeout (5 min) · listen address/token · theme.

## 8. Protocol sketch (`burrow-protocol`)

Client → daemon: `ListTrees`, `OpenThread{id}`, `NewSession{cwd}`, `SendMessage{thread, text, attachments?}` (files on the daemon's machine; images go to the model as image blocks, other files as paths after the text; `NewSession`, `Fork` and `Checkpoint` take them too), `Interrupt{thread}`, `Fork{parent, message_uuid, start, end, quote, prefix, suffix, text}`, `Checkpoint{parent, at?, text}` (D13; `at` = a message of the turn to fork after, default the latest), `EditMessage{thread, message, text}` (no longer sent by the clients, §6.2c), `SetMain{thread, on}` (§6.2d), `AnswerPermission{thread, req, allow}`, `MarkRead{thread}`, `RerollColor{thread}`, `SetMarked{thread, on}`, `Conclude{thread}`, `SetConclusion{thread, message}`, `ListImportable`, `Import{backend, session_id}`, `GetSettings`/`SetSetting`, `GetImage{thread, message, index, max_px?}` (a transcript image, or its thumbnail, answered with `Image{..}`), `GetLinkedImage{thread, src, max_px?}` (an image file a message shows with `![alt](src)`, read from the daemon's disk).

Daemon → client: `Snapshot{trees, active}`, `ThreadUpdated{thread}`, `Transcript{thread, messages}`, `Delta{thread, message_uuid, text}`, `MessageComplete{..}`, `ToolEvent{..}`, `PermissionRequest{..}`, `Error{..}`. Events carry a monotonically increasing `seq`; on reconnect the client sends its last `seq` and gets a fresh `Snapshot` (no replay log needed in v1).

## 9. Testing

- `fake-claude` binary: speaks the stream-json protocol, writes realistic JSONL to a temp `CLAUDE_CONFIG_DIR`, supports `--resume`, `--fork-session`, `--resume-session-at`, scripted replies, delays, permission requests and errors. (Idea from closeup1202/tangent's fake-claude harness.) All daemon tests run against it; `BURROW_CLAUDE_BIN` selects the binary.
- Fixture JSONL files covering compaction boundaries, sidechains, queued messages, tool turns — the fork-point rules in §5.3 are unit tests.
- Daemon integration tests over the WebSocket protocol.
- UI: Rune's test harness / screenshot tests where available. Manual checks listed per milestone.
- Real-`claude` smoke test behind a feature flag / env var, run only on a machine with a logged-in `claude`.

## 10. Milestones

### M0 — Rune prototype (1 day, decides D9)

Standalone `burrow-ui` spike with canned + `fake-claude` content:

1. Stream a long Markdown reply (paragraphs, lists, code, table) token by token.
2. Select across blocks while streaming; Branch button at the selection.
3. Persist highlight as source offsets; reload app; highlight comes back in place.
4. Highlight states: grey pulse, border, colour.
5. Builds and runs on Wayland **and** as the web build in Android Chrome (WebGPU) over the LAN.
6. Separately, on a real machine: `claude -p` stream-json with `--permission-mode auto` works headless, and `--resume-session-at` + `--fork-session` produce a correct fork on the installed `claude` version.

**Pass** → Rune. **Fail** on 1–5 → Tauri 2 + SolidJS (CSS Custom Highlight API / `<mark>`, TreeWalker for offsets), same daemon and protocol.

Note for a cloud worker: items 5 and 6 need the user's hardware/login. Build everything, run what can run headless (unit tests, web build compiles, fake-claude flows), and leave a `M0-CHECKLIST.md` with exact commands for the user to run the rest.

### M1 — Daemon + Claude adapter

Workspace, protocol crate, SQLite store, Claude adapter (start/resume/fork/stream/permissions/interrupt/idle kill), JSONL reader, fake-claude, tests. CLI `burrowd` + a debug client is enough to verify.

### M2 — v1 UI

Everything in §6 except mobile polish: conversation view, highlights + fork flow, split/full child, breadcrumb/up, both sidebars incl. Active, colours, cues, marking and conclusions, import browser, settings.

### M3 — Tree MCP + mobile web

§6.9 tools; §6.10 web build served by the daemon; token auth; Tailscale how-to in README.

### v2

Codex adapter (`codex app-server` JSON-RPC, `thread/fork` with `lastTurnId`; protocol crate in openai/codex `codex-rs`), per-branch git worktrees for forks switched to "act" mode, NAS hosting, Android APK, more than one thread per passage.

## 11. Repo housekeeping (step 0)

In this repo (github.com/thepycoder/burrow):

1. Tag current `main` as `opencode-plugin-spike`.
2. Move `plugin/`, `spike/`, `SPIKE.md` and the old `README.md` into `archive/opencode-plugin-spike/`.
3. New `README.md`: one paragraph + link to this spec.
4. Start the Cargo workspace at the root.

## 12. References

Borrow ideas/code (check licences):

- **crmapache/amazing-claude-code** (Elastic License 2.0 — *ideas only, no code*): one stream-json process per conversation with `--permission-prompt-tool stdio`; fork via `--resume P --fork-session --resume-session-at`; cut point captured at click time (`ForkOrigin.kt`); persisted fork seam (`ForkBook.kt`); status dots.
- **serban-cercelescu/Agentree** (MIT): `electron/fork.ts` (CLI fork quirks), `electron/transcripts.ts` (JSONL parser), `electron/providers/codex.ts` (Codex fork-at-turn).
- **closeup1202/tangent** (MIT): highlight → nested twigs → bring-back UX and prompts; fake-claude test harness. (Its anchoring by text probe is fragile — we use offsets.)
- **slopus/happy** (MIT): `CLAUDE_CODE_ENTRYPOINT` so SDK-started sessions show in `claude --resume`; relay/push design for later.
- **anomalyco/opencode** (MIT): `packages/core/src/plugin/provider/claude-agent/` (checkpoint-hash sync, fork verification), `packages/app/src/session/timeline/quote*.ts(x)` (quote anchoring with exact offsets).
- **anomalyco/rune** (MIT): `crates/rune-kit` Markdown `selectable`, `highlights(..)`, `on_selection_change`, `selection_rects`; `ANDROID.md`. Pre-1.0, pin a git rev, no PRs accepted upstream. **anomalyco/opencode-rune** is a real-world Rune chat app to learn from.
- **thepycoder/rabbithole** (fork of shlokkhemani/rabbithole, MIT): the original highlight-to-branch canvas; `src/core/hole/node.js` (anchor/origin model), `src/core/hole/context.js` (lineage context).
- Policy: code.claude.com/docs/en/legal-and-compliance — running the unmodified `claude` binary with one's own subscription is permitted; never handle the OAuth token.
