#!/usr/bin/env bash
# Run burrowd for UI development against fake-claude, in a throwaway data dir.
# Nothing touches your real ~/.claude or ~/.local/share/burrow.
#
#   scripts/dev-daemon.sh            # listens on 127.0.0.1:7979
#   scripts/dev-daemon.sh --real     # the real `claude` with your login and
#                                    # your real ~/.claude (costs tokens;
#                                    # sessions show up in `claude --resume`)
#
# Then, in another terminal:
#   export BURROW_DATA_DIR=/tmp/burrow-dev/data
#   cargo run -p burrow-debug -- --addr 127.0.0.1:7979 new /tmp/burrow-dev/work "Review this [[long]]" --mode auto
#   (cd crates/burrow-ui && BURROW_DATA_DIR=/tmp/burrow-dev/data cargo run -- --addr 127.0.0.1:7979)
#
# fake-claude prompt directives: [[long]] [[slow]] [[thinking]] [[tool:CMD]]
# [[question]] [[reply:TEXT]] [[error]] [[crash]] [[settings]] (the live
# model/effort/ultracode); FAKE_CLAUDE_REFUSE_CONTROL=1 makes it refuse live
# option changes (see crates/fake-claude).
set -euo pipefail
cd "$(dirname "$0")/.."
DEV=${BURROW_DEV_DIR:-/tmp/burrow-dev}
mkdir -p "$DEV/work" "$DEV/claude/projects"
cargo build -q -p burrowd -p fake-claude -p burrow-debug
export BURROW_DATA_DIR="$DEV/data"
if [[ "${1:-}" == "--real" ]]; then
  BIN=claude
else
  BIN="$PWD/target/debug/fake-claude"
  export CLAUDE_CONFIG_DIR="$DEV/claude"
  export FAKE_CLAUDE_DELAY_MS=${FAKE_CLAUDE_DELAY_MS:-15}
fi
echo "data: $BURROW_DATA_DIR  claude: $BIN  cwd for sessions: $DEV/work"
exec ./target/debug/burrowd serve --listen 127.0.0.1:7979 --claude-bin "$BIN"
