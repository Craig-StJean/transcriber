//! The one Rust client for the daemon's D-Bus interface: a typed proxy plus
//! an ordered stream of what the daemon is doing.

use futures_util::{Stream, StreamExt};
use transcriber_core::event::Event;
use transcriber_core::session::{SessionId, State};
use zbus::Connection;

/// Documented in `docs/architecture.md`; implemented in `daemon/src/dbus.rs`.
#[zbus::proxy(
    interface = "org.transcriber.Daemon",
    default_service = "org.transcriber.Daemon",
    default_path = "/org/transcriber/Daemon",
    gen_blocking = false,
)]
pub trait Daemon {
    async fn toggle(&self) -> zbus::Result<()>;
    async fn start_recording(&self) -> zbus::Result<()>;
    async fn stop_recording(&self) -> zbus::Result<()>;
    async fn cancel(&self) -> zbus::Result<()>;
    async fn recover_last(&self) -> zbus::Result<()>;
    async fn set_session_app(&self, session: u64, app: &str) -> zbus::Result<()>;
    async fn report_delivery(&self, session: u64, outcome: &str, detail: &str) -> zbus::Result<()>;
    async fn last_text(&self) -> zbus::Result<String>;

    async fn query_history(&self, query: &str, limit: u32, before_id: i64) -> zbus::Result<String>;
    async fn retry_transcription(&self, id: i64, wav_path: &str) -> zbus::Result<String>;
    async fn repolish_entry(&self, id: i64) -> zbus::Result<String>;
    async fn correct_entry(&self, id: i64, text: &str) -> zbus::Result<Vec<String>>;
    async fn delete_history_entry(&self, id: i64) -> zbus::Result<()>;
    async fn clear_history(&self) -> zbus::Result<()>;

    async fn add_vocabulary(&self, terms: &[&str]) -> zbus::Result<()>;
    async fn list_microphones(&self) -> zbus::Result<Vec<String>>;
    async fn test_connections(&self) -> zbus::Result<String>;
    async fn reload_config(&self) -> zbus::Result<()>;

    #[zbus(property)]
    fn current_state(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn version(&self) -> zbus::Result<String>;

    #[zbus(signal)]
    async fn session_event(&self, session: u64, event: String) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn audio_level(&self, level: f64) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn history_changed(&self) -> zbus::Result<()>;
}

/// Something a front end reacts to.
#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    /// In the order the daemon sent them.
    Session(SessionId, Event),
    /// Microphone level, 0 to 1, about 30 times a second while recording.
    Level(f64),
    /// The daemon appeared or restarted; `State` is what it is doing now.
    Connected(State),
    /// The daemon left the bus. Anything in flight is gone.
    Disconnected,
}

/// A proxy that is safe to keep across daemon restarts. Property caching is
/// off because a stale `CurrentState` is exactly what would mislead a toggle.
pub async fn proxy(conn: &Connection) -> zbus::Result<DaemonProxy<'static>> {
    DaemonProxy::builder(conn).cache_properties(zbus::proxy::CacheProperties::No).build().await
}

/// Follow the daemon across restarts. Never starts it.
///
/// Session events come through a single subscription, so they keep the
/// daemon's order. The stream ends only when the bus connection does.
pub async fn updates(proxy: &DaemonProxy<'static>) -> zbus::Result<impl Stream<Item = Update> + Unpin + 'static> {
    enum Raw {
        Update(Update),
        Owner(bool),
    }

    // Subscribed before asking who owns the name, so a daemon that starts in
    // between is not missed.
    let owners = proxy.inner().receive_owner_changed().await?.map(|o| Raw::Owner(o.is_some()));
    let events = proxy.receive_session_event().await?.filter_map(|s| async move {
        let args = s.args().ok()?;
        let event = Event::from_json(args.event())?;
        Some(Raw::Update(Update::Session(*args.session(), event)))
    });
    let levels = proxy
        .receive_audio_level()
        .await?
        .filter_map(|s| async move { Some(Raw::Update(Update::Level(*s.args().ok()?.level()))) });

    let running = zbus::fdo::DBusProxy::new(proxy.inner().connection())
        .await?
        .name_has_owner(transcriber_core::dbus::SERVICE_NAME.try_into()?)
        .await?;
    let first = futures_util::stream::iter([Raw::Owner(running)]);

    let merged = futures_util::stream::select(first.chain(owners), futures_util::stream::select(events, levels));
    let proxy = proxy.clone();
    Ok(Box::pin(merged.then(move |raw| {
        let proxy = proxy.clone();
        async move {
            match raw {
                Raw::Update(u)    => u,
                Raw::Owner(false) => Update::Disconnected,
                // Reading a property only while the name is owned: otherwise
                // the read would start the daemon as a side effect.
                Raw::Owner(true)  => match proxy.current_state().await {
                    Ok(s)  => Update::Connected(State::parse(&s).unwrap_or_default()),
                    Err(e) => {
                        tracing::warn!("could not read CurrentState: {e}");
                        Update::Connected(State::Idle)
                    }
                },
            }
        }
    })))
}

/// Why a call to the daemon failed, in words for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallError {
    /// It isn't running and the bus couldn't start it, or it went away.
    Unreachable(String),
    /// It answered with an error.
    Refused(String),
}

impl CallError {
    fn of(name: &str, detail: Option<&str>) -> Self {
        let error = name.strip_prefix("org.freedesktop.DBus.Error.").unwrap_or_default();
        match error {
            "ServiceUnknown" | "NameHasNoOwner" => Self::Unreachable("The transcriber daemon isn't installed or can't be started".into()),
            "NoReply" | "TimedOut" | "Disconnected" => Self::Unreachable("The transcriber daemon stopped answering".into()),
            e if e.starts_with("Spawn") => Self::Unreachable("The transcriber daemon failed to start".into()),
            _ => Self::Refused(detail.filter(|d| !d.is_empty()).unwrap_or(name).to_string()),
        }
    }
}

impl From<&zbus::Error> for CallError {
    fn from(e: &zbus::Error) -> Self {
        match e {
            zbus::Error::MethodError(name, detail, _) => Self::of(name.as_str(), detail.as_deref()),
            zbus::Error::FDO(e) => Self::Refused(e.to_string()),
            e => Self::Unreachable(format!("Could not reach the session bus: {e}")),
        }
    }
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::Unreachable(s) | Self::Refused(s) => f.write_str(s),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_daemon_is_told_apart_from_a_refusal() {
        let of = |name: &str, detail| CallError::of(name, detail);
        assert!(matches!(of("org.freedesktop.DBus.Error.ServiceUnknown", Some("x")), CallError::Unreachable(_)));
        assert!(matches!(of("org.freedesktop.DBus.Error.Spawn.ChildExited", None), CallError::Unreachable(_)));
        assert_eq!(of("org.freedesktop.DBus.Error.Failed", Some("Busy")), CallError::Refused("Busy".into()));
        assert_eq!(of("com.example.Odd", None), CallError::Refused("com.example.Odd".into()));
    }
}
