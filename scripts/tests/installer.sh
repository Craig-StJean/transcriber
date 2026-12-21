#!/usr/bin/env bash
# Tests for installer.sh and install-remote.sh: whole installs into a
# temporary home, with everything that would reach the real session replaced
# by stubs.
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
root="$(mktemp -d)"
trap 'rm -rf -- "$root"' EXIT

fail() { echo "FAIL: $case: $1" >&2; cat "$root/output" "$root/calls" >&2; exit 1; }
has()    { [[ -f "$HOME/$1" ]] || fail "$1 is missing"; }
hasnt()  { [[ ! -e "$HOME/$1" ]] || fail "$1 exists"; }
called() { grep -qF -- "$1" "$root/calls" || fail "never called: $1"; }
not_called() { ! grep -qF -- "$1" "$root/calls" || fail "called: $1"; }
says()   { grep -qF -- "$1" "$root/output" || fail "didn't say: $1"; }
# The binaries here are scripts that hold their version.
version_is() { grep -q "^# $1\$" "$HOME/.local/bin/transcriber-daemon" || fail "the daemon isn't version $1"; }
no_leftovers() {
    [[ -z "$(find "$HOME" -name '*.transcriber-new')" ]] || fail "staged files left behind"
    [[ -z "$(find "$TMPDIR" -mindepth 1)" ]] || fail "temp files left behind"
}

# ── Stubs ────────────────────────────────────────────────────────────────────

mkdir -p "$root/stubs"
# $BASH, as the Nix sandbox has no /usr/bin/env.
stub() { { echo "#!$BASH"; cat; } > "$root/stubs/$1"; chmod +x "$root/stubs/$1"; }

# Units are active once started, unless the daemon binary says "broken".
stub systemctl <<'E'
echo "systemctl $*" >> "$STUBS/calls"
unit="${*: -1}"
daemon_works() { [[ "$unit" != transcriber-daemon.service ]] || ! grep -q broken "$HOME/.local/bin/transcriber-daemon"; }
case "$2" in
    is-active) [[ -e "$STUBS/active-$unit" ]] ;;
    is-enabled) [[ -e "$STUBS/enabled-$unit" ]] ;;
    enable) touch "$STUBS/enabled-$unit"; [[ "$3" != --now ]] || touch "$STUBS/active-$unit" ;;
    disable) rm -f "$STUBS/enabled-$unit" "$STUBS/active-$unit" ;;
    restart) rm -f "$STUBS/active-$unit"; daemon_works && touch "$STUBS/active-$unit" ;;
esac
E
# Answers with the states listed in the file, one per call, repeating the last.
stub busctl <<'E'
echo "busctl $*" >> "$STUBS/calls"
[[ -s "$STUBS/states" ]] || exit 1
echo "v s \"$(head -n 1 "$STUBS/states")\""
[[ "$(wc -l < "$STUBS/states")" == 1 ]] || sed -i 1d "$STUBS/states"
E
stub ldd <<'E'
! grep -q "^# libmissing" "$1" || echo "libmissing.so => not found"
E
stub uname <<<'echo x86_64'
for name in sleep gnome-extensions notify-send update-desktop-database sudo dnf; do
    stub "$name" <<<"echo \"$name \$*\" >> \"\$STUBS/calls\""
done

export STUBS="$root" PATH="$root/stubs:$PATH" TMPDIR="$root/tmp"
mkdir "$TMPDIR"
[[ "$(command -v systemctl)" == "$root/stubs/systemctl" ]] || { echo "the stubs aren't in use" >&2; exit 1; }

# ── Fixtures ─────────────────────────────────────────────────────────────────

# release VERSION [MARK]: an unpacked release in $root/release-VERSION.
release() {
    local dir="$root/src/transcriber-$1" name
    mkdir -p "$dir/bin" "$dir/scripts"
    for name in transcriber transcriber-daemon transcriber-settings transcriber-overlay; do
        printf '#!%s\n# %s\n# %s\n' "$BASH" "$1" "${2:-fine}" > "$dir/bin/$name"
        chmod +x "$dir/bin/$name"
    done
    echo "[[ \$1 != completions ]] || echo \"complete for \$2\"" >> "$dir/bin/transcriber"
    cp -r "$repo/deploy" "$repo/extension" "$repo/install-remote.sh" "$dir/"
    cp "$repo/scripts/installer.sh" "$dir/scripts/"
    chmod -R u+w "$dir"
    mkdir -p "$dir/extension/tests"
    echo "test" > "$dir/extension/tests/run.js"
    echo "$1" > "$dir/VERSION"
}
# publish VERSION: serve it as the latest release.
publish() {
    mkdir -p "$root/www/download/v$1" "$root/www/latest"
    tar -czf "$root/www/download/v$1/transcriber-$1.tar.gz" -C "$root/src" "transcriber-$1"
    (cd "$root/www/download/v$1" && sha256sum "transcriber-$1.tar.gz" > SHA256SUMS)
    ln -sfn "../download/v$1" "$root/www/latest/download"
}
export TRANSCRIBER_RELEASES="file://$root/www"

# begin NAME DESKTOP: a new home on that desktop.
n=0
begin() {
    n=$((n + 1)); case="$1"
    export HOME="$root/home $n" XDG_CURRENT_DESKTOP="$2"
    unset XDG_CONFIG_HOME XDG_DATA_HOME VERSION TRANSCRIBER_MAX_WAIT
    mkdir "$HOME"
    find "$root" -maxdepth 1 \( -name 'active-*' -o -name 'enabled-*' -o -name states \) -delete
    : > "$root/calls"
}
installer() { : > "$root/calls"; bash "$root/src/transcriber-$1/scripts/installer.sh" "${@:2}" > "$root/output" 2>&1; }
remote()    { : > "$root/calls"; bash "$repo/install-remote.sh" "$@" > "$root/output" 2>&1; }

release 1.0.0
release 1.1.0
release 1.2.0 broken
release 1.3.0 libmissing

ext=.local/share/gnome-shell/extensions/transcriber@local
data=.local/share/transcriber

# ── Cases ────────────────────────────────────────────────────────────────────

begin "first install on GNOME" GNOME
installer 1.0.0 install || fail "exit status $?"
version_is 1.0.0; no_leftovers
for f in .local/bin/transcriber .local/bin/transcriber-settings .config/systemd/user/transcriber-daemon.service \
    .local/share/dbus-1/services/org.transcriber.Daemon.service .local/share/applications/org.transcriber.Settings.desktop \
    "$ext/extension.js" "$ext/schemas/gschemas.compiled" .local/lib/transcriber/version \
    .local/share/bash-completion/completions/transcriber; do has "$f"; done
hasnt "$ext/tests"
[[ -x "$HOME/.local/bin/transcriber" ]] || fail "not executable"
grep -qF "Exec=\"$HOME/.local/bin/transcriber-settings\"" "$HOME/.local/share/applications/org.transcriber.Settings.desktop" ||
    fail "the launcher has the wrong path"
called "enable transcriber-daemon.service"; called "restart transcriber-daemon.service"
called "enable --now transcriber-update.timer"; called "gnome-extensions enable transcriber@local"
not_called "enable --now transcriber-overlay.service"

case="same version again"
installer 1.0.0 install || fail "exit status $?"
not_called " restart "; not_called " enable --now"

case="update"
echo old > "$HOME/$ext/dropped.js"
installer 1.1.0 install || fail "exit status $?"
version_is 1.1.0; no_leftovers
hasnt "$ext/dropped.js"
called "restart transcriber-daemon.service"; called "try-restart transcriber-overlay.service"
not_called "enable transcriber-daemon.service"; not_called "enable --now transcriber-update.timer"

case="update that doesn't start"
mkdir -p "$HOME/.config/transcriber"; echo v1 > "$HOME/.config/transcriber/config.json"
echo kept > "$HOME/$ext/other.js"
if installer 1.2.0 install; then fail "succeeded"; fi
version_is 1.1.0; no_leftovers
has "$ext/other.js"
[[ "$(<"$HOME/.local/lib/transcriber/version")" == 1.1.0 ]] || fail "wrong version recorded"
[[ -e "$root/active-transcriber-daemon.service" ]] || fail "the old daemon isn't running"
says "putting the previous version back"

case="uninstall"
mkdir -p "$HOME/$data"; echo x > "$HOME/$data/history.db"
bash "$HOME/.local/lib/transcriber/scripts/installer.sh" uninstall > "$root/output" 2>&1 || fail "exit status $?"
has "$data/history.db"; has .config/transcriber/config.json
says "$HOME/$data"; says "$HOME/.config/transcriber"
left="$(find "$HOME" -type f ! -path "$HOME/$data/*" ! -path "$HOME/.config/transcriber/*")"
[[ -z "$left" ]] || fail "left behind: $left"
[[ ! -e "$root/active-transcriber-daemon.service" ]] || fail "the daemon still runs"

begin "first install elsewhere" Hyprland
installer 1.0.0 install || fail "exit status $?"
called "enable --now transcriber-overlay.service"
hasnt "$ext"

case="a recording in progress"
printf 'Recording\nTranscribing\nDone\n' > "$root/states"
installer 1.1.0 install || fail "exit status $?"
version_is 1.1.0
called "busctl --user --auto-start=no"
[[ "$(grep -c '^sleep 2' "$root/calls")" == 2 ]] || fail "expected one wait, and one check that it stays up"

case="a recording that never ends"
echo Recording > "$root/states"
if TRANSCRIBER_MAX_WAIT=4 installer 1.0.0 install; then fail "succeeded"; fi
version_is 1.1.0; no_leftovers
not_called " restart "; says "nothing was changed"

case="a missing library"
echo Done > "$root/states"
if installer 1.3.0 install; then fail "succeeded"; fi
version_is 1.1.0; no_leftovers; says "nothing was changed"

begin "first install that doesn't start" Hyprland
if installer 1.2.0 install; then fail "succeeded"; fi
says "journalctl"; hasnt .local/lib/transcriber/version

begin "source build after a release" Hyprland
installer 1.0.0 install || fail "exit status $?"
source_tree="$root/source"
mkdir -p "$source_tree/target/release"
cp -r "$root/src/transcriber-1.1.0/." "$source_tree/"
mv "$source_tree/VERSION" "$root/unused"
cp "$source_tree/bin/"* "$source_tree/target/release/"
printf '[workspace]\n[workspace.package]\nversion = "1.1.0"\n' > "$source_tree/Cargo.toml"
: > "$root/calls"
bash "$source_tree/scripts/installer.sh" install --no-overlay > "$root/output" 2>&1 || fail "exit status $?"
[[ "$(<"$HOME/.local/lib/transcriber/version")" == 1.1.0+git ]] || fail "wrong version recorded"
called "disable --now transcriber-update.timer"

if [[ -e /etc/NIXOS ]]; then
    echo "skipped the install-remote.sh cases: it refuses to run on NixOS"
    echo "installer cases passed"
    exit 0
fi

begin "remote install" Hyprland
publish 1.0.0
remote || fail "exit status $?"
version_is 1.0.0; no_leftovers; has .local/lib/transcriber/install-remote.sh

case="remote: nothing newer"
remote --update || fail "exit status $?"
says "already installed"; not_called systemctl

case="remote: automatic update"
publish 1.1.0
remote --update || fail "exit status $?"
version_is 1.1.0; called "notify-send"; not_called "sudo"

case="remote: an older version on request"
VERSION=v1.0.0 remote || fail "exit status $?"
version_is 1.0.0

case="remote: bad checksum"
echo tampered >> "$root/www/download/v1.1.0/transcriber-1.1.0.tar.gz"
if remote --update; then fail "succeeded"; fi
version_is 1.0.0; no_leftovers
says "doesn't match its checksum"; not_called systemctl

case="remote: uninstall"
remote --uninstall || fail "exit status $?"
hasnt .local/bin/transcriber-daemon

case="remote: no release"
rm -rf -- "$root/www"
if remote; then fail "succeeded"; fi
says "could not find a release"

echo "installer cases passed"
