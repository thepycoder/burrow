# Burrow

Claude Code, but branching: read an agent's reply, select any passage, and fork a full new Claude Code session from that point, anchored to the highlight. Forks nest, run in the background, and stay reachable from the text that spawned them. Burrow drives the unmodified `claude` binary with your own login and setup; every thread is a real Claude Code session.

- Design: [SPEC.md](SPEC.md)
- Where the build stands and what's next: [HANDOFF.md](HANDOFF.md)
- Hardware/login checks still to run: [M0-CHECKLIST.md](M0-CHECKLIST.md)
- The earlier opencode-plugin spike: [archive/opencode-plugin-spike/](archive/opencode-plugin-spike/)

Workspace: `burrow-protocol` (wire types), `burrow-adapter` (Claude Code driver + JSONL parser), `burrowd` (daemon), `burrow-client` (UI-agnostic model), `burrow-debug` (CLI client), `fake-claude` (test double), and `crates/burrow-ui` (Rune app, separate workspace).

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

Open the UI with canned content, no daemon needed:

```bash
cd crates/burrow-ui && cargo run -- --demo
```
