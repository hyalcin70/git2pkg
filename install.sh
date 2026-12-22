#!/usr/bin/env bash
# git2pkg - interactive installation script.
# No hidden directories are used without asking the user first.
set -euo pipefail

BOLD=$'\033[1m'
RESET=$'\033[0m'
SOURCE="${CARGO_TARGET_DIR:-target}/release/git2pkg"
DESKTOP_DIR="$HOME/.local/share/applications"
# A distinct file name: a user entry called `git2pkg.desktop` would permanently
# shadow the entry of an installed package (XDG prefers ~/.local/share/
# applications), and the launcher would start the stale copy forever.
DESKTOP_FILE="$DESKTOP_DIR/git2pkg-local.desktop"
LEGACY_DESKTOP_FILE="$DESKTOP_DIR/git2pkg.desktop"
ICON_DIR="$HOME/.local/share/icons/hicolor/256x256/apps"
ICON_FILE="$ICON_DIR/git2pkg.png"
ASSET_ICON="assets/app_icon.png"

say() { printf '%s\n' "$*"; }
bold() { printf '%s%s%s\n' "$BOLD" "$1" "$RESET"; }
is_yes() {
  case "${1,,}" in
    j|ja|y|yes) return 0 ;;
    *) return 1 ;;
  esac
}

if [[ ! -f Cargo.toml ]]; then
  echo "Error: please run this script from the git2pkg project directory." >&2
  exit 1
fi

say "Building git2pkg in release mode …"
if ! cargo build --release; then
  echo "The build failed - nothing has been installed." >&2
  exit 1
fi

if [[ ! -f "$SOURCE" ]]; then
  echo "Error: $SOURCE was not found." >&2
  exit 1
fi

# The desktop folder is localized; `xdg-user-dir` answers $HOME when unset.
USER_DESKTOP=""
if command -v xdg-user-dir >/dev/null 2>&1; then
  USER_DESKTOP=$(xdg-user-dir DESKTOP 2>/dev/null || true)
fi
if [[ -z "$USER_DESKTOP" || "${USER_DESKTOP%/}" == "${HOME%/}" ]]; then
  USER_DESKTOP="$HOME/Desktop"
fi

say ""
say "Where should the finished git2pkg binary be copied?"
say "  1) Right here in the project folder     -> ./git2pkg               (default)"
say "  2) Visible in your home folder          -> ~/Applications/git2pkg"
say "  3) Directly on the Desktop              -> $USER_DESKTOP/git2pkg"
say "  4) Custom path"
printf "Selection [1-4, default 1]: "
read -r choice
choice=${choice:-1}

case "$choice" in
  1) TARGET="$PWD/git2pkg" ;;
  2) TARGET="$HOME/Applications/git2pkg" ;;
  3) TARGET="$USER_DESKTOP/git2pkg" ;;
  4)
    printf "Please enter the destination path (a leading ~/ is allowed): "
    read -r custom
    if [[ -z "$custom" ]]; then
      echo "No path entered - aborted." >&2
      exit 1
    fi
    case "$custom" in
      "~/"*) TARGET="$HOME/${custom#\~/}" ;;
      "~")   TARGET="$HOME" ;;
      *)     TARGET="$custom" ;;
    esac
    if [[ "$TARGET" != /* ]]; then
      TARGET="$PWD/$TARGET"
    fi
    if [[ -d "$TARGET" || "$TARGET" == */ ]]; then
      TARGET="${TARGET%/}/git2pkg"
    fi
    ;;
  *)
    echo "Invalid selection - aborted." >&2
    exit 1
    ;;
esac

mkdir -p -- "$(dirname -- "$TARGET")"

if [[ -e "$TARGET" ]]; then
  printf "A file already exists at the destination. Overwrite? [y/N] "
  read -r overwrite
  if ! is_yes "$overwrite"; then
    say "Aborted - nothing was overwritten."
    exit 0
  fi
fi

cp -f -- "$SOURCE" "$TARGET"
chmod +x -- "$TARGET"

MENU_CREATED="no"
# An installed package brings its own entry. An additional user entry would
# shadow it (same file name, XDG order), so none is created in that case.
SYSTEM_BINARY=""
for candidate in /usr/bin/git2pkg /usr/local/bin/git2pkg "$(command -v git2pkg 2>/dev/null || true)"; do
  if [[ -n "$candidate" && -x "$candidate" && "$candidate" != "$TARGET" ]]; then
    SYSTEM_BINARY="$candidate"
    break
  fi
done

if [[ -n "$SYSTEM_BINARY" ]]; then
  say ""
  say "git2pkg is already installed as a package: $SYSTEM_BINARY"
  say "Its start-menu entry stays in charge; no user-level entry is created."
  for stale in "$DESKTOP_FILE" "$LEGACY_DESKTOP_FILE"; do
    if [[ -f "$stale" ]]; then
      rm -f -- "$stale"
      say "Removed the older user-level entry: $stale"
    fi
  done
  if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$DESKTOP_DIR" >/dev/null 2>&1 || true
  fi
  MENU_CREATED="skipped"
else
  printf "Would you like to add an entry to the applications menu as well? [Y/n] "
  read -r menu_answer
  menu_answer=${menu_answer:-Y}
  if is_yes "$menu_answer"; then
    # The icon belongs to the user entry: without an entry nobody needs it,
    # and as a user file it would shadow the icon of a package.
    if [[ -f "$ASSET_ICON" ]]; then
      mkdir -p -- "$ICON_DIR"
      cp -f -- "$ASSET_ICON" "$ICON_FILE"
      chmod 644 -- "$ICON_FILE"
      say "Installed application icon: $ICON_FILE"
      if command -v gtk-update-icon-cache >/dev/null 2>&1; then
        gtk-update-icon-cache -q -f -t "$HOME/.local/share/icons/hicolor" >/dev/null 2>&1 || true
      fi
    fi
    mkdir -p -- "$DESKTOP_DIR"
    cat > "$DESKTOP_FILE" <<EOF
[Desktop Entry]
Type=Application
Name=git2pkg (local build)
GenericName=Package Builder
Comment=Isolated package builds from Git repositories
Exec="$TARGET"
Icon=git2pkg
Terminal=false
Categories=Development;
EOF
    chmod 644 -- "$DESKTOP_FILE"
    # Drop the old entry named after the package - it would shadow a package
    # that is installed later.
    if [[ -f "$LEGACY_DESKTOP_FILE" ]]; then
      rm -f -- "$LEGACY_DESKTOP_FILE"
      say "Replaced the previous menu entry: $LEGACY_DESKTOP_FILE"
    fi
    if command -v update-desktop-database >/dev/null 2>&1; then
      update-desktop-database "$DESKTOP_DIR" >/dev/null 2>&1 || true
    fi
    MENU_CREATED="yes"
  fi
fi

say ""
bold "Finished! The executable is here:"
printf '  %s%s%s\n' "$BOLD" "$TARGET" "$RESET"
say ""
say "In your file manager: press Ctrl+L, paste the path and press Enter."
if [[ "$MENU_CREATED" == "yes" ]]; then
  say "Start-menu entry created: $DESKTOP_FILE"
fi

# Container engine check - git2pkg needs either Podman or Docker.
say ""
if command -v podman >/dev/null 2>&1 || command -v docker >/dev/null 2>&1; then
  say "Container engine: found (Podman or Docker)."
else
  distro_id=""
  distro_like=""
  if [[ -r /etc/os-release ]]; then
    # shellcheck disable=SC1091
    . /etc/os-release
    distro_id="${ID:-}"
    distro_like="${ID_LIKE:-}"
  fi

  case "$distro_id" in
    arch|cachyos|manjaro)           engine_cmd="sudo pacman -S podman" ;;
    ubuntu|debian|linuxmint|pop)    engine_cmd="sudo apt install podman" ;;
    fedora)                         engine_cmd="sudo dnf install podman" ;;
    opensuse*|sles*)                engine_cmd="sudo zypper install podman" ;;
    *)
      if [[ " $distro_like " == *" arch "* ]]; then
        engine_cmd="sudo pacman -S podman"
      elif [[ " $distro_like " == *" debian "* ]]; then
        engine_cmd="sudo apt install podman"
      elif [[ " $distro_like " == *" suse "* ]]; then
        engine_cmd="sudo zypper install podman"
      elif [[ " $distro_like " == *" fedora "* ]]; then
        engine_cmd="sudo dnf install podman"
      else
        engine_cmd="(use your distribution's package manager to install podman)"
      fi
      ;;
  esac

  echo "Warning: neither Podman nor Docker was found on this system."
  echo "git2pkg needs one of them to build packages. Install it with:"
  printf '  %s\n' "$engine_cmd"
fi
