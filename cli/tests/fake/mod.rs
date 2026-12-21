//! A stand-in daemon on a private bus, for testing front ends. It follows the
//! event order in `docs/architecture.md` and records the calls it gets.

#![allow(dead_code)]

use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use transcriber_core::event::{DeliveryPlan, DiscardReason, Event};
use transcriber_core::session::State;
use transcriber_core::{config::Config, dbus};
use zbus::object_server::SignalEmitter;
use zbus::{fdo, interface, Connection};

/// A message bus nobody else is on. Stops when dropped.
pub struct Bus {
    pub address: String,
    /// Scratch space, e.g. for `XDG_CONFIG_HOME`.
    pub dir:     TempDir,
    process:     Child,
}

impl Bus {
    /// `None` where there is no `dbus-daemon`, such as a build sandbox.
    pub fn start() -> Option<Self> {
        // Short, because socket paths may not exceed 107 bytes and Hyprland
        // adds 81 of its own.
        let dir = tempfile::Builder::new().prefix("t").rand_bytes(6).tempdir_in("/tmp").unwrap();
        let services = dir.path().join("services");
        std::fs::create_dir(&services).unwrap();
        let address = format!("unix:path={}/bus", dir.path().display());
        let config = dir.path().join("bus.conf");
        std::fs::write(&config, format!(
            r#"<busconfig><type>session</type><listen>{address}</listen><servicedir>{}</servicedir>
            <policy context="default"><allow send_destination="*" eavesdrop="true"/><allow eavesdrop="true"/>
            <allow own="*"/></policy></busconfig>"#,
            services.display(),
        )).unwrap();
        let process = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", config.display()))
            .arg("--nofork")
            .stdout(Stdio::null())
            .spawn();
        let Ok(process) = process else {
            eprintln!("skipped: no dbus-daemon here");
            return None;
        };
        let bus = Self { address, dir, process };
        for _ in 0..200 {
            if bus.dir.path().join("bus").exists() {
                return Some(bus);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("dbus-daemon didn't start");
    }

    pub async fn connect(&self) -> Connection {
        zbus::connection::Builder::address(self.address.as_str()).unwrap().build().await.unwrap()
    }

    /// Let the bus start the daemon on demand. "Starting" creates the returned
    /// file; the test then calls `Fake::start`.
    pub fn activatable(&self) -> std::path::PathBuf {
        let started = self.dir.path().join("started");
        let script = self.dir.path().join("start");
        std::fs::write(&script, format!("#!/bin/sh\n: > {}\nsleep 10\n", started.display())).unwrap();
        std::fs::write(
            self.dir.path().join("services").join("org.transcriber.Daemon.service"),
            format!("[D-BUS Service]\nName={}\nExec=/bin/sh {}\n", dbus::SERVICE_NAME, script.display()),
        ).unwrap();
        started
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[derive(Default)]
struct Inner {
    state:   State,
    session: u64,
    calls:   Vec<String>,
}

#[derive(Clone)]
struct Daemon {
    inner: Arc<Mutex<Inner>>,
    text:  String,
    plan:  DeliveryPlan,
}

pub struct Fake {
    conn:   Connection,
    daemon: Daemon,
}

impl Fake {
    /// `text` is what every recording turns out to say.
    pub async fn start(bus: &Bus, text: &str, plan: DeliveryPlan) -> Self {
        let daemon = Daemon {
            inner: Arc::new(Mutex::new(Inner { session: 100, ..Inner::default() })),
            text: text.into(),
            plan,
        };
        let conn = bus.connect().await;
        conn.object_server().at(dbus::OBJECT_PATH, daemon.clone()).await.unwrap();
        conn.request_name(dbus::SERVICE_NAME).await.unwrap();
        Self { conn, daemon }
    }

    pub async fn with_defaults(bus: &Bus) -> Self {
        Self::start(bus, "Hello there.", Config::default().delivery_plan()).await
    }

    pub fn calls(&self) -> Vec<String> {
        self.daemon.inner.lock().unwrap().calls.clone()
    }

    /// Wait for a call starting with `prefix`.
    pub async fn wait_for(&self, prefix: &str) -> String {
        for _ in 0..500 {
            if let Some(c) = self.calls().into_iter().find(|c| c.starts_with(prefix)) {
                return c;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("no call to {prefix}; got {:?}", self.calls());
    }

    pub fn state(&self) -> State {
        self.daemon.inner.lock().unwrap().state
    }

    pub async fn emit(&self, session: u64, event: Event) {
        let emitter = SignalEmitter::new(&self.conn, dbus::OBJECT_PATH).unwrap();
        self.daemon.send(&emitter, session, event).await.unwrap();
    }

    pub async fn level(&self, level: f64) {
        let emitter = SignalEmitter::new(&self.conn, dbus::OBJECT_PATH).unwrap();
        Daemon::audio_level(&emitter, level).await.unwrap();
    }

    /// Leave the bus, as a daemon does when it exits.
    pub async fn stop(self) {
        self.conn.close().await.unwrap();
    }
}

impl Daemon {
    fn called(&self, call: impl Into<String>) {
        self.inner.lock().unwrap().calls.push(call.into());
    }

    async fn send(&self, to: &SignalEmitter<'_>, session: u64, event: Event) -> zbus::Result<()> {
        if let Event::State { state } = &event {
            self.inner.lock().unwrap().state = *state;
        }
        Self::session_event(to, session, &event.to_json()).await
    }

    async fn begin(&self, to: &SignalEmitter<'_>, state: State) -> fdo::Result<()> {
        let session = {
            let mut i = self.inner.lock().unwrap();
            if i.state.is_busy() {
                return Err(fdo::Error::Failed("Already recording".into()));
            }
            i.session += 1;
            i.session
        };
        Ok(self.send(to, session, Event::State { state }).await?)
    }

    async fn finish(&self, to: &SignalEmitter<'_>) -> fdo::Result<()> {
        let session = self.inner.lock().unwrap().session;
        self.send(to, session, Event::State { state: State::Transcribing }).await?;
        let text = Event::Text { text: self.text.clone(), history_id: Some(1), how: self.plan.clone() };
        self.send(to, session, text).await?;
        Ok(self.send(to, session, Event::State { state: State::Done }).await?)
    }
}

// Not a task per call, zbus's default: calls queued while the daemon was being
// started would run in any order, and a Stop overtake the Start before it.
#[interface(name = "org.transcriber.Daemon", spawn = false)]
impl Daemon {
    async fn toggle(&self, #[zbus(signal_emitter)] to: SignalEmitter<'_>) -> fdo::Result<()> {
        self.called("Toggle");
        let state = self.inner.lock().unwrap().state;
        match state {
            State::Recording   => self.finish(&to).await,
            s if s.is_busy()   => Ok(()),
            _                  => self.begin(&to, State::Recording).await,
        }
    }

    async fn start_recording(&self, #[zbus(signal_emitter)] to: SignalEmitter<'_>) -> fdo::Result<()> {
        self.called("StartRecording");
        self.begin(&to, State::Recording).await
    }

    async fn stop_recording(&self, #[zbus(signal_emitter)] to: SignalEmitter<'_>) -> fdo::Result<()> {
        self.called("StopRecording");
        let state = self.inner.lock().unwrap().state;
        if state == State::Recording { self.finish(&to).await } else { Ok(()) }
    }

    async fn cancel(&self, #[zbus(signal_emitter)] to: SignalEmitter<'_>) -> fdo::Result<()> {
        self.called("Cancel");
        let session = self.inner.lock().unwrap().session;
        self.send(&to, session, Event::Discarded { reason: DiscardReason::Cancelled, recoverable: true }).await?;
        Ok(self.send(&to, session, Event::State { state: State::Idle }).await?)
    }

    async fn recover_last(&self) -> fdo::Result<()> {
        self.called("RecoverLast");
        Err(fdo::Error::Failed("There is no recording to recover".into()))
    }

    fn set_session_app(&self, session: u64, app: &str) {
        self.called(format!("SetSessionApp {session} {app}"));
    }

    fn report_delivery(&self, session: u64, outcome: &str, detail: &str) {
        self.called(format!("ReportDelivery {session} {outcome} {detail}").trim_end());
    }

    fn last_text(&self) -> String {
        self.text.clone()
    }

    fn query_history(&self, query: &str, limit: u32, before_id: i64) -> String {
        self.called(format!("QueryHistory {query:?} {limit} {before_id}"));
        serde_json::json!([
            {"id": 12, "timestamp": 1_797_814_389, "text": self.text, "text_original": null, "status": "ok",
             "error": null, "audio_path": null, "duration_ms": 6310, "app": "foot", "provider": "Groq",
             "delivery": "pasted"},
            {"id": 11, "timestamp": 1_797_814_000, "text": "", "status": "failed", "error": "Groq: 401"},
        ])
        .to_string()
    }

    fn retry_transcription(&self, id: i64, _ignored: &str) -> fdo::Result<String> {
        self.called(format!("RetryTranscription {id}"));
        if id == 12 { Ok(self.text.clone()) } else { Err(fdo::Error::Failed(format!("No recording {id}"))) }
    }

    fn add_vocabulary(&self, terms: Vec<String>) {
        self.called(format!("AddVocabulary {}", terms.join(",")));
    }

    fn list_microphones(&self) -> Vec<String> {
        vec!["Built-in".into(), "USB".into()]
    }

    fn test_connections(&self) -> String {
        r#"[{"name":"Groq","ok":true,"detail":"key works"},{"name":"Offline","ok":false,"detail":"no model"}]"#.into()
    }

    fn reload_config(&self) {
        self.called("ReloadConfig");
    }

    #[zbus(property)]
    fn current_state(&self) -> String {
        self.inner.lock().unwrap().state.as_str().into()
    }

    #[zbus(property)]
    fn version(&self) -> String {
        "0.0-fake".into()
    }

    #[zbus(signal)]
    async fn session_event(to: &SignalEmitter<'_>, session: u64, event: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn audio_level(to: &SignalEmitter<'_>, level: f64) -> zbus::Result<()>;
}
