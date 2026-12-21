//! The D-Bus face of the engine. The interface is documented in
//! `docs/architecture.md`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::json;
use tokio::sync::mpsc;
use transcriber_core::dbus::{INTERFACE_NAME, OBJECT_PATH, SERVICE_NAME};
use transcriber_core::event::Event;
use transcriber_core::session::SessionId;
use zbus::fdo::{self, RequestNameFlags};
use zbus::names::InterfaceName;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::Value;
use zbus::{interface, Connection};

use crate::connections;
use crate::engine::{Engine, Sink};
use crate::history::Entry;

// ── Engine to bus ────────────────────────────────────────────────────────────

pub enum Out {
    Event(SessionId, Event),
    HistoryChanged,
    Notice(String),
}

/// Queues what the engine says; `relay` sends it, one thing at a time, which
/// keeps the order.
pub struct Outbox {
    out:    mpsc::UnboundedSender<Out>,
    levels: mpsc::Sender<f64>,
}

pub struct Outgoing {
    out:    mpsc::UnboundedReceiver<Out>,
    levels: mpsc::Receiver<f64>,
}

pub fn outbox() -> (Arc<Outbox>, Outgoing) {
    let (out, out_rx) = mpsc::unbounded_channel();
    // Levels are only worth something fresh: when the bus is slow, drop them.
    let (levels, levels_rx) = mpsc::channel(2);
    (Arc::new(Outbox { out, levels }), Outgoing { out: out_rx, levels: levels_rx })
}

impl Sink for Outbox {
    fn event(&self, session: SessionId, event: Event) {
        let _ = self.out.send(Out::Event(session, event));
    }

    fn level(&self, level: f64) {
        let _ = self.levels.try_send(level);
    }

    fn history_changed(&self) {
        let _ = self.out.send(Out::HistoryChanged);
    }

    fn notice(&self, text: &str) {
        let _ = self.out.send(Out::Notice(text.to_string()));
    }
}

/// Send signals until the engine is gone.
pub async fn relay(conn: Connection, mut outgoing: Outgoing) -> zbus::Result<()> {
    let emitter = SignalEmitter::new(&conn, OBJECT_PATH)?.into_owned();
    loop {
        let sent = tokio::select! {
            biased;
            out = outgoing.out.recv() => match out {
                Some(Out::Event(session, event)) => send_event(&emitter, session, &event).await,
                Some(Out::HistoryChanged)        => Interface::history_changed(&emitter).await,
                Some(Out::Notice(text))          => {
                    tokio::spawn(notify(conn.clone(), text));
                    Ok(())
                }
                None => return Ok(()),
            },
            Some(level) = outgoing.levels.recv() => Interface::audio_level(&emitter, level).await,
        };
        if let Err(e) = sent {
            tracing::warn!("could not send a signal: {e}");
        }
    }
}

/// `SessionEvent`, and then what version 1 sent for the same thing.
async fn send_event(emitter: &SignalEmitter<'_>, session: SessionId, event: &Event) -> zbus::Result<()> {
    Interface::session_event(emitter, session, &event.to_json()).await?;
    match event {
        Event::State { state } => {
            Interface::state_changed(emitter, state.as_str()).await?;
            let changed = HashMap::from([("CurrentState", Value::from(state.as_str()))]);
            let name = InterfaceName::from_static_str_unchecked(INTERFACE_NAME);
            fdo::Properties::properties_changed(emitter, name, changed, Cow::Borrowed(&[])).await
        }
        Event::Chunk { text }           => Interface::transcription_chunk(emitter, text).await,
        // Scripts paste on this one, so it must stay tied to delivery:
        // retries and corrections don't come this way.
        Event::Text { text, .. }        => Interface::transcription_ready(emitter, text).await,
        Event::Error { message }        => Interface::error_occurred(emitter, message).await,
        Event::Discarded { reason, .. } => Interface::session_discarded(emitter, reason.as_str()).await,
    }
}

/// A desktop notification, for things that have no place in a session.
async fn notify(conn: Connection, text: String) {
    tracing::warn!("{text}");
    let hints: HashMap<&str, Value> = HashMap::from([("desktop-entry", Value::from("org.transcriber.Settings"))]);
    let actions: [&str; 0] = [];
    let body = ("Transcriber", 0u32, "audio-input-microphone-symbolic", "Transcriber", text.as_str(), actions, hints, -1i32);
    let call = conn.call_method(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        Some("org.freedesktop.Notifications"),
        "Notify",
        &body,
    );
    match tokio::time::timeout(Duration::from_secs(5), call).await {
        Ok(Ok(_))  => {}
        Ok(Err(e)) => tracing::debug!("no notification: {e}"),
        Err(_)     => tracing::debug!("no notification: timed out"),
    }
}

// ── Bus to engine ────────────────────────────────────────────────────────────

pub struct Interface {
    engine: Arc<Engine>,
    http:   reqwest::Client,
}

impl Interface {
    pub fn new(engine: Arc<Engine>, http: reqwest::Client) -> Self {
        Self { engine, http }
    }
}

fn reply<T>(result: Result<T, String>) -> fdo::Result<T> {
    result.map_err(fdo::Error::Failed)
}

fn to_json(value: &impl serde::Serialize) -> fdo::Result<String> {
    serde_json::to_string(value).map_err(|e| fdo::Error::Failed(e.to_string()))
}

/// Version 1 knew two outcomes.
fn v1_entry(e: Entry) -> serde_json::Value {
    let ok = e.status == "ok";
    json!({
        "id":            e.id,
        "timestamp":     e.timestamp,
        "text":          e.text,
        "status":        if ok { "ok" } else { "failed" },
        "error":         if ok { None } else { e.error.or(Some(e.status)) },
        "wav_path":      e.audio_path,
        "text_original": e.text_original,
    })
}

// Every method takes `&self`: zbus locks the interface for the length of a
// call, and `&mut self` would keep Cancel waiting for a slow one.
#[interface(name = "org.transcriber.Daemon")]
impl Interface {
    async fn toggle(&self) -> fdo::Result<()> {
        reply(self.engine.toggle().await)
    }

    async fn start_recording(&self) -> fdo::Result<()> {
        reply(self.engine.start().await)
    }

    async fn stop_recording(&self) {
        self.engine.stop(None, "asked to");
    }

    async fn cancel(&self) {
        self.engine.cancel();
    }

    async fn recover_last(&self) -> fdo::Result<()> {
        reply(self.engine.recover_last().await)
    }

    async fn set_session_app(&self, session: u64, app: &str) {
        self.engine.set_app(session, app);
    }

    async fn report_delivery(&self, session: u64, outcome: &str, detail: String) -> fdo::Result<()> {
        reply(self.engine.report_delivery(session, outcome, detail).await)
    }

    async fn last_text(&self) -> String {
        self.engine.last_text()
    }

    async fn query_history(&self, query: String, limit: u32, before_id: i64) -> fdo::Result<String> {
        to_json(&reply(self.engine.query(query, limit, before_id).await)?)
    }

    async fn get_history(&self, limit: u32) -> fdo::Result<String> {
        let entries = reply(self.engine.query(String::new(), limit, 0).await)?;
        to_json(&entries.into_iter().map(v1_entry).collect::<Vec<_>>())
    }

    /// The path is ignored: a caller must not be able to have an arbitrary
    /// file uploaded.
    async fn retry_transcription(&self, id: i64, _path: &str) -> fdo::Result<String> {
        reply(self.engine.retry(id).await)
    }

    async fn repolish_entry(&self, id: i64) -> fdo::Result<String> {
        reply(self.engine.repolish(id).await)
    }

    async fn correct_entry(&self, id: i64, text: String) -> fdo::Result<Vec<String>> {
        reply(self.engine.correct(id, text).await)
    }

    async fn delete_history_entry(&self, id: i64) -> fdo::Result<()> {
        reply(self.engine.delete(id).await)
    }

    async fn clear_history(&self) -> fdo::Result<()> {
        reply(self.engine.clear().await)
    }

    async fn add_vocabulary(&self, terms: Vec<String>) -> fdo::Result<()> {
        reply(self.engine.add_vocabulary(terms).await)
    }

    async fn list_microphones(&self) -> fdo::Result<Vec<String>> {
        reply(self.engine.microphones().await)
    }

    async fn test_connections(&self) -> fdo::Result<String> {
        to_json(&connections::test_all(&self.http, &self.engine.config(), self.engine.config_problem()).await)
    }

    async fn reload_config(&self) -> fdo::Result<()> {
        reply(self.engine.reload().await)
    }

    /// Announced by hand in `send_event`, in order with everything else.
    #[zbus(property(emits_changed_signal = "true"))]
    async fn current_state(&self) -> String {
        self.engine.state().as_str().into()
    }

    #[zbus(property(emits_changed_signal = "const"))]
    async fn version(&self) -> &'static str {
        env!("CARGO_PKG_VERSION")
    }

    #[zbus(signal)]
    async fn session_event(emitter: &SignalEmitter<'_>, session: u64, event: &str) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn audio_level(emitter: &SignalEmitter<'_>, level: f64) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn history_changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    // Version 1's signals, for scripts.
    #[zbus(signal)]
    async fn state_changed(emitter: &SignalEmitter<'_>, state: &str) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn error_occurred(emitter: &SignalEmitter<'_>, message: &str) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn session_discarded(emitter: &SignalEmitter<'_>, reason: &str) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn transcription_ready(emitter: &SignalEmitter<'_>, text: &str) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn transcription_chunk(emitter: &SignalEmitter<'_>, text: &str) -> zbus::Result<()>;
}

/// Put the interface on the session bus, then claim the name: whoever sees
/// the name can use everything behind it.
pub async fn serve(interface: Interface, outgoing: Outgoing) -> Result<Connection> {
    let conn = zbus::connection::Builder::session()?.serve_at(OBJECT_PATH, interface)?.build().await?;
    tokio::spawn(relay(conn.clone(), outgoing));
    conn.request_name_with_flags(SERVICE_NAME, RequestNameFlags::DoNotQueue.into())
        .await
        .with_context(|| format!("could not claim {SERVICE_NAME}; is another daemon running?"))?;
    Ok(conn)
}

#[cfg(test)]
mod tests;
