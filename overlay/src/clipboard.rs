//! The clipboard, through the data-control protocol.
//!
//! GTK's own clipboard needs keyboard focus to set anything, which the overlay
//! never has. Data-control doesn't, and it also tells us two things pasting
//! depends on: when another app has read the text, and when the clipboard has
//! stopped being ours.

use anyhow::{anyhow, Context, Result};
use rustix::event::{poll, PollFd, PollFlags};
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// Clipboard contents: every format on offer, by MIME type.
#[derive(Clone, PartialEq, Eq)]
pub struct Contents(Arc<Vec<(String, Vec<u8>)>>);

impl Contents {
    pub fn text(text: &str) -> Self {
        // The last three are what X11 apps ask for.
        let types = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING", "STRING", "TEXT"];
        Self(Arc::new(types.iter().map(|t| (t.to_string(), text.as_bytes().to_vec())).collect()))
    }

    fn get(&self, mime: &str) -> Option<&[u8]> {
        self.0.iter().find(|(m, _)| m == mime).map(|(_, d)| d.as_slice())
    }

    #[cfg(test)]
    pub fn as_text(&self) -> String {
        String::from_utf8_lossy(self.get("text/plain").unwrap_or_default()).into_owned()
    }
}

/// Something we put on the clipboard.
#[derive(Default)]
pub struct Held {
    replaced: AtomicBool,
    reads:    Mutex<Vec<Instant>>,
}

impl Held {
    pub fn is_ours(&self) -> bool {
        !self.replaced.load(Ordering::SeqCst)
    }

    /// When another app last finished reading it, if that was after `since`.
    pub fn last_read(&self, since: Instant) -> Option<Instant> {
        self.reads.lock().unwrap().iter().copied().filter(|t| *t >= since).max()
    }

    pub fn mark_read(&self) {
        self.reads.lock().unwrap().push(Instant::now());
    }

    pub fn mark_replaced(&self) {
        self.replaced.store(true, Ordering::SeqCst);
    }
}

pub trait Clipboard {
    /// What is there now, or `None` if it is empty or can't be copied in full
    /// and so couldn't be put back.
    fn snapshot(&self) -> Option<Contents>;
    /// Returns once the clipboard is ours.
    fn set(&self, contents: Contents) -> Result<Arc<Held>>;
}

/// How long reading the old contents may delay a paste.
const SNAPSHOT_TIME: Duration = Duration::from_millis(600);
const SNAPSHOT_SIZE: usize = 64 << 20;

/// Requests X11 apps answer about a selection rather than formats of it.
const NOT_FORMATS: &[&str] = &["TARGETS", "TIMESTAMP", "MULTIPLE", "SAVE_TARGETS", "DELETE"];

enum Command {
    Snapshot(mpsc::Sender<Option<Contents>>),
    Set(Contents, mpsc::Sender<Result<Arc<Held>>>),
}

/// A thread that owns our clipboard contents and serves them for as long as
/// the overlay runs.
pub struct DataControl {
    commands: mpsc::Sender<Command>,
    wake:     OwnedFd,
}

impl DataControl {
    pub fn spawn() -> Result<Self> {
        let (commands, inbox) = mpsc::channel();
        let (wait, wake) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)?;
        let (ready, is_ready) = mpsc::channel();
        std::thread::Builder::new().name("clipboard".into()).spawn(move || {
            // Two names for one protocol: the standard one, and the wlroots
            // original for compositors that don't have it yet.
            let result = match ext::Session::new() {
                Ok(s)  => { let _ = ready.send(Ok(())); s.run(&inbox, &wait) }
                Err(_) => match wlr::Session::new() {
                    Ok(s)  => { let _ = ready.send(Ok(())); s.run(&inbox, &wait) }
                    Err(e) => { let _ = ready.send(Err(e)); Ok(()) }
                },
            };
            if let Err(e) = result {
                tracing::error!("clipboard connection lost: {e:#}");
            }
        })?;
        is_ready.recv().context("the clipboard thread died")??;
        Ok(Self { commands, wake })
    }

    fn send<T>(&self, command: Command, reply: &mpsc::Receiver<T>) -> Result<T> {
        self.commands.send(command).map_err(|_| anyhow!("the clipboard connection is gone"))?;
        rustix::io::write(&self.wake, &[1])?;
        reply.recv_timeout(Duration::from_secs(3)).context("the compositor didn't answer")
    }
}

/// Connects on first use and again after a failure, so one lost connection
/// doesn't cost the clipboard until the next login.
#[derive(Default)]
pub struct Reconnecting(Mutex<Option<DataControl>>);

impl Reconnecting {
    fn with<T>(&self, f: impl Fn(&DataControl) -> Result<T>) -> Result<T> {
        let mut slot = self.0.lock().unwrap();
        if let Some(Ok(v)) = slot.as_ref().map(&f) {
            return Ok(v);
        }
        *slot = None;
        let v = f(slot.insert(DataControl::spawn()?));
        if v.is_err() {
            *slot = None;
        }
        v
    }
}

impl Clipboard for Reconnecting {
    fn snapshot(&self) -> Option<Contents> {
        self.with(|c| {
            let (tx, rx) = mpsc::channel();
            c.send(Command::Snapshot(tx), &rx)
        })
        .unwrap_or_default()
    }

    fn set(&self, contents: Contents) -> Result<Arc<Held>> {
        self.with(|c| {
            let (tx, rx) = mpsc::channel();
            c.send(Command::Set(contents.clone(), tx), &rx)?
        })
    }
}

/// Read a pipe to its end, or `None` if that takes too long or too much.
fn drain(fd: OwnedFd, deadline: Instant, limit: usize) -> Option<Vec<u8>> {
    let mut file = std::fs::File::from(fd);
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 << 10];
    loop {
        let left = deadline.checked_duration_since(Instant::now())?;
        let timeout = rustix::event::Timespec::try_from(left).ok()?;
        match poll(&mut [PollFd::new(&file, PollFlags::IN)], Some(&timeout)) {
            Ok(0)                       => return None,
            Ok(_)                       => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(_)                      => return None,
        }
        match file.read(&mut buf).ok()? {
            0 => return Some(out),
            n => out.extend_from_slice(&buf[..n]),
        }
        if out.len() > limit {
            return None;
        }
    }
}

macro_rules! data_control {
    ($name:ident, $($proto:ident)::+,
     $manager_mod:ident :: $Manager:ident, $device_mod:ident :: $Device:ident,
     $source_mod:ident :: $Source:ident, $offer_mod:ident :: $Offer:ident) => {
        mod $name {
            use super::*;
            use wayland_client::globals::{registry_queue_init, GlobalListContents};
            use wayland_client::protocol::{wl_registry, wl_seat};
            use wayland_client::{delegate_noop, event_created_child, Connection, Dispatch, EventQueue, Proxy, QueueHandle};
            use $($proto)::+::{
                $manager_mod::$Manager, $device_mod::{self, $Device}, $offer_mod::{self, $Offer},
                $source_mod::{self, $Source},
            };

            struct Ours {
                contents: Contents,
                held:     Arc<Held>,
            }

            #[derive(Default)]
            struct State {
                /// What is on the clipboard, when that isn't us.
                offer: Option<$Offer>,
                ours:  Option<($Source, Contents)>,
                gone:  bool,
            }

            pub struct Session {
                conn:    Connection,
                queue:   EventQueue<State>,
                manager: $Manager,
                device:  $Device,
                state:   State,
            }

            impl Session {
                pub fn new() -> Result<Self> {
                    let conn = Connection::connect_to_env().context("could not connect to the compositor")?;
                    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
                    let qh = queue.handle();
                    let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=1, ())?;
                    let manager: $Manager =
                        globals.bind(&qh, 1..=1, ()).context("this desktop doesn't let apps manage the clipboard")?;
                    let device = manager.get_data_device(&seat, &qh, ());
                    let mut state = State::default();
                    queue.roundtrip(&mut state)?;
                    Ok(Self { conn, queue, manager, device, state })
                }

                pub fn run(mut self, inbox: &mpsc::Receiver<Command>, wait: &OwnedFd) -> Result<()> {
                    loop {
                        self.queue.dispatch_pending(&mut self.state)?;
                        if self.state.gone {
                            anyhow::bail!("the seat went away");
                        }
                        self.queue.flush()?;
                        let Some(guard) = self.queue.prepare_read() else { continue };
                        let fd = guard.connection_fd();
                        let mut fds = [PollFd::new(&fd, PollFlags::IN), PollFd::new(wait, PollFlags::IN)];
                        match poll(&mut fds, None) {
                            Ok(_) | Err(rustix::io::Errno::INTR) => {}
                            Err(e)                               => return Err(e.into()),
                        }
                        let (events, woken) = (!fds[0].revents().is_empty(), !fds[1].revents().is_empty());
                        if events {
                            guard.read()?;
                        } else {
                            drop(guard);
                        }
                        // End of file: the other half is gone, so nobody
                        // will send commands any more.
                        if woken && rustix::io::read(wait, &mut [0u8; 1])? == 0 {
                            return Ok(());
                        }
                        while let Ok(command) = inbox.try_recv() {
                            self.queue.roundtrip(&mut self.state)?;
                            match command {
                                Command::Snapshot(reply)      => { let _ = reply.send(self.snapshot()); }
                                Command::Set(contents, reply) => { let _ = reply.send(self.set(contents)); }
                            }
                        }
                    }
                }

                fn snapshot(&self) -> Option<Contents> {
                    // Asking ourselves over a pipe would wait forever.
                    if let Some((_, contents)) = &self.state.ours {
                        return Some(contents.clone());
                    }
                    let offer = self.state.offer.as_ref()?;
                    let types = offer.data::<Mutex<Vec<String>>>()?.lock().unwrap().clone();
                    let deadline = Instant::now() + SNAPSHOT_TIME;
                    let mut left = SNAPSHOT_SIZE;
                    let mut out = Vec::new();
                    for mime in types.into_iter().filter(|t| !NOT_FORMATS.contains(&t.as_str())) {
                        let (read, write) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).ok()?;
                        offer.receive(mime.clone(), write.as_fd());
                        self.conn.flush().ok()?;
                        drop(write);
                        let data = drain(read, deadline, left)?;
                        left -= data.len();
                        out.push((mime, data));
                    }
                    (!out.is_empty()).then(|| Contents(Arc::new(out)))
                }

                fn set(&mut self, contents: Contents) -> Result<Arc<Held>> {
                    let held = Arc::new(Held::default());
                    let ours = Ours { contents: contents.clone(), held: held.clone() };
                    let source = self.manager.create_data_source(&self.queue.handle(), ours);
                    for (mime, _) in contents.0.iter() {
                        source.offer(mime.clone());
                    }
                    self.device.set_selection(Some(&source));
                    self.state.ours = Some((source, contents));
                    self.queue.roundtrip(&mut self.state)?;
                    anyhow::ensure!(held.is_ours(), "another app took the clipboard");
                    Ok(held)
                }
            }

            impl Dispatch<$Source, Ours> for State {
                fn event(
                    state: &mut Self, source: &$Source, event: $source_mod::Event, ours: &Ours, _: &Connection,
                    _: &QueueHandle<Self>,
                ) {
                    match event {
                        $source_mod::Event::Send { mime_type, fd } => {
                            let (contents, held) = (ours.contents.clone(), ours.held.clone());
                            // On its own thread: the reader may be slow.
                            std::thread::spawn(move || {
                                let data = contents.get(&mime_type).unwrap_or_default();
                                if std::fs::File::from(fd).write_all(data).is_ok() {
                                    held.mark_read();
                                }
                            });
                        }
                        $source_mod::Event::Cancelled => {
                            ours.held.mark_replaced();
                            if state.ours.as_ref().is_some_and(|(s, _)| s == source) {
                                state.ours = None;
                            }
                            source.destroy();
                        }
                        _ => {}
                    }
                }
            }

            impl Dispatch<$Device, ()> for State {
                fn event(
                    state: &mut Self, _: &$Device, event: $device_mod::Event, _: &(), _: &Connection,
                    _: &QueueHandle<Self>,
                ) {
                    match event {
                        $device_mod::Event::Selection { id } => {
                            if let Some(old) = std::mem::replace(&mut state.offer, id) {
                                old.destroy();
                            }
                        }
                        $device_mod::Event::PrimarySelection { id: Some(id) } => id.destroy(),
                        $device_mod::Event::Finished => state.gone = true,
                        _ => {}
                    }
                }

                event_created_child!(State, $Device, [
                    $device_mod::EVT_DATA_OFFER_OPCODE => ($Offer, Mutex::new(Vec::new())),
                ]);
            }

            impl Dispatch<$Offer, Mutex<Vec<String>>> for State {
                fn event(
                    _: &mut Self, _: &$Offer, event: $offer_mod::Event, types: &Mutex<Vec<String>>, _: &Connection,
                    _: &QueueHandle<Self>,
                ) {
                    if let $offer_mod::Event::Offer { mime_type } = event {
                        types.lock().unwrap().push(mime_type);
                    }
                }
            }

            impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
                fn event(
                    _: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents,
                    _: &Connection, _: &QueueHandle<Self>,
                ) {
                }
            }
            delegate_noop!(State: ignore wl_seat::WlSeat);
            delegate_noop!(State: $Manager);
        }
    };
}

data_control!(
    ext, wayland_protocols::ext::data_control::v1::client,
    ext_data_control_manager_v1::ExtDataControlManagerV1, ext_data_control_device_v1::ExtDataControlDeviceV1,
    ext_data_control_source_v1::ExtDataControlSourceV1, ext_data_control_offer_v1::ExtDataControlOfferV1
);
data_control!(
    wlr, wayland_protocols_wlr::data_control::v1::client,
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1, zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
    zwlr_data_control_source_v1::ZwlrDataControlSourceV1, zwlr_data_control_offer_v1::ZwlrDataControlOfferV1
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_count_only_from_the_moment_asked_about() {
        let h = Held::default();
        h.mark_read();
        std::thread::sleep(Duration::from_millis(2));
        let now = Instant::now();
        assert_eq!(h.last_read(now), None);
        h.mark_read();
        assert!(h.last_read(now).is_some());
        assert!(h.is_ours());
        h.mark_replaced();
        assert!(!h.is_ours());
    }

    #[test]
    fn draining_gives_up_on_a_silent_or_endless_app() {
        // Not inherited: another test's child would keep the pipe open.
        let pipe = || rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).unwrap();
        let soon = || Instant::now() + Duration::from_millis(50);
        let (r, w) = pipe();
        rustix::io::write(&w, b"abc").unwrap();
        assert_eq!(drain(r.try_clone().unwrap(), soon(), 10), None, "writer never finished");
        rustix::io::write(&w, b"abc").unwrap();
        drop(w);
        assert_eq!(drain(r, soon(), 10), Some(b"abc".to_vec()));
        let (r, w) = pipe();
        rustix::io::write(&w, b"too long").unwrap();
        assert_eq!(drain(r, soon(), 3), None);
    }
}
