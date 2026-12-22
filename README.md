# Transcriber

Voice-to-text for Linux desktops. Press **Super+'**, speak, press it again, and the text is on your clipboard or, if you like, already pasted into the window you were in.

- Works on GNOME, Hyprland, Sway and KDE Plasma 6 (Wayland).
- Transcribes with [Groq](https://console.groq.com), Deepgram, any OpenAI-compatible server, or whisper.cpp on your own machine.
- Can clean the text up with a language model, in a different style for each app.
- Keeps recordings until they are transcribed, so a dropped connection or a crash loses nothing.

## Install

Needs PipeWire or ALSA, and libadwaita 1.9 (GNOME 50, Fedora 44, NixOS 26.05) or newer for the settings app.

### NixOS and home-manager

```nix
# flake.nix
inputs.transcriber = {
  url = "github:Craig-StJean/transcriber";
  inputs.nixpkgs.follows = "nixpkgs";   # needs nixos-26.05 or newer
};
```

```nix
# home.nix
{ inputs, config, ... }: {
  imports = [ inputs.transcriber.homeManagerModules.default ];

  programs.transcriber = {
    enable = true;
    config = {
      providers.groq.api_key_file = config.sops.secrets.groq-api-key.path;
      delivery.mode = "paste";
    };
  };
}
```

This installs the programs and starts the daemon and overlay with your session. `config` is optional and takes any [setting](#settings). It is merged into `config.json` at each switch: what you declare wins, and the rest stays as you set it in the app. Lists are replaced whole.

Everything in `config` ends up in the Nix store, which every user of the machine can read, so give API keys as files. The example uses the [sops-nix](https://github.com/Mic92/sops-nix) home-manager module:

```nix
sops.secrets.groq-api-key.sopsFile = ./secrets.yaml;
```

Any file you can read will do, such as one from agenix or from sops-nix's NixOS module (`/run/secrets/groq-api-key`, with `owner` set to you).

Other options: `offline.enable` (adds whisper.cpp), `enableOverlay`, `enableSettingsApp` and `autostart`.

<details>
<summary>On GNOME</summary>

The package includes the GNOME extension, which takes the overlay's place:

```nix
programs.transcriber.enableOverlay = false;
dconf.settings."org/gnome/shell".enabled-extensions = [ "transcriber@local" ];
```
</details>

<details>
<summary>Versions and the binary cache</summary>

Your `flake.lock` holds the version until you run `nix flake update transcriber`. To stay on a release, add its tag to the URL (`github:Craig-StJean/transcriber/v…`); see [the tags](https://github.com/Craig-StJean/transcriber/tags).

Builds are cached, which only helps if you leave out `follows`, since the cached packages are built with this flake's own nixpkgs:

```nix
nix.settings = {
  extra-substituters = [ "https://craig-transcriber.cachix.org" ];
  extra-trusted-public-keys = [ "craig-transcriber.cachix.org-1:SlvEMrhwNZkhI7rc3Kq8Z6+QcF5DDOJgK4kZwQKkFiM=" ];
};
```
</details>

### Fedora and other distributions

**A release** (x86_64, updates itself daily). There may not be one yet: see [Releases](https://github.com/Craig-StJean/transcriber/releases), and build from source if the list is empty.

```bash
curl -fsSLO https://raw.githubusercontent.com/Craig-StJean/transcriber/main/install-remote.sh
bash install-remote.sh
```

**From source**, with [Rust](https://rustup.rs):

```bash
# Fedora; elsewhere, the development packages of the same libraries
sudo dnf install gcc git alsa-lib-devel gtk4-devel libadwaita-devel glib2-devel gtk4-layer-shell-devel

git clone https://github.com/Craig-StJean/transcriber
bash transcriber/install.sh
```

Update a source install with `bash update.sh`. Updates wait for a recording to finish, and put the old version back if the new one doesn't start.

To uninstall, run `bash install-remote.sh --uninstall` or `bash install.sh --uninstall`. Your settings, history and recordings stay.

## First run

1. Open **Transcriber Settings**, choose a transcription provider and enter its API key. Groq has a free tier.
2. On GNOME, log out and back in, then run `gnome-extensions enable transcriber@local`.
3. Press **Super+'** and speak. If nothing happens, set up the [hotkey](#hotkeys) for your desktop.

The status page in the settings app tests the connection and shows what is missing.

## Hotkeys

**GNOME**: Super+' records and Esc cancels. Change them, or add push-to-talk, in the extension's preferences: `gnome-extensions prefs transcriber@local`.

**KDE Plasma**: the first time the overlay runs, Plasma asks you to approve its shortcuts. Change them later in System Settings → Shortcuts.

**Hyprland** 0.55 and newer, in `hyprland.lua`:

```lua
hl.bind("SUPER + apostrophe",         hl.dsp.exec_cmd("transcriber toggle"))
hl.bind("SUPER + SHIFT + apostrophe", hl.dsp.exec_cmd("transcriber cancel"))
```

In an older `hyprland.conf`:

```ini
bind = SUPER, apostrophe, exec, transcriber toggle
bind = SUPER SHIFT, apostrophe, exec, transcriber cancel
```

For push-to-talk, bind the overlay's own shortcut. Hyprland then reports the key going down and up, even if you let go of a modifier first. `hyprctl globalshortcuts` lists the exact names:

```lua
hl.bind("F9", hl.dsp.global(":push-to-talk"))   -- hyprland.conf: bind = , F9, global, :push-to-talk
```

**Sway**:

```
bindsym Mod4+apostrophe exec transcriber toggle
bindsym Mod4+Shift+apostrophe exec transcriber cancel
```

`transcriber --help` lists the other commands you can bind.

## Where the text goes

Set `delivery.mode`, or choose it in the settings app:

| Mode | |
|---|---|
| `clipboard` | Copy it. The default. |
| `paste` | Copy it, press the window's paste shortcut (Ctrl+Shift+V in terminals), then restore what you had copied. |
| `type` | Type it. Slower, but works where pasting doesn't. With Deepgram and no polishing, words appear as you speak. |

Text goes to the window you started in, even if you have moved on; turn off `delivery.to_start_window` to use whichever has focus at the end. If it can't be delivered safely, for instance because that window is closed, it is copied instead and the overlay says so.

KDE doesn't say which window has focus. There, text goes to whichever is focused at the end, per-app styles don't apply, and pasting always presses Ctrl+V, so in terminals the text usually ends up copied. `type` copies too.

## Settings

The settings app writes `~/.config/transcriber/config.json`. You can edit it too; every field is optional. This one uses most of what there is:

```json
{
  "providers": {
    "groq": { "api_key_file": "/run/secrets/groq-api-key", "transcribe_model": "whisper-large-v3-turbo" },
    "gemini": { "api_key": "…", "polish_model": "gemini-3-flash-preview" },
    "home-server": { "kind": "openai", "url": "http://192.168.1.5:8000/v1", "transcribe_model": "whisper-1" }
  },
  "transcription": { "provider": "groq", "fallback": "home-server", "language": "en" },
  "polish": {
    "enabled": true,
    "provider": "gemini",
    "styles": [
      { "apps": ["*ghostty*", "kitty"], "polish": false },
      { "apps": ["thunderbird"], "instructions": "Write in a friendly email tone." }
    ]
  },
  "vocabulary": { "terms": ["Hyprland", "PipeWire"] },
  "delivery": { "mode": "paste" },
  "recording": { "auto_stop": true, "auto_stop_secs": 6, "max_secs": 600 },
  "history": { "max_entries": 500, "max_age_days": 30 }
}
```

- **Providers.** `groq`, `gemini`, `deepgram`, `custom` and `offline` are built in; add others under any name. `gemini` only polishes; `deepgram` and `offline` only transcribe. `url` is the API's base address.
- **Fallback.** Used when the main provider can't be reached.
- **Language.** A hint. `null` detects it.
- **Splitting.** A recording is sent in one request when you stop. `transcription.split_secs` sends it in pieces of at least that many seconds while you speak, which saves a little waiting but uses more requests ([Groq's limits](docs/groq-limits.md)). 25 suits Whisper.
- **Polishing.** Fixes punctuation and misheard words. If it fails or takes longer than `timeout_secs` (8), you get the text as transcribed.
- **Styles.** The first one matching the window's class applies: polish differently there, or not at all. `*` matches anything.
- **Vocabulary.** Names and jargon to spell your way. Whisper only takes about 224 tokens of hints, so put the most important terms first; polishing always sees them all.

## Offline

1. Install whisper.cpp, so that `whisper-cli` is on the daemon's `PATH` (NixOS: `programs.transcriber.offline.enable = true`).
2. Run `transcriber models download base.en`, or put a [ggml file](https://huggingface.co/ggerganov/whisper.cpp/tree/main) such as `ggml-base.en.bin` in `~/.local/share/transcriber/models/`.
3. Use it always, or only when the main provider can't be reached:

```json
{
  "providers": { "offline": { "transcribe_model": "base.en" } },
  "transcription": { "provider": "groq", "fallback": "offline" }
}
```

Polishing still uses its own provider. For nothing to leave your machine, turn it off or point it at a local server.

## Getting a recording back

If you cancelled by mistake, or a recording failed or was interrupted, run `transcriber recover`: it transcribes the most recent one and delivers the text. Older ones are in the settings app's history, where you can also play, retry and correct them.

Cancelled recordings are kept for 24 hours, unless they were shorter than two seconds.

## Privacy

**Sent:** the audio, language and vocabulary go to the transcription provider, and to the fallback if the first can't be reached. With polishing on, the transcript, your prompt, the matching style and the vocabulary go to the polishing provider. Release installs ask GitHub once a day whether there is a new version. Nothing else is sent, and there is no telemetry.

**Stored**, readable only by you:

| | |
|---|---|
| `~/.config/transcriber/config.json` | Settings, including any API keys you typed in |
| `~/.local/share/transcriber/` | History and its recordings: the last 500 by default. Limit them by number, age or size under `history`. |

With history off, successful recordings are not kept. The most recent failed or cancelled one is, for up to an hour, so that it can be recovered.

## Troubleshooting

Start with the status page in the settings app, then the logs, which don't contain what you said or your keys:

```bash
journalctl --user -u transcriber-daemon.service -n 50
journalctl --user -u transcriber-overlay.service -n 50
```

- **No overlay on Hyprland or Sway.** The overlay needs the session's environment. home-manager's Hyprland and Sway modules and uwsm pass it on. Otherwise, have your compositor run this when it starts:
  ```bash
  systemctl --user import-environment WAYLAND_DISPLAY XDG_CURRENT_DESKTOP HYPRLAND_INSTANCE_SIGNATURE SWAYSOCK
  systemctl --user start transcriber-overlay.service
  ```
- **The GNOME extension isn't listed.** Log out and back in; GNOME Shell only looks for new extensions when it starts.
- **It hears nothing.** Check the microphone in the settings app. `arecord -l` lists what ALSA sees.
- **It pastes nothing in some app.** If the app is a terminal that pastes with Ctrl+Shift+V, add its window class to `delivery.shift_paste_apps`. Otherwise try the `type` mode.
- **`config.json` has a mistake in it.** Transcriber never overwrites a file it can't read. Fix it, or move it away to start fresh.
- **The daemon can't write somewhere.** It runs in a sandbox that only lets it write to the two directories above. If you set `XDG_DATA_HOME`, add that directory to `ReadWritePaths` with `systemctl --user edit transcriber-daemon.service` (the home-manager module does this for you).

## Development

`nix develop` gives a shell with everything needed; `nix flake check` runs the checks. [docs/architecture.md](docs/architecture.md) explains the parts and the D-Bus interface, which you can also use from scripts. [CHANGELOG.md](CHANGELOG.md) lists what changed.

To release: set the version in `Cargo.toml`, add it to the changelog, and push a matching tag (`v` plus the version). GitHub Actions builds the release and fills the Nix cache.
