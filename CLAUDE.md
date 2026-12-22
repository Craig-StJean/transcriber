# CLAUDE.md

Transcriber is voice-to-text for Linux desktops: a global hotkey records, a daemon transcribes, and the text lands in the window you were in.

Read [docs/architecture.md](docs/architecture.md) first. It covers the crates, what happens during a session, the D-Bus interface and the files. The user-facing side is in [README.md](README.md). Keep both true when behaviour changes, and add user-visible changes to [CHANGELOG.md](CHANGELOG.md).

## Commands

```bash
nix develop                      # build shell; on NixOS plain cargo can't find ALSA
cargo test -p transcriber-core   # one crate (packages: core, client, cli, daemon, overlay as transcriber-*; app is transcriber-settings)
cargo clippy --workspace --all-targets -- -D warnings
nix flake check                  # package, module, merge and installer tests, shellcheck, extension tests
python3 tests/end-to-end.py      # real daemon, overlay and CLI in a headless Sway; see its header for what it needs
bash install.sh                  # build from source and install for this user

journalctl --user -u transcriber-daemon.service -f
```

Without Nix, see the README for the system packages. Rust is pinned in `rust-toolchain.toml`; the settings app needs libadwaita 1.9.

The code hand-aligns `=` and match arms in columns, so never run `cargo fmt`. CI runs clippy with `-D warnings`, all tests, eslint on the extension and the flake checks.

To try the daemon without touching the installed one, run it under `dbus-run-session` with `XDG_CONFIG_HOME`, `XDG_DATA_HOME` and `XDG_RUNTIME_DIR` pointing at a scratch directory.

## Rules

- Front ends are thin: they never work out what a hotkey should do, how to deliver, or what went wrong. That comes from the daemon.
- Background work acts only while its session id is current (`core::session::Machine`). That is what keeps a cancelled session silent and an old one from disturbing a new recording.
- A recording or a finished transcript is never lost, whatever fails after it.
- Never log transcript text or API keys at info level or above.
- `config.json` is never replaced when it can't be parsed, and always written atomically with mode 0600. Every field has a default. Edits go through `config::update`, so that changes made elsewhere survive.
- Version 1 of `config.json` and of the D-Bus signals stays supported: people's scripts and Nix configurations use them.
- Delivery rules exist twice, in `core/src/delivery.rs` and `extension/delivery.js`. Change both.

## Whisper

Learned the hard way:

- **It invents text for silence** ("Thank you.", `www.feyyaz.tv`). Silence is trimmed before sending, and a recording without speech is never sent. With Groq, `verbose_json` gives segment times, and segments that run past the end of the audio, or fill a whole 30 s window with a few words, are dropped. Groq's `no_speech_prob` is always 0; don't rely on it.
- **On silence it also echoes the prompt**, so the vocabulary comes back as the transcript. `vocabulary::is_prompt_echo` catches that.
- **The prompt is preceding text, not instructions.** Anything phrased as an instruction leaks into the output as spoken words. Send a bare comma-separated list.
- **It silently drops the prompt past 224 tokens.** `vocabulary::whisper_prompt` cuts at a term boundary first. Its estimate deliberately counts too many tokens, because names split into more of them than prose does.

Polishing has no such limit and always gets the full vocabulary, or it "corrects" unusual names away.

Groq's request limits, and what they mean for cutting recordings into segments, are in [docs/groq-limits.md](docs/groq-limits.md).

## Desktops

- GNOME has no wlr-layer-shell, so the overlay can't run there and exits cleanly; the extension does its job.
- Clients can't read keys globally on Wayland. Hotkeys come from the extension on GNOME, the GlobalShortcuts portal, or the compositor's own binds running `transcriber toggle`. Never read `/dev/input`.
- GNOME Shell loads extension code only at login, so after an update an old extension talks to a new daemon until then.
- Reference notes on GNOME's design guidelines and libadwaita are in `docs/HIG/` and `docs/libadwaita/`.

## Packaging

- `scripts/installer.sh` is the only script that installs, updates or removes files. `install.sh`, `update.sh` and `install-remote.sh` get the files ready and call it.
- The units in `deploy/` and in `nix/hm-module.nix` describe the same services. Change both. The daemon's sandbox lets it write only to its config and data directories.
- The home-manager module merges into `config.json` with `nix/merge-config.sh`, using `transcriber-config-upgrade` (from core) to translate version 1 keys first: in a file that has both, version 1 keys win.
- Release: bump the version in `Cargo.toml`, update the changelog, push the tag `v<version>`.
