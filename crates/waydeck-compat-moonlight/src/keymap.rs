/// Convert Windows Virtual-Key (`VK_*`, sent by Moonlight over ENet input)
/// to Linux evdev scancode (`KEY_*` from `<linux/input-event-codes.h>`).
pub fn vk_to_evdev(vk: u16) -> Option<u16> {
    // Moonlight sends `0x8000 | vk` in some legacy cases; mask off high bit.
    let vk = vk & 0x00ff;
    let code = match vk {
        0x08 => 14,  // VK_BACK -> KEY_BACKSPACE
        0x09 => 15,  // VK_TAB -> KEY_TAB
        0x0C => 76,  // VK_CLEAR -> KEY_KP5
        0x0D => 28,  // VK_RETURN -> KEY_ENTER
        0x10 => 42,  // VK_SHIFT -> KEY_LEFTSHIFT
        0x11 => 29,  // VK_CONTROL -> KEY_LEFTCTRL
        0x12 => 56,  // VK_MENU -> KEY_LEFTALT
        0x13 => 119, // VK_PAUSE -> KEY_PAUSE
        0x14 => 58,  // VK_CAPITAL -> KEY_CAPSLOCK
        0x1B => 1,   // VK_ESCAPE -> KEY_ESC
        0x20 => 57,  // VK_SPACE -> KEY_SPACE
        0x21 => 104, // VK_PRIOR -> KEY_PAGEUP
        0x22 => 109, // VK_NEXT -> KEY_PAGEDOWN
        0x23 => 107, // VK_END -> KEY_END
        0x24 => 102, // VK_HOME -> KEY_HOME
        0x25 => 105, // VK_LEFT -> KEY_LEFT
        0x26 => 103, // VK_UP -> KEY_UP
        0x27 => 106, // VK_RIGHT -> KEY_RIGHT
        0x28 => 108, // VK_DOWN -> KEY_DOWN
        0x2C => 99,  // VK_SNAPSHOT -> KEY_SYSRQ
        0x2D => 110, // VK_INSERT -> KEY_INSERT
        0x2E => 111, // VK_DELETE -> KEY_DELETE

        // Top row digits 0..9
        0x30 => 11, // '0' -> KEY_0
        0x31 => 2,  // '1' -> KEY_1
        0x32 => 3,  // '2' -> KEY_2
        0x33 => 4,  // '3' -> KEY_3
        0x34 => 5,  // '4' -> KEY_4
        0x35 => 6,  // '5' -> KEY_5
        0x36 => 7,  // '6' -> KEY_6
        0x37 => 8,  // '7' -> KEY_7
        0x38 => 9,  // '8' -> KEY_8
        0x39 => 10, // '9' -> KEY_9

        // Letters A..Z
        0x41 => 30, // A
        0x42 => 48, // B
        0x43 => 46, // C
        0x44 => 32, // D
        0x45 => 18, // E
        0x46 => 33, // F
        0x47 => 34, // G
        0x48 => 35, // H
        0x49 => 23, // I
        0x4A => 36, // J
        0x4B => 37, // K
        0x4C => 38, // L
        0x4D => 50, // M
        0x4E => 49, // N
        0x4F => 24, // O
        0x50 => 25, // P
        0x51 => 16, // Q
        0x52 => 19, // R
        0x53 => 31, // S
        0x54 => 20, // T
        0x55 => 22, // U
        0x56 => 47, // V
        0x57 => 17, // W
        0x58 => 45, // X
        0x59 => 21, // Y
        0x5A => 44, // Z

        0x5B => 125, // VK_LWIN -> KEY_LEFTMETA
        0x5C => 126, // VK_RWIN -> KEY_RIGHTMETA
        0x5D => 127, // VK_APPS -> KEY_COMPOSE

        // Numpad
        0x60 => 82,  // NUMPAD0
        0x61 => 79,  // NUMPAD1
        0x62 => 80,  // NUMPAD2
        0x63 => 81,  // NUMPAD3
        0x64 => 75,  // NUMPAD4
        0x65 => 76,  // NUMPAD5
        0x66 => 77,  // NUMPAD6
        0x67 => 71,  // NUMPAD7
        0x68 => 72,  // NUMPAD8
        0x69 => 73,  // NUMPAD9
        0x6A => 55,  // MULTIPLY -> KEY_KPASTERISK
        0x6B => 78,  // ADD -> KEY_KPPLUS
        0x6C => 121, // VK_SEPARATOR -> KEY_KPCOMMA
        0x6D => 74,  // SUBTRACT -> KEY_KPMINUS
        0x6E => 83,  // DECIMAL -> KEY_KPDOT
        0x6F => 98,  // DIVIDE -> KEY_KPSLASH

        // Function keys F1..F12
        0x70 => 59, // F1
        0x71 => 60, // F2
        0x72 => 61, // F3
        0x73 => 62, // F4
        0x74 => 63, // F5
        0x75 => 64, // F6
        0x76 => 65, // F7
        0x77 => 66, // F8
        0x78 => 67, // F9
        0x79 => 68, // F10
        0x7A => 87,  // F11
        0x7B => 88,  // F12
        0x7C => 183, // F13
        0x7D => 184, // F14
        0x7E => 185, // F15
        0x7F => 186, // F16
        0x80 => 187, // F17
        0x81 => 188, // F18
        0x82 => 189, // F19
        0x83 => 190, // F20
        0x84 => 191, // F21
        0x85 => 192, // F22
        0x86 => 193, // F23
        0x87 => 194, // F24

        0x90 => 69,  // VK_NUMLOCK -> KEY_NUMLOCK
        0x91 => 70,  // VK_SCROLL -> KEY_SCROLLLOCK
        0xA0 => 42,  // VK_LSHIFT -> KEY_LEFTSHIFT
        0xA1 => 54,  // VK_RSHIFT -> KEY_RIGHTSHIFT
        0xA2 => 29,  // VK_LCONTROL -> KEY_LEFTCTRL
        0xA3 => 97,  // VK_RCONTROL -> KEY_RIGHTCTRL
        0xA4 => 56,  // VK_LMENU -> KEY_LEFTALT
        0xA5 => 100, // VK_RMENU -> KEY_RIGHTALT
        0xAD => 113, // VK_VOLUME_MUTE -> KEY_MUTE
        0xAE => 114, // VK_VOLUME_DOWN -> KEY_VOLUMEDOWN
        0xAF => 115, // VK_VOLUME_UP -> KEY_VOLUMEUP
        0xB0 => 163, // VK_MEDIA_NEXT_TRACK -> KEY_NEXTSONG
        0xB1 => 165, // VK_MEDIA_PREV_TRACK -> KEY_PREVIOUSSONG
        0xB2 => 166, // VK_MEDIA_STOP -> KEY_STOPCD
        0xB3 => 164, // VK_MEDIA_PLAY_PAUSE -> KEY_PLAYPAUSE

        // OEM punctuation (US ANSI layout)
        0xBA => 39, // ';' -> KEY_SEMICOLON
        0xBB => 13, // '=' -> KEY_EQUAL
        0xBC => 51, // ',' -> KEY_COMMA
        0xBD => 12, // '-' -> KEY_MINUS
        0xBE => 52, // '.' -> KEY_DOT
        0xBF => 53, // '/' -> KEY_SLASH
        0xC0 => 41, // '`' -> KEY_GRAVE
        0xDB => 26, // '[' -> KEY_LEFTBRACE
        0xDC => 43, // '\' -> KEY_BACKSLASH
        0xDD => 27, // ']' -> KEY_RIGHTBRACE
        0xDE => 40, // '\'' -> KEY_APOSTROPHE
        0xE2 => 86, // OEM_102 -> KEY_102ND

        _ => return None,
    };
    Some(code)
}

/// Maps printable ASCII characters (e.g. from Moonlight `UTF8_TEXT_EVENT` / mobile soft keyboards)
/// to `(evdev_code, needs_shift)` using standard US ANSI layout.
pub fn ascii_char_to_evdev(ch: char) -> Option<(u16, bool)> {
    let pair = match ch {
        'a'..='z' => (vk_to_evdev(0x41 + (ch as u16 - b'a' as u16))?, false),
        'A'..='Z' => (vk_to_evdev(0x41 + (ch as u16 - b'A' as u16))?, true),
        '0'..='9' => (vk_to_evdev(0x30 + (ch as u16 - b'0' as u16))?, false),
        ' ' => (57, false),
        '\n' | '\r' => (28, false),
        '\t' => (15, false),
        '-' => (12, false),
        '_' => (12, true),
        '=' => (13, false),
        '+' => (13, true),
        '[' => (26, false),
        '{' => (26, true),
        ']' => (27, false),
        '}' => (27, true),
        ';' => (39, false),
        ':' => (39, true),
        '\'' => (40, false),
        '"' => (40, true),
        '`' => (41, false),
        '~' => (41, true),
        '\\' => (43, false),
        '|' => (43, true),
        ',' => (51, false),
        '<' => (51, true),
        '.' => (52, false),
        '>' => (52, true),
        '/' => (53, false),
        '?' => (53, true),
        '!' => (2, true),
        '@' => (3, true),
        '#' => (4, true),
        '$' => (5, true),
        '%' => (6, true),
        '^' => (7, true),
        '&' => (8, true),
        '*' => (9, true),
        '(' => (10, true),
        ')' => (11, true),
        _ => return None,
    };
    Some(pair)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_standard_and_extended_vks() {
        assert_eq!(vk_to_evdev(0x8041), Some(30)); // 'A' with Moonlight high bit
        assert_eq!(vk_to_evdev(0xA0), Some(42));   // LShift
        assert_eq!(vk_to_evdev(0xA1), Some(54));   // RShift
        assert_eq!(vk_to_evdev(0x7C), Some(183));  // F13
        assert_eq!(vk_to_evdev(0xAD), Some(113));  // Volume Mute
    }

    #[test]
    fn maps_ascii_text_with_shift() {
        assert_eq!(ascii_char_to_evdev('w'), Some((17, false)));
        assert_eq!(ascii_char_to_evdev('W'), Some((17, true)));
        assert_eq!(ascii_char_to_evdev('!'), Some((2, true)));
        assert_eq!(ascii_char_to_evdev(' '), Some((57, false)));
    }
}
