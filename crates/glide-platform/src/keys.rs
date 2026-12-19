//! Platform-independent keyboard helpers: key-name → macOS virtual keycode
//! table, chord parsing and text chunking. Pure functions, unit-tested on every
//! target; consumed by the macOS actuator.

/// Modifier flags (values of `CGEventFlags`).
pub mod flags {
    pub const SHIFT: u64 = 0x0002_0000;
    pub const CONTROL: u64 = 0x0004_0000;
    pub const OPTION: u64 = 0x0008_0000;
    pub const COMMAND: u64 = 0x0010_0000;
    pub const FN: u64 = 0x0080_0000;
}

/// A modifier key: its flag and its own virtual keycode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Modifier {
    pub flag: u64,
    pub keycode: u16,
}

pub const CMD: Modifier = Modifier {
    flag: flags::COMMAND,
    keycode: 0x37,
};
pub const SHIFT: Modifier = Modifier {
    flag: flags::SHIFT,
    keycode: 0x38,
};
pub const OPTION: Modifier = Modifier {
    flag: flags::OPTION,
    keycode: 0x3A,
};
pub const CONTROL: Modifier = Modifier {
    flag: flags::CONTROL,
    keycode: 0x3B,
};
pub const FN: Modifier = Modifier {
    flag: flags::FN,
    keycode: 0x3F,
};

pub const KEY_RETURN: u16 = 0x24;
pub const KEY_TAB: u16 = 0x30;

/// Parse a modifier name.
pub fn modifier(name: &str) -> Option<Modifier> {
    Some(match name {
        "cmd" | "command" | "meta" | "super" | "win" | "⌘" => CMD,
        "shift" | "⇧" => SHIFT,
        "option" | "opt" | "alt" | "⌥" => OPTION,
        "ctrl" | "control" | "⌃" => CONTROL,
        "fn" | "function" => FN,
        _ => return None,
    })
}

/// Virtual keycode (ANSI layout) of a non-modifier key name.
pub fn keycode(name: &str) -> Option<u16> {
    let code = match name {
        "a" => 0x00,
        "s" => 0x01,
        "d" => 0x02,
        "f" => 0x03,
        "h" => 0x04,
        "g" => 0x05,
        "z" => 0x06,
        "x" => 0x07,
        "c" => 0x08,
        "v" => 0x09,
        "b" => 0x0B,
        "q" => 0x0C,
        "w" => 0x0D,
        "e" => 0x0E,
        "r" => 0x0F,
        "y" => 0x10,
        "t" => 0x11,
        "1" => 0x12,
        "2" => 0x13,
        "3" => 0x14,
        "4" => 0x15,
        "6" => 0x16,
        "5" => 0x17,
        "=" | "equal" | "equals" | "plus" => 0x18,
        "9" => 0x19,
        "7" => 0x1A,
        "-" | "minus" | "hyphen" => 0x1B,
        "8" => 0x1C,
        "0" => 0x1D,
        "]" | "rightbracket" | "right_bracket" => 0x1E,
        "o" => 0x1F,
        "u" => 0x20,
        "[" | "leftbracket" | "left_bracket" => 0x21,
        "i" => 0x22,
        "p" => 0x23,
        "return" | "enter" | "ret" | "↩" => KEY_RETURN,
        "l" => 0x25,
        "j" => 0x26,
        "'" | "quote" | "apostrophe" => 0x27,
        "k" => 0x28,
        ";" | "semicolon" => 0x29,
        "\\" | "backslash" => 0x2A,
        "," | "comma" => 0x2B,
        "/" | "slash" => 0x2C,
        "n" => 0x2D,
        "m" => 0x2E,
        "." | "period" | "dot" => 0x2F,
        "tab" | "⇥" => KEY_TAB,
        "space" | " " | "spacebar" => 0x31,
        "`" | "grave" | "backtick" => 0x32,
        "backspace" | "delete" | "del" | "⌫" => 0x33,
        "escape" | "esc" => 0x35,
        "capslock" | "caps_lock" => 0x39,
        "keypad_enter" | "numpad_enter" => 0x4C,
        "volumeup" | "volume_up" => 0x48,
        "volumedown" | "volume_down" => 0x49,
        "mute" => 0x4A,
        "f1" => 0x7A,
        "f2" => 0x78,
        "f3" => 0x63,
        "f4" => 0x76,
        "f5" => 0x60,
        "f6" => 0x61,
        "f7" => 0x62,
        "f8" => 0x64,
        "f9" => 0x65,
        "f10" => 0x6D,
        "f11" => 0x67,
        "f12" => 0x6F,
        "help" | "insert" => 0x72,
        "home" => 0x73,
        "pageup" | "page_up" | "pgup" => 0x74,
        "forward_delete" | "forwarddelete" | "fwd_delete" | "⌦" => 0x75,
        "end" => 0x77,
        "pagedown" | "page_down" | "pgdn" => 0x79,
        "left" | "arrowleft" | "arrow_left" | "←" => 0x7B,
        "right" | "arrowright" | "arrow_right" | "→" => 0x7C,
        "down" | "arrowdown" | "arrow_down" | "↓" => 0x7D,
        "up" | "arrowup" | "arrow_up" | "↑" => 0x7E,
        _ => return None,
    };
    Some(code)
}

/// A parsed key chord.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chord {
    /// Modifiers in press order (deduplicated).
    pub modifiers: Vec<Modifier>,
    /// Non-modifier keys, pressed in order while modifiers are held. Empty when
    /// the chord is modifiers only (e.g. `["shift"]`), in which case the
    /// modifier keys themselves are tapped.
    pub keys: Vec<u16>,
}

impl Chord {
    /// Combined `CGEventFlags` of the chord's modifiers.
    pub fn flags(&self) -> u64 {
        self.modifiers.iter().fold(0, |acc, m| acc | m.flag)
    }
}

/// Parse key names such as `["cmd", "shift", "t"]`, `["Command+T"]` or
/// `["return"]`. Names are case-insensitive and may be joined with `+`.
pub fn parse_chord(keys: &[String]) -> Result<Chord, String> {
    let mut chord = Chord {
        modifiers: Vec::new(),
        keys: Vec::new(),
    };
    for raw in keys {
        // "+" alone is the plus key; otherwise split "cmd+t".
        let parts: Vec<&str> = if raw.trim() == "+" {
            vec!["plus"]
        } else {
            raw.split('+')
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .collect()
        };
        for part in parts {
            let name = part.to_lowercase();
            if let Some(m) = modifier(&name) {
                if !chord.modifiers.contains(&m) {
                    chord.modifiers.push(m);
                }
            } else if let Some(code) = keycode(&name) {
                chord.keys.push(code);
            } else {
                return Err(format!("unknown key `{part}`"));
            }
        }
    }
    if chord.modifiers.is_empty() && chord.keys.is_empty() {
        return Err("empty key chord".into());
    }
    Ok(chord)
}

/// A unit of text input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextPiece {
    /// UTF-16 code units to inject with one unicode keyboard event.
    Unicode(Vec<u16>),
    /// A key press (newline → Return, tab → Tab).
    Key(u16),
}

/// Maximum UTF-16 units per unicode keyboard event. macOS silently truncates
/// longer strings (the documented limit is 20).
pub const MAX_UNITS_PER_EVENT: usize = 20;

/// Split text into unicode chunks of at most `MAX_UNITS_PER_EVENT` UTF-16
/// units, never splitting a character (surrogate pairs stay together), and
/// turning `\n` / `\r\n` into Return and `\t` into Tab key presses.
pub fn chunk_text(text: &str) -> Vec<TextPiece> {
    let mut out = Vec::new();
    let mut cur: Vec<u16> = Vec::with_capacity(MAX_UNITS_PER_EVENT);
    let flush = |cur: &mut Vec<u16>, out: &mut Vec<TextPiece>| {
        if !cur.is_empty() {
            out.push(TextPiece::Unicode(std::mem::take(cur)));
        }
    };
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                flush(&mut cur, &mut out);
                out.push(TextPiece::Key(KEY_RETURN));
            }
            '\n' => {
                flush(&mut cur, &mut out);
                out.push(TextPiece::Key(KEY_RETURN));
            }
            '\t' => {
                flush(&mut cur, &mut out);
                out.push(TextPiece::Key(KEY_TAB));
            }
            _ => {
                let mut buf = [0u16; 2];
                let units = ch.encode_utf16(&mut buf);
                if cur.len() + units.len() > MAX_UNITS_PER_EVENT {
                    flush(&mut cur, &mut out);
                }
                cur.extend_from_slice(units);
            }
        }
    }
    flush(&mut cur, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn keycodes() {
        assert_eq!(keycode("a"), Some(0x00));
        assert_eq!(keycode("return"), Some(0x24));
        assert_eq!(keycode("enter"), Some(0x24));
        assert_eq!(keycode("escape"), Some(0x35));
        assert_eq!(keycode("backspace"), Some(0x33));
        assert_eq!(keycode("forward_delete"), Some(0x75));
        assert_eq!(keycode("f12"), Some(0x6F));
        assert_eq!(keycode("up"), Some(0x7E));
        assert_eq!(keycode("["), Some(0x21));
        assert_eq!(keycode("nope"), None);
        // Every letter and digit is mapped, with no duplicates among them.
        let mut seen = std::collections::HashSet::new();
        for c in ('a'..='z').chain('0'..='9') {
            let code = keycode(&c.to_string()).unwrap_or_else(|| panic!("{c} unmapped"));
            assert!(seen.insert(code), "{c} duplicates another keycode");
        }
    }

    #[test]
    fn chords() {
        let c = parse_chord(&s(&["cmd", "shift", "t"])).unwrap();
        assert_eq!(c.keys, vec![0x11]);
        assert_eq!(c.flags(), flags::COMMAND | flags::SHIFT);

        let c = parse_chord(&s(&["Command+T"])).unwrap();
        assert_eq!(c.keys, vec![0x11]);
        assert_eq!(c.modifiers, vec![CMD]);

        let c = parse_chord(&s(&["ctrl", "alt", "Delete"])).unwrap();
        assert_eq!(c.flags(), flags::CONTROL | flags::OPTION);
        assert_eq!(c.keys, vec![0x33]);

        let c = parse_chord(&s(&["cmd", "+"])).unwrap();
        assert_eq!(c.keys, vec![0x18]);

        let c = parse_chord(&s(&["shift", "shift"])).unwrap();
        assert_eq!(c.modifiers, vec![SHIFT]);
        assert!(c.keys.is_empty());

        assert!(parse_chord(&s(&["cmd", "banana"])).is_err());
        assert!(parse_chord(&[]).is_err());
    }

    #[test]
    fn chunking_ascii() {
        let text = "a".repeat(45);
        let pieces = chunk_text(&text);
        let lens: Vec<usize> = pieces
            .iter()
            .map(|p| match p {
                TextPiece::Unicode(u) => u.len(),
                TextPiece::Key(_) => 0,
            })
            .collect();
        assert_eq!(lens, vec![20, 20, 5]);
    }

    #[test]
    fn chunking_keeps_surrogate_pairs() {
        // 19 ASCII + emoji (2 units) must not be split across events.
        let text = format!("{}😀b", "a".repeat(19));
        let pieces = chunk_text(&text);
        assert_eq!(pieces.len(), 2);
        match &pieces[1] {
            TextPiece::Unicode(u) => {
                assert_eq!(String::from_utf16(u).unwrap(), "😀b");
            }
            other => panic!("unexpected {other:?}"),
        }
        let joined: String = pieces
            .iter()
            .map(|p| match p {
                TextPiece::Unicode(u) => String::from_utf16(u).unwrap(),
                TextPiece::Key(_) => String::new(),
            })
            .collect();
        assert_eq!(joined, text);
    }

    #[test]
    fn chunking_newlines_and_tabs() {
        let pieces = chunk_text("hé\r\nça\tva\n");
        assert_eq!(
            pieces,
            vec![
                TextPiece::Unicode("hé".encode_utf16().collect()),
                TextPiece::Key(KEY_RETURN),
                TextPiece::Unicode("ça".encode_utf16().collect()),
                TextPiece::Key(KEY_TAB),
                TextPiece::Unicode("va".encode_utf16().collect()),
                TextPiece::Key(KEY_RETURN),
            ]
        );
        assert!(chunk_text("").is_empty());
    }
}
