# Burrow

**Claude Code, but branching.** Read an agent's reply, select any passage, and fork a full new Claude Code session from that point, anchored to the highlight. Forks nest, run in the background, and stay one click away from the text that spawned them.

Burrow drives the unmodified `claude` binary with your own login and setup, so every thread is a real Claude Code session: same tools, same `CLAUDE.md`, same MCP servers, resumable with `claude --resume`.

![Burrow on the desktop: a review with highlighted passages, each one a branch](docs/screenshots/desktop-highlights.png)

## Why

A good agent reply raises several questions at once. In a linear chat you ask them one by one, and each answer pushes the original further up and fills the context with tangents. In Burrow each question gets its own session, forked from exactly the passage it is about. The parent stays clean, the branches run in parallel, and you can see at a glance which ones are running, waiting on you, or done.

## Features

- **Branch from a highlight.** Select text in any reply, ask your question, and a forked session starts from that turn with the passage quoted. The passage stays highlighted in the parent, coloured by the branch's state.
- **Checkpoints.** Branch from the end of a reply without selecting anything, to try several directions from a good overview while keeping it as it is.
- **Split view.** Open a branch beside its parent, follow the breadcrumb, or go **Up** to where it came from.
- **Bring back.** A branch summarizes its findings into the parent's composer as an editable chip. Nothing is sent, and the branch's own history is untouched.
- **Mirrors Claude Code.** Every Claude Code session (CLI or desktop app) shows up in Burrow, grouped by project, and stays in sync live. Switch between the two at any moment.
- **GitHub Copilot CLI too.** Run any new session on Copilot instead (its models, your Copilot sign-in); branching works the same. See [docs/COPILOT.md](docs/COPILOT.md).
- **And Codex.** Or run it on OpenAI's Codex CLI (its models, your ChatGPT or API sign-in), with branching, editing in place and mirroring of your Codex sessions. See [docs/CODEX.md](docs/CODEX.md).
- **And Google Antigravity (experimental).** Or on Google's Antigravity CLI (`agy`, Gemini models, your Google sign-in), driven over `agy acp`. Tested on agy 1.5.25; branching needs 1.5.23+ and starts in a conversation's last turn only. See [docs/ANTIGRAVITY.md](docs/ANTIGRAVITY.md).
- **And OpenCode.** Or on [OpenCode](https://opencode.ai), with any of the hundreds of models its providers offer (OpenRouter, OpenAI, Copilot, local...), picked with search and grouped by provider. Branching starts in a session's last turn only. See [docs/OPENCODE.md](docs/OPENCODE.md).
- **Background work.** Branches keep running after you close the window; a tray icon shows the daemon is up. Background commands, workflows and every agent's subagents get their own panel: open a subagent to read its trace, or stop one task alone (Claude, Codex).
- **The agent's plan.** When the agent keeps a to-do list (Claude's task list, Codex's plan, Antigravity's steps, Copilot's todos, OpenCode's todowrite), a "Plan 2/5" panel above the composer shows the step it is at and unfolds to every step.
- **Open in your editor.** One click opens the folder the agent is working in right now (worktrees included) in VS Code, Cursor, Zed, another editor or your file manager, remembered per project; files in the conversation open at their line.
- **Phone client.** The daemon serves a light web client, so you can read, branch and reply from your phone over Tailscale.
- **Remote machines.** Open a window on any machine you can `ssh` to: Burrow installs and starts its daemon there by itself, and your agents run on that machine.
- **Quota at a glance.** The agent list and the model picker show how much of each agent's subscription limits is used (5-hour, weekly, monthly), red from 90%, with the reset times. See [Agent usage](#agent-usage).
- **Context at a glance.** A ring beside the model picker fills as the thread's context window fills, amber from 70% and red from 90%; hover it (or tap it on the phone) for "84k of 200k tokens". Every agent reports it.
- **Voice dictation** on desktop and phone, through any OpenAI-compatible speech-to-text API.
- **The usual agent controls:** permission prompts and modes, question forms (every agent's multiple-choice questions show as a card), model and effort per thread, edit a sent prompt in place, queued replies (sent into the running turn when the agent can take them), images and pasted screenshots, archive.
- **Tree-aware agents.** Each session gets `burrow_tree`, `burrow_read_thread`, `burrow_topics` and `burrow_topic` MCP tools, so an agent can read its sibling branches, or the other sessions of its topic, when you ask it to.
- **Fast and local.** A Rust daemon with SQLite and a native GPU-rendered UI. Nothing leaves your machine beyond what the agent CLI itself sends (and dictation audio, if you set it up).

<table>
<tr>
<td><img src="docs/screenshots/desktop-branch.png" alt="A branch open beside its parent"></td>
<td><img src="docs/screenshots/desktop-tasks.png" alt="Background tasks panel"></td>
</tr>
<tr>
<td align="center">A branch open beside its parent</td>
<td align="center">Background commands and workflows</td>
</tr>
</table>

### On the phone

<table>
<tr>
<td><img src="docs/screenshots/phone-thread.png" width="200" alt="A reply with its branches highlighted"></td>
<td><img src="docs/screenshots/phone-select.png" width="200" alt="Selecting a passage to branch from"></td>
<td><img src="docs/screenshots/phone-branch.png" width="200" alt="Inside a branch"></td>
<td><img src="docs/screenshots/phone-drawer.png" width="200" alt="Sessions grouped by project"></td>
</tr>
<tr>
<td align="center">Highlights</td>
<td align="center">Select to branch</td>
<td align="center">Inside a branch</td>
<td align="center">Sessions</td>
</tr>
</table>

## Requirements

- Linux (developed on KDE Plasma under Wayland; GNOME works, the tray icon needs the AppIndicator extension).
- [Claude Code](https://docs.anthropic.com/en/docs/claude-code) installed and logged in, and/or the [GitHub Copilot CLI](docs/COPILOT.md) or the [Codex CLI](docs/CODEX.md), or the [Antigravity CLI](docs/ANTIGRAVITY.md), or [OpenCode](docs/OPENCODE.md).
- A Rust toolchain (`rustup`; the UI pins its own version in `crates/burrow-ui/rust-toolchain.toml`).

## Install (Linux, with a desktop launcher)

Builds release binaries and installs `burrow`, `burrowd` and `burrow-ui` into `~/.local/bin`, plus an application-menu entry and icon:

```bash
scripts/install-desktop.sh
```

The **Burrow** launcher starts `burrowd` in the background when it isn't running, using your `claude` login and `~/.claude`, then opens the window. The daemon keeps running after you close the window, so branches keep working, and shows a Burrow icon in the system tray (KDE Plasma, or GNOME with the AppIndicator extension) while it runs: click it to open the window again. Stop the daemon from the tray icon's menu, the launcher's "Stop the Burrow daemon" action, or:

```bash
burrow --stop
```

Its log is `~/.local/state/burrow/burrowd.log`. Run the install script again after pulling to update. `--uninstall` removes the binaries and the launcher but keeps your threads in `~/.local/share/burrow`.

## Use it from your phone

`burrowd` serves a light web client at `/`. The simplest secure setup is Tailscale: put the daemon behind `tailscale serve`, which gives it an HTTPS address on your tailnet (the phone's microphone only works over HTTPS):

```bash
tailscale serve --bg 7878
```

Then print the link for that address and scan the QR code with your phone:

```bash
burrowd token --qr --host https://<machine>.<tailnet>.ts.net
```

The page keeps the token, so after the first visit you can add it to the home screen. Without Tailscale, `burrowd serve --listen <ip>:7878` and `burrowd token --qr --host <ip>` work too, over plain http (dictation then falls back to the phone's recorder app).

## Work on another machine

The server icon at the bottom of the left bar (or `burrow --remote <host>`) opens a window on another Linux machine over SSH. It lists the hosts in your `~/.ssh/config`, and you can type any `user@host`. The first time, Burrow uploads its daemon to `~/.local/share/burrow/bin/` on that machine and starts it. After that, each window reuses the running daemon, and replaces it when your build changes. The daemon only listens on that machine's loopback, and the window reaches it through an `ssh -L` tunnel that comes back by itself after sleep or a network change.

The window lists which agents the machine has: Claude Code, GitHub Copilot, Codex, Antigravity and OpenCode, with their versions and whether they're signed in. It only offers the ones that are installed. Attachments and pasted screenshots are uploaded to the machine.

What it needs:

- Key-based SSH login. Burrow can't answer a password prompt, so `ssh <host>` must work without one. Accept a new host's key once in a terminal.
- The agent CLIs installed and signed in on that machine (`claude`, `copilot`, `codex`, `agy`). The daemon looks for them on the PATH of your login shell there, and in the usual places (`~/.local/bin`, nvm, npm, bun).
- A static build of `burrowd` for older machines. With the musl Rust target installed (`sudo pacman -S rust-musl musl`), `scripts/install-desktop.sh` builds one that runs on any x86_64 Linux. Without it, machines get this computer's `burrowd`, which needs a C library at least as new as yours.

## Voice dictation

The mic in the composer (desktop and phone) records speech and types the words at the caret. The daemon sends the recording to a speech-to-text API: OpenAI's `gpt-4o-mini-transcribe` when `OPENAI_API_KEY` is set in its environment, otherwise Mistral's `voxtral-mini-latest` with `MISTRAL_API_KEY`. When the launcher starts the daemon without those variables, put the provider in `~/.local/share/burrow/config.toml` instead:

```toml
[dictation]
url = "https://api.mistral.ai/v1"  # any OpenAI-compatible base URL
model = "voxtral-mini-latest"
api_key = "..."                    # or api_key_env = "MISTRAL_API_KEY"
```

`burrowd doctor` shows which provider it found (never the key). Restart the daemon after changing it. On the desktop the mic needs `pw-record`, `parecord` or `arecord`; set `BURROW_RECORDER` (a command line with `{file}`) to use something else.

## Agent usage

The daemon reads how much of each agent's quota is used every 5 minutes, and again a few seconds after one of its turns ends:

| Agent | Source |
|---|---|
| Claude | `api.anthropic.com/api/oauth/usage` with Claude Code's sign-in (`~/.claude/.credentials.json`), as `/usage` shows it. Undocumented. |
| Codex | the `rate_limits` of the newest rollout in `~/.codex/sessions`, so as of your last Codex turn |
| GitHub Copilot | `api.github.com/copilot_internal/user` with the GitHub CLI's token (or `COPILOT_GITHUB_TOKEN`, `GH_TOKEN`, `GITHUB_TOKEN`): monthly premium requests. Undocumented. |
| Antigravity | `agy usage --json`, per model group |

OpenCode has none: its providers each bill their own way. Put `usage = false` at the top of `config.toml` to turn it off.

## How it's built

`burrowd` is a daemon that owns the session tree and drives one `claude -p` (or `copilot --acp`, `codex app-server` or `agy acp`) process per active thread. The desktop app and the phone client are thin clients over its WebSocket API.

Workspace: `burrow-protocol` (wire types), `burrow-adapter` (Claude Code, Copilot and Codex drivers, session parsers), `burrowd` (daemon), `burrow-client` (UI-agnostic model), `burrow-debug` (CLI client), `fake-claude` (test double), and `crates/burrow-ui` (Rune app, separate workspace).

- Design: [SPEC.md](SPEC.md)
- Where the build stands and what's next: [HANDOFF.md](HANDOFF.md)
- Hardware/login checks still to run: [M0-CHECKLIST.md](M0-CHECKLIST.md)
- The earlier opencode-plugin spike: [archive/opencode-plugin-spike/](archive/opencode-plugin-spike/)

## Development

Run the daemon, adapter, protocol and client-model tests (they use fake-claude):

```bash
cargo test
```

Check the `claude`, `copilot` and `codex` installs (version, flags, sign-in):

```bash
cargo run -p burrowd -- doctor
```

Start the daemon on 127.0.0.1:7878; it prints the token on first run:

```bash
cargo run -p burrowd -- serve
```

Start a daemon backed by fake-claude, for UI work:

```bash
scripts/dev-daemon.sh
```

Open the UI against the daemon (it reads the token from the daemon's config):

```bash
cd crates/burrow-ui && cargo run
```

Open the UI with canned content, no daemon needed:

```bash
cd crates/burrow-ui && cargo run -- --demo
```
