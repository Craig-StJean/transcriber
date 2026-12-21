#!/usr/bin/env bash
# merge-config.sh CONFIG_DIR DECLARED_JSON
#
# Merges the config declared in home-manager onto CONFIG_DIR/config.json.
# Objects merge key by key and declared values win; everything else in the file
# is kept. Needs jq and transcriber-config-upgrade on PATH.
#
# The file holds API keys, so whatever can't be understood is left exactly as
# it is. Problems are warnings: a bad config must not stop a home-manager
# switch halfway.
set -euo pipefail
umask 077

dir="$1"
declared="$2"
file="$dir/config.json"

refuse() {
    printf 'transcriber: %s\n' "$@" >&2
    exit 0
}

# The directory's name before 2026-08-10. Creating the new one first would
# stop the daemon from ever carrying the old one over.
old_dir="$(dirname "$dir")/voice-transcriber"
if [[ -d "$old_dir" && ! -e "$dir" ]]; then
    mv -- "$old_dir" "$dir"
fi
mkdir -p -- "$dir"

work="$(mktemp -d "$dir/.merge.XXXXXX")"   # same filesystem, so mv is atomic
trap 'rm -rf -- "$work"' EXIT

if [[ -e "$file" ]]; then
    cat -- "$file" > "$work/original" ||
        refuse "could not read $file; the settings from home-manager were NOT applied."
fi
# Missing or blank: nothing to keep.
if ! grep -q '[^[:space:]]' "$work/original" 2>/dev/null; then
    echo '{}' > "$work/original"
fi

# Version 1 keys take precedence over version 2 ones when the daemon loads a
# file with both, so they have to be translated before merging, not after.
if ! transcriber-config-upgrade < "$work/original" > "$work/current" 2> "$work/error"; then
    refuse "$file is not a valid config and was left untouched; the settings from home-manager were NOT applied." \
        "$(head -n 1 "$work/error")" \
        "Fix the file, or move it away to start fresh, then switch again."
fi

if ! jq -s '.[0] * .[1]' "$work/current" "$declared" > "$work/merged" 2> "$work/error" ||
    ! transcriber-config-upgrade < "$work/merged" > "$work/new" 2> "$work/error"; then
    refuse "programs.transcriber.config doesn't give a valid config, so $file was left untouched." \
        "$(head -n 1 "$work/error")"
fi

# The daemon keeps the same backup when it is the one to upgrade the file.
if ! cmp -s "$work/original" "$work/current" && [[ ! -e "$dir/config.v1.json" ]]; then
    mv -- "$work/original" "$dir/config.v1.json"
fi

# A rename replaces a symlink rather than writing through it.
mv -f -- "$work/new" "$file"
