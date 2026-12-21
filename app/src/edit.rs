//! Questions about, and changes to, the config that the pages need. Plain
//! functions, so they can be tested without a display.

use std::path::{Path, PathBuf};

use transcriber_core::config::{Config, Kind, Provider, Style};
use transcriber_core::vocabulary;

// ── Providers ────────────────────────────────────────────────────────────────

/// Providers in the order to show them: built-in ones, hosted first, then the
/// user's own by name.
pub fn provider_ids(cfg: &Config) -> Vec<String> {
    const FIRST: [&str; 5] = ["groq", "gemini", "deepgram", "offline", "custom"];
    let mut own: Vec<(&String, String)> = cfg
        .providers
        .iter()
        .filter(|(id, _)| !FIRST.contains(&id.as_str()))
        .map(|(id, p)| (id, p.label(id).to_lowercase()))
        .collect();
    own.sort_by(|a, b| a.1.cmp(&b.1));
    FIRST
        .iter()
        .filter(|id| cfg.providers.contains_key(**id))
        .map(|id| id.to_string())
        .chain(own.into_iter().map(|(id, _)| id.clone()))
        .collect()
}

pub fn is_builtin(id: &str) -> bool {
    Provider::BUILTIN.contains(&id)
}

/// What `id` is used for at the moment.
pub fn roles(cfg: &Config, id: &str) -> Vec<&'static str> {
    let mut out = Vec::new();
    if cfg.transcription.provider == id {
        out.push("transcription");
    } else if cfg.transcription.fallback == id {
        out.push("fallback transcription");
    }
    if cfg.polish.enabled && cfg.polish.provider == id {
        out.push("polishing");
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    InUse,
    Unused,
    /// In use, but can't work as configured.
    Trouble,
}

/// One line about a provider: what it does, and what it lacks.
pub fn provider_summary(cfg: &Config, id: &str) -> (Standing, String) {
    let Some(p) = cfg.providers.get(id) else { return (Standing::Unused, String::new()) };
    let roles = roles(cfg, id);
    let used = format!("Used for {}", crate::format::join_and(&roles));
    let no_model = || (p.kind == Kind::WhisperCpp && !has_offline_model(p)).then(|| "model file not found".to_string());
    match (roles.is_empty(), p.problem().or_else(no_model)) {
        (false, None)    => (Standing::InUse, used),
        (false, Some(e)) => (Standing::Trouble, format!("{used}. {}", crate::format::sentence(&e))),
        (true, None)     => (Standing::Unused, "Ready, not in use".into()),
        // Someone did set this up; say what came of it.
        (true, Some(e)) if !p.api_key_file.trim().is_empty() => (Standing::Unused, crate::format::sentence(&e)),
        (true, Some(_))  => (Standing::Unused, "Not set up".into()),
    }
}

fn has_offline_model(p: &Provider) -> bool {
    let model = p.transcribe_model.trim();
    !model.is_empty() && offline_model_path(model, &transcriber_core::config::data_dir()).exists()
}

/// Choices for a role as (id, label): the providers that can fill it, plus
/// the current one if it can't, so that a wrong setting is shown, not hidden.
pub fn role_choices(cfg: &Config, able: fn(Kind) -> bool, current: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = provider_ids(cfg)
        .into_iter()
        .filter(|id| able(cfg.providers[id].kind))
        .map(|id| (cfg.providers[&id].label(&id), id))
        .map(|(label, id)| (id, label))
        .collect();
    if !current.is_empty() && !out.iter().any(|(id, _)| id == current) {
        let label = match cfg.providers.get(current) {
            Some(p) => format!("{} (can't do this)", p.label(current)),
            None    => format!("{current} (missing)"),
        };
        out.push((current.to_string(), label));
    }
    out
}

/// An unused id for a provider called `name`.
pub fn new_provider_id(cfg: &Config, name: &str) -> String {
    let slug = name
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let slug = if slug.is_empty() { "server".to_string() } else { slug };
    if !cfg.providers.contains_key(&slug) {
        return slug;
    }
    (2..).map(|n| format!("{slug}-{n}")).find(|id| !cfg.providers.contains_key(id)).expect("ids don't run out")
}

/// Why `url` won't do as a server address, if it won't.
pub fn url_problem(url: &str) -> Option<&'static str> {
    let url = url.trim();
    let rest = url.strip_prefix("http://").or_else(|| url.strip_prefix("https://"));
    match rest {
        None if url.is_empty()               => None,
        None                                 => Some("Start with http:// or https://"),
        Some(r) if r.is_empty() || r.starts_with('/') => Some("Add the server's name"),
        Some(r) if r.contains(char::is_whitespace)    => Some("Remove the spaces"),
        Some(_)                              => None,
    }
}

/// Where the model of an offline provider should be.
pub fn offline_model_path(model: &str, data_dir: &Path) -> PathBuf {
    let model = model.trim();
    if model.contains('/') {
        return PathBuf::from(model);
    }
    data_dir.join("models").join(format!("ggml-{model}.bin"))
}

/// The offline model in use for transcription or as the fallback, if any.
pub fn offline_model(cfg: &Config) -> Option<&str> {
    [cfg.transcriber(), cfg.fallback_transcriber()]
        .into_iter()
        .flatten()
        .find(|(_, p)| p.kind == Kind::WhisperCpp)
        .map(|(_, p)| p.transcribe_model.trim())
}

// ── Lists typed as text ──────────────────────────────────────────────────────

/// "a, b" → ["a", "b"].
pub fn split_apps(text: &str) -> Vec<String> {
    text.split([',', '\n']).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect()
}

/// One term per line.
pub fn split_terms(text: &str) -> Vec<String> {
    text.lines().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect()
}

/// How the vocabulary fits Whisper's hint.
#[derive(Debug, PartialEq, Eq)]
pub struct Budget {
    pub tokens:       usize,
    pub terms:        usize,
    /// Terms, counted from the top, that fit.
    pub fitting:      usize,
    /// The first that doesn't.
    pub first_beyond: Option<String>,
}

pub fn budget(terms: &[String]) -> Budget {
    let mut used = 0;
    let fitting = terms
        .iter()
        .take_while(|t| {
            used += vocabulary::estimate_tokens(std::slice::from_ref(t));
            used <= vocabulary::TOKEN_LIMIT
        })
        .count();
    Budget {
        tokens: vocabulary::estimate_tokens(terms),
        terms:  terms.len(),
        fitting,
        first_beyond: terms.get(fitting).cloned(),
    }
}

// ── Styles ───────────────────────────────────────────────────────────────────
//
// Styles are found by value rather than position: the edit is replayed on a
// fresh read of the file, where the list may have changed.

pub fn replace_style(styles: &mut Vec<Style>, old: Option<&Style>, new: Style) {
    match old.and_then(|old| styles.iter_mut().find(|s| *s == old)) {
        Some(s) => *s = new,
        None    => styles.push(new),
    }
}

pub fn remove_style(styles: &mut Vec<Style>, style: &Style) {
    if let Some(i) = styles.iter().position(|s| s == style) {
        styles.remove(i);
    }
}

/// Move `style` one place up (or down). At the end of the list, nothing.
pub fn shift_style(styles: &mut [Style], style: &Style, up: bool) {
    let Some(i) = styles.iter().position(|s| s == style) else { return };
    let j = if up { i.checked_sub(1) } else { Some(i + 1).filter(|j| *j < styles.len()) };
    if let Some(j) = j {
        styles.swap(i, j);
    }
}

/// Title and subtitle of a style's row.
pub fn style_summary(s: &Style) -> (String, String) {
    let title = if s.apps.is_empty() { "No apps chosen".to_string() } else { s.apps.join(", ") };
    let subtitle = match (s.polish, crate::format::one_line(&s.instructions)) {
        (false, _)                 => "Not polished".to_string(),
        (true, i) if i.is_empty()  => "Polished, no extra instructions".to_string(),
        (true, i)                  => i,
    };
    (title, subtitle)
}

// ── A file that can't be read ────────────────────────────────────────────────

/// What is wrong with `text`, a config.json that failed to load with `error`,
/// with the line where possible.
pub fn diagnose(text: &str, error: &str) -> String {
    // A wrong type is found after the file has become a JSON tree, which has
    // no line numbers. Reading the text straight into the config finds the
    // same mistake with its place.
    let found = serde_json::from_str::<serde_json::Value>(text)
        .err()
        .or_else(|| serde_json::from_str::<Config>(text).err().filter(|e| message(e) == error));
    match found {
        Some(e) if e.line() > 0 => format!("Line {}, column {}: {}", e.line(), e.column(), message(&e)),
        _                       => error.to_string(),
    }
}

/// serde_json's message without its " at line 1 column 2".
fn message(e: &serde_json::Error) -> String {
    let s = e.to_string();
    let place = format!(" at line {} column {}", e.line(), e.column());
    s.strip_suffix(&place).unwrap_or(&s).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use transcriber_core::config;

    fn with_server() -> Config {
        let mut cfg = Config::default();
        let p = Provider { name: "Workshop".into(), url: "http://10.0.0.2/v1".into(), ..Provider::default() };
        cfg.providers.insert("workshop".into(), p);
        cfg
    }

    #[test]
    fn providers_are_listed_built_in_first() {
        assert_eq!(provider_ids(&with_server()), ["groq", "gemini", "deepgram", "offline", "custom", "workshop"]);
        assert!(is_builtin("custom") && !is_builtin("workshop"));
    }

    #[test]
    fn summaries_say_what_is_missing_only_when_it_matters() {
        let mut cfg = with_server();
        assert_eq!(provider_summary(&cfg, "groq"), (Standing::Trouble, "Used for transcription. No API key".into()));
        assert_eq!(provider_summary(&cfg, "gemini"), (Standing::Unused, "Not set up".into()));
        assert_eq!(provider_summary(&cfg, "workshop"), (Standing::Unused, "Ready, not in use".into()));
        let offline = cfg.providers.get_mut("offline").unwrap();
        offline.transcribe_model = "/no/such/model.bin".into();
        assert_eq!(provider_summary(&cfg, "offline").1, "Not set up");
        cfg.transcription.fallback = "offline".into();
        assert_eq!(provider_summary(&cfg, "offline").1, "Used for fallback transcription. Model file not found");
        cfg.providers.get_mut("gemini").unwrap().api_key_file = "/no/such/key".into();
        assert!(provider_summary(&cfg, "gemini").1.starts_with("Could not read the API key file /no/such/key"));
        cfg.transcription.provider = "workshop".into();
        cfg.polish.enabled = true;
        cfg.polish.provider = "workshop".into();
        assert_eq!(provider_summary(&cfg, "workshop"), (Standing::InUse, "Used for transcription and polishing".into()));
        cfg.polish.enabled = false;
        assert_eq!(roles(&cfg, "workshop"), ["transcription"], "polishing is off");
    }

    #[test]
    fn a_role_offers_only_providers_that_can_do_it() {
        let cfg = with_server();
        let ids = |c: Vec<(String, String)>| c.into_iter().map(|(id, _)| id).collect::<Vec<_>>();
        assert_eq!(ids(role_choices(&cfg, Kind::polishes, "groq")), ["groq", "gemini", "custom", "workshop"]);
        assert!(!ids(role_choices(&cfg, Kind::transcribes, "groq")).contains(&"gemini".to_string()));
        assert_eq!(role_choices(&cfg, Kind::polishes, "gone").pop().unwrap().1, "gone (missing)");
        assert_eq!(role_choices(&cfg, Kind::polishes, "deepgram").pop().unwrap().1, "Deepgram (can't do this)");
    }

    #[test]
    fn new_ids_are_unique_and_plain() {
        let cfg = with_server();
        assert_eq!(new_provider_id(&cfg, "Workshop"), "workshop-2");
        assert_eq!(new_provider_id(&cfg, "My GPU (attic)"), "my-gpu-attic");
        assert_eq!(new_provider_id(&cfg, "你好"), "server");
    }

    #[test]
    fn urls() {
        for ok in ["", "http://localhost:8000/v1", " https://x "] {
            assert_eq!(url_problem(ok), None, "{ok}");
        }
        for bad in ["localhost:8000", "http://", "http:///v1", "http://a b"] {
            assert!(url_problem(bad).is_some(), "{bad}");
        }
    }

    #[test]
    fn offline_models() {
        let dir = Path::new("/d");
        assert_eq!(offline_model_path("base.en", dir), Path::new("/d/models/ggml-base.en.bin"));
        assert_eq!(offline_model_path("/m/x.bin", dir), Path::new("/m/x.bin"));
        let mut cfg = Config::default();
        assert_eq!(offline_model(&cfg), None);
        cfg.transcription.fallback = "offline".into();
        assert_eq!(offline_model(&cfg), Some("base.en"));
    }

    #[test]
    fn budget_points_at_the_first_term_that_is_cut() {
        let terms: Vec<String> = (0..60).map(|i| format!("Chattanooga{i:02}")).collect();
        let b = budget(&terms);
        assert!(b.tokens > vocabulary::TOKEN_LIMIT && b.fitting < 60);
        assert_eq!(b.first_beyond.as_deref(), Some(terms[b.fitting].as_str()));
        let sent = vocabulary::whisper_prompt(&terms).unwrap();
        assert_eq!(sent.split(", ").count(), b.fitting, "agrees with what is really sent");
        assert_eq!(budget(&[]).first_beyond, None);
    }

    #[test]
    fn styles_are_edited_by_value() {
        let style = |a: &str| Style { apps: vec![a.into()], ..Style::default() };
        let mut v = vec![style("a"), style("b"), style("c")];
        shift_style(&mut v, &style("c"), true);
        assert_eq!(v, [style("a"), style("c"), style("b")]);
        shift_style(&mut v, &style("a"), true);
        shift_style(&mut v, &style("b"), false);
        assert_eq!(v, [style("a"), style("c"), style("b")], "the ends stay put");
        replace_style(&mut v, Some(&style("c")), style("d"));
        replace_style(&mut v, None, style("e"));
        remove_style(&mut v, &style("a"));
        remove_style(&mut v, &style("not there"));
        assert_eq!(v, [style("d"), style("b"), style("e")]);
    }

    #[test]
    fn style_rows() {
        let mut s = Style { apps: split_apps(" thunderbird, , *mail* "), ..Style::default() };
        assert_eq!(style_summary(&s), ("thunderbird, *mail*".into(), "Polished, no extra instructions".into()));
        s.instructions = "Friendly.\nShort.".into();
        assert_eq!(style_summary(&s).1, "Friendly. Short.");
        s.polish = false;
        assert_eq!(style_summary(&s).1, "Not polished");
    }

    #[test]
    fn mistakes_in_the_file_are_located() {
        let load = |t: &str| format!("{:#}", config::parse(t).unwrap_err());
        let syntax = "{\n  \"version\": 2,\n  oops\n}";
        assert!(diagnose(syntax, &load(syntax)).starts_with("Line 3, column 3: "));
        let wrong_type = "{\n  \"recording\": {\n    \"max_secs\": \"ten\"\n  }\n}";
        let d = diagnose(wrong_type, &load(wrong_type));
        assert!(d.starts_with("Line 3, ") && d.contains("ten"), "{d}");
        assert_eq!(diagnose("[]", &load("[]")), "config.json must hold a JSON object");
    }
}
