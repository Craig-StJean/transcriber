//! Finding, reading and writing `config.json`.

use anyhow::{Context, Result};
use serde_json::Value;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use super::{legacy, Config};

const DIR_NAME:        &str = "transcriber";
/// The directory's name before 2026-08-10.
const LEGACY_DIR_NAME: &str = "voice-transcriber";

/// Rename `<base>/voice-transcriber` to `<base>/transcriber`, once. A no-op
/// if the new one exists; failure just means starting fresh.
fn migrate_legacy_dir(base: &Path) {
    let (legacy, current) = (base.join(LEGACY_DIR_NAME), base.join(DIR_NAME));
    if legacy.is_dir() && !current.exists() {
        let _ = std::fs::rename(&legacy, &current);
    }
}

/// `~/.config/transcriber`.
pub fn config_dir() -> PathBuf {
    let base = dirs::config_dir().expect("could not locate config directory");
    migrate_legacy_dir(&base);
    base.join(DIR_NAME)
}

/// `~/.local/share/transcriber`: history, recordings and offline models.
pub fn data_dir() -> PathBuf {
    let base = dirs::data_local_dir().expect("could not locate local data directory");
    migrate_legacy_dir(&base);
    base.join(DIR_NAME)
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

/// Load `config.json`, creating it if missing and upgrading it if it holds
/// version 1 keys (the original is kept as `config.v1.json`). An unreadable
/// or invalid file is an error and is left alone.
pub fn load() -> Result<Config> {
    load_from(&config_path())
}

/// Parse a config, returning whether it needed upgrading.
pub fn parse(text: &str) -> Result<(Config, bool)> {
    let mut json: Value = serde_json::from_str(text)?;
    let obj = json.as_object_mut().context("config.json must hold a JSON object")?;
    let old = legacy::extract(obj);
    let mut cfg: Config = serde_json::from_value(json)?;
    cfg.normalise();
    legacy::apply(&old, &mut cfg);
    cfg.normalise();
    Ok((cfg, !old.is_empty()))
}

fn load_from(path: &Path) -> Result<Config> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let cfg = Config::default();
            save_to(path, &cfg)?;
            return Ok(cfg);
        }
        Err(e) => return Err(e).with_context(|| format!("could not read {}", path.display())),
    };
    let (cfg, upgraded) = parse(&text)?;
    if upgraded {
        // Kept once: later upgrades only absorb keys a script added again.
        let backup = path.with_file_name("config.v1.json");
        if !backup.exists() {
            write_private(&backup, text.as_bytes())?;
        }
        save_to(path, &cfg)?;
    }
    Ok(cfg)
}

/// Write `cfg` atomically, readable only by the owner (it holds API keys).
pub fn save(cfg: &Config) -> Result<()> {
    save_to(&config_path(), cfg)
}

fn save_to(path: &Path, cfg: &Config) -> Result<()> {
    write_private(path, serde_json::to_string_pretty(cfg)?.as_bytes())
}

/// Write to a sibling temp file, sync, then rename over `path`: readers see
/// the old file or the new one, never half of one. Also replaces a symlink
/// instead of writing through it.
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().expect("config path has a parent");
    std::fs::create_dir_all(dir)?;
    let name = path.file_name().expect("config path has a name").to_string_lossy();
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let result = (|| -> Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Apply `f` to a fresh read and save it, so fields changed elsewhere since
/// the caller last looked are kept.
pub fn update(f: impl FnOnce(&mut Config)) -> Result<Config> {
    let mut cfg = load()?;
    f(&mut cfg);
    save(&cfg)?;
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::super::{DeliveryMode, Kind};
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn scratch() -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!("transcriber-core-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn cfg(text: &str) -> Config {
        parse(text).unwrap().0
    }

    #[test]
    fn any_subset_of_the_file_is_valid() {
        assert_eq!(cfg("{}"), Config::default());
        assert!(cfg(r#"{"vad_enabled": true}"#).recording.auto_stop, "v1 key on its own");
        let c = cfg(r#"{"provider":"groq","groq_api_key":"k","model":"whisper-large-v3","language":"de"}"#);
        assert_eq!(c.providers["groq"].api_key, "k");
        assert_eq!(c.providers["groq"].transcribe_model, "whisper-large-v3");
        assert_eq!(c.transcription.language.as_deref(), Some("de"));
        assert!(cfg(r#"{"recording":{"auto_stop":true}}"#).recording.auto_stop);
    }

    #[test]
    fn a_full_v1_file_is_translated() {
        let c = cfg(r#"{
            "provider":"groq","groq_api_key":"k","groq_model":"whisper-large-v3-turbo","custom_api_url":"",
            "language":"en","sample_rate":16000,"audio_level_gain":13.0,"audio_level_floor":0.02,
            "overlay_keyboard_mode":"none","save_history":true,"vad_enabled":false,"direct_injection":false,
            "vocabulary":["AccuDose"],"vocabulary_enabled":true,"streaming_enabled":false,"postprocess_enabled":true,
            "postprocess_provider":"groq","postprocess_groq_api_key":"k","postprocess_groq_model":"llama-3.3-70b-versatile",
            "postprocess_prompt":"Fix it.","max_recording_secs":300,"history_max_entries":50}"#);
        assert_eq!(c.vocabulary.terms, ["AccuDose"]);
        assert_eq!((c.overlay.meter_gain, c.overlay.meter_floor), (13.0, 0.02));
        assert!(c.polish.enabled);
        assert_eq!(c.polish.provider, "groq", "the same key twice needs only one provider");
        assert_eq!(c.providers["groq"].polish_model, "openai/gpt-oss-120b", "retired model replaced");
        assert_eq!(c.polish.prompt, "Fix it.");
        assert_eq!((c.recording.max_secs, c.history.max_entries), (300, 50));
        assert_eq!(c.delivery.mode, DeliveryMode::Clipboard);
        assert_eq!(c.providers.len(), 5);
        assert!(c.problems().is_empty());
    }

    #[test]
    fn a_script_may_keep_writing_v1_keys_into_a_v2_file() {
        let mut v2 = Config::default();
        v2.delivery.mode = DeliveryMode::Paste;
        v2.polish.min_words = 9;
        let mut json = serde_json::to_value(&v2).unwrap();
        json["groq_api_key"] = "rotated".into();
        json["postprocess_groq_api_key"] = "rotated".into();
        json["direct_injection"] = false.into();
        let (c, upgraded) = parse(&json.to_string()).unwrap();
        assert!(upgraded);
        assert_eq!(c.providers["groq"].api_key, "rotated");
        assert_eq!(c.delivery.mode, DeliveryMode::Paste);
        assert_eq!(c.polish.min_words, 9);

        // Rotating again must not mistake the previous key for a second account.
        let mut json = serde_json::to_value(&c).unwrap();
        json["groq_api_key"] = "again".into();
        json["postprocess_groq_api_key"] = "again".into();
        let c = cfg(&json.to_string());
        assert_eq!(c.providers["groq"].api_key, "again");
        assert_eq!(c.providers.len(), 5);
    }

    #[test]
    fn separate_polishing_credentials_get_their_own_provider() {
        let c = cfg(r#"{"provider":"custom","custom_api_url":"http://a/inference","custom_api_key":"1",
            "postprocess_enabled":true,"postprocess_provider":"custom",
            "postprocess_custom_api_url":"http://b/v1/chat/completions","postprocess_custom_api_key":"2",
            "postprocess_custom_model":"m"}"#);
        assert_eq!(c.providers["custom"].transcribe_url(), "http://a/inference");
        let (id, p) = c.polisher().unwrap();
        assert_eq!((id, p.kind, p.polish_model.as_str()), ("custom-polish", Kind::Openai, "m"));
        assert_eq!(p.chat_url(), "http://b/v1/chat/completions");
    }

    #[test]
    fn removed_and_streaming_providers() {
        assert_eq!(cfg(r#"{"provider":"cohere","cohere_api_key":"k"}"#).transcription.provider, "groq");
        let c = cfg(r#"{"provider":"groq","streaming_enabled":true,"direct_injection":true,"deepgram_api_key":"d"}"#);
        assert_eq!(c.transcription.provider, "deepgram");
        assert!(c.types_live());
    }

    #[test]
    fn upgrading_keeps_a_private_backup() {
        let path = scratch().join("config.json");
        let v1 = r#"{"provider":"groq","groq_api_key":"k","sample_rate":16000}"#;
        std::fs::write(&path, v1).unwrap();
        load_from(&path).unwrap();
        let backup = path.with_file_name("config.v1.json");
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), v1);
        assert_eq!(std::fs::metadata(&backup).unwrap().permissions().mode() & 0o777, 0o600);
        let (again, upgraded) = parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(!upgraded);
        assert_eq!(again.providers["groq"].api_key, "k");
    }

    #[test]
    fn a_broken_file_is_an_error_and_is_left_alone() {
        let path = scratch().join("config.json");
        std::fs::write(&path, "{ oops").unwrap();
        assert!(load_from(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ oops");
    }

    #[test]
    fn save_is_owner_only_and_replaces_symlinks() {
        let dir = scratch();
        let (target, path) = (dir.join("elsewhere.json"), dir.join("config.json"));
        std::fs::write(&target, "{}").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        save_to(&path, &Config::default()).unwrap();
        let meta = std::fs::symlink_metadata(&path).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{}");
    }

    #[test]
    fn the_old_state_directory_is_moved_once_and_never_clobbers() {
        let base = scratch();
        let (old, new) = (base.join(LEGACY_DIR_NAME), base.join(DIR_NAME));
        migrate_legacy_dir(&base);
        assert!(!new.exists());
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("history.db"), "a").unwrap();
        migrate_legacy_dir(&base);
        assert_eq!(std::fs::read_to_string(new.join("history.db")).unwrap(), "a");
        std::fs::create_dir_all(&old).unwrap();
        migrate_legacy_dir(&base);
        assert!(old.exists() && new.join("history.db").exists());
    }
}
