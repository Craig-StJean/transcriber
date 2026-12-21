//! What the Status page checks. Finding out may start programs or read files
//! and happens on a worker thread; judging the answers is plain logic.

use std::path::PathBuf;
use std::process::{Command, Output};

use transcriber_core::config::{self, Config};

use crate::daemon::CallError;
use crate::{edit, ext_settings};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Good,
    Bad,
}

/// A program to run to put something right, and the button for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fix {
    pub label: &'static str,
    pub run:   &'static [&'static str],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub level: Level,
    pub text:  String,
    pub fix:   Option<Fix>,
}

fn good(text: impl Into<String>) -> Finding {
    Finding { level: Level::Good, text: text.into(), fix: None }
}

fn bad(text: impl Into<String>, fix: Option<Fix>) -> Finding {
    Finding { level: Level::Bad, text: text.into(), fix }
}

const START_DAEMON: Fix =
    Fix { label: "Start", run: &["systemctl", "--user", "start", "transcriber-daemon.service"] };
pub const RESTART_DAEMON: Fix =
    Fix { label: "Restart", run: &["systemctl", "--user", "restart", "transcriber-daemon.service"] };
const START_OVERLAY: Fix =
    Fix { label: "Start", run: &["systemctl", "--user", "start", "transcriber-overlay.service"] };
const ENABLE_EXTENSION: Fix = Fix { label: "Enable", run: &["gnome-extensions", "enable", ext_settings::EXTENSION_ID] };

/// `version` is the daemon's answer, or `None` if it isn't on the bus.
pub fn daemon(version: Option<Result<String, CallError>>, own: &str) -> Finding {
    match version {
        None                                            => bad("Not running", Some(START_DAEMON)),
        Some(Ok(v)) if v == own                         => good(format!("Running, version {v}")),
        Some(Ok(v)) => bad(format!("Version {v} is running, but this app is {own}"), Some(RESTART_DAEMON)),
        Some(Err(CallError::Outdated)) => bad("An older version is running", Some(RESTART_DAEMON)),
        Some(Err(e))                   => bad(format!("Not answering: {e}"), Some(RESTART_DAEMON)),
    }
}

/// How the GNOME extension is doing, as far as could be found out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extension {
    pub installed: bool,
    /// GNOME Shell only notices a new extension at login.
    pub loaded:    bool,
    pub enabled:   bool,
}

pub fn extension(e: Extension) -> Finding {
    match e {
        Extension { loaded: true, enabled: true, .. }  => good("On"),
        Extension { loaded: true, enabled: false, .. } => bad("Off", Some(ENABLE_EXTENSION)),
        Extension { installed: true, .. } => bad("Log out and in again to load it", None),
        _ => bad("Not installed. Run install.sh, or see the README.", None),
    }
}

pub fn overlay(running: bool, installed: bool) -> Finding {
    match (running, installed) {
        (true, _)      => good("Running"),
        (false, true)  => bad("Not running", Some(START_OVERLAY)),
        (false, false) => bad("Not installed. Run install.sh, or see the README.", None),
    }
}

/// The offline model, if the config uses one.
pub fn offline_model(cfg: &Config) -> Option<Finding> {
    let model = edit::offline_model(cfg)?;
    if model.is_empty() {
        return Some(bad("No model is chosen for offline transcription", None));
    }
    let path = edit::offline_model_path(model, &config::data_dir());
    Some(match path.exists() {
        true  => good(format!("{model} is on this computer")),
        false => bad(format!("{model} isn't on this computer. Expected {}", path.display()), None),
    })
}

fn output(program: &str, args: &[&str]) -> Option<Output> {
    Command::new(program).args(args).output().ok()
}

fn lists_extension(args: &[&str]) -> bool {
    output("gnome-extensions", args)
        .is_some_and(|o| String::from_utf8_lossy(&o.stdout).lines().any(|l| l.trim() == ext_settings::EXTENSION_ID))
}

pub fn look_for_extension() -> Extension {
    Extension {
        installed: ext_settings::extension_dir().is_some(),
        loaded:    lists_extension(&["list"]),
        enabled:   lists_extension(&["list", "--enabled"]),
    }
}

pub fn overlay_installed() -> bool {
    let local = dirs::home_dir().map(|h| h.join(".local/bin"));
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs: Vec<PathBuf> = local.into_iter().chain(std::env::split_paths(&path)).collect();
    dirs.iter().any(|d| d.join("transcriber-overlay").exists())
}

pub fn service_active(name: &str) -> bool {
    output("systemctl", &["--user", "is-active", "--quiet", name]).is_some_and(|o| o.status.success())
}

/// Run a fix; the error is what to tell the user.
pub fn apply(fix: Fix) -> Result<(), String> {
    let (program, args) = fix.run.split_first().expect("a fix names a program");
    let o = Command::new(program).args(args).output().map_err(|e| format!("Couldn't run {program}: {e}"))?;
    if o.status.success() {
        return Ok(());
    }
    let why = String::from_utf8_lossy(&o.stderr);
    let why = why.lines().find(|l| !l.trim().is_empty()).unwrap_or("it gave no reason");
    Err(format!("{program} failed: {}", why.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_daemon_of_another_version_is_pointed_out() {
        assert_eq!(daemon(None, "1").fix, Some(START_DAEMON));
        assert_eq!(daemon(Some(Ok("1".into())), "1").level, Level::Good);
        for reply in [Ok("0".to_string()), Err(CallError::Outdated), Err(CallError::TimedOut)] {
            assert_eq!(daemon(Some(reply), "1").fix, Some(RESTART_DAEMON));
        }
    }

    #[test]
    fn front_ends() {
        let e = |installed, loaded, enabled| extension(Extension { installed, loaded, enabled });
        assert_eq!(e(true, true, true).level, Level::Good);
        assert_eq!(e(false, true, true).level, Level::Good, "installed where we didn't look");
        assert_eq!(e(true, true, false).fix, Some(ENABLE_EXTENSION));
        assert!(e(true, false, false).text.contains("Log out"));
        assert!(e(false, false, false).text.contains("Not installed"));
        assert_eq!(overlay(false, true).fix, Some(START_OVERLAY));
        assert_eq!(overlay(true, false).level, Level::Good, "started some other way");
    }

    #[test]
    fn the_offline_model_matters_only_when_used() {
        let mut cfg = Config::default();
        assert_eq!(offline_model(&cfg), None);
        cfg.transcription.provider = "offline".into();
        cfg.providers.get_mut("offline").unwrap().transcribe_model = "/no/such/model.bin".into();
        assert_eq!(offline_model(&cfg).unwrap().level, Level::Bad);
    }

    #[test]
    fn a_failed_fix_says_why() {
        let e = apply(Fix { label: "", run: &["sh", "-c", "echo broken >&2; exit 1"] }).unwrap_err();
        assert_eq!(e, "sh failed: broken");
        assert!(apply(Fix { label: "", run: &["true"] }).is_ok());
    }
}
