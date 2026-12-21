//! History entries as the daemon sends them, and how they read in the list.

use serde::Deserialize;

use crate::format;

/// The shape documented under `QueryHistory` in `docs/architecture.md`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
pub struct Entry {
    pub id:            i64,
    pub timestamp:     i64,
    pub text:          String,
    #[serde(default)]
    pub text_original: Option<String>,
    pub status:        Status,
    #[serde(default)]
    pub error:         Option<String>,
    #[serde(default)]
    pub audio_path:    Option<String>,
    #[serde(default)]
    pub duration_ms:   Option<i64>,
    #[serde(default)]
    pub app:           Option<String>,
    #[serde(default)]
    pub provider:      Option<String>,
    #[serde(default)]
    pub delivery:      Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ok,
    Cancelled,
    Interrupted,
    /// Also any status this build doesn't know.
    #[default]
    #[serde(other)]
    Failed,
}

/// The reply to `QueryHistory`.
pub fn parse(json: &str) -> Result<Vec<Entry>, String> {
    serde_json::from_str(json).map_err(|e| format!("the background service sent history this version can't read ({e})"))
}

impl Entry {
    /// First line of the row. Never empty.
    pub fn title(&self) -> String {
        let text = format::one_line(&self.text);
        if !text.is_empty() {
            return text;
        }
        match self.status {
            Status::Ok          => "No text",
            Status::Failed      => "Transcription failed",
            Status::Cancelled   => "Cancelled recording",
            Status::Interrupted => "Interrupted recording",
        }
        .into()
    }

    /// Second line: when, how long, for which app, and how it went.
    pub fn subtitle(&self, now: i64) -> String {
        let outcome = match self.status {
            Status::Ok          => self.delivery.as_deref().and_then(format::delivery).map(str::to_string),
            Status::Failed if self.error.is_some() => self.error.as_deref().map(format::one_line),
            // The title says so already if there is no text.
            _ if self.text.trim().is_empty() => None,
            Status::Failed      => Some("Failed".into()),
            Status::Cancelled   => Some("Cancelled".into()),
            Status::Interrupted => Some("Interrupted".into()),
        };
        [
            Some(format::age(self.timestamp, now)),
            self.duration_ms.filter(|ms| *ms > 0).map(format::duration),
            self.app.as_deref().map(format::app_name),
            outcome,
        ]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
    }

    /// What went wrong, or what happened to the recording, and what to do.
    pub fn explanation(&self) -> Option<String> {
        match self.status {
            Status::Ok => None,
            Status::Failed => Some(match self.error.as_deref().map(str::trim).filter(|e| !e.is_empty()) {
                Some(e) => format::sentence(e),
                None    => "The transcription failed.".into(),
            }),
            Status::Cancelled   => Some("You cancelled this recording. It is deleted after 24 hours.".into()),
            Status::Interrupted => Some("Transcriber stopped before this recording was finished.".into()),
        }
    }

    /// The transcript before polishing, where that changed it.
    pub fn original(&self) -> Option<&str> {
        self.text_original.as_deref().filter(|o| *o != self.text && !o.trim().is_empty())
    }

    /// Where the entry came from, for the unfolded row.
    pub fn origin(&self, when: &str) -> String {
        [Some(when), self.provider.as_deref(), self.app.as_deref()]
            .into_iter()
            .flatten()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_documented_shape_is_understood() {
        let json = r#"[{"id":12,"timestamp":1797814389,"text":"Hi.","text_original":"hi","status":"ok","error":null,
            "audio_path":"/r/a.flac","duration_ms":6310,"app":"com.mitchellh.ghostty","provider":"Groq","delivery":"pasted"},
            {"id":11,"timestamp":1797814000,"text":"","status":"interrupted"},
            {"id":10,"timestamp":1797814000,"text":"","status":"from-the-future"}]"#;
        let e = parse(json).unwrap();
        assert_eq!(e[0].subtitle(1797814389 + 300), "5 min ago · 6.3 s · Ghostty · Pasted");
        assert_eq!(e[0].original(), Some("hi"));
        assert_eq!(e[0].origin("Monday"), "Monday · Groq · com.mitchellh.ghostty");
        assert_eq!((e[1].status, e[1].title().as_str()), (Status::Interrupted, "Interrupted recording"));
        assert_eq!(e[1].subtitle(1797814000), "Just now");
        assert_eq!(e[2].status, Status::Failed);
        assert!(parse("{}").is_err());
    }

    #[test]
    fn failures_explain_themselves() {
        let mut e = Entry { status: Status::Failed, error: Some("groq: 401".into()), ..Entry::default() };
        assert_eq!(e.explanation().as_deref(), Some("Groq: 401"));
        assert_eq!(e.subtitle(0), "groq: 401");
        e.error = None;
        assert_eq!(e.explanation().as_deref(), Some("The transcription failed."));
        e.text = "partial".into();
        assert_eq!((e.title().as_str(), e.subtitle(0).as_str()), ("partial", "Failed"));
        e.status = Status::Ok;
        assert_eq!(e.explanation(), None);
    }

    #[test]
    fn an_original_equal_to_the_text_is_not_worth_showing() {
        let e = Entry { text: "a".into(), text_original: Some("a".into()), ..Entry::default() };
        assert_eq!(e.original(), None);
    }
}
