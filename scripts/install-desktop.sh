#!/usr/bin/env bash
# Installs Burrow for the current user on Linux, with a desktop launcher:
#
#   ~/.local/bin/burrow                 launcher (starts burrowd if needed, opens the window)
#   ~/.local/bin/burrowd, burrow-ui     release builds
#   ~/.local/share/applications/burrow.desktop
#   ~/.local/share/icons/hicolor/scalable/apps/burrow.svg
#   ~/.local/share/burrow/remote-bin/burrowd-<cpu>   static builds the app sends to
#                                       remote hosts (needs the musl Rust target, e.g.
#                                       `sudo pacman -S rust-musl musl`)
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
  rm -f "$PREFIX"/share/icons/hicolor/*x*/apps/burrow.png
  refresh
  echo "Burrow removed. Your threads and token stay in ~/.local/share/burrow."
  exit 0
fi

if [[ "${1:-}" != "--no-build" ]]; then
  cargo build --release -p burrowd
  (cd crates/burrow-ui && cargo build --release)
fi

# Static burrowd builds for remote hosts ("Open a window on another
# machine"): any Linux of that CPU runs them, whatever its C library. One per
# musl Rust target installed; without any, hosts of this CPU get the build
# above, which needs a C library as new as this machine's.
REMOTE_BIN=${BURROW_DATA_DIR:-${XDG_DATA_HOME:-$HOME/.local/share}/burrow}/remote-bin
sysroot=$(rustc --print sysroot)
built_static=false
for arch in x86_64 aarch64; do
  target=$arch-unknown-linux-musl
  [[ -d "$sysroot/lib/rustlib/$target" ]] || continue
  if [[ "${1:-}" != "--no-build" ]]; then
    linker_var=CARGO_TARGET_$(echo "$target" | tr 'a-z-' 'A-Z_')_LINKER
    if [[ "$arch" != "$(uname -m)" && -z "${!linker_var:-}" ]]; then
      if command -v "$arch-linux-musl-gcc" >/dev/null 2>&1; then
        export "$linker_var=$arch-linux-musl-gcc" "CC_${target//-/_}=$arch-linux-musl-gcc"
      else
        echo "skipping $target: no $arch-linux-musl-gcc to link it with" >&2
        continue
      fi
    fi
    if ! cargo build --release -p burrowd --target "$target"; then
      echo "the static $arch build failed; remote $arch hosts won't get one" >&2
      continue
    fi
  fi
  if [[ -f "target/$target/release/burrowd" ]]; then
    install -Dm755 "target/$target/release/burrowd" "$REMOTE_BIN/burrowd-$arch"
    built_static=true
  fi
done
if ! $built_static; then
  echo "note: no musl Rust target installed, so remote hosts get this machine's burrowd," >&2
  echo "      which only runs where the C library is as new as here. For older hosts:" >&2
  echo "      sudo pacman -S rust-musl musl   (then run this script again)" >&2
fi

# A running daemon keeps the old binary; restart it after the update. (The
# one on the configured address: not dev or test daemons on other ports.)
was_running=false
if [[ "$(scripts/burrow --status)" == *"is listening"* ]]; then
  was_running=true
fi

install -Dm755 target/release/burrowd "$BIN/burrowd"
install -Dm755 crates/burrow-ui/target/release/burrow-ui "$BIN/burrow-ui"
install -Dm755 scripts/burrow "$BIN/burrow"
install -Dm644 packaging/linux/burrow.svg "$ICONS/burrow.svg"
# Bitmap sizes for whatever prefers them (rsvg-convert, from librsvg).
if command -v rsvg-convert >/dev/null 2>&1; then
  for size in 16 24 32 48 64 128 256 512; do
    dir="$PREFIX/share/icons/hicolor/${size}x${size}/apps"
    mkdir -p "$dir"
    rsvg-convert -w "$size" -h "$size" packaging/linux/burrow.svg -o "$dir/burrow.png"
  done
fi
mkdir -p "$APPS"
# The icon by absolute path: a running KWin/plasmashell keeps its scan of
# icon theme folders, so a name in a folder created after login (like
# hicolor/scalable) only resolves after logging out and in again.
sed -e "s|@BIN@|$BIN|g" -e "s|^Icon=burrow$|Icon=$ICONS/burrow.svg|" \
  packaging/linux/burrow.desktop.in >"$APPS/burrow.desktop"
# Work windows on (a [work] section in burrowd's config.toml, see
# docs/PROFILES.md): a second launcher, "Burrow Work", opens one.
DATA=${BURROW_DATA_DIR:-${XDG_DATA_HOME:-$HOME/.local/share}/burrow}
if grep -q '^\[work\]' "$DATA/config.toml" 2>/dev/null; then
  sed -e "s|^Name=Burrow$|Name=Burrow Work|" \
    -e "s|^GenericName=.*|GenericName=Burrow for work sessions|" \
    -e "s|^Exec=$BIN/burrow$|Exec=$BIN/burrow --work|" \
    -e "s|^StartupWMClass=burrow$|StartupWMClass=burrow-work|" \
    -e "s|^Keywords=|Keywords=work;|" \
    "$APPS/burrow.desktop" >"$APPS/burrow-work.desktop"
  chmod 644 "$APPS/burrow-work.desktop"
else
  rm -f "$APPS/burrow-work.desktop"
fi
chmod 644 "$APPS/burrow.desktop"
refresh

echo "Installed Burrow to $BIN; it's in your application menu as \"Burrow\"."
if $was_running; then
  echo "burrowd was running the old version: stop it with \`burrow --stop\` (this interrupts running branches); the next launch starts the new one."
fi
