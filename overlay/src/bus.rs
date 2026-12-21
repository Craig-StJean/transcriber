//! The overlay's connection to the daemon: updates in, calls out.

use anyhow::Result;
use futures_util::StreamExt;
use std::sync::{mpsc as blocking, Arc};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

use transcriber_client::{proxy, updates, DaemonProxy};
use transcriber_core::config::{self, Config, DeliveryMode};
use transcriber_core::event::DeliveryPlan;
use transcriber_core::session::{SessionId, State};

use crate::compositor::{self, Compositor, Start};
use crate::delivery::Report;
use crate::hotkeys::{self, Hotkeys, Request};
use crate::model::{message, Action, Job, Model, View};

/// Things other threads tell this one.
pub enum Inbox {
    /// Escape was pressed in the overlay.
    Cancel,
    Delivered(Option<SessionId>, Report),
}

pub struct Bus {
    pub views: async_channel::Sender<View>,
    pub jobs:  blocking::Sender<Job>,
    pub desk:  Option<Arc<dyn Compositor>>,
}

/// Read, never written: only the settings app does that.
pub fn read_config() -> Config {
    std::fs::read_to_string(config::config_path())
        .ok()
        .and_then(|t| config::parse(&t).ok())
        .map(|(cfg, _)| cfg)
        .unwrap_or_default()
}

/// A repeated paste goes to whatever has focus now; there is no session whose
/// window it could go back to.
fn paste_again_plan(cfg: &Config) -> DeliveryPlan {
    DeliveryPlan { mode: DeliveryMode::Paste, to_start_window: false, ..cfg.delivery_plan() }
}

/// Make a call without holding up the updates.
fn call<F>(what: &'static str, f: F)
where
    F: std::future::Future<Output = zbus::Result<()>> + Send + 'static,
{
    tokio::spawn(async move {
        if let Err(e) = f.await {
            tracing::warn!("{what} failed: {e}");
        }
    });
}

impl Bus {
    pub async fn run(self, mut inbox: mpsc::UnboundedReceiver<Inbox>) {
        let mut model = Model::default();
        model.set_recover_hint("run: transcriber recover");
        loop {
            if let Err(e) = self.connection(&mut model, &mut inbox).await {
                tracing::error!("session bus: {e:#}");
            }
            let actions = model.update(transcriber_client::Update::Disconnected, || Start::Unknown);
            self.act(None, actions);
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }

    /// Follow the daemon until the bus connection is gone.
    async fn connection(&self, model: &mut Model, inbox: &mut mpsc::UnboundedReceiver<Inbox>) -> Result<()> {
        let conn = zbus::Connection::session().await?;
        let proxy = proxy(&conn).await?;
        let mut updates = updates(&proxy).await?;
        tracing::info!("following the daemon");

        let (now, now_rx) = watch::channel((None, State::Idle));
        let (key_tx, key_rx) = mpsc::unbounded_channel();
        let (request_tx, mut requests) = mpsc::unbounded_channel();
        // Dropped, and so stopped, with this connection.
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(Hotkeys::new(proxy.clone(), now_rx, request_tx.clone()).run(key_rx));
        tasks.spawn(hotkeys::keep_listening(key_tx, request_tx));

        loop {
            let actions = tokio::select! {
                update = updates.next() => {
                    let Some(update) = update else { anyhow::bail!("connection closed") };
                    let actions = model.update(update, || compositor::capture(self.desk.as_deref()));
                    now.send_replace((model.session(), model.state()));
                    actions
                }
                Some(item) = inbox.recv() => match item {
                    Inbox::Cancel => {
                        let p = proxy.clone();
                        call("cancel", async move { p.cancel().await });
                        vec![]
                    }
                    Inbox::Delivered(session, report) => {
                        if let Some(s) = session {
                            let (p, r) = (proxy.clone(), report.clone());
                            call("reporting the delivery", async move {
                                p.report_delivery(s, r.outcome.as_str(), &r.detail).await
                            });
                        }
                        model.delivered(session, &report)
                    }
                },
                Some(request) = requests.recv() => match request {
                    Request::Say(text)         => vec![Action::Show(message(text))],
                    Request::RecoverKeys(keys) => {
                        model.set_recover_hint(format!("press {keys}"));
                        vec![]
                    }
                    Request::PasteAgain(text)  => {
                        let plan = paste_again_plan(&read_config());
                        vec![Action::Deliver(Job::Final { session: None, text, plan, start: Start::Unknown })]
                    }
                },
            };
            self.act(Some(&proxy), actions);
        }
    }

    fn act(&self, proxy: Option<&DaemonProxy<'static>>, actions: Vec<Action>) {
        for action in actions {
            match action {
                Action::Show(view)       => { let _ = self.views.try_send(view); }
                Action::Deliver(job)     => { let _ = self.jobs.send(job); }
                Action::SetApp(id, app)  => {
                    if let Some(p) = proxy.cloned() {
                        call("naming the app", async move { p.set_session_app(id, &app).await });
                    }
                }
            }
        }
    }
}
