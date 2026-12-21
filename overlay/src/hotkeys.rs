//! Global hotkeys through the desktop portal.
//!
//! Presses are queued and handled one at a time. The first press after the
//! daemon has gone idle has to start it, which takes a moment, and a release
//! handled before that press would leave the microphone running.

use anyhow::{Context, Result};
use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
use futures_util::StreamExt;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};

use transcriber_client::DaemonProxy;
use transcriber_core::session::{SessionId, State};

const TOGGLE:      &str = "toggle-recording";
const TALK:        &str = "push-to-talk";
const CANCEL:      &str = "cancel-recording";
const PASTE_LAST:  &str = "paste-last";
const RECOVER:     &str = "recover-last";

/// A push-to-talk press shorter than this is a slip of the finger.
const TAP: Duration = Duration::from_millis(300);

/// Between the re-paste key coming up and pasting, for the modifiers held
/// with it to come up too. Hyprland adds held modifiers to every keyboard, so
/// Ctrl+V would otherwise arrive as Super+Ctrl+V.
const MODIFIERS_UP: Duration = Duration::from_millis(150);

/// What the daemon is doing, as last heard.
pub type Now = (Option<SessionId>, State);

/// Things hotkeys ask of the rest of the overlay.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    PasteAgain(String),
    Say(String),
    /// The keys that recover the last recording, in the desktop's words.
    RecoverKeys(String),
}

#[derive(Debug, Clone)]
pub struct Key {
    pub id:   String,
    pub down: bool,
    pub at:   Instant,
}

struct Talk {
    since:   Instant,
    session: Option<SessionId>,
}

/// Turns key events into calls to the daemon.
pub struct Hotkeys {
    proxy:    DaemonProxy<'static>,
    now:      watch::Receiver<Now>,
    requests: mpsc::UnboundedSender<Request>,
    talk:     Option<Talk>,
}

/// What went wrong with a call, in words for the user.
pub fn explain(e: &zbus::Error) -> String {
    match e {
        zbus::Error::MethodError(name, detail, _) => match name.as_str() {
            "org.freedesktop.DBus.Error.ServiceUnknown"
            | "org.freedesktop.DBus.Error.NameHasNoOwner"
            | "org.freedesktop.DBus.Error.NoReply"
            | "org.freedesktop.DBus.Error.TimedOut" => "The transcriber isn't running and could not be started.".into(),
            n if n.starts_with("org.freedesktop.DBus.Error.Spawn") || n.starts_with("org.freedesktop.systemd1") => {
                "The transcriber could not be started. Check its log.".into()
            }
            n => detail.clone().unwrap_or_else(|| n.to_string()),
        },
        other => other.to_string(),
    }
}

impl Hotkeys {
    pub fn new(
        proxy: DaemonProxy<'static>, now: watch::Receiver<Now>, requests: mpsc::UnboundedSender<Request>,
    ) -> Self {
        Self { proxy, now, requests, talk: None }
    }

    pub async fn run(mut self, mut keys: mpsc::UnboundedReceiver<Key>) {
        while let Some(key) = keys.recv().await {
            if let Err(e) = self.handle(&key).await {
                tracing::warn!("hotkey {}: {e}", key.id);
                self.say(explain(&e));
            }
        }
    }

    fn say(&self, text: String) {
        let _ = self.requests.send(Request::Say(text));
    }

    fn state(&self) -> State {
        self.now.borrow().1
    }

    pub async fn handle(&mut self, key: &Key) -> zbus::Result<()> {
        match (key.id.as_str(), key.down) {
            (TOGGLE, true)      => self.proxy.toggle().await,
            // An idle daemon needn't be started just to be told to stop.
            (CANCEL, true) if self.state().is_busy() => self.proxy.cancel().await,
            (RECOVER, true)     => self.proxy.recover_last().await,
            (TALK, true)        => self.talk_down(key.at).await,
            (TALK, false)       => self.talk_up(key.at).await,
            (PASTE_LAST, false) => self.paste_last().await,
            _                   => Ok(()),
        }
    }

    async fn talk_down(&mut self, at: Instant) -> zbus::Result<()> {
        // A held key may repeat.
        if self.talk.is_some() || self.state().is_busy() {
            return Ok(());
        }
        self.proxy.start_recording().await?;
        // The call doesn't say which session it began; the event does.
        let recording = self.now.wait_for(|(_, state)| *state == State::Recording);
        let session = match tokio::time::timeout(Duration::from_secs(1), recording).await {
            Ok(Ok(now)) => now.0,
            _           => None,
        };
        self.talk = Some(Talk { since: at, session });
        Ok(())
    }

    async fn talk_up(&mut self, at: Instant) -> zbus::Result<()> {
        let Some(talk) = self.talk.take() else { return Ok(()) };
        let (session, state) = *self.now.borrow();
        let ours = talk.session.is_none() || (session == talk.session && state == State::Recording);
        if !ours {
            Ok(())
        } else if at.saturating_duration_since(talk.since) < TAP {
            self.proxy.cancel().await
        } else {
            self.proxy.stop_recording().await
        }
    }

    async fn paste_last(&mut self) -> zbus::Result<()> {
        let text = self.proxy.last_text().await?;
        if text.is_empty() {
            self.say("Nothing to paste yet".into());
            return Ok(());
        }
        tokio::time::sleep(MODIFIERS_UP).await;
        let _ = self.requests.send(Request::PasteAgain(text));
        Ok(())
    }
}

/// Register the hotkeys and feed their presses to `keys` for as long as the
/// portal lives. The desktop may ask the user to approve them the first time.
pub async fn listen(keys: mpsc::UnboundedSender<Key>, requests: &mpsc::UnboundedSender<Request>) -> Result<()> {
    let portal = GlobalShortcuts::new().await.context("no portal")?;
    let session = portal.create_session().await?;
    // Subscribed first, so a press during registration isn't missed.
    let down = portal.receive_activated().await?.map(|a| (a.shortcut_id().to_string(), true));
    let up = portal.receive_deactivated().await?.map(|d| (d.shortcut_id().to_string(), false));

    // Triggers are only proposals, in the XDG "shortcuts" spec's syntax. Only
    // the main one gets one: the rest are a matter of taste, and a global
    // Escape would take the key from every other app.
    let shortcuts = [
        NewShortcut::new(TOGGLE, "Start or stop recording").preferred_trigger("LOGO+apostrophe"),
        NewShortcut::new(TALK, "Record while held"),
        NewShortcut::new(CANCEL, "Cancel recording"),
        NewShortcut::new(PASTE_LAST, "Paste the last text again"),
        NewShortcut::new(RECOVER, "Recover the last recording"),
    ];
    let bound = portal.bind_shortcuts(&session, &shortcuts, None).await?.response()?;
    tracing::info!("global hotkeys registered");
    if let Some(s) = bound.shortcuts().iter().find(|s| s.id() == RECOVER) {
        if !s.trigger_description().trim().is_empty() {
            let _ = requests.send(Request::RecoverKeys(s.trigger_description().trim().to_string()));
        }
    }

    let mut events = futures_util::stream::select(down.boxed(), up.boxed());
    while let Some((id, down)) = events.next().await {
        if keys.send(Key { id, down, at: Instant::now() }).is_err() {
            break;
        }
    }
    anyhow::bail!("the portal went away")
}

/// `listen`, for ever. Explains once how to do without a portal.
pub async fn keep_listening(keys: mpsc::UnboundedSender<Key>, requests: mpsc::UnboundedSender<Request>) {
    let mut explained = false;
    loop {
        let started = Instant::now();
        if let Err(e) = listen(keys.clone(), &requests).await {
            if !std::mem::replace(&mut explained, true) {
                tracing::warn!(
                    "no global hotkeys from this desktop ({e:#}). Bind keys in its own settings instead, to \
                     `transcriber toggle`, `transcriber cancel` and so on; `transcriber --help` lists them."
                );
            }
        }
        if started.elapsed() > Duration::from_secs(60) {
            explained = false;
        }
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{Bus, Fake};
    use transcriber_client::{proxy, updates, Update};

    struct Rig {
        hotkeys:  Hotkeys,
        requests: mpsc::UnboundedReceiver<Request>,
        now:      watch::Receiver<Now>,
        start:    Instant,
    }

    /// Hotkeys wired to a daemon through the real update stream.
    async fn rig(bus: &Bus) -> Rig {
        let proxy = proxy(&bus.connect().await).await.unwrap();
        let mut updates = updates(&proxy).await.unwrap();
        let (tx, now) = watch::channel((None, State::Idle));
        tokio::spawn(async move {
            while let Some(u) = updates.next().await {
                if let Update::Session(id, transcriber_core::event::Event::State { state }) = u {
                    tx.send_replace((Some(id), state));
                }
            }
        });
        let (request_tx, requests) = mpsc::unbounded_channel();
        Rig { hotkeys: Hotkeys::new(proxy, now.clone(), request_tx), requests, now, start: Instant::now() }
    }

    impl Rig {
        async fn key(&mut self, id: &str, down: bool, at_ms: u64) {
            let key = Key { id: id.into(), down, at: self.start + Duration::from_millis(at_ms) };
            self.hotkeys.handle(&key).await.unwrap();
        }
        async fn until(&mut self, state: State) {
            let reached = self.now.wait_for(|n| n.1 == state);
            tokio::time::timeout(Duration::from_secs(5), reached).await.expect("state reached").unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn push_to_talk() {
        let Some(bus) = Bus::start() else { return };
        let fake = Fake::with_defaults(&bus).await;
        let mut r = rig(&bus).await;
        r.key(TALK, true, 0).await;
        r.key(TALK, true, 100).await;
        r.key(TALK, false, 900).await;
        assert_eq!(fake.calls(), ["StartRecording", "StopRecording"]);
        r.until(State::Done).await;
        r.key(TALK, true, 1000).await;
        r.key(TALK, false, 1100).await;
        assert_eq!(fake.calls()[2..], ["StartRecording", "Cancel"], "a tap is an accident");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn push_to_talk_leaves_other_recordings_alone() {
        let Some(bus) = Bus::start() else { return };
        let fake = Fake::with_defaults(&bus).await;
        let mut r = rig(&bus).await;
        r.key(TOGGLE, true, 0).await;
        r.until(State::Recording).await;
        r.key(TALK, true, 100).await;
        r.key(TALK, false, 900).await;
        assert_eq!(fake.calls(), ["Toggle"]);

        // Its own recording ended and another began while the key was down.
        r.key(TOGGLE, true, 1000).await;
        r.until(State::Done).await;
        r.key(TALK, true, 1100).await;
        r.key(TOGGLE, true, 2000).await;
        r.until(State::Done).await;
        r.key(TOGGLE, true, 2100).await;
        r.until(State::Recording).await;
        r.key(TALK, false, 3000).await;
        assert_eq!(fake.state(), State::Recording);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_press_that_starts_the_daemon_counts() {
        let Some(bus) = Bus::start() else { return };
        let started = bus.activatable();
        let mut r = rig(&bus).await;
        let daemon = async {
            while !started.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // Slower to start than the key is held.
            tokio::time::sleep(Duration::from_millis(500)).await;
            Fake::with_defaults(&bus).await
        };
        let ((), fake) = tokio::join!(r.key(TALK, true, 0), daemon);
        assert_eq!(fake.state(), State::Recording);
        r.key(TALK, false, 400).await;
        assert_eq!(fake.calls(), ["StartRecording", "StopRecording"]);
        r.until(State::Done).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_rest() {
        let Some(bus) = Bus::start() else { return };
        let fake = Fake::with_defaults(&bus).await;
        let mut r = rig(&bus).await;
        r.key(CANCEL, true, 0).await;
        assert!(fake.calls().is_empty(), "nothing to cancel");
        r.key(PASTE_LAST, true, 0).await;
        assert!(r.requests.try_recv().is_err(), "waits for the key to come up");
        r.key(PASTE_LAST, false, 0).await;
        assert_eq!(r.requests.try_recv().unwrap(), Request::PasteAgain("Hello there.".into()));
        let e = r.hotkeys.proxy.recover_last().await.unwrap_err();
        assert_eq!(explain(&e), "There is no recording to recover");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_missing_daemon_is_explained() {
        let Some(bus) = Bus::start() else { return };
        let r = rig(&bus).await;
        let e = r.hotkeys.proxy.toggle().await.unwrap_err();
        assert!(explain(&e).contains("isn't running"), "{e}");
    }
}
