//! One session from start to end.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use transcriber_core::config::Config;
use transcriber_core::event::{DiscardReason, Event};
use transcriber_core::session::{SessionId, State};

use super::{blocking, say, Engine, Unsettled, MIN_KEPT_SECS};
use crate::audio::{speech, spool};
use crate::history::{now, Encoded, Entry, New, Status};
use crate::pipeline::{self, Transcript};
use crate::providers::{StreamEvent, StreamRequest};
use crate::recorder::{self, Control, Plan, Recording, Report, Segment};

/// Recordings shorter than this are accidental key presses.
pub const MIN_SECS: f32 = 0.3;
/// `transcription.split_secs` below this would cost requests for nothing:
/// Groq bills at least 10 s for each.
const MIN_SPLIT_SECS: u32 = 10;
/// Digital silence for this long means a muted microphone. A shorter one may
/// just not have picked anything up yet.
const MUTED_MS: i64 = 2000;
/// The recorder gives up on opening a microphone before this, unless the
/// sound server hangs.
const OPEN_LIMIT: Duration = Duration::from_secs(10);

pub fn millis(samples: usize, rate: u32) -> i64 {
    (samples as u64 * 1000 / u64::from(rate.max(1))) as i64
}

pub struct Session {
    engine:     Arc<Engine>,
    id:         SessionId,
    cfg:        Arc<Config>,
    cancelled:  watch::Receiver<bool>,
    _unsettled: Unsettled,
}

/// What a session's audio became.
struct Kept {
    status:   Status,
    text:     String,
    original: Option<String>,
    provider: Option<String>,
    error:    Option<String>,
}

impl Kept {
    fn without_text(status: Status, error: Option<String>) -> Self {
        Self { status, text: String::new(), original: None, provider: None, error }
    }
}

/// Aborts its task when dropped, so that cancelling a session cancels all of
/// its requests.
struct Task<T>(JoinHandle<T>);

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Start encoding a recording for the history.
fn encode(recording: &Arc<Recording>) -> JoinHandle<Encoded> {
    let recording = recording.clone();
    tokio::task::spawn_blocking(move || Encoded::new(&recording.samples, recording.rate))
}

/// Transcribing segments while recording goes on.
struct Segments {
    tx:   mpsc::UnboundedSender<Segment>,
    task: Task<Option<Transcript>>,
}

/// A live connection.
struct Stream {
    events:  mpsc::UnboundedReceiver<StreamEvent>,
    text:    String,
    /// How it ended, once it has.
    outcome: Option<Result<(), String>>,
}

async fn is_set(cancelled: &mut watch::Receiver<bool>) {
    if cancelled.wait_for(|c| *c).await.is_err() {
        // The session ended in the regular way; nobody can cancel it now.
        std::future::pending::<()>().await;
    }
}

impl Session {
    pub fn new(engine: &Arc<Engine>, id: SessionId, cfg: Arc<Config>, cancelled: watch::Receiver<bool>) -> Self {
        Self { engine: engine.clone(), id, cfg, cancelled, _unsettled: engine.unsettled() }
    }

    fn app(&self) -> Option<String> {
        let cell = self.engine.cell();
        cell.current.as_ref().filter(|_| cell.machine.is_current(self.id)).and_then(|c| c.app.clone())
    }

    fn spool_path(&self) -> PathBuf {
        spool::path(&self.engine.parts.store.spool(), self.id)
    }

    // ── Recording ────────────────────────────────────────────────────────────

    /// Run the session in the background. `opened` hears whether the
    /// microphone could be opened.
    pub fn record(self, opened: oneshot::Sender<Result<(), String>>) {
        let parts = &self.engine.parts;
        let cfg   = &self.cfg;
        let live  = cfg.transcriber().filter(|(_, p)| p.problem().is_none()).map(|(_, p)| p.clone());
        let streams = live.as_ref().is_some_and(|p| p.kind.streams());

        let mut stream = None;
        let mut audio  = None;
        if let Some(provider) = live.clone().filter(|_| streams && (cfg.transcription.live || cfg.types_live())) {
            let (tx, rx) = mpsc::unbounded_channel();
            let request = StreamRequest {
                provider,
                rate:     cfg.recording.sample_rate,
                language: cfg.transcription.language.clone(),
                terms:    cfg.terms().to_vec(),
            };
            stream = Some(Stream { events: parts.speech.stream(request, rx), text: String::new(), outcome: None });
            audio  = Some(tx);
        }
        let polisher = cfg.polisher().filter(|_| cfg.polish.enabled).map(|(_, p)| p.clone());
        let mut warm: Vec<_> = live.iter().chain(&polisher).collect();
        warm.dedup_by_key(|p| p.models_url());
        for provider in warm {
            parts.speech.warm_up(provider);
        }

        let (tx, reports) = mpsc::unbounded_channel();
        let plan = Plan {
            microphone: cfg.recording.microphone.clone().filter(|m| !m.trim().is_empty()),
            rate:       cfg.recording.sample_rate,
            auto_stop:  cfg.recording.auto_stop.then_some(cfg.recording.auto_stop_secs as f32),
            max_secs:   Some(cfg.recording.max_secs).filter(|&s| s > 0),
            cut:        Some(cfg.transcription.split_secs)
                .filter(|&s| s > 0 && live.is_some() && !streams)
                .map(|s| s.max(MIN_SPLIT_SECS) as f32),
            stream:     audio,
            spool:      self.spool_path(),
            cues:       cfg.recording.cues.then(|| parts.cues.clone()),
        };
        let control = recorder::start(plan, parts.mic.clone(), tx);
        {
            let mut cell = self.engine.cell();
            let recording_still = cell.machine.state() == State::Recording;
            match cell.current.as_mut() {
                Some(current) if !*self.cancelled.borrow() => {
                    current.streaming = stream.is_some();
                    current.recording = Some(control.clone());
                    // Stopped before there was anything to stop.
                    if !recording_still {
                        control.stop();
                    }
                }
                _ => control.abandon(),
            }
        }
        tokio::spawn(self.run(control, reports, stream, opened));
    }

    async fn run(
        self, control: Control, mut reports: mpsc::UnboundedReceiver<Report>, mut stream: Option<Stream>, opened: oneshot::Sender<Result<(), String>>,
    ) {
        let mut opened = Some(opened);
        let mut segments: Option<Segments> = None;
        let mut cancelled = false;
        let mut signal = self.cancelled.clone();
        let too_long = tokio::time::sleep(OPEN_LIMIT);
        tokio::pin!(too_long);

        let recording = loop {
            tokio::select! {
                biased;
                () = is_set(&mut signal), if !cancelled => {
                    cancelled = true;
                    stream    = None;
                    segments  = None;
                    if let Some(opened) = opened.take() {
                        let _ = opened.send(Ok(()));
                    }
                }
                () = &mut too_long, if opened.is_some() => {
                    let message = "Microphone: the sound system doesn't respond. Check your sound settings.".to_string();
                    self.engine.fail(self.id, message.clone());
                    let _ = opened.take().unwrap().send(Err(message));
                    // In case it does open after all.
                    control.abandon();
                    return;
                }
                report = reports.recv() => match report {
                    Some(Report::Opened { warning }) => {
                        self.announce_recording();
                        if let Some(warning) = warning {
                            self.engine.parts.sink.notice(&warning);
                        }
                        if let Some(opened) = opened.take() {
                            let _ = opened.send(Ok(()));
                        }
                    }
                    Some(Report::OpenFailed(why)) => {
                        let message = format!("Microphone: {why}");
                        self.engine.fail(self.id, message.clone());
                        if let Some(opened) = opened.take() {
                            let _ = opened.send(Err(message));
                        }
                        return;
                    }
                    Some(Report::Level(rms)) => {
                        // From the current settings, so that the sliders in
                        // the settings app show their effect at once.
                        let cfg   = self.engine.config();
                        let meter = &cfg.overlay;
                        let level = ((f64::from(rms) - meter.meter_floor).max(0.0) * meter.meter_gain).clamp(0.0, 1.0);
                        if !cancelled {
                            self.engine.parts.sink.level(level);
                        }
                    }
                    Some(Report::Segment(segment)) if !cancelled => {
                        let s = segments.get_or_insert_with(|| self.start_segments());
                        let _ = s.tx.send(segment);
                    }
                    Some(Report::Segment(_)) => {}
                    Some(Report::WantsStop(why)) => self.engine.stop(Some(self.id), why),
                    Some(Report::Finished(recording)) => break recording,
                    None => {
                        self.engine.fail(self.id, "Recording failed unexpectedly. What was said may be recovered after a restart.".into());
                        return;
                    }
                },
                event = next_event(&mut stream) => {
                    if let Some(stream) = &mut stream {
                        self.on_stream(stream, event);
                    }
                }
            }
        };
        if self.engine.is_closing() {
            return; // The next run picks the file up.
        }
        let recording = Arc::new(recording);
        if cancelled {
            self.keep_cancelled(&recording, None).await;
            return;
        }
        // The microphone may have given out before anyone asked to stop.
        self.engine.stop(Some(self.id), "the microphone stopped working");
        self.finish(recording, stream, segments).await;
    }

    fn announce_recording(&self) {
        let cell = self.engine.cell();
        if cell.machine.is_current(self.id) && cell.machine.state() == State::Recording {
            self.engine.parts.sink.event(self.id, Event::State { state: State::Recording });
        }
    }

    fn start_segments(&self) -> Segments {
        let (tx, rx) = mpsc::unbounded_channel();
        let work = pipeline::transcribe_segments(self.engine.parts.speech.clone(), self.cfg.clone(), self.cfg.recording.sample_rate, rx);
        Segments { tx, task: Task(tokio::spawn(work)) }
    }

    fn on_stream(&self, stream: &mut Stream, event: Option<StreamEvent>) {
        match event {
            Some(StreamEvent::Text(text)) => {
                stream.text.clone_from(&text);
                let cell = self.engine.cell();
                if self.cfg.types_live() && cell.machine.is_current(self.id) {
                    self.engine.parts.sink.event(self.id, Event::Chunk { text });
                }
            }
            Some(StreamEvent::Finished) => stream.outcome = Some(Ok(())),
            other => {
                let why = if let Some(StreamEvent::Broken(why)) = other { why } else { "it ended unexpectedly".into() };
                tracing::warn!("live transcription broke: {why}; the whole recording will be sent when it ends");
                stream.outcome = Some(Err(why));
                let mut cell = self.engine.cell();
                if cell.machine.is_current(self.id) {
                    if let Some(current) = &mut cell.current {
                        current.streaming = false;
                    }
                }
            }
        }
    }

    // ── Afterwards ───────────────────────────────────────────────────────────

    async fn finish(self, recording: Arc<Recording>, stream: Option<Stream>, segments: Option<Segments>) {
        let blank = speech::is_blank(&recording.samples, recording.rate);
        if blank || (recording.at_stop as f32) < MIN_SECS * recording.rate as f32 {
            self.drop_spool().await;
            match &recording.lost {
                Some(why) => self.engine.fail(self.id, format!("Microphone: {why}. Check that it is connected, or choose another one in Settings.")),
                None if blank && millis(recording.at_stop, recording.rate) >= MUTED_MS => self.engine.fail(
                    self.id, "The microphone sent only silence. Check that it isn't muted, or choose another one in Settings.".into(),
                ),
                None => self.no_speech(),
            };
            return;
        }

        // Done by the time there is a text to save, so it costs no waiting.
        let mut encoded = Some(encode(&recording));
        let mut signal = self.cancelled.clone();
        let result = tokio::select! {
            biased;
            () = is_set(&mut signal) => None,
            result = self.transcribe_and_polish(&recording, stream, segments) => Some(result),
        };
        let kept = match result {
            None => {
                self.keep_cancelled(&recording, encoded).await;
                return;
            }
            Some(Ok(kept)) if kept.text.is_empty() => {
                self.drop_spool().await;
                match &recording.lost {
                    Some(why) => self.engine.fail(self.id, format!("Microphone: {why}. Nothing was understood up to then.")),
                    None      => self.no_speech(),
                };
                return;
            }
            Some(Ok(kept))     => kept,
            Some(Err(message)) => Kept::without_text(Status::Failed, Some(message)),
        };

        // The row comes first: once the text is out, it must not get lost.
        let text  = kept.text.clone();
        let error = kept.error.clone();
        let row   = if kept.status == Status::Ok && !self.cfg.history.enabled {
            self.drop_spool().await;
            None
        } else {
            self.save(&recording, kept, encoded.take()).await
        };
        let concluded = match error {
            Some(message) => self.engine.fail(self.id, message),
            None          => self.deliver(text, row),
        };
        if !concluded {
            // Cancelled in the last moment.
            match row {
                Some(row) => self.mark_cancelled(row).await,
                None      => self.keep_cancelled(&recording, encoded).await,
            }
            return;
        }
        if let Some(why) = &recording.lost {
            self.engine.parts.sink.notice(&format!("The microphone stopped working ({why}). The recording up to then was used."));
        }
    }

    fn deliver(&self, text: String, row: Option<i64>) -> bool {
        let done = self.engine.conclude(
            self.id,
            Event::Text { text, history_id: row, how: self.cfg.delivery_plan() },
            State::Done,
        );
        if done && self.cfg.recording.cues {
            let cues = self.engine.parts.cues.clone();
            std::thread::spawn(move || cues.done());
        }
        done
    }

    fn no_speech(&self) -> bool {
        tracing::info!("nothing was said");
        self.engine.conclude(self.id, Event::Discarded { reason: DiscardReason::NoSpeech, recoverable: false }, State::Idle)
    }

    async fn transcribe_and_polish(&self, recording: &Recording, stream: Option<Stream>, segments: Option<Segments>) -> Result<Kept, String> {
        let transcript = match self.live_transcript(recording, stream, segments).await {
            Some(t) => t,
            None => {
                self.engine.advance(self.id, State::Transcribing);
                pipeline::transcribe(&self.engine.parts.speech, &self.cfg, &recording.samples, recording.rate).await?
            }
        };
        let raw = if recording.heard { transcript.text } else { pipeline::without_stock_phrase(transcript.text) };
        Ok(self.polish(raw, transcript.provider).await)
    }

    async fn polish(&self, raw: String, provider: String) -> Kept {
        let app = self.app();
        if !raw.is_empty() && self.cfg.should_polish(&raw, app.as_deref()) {
            self.engine.advance(self.id, State::Polishing);
        }
        let (text, original) = self.engine.polished(&self.cfg, app.as_deref(), raw).await;
        Kept { status: Status::Ok, text, original, provider: Some(provider), error: None }
    }

    /// What was transcribed while recording, if that covers all of it.
    async fn live_transcript(&self, recording: &Recording, stream: Option<Stream>, segments: Option<Segments>) -> Option<Transcript> {
        if let Some(stream) = stream {
            let mut stream = Some(stream);
            while stream.as_ref()?.outcome.is_none() {
                let event = next_event(&mut stream).await;
                self.on_stream(stream.as_mut()?, event);
            }
            let Stream { text, outcome, .. } = stream?;
            // Speech without any text deserves a second look.
            if outcome != Some(Ok(())) || (text.trim().is_empty() && recording.heard) {
                return None;
            }
            let (id, provider) = self.cfg.transcriber()?;
            return Some(Transcript { text: text.trim().to_string(), provider: provider.label(id) });
        }
        let Segments { tx, mut task } = segments?;
        let _ = tx.send(Segment { samples: recording.samples[recording.rest..].to_vec(), speech_secs: recording.rest_speech });
        drop(tx);
        (&mut task.0).await.ok()?
    }

    // ── Where the recording ends up ──────────────────────────────────────────

    /// Save the recording with a history row, then drop the spool file. With
    /// history off the row is hidden. If anything goes wrong the spool file
    /// stays, to be found at the next start.
    async fn save(&self, recording: &Arc<Recording>, kept: Kept, encoded: Option<JoinHandle<Encoded>>) -> Option<i64> {
        let store    = self.engine.parts.store.clone();
        let hidden   = !self.cfg.history.enabled;
        let app      = self.app();
        let duration = millis(recording.samples.len(), recording.rate);
        let name     = self.id.to_string();
        let encoded  = encoded.unwrap_or_else(|| encode(recording)).await;
        let saved = blocking(move || {
            // Without room for the audio, at least keep the text.
            let audio = encoded.map_err(anyhow::Error::from).and_then(|e| store.write_audio(&name, &e)).map_err(|e| tracing::error!("{e:#}")).ok();
            let audio_saved = audio.is_some();
            let id = store.insert(&New {
                timestamp:     now(),
                text:          kept.text,
                text_original: kept.original,
                status:        kept.status,
                error:         kept.error,
                audio,
                duration_ms:   Some(duration),
                app,
                provider:      kept.provider,
                hidden,
            })?;
            Ok((id, audio_saved))
        })
        .await;
        match saved {
            Ok((id, audio_saved)) => {
                if audio_saved {
                    self.drop_spool().await;
                }
                self.engine.purge().await;
                if !hidden {
                    self.engine.parts.sink.history_changed();
                }
                Some(id)
            }
            Err(e) => {
                tracing::error!("could not save to the history: {e:#}");
                None
            }
        }
    }

    async fn keep_cancelled(&self, recording: &Arc<Recording>, encoded: Option<JoinHandle<Encoded>>) {
        if recording.samples.len() as f32 / (recording.rate as f32) < MIN_KEPT_SECS {
            self.drop_spool().await;
        } else {
            self.save(recording, Kept::without_text(Status::Cancelled, None), encoded).await;
        }
    }

    async fn mark_cancelled(&self, row: i64) {
        let store = self.engine.parts.store.clone();
        if let Err(e) = blocking(move || store.set_cancelled(row)).await {
            tracing::warn!("{e:#}");
        }
        self.engine.parts.sink.history_changed();
    }

    async fn drop_spool(&self) {
        let path = self.spool_path();
        let _ = tokio::task::spawn_blocking(move || std::fs::remove_file(path)).await;
    }

    // ── Recovering ───────────────────────────────────────────────────────────

    /// Transcribe and deliver a recording from the history.
    pub fn recover(self, entry: Entry) {
        tokio::spawn(async move {
            {
                let mut cell = self.engine.cell();
                if let Some(current) = cell.current.as_mut().filter(|c| c.app.is_none()) {
                    current.app.clone_from(&entry.app);
                }
            }
            let mut signal = self.cancelled.clone();
            let result = tokio::select! {
                biased;
                () = is_set(&mut signal) => return, // The row stays as it was.
                result = self.transcribe_entry(&entry) => result,
            };
            self.conclude_recovery(entry.id, result).await;
        });
    }

    async fn transcribe_entry(&self, entry: &Entry) -> Result<Kept, String> {
        let (store, id) = (self.engine.parts.store.clone(), entry.id);
        let (samples, rate) = blocking(move || store.load_audio(id)).await.map_err(say)?;
        let transcript = pipeline::transcribe(&self.engine.parts.speech, &self.cfg, &samples, rate).await?;
        Ok(self.polish(transcript.text, transcript.provider).await)
    }

    async fn conclude_recovery(&self, id: i64, result: Result<Kept, String>) {
        let store = self.engine.parts.store.clone();
        let keep  = self.cfg.history.enabled;
        match result {
            Ok(kept) if kept.text.is_empty() => { self.no_speech(); }
            Ok(kept) => {
                let text = kept.text.clone();
                let saved = blocking(move || {
                    if keep {
                        store.set_text(id, &kept.text, kept.original.as_deref(), kept.provider.as_deref())
                    } else {
                        store.delete(id)
                    }
                })
                .await;
                if let Err(e) = saved {
                    tracing::error!("could not save to the history: {e:#}");
                }
                if !self.deliver(text, keep.then_some(id)) && keep {
                    self.mark_cancelled(id).await;
                }
            }
            Err(message) => {
                let error = message.clone();
                let _ = blocking(move || store.set_failed(id, &error)).await;
                self.engine.fail(self.id, message);
            }
        }
        self.engine.parts.sink.history_changed();
    }
}

/// The next event of a stream that is still going; otherwise never.
async fn next_event(stream: &mut Option<Stream>) -> Option<StreamEvent> {
    match stream {
        Some(s) if s.outcome.is_none() => s.events.recv().await,
        _ => std::future::pending().await,
    }
}
