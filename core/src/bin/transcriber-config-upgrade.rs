//! Reads a `config.json` from stdin and prints it in the current format, the
//! same way the daemon would read it. A current file comes out unchanged,
//! unknown keys included. Fails, printing nothing, on anything the daemon
//! couldn't load. Used by the home-manager module's merge script.

use anyhow::Result;
use std::io::Read;

fn upgrade(text: &str) -> Result<String> {
    let (cfg, upgraded) = transcriber_core::config::parse(text)?;
    Ok(if upgraded { serde_json::to_string_pretty(&cfg)? } else { text.to_string() })
}

fn main() -> Result<()> {
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text)?;
    print!("{}", upgrade(&text)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::upgrade;

    #[test]
    fn only_old_or_broken_files_are_not_passed_through() {
        let current = r#"{"polish":{"min_words":9},"unknown":1}"#;
        assert_eq!(upgrade(current).unwrap(), current);
        assert!(upgrade(r#"{"vocabulary":["AccuDose"]}"#).unwrap().contains(r#""terms""#));
        assert!(upgrade(r#"{"polish":"on"}"#).is_err());
        assert!(upgrade("{ oops").is_err());
    }
}
