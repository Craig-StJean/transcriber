# Changelog

## 0.2.0

A rebuild of everything between the hotkey and the text.

### Upgrading from 0.1

- **Settings are converted for you.** The first start rewrites `config.json` in a new, grouped format and keeps the original beside it as `config.v1.json`. That copy holds your API keys, so delete it once you are happy. Scripts and Nix configurations that write the old names into the file still work.
- **Polishing uses a different model.** Groq has switched off `llama-3.3-70b-versatile`, so it is replaced with `openai/gpt-oss-120b`.
- **Bind your hotkey to `transcriber toggle`.** Scripts that call `StartRecording` and `StopRecording` over D-Bus still work, but the daemon now decides which one you mean.
- **D-Bus.** The old signals (`StateChanged`, `TranscriptionReady` and so on) are still sent. New scripts should use `SessionEvent`; see [docs/architecture.md](docs/architecture.md).
- **If you paste with a script of your own**, stop it before you turn on the built-in `paste` mode, or everything is pasted twice.
- **GNOME:** log out and back in after updating, to load the new extension.
- **Source installs:** run `bash install.sh` again. It is now also the uninstaller (`--uninstall`).
- **home-manager:** `programs.transcriber.config` takes the new names. It warns about old ones, which still work.
- A GitHub token saved by an earlier installer in `~/.config/transcriber/github-token` is no longer used. Delete it.

### New

- Recordings are written to disk as you speak. Cancelled, failed and interrupted ones can be recovered with `transcriber recover` or from the history.
- Long recordings can be transcribed in pieces while you are still talking (`transcription.split_secs`). Off by default, because each piece uses up a request.
- A fallback provider for when the main one can't be reached, and offline transcription with whisper.cpp.
- Pasting is built in. It goes to the window you started in and restores your clipboard.
- Polishing styles for each app.
- The `transcriber` command, with shell completions.
- API keys can be read from a file, such as a sops or agenix secret.
- History can be searched and corrected, and limited by age and size.

### Installing

- One installer for source builds and releases. It waits for a recording to finish, puts the old version back if the new one doesn't start, and can uninstall.
- The home-manager module leaves a `config.json` it can't parse alone. It used to replace it, losing the API keys in it.
- The Nix package includes the GNOME extension.

## 0.1.0

First version.
