//! Small string helpers shared by every front end.

/// Truncate to at most `max` characters (not bytes), adding an ellipsis.
pub fn truncate(s: &str, max: usize) -> String {
    let s = s.trim();
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", s[..i].trim_end()),
        None         => s.to_string(),
    }
}

/// Join transcripts of consecutive audio segments with single spaces.
pub fn join_segments<S: AsRef<str>>(parts: &[S]) -> String {
    parts
        .iter()
        .map(|p| p.as_ref().trim())
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_counts_chars_not_bytes() {
        assert_eq!(truncate("ééééé", 3), "ééé…");
        assert_eq!(truncate("  hi ", 80), "hi");
    }

    #[test]
    fn joining_skips_silent_segments() {
        assert_eq!(join_segments(&["One. ", "", " Two."]), "One. Two.");
    }
}
