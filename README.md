# Burrow

Claude Code, but branching: read an agent's reply, select any passage, and fork a full new Claude Code session from that point, anchored to the highlight. Forks nest, run in the background, and stay reachable from the text that spawned them. Burrow mirrors Claude Code: every Claude Code session (CLI or desktop app) shows up in Burrow, grouped by project, and stays in sync, so you can switch between the two at any moment. You can also branch from the end of a reply without highlighting anything (a *checkpoint*), to try several directions from a good overview while keeping it as it is. Burrow drives the unmodified `claude` binary with your own login and setup; every thread is a real Claude Code session.

- Design: [SPEC.md](SPEC.md)
- Where the build stands and what's next: [HANDOFF.md](HANDOFF.md)
- Hardware/login checks still to run: [M0-CHECKLIST.md](M0-CHECKLIST.md)
- The earlier opencode-plugin spike: [archive/opencode-plugin-spike/](archive/opencode-plugin-spike/)

Workspace: `burrow-protocol` (wire types), `burrow-adapter` (Claude Code driver + JSONL parser), `burrowd` (daemon), `burrow-client` (UI-agnostic model), `burrow-debug` (CLI client), `fake-claude` (test double), and `crates/burrow-ui` (Rune app, separate workspace).

## Install with a desktop launcher (Linux)

Builds release binaries and installs `burrow`, `burrowd` and `burrow-ui` into `~/.local/bin`, plus an application-menu entry and icon:

```bash
scripts/install-desktop.sh
```

The **Burrow** launcher starts `burrowd` in the background when it isn't running, using your `claude` login and `~/.claude`, then opens the window. The daemon keeps running after you close the window, so branches keep working. Stop it with the launcher's "Stop the Burrow daemon" action or:

```bash
burrow --stop
```

Its log is `~/.local/state/burrow/burrowd.log`. Run the install script again after pulling to update. `--uninstall` removes the binaries and the launcher but keeps your threads in `~/.local/share/burrow`.

## Voice dictation

The mic in the composer records speech and types the words at the caret. The daemon sends the recording to a speech-to-text API: OpenAI's `gpt-4o-mini-transcribe` when `OPENAI_API_KEY` is set in its environment, otherwise Mistral's `voxtral-mini-latest` with `MISTRAL_API_KEY`. When the launcher starts the daemon without those variables, put the provider in `~/.local/share/burrow/config.toml` instead:

```toml
[dictation]
url = "https://api.mistral.ai/v1"  # any OpenAI-compatible base URL
model = "voxtral-mini-latest"
api_key = "..."                    # or api_key_env = "MISTRAL_API_KEY"
```

`burrowd doctor` shows which provider it found (never the key). Restart the daemon after changing it. On the desktop the mic needs `pw-record`, `parecord` or `arecord`; set `BURROW_RECORDER` (a command line with `{file}`) to use something else.

## Development

Run the daemon, adapter, protocol and client-model tests (they use fake-claude):

```bash
cargo test
```

Check the `claude` install (version, flags, sign-in):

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
