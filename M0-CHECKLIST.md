# M0 checklist: what still needs your hardware or login

SPEC §10 M0 asks for six checks. A cloud session (no screen, no GPU, no Claude login) ran everything it could. This file lists the rest, with exact commands. Run them from the repo root on your laptop.

## Already verified in the cloud session

| M0 item | How it was verified |
|---|---|
| 1. Long Markdown reply (paragraphs, lists, code, table) renders | Headless `--snap` through lavapipe: `docs/screenshots/m0-demo-dark.png` |
| 2. Select → Branch button at the selection | Headless Rune runtime test that does a real pointer drag. It goes through `on_selection_change`, the source locator, the overlap check, the floating toolbar and "Explain this", and ends in a `Fork` request (`crates/burrow-ui/tests/headless.rs`). |
| 3. Highlight persisted as source offsets survives a restart | Daemon test `persistence_across_restart_and_idle_resume`. The UI paints straight from the stored offsets. |
| 4. Highlight states | Screenshot shows all of them: grey (running), grey + border (needs input), grey + red ring (error), identity colour (done). There is no pulse animation and no unread dot yet (see HANDOFF.md). |
| SPEC §11 housekeeping | Spike moved to `archive/opencode-plugin-spike/`, new README, Cargo workspace at the root. The tag still needs pushing (step 0 below). |
| 6. `claude -p` stream-json with `--permission-mode auto` runs headless. `--resume P --fork-session --resume-session-at U --session-id NEW` produces a correct fork. | Run against the **real `claude` 2.1.333 binary**, pointed at a local mock of the Messages API (`tools/mock-anthropic/server.mjs`, dummy key, no network). Results below. |

Findings from the real binary (2.1.333):

- **Fork cut.** The fork copies the chain up to and including `U`, keeping the uuids and rewriting `sessionId`. The new prompt's parent is `U`. A later parent turn does **not** leak into the fork.
- **Pre-assigned ids.** `--session-id` together with `--fork-session` is honoured.
- **Throwaway forks.** `--no-session-persistence` with a fork writes no file. Bring-back relies on this.
- **Permissions.** `--permission-prompt-tool stdio` sends `control_request` / `can_use_tool`. Allow and deny both work.
- **Interrupt.** Sending `control_request` / `interrupt` keeps the partial reply and writes `[Request interrupted by user]`. `result` is `error_during_execution` with `terminal_reason: aborted_streaming`. The process stays alive and takes the next turn.
- **Init per turn.** `system/init` is emitted at the start of **every** turn, not only the first.
- **MCP config.** `--mcp-config` with `burrowd mcp` works: the model is offered `mcp__burrow__burrow_tree`.
- **Entrypoint.** Without `CLAUDE_CODE_ENTRYPOINT`, records carry `"entrypoint": "sdk-cli"`.

## Verified on the laptop (2026-12-01)

Arch/CachyOS, KDE Plasma (Wayland), AMD GPU, system Rust 1.100 (no rustup), `claude` 2.1.331 signed in.

| Item | Result |
|---|---|
| 5. Desktop window (Wayland) | **Pass.** `burrow-ui --addr …` opens a native window with client-side decorations. It fills from the daemon, streams, selection gives Branch / Explain this, highlights come back after a restart, and `--demo` shows every state. Rune builds with Rust 1.100 even though it pins 1.99.1. |
| 6a. Real model, your login | **Pass.** `burrowd doctor` is OK. `BURROW_REAL_CLAUDE=login … real_claude_scenario` passes (start → resume → fork → list, haiku, ~20 s). |
| AskUserQuestion over stdio (HANDOFF item) | **Pass** with real `claude` + haiku, answered through the UI: `updated_input.answers = {question: label}` is accepted. |
| 6b. Sessions in `claude --resume` / desktop app | **Open (yours).** One Burrow session now exists with the repo as cwd (`~/.claude/projects/-home-victor-Projects-burrow/4dc4b65d-….jsonl`, prompt "burrow m0 check: reply with just the word hi"). `claude --resume` in a terminal stopped at the folder-trust prompt, and I didn't accept that for you. Burrow sessions carry `"entrypoint": "sdk-cli"`, while desktop-app sessions carry `"claude-desktop"`. Check both lists, and try `BURROW_CLAUDE_ENTRYPOINT=cli` if they're missing. |
| 5b. Web build on the phone | **Blocked:** no `wasm32` target for the system Rust. Run `sudo pacman -S rust-wasm` (or install rustup), then follow 5b below. The web transport is written (`crates/burrow-ui/src/web.rs`) but has never been compiled. |
| 0. Spike tag | **Open:** not pushed (an outward action; left for you). |

## To run on your laptop

### 0. Push the spike tag (SPEC §11 step 1)

The cloud session's git proxy refuses tag pushes (HTTP 403), so the tag `opencode-plugin-spike` is not on GitHub yet. It must point at the old `main`, `0778f4c`:

```bash
git fetch origin && git tag opencode-plugin-spike 0778f4c
```

```bash
git push origin opencode-plugin-spike
```

### 6a. Real model, your login (a few cents, uses haiku)

```bash
cargo run -p burrowd -- doctor
```

```bash
BURROW_REAL_CLAUDE=login cargo test -p burrow-adapter --test live real_claude_scenario -- --nocapture
```

This runs start → resume → fork-at-turn-1 → list against the real API. Sessions land in a temp cwd under your real `~/.claude/projects`, so delete them afterwards if you like.

To repeat the cloud session's mock-API runs (needs `node`, no login):

```bash
BURROW_REAL_CLAUDE=mock cargo test -p burrow-adapter --test live real_claude_scenario
```

```bash
BURROW_REAL_CLAUDE=mock cargo test -p burrowd --test daemon real_claude_via_mock_api
```

### 6b. Do Burrow sessions show up in Claude Code? (SPEC §5.2)

```bash
scripts/dev-daemon.sh --real
```

Then, in another terminal:

```bash
export BURROW_DATA_DIR=/tmp/burrow-dev/data
```

```bash
cargo run -p burrow-debug -- --addr 127.0.0.1:7979 new /tmp/burrow-dev/work "say hi" --mode auto
```

```bash
cd /tmp/burrow-dev/work && claude --resume
```

- [ ] The session is listed in `claude --resume`.
- [ ] It is listed in the Claude desktop app.
- [ ] Its forks are listed too. They are real sessions; the spec accepts this.

If they are not listed, try `BURROW_CLAUDE_ENTRYPOINT=cli scripts/dev-daemon.sh --real`. The daemon passes that value through as `CLAUDE_CODE_ENTRYPOINT`.

### 5. Desktop window (Wayland / X11)

Rune needs Rust 1.99.1, which rustup installs automatically from `crates/burrow-ui/rust-toolchain.toml`. It also needs these system packages:

```bash
sudo apt install libxkbcommon-dev libwayland-dev
```

```bash
scripts/dev-daemon.sh
```

```bash
cd crates/burrow-ui && BURROW_DATA_DIR=/tmp/burrow-dev/data cargo run -- --addr 127.0.0.1:7979
```

- [ ] The window opens and the left bar fills from the daemon.
- [ ] Type `Review this PR [[long]] [[slow]]` in the composer. It streams token by token (item 1).
- [ ] While it streams, drag-select across a paragraph and a list item. The Branch button appears at the selection (item 2).
- [ ] Branch, type a question, press Enter. The child runs and the highlight turns grey. When the child finishes, the highlight takes its colour.
- [ ] Quit and restart `burrow-ui`. The highlight is back in place (item 3).
- [ ] `burrow-ui --demo` shows every highlight state without a daemon (item 4).

### 5b. Web build in Android Chrome (WebGPU)

The wasm32 build of the skeleton compiled in the cloud session. The web transport (`web_sys::WebSocket`, `src/web.rs`) has been written since but not compiled yet, so expect a small fix or two on the first wasm build. `start()` connects to the daemon that served the page, using `?token=` from the URL.

```bash
sudo pacman -S rust-wasm
```

```bash
cd crates/burrow-ui && RUSTFLAGS='-C link-arg=-zstack-size=2097152 --cfg getrandom_backend="wasm_js"' cargo build --lib --target wasm32-unknown-unknown
```

```bash
cargo install wasm-bindgen-cli --version "$(grep -A1 'name = "wasm-bindgen"' crates/burrow-ui/Cargo.lock | grep version | cut -d'"' -f2)" --locked
```

```bash
git clone https://github.com/anomalyco/rune ../rune && git -C ../rune checkout 7515dc3932a810ffd8f5621b499ec7f6f3ba247c
```

```bash
cd crates/burrow-ui && ../../../rune/scripts/web-build.sh burrow-ui --out ../../target/web
```

```bash
cargo run -p burrowd -- serve --listen 0.0.0.0:7878 --web-root target/web
```

Then open `http://<laptop LAN IP>:7878/` on the phone.

- [ ] It renders in Android Chrome. Use HTTPS (e.g. `tailscale serve`) if WebGPU refuses plain HTTP on a non-localhost host.
- [ ] Long-press selection gives handles and the Branch button.

**Pass/fail (SPEC §10).** If items 1–5 fail on Rune, the fallback is Tauri 2 + SolidJS on the same daemon and protocol. Nothing in `burrowd`, `burrow-protocol` or `burrow-client` would change.
