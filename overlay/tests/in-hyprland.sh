#!/usr/bin/env bash
# Run the desktop tests in Hyprland, sealed off from this machine's own screen,
# input devices and buses: a Hyprland that can't open a window takes over the
# screen instead.
#
#   nix shell nixpkgs#{foot,wl-clipboard,grim,wtype,bubblewrap,hyprland} nixpkgs#kdePackages.kwin \
#     -c overlay/tests/in-hyprland.sh [test name]
set -euo pipefail

root=$(realpath "$(dirname "${BASH_SOURCE[0]}")/../..")
binary=$(cargo test --manifest-path "$root/Cargo.toml" -p transcriber-overlay --test desktop --no-run \
  --message-format=json | sed -n 's/.*"executable":"\([^"]*\/desktop-[^"]*\)".*/\1/p' | tail -1)

args=()
for path in /nix /etc /sys /bin /usr /lib /lib64 /run/current-system /run/opengl-driver "$root" "$binary"; do
  args+=(--ro-bind-try "$path" "$path")
done
for var in LD_LIBRARY_PATH XDG_DATA_DIRS FONTCONFIG_FILE SCREENSHOTS; do
  if [ -n "${!var:-}" ]; then args+=(--setenv "$var" "${!var}"); fi
done
if [ -n "${SCREENSHOTS:-}" ]; then shots=(--bind "$SCREENSHOTS" "$SCREENSHOTS"); fi

exec bwrap --unshare-pid --unshare-net --unshare-ipc --die-with-parent --clearenv \
  --setenv PATH "$PATH" --setenv LIBSEAT_BACKEND none --setenv INSIDE Hyprland \
  --proc /proc --dev /dev --dev-bind-try /dev/dri/renderD128 /dev/dri/renderD128 --tmpfs /tmp \
  "${args[@]}" ${shots[@]+"${shots[@]}"} --chdir / \
  "$binary" --ignored --test-threads=1 "$@"
