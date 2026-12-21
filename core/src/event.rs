//! What happens during a session, as one ordered stream.
//!
//! The daemon sends each event as a `SessionEvent(t session, s json)` signal.
//! A single signal is the point: v1 spread a session over five signals, and a
//! client reading each through its own subscription could see them out of order
//! ("Done" before the text it announces).

use serde::{Deserialize, Serialize};

use crate::config::DeliveryMode;
use crate::session::State;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    /// The session moved to `state`.
    State { state: State },
    /// Live text so far (cumulative). Only sent when it should be typed as it
    /// arrives, i.e. in `type` mode with a live provider and no polishing.
    Chunk { text: String },
    /// The final text. The client delivers it, then calls `ReportDelivery`.
    Text {
        text:       String,
        /// Row in the history, if it was saved.
        history_id: Option<i64>,
        #[serde(flatten)]
        how:        DeliveryPlan,
    },
    /// Why the session failed; followed by `State { Error }`.
    Error { message: String },
    /// The session ended without text; followed by `State { Idle }`.
    Discarded {
        reason:      DiscardReason,
        /// Whether `RecoverLast` can still bring the recording back.
        recoverable: bool,
    },
}

/// How the daemon wants a text delivered. Sent with the text so that clients
/// never need to read the config themselves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryPlan {
    pub mode:              DeliveryMode,
    /// Deliver to the window that was focused when recording started, even if
    /// another has focus by now.
    pub to_start_window:   bool,
    /// Put the previous clipboard contents back after pasting.
    pub restore_clipboard: bool,
    /// In `type` mode, send newlines as Enter. Off by default: Enter runs a
    /// command in a terminal and sends the message in most chat apps.
    pub type_newlines:     bool,
    /// Extra window classes that paste with Ctrl+Shift+V.
    pub shift_paste_apps:  Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiscardReason {
    Cancelled,
    NoSpeech,
}

impl DiscardReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::NoSpeech  => "no-speech",
        }
    }
}

/// What a client reports back through `ReportDelivery(session, outcome, detail)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Pasted,
    Typed,
    Copied,
    Failed,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pasted => "pasted",
            Self::Typed  => "typed",
            Self::Copied => "copied",
            Self::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [Self::Pasted, Self::Typed, Self::Copied, Self::Failed].into_iter().find(|o| o.as_str() == s)
    }
}

impl Event {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("events always serialise")
    }

    /// `None` for an event kind this build doesn't know, which a newer daemon
    /// may send; clients skip those.
    pub fn from_json(s: &str) -> Option<Self> {
        serde_json::from_str(s).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_event_is_flat_json() {
        let e = Event::Text {
            text: "hi".into(),
            history_id: Some(4),
            how: DeliveryPlan {
                mode: DeliveryMode::Paste,
                to_start_window: true,
                restore_clipboard: true,
                type_newlines: false,
                shift_paste_apps: vec![],
            },
        };
        let v: serde_json::Value = serde_json::from_str(&e.to_json()).unwrap();
        assert_eq!(v["kind"], "text");
        assert_eq!(v["mode"], "paste");
        assert_eq!(v["to_start_window"], true);
        assert_eq!(Event::from_json(&e.to_json()), Some(e));
    }

    #[test]
    fn states_keep_their_v1_names() {
        let e = Event::State { state: State::Polishing };
        assert_eq!(e.to_json(), r#"{"kind":"state","state":"PostProcessing"}"#);
        assert_eq!(Event::from_json(r#"{"kind":"from-the-future"}"#), None);
    }
}
