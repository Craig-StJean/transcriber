//! Rules for getting text into a window, shared by the overlay and mirrored
//! by the GNOME extension (`extension/delivery.js`; keep the two in step).

/// Window classes that paste with Ctrl+Shift+V. Lowercase: compositors report
/// classes in whatever case the app chose ("org.gnome.Ptyxis").
const SHIFT_PASTE_APPS: &[&str] = &[
    "alacritty", "com.mitchellh.ghostty", "deepin-terminal", "dev.warp.warp", "foot", "footclient", "ghostty",
    "gnome-terminal", "gnome-terminal-server", "guake", "io.elementary.terminal", "kgx", "kitty", "konsole",
    "lxterminal", "mate-terminal", "org.gnome.console", "org.gnome.ptyxis", "org.gnome.terminal", "org.kde.konsole",
    "org.wezfurlong.wezterm", "st-256color", "tabby", "terminator", "tilda", "tilix", "urxvt", "wezterm",
    "xfce4-terminal", "xterm", "yakuake",
    // Editors with a built-in terminal, where Ctrl+V doesn't reach the shell
    // but Ctrl+Shift+V pastes in both.
    "antigravity", "code", "cursor", "dev.zed.zed", "vscodium", "windsurf", "zed",
];

/// Whether `app` (a window class / app id) pastes with Ctrl+Shift+V. `extra`
/// is the user's own list and may use `*` wildcards.
pub fn needs_shift_paste(app: &str, extra: &[String]) -> bool {
    let app = app.to_lowercase();
    SHIFT_PASTE_APPS.contains(&app.as_str()) || extra.iter().any(|p| app_matches(p, &app))
}

/// Case-insensitive match where `*` stands for any run of characters.
pub fn app_matches(pattern: &str, app: &str) -> bool {
    fn go(p: &[char], s: &[char]) -> bool {
        match p.split_first() {
            None              => s.is_empty(),
            Some(('*', rest)) => (0..=s.len()).any(|i| go(rest, &s[i..])),
            Some((c, rest))   => s.first() == Some(c) && go(rest, &s[1..]),
        }
    }
    let lower = |s: &str| s.trim().to_lowercase().chars().collect::<Vec<_>>();
    let pattern = lower(pattern);
    !pattern.is_empty() && go(&pattern, &lower(app))
}

/// Text as it should be typed: with newlines flattened to spaces unless the
/// user opted in to sending them as Enter.
pub fn typeable(text: &str, newlines: bool) -> String {
    if newlines {
        return text.replace("\r\n", "\n");
    }
    let mut out = String::with_capacity(text.len());
    for (i, line) in text.lines().map(str::trim).filter(|l| !l.is_empty()).enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(line);
    }
    // A chunk of a live transcript may start or end with the space that
    // separates it from its neighbour.
    if text.starts_with(' ') && !out.is_empty() {
        out.insert(0, ' ');
    }
    if text.ends_with(' ') && !out.is_empty() {
        out.push(' ');
    }
    out
}

/// What is left to type of a cumulative transcript.
#[derive(Debug, PartialEq, Eq)]
pub enum Remaining<'a> {
    Nothing,
    Type(&'a str),
    /// The text no longer extends what was typed; it can't be corrected by
    /// typing more.
    Mismatch,
}

pub fn remaining<'a>(typed: &str, full: &'a str) -> Remaining<'a> {
    match full.strip_prefix(typed) {
        Some("")   => Remaining::Nothing,
        Some(rest) => Remaining::Type(rest),
        None       => Remaining::Mismatch,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminals_match_in_any_case() {
        assert!(needs_shift_paste("org.gnome.Ptyxis", &[]));
        assert!(needs_shift_paste("Alacritty", &[]));
        assert!(!needs_shift_paste("firefox", &[]));
        assert!(needs_shift_paste("MyTerm-2", &["myterm*".into()]));
    }

    #[test]
    fn wildcards() {
        assert!(app_matches("*term*", "WezTerm-gui"));
        assert!(app_matches("firefox", "Firefox"));
        assert!(!app_matches("fire", "firefox"));
        assert!(!app_matches("", "firefox"));
    }

    #[test]
    fn newlines_are_not_typed_as_enter() {
        assert_eq!(typeable("one\n\ntwo\n", false), "one two");
        assert_eq!(typeable("one\ntwo", true), "one\ntwo");
        assert_eq!(typeable(" next words", false), " next words");
        assert_eq!(typeable("\n", false), "");
    }

    #[test]
    fn only_the_new_part_is_typed() {
        assert_eq!(remaining("ab", "abc"), Remaining::Type("c"));
        assert_eq!(remaining("ab", "ab"), Remaining::Nothing);
        assert_eq!(remaining("ab", "xb"), Remaining::Mismatch);
    }
}
