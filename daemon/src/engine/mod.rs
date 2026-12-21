//! Sessions: what happens between pressing the key and having the text.
//!
//! Independent of D-Bus, sound hardware and the network, which it reaches
//! through the traits in `Parts`.
//!
//! Each session is one task (`session.rs`) that owns the recording to its
//! end, whichever way that comes. State changes are made and announced under
//! one lock, so events leave in the order things happened, and a session that
//! is no longer current can't announce anything.

#[cfg(test)]
pub mod fake;
mod session;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::Result;
use tokio::sync::{oneshot, watch};
use transcriber_core::config::{self, Config};
use transcriber_core::event::{DiscardReason, Event, Outcome};
use transcriber_core::session::{Machine, SessionId, State, ToggleAction};
use transcriber_core::vocabulary;

use crate::audio::{codec, speech, spool, Microphone};
use crate::cues::Cues;
use crate::history::{now, Entry, New, Status, Store};
use crate::pipeline;
use crate::providers::{Polisher, Speech};
use crate::recorder::Control;

/// Where events go. Called with the engine's lock held: hand them on, don't
/// do anything with them.
pub trait Sink: Send + Sync {
    fn event(&self, session: SessionId, event: Event);
    fn level(&self, level: f64);
    fn history_changed(&self);
    /// Something the user should know that doesn't end the session.
    fn notice(&self, text: &str);
}

/// Reading and changing `config.json`.
pub trait Settings: Send + Sync {
    fn load(&self) -> Result<Config>;
    fn add_terms(&self, terms: &[String]) -> Result<Config>;
}

pub struct ConfigFile;

impl Settings for ConfigFile {
    fn load(&self) -> Result<Config> {
        config::load()
    }

    fn add_terms(&self, terms: &[String]) -> Result<Config> {
        config::update(|cfg| append_terms(cfg, terms))
    }
}

fn append_terms(cfg: &mut Config, terms: &[String]) {
    for term in terms.iter().map(|t| t.trim()).filter(|t| !t.is_empty()) {
        if !cfg.vocabulary.terms.iter().any(|t| t.trim() == term) {
            cfg.vocabulary.terms.push(term.to_string());
        }
    }
}

/// Everything the engine works with.
pub struct Parts {
    pub mic:      Arc<dyn Microphone>,
    pub speech:   Arc<dyn Speech>,
    pub polisher: Arc<dyn Polisher>,
    pub cues:     Arc<dyn Cues>,
    pub sink:     Arc<dyn Sink>,
    pub settings: Arc<dyn Settings>,
    pub store:    Arc<Store>,
}

/// The config in force, and what is wrong with the file if anything.
struct Loaded {
    config:  Arc<Config>,
    problem: Option<String>,
    /// `config` was read from the file at some point, rather than being the
    /// defaults for want of anything better.
    genuine: bool,
}

/// The session in flight, as far as others need to reach it.
struct Current {
    /// Window class the text is headed for.
    app:        Option<String>,
    cancel:     watch::Sender<bool>,
    recording:  Option<Control>,
    /// A live connection is transcribing and hasn't broken.
    streaming:  bool,
    /// Works on a recording that is in the history already.
    recovering: bool,
}

struct Cell {
    machine: Machine,
    current: Option<Current>,
    /// The latest text and its history row.
    last:    Option<(Option<i64>, String)>,
    /// Which rows recent sessions became, for `ReportDelivery`.
    rows:    VecDeque<(SessionId, i64)>,
    closing: bool,
}

pub struct Engine {
    parts:     Parts,
    cell:      Mutex<Cell>,
    loaded:    Mutex<Loaded>,
    /// Sessions whose recordings haven't found their final place yet.
    unsettled: watch::Sender<usize>,
    /// Sessions before this one belong to an earlier run.
    first:     SessionId,
}

/// Cancelled recordings shorter than this were a slip of the finger.
const MIN_KEPT_SECS: f32 = 2.0;
/// Rows remembered for `ReportDelivery`.
const RECENT_ROWS:   usize = 16;

/// Run something that blocks, such as a database call.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await?
}

fn say(e: anyhow::Error) -> String {
    format!("{e:#}")
}

/// Counts a session as unsettled for as long as it lives.
pub struct Unsettled(Arc<Engine>);

impl Drop for Unsettled {
    fn drop(&mut self) {
        self.0.unsettled.send_modify(|n| *n -= 1);
    }
}

impl Engine {
    pub fn new(parts: Parts) -> Arc<Self> {
        let loaded = match parts.settings.load() {
            Ok(config) => Loaded { config: Arc::new(config), problem: None, genuine: true },
            Err(e) => {
                let problem = say(e);
                tracing::error!("config.json can't be used: {problem}");
                Loaded { config: Arc::default(), problem: Some(problem), genuine: false }
            }
        };
        for problem in loaded.config.problems() {
            tracing::warn!("{problem}");
        }
        let last = parts.store.latest_text().unwrap_or_default().map(|(id, text)| (Some(id), text));
        let first = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as SessionId);
        Arc::new(Self {
            parts,
            cell: Mutex::new(Cell { machine: Machine::new(first), current: None, last, rows: VecDeque::new(), closing: false }),
            loaded: Mutex::new(loaded),
            unsettled: watch::Sender::new(0),
            first,
        })
    }

    fn cell(&self) -> MutexGuard<'_, Cell> {
        self.cell.lock().unwrap()
    }

    pub fn config(&self) -> Arc<Config> {
        self.loaded.lock().unwrap().config.clone()
    }

    /// What is wrong with `config.json`, if anything.
    pub fn config_problem(&self) -> Option<String> {
        self.loaded.lock().unwrap().problem.clone()
    }

    pub fn state(&self) -> State {
        self.cell().machine.state()
    }

    /// Makes `recover_last` wait for as long as the result exists.
    pub fn unsettled(self: &Arc<Self>) -> Unsettled {
        self.unsettled.send_modify(|n| *n += 1);
        Unsettled(self.clone())
    }

    /// Wait until earlier recordings are where they belong. False if that
    /// takes too long.
    async fn settle(&self, limit: Duration) -> bool {
        tokio::time::timeout(limit, self.unsettled.subscribe().wait_for(|n| *n == 0)).await.is_ok()
    }

    // ── Sessions ─────────────────────────────────────────────────────────────

    pub async fn toggle(self: &Arc<Self>) -> Result<(), String> {
        let action = self.cell().machine.toggle_action();
        match action {
            ToggleAction::Stop   => { self.stop(None, "toggled"); Ok(()) }
            ToggleAction::Ignore => Ok(()),
            // Two presses at once can both get here; the second is ignored.
            ToggleAction::Start  => match self.begin(State::Recording, false) {
                Some(begun) => self.record(begun).await,
                None        => Ok(()),
            },
        }
    }

    pub async fn start(self: &Arc<Self>) -> Result<(), String> {
        let begun = self.begin(State::Recording, false).ok_or("Already recording or transcribing.")?;
        self.record(begun).await
    }

    /// Claim the next session, unless one is in flight.
    fn begin(&self, state: State, recovering: bool) -> Option<(SessionId, watch::Receiver<bool>)> {
        let mut cell = self.cell();
        if cell.closing {
            return None;
        }
        let session = cell.machine.start(state).ok()?;
        let (cancel, cancelled) = watch::channel(false);
        cell.current = Some(Current { app: None, cancel, recording: None, streaming: false, recovering });
        Some((session, cancelled))
    }

    /// Returns once the microphone is open, or with the reason it isn't.
    async fn record(self: &Arc<Self>, (session, cancelled): (SessionId, watch::Receiver<bool>)) -> Result<(), String> {
        let cfg = self.config();
        if let Some(problem) = self.unusable(&cfg) {
            self.fail(session, problem.clone());
            return Err(problem);
        }
        if let Some(problem) = self.config_problem() {
            self.parts.sink.notice(&format!("The settings file can't be read ({problem}). Using the last settings that worked."));
        }
        let (opened, wait) = oneshot::channel();
        session::Session::new(self, session, cfg, cancelled).record(opened);
        wait.await.unwrap_or(Ok(()))
    }

    /// Why recording would be pointless. Better said now than after the user
    /// has talked for a minute.
    fn unusable(&self, cfg: &Config) -> Option<String> {
        {
            let loaded = self.loaded.lock().unwrap();
            if let Some(problem) = loaded.problem.as_ref().filter(|_| !loaded.genuine) {
                return Some(format!("The settings file can't be read: {problem}. Fix {} and try again.", config::config_path().display()));
            }
        }
        let ready = |p: Option<(&str, &config::Provider)>| p.is_some_and(|(_, p)| p.kind.transcribes() && p.problem().is_none());
        if ready(cfg.transcriber()) || ready(cfg.fallback_transcriber()) {
            return None;
        }
        cfg.problems().into_iter().next()
    }

    /// End the recording and go on to transcribing it. `expected` pins this
    /// to one session. A no-op unless recording.
    pub fn stop(&self, expected: Option<SessionId>, why: &str) {
        let mut cell = self.cell();
        let streaming = cell.current.as_ref().is_some_and(|c| c.streaming);
        let state = if streaming { State::Streaming } else { State::Transcribing };
        let Some(session) = cell.machine.stop(expected, state) else { return };
        tracing::info!("recording stopped: {why}");
        if let Some(recording) = cell.current.as_ref().and_then(|c| c.recording.as_ref()) {
            recording.stop();
        }
        self.parts.sink.event(session, Event::State { state });
    }

    /// End the session without a text, or dismiss how the last one ended.
    pub fn cancel(&self) {
        let mut cell = self.cell();
        let (session, before) = (cell.machine.session(), cell.machine.state());
        if cell.machine.cancel().is_some() {
            let current = cell.current.take();
            let recoverable = current.as_ref().is_some_and(|c| {
                c.recovering || c.recording.as_ref().is_some_and(|r| r.secs() >= MIN_KEPT_SECS)
            });
            if let Some(current) = current {
                if let Some(recording) = &current.recording {
                    recording.abandon();
                }
                let _ = current.cancel.send(true);
            }
            tracing::info!("cancelled");
            self.parts.sink.event(session, Event::Discarded { reason: DiscardReason::Cancelled, recoverable });
        }
        if before != State::Idle {
            self.parts.sink.event(session, Event::State { state: State::Idle });
        }
    }

    /// Transcribe and deliver the newest recording that didn't become text.
    pub async fn recover_last(self: &Arc<Self>) -> Result<(), String> {
        if self.state().is_busy() {
            return Err("Already recording or transcribing.".into());
        }
        // It may have been cancelled a moment ago.
        if !self.settle(Duration::from_secs(10)).await {
            // Going ahead would bring back an older one.
            return Err("The last recording is still being saved. Try again in a moment.".into());
        }
        let store = self.parts.store.clone();
        let entry = blocking(move || store.latest_recoverable()).await.map_err(say)?.ok_or("There is no recording to recover.")?;
        let begun = self.begin(State::Transcribing, true).ok_or("Already recording or transcribing.")?;
        let (session, cancelled) = begun;
        self.parts.sink.event(session, Event::State { state: State::Transcribing });
        session::Session::new(self, session, self.config(), cancelled).recover(entry);
        Ok(())
    }

    pub fn set_app(&self, session: SessionId, app: &str) {
        let mut cell = self.cell();
        if cell.machine.is_current(session) {
            if let Some(current) = &mut cell.current {
                current.app = Some(app.trim().to_string()).filter(|a| !a.is_empty());
            }
        }
    }

    pub async fn report_delivery(&self, session: SessionId, outcome: &str, detail: String) -> Result<(), String> {
        let outcome = Outcome::parse(outcome).ok_or_else(|| format!("unknown outcome \"{outcome}\""))?;
        if outcome == Outcome::Failed {
            tracing::warn!("the text could not be delivered: {detail}");
        }
        let row = self.cell().rows.iter().find(|(s, _)| *s == session).map(|(_, row)| *row);
        let Some(row) = row else { return Ok(()) };
        let store = self.parts.store.clone();
        blocking(move || store.set_delivery(row, outcome, &detail)).await.map_err(say)?;
        self.parts.sink.history_changed();
        Ok(())
    }

    pub fn last_text(&self) -> String {
        self.cell().last.as_ref().map(|(_, text)| text.clone()).unwrap_or_default()
    }

    // ── Announcements ────────────────────────────────────────────────────────

    /// Move `session` on, if it is still current.
    fn advance(&self, session: SessionId, state: State) -> bool {
        let mut cell = self.cell();
        if cell.machine.is_current(session) && cell.machine.state() == state {
            return true;
        }
        let moved = cell.machine.advance(session, state);
        if moved {
            self.parts.sink.event(session, Event::State { state });
        }
        moved
    }

    /// End `session` in `state`, saying `last` just before. False if it is
    /// no longer current.
    fn conclude(&self, session: SessionId, last: Event, state: State) -> bool {
        let mut cell = self.cell();
        if !cell.machine.advance(session, state) {
            return false;
        }
        cell.current = None;
        if let Event::Text { text, history_id, .. } = &last {
            cell.last = Some((*history_id, text.clone()));
            if let Some(row) = history_id {
                cell.rows.push_front((session, *row));
                cell.rows.truncate(RECENT_ROWS);
            }
        }
        self.parts.sink.event(session, last);
        self.parts.sink.event(session, Event::State { state });
        true
    }

    fn fail(&self, session: SessionId, message: String) -> bool {
        tracing::error!("{message}");
        self.conclude(session, Event::Error { message }, State::Error)
    }

    // ── History ──────────────────────────────────────────────────────────────

    pub async fn query(&self, query: String, limit: u32, before: i64) -> Result<Vec<Entry>, String> {
        let store = self.parts.store.clone();
        blocking(move || store.query(&query, limit, before)).await.map_err(say)
    }

    async fn entry(&self, id: i64) -> Result<Entry, String> {
        let store = self.parts.store.clone();
        blocking(move || store.get(id)).await.map_err(say)?.ok_or_else(|| format!("There is no history entry {id}."))
    }

    /// Transcribe an entry's recording again, with today's settings.
    pub async fn retry(&self, id: i64) -> Result<String, String> {
        let cfg   = self.config();
        let entry = self.entry(id).await?;
        let store = self.parts.store.clone();
        let (samples, rate) = blocking(move || store.load_audio(id)).await.map_err(say)?;
        let store = self.parts.store.clone();
        let transcript = match pipeline::transcribe(&self.parts.speech, &cfg, &samples, rate).await {
            Ok(t) if t.text.is_empty() => return Err("No speech was found in this recording.".into()),
            Ok(t)  => t,
            Err(e) => {
                let error = e.clone();
                blocking(move || store.set_failed(id, &error)).await.map_err(say)?;
                self.parts.sink.history_changed();
                return Err(e);
            }
        };
        let (text, original) = self.polished(&cfg, entry.app.as_deref(), transcript.text).await;
        self.store_text(id, text, original, Some(transcript.provider)).await
    }

    /// Polish an entry again, starting from what was transcribed rather than
    /// from an earlier polish: that would compound the model's edits.
    pub async fn repolish(&self, id: i64) -> Result<String, String> {
        let cfg   = self.config();
        let entry = self.entry(id).await?;
        let raw   = entry.text_original.filter(|t| !t.is_empty()).unwrap_or(entry.text);
        if raw.is_empty() {
            return Err("This entry has no text yet. Transcribe it first.".into());
        }
        let text = pipeline::polish(&self.parts.polisher, &cfg, entry.app.as_deref(), &raw).await?;
        let original = (text != raw).then_some(raw);
        self.store_text(id, text, original, None).await
    }

    async fn store_text(&self, id: i64, text: String, original: Option<String>, provider: Option<String>) -> Result<String, String> {
        let (store, saved) = (self.parts.store.clone(), text.clone());
        blocking(move || store.set_text(id, &saved, original.as_deref(), provider.as_deref())).await.map_err(say)?;
        self.refresh_last(id, &text);
        self.parts.sink.history_changed();
        Ok(text)
    }

    /// Save the user's own version. Returns words worth adding to the
    /// vocabulary.
    pub async fn correct(&self, id: i64, text: String) -> Result<Vec<String>, String> {
        let text = text.trim().to_string();
        if text.is_empty() {
            return Err("The text is empty. Delete the entry instead.".into());
        }
        let (store, saved) = (self.parts.store.clone(), text.clone());
        let before = blocking(move || store.correct(id, &saved)).await.map_err(say)?;
        self.refresh_last(id, &text);
        self.parts.sink.history_changed();
        Ok(vocabulary::suggest(&before, &text, &self.config().vocabulary.terms))
    }

    /// Keep `LastText` in step with its row.
    fn refresh_last(&self, id: i64, text: &str) {
        if let Some((Some(row), last)) = &mut self.cell().last {
            if *row == id {
                *last = text.to_string();
            }
        }
    }

    pub async fn delete(&self, id: i64) -> Result<(), String> {
        let store = self.parts.store.clone();
        blocking(move || store.delete(id)).await.map_err(say)?;
        self.cell().last.take_if(|(row, _)| *row == Some(id));
        self.parts.sink.history_changed();
        Ok(())
    }

    pub async fn clear(&self) -> Result<(), String> {
        let store = self.parts.store.clone();
        blocking(move || store.clear()).await.map_err(say)?;
        self.cell().last = None;
        self.parts.sink.history_changed();
        Ok(())
    }

    /// The text to deliver, and the transcript if polishing changed it.
    async fn polished(&self, cfg: &Config, app: Option<&str>, raw: String) -> (String, Option<String>) {
        if !cfg.should_polish(&raw, app) {
            return (raw, None);
        }
        match pipeline::polish(&self.parts.polisher, cfg, app, &raw).await {
            Ok(text) if text == raw => (raw, None),
            Ok(text) => (text, Some(raw)),
            Err(e) => {
                tracing::warn!("polishing failed, delivering the transcript as it is: {e}");
                (raw, None)
            }
        }
    }

    /// Apply the limits now. Also needed when nothing is being recorded.
    pub async fn purge(&self) {
        let (store, limits) = (self.parts.store.clone(), self.config().history.clone());
        match blocking(move || store.purge(&limits, now())).await {
            Ok(true)  => self.parts.sink.history_changed(),
            Ok(false) => {}
            Err(e)    => tracing::warn!("could not remove old history entries: {e:#}"),
        }
    }

    /// Give recordings that an earlier run left unfinished a history row.
    /// Only call this as the one daemon on the bus: another's recording in
    /// progress looks the same. `unsettled` has to be from before the first
    /// call could come in: it may be the very `RecoverLast` that started this.
    pub async fn adopt_leftovers(self: &Arc<Self>, unsettled: Unsettled) {
        let (store, hidden, first) = (self.parts.store.clone(), !self.config().history.enabled, self.first);
        let adopted = tokio::task::spawn_blocking(move || {
            let mut adopted = 0;
            for (session, path) in spool::leftovers(&store.spool(), first) {
                match adopt(&store, session, &path, hidden) {
                    Ok(kept) => adopted += usize::from(kept),
                    Err(e)   => tracing::warn!("could not recover {}: {e:#}", path.display()),
                }
            }
            adopted
        })
        .await
        .unwrap_or(0);
        if adopted > 0 {
            tracing::info!("found {adopted} interrupted recording(s)");
            self.parts.sink.history_changed();
        }
        drop(unsettled);
        self.purge().await;
    }

    // ── Settings ─────────────────────────────────────────────────────────────

    pub async fn reload(&self) -> Result<(), String> {
        let settings = self.parts.settings.clone();
        match blocking(move || settings.load()).await {
            Ok(config) => {
                self.use_config(config);
                Ok(())
            }
            Err(e) => {
                let problem = say(e);
                tracing::error!("config.json can't be used, keeping the previous settings: {problem}");
                self.loaded.lock().unwrap().problem = Some(problem.clone());
                Err(problem)
            }
        }
    }

    fn use_config(&self, config: Config) {
        *self.loaded.lock().unwrap() = Loaded { config: Arc::new(config), problem: None, genuine: true };
        tracing::info!("settings reloaded");
    }

    pub async fn add_vocabulary(&self, terms: Vec<String>) -> Result<(), String> {
        let settings = self.parts.settings.clone();
        let config = blocking(move || settings.add_terms(&terms)).await.map_err(say)?;
        self.use_config(config);
        Ok(())
    }

    pub async fn microphones(&self) -> Result<Vec<String>, String> {
        let mic = self.parts.mic.clone();
        tokio::task::spawn_blocking(move || mic.list()).await.map_err(|e| e.to_string())?
    }

    /// Finish the file of a recording in progress. The next run finds it.
    pub async fn shut_down(&self) {
        let recording = {
            let mut cell = self.cell();
            cell.closing = true;
            cell.current.as_ref().and_then(|c| c.recording.clone())
        };
        let Some(recording) = recording else { return };
        recording.abandon();
        for _ in 0..200 {
            if recording.is_finished() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn is_closing(&self) -> bool {
        self.cell().closing
    }
}

/// Turn one leftover file into a history row, or delete it if there is
/// nothing on it. Returns whether there is a new row.
fn adopt(store: &Store, session: SessionId, path: &std::path::Path, hidden: bool) -> Result<bool> {
    let name = session.to_string();
    // The daemon may have died between saving the row and deleting this.
    let saved = store.recordings().join(format!("{name}.flac"));
    let has_row = store.has_audio(&saved)?;
    let (samples, rate) = codec::decode(&std::fs::read(path)?).unwrap_or_default();
    let too_short = samples.len() as f32 / (rate.max(1) as f32) < session::MIN_SECS;
    let keep = !has_row && !too_short && !speech::is_blank(&samples, rate);
    if keep {
        let audio = store.save_audio(&name, &samples, rate)?;
        store.insert(&New {
            // Session ids are the time in milliseconds.
            timestamp:     (session / 1000) as i64,
            text:          String::new(),
            text_original: None,
            status:        Status::Interrupted,
            error:         Some("Interrupted before it was transcribed".into()),
            audio:         Some(audio),
            duration_ms:   Some(session::millis(samples.len(), rate)),
            app:           None,
            provider:      None,
            hidden,
        })?;
    }
    std::fs::remove_file(path)?;
    Ok(keep)
}
