#!/usr/bin/env bash
# Installs Burrow for the current user on Linux, with a desktop launcher:
#
#   ~/.local/bin/burrow                 launcher (starts burrowd if needed, opens the window)
#   ~/.local/bin/burrowd, burrow-ui     release builds
#   ~/.local/share/applications/burrow.desktop
#   ~/.local/share/icons/hicolor/scalable/apps/burrow.svg
#
#   scripts/install-desktop.sh              build and install
#   scripts/install-desktop.sh --no-build   install what target/release already has
#   scripts/install-desktop.sh --uninstall  remove all of the above (not your data)
#
# PREFIX overrides ~/.local. Run it again after pulling to update.
set -euo pipefail
cd "$(dirname "$0")/.."
PREFIX=${PREFIX:-$HOME/.local}
BIN=$PREFIX/bin
APPS=$PREFIX/share/applications
ICONS=$PREFIX/share/icons/hicolor/scalable/apps

refresh() {
  update-desktop-database "$APPS" >/dev/null 2>&1 || true
  if command -v kbuildsycoca6 >/dev/null 2>&1; then
    kbuildsycoca6 >/dev/null 2>&1 || true
  fi
}

if [[ "${1:-}" == "--uninstall" ]]; then
  "$BIN/burrow" --stop 2>/dev/null || true
  rm -f "$BIN/burrow" "$BIN/burrowd" "$BIN/burrow-ui" "$APPS/burrow.desktop" "$ICONS/burrow.svg"
  refresh
  echo "Burrow removed. Your threads and token stay in ~/.local/share/burrow."
  exit 0
fi

if [[ "${1:-}" != "--no-build" ]]; then
  cargo build --release -p burrowd
  (cd crates/burrow-ui && cargo build --release)
fi

# A running daemon keeps the old binary; restart it after the update.
was_running=false
if pgrep -u "$(id -u)" -x burrowd >/dev/null; then
  was_running=true
fi

install -Dm755 target/release/burrowd "$BIN/burrowd"
install -Dm755 crates/burrow-ui/target/release/burrow-ui "$BIN/burrow-ui"
install -Dm755 scripts/burrow "$BIN/burrow"
install -Dm644 packaging/linux/burrow.svg "$ICONS/burrow.svg"
mkdir -p "$APPS"
sed "s|@BIN@|$BIN|g" packaging/linux/burrow.desktop.in >"$APPS/burrow.desktop"
chmod 644 "$APPS/burrow.desktop"
refresh

echo "Installed Burrow to $BIN; it's in your application menu as \"Burrow\"."
if $was_running; then
  echo "burrowd was running the old version: stop it with \`burrow --stop\` (this interrupts running branches); the next launch starts the new one."
fi
