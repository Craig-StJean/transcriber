//! Keymaps that let a virtual keyboard type any text.
//!
//! Characters on a US keyboard keep their own key, because some apps look at
//! the key's position as well as the character it produces: anything at the
//! position of Escape can act as Escape. Other characters borrow a printable
//! key the same piece of text doesn't need.

use std::collections::HashMap;
use std::fmt::Write;

pub const SHIFT:   u32 = 1;
pub const CONTROL: u32 = 1 << 2;

/// Linux key code of V.
pub const KEY_V: u32 = 47;

/// Left Ctrl and left Shift, for where modifiers are keys like any other.
pub const KEY_CTRL:  u32 = 29;
pub const KEY_SHIFT: u32 = 42;

const KEY_ENTER: u32 = 28;
const KEY_TAB:   u32 = 15;
const KEY_SPACE: u32 = 57;

/// Rows of the US layout: first key code, unshifted, shifted.
const ROWS: &[(u32, &str, &str)] = &[
    (2,  "1234567890-=",  "!@#$%^&*()_+"),
    (16, "qwertyuiop[]",  "QWERTYUIOP{}"),
    (30, "asdfghjkl;'`",  "ASDFGHJKL:\"~"),
    (43, "\\zxcvbnm,./",  "|ZXCVBNM<>?"),
];

/// Key code and shift state on a US keyboard.
fn us_key(c: char) -> Option<(u32, bool)> {
    match c {
        '\n' => return Some((KEY_ENTER, false)),
        '\t' => return Some((KEY_TAB, false)),
        ' '  => return Some((KEY_SPACE, false)),
        _    => {}
    }
    ROWS.iter().find_map(|(first, plain, shifted)| {
        let at = |row: &str| row.chars().position(|r| r == c).map(|i| first + i as u32);
        at(plain).map(|k| (k, false)).or_else(|| at(shifted).map(|k| (k, true)))
    })
}

/// Printable keys and what a US layout has on them.
fn us_keys() -> impl Iterator<Item = (u32, char, char)> {
    ROWS.iter().flat_map(|(first, plain, shifted)| {
        plain.chars().zip(shifted.chars()).enumerate().map(move |(i, (p, s))| (first + i as u32, p, s))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stroke {
    pub key:   u32,
    pub shift: bool,
}

/// A run of text and the keymap it is typed with.
#[derive(Debug)]
pub struct Piece {
    pub keymap:  String,
    pub strokes: Vec<Stroke>,
}

/// Split `text` into as few pieces as one keymap each allows. Control
/// characters other than newline and tab are dropped.
pub fn pieces(text: &str) -> Vec<Piece> {
    let mut out = Vec::new();
    let mut strokes = Vec::new();
    // Keys used for their own character, and keys lent to another one.
    let mut own:  Vec<u32> = Vec::new();
    let mut lent: HashMap<char, u32> = HashMap::new();
    for c in text.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')) {
        loop {
            if let Some((key, shift)) = us_key(c) {
                if !lent.values().any(|k| *k == key) {
                    own.push(key);
                    strokes.push(Stroke { key, shift });
                    break;
                }
            } else if let Some(key) = lent.get(&c) {
                strokes.push(Stroke { key: *key, shift: false });
                break;
            } else if let Some((key, ..)) =
                us_keys().find(|(k, ..)| !own.contains(k) && !lent.values().any(|l| l == k))
            {
                lent.insert(c, key);
                strokes.push(Stroke { key, shift: false });
                break;
            }
            // No room left in this keymap.
            out.push(Piece { keymap: render(&lent), strokes: std::mem::take(&mut strokes) });
            own.clear();
            lent.clear();
        }
    }
    if !strokes.is_empty() {
        out.push(Piece { keymap: render(&lent), strokes });
    }
    out
}

/// The plain US layout.
pub fn us() -> String {
    render(&HashMap::new())
}

fn render(lent: &HashMap<char, u32>) -> String {
    let mut codes = String::new();
    let mut symbols = String::new();
    let mut key = |code: u32, syms: &str| {
        // XKB key codes are Linux ones plus 8.
        let xkb = code + 8;
        writeln!(codes, "<K{xkb}> = {xkb};").expect("writing to a string");
        writeln!(symbols, "key <K{xkb}> {{ [ {syms} ] }};").expect("writing to a string");
    };
    let sym = |c: char| format!("U{:04X}", c as u32);
    key(KEY_ENTER, "Return");
    key(KEY_TAB, "Tab");
    key(KEY_SPACE, "space");
    for (code, plain, shifted) in us_keys() {
        match lent.iter().find(|(_, k)| **k == code) {
            Some((c, _)) => key(code, &sym(*c)),
            None         => key(code, &format!("{}, {}", sym(plain), sym(shifted))),
        }
    }
    format!(
        "xkb_keymap {{\n\
         xkb_keycodes \"transcriber\" {{\nminimum = 8;\nmaximum = 255;\n{codes}}};\n\
         xkb_types \"transcriber\" {{ include \"complete\" }};\n\
         xkb_compatibility \"transcriber\" {{ include \"complete\" }};\n\
         xkb_symbols \"transcriber\" {{\n{symbols}}};\n\
         }};\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_line_up() {
        for (_, plain, shifted) in ROWS {
            assert_eq!(plain.chars().count(), shifted.chars().count());
        }
        assert_eq!(us_key('v'), Some((KEY_V, false)));
        assert_eq!(us_key('V'), Some((KEY_V, true)));
        assert_eq!(us_key('/'), Some((53, false)));
        assert_eq!(us_key('`'), Some((41, false)));
    }

    #[test]
    fn english_needs_one_keymap() {
        let all: String = (' '..='~').collect();
        let p = pieces(&all);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].strokes.len(), 95);
    }

    #[test]
    fn other_characters_borrow_unused_keys() {
        let p = pieces("1é1é");
        assert_eq!(p.len(), 1);
        let keys: Vec<u32> = p[0].strokes.iter().map(|s| s.key).collect();
        assert_eq!(keys, [2, 3, 2, 3]);
        assert!(p[0].keymap.contains("key <K11> { [ U00E9 ] };"));
    }

    #[test]
    fn a_borrowed_key_is_never_used_for_its_own_character() {
        // é takes the key of "1", which is then needed.
        let p = pieces("é1");
        assert_eq!(p.len(), 2);
        assert!(p[1].keymap.contains("key <K10> { [ U0031, U0021 ] };"));
    }

    #[test]
    fn many_characters_are_split_and_none_lost() {
        let text: String = ('а'..='я').chain('А'..='Я').chain('一'..='丿').collect();
        let p = pieces(&text);
        assert!(p.len() > 1);
        assert_eq!(p.iter().map(|p| p.strokes.len()).sum::<usize>(), text.chars().count());
        assert!(pieces("\u{7}").is_empty());
    }
}
