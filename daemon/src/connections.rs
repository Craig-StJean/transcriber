//! Connection tests for the settings app.
//!
//! Each provider in use gets one cheap authenticated request, a list of
//! models or projects, rather than a transcription, so a test costs nothing.

use std::time::Duration;

use futures_util::future::join_all;
use serde::Serialize;
use serde_json::Value;
use transcriber_core::config::{Config, Kind, Provider};

use crate::providers::{fetch, whisper_cpp};

/// Someone is watching a spinner.
const LIMIT: Duration = Duration::from_secs(10);

#[derive(Debug, PartialEq, Serialize)]
pub struct Check {
    pub name:   String,
    pub ok:     bool,
    pub detail: String,
}

impl Check {
    fn new(name: String, result: Result<String, String>) -> Self {
        let ok = result.is_ok();
        Self { name, ok, detail: result.unwrap_or_else(|e| e) }
    }
}

/// Test every provider `cfg` would use, all at once. `problem` is what is
/// wrong with the settings file itself.
pub async fn test_all(http: &reqwest::Client, cfg: &Config, problem: Option<String>) -> Vec<Check> {
    let mut roles = vec![("Transcription", cfg.transcriber(), cfg.transcription.provider.as_str(), false)];
    if !cfg.transcription.fallback.is_empty() && cfg.transcription.fallback != cfg.transcription.provider {
        roles.push(("Fallback", cfg.fallback_transcriber(), &cfg.transcription.fallback, false));
    }
    if cfg.polish.enabled {
        roles.push(("Polishing", cfg.polisher(), &cfg.polish.provider, true));
    }
    let checks = join_all(roles.into_iter().map(|(role, found, id, polishes)| async move {
        let Some((id, provider)) = found else {
            return Check::new(role.into(), Err(format!("there is no provider called \"{id}\"")));
        };
        Check::new(format!("{role} ({})", provider.label(id)), check(http, provider, polishes).await)
    }))
    .await;
    let file = problem.map(|p| Check::new("Settings file".into(), Err(format!("{p}. Using the last settings that worked."))));
    file.into_iter().chain(checks).collect()
}

async fn check(http: &reqwest::Client, p: &Provider, polishes: bool) -> Result<String, String> {
    if !(if polishes { p.kind.polishes() } else { p.kind.transcribes() }) {
        return Err("can't do this".into());
    }
    if let Some(problem) = p.problem() {
        return Err(problem);
    }
    let model = if polishes { &p.polish_model } else { &p.transcribe_model };
    let key   = p.key()?;
    match p.kind {
        Kind::WhisperCpp => whisper_cpp::check(model).await.map(|()| ok(model)),
        Kind::Deepgram   => {
            let url = p.models_url().replace("/models", "/projects");
            let request = http.get(url).timeout(LIMIT).header("Authorization", format!("Token {}", key.unwrap_or_default()));
            fetch(request).await.map(|_| ok(model)).map_err(|e| e.message)
        }
        Kind::Groq | Kind::Gemini | Kind::Openai => {
            let mut request = http.get(p.models_url()).timeout(LIMIT);
            if let Some(key) = key {
                request = request.bearer_auth(key);
            }
            match fetch(request).await {
                Ok(list) if p.kind != Kind::Openai && !is_listed(&list, model) => Err(format!("model {model} not found")),
                Ok(_)  => Ok(ok(model)),
                // Many local servers have nothing but the one endpoint we
                // need. Any answer that isn't about the key shows it is up.
                Err(e) if p.kind == Kind::Openai && matches!(e.status, Some(404 | 405)) => Ok("reachable, but it has no list of models to check".into()),
                Err(e) => Err(e.message),
            }
        }
    }
}

fn ok(model: &str) -> String {
    if model.is_empty() { "OK".into() } else { format!("OK, {model}") }
}

/// Whether `model` is in an OpenAI-style list. Gemini lists "models/<name>"
/// but takes the bare name, so either form matches either form.
fn is_listed(list: &Value, model: &str) -> bool {
    let bare = |s: &str| s.trim().trim_start_matches("models/").to_string();
    let want = bare(model);
    !want.is_empty() && list["data"].as_array().into_iter().flatten().filter_map(|m| m["id"].as_str()).any(|id| bare(id) == want)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::fake;
    use serde_json::json;

    #[test]
    fn models_match_with_and_without_geminis_prefix() {
        let gemini = json!({"data": [{"id": "models/gemini-3-flash-preview"}]});
        assert!(is_listed(&gemini, "gemini-3-flash-preview"));
        assert!(is_listed(&gemini, "models/gemini-3-flash-preview"));
        assert!(!is_listed(&gemini, "gemini-2.5-pro"));
        assert!(!is_listed(&gemini, ""));
        assert!(!is_listed(&Value::Null, "m"));
    }

    #[tokio::test]
    async fn each_provider_in_use_is_reported() {
        let (url, mut seen) = fake::serve(vec![(404, "{}".into())]).await;
        let mut cfg = Config::default();
        cfg.transcription.provider = "custom".into();
        cfg.transcription.fallback = "groq".into();
        cfg.polish.enabled = true;
        cfg.polish.provider = "gone".into();
        cfg.providers.get_mut("custom").unwrap().url = format!("{url}/v1");
        let checks = test_all(&reqwest::Client::new(), &cfg, Some("line 1".into())).await;
        let short: Vec<_> = checks.iter().map(|c| (c.name.as_str(), c.ok)).collect();
        assert_eq!(short, [("Settings file", false), ("Transcription (Custom endpoint)", true), ("Fallback (Groq)", false), ("Polishing", false)]);
        assert_eq!(checks[2].detail, "no API key");
        let head = seen.recv().await.unwrap().head;
        assert!(head.starts_with("GET /v1/models ") && !head.to_lowercase().contains("authorization"));
    }
}
