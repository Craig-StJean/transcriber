# Architecture

Press a hotkey, speak, press it again, and the text lands in the window you were in.

```
core       config, provider definitions, session state machine, events, delivery rules (no audio, network, D-Bus or GUI)
client     the Rust D-Bus client: typed proxy + one ordered stream of updates
daemon     microphone → disk → phrase splitter → transcribe → polish → deliver; owns history
cli        `transcriber`: toggle, cancel, recover, history, vocabulary, offline models
overlay    on-screen meter, hotkeys and delivery for Hyprland, Sway and KDE
app        `transcriber-settings`: configuration, history, status
extension  the overlay's counterpart inside GNOME Shell (JavaScript)
```

Front ends are thin. They draw what the daemon says, put the text where it says, and report how that went. They never read `history.db`. `config.json` is written by the settings app, by `transcriber vocab remove`, and by the daemon for `AddVocabulary`, always through `core::config::update`.

## A session

1. **Start.** `Toggle` or `StartRecording`. The daemon opens the microphone and writes audio to `spool/<session>.wav` as it arrives, so a crash loses nothing.
2. **App.** On `State { Recording }` the front end looks up the focused window and calls `SetSessionApp(session, window class)`. This picks the polishing style. The front end remembers the window itself for delivery.
3. **Transcribing meanwhile.** With `transcription.live`, streaming providers (Deepgram) get the audio as it is recorded. For the others, `transcription.split_secs` cuts it at natural pauses into segments of at least that many seconds, each transcribed while recording goes on. It is 0 (off) by default, because every segment is a request and [Groq limits those](groq-limits.md).
4. **Stop.** By hotkey, by silence (`recording.auto_stop`), or at `recording.max_secs`. What hasn't been transcribed yet is sent: the whole recording, or the last segment. If any segment failed, the whole recording is sent in one piece; if the provider can't be reached, it goes to `transcription.fallback`.
5. **Polish.** One pass over the whole text. On timeout, error, an empty or cut-off reply, the raw transcript is used. A finished transcript is never lost to polishing.
6. **History**, then **`Text`**. The row is saved before the text is announced.
7. **Delivery.** The front end delivers and calls `ReportDelivery`.

Every session has an id, and background work may only act while its id is current (`core::session::Machine`).

Recordings survive every way a session can end: cancelled, failed and interrupted ones get a history row that can be retried. Cancelled rows are removed after 24 hours. With history off, only the latest such recording is kept, for at most an hour, for `RecoverLast`. Successful recordings are not kept with history off. Cancelled recordings shorter than 2 s are dropped.

## D-Bus: `org.transcriber.Daemon` at `/org/transcriber/Daemon`

### Session

| Method | |
|---|---|
| `Toggle()` | Start, stop, or do nothing if the last recording is still being transcribed. Clients must use this rather than work it out from the state. |
| `StartRecording()`, `StopRecording()`, `Cancel()` | Starting while busy is an error. Stopping when not recording is a no-op. |
| `RecoverLast()` | Transcribe and deliver the most recent cancelled, failed or interrupted recording, as a new session that starts in Transcribing. |
| `SetSessionApp(t session, s app)` | See above. Ignored if the session is over. |
| `ReportDelivery(t session, s outcome, s detail)` | Outcome is `pasted`, `typed`, `copied` or `failed`. Stored with the history row. |
| `LastText() → s` | The most recent text, for re-pasting. Empty if none. |

Property `CurrentState` (`s`): Idle, Recording, Transcribing, PostProcessing, Streaming, Done, Error. Property `Version` (`s`).

### Signals

`SessionEvent(t session, s event)` carries everything about a session, in order, as JSON (`core::event::Event`):

```json
{"kind":"state","state":"Recording"}
{"kind":"chunk","text":"cumulative live text"}
{"kind":"text","text":"…","history_id":12,"mode":"paste","to_start_window":true,
 "restore_clipboard":true,"type_newlines":false,"shift_paste_apps":[]}
{"kind":"error","message":"Groq: 401 invalid API key"}
{"kind":"discarded","reason":"cancelled","recoverable":true}
```

`error` comes right before `state: Error`, `discarded` right before `state: Idle`, `text` right before `state: Done`. Clients skip kinds they don't know. `chunk` is only sent when it is meant to be typed as it arrives.

`AudioLevel(d)` is separate because it is frequent and may be dropped. `HistoryChanged()` means re-query.

Version 1's signals (`StateChanged`, `ErrorOccurred`, `SessionDiscarded`, `TranscriptionReady`, `TranscriptionChunk`) are still sent for scripts and for a GNOME extension that hasn't been reloaded since an update. Our own front ends don't use them.

### History, setup

| Method | |
|---|---|
| `QueryHistory(s query, u limit, x before_id) → s` | Newest first, as JSON (below). An empty query lists everything; `before_id` 0 starts at the newest. |
| `RetryTranscription(x id, s ignored) → s` | Transcribe the saved audio again and return the text. Doesn't deliver. |
| `RepolishEntry(x id) → s` | Polish again from the original transcript. Works with polishing switched off. |
| `CorrectEntry(x id, s text) → as` | Save the user's correction; returns words worth adding to the vocabulary. |
| `DeleteHistoryEntry(x id)`, `ClearHistory()` | Also delete the audio. |
| `AddVocabulary(as terms)` | Append to `vocabulary.terms`, skipping duplicates, and save. |
| `ListMicrophones() → as` | Values for `recording.microphone`. |
| `TestConnections() → s` | JSON `[{"name","ok","detail"}]` for each provider in use. |
| `ReloadConfig()` | Re-read `config.json`. Applies from the next recording. |
| `GetHistory(u limit) → s` | Version 1's shape, for scripts. |

A history entry:

```json
{"id":12,"timestamp":1797814389,"text":"…","text_original":"raw, if polishing changed it, else null",
 "status":"ok","error":null,"audio_path":"/…/recordings/….flac","duration_ms":6310,
 "app":"com.mitchellh.ghostty","provider":"Groq","delivery":"pasted"}
```

`status` is `ok`, `failed`, `cancelled` or `interrupted`. Every field but `id`, `timestamp`, `text` and `status` may be null.

## Files

| | |
|---|---|
| `~/.config/transcriber/config.json` | `core::config`. Version 1 keys are still understood; see `core/src/config/legacy.rs`. |
| `~/.local/share/transcriber/history.db` | Private to the daemon. |
| `~/.local/share/transcriber/recordings/` | Audio of history entries (FLAC; WAV from version 1). |
| `~/.local/share/transcriber/spool/` | Recordings in progress. Anything here at startup was interrupted. |
| `~/.local/share/transcriber/models/` | whisper.cpp models (`ggml-<name>.bin`) for offline use. |

The recordings and database are readable only by the owner.
