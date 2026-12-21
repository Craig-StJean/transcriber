use serde::{Deserialize, Serialize};

/// What protocol a provider speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    Groq,
    Gemini,
    Deepgram,
    /// Any OpenAI-compatible server, local or remote.
    #[default]
    Openai,
    /// whisper.cpp's command-line tool on this machine.
    WhisperCpp,
}

impl Kind {
    pub fn transcribes(self) -> bool {
        self != Self::Gemini
    }

    pub fn polishes(self) -> bool {
        matches!(self, Self::Groq | Self::Gemini | Self::Openai)
    }

    /// Transcribes over a live connection rather than one request per clip.
    pub fn streams(self) -> bool {
        self == Self::Deepgram
    }

    /// Returns per-segment timestamps (`verbose_json`), which hallucination
    /// filtering needs. Not every compatible server supports it.
    pub fn has_segments(self) -> bool {
        self == Self::Groq
    }

    fn needs_key(self) -> bool {
        matches!(self, Self::Groq | Self::Gemini | Self::Deepgram)
    }

    /// API base for hosted services; `None` where the user supplies it.
    fn base_url(self) -> Option<&'static str> {
        match self {
            Self::Groq     => Some("https://api.groq.com/openai/v1"),
            Self::Gemini   => Some("https://generativelanguage.googleapis.com/v1beta/openai"),
            Self::Deepgram => Some("https://api.deepgram.com/v1"),
            Self::Openai | Self::WhisperCpp => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Provider {
    pub kind:             Kind,
    /// Display name; empty to use the kind's.
    pub name:             String,
    /// API base such as `http://localhost:8000/v1`. Ignored for hosted kinds.
    pub url:              String,
    /// `url` is the complete endpoint: use it as it stands.
    pub exact_url:        bool,
    pub api_key:          String,
    /// Read the key from this file instead, e.g. a sops or agenix secret.
    /// Takes precedence over `api_key`.
    pub api_key_file:     String,
    /// Model for transcribing. For whisper.cpp, a model name (`base.en`) in
    /// the models directory, or a path.
    pub transcribe_model: String,
    pub polish_model:     String,
}

/// A resolved API key.
pub type ApiKey = Option<String>;

const TRANSCRIBE_PATH: &str = "/audio/transcriptions";
const CHAT_PATH:       &str = "/chat/completions";

/// Models a provider has switched off, and what replaces them.
const RETIRED_MODELS: &[(Kind, &str, &str)] = &[(Kind::Groq, "llama-3.3-70b-versatile", "openai/gpt-oss-120b")];

impl Provider {
    pub const BUILTIN: [&'static str; 5] = ["deepgram", "gemini", "groq", "custom", "offline"];

    /// The starting point for a built-in id. Unknown ids get an
    /// OpenAI-compatible provider.
    pub fn builtin(id: &str) -> Self {
        let (kind, transcribe, polish) = match id {
            "groq"     => (Kind::Groq,       "whisper-large-v3-turbo", "openai/gpt-oss-120b"),
            "gemini"   => (Kind::Gemini,     "",                       "gemini-3-flash-preview"),
            "deepgram" => (Kind::Deepgram,   "nova-3",                 ""),
            "offline"  => (Kind::WhisperCpp, "base.en",                ""),
            _          => (Kind::Openai,     "",                       ""),
        };
        Self { kind, transcribe_model: transcribe.into(), polish_model: polish.into(), ..Self::default() }
    }

    pub fn label(&self, id: &str) -> String {
        if !self.name.trim().is_empty() {
            return self.name.trim().to_string();
        }
        match (self.kind, id) {
            (Kind::Groq, _)          => "Groq".into(),
            (Kind::Gemini, _)        => "Gemini".into(),
            (Kind::Deepgram, _)      => "Deepgram".into(),
            (Kind::WhisperCpp, _)    => "Offline (whisper.cpp)".into(),
            (Kind::Openai, "custom") => "Custom endpoint".into(),
            (Kind::Openai, id)       => id.to_string(),
        }
    }

    /// The key to authenticate with. `Ok(None)` when none is set, which is
    /// fine for local servers; `Err` when the key file can't be read.
    pub fn key(&self) -> Result<ApiKey, String> {
        let file = self.api_key_file.trim();
        let key = if file.is_empty() {
            self.api_key.clone()
        } else {
            std::fs::read_to_string(file).map_err(|e| format!("could not read the API key file {file}: {e}"))?
        };
        let key = key.trim();
        Ok((!key.is_empty()).then(|| key.to_string()))
    }

    fn base(&self) -> &str {
        self.kind.base_url().unwrap_or(self.url.trim()).trim_end_matches('/')
    }

    fn endpoint(&self, path: &str) -> String {
        let base = self.base();
        if base.is_empty() || (self.exact_url && self.kind == Kind::Openai) || base.ends_with(path) {
            return base.to_string();
        }
        // The other operation's full URL is a common thing to paste.
        let base = [TRANSCRIBE_PATH, CHAT_PATH].iter().find_map(|p| base.strip_suffix(p)).unwrap_or(base);
        format!("{base}{path}")
    }

    /// OpenAI-style transcription endpoint. Empty if no URL is set.
    pub fn transcribe_url(&self) -> String {
        self.endpoint(TRANSCRIBE_PATH)
    }

    pub fn chat_url(&self) -> String {
        self.endpoint(CHAT_PATH)
    }

    /// Endpoint listing models, for connection tests.
    pub fn models_url(&self) -> String {
        let base = self.base();
        let base = [TRANSCRIBE_PATH, CHAT_PATH].iter().find_map(|p| base.strip_suffix(p)).unwrap_or(base);
        format!("{base}/models")
    }

    /// Why this provider can't work as configured, if it can't.
    pub fn problem(&self) -> Option<String> {
        if self.kind == Kind::Openai && self.url.trim().is_empty() {
            return Some("no server URL".into());
        }
        match self.key() {
            Err(e)                              => Some(e),
            Ok(None) if self.kind.needs_key()   => Some("no API key".into()),
            Ok(_)                               => None,
        }
    }

    pub(super) fn replace_retired_models(&mut self) {
        for (kind, old, new) in RETIRED_MODELS {
            if self.kind == *kind {
                for m in [&mut self.transcribe_model, &mut self.polish_model] {
                    if m == old {
                        *m = (*new).to_string();
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn openai(url: &str) -> Provider {
        Provider { url: url.into(), ..Provider::default() }
    }

    #[test]
    fn endpoints_accept_a_base_or_a_full_url() {
        for url in ["http://l:1/v1", "http://l:1/v1/", "http://l:1/v1/audio/transcriptions", "http://l:1/v1/chat/completions"] {
            let p = openai(url);
            assert_eq!(p.transcribe_url(), "http://l:1/v1/audio/transcriptions", "{url}");
            assert_eq!(p.chat_url(), "http://l:1/v1/chat/completions", "{url}");
            assert_eq!(p.models_url(), "http://l:1/v1/models", "{url}");
        }
        assert_eq!(openai("").transcribe_url(), "");
        let exact = Provider { exact_url: true, ..openai("http://l:1/inference") };
        assert_eq!(exact.transcribe_url(), "http://l:1/inference");
    }

    #[test]
    fn local_servers_need_no_key() {
        assert_eq!(openai("http://l:1/v1").problem(), None);
        assert_eq!(openai("").problem().as_deref(), Some("no server URL"));
        assert_eq!(Provider::builtin("offline").problem(), None);
    }

    #[test]
    fn a_key_file_wins_and_a_missing_one_is_an_error() {
        let path = std::env::temp_dir().join(format!("transcriber-key-{}", std::process::id()));
        std::fs::write(&path, "from-file\n").unwrap();
        let mut p = Provider { api_key: "inline".into(), ..Provider::builtin("groq") };
        assert_eq!(p.key(), Ok(Some("inline".into())));
        p.api_key_file = path.to_string_lossy().into_owned();
        assert_eq!(p.key(), Ok(Some("from-file".into())));
        std::fs::remove_file(&path).unwrap();
        assert!(p.problem().unwrap().contains("could not read"));
    }
}
