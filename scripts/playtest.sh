#!/usr/bin/env bash
# Try this checkout's Burrow beside the installed one, on a copy of its data.
#
#   scripts/playtest.sh            # build, start the copy's burrowd, open its window
#   scripts/playtest.sh --fresh    # copy the installed Burrow's data again first
#   scripts/playtest.sh --stop     # stop the copy's burrowd
#
# What you do here (topics, archiving, settings) stays in the copy. The
# sessions themselves are the real ones: don't reply to the same session
# in both windows at once.
set -euo pipefail
cd "$(dirname "$0")/.."
SRC=${XDG_DATA_HOME:-$HOME/.local/share}/burrow
export BURROW_DATA_DIR=${BURROW_PLAYTEST_DIR:-${XDG_DATA_HOME:-$HOME/.local/share}/burrow-playtest}
ADDR=127.0.0.1:7980
PID=$BURROW_DATA_DIR/burrowd.pid

stop() {
  # Only the burrowd this script started.
  if [[ -f "$PID" ]] && [[ "$(readlink "/proc/$(cat "$PID")/exe" 2>/dev/null)" == *burrowd* ]]; then
    kill "$(cat "$PID")"
    sleep 0.5
  fi
  rm -f "$PID"
}

[[ "${1:-}" == "--stop" ]] && { stop; exit 0; }
cargo build --release -q -p burrowd
(cd crates/burrow-ui && cargo build --release -q)
stop
if [[ "${1:-}" == "--fresh" || ! -f "$BURROW_DATA_DIR/burrow.db" ]]; then
  mkdir -p "$BURROW_DATA_DIR"
  chmod 700 "$BURROW_DATA_DIR"
  rm -f "$BURROW_DATA_DIR"/burrow.db*
  sqlite3 "$SRC/burrow.db" ".backup '$BURROW_DATA_DIR/burrow.db'"
  # Its own address; the rest (dictation, agents) as installed.
  (umask 077; sed "s/^listen *=.*/listen = \"$ADDR\"/" "$SRC/config.toml" >"$BURROW_DATA_DIR/config.toml")
fi
setsid -f bash -c 'echo $$ >"$1"; exec ./target/release/burrowd serve --listen "$2"' _ "$PID" "$ADDR" \
  >>"$BURROW_DATA_DIR/burrowd.log" 2>&1 </dev/null
for _ in $(seq 1 50); do
  (exec 3<>"/dev/tcp/${ADDR%:*}/${ADDR##*:}") 2>/dev/null && break
  sleep 0.1
done
exec ./crates/burrow-ui/target/release/burrow-ui --addr "$ADDR"
