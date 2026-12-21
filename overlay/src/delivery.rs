//! Getting text into the right window, or onto the clipboard with a reason.
//!
//! The rule everything here follows: never paste or type into a window we
//! aren't sure of, and never claim more than what happened.

use anyhow::Result;
use std::sync::Arc;
use std::time::{Duration, Instant};

use transcriber_core::config::DeliveryMode;
use transcriber_core::delivery::{needs_shift_paste, remaining, typeable, Remaining};
use transcriber_core::event::{DeliveryPlan, Outcome};
use transcriber_core::session::SessionId;

use crate::clipboard::{Clipboard, Contents, Held};
use crate::compositor::{Compositor, Start, Window};
use crate::keys::Keys;

/// What came of a delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub outcome: Outcome,
    /// Why it wasn't delivered as asked; empty when it was.
    pub detail:  String,
}

impl Report {
    fn done(outcome: Outcome) -> Self {
        Self { outcome, detail: String::new() }
    }

    /// What to show the user.
    pub fn message(&self) -> String {
        let what = match self.outcome {
            Outcome::Pasted => "Pasted",
            Outcome::Typed  => "Typed",
            Outcome::Copied => "Copied",
            Outcome::Failed => "Not delivered",
        };
        if self.detail.is_empty() { what.into() } else { format!("{what}: {}", self.detail) }
    }
}

const CLOSED:       &str = "the window you started in is closed";
const NO_START:     &str = "no window was focused when you started";
const NO_WINDOW:    &str = "no window is focused";
const NO_FOCUS:     &str = "could not switch back to the window you started in";
const NO_ANSWER:    &str = "could not tell which window is focused";
const NOT_READ:     &str = "the window didn't take the paste";
const NO_KEYS:      &str = "this desktop doesn't let apps press keys, so paste it yourself";
const SWITCHED:     &str = "you switched windows while it was being typed";
const REVISED:      &str = "the final text differs from what was typed";
const NO_CLIPBOARD: &str = "could not reach the clipboard. The text is in History";

/// Timings, shortened in tests.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// For a window to get focus after asking.
    pub focus:   Duration,
    /// For an app to start reading the clipboard after the paste keys.
    pub read:    Duration,
    /// Leave the text in place at least this long after the keys. A clipboard
    /// manager's read looks just like the app's, and may come first.
    pub settle:  Duration,
    /// No reads for this long means the app has all the formats it wants.
    pub quiet:   Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            focus:  Duration::from_millis(1000),
            read:   Duration::from_millis(2000),
            settle: Duration::from_millis(500),
            quiet:  Duration::from_millis(300),
        }
    }
}

/// Text typed while a session was still going.
struct Live {
    session: SessionId,
    /// The part of the transcript that has been typed.
    typed:   String,
    window:  Option<Window>,
    /// Why typing stopped somewhere we can't tell, so nothing can be added.
    broken:  Option<&'static str>,
}

pub struct Deliverer<C, K> {
    desk:   Option<Arc<dyn Compositor>>,
    clip:   C,
    keys:   K,
    timing: Timing,
    live:   Option<Live>,
}

/// A window to deliver to; `None` where the desktop can't tell us and focus
/// has to be trusted.
type Target = Option<Window>;

impl<C: Clipboard, K: Keys> Deliverer<C, K> {
    pub fn new(desk: Option<Arc<dyn Compositor>>, clip: C, keys: K, timing: Timing) -> Self {
        Self { desk, clip, keys, timing, live: None }
    }

    /// Type what is new in a cumulative transcript. Skipped while another
    /// window has focus; a later chunk or the final text catches up.
    pub fn chunk(&mut self, session: SessionId, text: &str, start: &Start) {
        if self.live.as_ref().is_none_or(|l| l.session != session) {
            let window = match start {
                Start::Window(w) => Some(w.clone()),
                _                => None,
            };
            self.live = Some(Live { session, typed: String::new(), window, broken: None });
        }
        let live = self.live.as_ref().expect("set above");
        let window = live.window.clone();
        if live.broken.is_some() || (self.desk.is_some() && window.is_none()) || !self.has_focus(&window) {
            return;
        }
        let Remaining::Type(rest) = remaining(&live.typed, text) else { return };
        let done = self.type_into(&window, &typeable(rest, false));
        let live = self.live.as_mut().expect("set above");
        match done {
            Ok(true)  => live.typed = text.to_string(),
            Ok(false) => live.broken = Some(SWITCHED),
            Err(e)    => {
                tracing::warn!("live typing failed: {e:#}");
                live.broken = Some(NO_KEYS);
            }
        }
    }

    /// Deliver a final text. `report` is called as soon as the outcome is
    /// known; tidying up the clipboard may take a little longer.
    pub fn deliver(
        &mut self, session: Option<SessionId>, text: &str, plan: &DeliveryPlan, start: &Start,
        report: impl FnOnce(Report),
    ) {
        let live = self.live.take().filter(|l| Some(l.session) == session);
        match plan.mode {
            DeliveryMode::Clipboard => report(self.copy(text, "")),
            DeliveryMode::Type      => report(self.type_final(text, plan, start, live)),
            DeliveryMode::Paste     => self.paste(text, plan, start, report),
        }
    }

    fn copy(&self, text: &str, reason: &str) -> Report {
        match self.clip.set(Contents::text(text)) {
            Ok(_)  => Report { outcome: Outcome::Copied, detail: reason.into() },
            Err(e) => {
                tracing::error!("could not set the clipboard: {e:#}");
                Report { outcome: Outcome::Failed, detail: NO_CLIPBOARD.into() }
            }
        }
    }

    fn paste(&self, text: &str, plan: &DeliveryPlan, start: &Start, report: impl FnOnce(Report)) {
        let target = match self.target(plan, start) {
            Ok(t)       => t,
            Err(reason) => return report(self.copy(text, reason)),
        };
        let previous = if plan.restore_clipboard { self.clip.snapshot() } else { None };
        let held = match self.clip.set(Contents::text(text)) {
            Ok(h)  => h,
            Err(e) => {
                tracing::error!("could not set the clipboard: {e:#}");
                return report(Report { outcome: Outcome::Failed, detail: NO_CLIPBOARD.into() });
            }
        };
        let copied = |reason: &str| Report { outcome: Outcome::Copied, detail: reason.into() };
        if !self.give_focus(&target) {
            return report(copied(NO_FOCUS));
        }
        let shift = target.as_ref().is_some_and(|w| needs_shift_paste(&w.app, &plan.shift_paste_apps));
        let pressed = Instant::now();
        if let Err(e) = self.keys.paste(shift) {
            tracing::warn!("could not press the paste keys: {e:#}");
            return report(copied(NO_KEYS));
        }
        if !wait(self.timing.read, || held.last_read(pressed).is_some()) {
            return report(copied(NOT_READ));
        }
        report(Report::done(Outcome::Pasted));
        if let Some(previous) = previous {
            self.restore(&held, previous, pressed);
        }
    }

    fn restore(&self, held: &Held, previous: Contents, pressed: Instant) {
        let settled = || {
            pressed.elapsed() >= self.timing.settle
                && held.last_read(pressed).is_none_or(|t| t.elapsed() >= self.timing.quiet)
        };
        wait(self.timing.read, || !held.is_ours() || settled());
        // Something copied since then is newer than what we would put back.
        if held.is_ours() {
            if let Err(e) = self.clip.set(previous) {
                tracing::warn!("could not restore the clipboard: {e:#}");
            }
        }
    }

    fn type_final(&self, text: &str, plan: &DeliveryPlan, start: &Start, live: Option<Live>) -> Report {
        let live = live.filter(|l| l.broken.is_some() || !l.typed.is_empty());
        if let Some(reason) = live.as_ref().and_then(|l| l.broken) {
            return self.copy(text, reason);
        }
        let (rest, target) = match &live {
            Some(l) => match remaining(&l.typed, text) {
                Remaining::Nothing    => return Report::done(Outcome::Typed),
                Remaining::Mismatch   => return self.copy(text, REVISED),
                // The rest of a sentence belongs with its beginning.
                Remaining::Type(rest) if plan.to_start_window || self.has_focus(&l.window) => (rest, l.window.clone()),
                Remaining::Type(_)    => return self.copy(text, SWITCHED),
            },
            None => match self.target(plan, start) {
                Ok(t)       => (text, t),
                Err(reason) => return self.copy(text, reason),
            },
        };
        if let (Some(desk), Some(w)) = (&self.desk, &target) {
            if !desk.exists(&w.id).unwrap_or(false) {
                return self.copy(text, CLOSED);
            }
        }
        if !self.give_focus(&target) {
            return self.copy(text, NO_FOCUS);
        }
        match self.type_into(&target, &typeable(rest, plan.type_newlines)) {
            Ok(true)  => Report::done(Outcome::Typed),
            Ok(false) => self.copy(text, SWITCHED),
            Err(e)    => {
                tracing::warn!("typing failed: {e:#}");
                self.copy(text, NO_KEYS)
            }
        }
    }

    fn type_into(&self, target: &Target, text: &str) -> Result<bool> {
        self.keys.type_text(text, &mut || self.has_focus(target))
    }

    fn target(&self, plan: &DeliveryPlan, start: &Start) -> Result<Target, &'static str> {
        let Some(desk) = &self.desk else { return Ok(None) };
        if plan.to_start_window {
            let Start::Window(w) = start else { return Err(NO_START) };
            return match desk.exists(&w.id) {
                Ok(true)  => Ok(Some(w.clone())),
                Ok(false) => Err(CLOSED),
                Err(_)    => Err(NO_ANSWER),
            };
        }
        match desk.focused() {
            Ok(Some(w)) => Ok(Some(w)),
            Ok(None)    => Err(NO_WINDOW),
            Err(_)      => Err(NO_ANSWER),
        }
    }

    fn has_focus(&self, target: &Target) -> bool {
        match (&self.desk, target) {
            (Some(desk), Some(t)) => desk.focused().is_ok_and(|f| f.is_some_and(|f| f.id == t.id)),
            _                     => true,
        }
    }

    /// Whether `target` has focus, after asking for it if need be.
    fn give_focus(&self, target: &Target) -> bool {
        if self.has_focus(target) {
            return true;
        }
        let (Some(desk), Some(t)) = (&self.desk, target) else { return true };
        if let Err(e) = desk.focus(&t.id) {
            tracing::warn!("could not focus the window: {e:#}");
            return false;
        }
        wait(self.timing.focus, || self.has_focus(target))
    }
}

/// Poll until `done`, or give up after `limit`.
fn wait(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if done() {
            return true;
        }
        if start.elapsed() >= limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A desktop: windows, focus, a clipboard, and what reached each window.
    #[derive(Default)]
    struct World {
        windows:  Vec<Window>,
        focused:  Option<String>,
        clip:     Option<(Contents, Arc<Held>)>,
        /// (window, text, whether Shift was held) for pastes.
        pasted:   Vec<(String, String, bool)>,
        typed:    Vec<(String, String)>,
        refuse_focus: bool,
        ignore_paste: bool,
        no_keys:      bool,
        copy_after_paste: bool,
        switch_while_typing: bool,
    }

    #[derive(Clone, Default)]
    struct Fake(Arc<Mutex<World>>);

    impl Compositor for Fake {
        fn focused(&self) -> Result<Option<Window>> {
            let w = self.0.lock().unwrap();
            Ok(w.windows.iter().find(|x| Some(&x.id) == w.focused.as_ref()).cloned())
        }
        fn exists(&self, id: &str) -> Result<bool> {
            Ok(self.0.lock().unwrap().windows.iter().any(|w| w.id == id))
        }
        fn focus(&self, id: &str) -> Result<()> {
            let mut w = self.0.lock().unwrap();
            if !w.refuse_focus {
                w.focused = Some(id.into());
            }
            Ok(())
        }
    }

    impl Clipboard for Fake {
        fn snapshot(&self) -> Option<Contents> {
            self.0.lock().unwrap().clip.as_ref().map(|(c, _)| c.clone())
        }
        fn set(&self, contents: Contents) -> Result<Arc<Held>> {
            let held = Arc::new(Held::default());
            if let Some((_, old)) = self.0.lock().unwrap().clip.replace((contents, held.clone())) {
                old.mark_replaced();
            }
            Ok(held)
        }
    }

    impl Keys for Fake {
        fn paste(&self, shift: bool) -> Result<()> {
            let mut w = self.0.lock().unwrap();
            anyhow::ensure!(!w.no_keys, "no virtual keyboard");
            if w.ignore_paste {
                return Ok(());
            }
            let (contents, held) = w.clip.clone().unwrap();
            held.mark_read();
            let to = w.focused.clone().unwrap_or_default();
            w.pasted.push((to, contents.as_text(), shift));
            if w.copy_after_paste {
                held.mark_replaced();
                w.clip = Some((Contents::text("newer"), Arc::default()));
            }
            Ok(())
        }
        fn type_text(&self, text: &str, keep_going: &mut dyn FnMut() -> bool) -> Result<bool> {
            if !keep_going() {
                return Ok(false);
            }
            let mut w = self.0.lock().unwrap();
            anyhow::ensure!(!w.no_keys, "no virtual keyboard");
            let to = w.focused.clone().unwrap_or_default();
            w.typed.push((to, text.into()));
            if w.switch_while_typing {
                w.focused = Some("b".into());
            }
            drop(w);
            Ok(keep_going())
        }
    }

    fn window(id: &str, app: &str) -> Window {
        Window { id: id.into(), app: app.into() }
    }

    struct Rig {
        world: Fake,
        d:     Deliverer<Fake, Fake>,
        plan:  DeliveryPlan,
        start: Start,
    }

    /// Started in `a` (firefox); `b` (ghostty) also open; "old" is copied.
    fn rig(mode: DeliveryMode) -> Rig {
        let world = Fake::default();
        {
            let mut w = world.0.lock().unwrap();
            w.windows = vec![window("a", "firefox"), window("b", "com.mitchellh.ghostty")];
            w.focused = Some("a".into());
            w.clip = Some((Contents::text("old"), Arc::default()));
        }
        let ms = Duration::from_millis;
        let timing = Timing { focus: ms(30), read: ms(60), settle: ms(20), quiet: ms(10) };
        Rig {
            d: Deliverer::new(Some(Arc::new(world.clone())), world.clone(), world.clone(), timing),
            world,
            plan: DeliveryPlan {
                mode,
                to_start_window: true,
                restore_clipboard: true,
                type_newlines: false,
                shift_paste_apps: vec![],
            },
            start: Start::Window(window("a", "firefox")),
        }
    }

    impl Rig {
        fn set(&self, f: impl FnOnce(&mut World)) {
            f(&mut self.world.0.lock().unwrap());
        }
        fn go(&mut self, text: &str) -> Report {
            let mut got = None;
            self.d.deliver(Some(1), text, &self.plan, &self.start, |r| got = Some(r));
            got.expect("every delivery is reported")
        }
        fn clip(&self) -> String {
            self.world.0.lock().unwrap().clip.as_ref().unwrap().0.as_text()
        }
        fn pasted(&self) -> Vec<(String, String, bool)> {
            self.world.0.lock().unwrap().pasted.clone()
        }
        fn typed(&self) -> Vec<(String, String)> {
            self.world.0.lock().unwrap().typed.clone()
        }
    }

    fn copied(reason: &str) -> Report {
        Report { outcome: Outcome::Copied, detail: reason.into() }
    }

    #[test]
    fn clipboard_mode_only_copies() {
        let mut r = rig(DeliveryMode::Clipboard);
        assert_eq!(r.go("hi"), copied(""));
        assert_eq!(r.clip(), "hi");
        assert!(r.pasted().is_empty());
    }

    #[test]
    fn pastes_into_the_start_window_and_restores() {
        let mut r = rig(DeliveryMode::Paste);
        r.set(|w| w.focused = Some("b".into()));
        let report = r.go("hi");
        assert_eq!((report.outcome, report.message().as_str()), (Outcome::Pasted, "Pasted"));
        assert_eq!(r.pasted(), [("a".into(), "hi".into(), false)]);
        assert_eq!(r.clip(), "old");
    }

    #[test]
    fn pastes_into_the_current_terminal_when_not_targeting() {
        let mut r = rig(DeliveryMode::Paste);
        r.plan.to_start_window = false;
        r.plan.restore_clipboard = false;
        r.set(|w| w.focused = Some("b".into()));
        r.go("hi");
        assert_eq!(r.pasted(), [("b".into(), "hi".into(), true)]);
        assert_eq!(r.clip(), "hi");
    }

    #[test]
    fn a_closed_window_means_copy_only() {
        for mode in [DeliveryMode::Paste, DeliveryMode::Type] {
            let mut r = rig(mode);
            r.set(|w| { w.windows.remove(0); w.focused = Some("b".into()); });
            let report = r.go("hi");
            assert_eq!(report.message(), "Copied: the window you started in is closed");
            assert!(r.pasted().is_empty() && r.typed().is_empty());
            assert_eq!(r.clip(), "hi");
        }
    }

    #[test]
    fn no_focus_no_paste() {
        let mut r = rig(DeliveryMode::Paste);
        r.set(|w| { w.focused = Some("b".into()); w.refuse_focus = true; });
        assert_eq!(r.go("hi"), copied(NO_FOCUS));
        assert!(r.pasted().is_empty());
        assert_eq!(r.clip(), "hi");
        let mut r = rig(DeliveryMode::Paste);
        r.start = Start::NoWindow;
        assert_eq!(r.go("hi"), copied(NO_START));
    }

    #[test]
    fn an_unread_paste_is_reported_as_a_copy_and_left_there() {
        let mut r = rig(DeliveryMode::Paste);
        r.set(|w| w.ignore_paste = true);
        assert_eq!(r.go("hi"), copied(NOT_READ));
        assert_eq!(r.clip(), "hi");
    }

    #[test]
    fn a_newer_copy_is_never_overwritten() {
        let mut r = rig(DeliveryMode::Paste);
        r.set(|w| w.copy_after_paste = true);
        assert_eq!(r.go("hi").outcome, Outcome::Pasted);
        assert_eq!(r.clip(), "newer");
    }

    #[test]
    fn without_a_virtual_keyboard_the_text_is_copied() {
        for mode in [DeliveryMode::Paste, DeliveryMode::Type] {
            let mut r = rig(mode);
            r.set(|w| w.no_keys = true);
            assert_eq!(r.go("hi"), copied(NO_KEYS));
            assert_eq!(r.clip(), "hi");
        }
    }

    #[test]
    fn typing_flattens_newlines() {
        let mut r = rig(DeliveryMode::Type);
        assert_eq!(r.go("one\ntwo").outcome, Outcome::Typed);
        r.plan.type_newlines = true;
        r.go("one\ntwo");
        assert_eq!(r.typed(), [("a".into(), "one two".into()), ("a".into(), "one\ntwo".into())]);
        assert_eq!(r.clip(), "old");
    }

    #[test]
    fn live_text_is_typed_once() {
        let mut r = rig(DeliveryMode::Type);
        for c in ["One", "One", "One two", "One"] {
            r.d.chunk(1, c, &r.start);
        }
        assert_eq!(r.go("One two three").outcome, Outcome::Typed);
        let typed: String = r.typed().into_iter().map(|(_, t)| t).collect();
        assert_eq!(typed, "One two three");
    }

    #[test]
    fn a_finished_live_text_needs_nothing_more() {
        let mut r = rig(DeliveryMode::Type);
        r.d.chunk(1, "One", &r.start);
        r.set(|w| { w.windows.remove(0); w.focused = Some("b".into()); });
        assert_eq!(r.go("One").outcome, Outcome::Typed, "it was all typed before the window closed");
        assert_eq!(r.typed().len(), 1);
    }

    #[test]
    fn a_revised_live_text_is_copied() {
        let mut r = rig(DeliveryMode::Type);
        r.d.chunk(1, "Too", &r.start);
        assert_eq!(r.go("Two"), copied(REVISED));
        assert_eq!(r.clip(), "Two");
    }

    #[test]
    fn live_typing_waits_while_another_window_has_focus() {
        let mut r = rig(DeliveryMode::Type);
        r.d.chunk(1, "One", &r.start);
        r.set(|w| w.focused = Some("b".into()));
        r.d.chunk(1, "One two", &r.start);
        assert_eq!(r.typed().len(), 1);
        r.go("One two");
        assert_eq!(r.typed(), [("a".into(), "One".into()), ("a".into(), " two".into())]);

        // Not targeting the start window: don't pull focus back, and don't
        // put half a sentence elsewhere.
        let mut r = rig(DeliveryMode::Type);
        r.plan.to_start_window = false;
        r.d.chunk(1, "One", &r.start);
        r.set(|w| w.focused = Some("b".into()));
        assert_eq!(r.go("One two"), copied(SWITCHED));
    }

    #[test]
    fn switching_windows_mid_typing_stops_it() {
        let mut r = rig(DeliveryMode::Type);
        r.set(|w| w.switch_while_typing = true);
        assert_eq!(r.go("a long text"), copied(SWITCHED));
        assert_eq!(r.clip(), "a long text");
    }

    #[test]
    fn live_text_of_another_session_is_forgotten() {
        let mut r = rig(DeliveryMode::Type);
        r.d.chunk(7, "Hello", &r.start);
        r.go("Hello again");
        assert_eq!(r.typed().last().unwrap().1, "Hello again");
    }

    #[test]
    fn an_unknown_desktop_still_pastes() {
        let mut r = rig(DeliveryMode::Paste);
        r.d.desk = None;
        r.start = Start::Unknown;
        r.set(|w| w.focused = Some("b".into()));
        assert_eq!(r.go("hi").outcome, Outcome::Pasted);
        assert_eq!(r.pasted(), [("b".into(), "hi".into(), false)]);
    }
}
