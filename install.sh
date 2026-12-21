#!/usr/bin/env bash
# Builds Transcriber from this checkout and installs it for the current user.
#
#   bash install.sh               build and install (or reinstall)
#   bash install.sh --uninstall   remove it, keeping your data
#
# A source build never updates itself; run update.sh.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

case "${1:-}" in
    "") ;;
    --uninstall) exec bash "$REPO/scripts/installer.sh" uninstall ;;
    *) echo "usage: install.sh [--uninstall]" >&2; exit 2 ;;
esac

command -v cargo >/dev/null || { echo "error: cargo not found. Install Rust from https://rustup.rs" >&2; exit 1; }

packages=(-p transcriber-cli -p transcriber-daemon -p transcriber-settings)
options=()
# GNOME has the extension instead, so there the overlay and the library it
# needs are only wanted by someone who also uses another desktop.
if [[ "${XDG_CURRENT_DESKTOP:-}" == *GNOME* && ! -e "$HOME/.local/bin/transcriber-overlay" ]]; then
    options+=(--no-overlay)
else
    packages+=(-p transcriber-overlay)
fi

cargo build --release --locked --manifest-path "$REPO/Cargo.toml" --target-dir "$REPO/target" "${packages[@]}"
exec bash "$REPO/scripts/installer.sh" install ${options[@]+"${options[@]}"}
