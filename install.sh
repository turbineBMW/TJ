#!/usr/bin/env bash
# User-local install: binary, .desktop and icons. Root only to install missing system packages.
#   ./install.sh               -> build and install, then restart tj-host.service if it's running
#   ./install.sh --no-restart  -> leave the running host on the old version
set -euo pipefail

restart=true
for arg in "$@"; do
  case $arg in
    --no-restart) restart=false ;;
    -h|--help) sed -n '3,4p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown option: $arg (try --help)" >&2; exit 2 ;;
  esac
done

cd "$(dirname "$0")"
APP_ID=dev.turbinebmw.TJ
# gpui draws with Vulkan and reads the keyboard through xkbcommon; git lists project files
# and changes.
deps=(vulkan-icd-loader libxkbcommon libxkbcommon-x11 libxcb git)
if command -v pacman >/dev/null; then
  missing=$(pacman -T "${deps[@]}" || true)
  if [ -n "$missing" ]; then
    echo "installing missing packages: $missing"
    sudo pacman -S --needed $missing
  fi
else
  echo "not Arch: make sure these (or your distro's equivalents) are installed: ${deps[*]}"
fi
if ! command -v cargo >/dev/null; then
  echo "cargo is needed to build TJ: install Rust (pacman -S rust, or rustup)" >&2
  exit 1
fi
scripts/cargo-wayland build --locked --release
install -Dm755 target/release/tj ~/.local/bin/tj
# Launchers often lack ~/.local/bin on PATH, and .desktop files don't expand ~,
# so bake the absolute binary path into the installed copy.
mkdir -p ~/.local/share/applications
sed "s#^Exec=.*#Exec=$HOME/.local/bin/tj#" data/$APP_ID.desktop > ~/.local/share/applications/$APP_ID.desktop
chmod 644 ~/.local/share/applications/$APP_ID.desktop
for n in 16 32 48 64 128 256 512; do
  install -Dm644 data/icons/tj-$n.png ~/.local/share/icons/hicolor/${n}x${n}/apps/$APP_ID.png
done
# The scalable icon wraps the full-size art, so launchers that take an SVG over
# PNGs (Omarchy's does) draw it sharp at any size instead of an upscaled small PNG.
install -Dm644 data/icons/tj.svg ~/.local/share/icons/hicolor/scalable/apps/$APP_ID.svg
gtk4-update-icon-cache -q -t -f ~/.local/share/icons/hicolor 2>/dev/null || true
update-desktop-database ~/.local/share/applications 2>/dev/null || true
echo "installed: ~/.local/bin/tj"
# TJ drives Claude Code; it isn't a system package, so it's only checked for.
if ! command -v claude >/dev/null; then
  echo "note: the claude command (Claude Code) wasn't found; TJ needs it to run agents."
  echo "      Install it from https://docs.claude.com/en/docs/claude-code and run: claude auth login"
fi
# Last, since it can end this script: a terminal in TJ belongs to the service. There the restart
# is only queued, so systemd carries it out after the script is gone.
HOST=tj-host.service
if systemctl --user is-active --quiet "$HOST" 2>/dev/null; then
  if ! $restart; then
    echo "$HOST still runs the old version; restart it with: systemctl --user restart $HOST"
  else
    echo "restarting $HOST: its windows close and running turns stop; open TJ again to continue"
    if grep -q "/$HOST" /proc/self/cgroup 2>/dev/null; then
      systemctl --user restart --no-block "$HOST"
    else
      systemctl --user restart "$HOST"
    fi
  fi
fi
