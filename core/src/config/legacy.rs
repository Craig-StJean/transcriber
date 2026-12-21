//! Version 1 of `config.json`: one flat object. Each key it had is translated
//! on its own, so a partial file works, and so does a version 2 file that a
//! script (such as a Nix activation hook) keeps adding version 1 keys to.

use serde_json::{Map, Value};

use super::{Config, DeliveryMode, Kind, Provider};

/// Keys that exist only in version 1.
const KEYS: &[&str] = &[
    "provider", "groq_api_key", "groq_model", "custom_api_url", "custom_api_key", "custom_model", "language",
    "sample_rate", "audio_level_gain", "audio_level_floor", "overlay_keyboard_mode", "save_history", "vad_enabled",
    "direct_injection", "audio_cues_enabled", "vocabulary_enabled", "streaming_enabled", "deepgram_api_key",
    "deepgram_model", "postprocess_enabled", "postprocess_provider", "postprocess_groq_api_key",
    "postprocess_groq_model", "postprocess_gemini_api_key", "postprocess_gemini_model", "postprocess_custom_api_url",
    "postprocess_custom_api_key", "postprocess_custom_model", "postprocess_prompt", "max_recording_secs",
    "history_max_entries",
    // Before version 1 had named providers.
    "api_url", "api_key", "model",
    // Providers that were removed.
    "cohere_api_key", "cohere_model", "assemblyai_api_key", "streaming_provider",
];

/// Remove version 1 keys from `obj` and return them.
pub fn extract(obj: &mut Map<String, Value>) -> Map<String, Value> {
    let mut old = Map::new();
    for k in KEYS {
        if let Some(v) = obj.remove(*k) {
            old.insert((*k).to_string(), v);
        }
    }
    // The same name holds a list in version 1 and an object in version 2.
    if obj.get("vocabulary").is_some_and(Value::is_array) {
        old.insert("vocabulary".into(), obj.remove("vocabulary").unwrap());
    }
    old
}

pub fn apply(old: &Map<String, Value>, cfg: &mut Config) {
    let text  = |k: &str| old.get(k).and_then(Value::as_str).map(str::to_string);
    let flag  = |k: &str| old.get(k).and_then(Value::as_bool);
    let float = |k: &str| old.get(k).and_then(Value::as_f64);
    let int   = |k: &str| float(k).map(|n| n.max(0.0) as u32);

    fn set<T>(slot: &mut T, v: Option<T>) {
        if let Some(v) = v {
            *slot = v;
        }
    }
    fn provider<'a>(cfg: &'a mut Config, id: &str) -> &'a mut Provider {
        cfg.providers.entry(id.to_string()).or_insert_with(|| Provider::builtin(id))
    }
    // Version 1 URLs were complete endpoints, used exactly as written.
    fn set_url(p: &mut Provider, url: Option<String>, path: &str) {
        if let Some(url) = url {
            p.exact_url = !url.is_empty() && !url.trim_end_matches('/').ends_with(path);
            p.url = url;
        }
    }

    // ── The single unnamed provider that came before version 1 ──────────────
    let unnamed = match text("api_url") {
        Some(url) if !url.is_empty() && !url.contains("groq.com") => {
            cfg.transcription.provider = "custom".into();
            set_url(provider(cfg, "custom"), Some(url), "/audio/transcriptions");
            "custom"
        }
        _ => "groq",
    };
    let p = provider(cfg, unnamed);
    set(&mut p.api_key, text("api_key"));
    set(&mut p.transcribe_model, text("model").filter(|m| !m.is_empty()));

    // ── Transcription ───────────────────────────────────────────────────────
    if let Some(id) = text("provider") {
        // Removed providers fall back to Groq.
        cfg.transcription.provider = if id == "custom" { id } else { "groq".into() };
    }
    let p = provider(cfg, "groq");
    set(&mut p.api_key, text("groq_api_key"));
    set(&mut p.transcribe_model, text("groq_model"));
    let p = provider(cfg, "custom");
    set_url(p, text("custom_api_url"), "/audio/transcriptions");
    set(&mut p.api_key, text("custom_api_key"));
    set(&mut p.transcribe_model, text("custom_model"));
    let p = provider(cfg, "deepgram");
    set(&mut p.api_key, text("deepgram_api_key"));
    set(&mut p.transcribe_model, text("deepgram_model"));
    // Post-processing silently won when both were on.
    if flag("streaming_enabled") == Some(true) && flag("postprocess_enabled") != Some(true) {
        cfg.transcription.provider = "deepgram".into();
    }
    if let Some(v) = old.get("language") {
        cfg.transcription.language = v.as_str().map(str::to_string);
    }

    // ── Polishing ───────────────────────────────────────────────────────────
    set(&mut cfg.polish.enabled, flag("postprocess_enabled"));
    set(&mut cfg.polish.provider, text("postprocess_provider"));
    set(&mut cfg.polish.prompt, text("postprocess_prompt"));
    for (id, key, model, url) in [
        ("groq",   "postprocess_groq_api_key",   "postprocess_groq_model",   None),
        ("gemini", "postprocess_gemini_api_key", "postprocess_gemini_model", None),
        ("custom", "postprocess_custom_api_key", "postprocess_custom_model", Some("postprocess_custom_api_url")),
    ] {
        polish_provider(cfg, id, text(key), text(model), url.and_then(text));
    }

    // ── Everything else ─────────────────────────────────────────────────────
    set(&mut cfg.recording.sample_rate, int("sample_rate"));
    set(&mut cfg.recording.max_secs, int("max_recording_secs"));
    set(&mut cfg.recording.auto_stop, flag("vad_enabled"));
    set(&mut cfg.recording.cues, flag("audio_cues_enabled"));
    set(&mut cfg.overlay.meter_gain, float("audio_level_gain"));
    set(&mut cfg.overlay.meter_floor, float("audio_level_floor"));
    set(&mut cfg.overlay.keyboard_mode, text("overlay_keyboard_mode"));
    set(&mut cfg.history.enabled, flag("save_history"));
    set(&mut cfg.history.max_entries, int("history_max_entries"));
    set(&mut cfg.vocabulary.enabled, flag("vocabulary_enabled"));
    if let Some(terms) = old.get("vocabulary").and_then(Value::as_array) {
        cfg.vocabulary.terms = terms.iter().filter_map(Value::as_str).map(str::to_string).collect();
    }
    match flag("direct_injection") {
        Some(true) => cfg.delivery.mode = DeliveryMode::Type,
        // Only ever meant "don't type"; pasting is newer and stays.
        Some(false) if cfg.delivery.mode == DeliveryMode::Type => cfg.delivery.mode = DeliveryMode::Clipboard,
        _ => {}
    }
}

/// Version 1 kept separate credentials for polishing. They nearly always
/// match the transcription ones, in which case one provider serves both; if
/// they really differ, polishing gets a provider of its own.
fn polish_provider(cfg: &mut Config, id: &str, key: Option<String>, model: Option<String>, url: Option<String>) {
    let key = key.filter(|k| !k.is_empty());
    let url = url.filter(|u| !u.is_empty());
    let shared = cfg.providers.entry(id.to_string()).or_insert_with(|| Provider::builtin(id));

    let probe = |u: &str| Provider { url: u.into(), ..Provider::default() }.chat_url();
    let key_clash = key.as_ref().is_some_and(|k| !shared.api_key.is_empty() && *k != shared.api_key);
    let url_clash = url.as_ref().is_some_and(|u| !shared.url.is_empty() && (shared.exact_url || probe(u) != probe(&shared.url)));

    let own_id = format!("{id}-polish");
    let target = if key_clash || url_clash {
        if cfg.polish.provider == id {
            cfg.polish.provider = own_id.clone();
        }
        let base = Provider { name: format!("{} (polishing)", shared.label(id)), ..Provider::builtin(id) };
        cfg.providers.entry(own_id).or_insert(base)
    } else {
        shared
    };
    if let Some(k) = key {
        target.api_key = k;
    }
    if let Some(u) = url {
        target.exact_url = target.kind == Kind::Openai && !u.trim_end_matches('/').ends_with("/chat/completions");
        target.url = u;
    }
    if let Some(m) = model.filter(|m| !m.is_empty()) {
        target.polish_model = m;
    }
}
