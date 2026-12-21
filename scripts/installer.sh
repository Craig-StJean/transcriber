#!/usr/bin/env bash
# Puts Transcriber's files in place for the current user, or removes them.
# The only script that does: install.sh, update.sh, install-remote.sh and the
# automatic updates all end up here.
#
#   installer.sh install [--no-overlay]   from a source build or an unpacked release
#   installer.sh uninstall                keeps settings, history and recordings
#
# An update waits for a recording to finish before it changes anything, and is
# undone if the new daemon doesn't start.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

CONFIG_HOME="${XDG_CONFIG_HOME:-$HOME/.config}"
DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"

# The units refer to these two as %h/.local/….
BIN_DIR="$HOME/.local/bin"
LIB_DIR="$HOME/.local/lib/transcriber"
UNIT_DIR="$CONFIG_HOME/systemd/user"
DBUS_DIR="$DATA_HOME/dbus-1/services"
APP_DIR="$DATA_HOME/applications"
EXT_DIR="$DATA_HOME/gnome-shell/extensions/transcriber@local"
BASH_COMPLETION="$DATA_HOME/bash-completion/completions/transcriber"
ZSH_COMPLETION="$DATA_HOME/zsh/site-functions/_transcriber"
FISH_COMPLETION="$DATA_HOME/fish/vendor_completions.d/transcriber.fish"
CONFIG_DIR="$CONFIG_HOME/transcriber"
DATA_DIR="$DATA_HOME/transcriber"

BINARIES=(transcriber transcriber-daemon transcriber-settings transcriber-overlay)
UNITS=(transcriber-daemon.service transcriber-overlay.service transcriber-update.service transcriber-update.timer)

# How long to wait for a recording to finish, in seconds.
MAX_WAIT="${TRANSCRIBER_MAX_WAIT:-900}"

say()  { printf ':: %s\n' "$*"; }
warn() { printf 'warning: %s\n' "$*" >&2; }
die()  { printf 'error: %s\n' "$*" >&2; exit 1; }

is_gnome() { [[ "${XDG_CURRENT_DESKTOP:-}" == *GNOME* ]]; }

# Whether the daemon is recording or still working on one. Asking must not
# start a daemon that isn't running.
busy() {
    local state
    state="$(busctl --user --auto-start=no --timeout=5 call \
        org.transcriber.Daemon /org/transcriber/Daemon \
        org.freedesktop.DBus.Properties Get ss org.transcriber.Daemon CurrentState 2>/dev/null)" || return 1
    [[ "$state" =~ Recording|Streaming|Transcribing|PostProcessing ]]
}

wait_until_idle() {
    local waited=0
    busy || return 0
    say "Waiting for the current recording to finish..."
    while busy; do
        ((waited < MAX_WAIT)) || return 1
        sleep 2
        waited=$((waited + 2))
    done
}

# ── Install ──────────────────────────────────────────────────────────────────

WORK=""
STAGED=()      # destinations with a new version waiting beside them
REPLACED=()    # destinations already replaced; the old file, if any, is WORK/old/<index>
UNDO=false     # whether leaving now should put the old files back

staged_path() { printf '%s/.%s.transcriber-new' "$(dirname "$1")" "$(basename "$1")"; }

# stage MODE SOURCE DESTINATION: write the new file next to the old one, so
# that putting it in place is a rename: a running program keeps its old file.
stage() {
    local tmp
    if [[ -f "$3" && ! -L "$3" ]] && cmp -s "$2" "$3" && [[ "$(stat -c %a "$3")" == "$1" ]]; then
        return
    fi
    tmp="$(staged_path "$3")"
    mkdir -p "$(dirname "$3")"
    STAGED+=("$3")
    install -m "$1" "$2" "$tmp"
}

# Set the old file aside and record that DESTINATION changed.
set_aside() {
    if [[ -e "$1" || -L "$1" ]]; then
        cp -a -- "$1" "$WORK/old/${#REPLACED[@]}"
    fi
    REPLACED+=("$1")
}

# changed DESTINATION...: whether any of them was replaced.
changed() {
    local dest want
    for dest in ${REPLACED[@]+"${REPLACED[@]}"}; do
        for want in "$@"; do
            [[ "$dest" == "$want" ]] && return 0
        done
    done
    return 1
}

put_old_files_back() {
    local i dest
    for i in "${!REPLACED[@]}"; do
        dest="${REPLACED[$i]}"
        if [[ -e "$WORK/old/$i" || -L "$WORK/old/$i" ]]; then
            cp -a -- "$WORK/old/$i" "$(staged_path "$dest")"
            mv -f -- "$(staged_path "$dest")" "$dest"
        else
            rm -f -- "$dest"
        fi
    done
    # The new daemon may have upgraded the config, which the old one can't read.
    if [[ -f "$WORK/config.json" ]]; then
        cp -p -- "$WORK/config.json" "$CONFIG_DIR/.config.json.transcriber-new"
        mv -f -- "$CONFIG_DIR/.config.json.transcriber-new" "$CONFIG_DIR/config.json"
        [[ -e "$WORK/had-v1-backup" ]] || rm -f -- "$CONFIG_DIR/config.v1.json"
    fi
}

clean_up() {
    local status=$? dest
    trap - EXIT
    if [[ "$UNDO" == true ]]; then
        warn "putting the previous version back"
        put_old_files_back || warn "could not restore every file; run the installer again"
        systemctl --user daemon-reload || true
        systemctl --user reset-failed transcriber-daemon.service 2>/dev/null || true
        systemctl --user restart transcriber-daemon.service || warn "the previous daemon didn't start either"
        systemctl --user try-restart transcriber-overlay.service || true
    fi
    for dest in ${STAGED[@]+"${STAGED[@]}"}; do
        rm -f -- "$(staged_path "$dest")"
    done
    [[ -z "$WORK" ]] || rm -rf -- "$WORK"
    exit "$status"
}

# Check that BINARY's libraries are all here, before replacing one that works.
check_libraries() {
    local missing
    command -v ldd >/dev/null || return 0
    missing="$(ldd "$1" 2>&1 | grep 'not found' || true)"
    [[ -z "$missing" ]] || {
        printf '%s\n' "$missing" >&2
        return 1
    }
}

install_all() {
    local with_overlay=true release=false bin version name src file shell
    while (($#)); do
        case "$1" in
            --no-overlay) with_overlay=false ;;
            *) die "unknown option: $1" ;;
        esac
        shift
    done

    if [[ -f "$ROOT/VERSION" ]]; then
        release=true
        bin="$ROOT/bin"
        version="$(<"$ROOT/VERSION")"
    else
        bin="$ROOT/target/release"
        # "+git" keeps automatic updates from replacing a source build.
        version="$(sed -n 's/^version *= *"\(.*\)".*/\1/p' "$ROOT/Cargo.toml" | head -n 1)+git"
    fi
    systemctl --user show-environment >/dev/null 2>&1 ||
        die "can't reach systemd's user session. Run this from your desktop session, as yourself."

    for name in transcriber transcriber-daemon transcriber-settings; do
        [[ -x "$bin/$name" ]] || die "$bin/$name is missing"
        check_libraries "$bin/$name" || die "$name needs libraries that aren't installed (see above); nothing was changed."
    done
    [[ -x "$bin/transcriber-overlay" ]] || with_overlay=false
    if [[ "$with_overlay" == true ]] && ! check_libraries "$bin/transcriber-overlay"; then
        is_gnome || die "transcriber-overlay needs libraries that aren't installed (see above); nothing was changed."
        with_overlay=false   # GNOME uses the extension instead
    fi

    local with_extension=false
    if is_gnome || command -v gnome-shell >/dev/null || [[ -d "$EXT_DIR" ]]; then
        command -v glib-compile-schemas >/dev/null ||
            die "glib-compile-schemas is needed for the GNOME extension (Fedora: glib2-devel, Debian/Ubuntu: libglib2.0-dev-bin)."
        with_extension=true
    fi

    WORK="$(mktemp -d)"
    trap clean_up EXIT
    trap 'exit 130' INT TERM HUP
    mkdir "$WORK/old" "$WORK/new"

    local first_daemon=true first_overlay=true first_updater=true
    [[ ! -e "$BIN_DIR/transcriber-daemon" ]] || first_daemon=false
    [[ ! -e "$UNIT_DIR/transcriber-overlay.service" ]] || first_overlay=false
    [[ ! -e "$UNIT_DIR/transcriber-update.timer" ]] || first_updater=false

    # ── Stage everything ────────────────────────────────────────────────────
    for name in "${BINARIES[@]}"; do
        [[ "$name" != transcriber-overlay || "$with_overlay" == true ]] || continue
        stage 755 "$bin/$name" "$BIN_DIR/$name"
    done
    for name in "${UNITS[@]}"; do
        case "$name" in
            transcriber-overlay.service) [[ "$with_overlay" == true ]] || continue ;;
            transcriber-update.*)        [[ "$release" == true ]] || continue ;;
        esac
        stage 644 "$ROOT/deploy/$name" "$UNIT_DIR/$name"
    done
    stage 644 "$ROOT/deploy/org.transcriber.Daemon.service" "$DBUS_DIR/org.transcriber.Daemon.service"
    # Absolute, because the desktop's PATH may lack ~/.local/bin.
    sed "s|^Exec=.*|Exec=\"$BIN_DIR/transcriber-settings\"|" \
        "$ROOT/deploy/org.transcriber.Settings.desktop" > "$WORK/new/desktop"
    stage 644 "$WORK/new/desktop" "$APP_DIR/org.transcriber.Settings.desktop"

    for shell in bash zsh fish; do
        "$bin/transcriber" completions "$shell" > "$WORK/new/$shell" 2>/dev/null || continue
        [[ -s "$WORK/new/$shell" ]] || continue
        case "$shell" in
            bash) stage 644 "$WORK/new/bash" "$BASH_COMPLETION" ;;
            zsh)  stage 644 "$WORK/new/zsh"  "$ZSH_COMPLETION" ;;
            fish) stage 644 "$WORK/new/fish" "$FISH_COMPLETION" ;;
        esac
    done

    if [[ "$with_extension" == true ]]; then
        cp -r "$ROOT/extension" "$WORK/new/extension"
        rm -rf -- "$WORK/new/extension/tests"
        glib-compile-schemas "$WORK/new/extension/schemas"
        while IFS= read -r -d '' src; do
            stage 644 "$src" "$EXT_DIR/${src#"$WORK/new/extension/"}"
        done < <(find "$WORK/new/extension" -type f -print0)
    fi

    stage 755 "$ROOT/scripts/installer.sh" "$LIB_DIR/scripts/installer.sh"
    if [[ "$release" == true ]]; then
        stage 755 "$ROOT/install-remote.sh" "$LIB_DIR/install-remote.sh"
    fi

    # ── Put it in place ─────────────────────────────────────────────────────
    wait_until_idle || die "still recording after $MAX_WAIT seconds; nothing was changed. Try again later."

    if [[ -f "$CONFIG_DIR/config.json" ]]; then
        cp -p -- "$CONFIG_DIR/config.json" "$WORK/config.json"
        [[ ! -e "$CONFIG_DIR/config.v1.json" ]] || touch "$WORK/had-v1-backup"
    fi
    [[ "$first_daemon" == true ]] || UNDO=true

    local dest
    for dest in ${STAGED[@]+"${STAGED[@]}"}; do
        set_aside "$dest"
        mv -f -- "$(staged_path "$dest")" "$dest"
    done
    # Files that an earlier version of the extension had.
    if [[ "$with_extension" == true ]]; then
        while IFS= read -r -d '' file; do
            if [[ ! -e "$WORK/new/extension/${file#"$EXT_DIR/"}" ]]; then
                set_aside "$file"
                rm -f -- "$file"
            fi
        done < <(find "$EXT_DIR" -type f -print0)
        find "$EXT_DIR" -mindepth 1 -type d -empty -delete
    fi

    # ── Start it ────────────────────────────────────────────────────────────
    systemctl --user daemon-reload
    [[ "$first_daemon" == false ]] || systemctl --user enable transcriber-daemon.service

    if changed "$BIN_DIR/transcriber-daemon" "$UNIT_DIR/transcriber-daemon.service" "$DBUS_DIR/org.transcriber.Daemon.service" ||
        ! systemctl --user is-active --quiet transcriber-daemon.service; then
        say "Starting the daemon..."
        # It may also take its D-Bus name and then crash, so look again.
        if ! systemctl --user restart transcriber-daemon.service ||
            ! { sleep 2; systemctl --user is-active --quiet transcriber-daemon.service; }; then
            die "the new daemon didn't start. See: journalctl --user -u transcriber-daemon.service -n 50"
        fi
    fi
    UNDO=false

    if [[ "$with_overlay" == true ]]; then
        if [[ "$first_overlay" == true && -n "${XDG_CURRENT_DESKTOP:-}" ]] && ! is_gnome; then
            systemctl --user enable --now transcriber-overlay.service ||
                warn "the overlay didn't start. See: journalctl --user -u transcriber-overlay.service -n 50"
        elif changed "$BIN_DIR/transcriber-overlay" "$UNIT_DIR/transcriber-overlay.service"; then
            systemctl --user try-restart transcriber-overlay.service || true
        fi
    fi

    local previous=""
    previous="$(cat "$LIB_DIR/version" "$DATA_DIR/version" 2>/dev/null | head -n 1)" || true
    if [[ "$release" == false ]]; then
        if systemctl --user is-enabled --quiet transcriber-update.timer 2>/dev/null; then
            systemctl --user disable --now transcriber-update.timer
            say "Turned off automatic updates, which would replace this source build."
        fi
    elif [[ "$first_updater" == true || "$previous" == *+git ]]; then
        # Otherwise leave the timer as the user has it.
        systemctl --user enable --now transcriber-update.timer
    fi

    # Last, so that an interrupted install is not taken for a complete one.
    printf '%s\n' "$version" > "$LIB_DIR/version"
    rm -f -- "$DATA_DIR/version" "$DATA_DIR/check-update.sh"   # where these used to be
    update-desktop-database "$APP_DIR" 2>/dev/null || true

    say "Transcriber $version is installed."
    if [[ "$with_extension" == true ]] && is_gnome; then
        if ! gnome-extensions enable transcriber@local 2>/dev/null; then
            say "Log out and back in, then run: gnome-extensions enable transcriber@local"
        elif [[ "$first_daemon" == false ]] && changed "$EXT_DIR/extension.js" "$EXT_DIR/metadata.json"; then
            say "Log out and back in to load the new GNOME extension."
        fi
    fi
    if [[ "$first_daemon" == true ]]; then
        say "Open Transcriber Settings to choose a transcription service and enter its API key."
        [[ ":$PATH:" == *":$BIN_DIR:"* ]] || say "Add $BIN_DIR to PATH to use the transcriber command."
    fi
}

# ── Uninstall ────────────────────────────────────────────────────────────────

uninstall_all() {
    local unit name
    wait_until_idle || die "still recording after $MAX_WAIT seconds; nothing was removed."

    for unit in transcriber-update.timer transcriber-overlay.service transcriber-daemon.service; do
        if [[ -e "$UNIT_DIR/$unit" ]]; then
            systemctl --user disable --now "$unit" || warn "could not stop $unit"
        fi
    done
    if [[ -d "$EXT_DIR" ]]; then
        gnome-extensions disable transcriber@local 2>/dev/null || true
        rm -rf -- "$EXT_DIR"
    fi
    for name in "${BINARIES[@]}"; do rm -f -- "$BIN_DIR/$name"; done
    for name in "${UNITS[@]}";    do rm -f -- "$UNIT_DIR/$name"; done
    rm -f -- "$DBUS_DIR/org.transcriber.Daemon.service" "$APP_DIR/org.transcriber.Settings.desktop" \
        "$BASH_COMPLETION" "$ZSH_COMPLETION" "$FISH_COMPLETION" "$DATA_DIR/version" "$DATA_DIR/check-update.sh"
    rm -rf -- "$LIB_DIR"
    systemctl --user daemon-reload || true
    update-desktop-database "$APP_DIR" 2>/dev/null || true

    say "Transcriber is uninstalled. Your data is still here; delete it if you don't want it:"
    say "  $CONFIG_DIR   settings, including API keys"
    say "  $DATA_DIR   history, recordings and offline models"
}

case "${1:-}" in
    install)   shift; install_all "$@" ;;
    uninstall) uninstall_all ;;
    *)         die "usage: installer.sh install [--no-overlay] | uninstall" ;;
esac
