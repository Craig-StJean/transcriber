//! `transcriber config` and `transcriber vocab`.

use anyhow::{bail, Context, Result};
use std::process::ExitCode;
use transcriber_core::config::{self, Config};

use crate::format::print;

/// Read the config as it stands. `config::load` would create or upgrade the
/// file; `None` when there isn't one.
pub fn read() -> Result<Option<Config>> {
    let path = config::config_path();
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let (cfg, _) = config::parse(&text).with_context(|| format!("{} is not valid", path.display()))?;
            Ok(Some(cfg))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("could not read {}", path.display())),
    }
}

pub fn check() -> Result<ExitCode> {
    let found = read()?;
    let path = config::config_path();
    if found.is_none() {
        print(&format!("{} doesn't exist yet, so the defaults apply\n", path.display()));
    }
    let problems = found.unwrap_or_default().problems();
    if problems.is_empty() {
        print("No problems found\n");
        return Ok(ExitCode::SUCCESS);
    }
    for p in problems {
        print(&format!("{p}\n"));
    }
    Ok(ExitCode::FAILURE)
}

pub fn list_vocabulary() -> Result<()> {
    let cfg = read()?.unwrap_or_default();
    for term in &cfg.vocabulary.terms {
        print(&format!("{term}\n"));
    }
    if !cfg.vocabulary.enabled && !cfg.vocabulary.terms.is_empty() {
        eprintln!("(the vocabulary is switched off in the settings)");
    }
    Ok(())
}

/// Take `remove` out of `terms`, whatever the case. Returns those that
/// weren't there.
fn without(terms: &mut Vec<String>, remove: &[String]) -> Vec<String> {
    let same = |a: &str, b: &str| a.trim().to_lowercase() == b.trim().to_lowercase();
    let missing = remove.iter().filter(|r| !terms.iter().any(|t| same(t, r))).cloned().collect();
    terms.retain(|t| !remove.iter().any(|r| same(t, r)));
    missing
}

pub async fn remove_vocabulary(remove: &[String]) -> Result<()> {
    // Checked first, so that a typo changes nothing.
    let mut terms = read()?.unwrap_or_default().vocabulary.terms;
    let missing = without(&mut terms, remove);
    if !missing.is_empty() {
        bail!("not in the vocabulary: {}", missing.join(", "));
    }
    config::update(|cfg| { without(&mut cfg.vocabulary.terms, remove); })?;
    reload().await;
    Ok(())
}

/// Tell a running daemon. One that isn't running will read the file anyway.
async fn reload() {
    let reloaded = async {
        let conn = zbus::Connection::session().await?;
        let name = transcriber_core::dbus::SERVICE_NAME.try_into()?;
        if zbus::fdo::DBusProxy::new(&conn).await?.name_has_owner(name).await? {
            transcriber_client::proxy(&conn).await?.reload_config().await?;
        }
        zbus::Result::Ok(())
    };
    if let Err(e) = reloaded.await {
        eprintln!("transcriber: saved, but the running daemon could not be told: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terms_are_removed_whatever_their_case() {
        let mut terms = vec!["AccuDose".to_string(), "Safehous".into()];
        assert_eq!(without(&mut terms, &["accudose".into(), "Nope".into()]), ["Nope"]);
        assert_eq!(terms, ["Safehous"]);
    }
}
