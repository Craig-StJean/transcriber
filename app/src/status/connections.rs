//! The replies to `TestConnections`, which sends a real request to every
//! provider in use.

use serde::Deserialize;

use crate::daemon::CallError;
use crate::format;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Outcome {
    pub name:   String,
    #[serde(default)]
    pub ok:     bool,
    #[serde(default)]
    pub detail: String,
}

fn failure(name: &str, detail: String) -> Vec<Outcome> {
    vec![Outcome { name: name.into(), ok: false, detail }]
}

/// Rows to show for a reply. Always at least one.
pub fn outcomes(reply: Result<String, CallError>) -> Vec<Outcome> {
    let json = match reply {
        Ok(json) => json,
        Err(e)   => return failure("The test didn't run", format::sentence(&e.to_string())),
    };
    match serde_json::from_str::<Vec<Outcome>>(&json) {
        Err(_) => failure("The test didn't run", "The background service sent an answer this version can't read".into()),
        Ok(list) if list.is_empty() => {
            vec![Outcome { name: "Nothing to test".into(), ok: true, detail: "No provider in use needs a connection".into() }]
        }
        Ok(mut list) => {
            for o in &mut list {
                o.detail = match (o.detail.as_str(), o.ok) {
                    ("", true)  => "Connected".into(),
                    ("", false) => "Failed".into(),
                    (why, _)    => format::sentence(why),
                };
            }
            list
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn there_is_always_something_to_show() {
        let list = outcomes(Ok(r#"[{"name":"Groq","ok":true,"detail":""},{"name":"X","ok":false,"detail":"401"}]"#.into()));
        assert_eq!(list[0].detail, "Connected");
        assert_eq!(list[1].detail, "401");
        assert_eq!(outcomes(Ok("[]".into())).len(), 1);
        assert!(!outcomes(Ok("?".into()))[0].ok);
        assert!(outcomes(Err(CallError::Absent))[0].detail.starts_with("The background"));
    }
}
