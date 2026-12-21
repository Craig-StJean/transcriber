//! The daemon: records, transcribes, polishes, remembers. Front ends reach it
//! over D-Bus. See `docs/architecture.md`.

mod audio;
mod connections;
mod cues;
mod dbus;
mod engine;
mod history;
mod pipeline;
mod providers;
mod recorder;

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tokio::signal::unix::{signal, SignalKind};
use tracing_subscriber::EnvFilter;
use transcriber_core::config;

/// How often to look for recordings past their time while nothing happens.
const PURGE_EVERY: Duration = Duration::from_secs(600);

/// One thread for everything asynchronous; what takes long has its own.
///
/// This keeps D-Bus calls in order. zbus makes each a task, and only with a
/// single thread do tasks begin in the order they were made. `StartRecording`
/// and `StopRecording` can arrive back to back, when a key is tapped while the
/// daemon is still starting, and swapping them would leave the microphone on.
fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread().enable_all().build()
}

fn main() -> Result<()> {
    if std::env::args().any(|a| a == "--version" || a == "-V") {
        println!("transcriber-daemon {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    // While there is only one thread: this may set an environment variable.
    audio::capture::provide_cookie(&config::data_dir());
    runtime()?.block_on(run())
}

async fn run() -> Result<()> {
    // The PulseAudio client calls every ordinary goodbye an error; real ones
    // reach us through the stream.
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info"))
        .add_directive("pulseaudio=off".parse()?);
    tracing_subscriber::fmt().with_env_filter(filter).init();
    // Before anything else, so that a stop during startup isn't missed.
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;

    let (outbox, outgoing) = dbus::outbox();
    let dir = config::data_dir();
    let store = history::Store::open(&dir).or_else(|e| {
        tracing::error!("the history can't be used: {e:#}");
        engine::Sink::notice(&*outbox, "The history can't be opened, so new texts won't be saved. Dictation still works.");
        history::Store::in_memory(&dir)
    })?;
    let services = Arc::new(providers::Services::new()?);
    let http     = services.http().clone();
    let engine   = engine::Engine::new(engine::Parts {
        mic:      Arc::new(audio::capture::SystemMicrophone),
        speech:   services.clone(),
        polisher: services,
        cues:     Arc::new(cues::Tones),
        sink:     outbox,
        settings: Arc::new(engine::ConfigFile),
        store:    Arc::new(store),
    });

    let unsettled = engine.unsettled();
    let _conn = dbus::serve(dbus::Interface::new(engine.clone(), http), outgoing).await?;
    tracing::info!("transcriber-daemon {} is ready", env!("CARGO_PKG_VERSION"));

    let housekeeping = engine.clone();
    tokio::spawn(async move {
        housekeeping.adopt_leftovers(unsettled).await;
        loop {
            tokio::time::sleep(PURGE_EVERY).await;
            housekeeping.purge().await;
        }
    });

    tokio::select! {
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
    }
    tracing::info!("shutting down");
    engine.shut_down().await;
    // Blocked threads, such as one opening a microphone, are not waited for.
    std::process::exit(0);
}
