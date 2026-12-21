#!/usr/bin/env bash
# Installs the latest release of Transcriber for the current user.
#
#   bash install-remote.sh                   install or update
#   VERSION=v0.2.0 bash install-remote.sh    a particular release
#   bash install-remote.sh --uninstall       remove it, keeping your data
#
# The daily update timer runs an installed copy of this with --update, which
# never asks for anything and shows a notification when it did something.
set -euo pipefail

RELEASES="${TRANSCRIBER_RELEASES:-https://github.com/Craig-StJean/transcriber/releases}"
LIB_DIR="$HOME/.local/lib/transcriber"

MODE="${1:-install}"

say() { printf ':: %s\n' "$*"; }
die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}
notify() {
    [[ "$MODE" != --update ]] || notify-send -a Transcriber Transcriber "$1" 2>/dev/null || true
}

case "$MODE" in
    install | --update) ;;
    --uninstall)
        [[ -f "$LIB_DIR/scripts/installer.sh" ]] || die "Transcriber isn't installed (no $LIB_DIR)."
        exec bash "$LIB_DIR/scripts/installer.sh" uninstall
        ;;
    *) die "usage: install-remote.sh [--uninstall]" ;;
esac

[[ ! -e /etc/NIXOS ]] || die "these binaries don't run on NixOS; use the flake (see the README)."
[[ "$(uname -m)" == x86_64 ]] || die "releases are built for x86_64 only; build from source instead (see the README)."
for tool in busctl curl ldd sha256sum tar; do
    command -v "$tool" >/dev/null || die "$tool is required but not installed."
done

CURRENT=""
[[ ! -f "$LIB_DIR/version" ]] || CURRENT="$(<"$LIB_DIR/version")"
if [[ "$MODE" == --update && ( -z "$CURRENT" || "$CURRENT" == *+* ) ]]; then
    say "Not a release install; not updating."
    exit 0
fi

fetch() { curl -fsSL --retry 2 --connect-timeout 10 --max-time 600 "$1" -o "$2"; }

WORK="$(mktemp -d)"
trap 'rm -rf -- "$WORK"' EXIT

# ── Which release ────────────────────────────────────────────────────────────

# SHA256SUMS names the tarball, and with it the version.
if [[ -n "${VERSION:-}" ]]; then
    fetch "$RELEASES/download/$VERSION/SHA256SUMS" "$WORK/SHA256SUMS" || die "could not find release $VERSION."
else
    fetch "$RELEASES/latest/download/SHA256SUMS" "$WORK/SHA256SUMS" ||
        die "could not find a release to download. Check your connection, or build from source (see the README)."
fi
grep -E '^[0-9a-f]{64} [ *]transcriber-[0-9][0-9A-Za-z.-]*\.tar\.gz$' "$WORK/SHA256SUMS" > "$WORK/expected" ||
    die "the release's SHA256SUMS lists no tarball."
[[ "$(wc -l < "$WORK/expected")" == 1 ]] || die "the release's SHA256SUMS lists more than one tarball."
TARBALL="$(cut -c 67- "$WORK/expected")"
LATEST="${TARBALL#transcriber-}"
LATEST="${LATEST%.tar.gz}"

if [[ "$CURRENT" == "$LATEST" ]]; then
    say "Transcriber $CURRENT is already installed."
    exit 0
fi
if [[ "$MODE" == --update && "$(printf '%s\n' "$CURRENT" "$LATEST" | sort -V | tail -n 1)" == "$CURRENT" ]]; then
    say "Transcriber $CURRENT is newer than the latest release, $LATEST."
    exit 0
fi

# ── Download and verify ──────────────────────────────────────────────────────

say "Downloading Transcriber $LATEST..."
fetch "$RELEASES/download/v$LATEST/$TARBALL" "$WORK/$TARBALL" || die "could not download $TARBALL."
if ! (cd "$WORK" && sha256sum --check --status expected); then
    notify "Not updated: version $LATEST failed its checksum"
    die "$TARBALL doesn't match its checksum; not installing it."
fi
tar -xzf "$WORK/$TARBALL" -C "$WORK" --no-same-owner
RELEASE="$WORK/transcriber-$LATEST"
[[ -f "$RELEASE/scripts/installer.sh" ]] || die "$TARBALL holds no installer."

# ── Install ──────────────────────────────────────────────────────────────────

if [[ "$MODE" == install ]] && command -v dnf >/dev/null; then
    needs_packages=false
    for binary in "$RELEASE"/bin/*; do
        if ldd "$binary" 2>&1 | grep 'not found' >/dev/null; then needs_packages=true; fi
    done
    command -v glib-compile-schemas >/dev/null || needs_packages=true
    if [[ "$needs_packages" == true ]]; then
        say "Installing the libraries it needs (asks for your password)..."
        sudo dnf install -y alsa-lib gtk4 gtk4-layer-shell libadwaita glib2-devel ||
            die "could not install the libraries."
    fi
fi

if ! bash "$RELEASE/scripts/installer.sh" install; then
    notify "Could not update to version $LATEST. See: journalctl --user -u transcriber-update.service"
    exit 1
fi
notify "Updated to version $LATEST"
