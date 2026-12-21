//! `transcriber status`.

use anyhow::Result;
use futures_util::StreamExt;
use serde_json::json;
use transcriber_client::{updates, DaemonProxy, Update};
use transcriber_core::event::Event;
use transcriber_core::session::State;

use crate::format::print;
use crate::{Explain, Unreachable};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Status {
    running: bool,
    state:   State,
    /// Why the last session failed.
    error:   Option<String>,
}

fn label(state: State) -> &'static str {
    match state {
        State::Idle         => "Idle",
        State::Recording    => "Recording",
        State::Transcribing => "Transcribing",
        State::Polishing    => "Polishing",
        State::Streaming    => "Finishing",
        State::Done         => "Done",
        State::Error        => "Failed",
    }
}

impl Status {
    /// Returns whether anything changed.
    fn apply(&mut self, update: Update) -> bool {
        let before = self.clone();
        match update {
            Update::Connected(state) => *self = Self { running: true, state, error: None },
            Update::Disconnected     => *self = Self::default(),
            Update::Session(_, Event::Error { message }) => {
                // Shown with the Error state that follows.
                self.error = Some(message);
                return false;
            }
            Update::Session(_, Event::State { state }) => {
                self.running = true;
                self.state = state;
                if state != State::Error {
                    self.error = None;
                }
            }
            Update::Session(..) | Update::Level(_) => {}
        }
        before.state != self.state || before.running != self.running
    }

    fn line(&self, json: bool) -> String {
        let label = label(self.state);
        let full = match &self.error {
            Some(e)               => format!("{label}: {e}"),
            None if !self.running => "Not running; starts when needed".into(),
            None                  => label.into(),
        };
        if !json {
            return format!("{full}\n");
        }
        let quiet = matches!(self.state, State::Idle | State::Done);
        let class = label.to_lowercase();
        let line = json!({
            "state":   self.state,
            "running": self.running,
            "text":    if quiet { "" } else { label },
            "alt":     class,
            "class":   class,
            "tooltip": full,
        });
        format!("{line}\n")
    }
}

pub async fn run(daemon: &DaemonProxy<'static>, json: bool, follow: bool) -> Result<()> {
    let mut updates = updates(daemon).await.explain()?;
    let mut status = Status::default();
    // The first update says whether the daemon is there, without starting it.
    while let Some(first) = updates.next().await {
        let known = matches!(first, Update::Connected(_) | Update::Disconnected);
        status.apply(first);
        if known {
            break;
        }
    }
    print(&status.line(json));
    if !follow {
        return Ok(());
    }
    while let Some(update) = updates.next().await {
        if status.apply(update) {
            print(&status.line(json));
        }
    }
    Err(Unreachable("The session bus went away".into()).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(state: State) -> Update {
        Update::Session(1, Event::State { state })
    }

    #[test]
    fn only_changes_are_printed() {
        let mut s = Status::default();
        assert!(!s.apply(Update::Disconnected));
        assert!(s.apply(Update::Connected(State::Idle)));
        assert!(!s.apply(Update::Level(0.5)));
        assert!(s.apply(state(State::Recording)));
        assert!(!s.apply(state(State::Recording)));
        assert!(s.apply(Update::Disconnected));
    }

    #[test]
    fn json_suits_a_bar() {
        let mut s = Status::default();
        s.apply(state(State::Recording));
        let v: serde_json::Value = serde_json::from_str(&s.line(true)).unwrap();
        assert_eq!((&v["state"], &v["text"], &v["class"]), (&"Recording".into(), &"Recording".into(), &"recording".into()));
        s.apply(state(State::Polishing));
        let v: serde_json::Value = serde_json::from_str(&s.line(true)).unwrap();
        assert_eq!((&v["state"], &v["class"]), (&"PostProcessing".into(), &"polishing".into()));
        s.apply(state(State::Done));
        let v: serde_json::Value = serde_json::from_str(&s.line(true)).unwrap();
        assert_eq!(v["text"], "", "an empty text hides the module");
    }

    #[test]
    fn a_failure_says_why_until_the_next_recording() {
        let mut s = Status::default();
        s.apply(state(State::Recording));
        s.apply(Update::Session(1, Event::Error { message: "Groq: 401".into() }));
        s.apply(state(State::Error));
        assert_eq!(s.line(false), "Failed: Groq: 401\n");
        s.apply(state(State::Recording));
        assert_eq!(s.line(false), "Recording\n");
    }
}
