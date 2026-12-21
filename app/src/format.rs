//! Turning values into words. No widgets.

use transcriber_core::event::Outcome;

pub fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Age of a Unix timestamp: "5 min ago". Empty if the time is unknown.
pub fn age(ts: i64, now: i64) -> String {
    if ts <= 0 {
        return String::new();
    }
    match now - ts {
        ..60          => "Just now".into(),
        s @ ..3600    => format!("{} min ago", s / 60),
        s @ ..86_400  => format!("{} hr ago", s / 3600),
        s             => format!("{} ago", plural((s / 86_400) as usize, "day", "days")),
    }
}

/// "6.3 s", "2 min 05 s".
pub fn duration(ms: i64) -> String {
    let secs = ms as f64 / 1000.0;
    if secs < 59.95 {
        return format!("{secs:.1} s");
    }
    let secs = secs.round() as i64;
    format!("{} min {:02} s", secs / 60, secs % 60)
}

/// A readable name for a window class: "com.mitchellh.ghostty" → "Ghostty".
pub fn app_name(class: &str) -> String {
    let class = class.trim();
    // Only reverse-DNS ids have a name at the end; "gimp-2.10" does not.
    let last = if class.split('.').count() >= 3 { class.rsplit('.').next().unwrap_or(class) } else { class };
    let mut chars = last.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None    => String::new(),
    }
}

/// How a text reached its window, as reported by the front end.
pub fn delivery(outcome: &str) -> Option<&'static str> {
    Some(match Outcome::parse(outcome)? {
        Outcome::Pasted => "Pasted",
        Outcome::Typed  => "Typed",
        Outcome::Copied => "Copied",
        Outcome::Failed => "Not delivered",
    })
}

/// "a", "a and b", "a, b and c".
pub fn join_and(items: &[&str]) -> String {
    match items {
        []               => String::new(),
        [one]            => (*one).to_string(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

/// `s` with a capital first letter, for errors that start a sentence.
pub fn sentence(s: &str) -> String {
    let mut chars = s.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

/// One line of text for a row title.
pub fn one_line(s: &str) -> String {
    transcriber_core::text::truncate(&s.split_whitespace().collect::<Vec<_>>().join(" "), 300)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages() {
        let now = 1_000_000;
        assert_eq!(age(0, now), "");
        assert_eq!(age(now + 50, now), "Just now", "a clock that went backwards");
        assert_eq!(age(now - 59, now), "Just now");
        assert_eq!(age(now - 60, now), "1 min ago");
        assert_eq!(age(now - 7200, now), "2 hr ago");
        assert_eq!(age(now - 86_400, now), "1 day ago");
        assert_eq!(age(now - 3 * 86_400, now), "3 days ago");
    }

    #[test]
    fn durations() {
        assert_eq!(duration(6310), "6.3 s");
        assert_eq!(duration(59_990), "1 min 00 s", "never \"60.0 s\"");
        assert_eq!(duration(125_000), "2 min 05 s");
    }

    #[test]
    fn app_names() {
        assert_eq!(app_name("com.mitchellh.ghostty"), "Ghostty");
        assert_eq!(app_name("firefox"), "Firefox");
        assert_eq!(app_name("gimp-2.10"), "Gimp-2.10");
        assert_eq!(app_name(""), "");
    }

    #[test]
    fn lists_and_outcomes() {
        assert_eq!(join_and(&["a", "b", "c"]), "a, b and c");
        assert_eq!(join_and(&["a"]), "a");
        assert_eq!(delivery("failed"), Some("Not delivered"));
        assert_eq!(delivery("beamed"), None);
        assert_eq!(one_line(" a\n\nb "), "a b");
        assert_eq!(sentence("no API key"), "No API key");
    }
}
