//! The recording session state machine: pure transitions, no I/O.
//!
//! Every session has an id. Background work holds the id it was started under
//! and may only act while that id is current, which is what makes Cancel
//! silent and stops a stale pipeline from touching the next recording.

use serde::{Deserialize, Serialize};

pub type SessionId = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum State {
    #[default]
    Idle,
    Recording,
    Transcribing,
    /// Named "PostProcessing" on the bus since v1.
    #[serde(rename = "PostProcessing")]
    Polishing,
    /// A live stream is flushing its last words.
    Streaming,
    Done,
    Error,
}

impl State {
    pub const ALL: [State; 7] = [
        Self::Idle, Self::Recording, Self::Transcribing, Self::Polishing, Self::Streaming, Self::Done, Self::Error,
    ];

    /// The name used on the bus.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle         => "Idle",
            Self::Recording    => "Recording",
            Self::Transcribing => "Transcribing",
            Self::Polishing    => "PostProcessing",
            Self::Streaming    => "Streaming",
            Self::Done         => "Done",
            Self::Error        => "Error",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|st| st.as_str() == s)
    }

    /// A session is in flight: cancelling does something, starting doesn't.
    pub fn is_busy(self) -> bool {
        matches!(self, Self::Recording | Self::Transcribing | Self::Polishing | Self::Streaming)
    }
}

/// What the toggle hotkey should do right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToggleAction {
    Start,
    Stop,
    /// Still transcribing the last one.
    Ignore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Busy;

#[derive(Debug)]
pub struct Machine {
    state:   State,
    session: SessionId,
}

impl Machine {
    /// `seed` is the id before the first session. The daemon passes the
    /// current time in milliseconds, so ids don't repeat across restarts and a
    /// late `ReportDelivery` can't be credited to the wrong session.
    pub fn new(seed: SessionId) -> Self {
        Self { state: State::Idle, session: seed }
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn session(&self) -> SessionId {
        self.session
    }

    pub fn is_current(&self, session: SessionId) -> bool {
        self.session == session
    }

    pub fn toggle_action(&self) -> ToggleAction {
        match self.state {
            State::Recording     => ToggleAction::Stop,
            s if s.is_busy()     => ToggleAction::Ignore,
            _                    => ToggleAction::Start,
        }
    }

    /// Begin a session in `to` (Recording, or Transcribing when recovering an
    /// earlier recording), unless one is in flight.
    pub fn start(&mut self, to: State) -> Result<SessionId, Busy> {
        if self.state.is_busy() {
            return Err(Busy);
        }
        self.session += 1;
        self.state = to;
        Ok(self.session)
    }

    /// Leave Recording for `to`. `expected` pins the stop to one session, so a
    /// lagging level loop can't stop the recording that replaced its own.
    /// When several stops race, exactly one gets `Some`.
    pub fn stop(&mut self, expected: Option<SessionId>, to: State) -> Option<SessionId> {
        if self.state != State::Recording || expected.is_some_and(|s| s != self.session) {
            return None;
        }
        self.state = to;
        Some(self.session)
    }

    /// Move to `to` if `session` is still current.
    pub fn advance(&mut self, session: SessionId, to: State) -> bool {
        if self.session != session {
            return false;
        }
        self.state = to;
        true
    }

    /// Invalidate whatever is in flight and go Idle. Returns the state the
    /// session was in and its id, if it was actually running.
    pub fn cancel(&mut self) -> Option<(SessionId, State)> {
        let was = self.state.is_busy().then_some((self.session, self.state));
        if was.is_some() {
            self.session += 1;
        }
        self.state = State::Idle;
        was
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_of_two_racing_stops_wins() {
        let mut m = Machine::new(0);
        let s = m.start(State::Recording).unwrap();
        assert_eq!(m.stop(Some(s), State::Transcribing), Some(s));
        assert_eq!(m.stop(None, State::Transcribing), None);
    }

    #[test]
    fn a_lagging_stop_cannot_touch_the_next_recording() {
        let mut m = Machine::new(0);
        let first = m.start(State::Recording).unwrap();
        m.cancel();
        m.start(State::Recording).unwrap();
        assert_eq!(m.stop(Some(first), State::Transcribing), None);
        assert_eq!(m.state(), State::Recording);
    }

    #[test]
    fn cancel_silences_background_work() {
        let mut m = Machine::new(0);
        let s = m.start(State::Recording).unwrap();
        m.stop(None, State::Transcribing);
        assert_eq!(m.cancel(), Some((s, State::Transcribing)));
        assert!(!m.advance(s, State::Done));
        assert_eq!(m.state(), State::Idle);
        assert_eq!(m.cancel(), None, "nothing left to cancel");
    }

    #[test]
    fn toggle_follows_the_state() {
        let mut m = Machine::new(0);
        assert_eq!(m.toggle_action(), ToggleAction::Start);
        let s = m.start(State::Recording).unwrap();
        assert_eq!(m.toggle_action(), ToggleAction::Stop);
        assert_eq!(m.start(State::Recording), Err(Busy));
        m.advance(s, State::Polishing);
        assert_eq!(m.toggle_action(), ToggleAction::Ignore);
        m.advance(s, State::Error);
        assert_eq!(m.toggle_action(), ToggleAction::Start);
    }

    #[test]
    fn state_names_round_trip() {
        for s in State::ALL {
            assert_eq!(State::parse(s.as_str()), Some(s));
            assert_eq!(serde_json::to_value(s).unwrap(), s.as_str());
        }
    }
}
