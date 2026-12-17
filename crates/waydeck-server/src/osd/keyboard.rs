//! Virtual on-screen keyboard layout and key definitions for the Waydeck OSD.
//!
//! Keys are defined with Linux evdev scancodes (`KEY_*` from `input-event-codes.h`) so
//! the compositor can inject them straight into the isolated `wl_seat` keyboard.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    /// Regular character / symbol key.
    Char,
    /// Toggle Shift layer.
    Shift,
    /// Backspace / delete previous character.
    Backspace,
    /// Return / newline.
    Enter,
    /// Space bar.
    Space,
    /// Escape.
    Esc,
    /// Tab.
    Tab,
}

#[derive(Debug, Clone, Copy)]
pub struct KeyDef {
    /// Label shown in the unshifted layer.
    pub label: &'static str,
    /// Optional label shown when Shift is active.
    pub shifted: Option<&'static str>,
    /// Linux evdev scancode (0 for pure modifier toggles).
    pub evdev: u16,
    /// Relative width unit (standard key = 1.0).
    pub width: f32,
    pub kind: KeyKind,
}

const fn char_key(label: &'static str, shifted: Option<&'static str>, evdev: u16) -> KeyDef {
    KeyDef {
        label,
        shifted,
        evdev,
        width: 1.0,
        kind: KeyKind::Char,
    }
}

const fn wide_key(label: &'static str, evdev: u16, width: f32, kind: KeyKind) -> KeyDef {
    KeyDef {
        label,
        shifted: None,
        evdev,
        width,
        kind,
    }
}

const KEY_ESC: u16 = 1;
const KEY_1: u16 = 2;
const KEY_0: u16 = 11;
const KEY_MINUS: u16 = 12;
const KEY_EQUAL: u16 = 13;
const KEY_BACKSPACE: u16 = 14;
const KEY_TAB: u16 = 15;
const KEY_Q: u16 = 16;
const KEY_W: u16 = 17;
const KEY_E: u16 = 18;
const KEY_R: u16 = 19;
const KEY_T: u16 = 20;
const KEY_Y: u16 = 21;
const KEY_U: u16 = 22;
const KEY_I: u16 = 23;
const KEY_O: u16 = 24;
const KEY_P: u16 = 25;
const KEY_LEFTBRACE: u16 = 26;
const KEY_RIGHTBRACE: u16 = 27;
const KEY_ENTER: u16 = 28;
const KEY_A: u16 = 30;
const KEY_S: u16 = 31;
const KEY_D: u16 = 32;
const KEY_F: u16 = 33;
const KEY_G: u16 = 34;
const KEY_H: u16 = 35;
const KEY_J: u16 = 36;
const KEY_K: u16 = 37;
const KEY_L: u16 = 38;
const KEY_SEMICOLON: u16 = 39;
const KEY_APOSTROPHE: u16 = 40;
const KEY_LEFTSHIFT: u16 = 42;
const KEY_BACKSLASH: u16 = 43;
const KEY_Z: u16 = 44;
const KEY_X: u16 = 45;
const KEY_C: u16 = 46;
const KEY_V: u16 = 47;
const KEY_B: u16 = 48;
const KEY_N: u16 = 49;
const KEY_M: u16 = 50;
const KEY_COMMA: u16 = 51;
const KEY_DOT: u16 = 52;
const KEY_SLASH: u16 = 53;
const KEY_SPACE: u16 = 57;

pub const KEY_LEFTSHIFT_EVDEV: u16 = KEY_LEFTSHIFT;

/// Rows of keys (top to bottom). Row widths are normalized to the available panel width.
pub const ROWS: &[&[KeyDef]] = &[
    &[
        wide_key("Esc", KEY_ESC, 1.35, KeyKind::Esc),
        char_key("1", Some("!"), KEY_1),
        char_key("2", Some("@"), KEY_1 + 1),
        char_key("3", Some("#"), KEY_1 + 2),
        char_key("4", Some("$"), KEY_1 + 3),
        char_key("5", Some("%"), KEY_1 + 4),
        char_key("6", Some("^"), KEY_1 + 5),
        char_key("7", Some("&"), KEY_1 + 6),
        char_key("8", Some("*"), KEY_1 + 7),
        char_key("9", Some("("), KEY_1 + 8),
        char_key("0", Some(")"), KEY_0),
        char_key("-", Some("_"), KEY_MINUS),
        char_key("=", Some("+"), KEY_EQUAL),
        wide_key("Backspace", KEY_BACKSPACE, 1.85, KeyKind::Backspace),
    ],
    &[
        wide_key("Tab", KEY_TAB, 1.35, KeyKind::Tab),
        char_key("q", Some("Q"), KEY_Q),
        char_key("w", Some("W"), KEY_W),
        char_key("e", Some("E"), KEY_E),
        char_key("r", Some("R"), KEY_R),
        char_key("t", Some("T"), KEY_T),
        char_key("y", Some("Y"), KEY_Y),
        char_key("u", Some("U"), KEY_U),
        char_key("i", Some("I"), KEY_I),
        char_key("o", Some("O"), KEY_O),
        char_key("p", Some("P"), KEY_P),
        char_key("[", Some("{"), KEY_LEFTBRACE),
        char_key("]", Some("}"), KEY_RIGHTBRACE),
        char_key("\\", Some("|"), KEY_BACKSLASH),
    ],
    &[
        wide_key("Enter", KEY_ENTER, 1.9, KeyKind::Enter),
        char_key("a", Some("A"), KEY_A),
        char_key("s", Some("S"), KEY_S),
        char_key("d", Some("D"), KEY_D),
        char_key("f", Some("F"), KEY_F),
        char_key("g", Some("G"), KEY_G),
        char_key("h", Some("H"), KEY_H),
        char_key("j", Some("J"), KEY_J),
        char_key("k", Some("K"), KEY_K),
        char_key("l", Some("L"), KEY_L),
        char_key(";", Some(":"), KEY_SEMICOLON),
        char_key("'", Some("\""), KEY_APOSTROPHE),
    ],
    &[
        wide_key("Shift", KEY_LEFTSHIFT, 2.05, KeyKind::Shift),
        char_key("z", Some("Z"), KEY_Z),
        char_key("x", Some("X"), KEY_X),
        char_key("c", Some("C"), KEY_C),
        char_key("v", Some("V"), KEY_V),
        char_key("b", Some("B"), KEY_B),
        char_key("n", Some("N"), KEY_N),
        char_key("m", Some("M"), KEY_M),
        char_key(",", Some("<"), KEY_COMMA),
        char_key(".", Some(">"), KEY_DOT),
        char_key("/", Some("?"), KEY_SLASH),
        wide_key("Shift", KEY_LEFTSHIFT, 2.05, KeyKind::Shift),
    ],
    &[wide_key("Space", KEY_SPACE, 12.0, KeyKind::Space)],
];

pub fn key_total() -> usize {
    ROWS.iter().map(|r| r.len()).sum()
}

/// Flattens all rows into a lookup table (same order as the keyboard hit-test regions).
pub fn flat_keys() -> Vec<KeyDef> {
    ROWS.iter().flat_map(|r| r.iter().copied()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_table_is_consistent() {
        let keys = flat_keys();
        assert_eq!(keys.len(), key_total());
        // Letters map to standard Linux evdev codes.
        let a = keys.iter().find(|k| k.label == "a").unwrap();
        assert_eq!(a.evdev, KEY_A);
        let shift = keys.iter().find(|k| k.kind == KeyKind::Shift).unwrap();
        assert_eq!(shift.evdev, KEY_LEFTSHIFT);
        let space = keys.iter().find(|k| k.kind == KeyKind::Space).unwrap();
        assert_eq!(space.evdev, KEY_SPACE);
        // Every character key carries a shifted label.
        for k in &keys {
            if k.kind == KeyKind::Char {
                assert!(k.shifted.is_some(), "{} missing shifted label", k.label);
            }
        }
    }
}
