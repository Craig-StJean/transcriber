//! Turning the daemon's JSON into something to read.

use anyhow::{Context, Result};
use chrono::{Local, TimeZone};
use serde_json::Value;
use std::io::{IsTerminal, Write};
use transcriber_core::text::truncate;

/// Write to standard output; leave quietly when nobody reads it any more, as
/// in `transcriber history | head -1`.
pub fn print(s: &str) {
    let mut out = std::io::stdout().lock();
    if out.write_all(s.as_bytes()).and_then(|()| out.flush()).is_err() {
        std::process::exit(0);
    }
}

fn rows(json: &str) -> Result<Vec<Value>> {
    serde_json::from_str(json).context("could not understand the daemon's answer")
}

fn text<'a>(row: &'a Value, key: &str) -> &'a str {
    row[key].as_str().unwrap_or_default()
}

/// Left-aligned columns, the last one as long as it likes.
pub fn table(rows: &[Vec<String>]) -> String {
    let width = |col: usize| rows.iter().filter_map(|r| r.get(col)).map(|c| c.chars().count()).max().unwrap_or(0);
    let mut out = String::new();
    for row in rows {
        let mut line = String::new();
        for (i, cell) in row.iter().enumerate() {
            line.push_str(cell);
            if i + 1 < row.len() {
                line.extend(std::iter::repeat_n(' ', width(i) - cell.chars().count() + 2));
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

pub fn history(json: &str) -> Result<String> {
    // Shortened only for people; scripts get the whole text.
    let max = if std::io::stdout().is_terminal() { 90 } else { usize::MAX };
    let rows = rows(json)?;
    if rows.is_empty() {
        return Ok("Nothing found\n".into());
    }
    Ok(table(&rows.iter().map(|r| history_row(r, max)).collect::<Vec<_>>()))
}

fn history_row(row: &Value, max: usize) -> Vec<String> {
    let when = row["timestamp"].as_i64().and_then(|t| Local.timestamp_opt(t, 0).single());
    let status = text(row, "status");
    let said = text(row, "text").split_whitespace().collect::<Vec<_>>().join(" ");
    let note = match (status, text(row, "error")) {
        ("ok", _)   => String::new(),
        (s, "")     => format!("[{s}] "),
        (s, reason) => format!("[{s}: {reason}] "),
    };
    vec![
        row["id"].to_string(),
        when.map(|t| t.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default(),
        truncate(&format!("{note}{said}"), max),
    ]
}

/// The table, and whether every service works.
pub fn connections(json: &str) -> Result<(String, bool)> {
    let rows = rows(json)?;
    if rows.is_empty() {
        return Ok(("No service is set up\n".into(), false));
    }
    let ok = |r: &Value| r["ok"] == true;
    let lines: Vec<Vec<String>> = rows
        .iter()
        .map(|r| {
            let mark = if ok(r) { "ok" } else { "FAILED" };
            vec![text(r, "name").to_string(), mark.into(), text(r, "detail").to_string()]
        })
        .collect();
    Ok((table(&lines), rows.iter().all(ok)))
}

/// 147951465 → "148 MB", as Hugging Face counts.
pub fn size(bytes: u64) -> String {
    let mb = bytes as f64 / 1e6;
    if mb >= 1000.0 { format!("{:.1} GB", mb / 1000.0) } else { format!("{mb:.0} MB") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_line_up() {
        let rows = [vec!["1".into(), "é".into(), "x".into()], vec!["10".into(), "abc".into(), String::new()]];
        assert_eq!(table(&rows), "1   é    x\n10  abc\n");
    }

    #[test]
    fn history_rows() {
        let row = |j: &str, max| history_row(&serde_json::from_str(j).unwrap(), max)[2].clone();
        assert_eq!(row(r#"{"id":1,"status":"ok","text":"one\n two"}"#, 90), "one two");
        assert_eq!(row(r#"{"id":1,"status":"ok","text":"one two"}"#, 3), "one…");
        assert_eq!(row(r#"{"id":1,"status":"failed","text":"","error":"Groq: 401"}"#, 90), "[failed: Groq: 401]");
        assert_eq!(row(r#"{"id":1,"status":"cancelled","text":"","error":null}"#, 90), "[cancelled]");
        assert_eq!(history("[]").unwrap(), "Nothing found\n");
        assert!(history("oops").is_err());
    }

    #[test]
    fn one_broken_service_fails_the_test() {
        let (table, ok) = connections(
            r#"[{"name":"Groq","ok":true,"detail":"key works"},{"name":"X","ok":false,"detail":"no key"}]"#,
        )
        .unwrap();
        assert_eq!(table, "Groq  ok      key works\nX     FAILED  no key\n");
        assert!(!ok);
        assert!(!connections("[]").unwrap().1);
    }

    #[test]
    fn sizes() {
        assert_eq!(size(147_951_465), "148 MB");
        assert_eq!(size(3_095_033_483), "3.1 GB");
    }
}
