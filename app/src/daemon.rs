//! Calling the daemon from GTK code.
//!
//! D-Bus runs on a small tokio runtime of its own; everything here hands work
//! to it and gives back futures that can be awaited on the GTK main loop.

use std::fmt;
use std::future::Future;
use std::sync::OnceLock;
use std::time::Duration;

use futures_util::StreamExt;
use tokio::runtime::Runtime;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use tokio::sync::OnceCell;
use transcriber_client::{DaemonProxy, Update};

use crate::ui;

/// For quick bookkeeping calls.
pub const SHORT: Duration = Duration::from_secs(5);
/// Transcribing a long recording again and polishing it can take minutes.
pub const RETRY: Duration = Duration::from_secs(300);
/// One chat completion, but a slow or queued model can take a while.
pub const POLISH: Duration = Duration::from_secs(120);
/// The daemon tests each provider with its own timeout of around 10 s.
pub const TEST: Duration = Duration::from_secs(45);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallError {
    /// Not running, and the bus doesn't know how to start it.
    Absent,
    TimedOut,
    /// The running daemon doesn't have the method: it predates this app.
    Outdated,
    Failed(String),
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Absent    => f.write_str("the background service isn't running"),
            Self::TimedOut  => f.write_str("the background service took too long to answer"),
            Self::Outdated  => f.write_str("the background service is an older version; restart it"),
            Self::Failed(m) => f.write_str(m),
        }
    }
}

fn from_method(name: &str, detail: Option<&str>) -> CallError {
    match name.rsplit('.').next().unwrap_or(name) {
        "ServiceUnknown" | "NameHasNoOwner"                    => CallError::Absent,
        "UnknownMethod" | "UnknownProperty" | "UnknownInterface" => CallError::Outdated,
        "NoReply" | "TimedOut" | "Timeout"                     => CallError::TimedOut,
        _ => CallError::Failed(detail.filter(|d| !d.is_empty()).unwrap_or(name).to_string()),
    }
}

impl From<zbus::Error> for CallError {
    fn from(e: zbus::Error) -> Self {
        use zbus::DBusError;
        match e {
            zbus::Error::MethodError(name, detail, _) => from_method(name.as_str(), detail.as_deref()),
            zbus::Error::FDO(e)                       => from_method(e.name().as_str(), e.description()),
            e                                         => Self::Failed(e.to_string()),
        }
    }
}

fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("could not start the D-Bus thread")
    })
}

async fn proxy() -> zbus::Result<DaemonProxy<'static>> {
    static PROXY: OnceCell<DaemonProxy<'static>> = OnceCell::const_new();
    PROXY
        .get_or_try_init(|| async { transcriber_client::proxy(&zbus::Connection::session().await?).await })
        .await
        .cloned()
}

async fn call_here<T, F: Future<Output = zbus::Result<T>>>(
    limit: Duration,
    f: impl FnOnce(DaemonProxy<'static>) -> F,
) -> Result<T, CallError> {
    let work = async { f(proxy().await?).await };
    match tokio::time::timeout(limit, work).await {
        Ok(result) => result.map_err(CallError::from),
        Err(_)     => Err(CallError::TimedOut),
    }
}

/// Call the daemon, starting it if it is installed but not running.
pub async fn call<T, F>(
    limit: Duration,
    f: impl FnOnce(DaemonProxy<'static>) -> F + Send + 'static,
) -> Result<T, CallError>
where
    T: Send + 'static,
    F: Future<Output = zbus::Result<T>> + Send + 'static,
{
    runtime()
        .spawn(call_here(limit, f))
        .await
        .unwrap_or_else(|e| Err(CallError::Failed(format!("internal error: {e}"))))
}

/// The same for shutdown, when the main loop no longer runs futures. Short,
/// because the user is waiting for the window to go.
pub fn call_now<T, F: Future<Output = zbus::Result<T>>>(f: impl FnOnce(DaemonProxy<'static>) -> F) -> Result<T, CallError> {
    runtime().block_on(call_here(Duration::from_secs(1), f))
}

/// Whether some program owns `name` on the session bus.
pub async fn name_is_owned(name: &'static str) -> bool {
    let ask = async move {
        let conn = proxy().await?.inner().connection().clone();
        zbus::Result::Ok(zbus::fdo::DBusProxy::new(&conn).await?.name_has_owner(name.try_into()?).await?)
    };
    runtime().spawn(ask).await.is_ok_and(|r| r.unwrap_or(false))
}

#[derive(Debug)]
pub enum Signal {
    Update(Update),
    HistoryChanged,
}

/// Everything the daemon announces, across restarts of it, microphone levels
/// excepted.
pub fn listen() -> UnboundedReceiver<Signal> {
    let (tx, rx) = unbounded_channel();
    runtime().spawn(async move {
        let work = async {
            let proxy = proxy().await?;
            let history = proxy.receive_history_changed().await?.map(|_| Signal::HistoryChanged);
            let updates = transcriber_client::updates(&proxy).await?.map(Signal::Update);
            let mut all = futures_util::stream::select(updates, history);
            while let Some(signal) = all.next().await {
                if !matches!(signal, Signal::Update(Update::Level(_))) && tx.send(signal).is_err() {
                    break;
                }
            }
            zbus::Result::Ok(())
        };
        if let Err(e) = work.await {
            eprintln!("could not listen to the daemon: {e}");
        }
        let _ = tx.send(Signal::Update(Update::Disconnected));
    });
    rx
}

/// Ask a running daemon to re-read `config.json`. One that isn't running will
/// read it when it starts, so it isn't woken for this.
pub fn reload_config(toast: &libadwaita::ToastOverlay) {
    let toast = toast.clone();
    gtk4::glib::spawn_future_local(async move {
        if !name_is_owned(transcriber_core::dbus::SERVICE_NAME).await {
            return;
        }
        // Without this message a daemon that refuses the file would keep the
        // old settings while the window looks as if it had saved them.
        if let Err(e) = call(SHORT, |d| async move { d.reload_config().await }).await {
            if e != CallError::Absent {
                ui::toast(&toast, &format!("Saved, but not applied yet: {e}"));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bus_errors_become_plain_words() {
        assert_eq!(from_method("org.freedesktop.DBus.Error.ServiceUnknown", None), CallError::Absent);
        assert_eq!(from_method("org.freedesktop.DBus.Error.UnknownMethod", Some("x")), CallError::Outdated);
        let e = from_method("org.freedesktop.DBus.Error.Failed", Some("Groq: 401"));
        assert_eq!(e.to_string(), "Groq: 401");
        let e = CallError::from(zbus::Error::FDO(Box::new(zbus::fdo::Error::UnknownProperty("no".into()))));
        assert_eq!(e, CallError::Outdated);
    }
}
