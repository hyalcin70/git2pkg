#!/usr/bin/env bash
# git2pkg - clean uninstallation.
# Reads the installation path from the start-menu entry, if present.
set -euo pipefail

BOLD=$'\033[1m'
RESET=$'\033[0m'
DESKTOP_DIR="$HOME/.local/share/applications"
# Seit der Trennung vom Paket heisst der Benutzereintrag `git2pkg-local.desktop`;
# der alte Name wird weiterhin aufgeraeumt.
DESKTOP_FILE="$DESKTOP_DIR/git2pkg-local.desktop"
LEGACY_DESKTOP_FILE="$DESKTOP_DIR/git2pkg.desktop"
ICON_FILE="$HOME/.local/share/icons/hicolor/256x256/apps/git2pkg.png"

say() { printf '%s\n' "$*"; }
bold() { printf '%s%s%s\n' "$BOLD" "$1" "$RESET"; }
is_yes() {
  case "${1,,}" in
    j|ja|y|yes) return 0 ;;
    *) return 1 ;;
  esac
}

BINARY=""
ENTRY_FILE=""
for entry in "$DESKTOP_FILE" "$LEGACY_DESKTOP_FILE"; do
  if [[ -f "$entry" ]]; then
    ENTRY_FILE="$entry"
    break
  fi
done
if [[ -n "$ENTRY_FILE" ]]; then
  exec_line=$(grep -m1 '^Exec=' "$ENTRY_FILE" || true)
  if [[ -n "$exec_line" ]]; then
    BINARY=${exec_line#Exec=}
    BINARY=${BINARY#\"}
    BINARY=${BINARY%\"}
    BINARY=$(printf '%s' "$BINARY" | sed -E 's/[[:space:]]+%[A-Za-z].*$//; s/[[:space:]]+$//')
  fi
fi

if [[ -z "$BINARY" ]]; then
  say "No start-menu entry with a path was found."
  printf "Please enter the path of the binary to remove (default ./git2pkg): "
  read -r BINARY
  BINARY=${BINARY:-./git2pkg}
  case "$BINARY" in
    "~/"*) BINARY="$HOME/${BINARY#\~/}" ;;
  esac
  if [[ "$BINARY" != /* ]]; then
    BINARY="$PWD/$BINARY"
  fi
fi

say ""
say "Found:"
say "  Binary:       $BINARY"
if [[ -n "$ENTRY_FILE" ]]; then
  say "  Menu entry:   $ENTRY_FILE"
else
  say "  Menu entry:   (none found)"
fi
say ""
printf "Remove these files? [y/N] "
read -r confirm
if ! is_yes "$confirm"; then
  say "Aborted - nothing was removed."
  exit 0
fi

if [[ -f "$BINARY" ]]; then
  rm -f -- "$BINARY"
  say "Removed: $BINARY"
else
  say "Binary was already gone: $BINARY"
fi

for entry in "$DESKTOP_FILE" "$LEGACY_DESKTOP_FILE"; do
  if [[ -f "$entry" ]]; then
    rm -f -- "$entry"
    say "Removed: $entry"
  fi
done
if [[ -n "$ENTRY_FILE" ]]; then
  if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$DESKTOP_DIR" >/dev/null 2>&1 || true
  fi
fi

if [[ -f "$ICON_FILE" ]]; then
  rm -f -- "$ICON_FILE"
  say "Removed: $ICON_FILE"
fi

say ""
bold "Uninstallation complete."
