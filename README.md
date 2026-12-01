# Burrow

Claude Code, but branching: read an agent's reply, select any passage, and fork a full new Claude Code session from that point, anchored to the highlight. Forks nest, run in the background, and stay reachable from the text that spawned them. Burrow drives the unmodified `claude` binary with your own login and setup; every thread is a real Claude Code session.

- Design: [SPEC.md](SPEC.md)
- Where the build stands and what's next: [HANDOFF.md](HANDOFF.md)
- Hardware/login checks still to run: [M0-CHECKLIST.md](M0-CHECKLIST.md)
- The earlier opencode-plugin spike: [archive/opencode-plugin-spike/](archive/opencode-plugin-spike/)

```bash
cargo test                       # daemon, adapter, protocol, client model (uses fake-claude)
cargo run -p burrowd -- serve    # daemon on 127.0.0.1:7878, prints the token
cargo run -p burrow-debug -- --help
```
