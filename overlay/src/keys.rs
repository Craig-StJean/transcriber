//! Pressing keys through the virtual-keyboard protocol, or KDE's own.
//!
//! A pressed modifier must always be released. Compositors don't do it when
//! the keyboard goes away, and Hyprland then keeps it held for the whole
//! session: every click and key arrives modified. `Board` and `KdeKeys` therefore
//! release everything when dropped, whatever went wrong.

use anyhow::{Context, Result};
use std::io::Write;
use std::os::fd::AsFd;
use std::time::{Duration, Instant};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_keyboard::KeyState, wl_registry, wl_seat};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1, zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};

use wayland_protocols_plasma::fake_input::client::org_kde_kwin_fake_input::OrgKdeKwinFakeInput;

use crate::keymap::{self, CONTROL, KEY_CTRL, KEY_SHIFT, KEY_V, SHIFT};

pub trait Keys {
    /// Press Ctrl+V, or Ctrl+Shift+V.
    fn paste(&self, shift: bool) -> Result<()>;
    /// Type `text`, asking `keep_going` every few characters. Returns whether
    /// all of it was typed.
    fn type_text(&self, text: &str, keep_going: &mut dyn FnMut() -> bool) -> Result<bool>;
}

pub struct VirtualKeyboard;

/// Between key events: some apps drop keys that arrive faster, and a window
/// that falls too far behind gets disconnected by the compositor.
const PACE: Duration = Duration::from_millis(2);

/// On a tablet ours may be the only keyboard, and then apps start listening to
/// keyboards only now. Keys sent before they do are lost.
const FIRST_KEYBOARD: Duration = Duration::from_millis(250);

/// Characters typed between checks that this should go on.
const CHECK_EVERY: usize = 12;

impl Keys for VirtualKeyboard {
    fn paste(&self, shift: bool) -> Result<()> {
        if let Some(mut kde) = KdeKeys::new()? {
            return kde.paste(shift);
        }
        let mut board = Board::new()?;
        board.keymap(&keymap::us())?;
        board.modifiers(if shift { CONTROL | SHIFT } else { CONTROL });
        board.sync()?;
        board.stroke(KEY_V)?;
        board.release()
    }

    fn type_text(&self, text: &str, keep_going: &mut dyn FnMut() -> bool) -> Result<bool> {
        let mut board = Board::new()?;
        let mut typed = 0usize;
        for piece in keymap::pieces(text) {
            board.modifiers(0);
            board.keymap(&piece.keymap)?;
            for s in piece.strokes {
                if typed.is_multiple_of(CHECK_EVERY) && !keep_going() {
                    board.release()?;
                    return Ok(false);
                }
                board.modifiers(if s.shift { SHIFT } else { 0 });
                board.stroke(s.key)?;
                typed += 1;
            }
        }
        board.release()?;
        Ok(true)
    }
}

#[derive(Default)]
struct Globals {
    /// The seat had a keyboard before ours.
    keyboard: bool,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Globals {
    fn event(
        _: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<wl_seat::WlSeat, ()> for Globals {
    fn event(
        state: &mut Self, _: &wl_seat::WlSeat, event: wl_seat::Event, _: &(), _: &Connection, _: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities } = event {
            state.keyboard = capabilities.into_result().is_ok_and(|c| c.contains(wl_seat::Capability::Keyboard));
        }
    }
}
delegate_noop!(Globals: ZwpVirtualKeyboardManagerV1);
delegate_noop!(Globals: ZwpVirtualKeyboardV1);
delegate_noop!(Globals: ignore OrgKdeKwinFakeInput);

struct Board {
    queue:   EventQueue<Globals>,
    board:   ZwpVirtualKeyboardV1,
    started: Instant,
    down:    Option<u32>,
    mods:    u32,
}

impl Board {
    fn new() -> Result<Self> {
        let conn = Connection::connect_to_env().context("could not connect to the compositor")?;
        let (globals, mut queue) = registry_queue_init::<Globals>(&conn)?;
        let qh = queue.handle();
        let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=1, ()).context("no keyboard to press keys on")?;
        let manager: ZwpVirtualKeyboardManagerV1 =
            globals.bind(&qh, 1..=1, ()).context("this desktop doesn't let apps press keys")?;
        let mut state = Globals::default();
        queue.roundtrip(&mut state)?;
        let board = manager.create_virtual_keyboard(&seat, &qh, ());
        let mut board = Self { queue, board, started: Instant::now(), down: None, mods: 0 };
        if !state.keyboard {
            board.keymap(&keymap::us())?;
            board.sync()?;
            std::thread::sleep(FIRST_KEYBOARD);
        }
        Ok(board)
    }

    fn time(&self) -> u32 {
        self.started.elapsed().as_millis() as u32
    }

    fn keymap(&self, text: &str) -> Result<()> {
        let mut file = std::fs::File::from(rustix::fs::memfd_create("keymap", rustix::fs::MemfdFlags::CLOEXEC)?);
        file.write_all(text.as_bytes())?;
        file.write_all(&[0])?;
        // 1 is XKB text format, the only one there is.
        self.board.keymap(1, file.as_fd(), text.len() as u32 + 1);
        // The request must be out before the file is closed.
        self.queue.flush()?;
        Ok(())
    }

    fn modifiers(&mut self, mods: u32) {
        if self.mods != mods {
            self.mods = mods;
            self.board.modifiers(mods, 0, 0, 0);
        }
    }

    fn stroke(&mut self, key: u32) -> Result<()> {
        self.down = Some(key);
        self.board.key(self.time(), key, KeyState::Pressed.into());
        self.sync()?;
        std::thread::sleep(PACE);
        self.up();
        self.sync()
    }

    fn up(&mut self) {
        if let Some(key) = self.down.take() {
            self.board.key(self.time(), key, KeyState::Released.into());
        }
    }

    fn sync(&mut self) -> Result<()> {
        self.queue.roundtrip(&mut Globals::default())?;
        Ok(())
    }

    fn release(&mut self) -> Result<()> {
        self.up();
        self.mods = 0;
        // Sent even if we believe nothing is held; it costs nothing.
        self.board.modifiers(0, 0, 0, 0);
        self.sync()
    }
}

impl Drop for Board {
    fn drop(&mut self) {
        if let Err(e) = self.release() {
            tracing::warn!("could not release the virtual keyboard: {e:#}");
        }
        self.board.destroy();
        let _ = self.queue.flush();
    }
}

/// KDE's own way of pressing keys: it has no virtual keyboards. It presses
/// keys of the user's layout, so it can paste but not type any text.
struct KdeKeys {
    queue: EventQueue<Globals>,
    input: OrgKdeKwinFakeInput,
    down:  Vec<u32>,
}

impl KdeKeys {
    /// `None` on other desktops.
    fn new() -> Result<Option<Self>> {
        let conn = Connection::connect_to_env().context("could not connect to the compositor")?;
        let (globals, queue) = registry_queue_init::<Globals>(&conn)?;
        // Version 4 is the first with keys.
        let Ok(input) = globals.bind::<OrgKdeKwinFakeInput, _, _>(&queue.handle(), 4..=5, ()) else {
            return Ok(None);
        };
        input.authenticate("Transcriber".into(), "Paste the transcribed text".into());
        Ok(Some(Self { queue, input, down: Vec::new() }))
    }

    fn paste(&mut self, shift: bool) -> Result<()> {
        let keys = [Some(KEY_CTRL), shift.then_some(KEY_SHIFT), Some(KEY_V)];
        for key in keys.into_iter().flatten() {
            self.down.push(key);
            self.input.keyboard_key(key, 1);
        }
        self.sync()?;
        std::thread::sleep(PACE);
        self.release()
    }

    fn release(&mut self) -> Result<()> {
        while let Some(key) = self.down.pop() {
            self.input.keyboard_key(key, 0);
        }
        self.sync()
    }

    fn sync(&mut self) -> Result<()> {
        self.queue.roundtrip(&mut Globals::default())?;
        Ok(())
    }
}

impl Drop for KdeKeys {
    fn drop(&mut self) {
        if let Err(e) = self.release() {
            tracing::warn!("could not release the keys: {e:#}");
        }
    }
}
