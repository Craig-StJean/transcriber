//! What the overlay does about each thing the daemon says. No I/O, so the
//! whole flow can be tested.

use transcriber_client::Update;
use transcriber_core::event::{DeliveryPlan, DiscardReason, Event};
use transcriber_core::session::{SessionId, State};

use crate::compositor::Start;
use crate::delivery::Report;

/// What to show.
#[derive(Debug, Clone, PartialEq)]
pub enum View {
    Recording,
    Busy(&'static str),
    Message { text: String, hold_ms: u32 },
    Hidden,
    Level(f64),
}

/// Text on its way to a window.
#[derive(Debug, Clone, PartialEq)]
pub enum Job {
    Chunk { session: SessionId, text: String, start: Start },
    Final { session: Option<SessionId>, text: String, plan: DeliveryPlan, start: Start },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Show(View),
    SetApp(SessionId, String),
    Deliver(Job),
}

/// A message, up long enough to read.
pub fn message(text: impl Into<String>) -> View {
    let text = text.into();
    let hold_ms = (600 + 55 * text.chars().count() as u32).clamp(1000, 9000);
    View::Message { text, hold_ms }
}

#[derive(Debug, Default)]
pub struct Model {
    session:   Option<SessionId>,
    state:     State,
    start:     Start,
    error:     Option<String>,
    /// The final text has gone out for delivery.
    delivered: bool,
    /// How to get a recording back: "press …" or "run: …".
    recover:   String,
}

fn busy_view(state: State) -> View {
    match state {
        State::Recording    => View::Recording,
        State::Transcribing => View::Busy("Transcribing…"),
        State::Polishing    => View::Busy("Polishing…"),
        State::Streaming    => View::Busy("Finishing…"),
        State::Idle | State::Done | State::Error => View::Hidden,
    }
}

impl Model {
    /// `recover` completes "To get it back, …", without the full stop.
    pub fn set_recover_hint(&mut self, recover: impl Into<String>) {
        self.recover = recover.into();
    }

    pub fn session(&self) -> Option<SessionId> {
        self.session
    }

    pub fn state(&self) -> State {
        self.state
    }

    /// `capture` looks up the focused window; called once per session.
    pub fn update(&mut self, update: Update, capture: impl FnOnce() -> Start) -> Vec<Action> {
        match update {
            Update::Level(l) if self.state == State::Recording => vec![Action::Show(View::Level(l))],
            Update::Level(_)          => vec![],
            Update::Connected(state)  => self.connected(state),
            Update::Disconnected      => self.lost(),
            Update::Session(id, event) => self.event(id, event, capture),
        }
    }

    fn connected(&mut self, state: State) -> Vec<Action> {
        if !state.is_busy() {
            // A daemon that replaced the one we were following.
            return self.lost();
        }
        if self.state.is_busy() {
            // Its events got here first.
            return vec![];
        }
        self.state = state;
        vec![Action::Show(busy_view(state))]
    }

    fn lost(&mut self) -> Vec<Action> {
        let was = std::mem::take(&mut self.state);
        self.session = None;
        self.error = None;
        if !was.is_busy() {
            return vec![];
        }
        let text = if self.delivered {
            "Transcriber stopped.".into()
        } else {
            format!("Transcriber stopped. To recover, {}.", self.recover)
        };
        vec![Action::Show(message(text))]
    }

    fn event(&mut self, id: SessionId, event: Event, capture: impl FnOnce() -> Start) -> Vec<Action> {
        // Ids only grow, so a smaller one is a session that is over.
        if self.session.is_some_and(|s| id < s) {
            return vec![];
        }
        let mut out = Vec::new();
        if self.session != Some(id) {
            self.session = Some(id);
            self.state = State::Idle;
            self.error = None;
            self.delivered = false;
            self.start = Start::Unknown;
            if matches!(&event, Event::State { state } if state.is_busy()) {
                self.start = capture();
                if let Start::Window(w) = &self.start {
                    out.push(Action::SetApp(id, w.app.clone()));
                }
            }
        }
        match event {
            Event::State { state } => {
                let was = std::mem::replace(&mut self.state, state);
                match state {
                    State::Error => {
                        let text = self.error.take().unwrap_or_else(|| "Something went wrong. Check the log.".into());
                        out.push(Action::Show(error(&text)));
                    }
                    // The delivery's own message follows.
                    State::Done if self.delivered => {}
                    // Already explained by the event before it.
                    State::Idle if !was.is_busy() => {}
                    _ => out.push(Action::Show(busy_view(state))),
                }
            }
            Event::Chunk { text } => {
                if self.state.is_busy() && !self.delivered {
                    out.push(Action::Deliver(Job::Chunk { session: id, text, start: self.start.clone() }));
                }
            }
            Event::Text { text, how, .. } => {
                if !std::mem::replace(&mut self.delivered, true) {
                    let start = self.start.clone();
                    out.push(Action::Deliver(Job::Final { session: Some(id), text, plan: how, start }));
                }
            }
            Event::Error { message } => {
                tracing::warn!("{message}");
                self.error = Some(message);
            }
            Event::Discarded { reason, recoverable } => {
                self.state = State::Idle;
                let text = match reason {
                    DiscardReason::NoSpeech                 => "No speech heard".into(),
                    DiscardReason::Cancelled if recoverable => format!("Cancelled. To get it back, {}.", self.recover),
                    DiscardReason::Cancelled                => "Cancelled".into(),
                };
                out.push(Action::Show(message(text)));
            }
        }
        out
    }

    /// The outcome of a delivery, unless a newer session has the screen.
    pub fn delivered(&mut self, session: Option<SessionId>, report: &Report) -> Vec<Action> {
        let current = match session {
            Some(s) => self.session.is_none_or(|now| now == s),
            None    => !self.state.is_busy(),
        };
        let mark = if report.detail.is_empty() { "✓ " } else { "" };
        if current { vec![Action::Show(message(format!("{mark}{}", report.message())))] } else { vec![] }
    }
}

/// Errors stay longer than their length alone would call for: nobody is
/// expecting them.
pub fn error(text: &str) -> View {
    match message(format!("✗ {text}")) {
        View::Message { text, hold_ms } => View::Message { text, hold_ms: hold_ms.max(4000) },
        other                           => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compositor::Window;
    use transcriber_core::config::Config;
    use transcriber_core::event::Outcome;

    fn window() -> Start {
        Start::Window(Window { id: "1".into(), app: "foot".into() })
    }

    fn model() -> Model {
        let mut m = Model::default();
        m.set_recover_hint("run transcriber recover");
        m
    }

    fn feed(m: &mut Model, id: SessionId, e: Event) -> Vec<Action> {
        m.update(Update::Session(id, e), window)
    }

    fn state(m: &mut Model, id: SessionId, state: State) -> Vec<Action> {
        feed(m, id, Event::State { state })
    }

    fn text(t: &str) -> Event {
        Event::Text { text: t.into(), history_id: None, how: Config::default().delivery_plan() }
    }

    fn shown(actions: &[Action]) -> String {
        actions
            .iter()
            .find_map(|a| match a {
                Action::Show(View::Message { text, .. }) => Some(text.clone()),
                _                                        => None,
            })
            .unwrap_or_default()
    }

    #[test]
    fn a_whole_session() {
        let mut m = model();
        assert_eq!(state(&mut m, 5, State::Recording), [
            Action::SetApp(5, "foot".into()),
            Action::Show(View::Recording),
        ]);
        assert_eq!(state(&mut m, 5, State::Transcribing), [Action::Show(View::Busy("Transcribing…"))]);
        let got = feed(&mut m, 5, text("hi"));
        assert!(matches!(&got[..], [Action::Deliver(Job::Final { session: Some(5), start, .. })] if *start == window()));
        assert_eq!(state(&mut m, 5, State::Done), []);
        let report = Report { outcome: Outcome::Copied, detail: "why".into() };
        assert_eq!(shown(&m.delivered(Some(5), &report)), "Copied: why");
    }

    #[test]
    fn a_text_is_delivered_once() {
        let mut m = model();
        state(&mut m, 5, State::Recording);
        assert_eq!(feed(&mut m, 5, text("hi")).len(), 1);
        assert_eq!(feed(&mut m, 5, text("hi")), []);
        assert_eq!(feed(&mut m, 5, Event::Chunk { text: "hi".into() }), []);
    }

    #[test]
    fn nothing_from_an_earlier_session_gets_through() {
        let mut m = model();
        state(&mut m, 5, State::Recording);
        state(&mut m, 6, State::Recording);
        assert_eq!(feed(&mut m, 5, text("late")), []);
        assert_eq!(state(&mut m, 5, State::Done), []);
        assert_eq!(m.state(), State::Recording);
        let report = Report { outcome: Outcome::Pasted, detail: String::new() };
        assert_eq!(m.delivered(Some(5), &report), [], "the meter stays up");
    }

    #[test]
    fn a_cancelled_session_types_nothing_more() {
        let mut m = model();
        state(&mut m, 5, State::Recording);
        let got = feed(&mut m, 5, Event::Discarded { reason: DiscardReason::Cancelled, recoverable: true });
        assert_eq!(shown(&got), "Cancelled. To get it back, run transcriber recover.");
        assert_eq!(state(&mut m, 5, State::Idle), [], "the message is not cut short");
        assert_eq!(feed(&mut m, 5, Event::Chunk { text: "late".into() }), []);
    }

    #[test]
    fn errors_say_why_and_stay_up() {
        let mut m = model();
        state(&mut m, 5, State::Recording);
        feed(&mut m, 5, Event::Error { message: "Groq: 401".into() });
        let got = state(&mut m, 5, State::Error);
        assert_eq!(got, [Action::Show(View::Message { text: "✗ Groq: 401".into(), hold_ms: 4000 })]);
    }

    #[test]
    fn a_daemon_that_dies_mid_session_is_mentioned_and_one_that_exits_idle_is_not() {
        let mut m = model();
        assert_eq!(m.update(Update::Disconnected, window), []);
        state(&mut m, 5, State::Recording);
        assert!(shown(&m.update(Update::Disconnected, window)).starts_with("Transcriber stopped."));
        // Session ids start over from the clock; an earlier one must work.
        assert_eq!(state(&mut m, 2, State::Recording).len(), 2);
        assert!(shown(&m.update(Update::Connected(State::Idle), window)).starts_with("Transcriber stopped."));
    }

    #[test]
    fn events_may_arrive_before_the_connection_is_noticed() {
        let mut m = model();
        state(&mut m, 5, State::Recording);
        assert_eq!(m.update(Update::Connected(State::Recording), window), []);
        assert!(matches!(&feed(&mut m, 5, text("hi"))[..], [Action::Deliver(Job::Final { start, .. })] if *start == window()));
    }

    #[test]
    fn joining_midway_shows_the_state() {
        let mut m = model();
        assert_eq!(m.update(Update::Connected(State::Polishing), window), [Action::Show(View::Busy("Polishing…"))]);
        state(&mut m, 5, State::Done);
        assert_eq!(m.state(), State::Done);
    }
}
