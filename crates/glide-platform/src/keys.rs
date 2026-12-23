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
    pub const NUMERIC_PAD: u64 = 0x0020_0000;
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
pub const KEY_ESCAPE: u16 = 0x35;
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

/// Flags a physical keyboard sets by itself for this key. System shortcuts such
/// as ctrl+arrow (change Space) are not recognised without them.
pub fn implicit_flags(code: u16) -> u64 {
    match code {
        0x7B..=0x7E => flags::FN | flags::NUMERIC_PAD, // arrows
        0x72..=0x75 | 0x77 | 0x79 => flags::FN,        // help, home, page up/down, end, ⌦
        0x60..=0x65 | 0x67 | 0x6D | 0x6F | 0x76 | 0x78 | 0x7A => flags::FN, // F1–F12
        _ => 0,
    }
}

/// Character a key name stands for. These keys move with the keyboard layout,
/// so their ANSI keycode is only a fallback: on AZERTY, the ANSI "a" is "q" and
/// cmd+a would quit the app.
fn layout_char(name: &str) -> Option<char> {
    let mut chars = name.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return (!c.is_whitespace() && !"⇥⌫⌦↩←→↑↓".contains(c)).then_some(c);
    }
    Some(match name {
        "equal" | "equals" => '=',
        "plus" => '+',
        "minus" | "hyphen" => '-',
        "rightbracket" | "right_bracket" => ']',
        "leftbracket" | "left_bracket" => '[',
        "quote" | "apostrophe" => '\'',
        "semicolon" => ';',
        "backslash" => '\\',
        "comma" => ',',
        "slash" => '/',
        "period" | "dot" => '.',
        "grave" | "backtick" => '`',
        _ => return None,
    })
}

/// A non-modifier key of a chord.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key {
    /// Virtual keycode on an ANSI keyboard.
    pub ansi: Option<u16>,
    /// The character wanted, for keys whose place depends on the layout.
    pub ch: Option<char>,
}

/// Where a layout puts a character.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyStroke {
    pub code: u16,
    /// Extra modifiers needed to get the character (e.g. shift for "." on AZERTY).
    pub flags: u64,
}

impl Key {
    /// Find the key to press given the current layout (`lookup`).
    pub fn resolve(
        &self,
        chord_flags: u64,
        lookup: impl Fn(char) -> Option<KeyStroke>,
    ) -> Option<KeyStroke> {
        let ansi = self.ansi.map(|code| KeyStroke { code, flags: 0 });
        let Some(ch) = self.ch else { return ansi };
        // Digit shortcuts go by the digit row even where digits need shift
        // (AZERTY): cmd+1 is cmd plus the first key of the row.
        if ch.is_ascii_digit() && chord_flags & !flags::SHIFT != 0 {
            return ansi;
        }
        lookup(ch).or(ansi)
    }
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
        "f13" => 0x69,
        "f14" => 0x6B,
        "f15" => 0x71,
        "f16" => 0x6A,
        "f17" => 0x40,
        "f18" => 0x4F,
        "f19" => 0x50,
        "f20" => 0x5A,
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
    pub keys: Vec<Key>,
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
            } else {
                let key = Key {
                    ansi: keycode(&name),
                    ch: layout_char(&name),
                };
                if key.ansi.is_none() && key.ch.is_none() {
                    return Err(format!("unknown key `{part}`"));
                }
                chord.keys.push(key);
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

/// Letters and digits in lower case: what apps leave alone when they rewrite
/// text as it comes in (capitals, curly quotes).
fn letters(s: &str) -> impl Iterator<Item = char> + '_ {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
}

/// Whether every chunk of `text` reached a field now holding `value`, but not
/// in order. Safari sometimes swaps two neighbours.
pub fn out_of_order(text: &str, value: &str) -> bool {
    let norm = |s: &str| letters(s).collect::<String>();
    let have = norm(value);
    let want = norm(text);
    have.len() >= want.len()
        && !have.contains(&want)
        && chunk_text(text).iter().all(|p| match p {
            TextPiece::Unicode(u) => have.contains(&norm(&String::from_utf16_lossy(u))),
            TextPiece::Key(_) => true,
        })
}

/// The chunk of `text` that never reached a field now holding `value`, if
/// exactly one is missing, and where it belongs (in UTF-16 units of `value`).
/// Only `letters` are compared.
pub fn missing_chunk(text: &str, value: &str) -> Option<(String, usize)> {
    let norm = |s: &str| letters(s).collect::<String>();
    let have = norm(value);
    if have.contains(&norm(text)) {
        return None;
    }
    let chunks: Vec<String> = chunk_text(text)
        .into_iter()
        .map(|p| match p {
            TextPiece::Unicode(u) => String::from_utf16_lossy(&u),
            // Only there to keep the place of the key.
            TextPiece::Key(_) => "\n".into(),
        })
        .collect();
    let normed: Vec<String> = chunks.iter().map(|c| norm(c)).collect();
    let (i, start) = (0..chunks.len())
        .filter(|&i| !normed[i].is_empty())
        .find_map(|i| {
            let rest = normed[..i].concat() + &normed[i + 1..].concat();
            (!rest.is_empty())
                .then(|| have.find(&rest))
                .flatten()
                .map(|at| (i, at))
        })?;

    // The gap comes after this many letters of `value`…
    let before = chunks[..i].concat();
    let after = chunks[i + 1..].concat();
    let count = have[..start].chars().count() + letters(&before).count();
    let chars: Vec<char> = value.chars().collect();
    let mut seen = 0;
    let mut at = 0;
    while seen < count && at < chars.len() {
        seen += letters(&chars[at].to_string()).count();
        at += 1;
    }
    // …and what is neither letter nor digit is shared between both sides.
    let is_other = |c: &char| !c.is_alphanumeric();
    if letters(&before).next().is_some() {
        let n = before.chars().rev().take_while(is_other).count();
        at += chars[at..]
            .iter()
            .take(n)
            .take_while(|c| is_other(c))
            .count();
    } else {
        at += chars[at..].iter().take_while(|c| is_other(c)).count();
        let n = after.chars().take_while(is_other).count();
        at -= chars[..at]
            .iter()
            .rev()
            .take(n)
            .take_while(|c| is_other(c))
            .count();
    }
    let offset = chars[..at].iter().map(|c| c.len_utf16()).sum();
    Some((chunks[i].clone(), offset))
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

    fn codes(c: &Chord) -> Vec<Option<u16>> {
        c.keys.iter().map(|k| k.ansi).collect()
    }

    #[test]
    fn chords() {
        let c = parse_chord(&s(&["cmd", "shift", "t"])).unwrap();
        assert_eq!(codes(&c), vec![Some(0x11)]);
        assert_eq!(c.flags(), flags::COMMAND | flags::SHIFT);

        let c = parse_chord(&s(&["Command+T"])).unwrap();
        assert_eq!(codes(&c), vec![Some(0x11)]);
        assert_eq!(c.modifiers, vec![CMD]);

        let c = parse_chord(&s(&["ctrl", "alt", "Delete"])).unwrap();
        assert_eq!(c.flags(), flags::CONTROL | flags::OPTION);
        assert_eq!(codes(&c), vec![Some(0x33)]);

        let c = parse_chord(&s(&["cmd", "+"])).unwrap();
        assert_eq!(codes(&c), vec![Some(0x18)]);

        let c = parse_chord(&s(&["shift", "shift"])).unwrap();
        assert_eq!(c.modifiers, vec![SHIFT]);
        assert!(c.keys.is_empty());

        assert!(parse_chord(&s(&["cmd", "banana"])).is_err());
        assert!(parse_chord(&[]).is_err());
    }

    /// The few AZERTY keys the tests need.
    fn azerty(c: char) -> Option<KeyStroke> {
        let key = |code, flags| Some(KeyStroke { code, flags });
        match c {
            'a' => key(0x0C, 0),
            'q' => key(0x00, 0),
            'w' => key(0x06, 0),
            '1' => key(0x12, flags::SHIFT),
            '.' => key(0x2B, flags::SHIFT),
            _ => None,
        }
    }

    #[test]
    fn letters_follow_the_keyboard_layout() {
        let stroke = |keys: &[&str]| {
            let c = parse_chord(&s(keys)).unwrap();
            c.keys[0].resolve(c.flags(), azerty).unwrap()
        };
        let plain = |code| KeyStroke { code, flags: 0 };
        // Select all must not become quit.
        assert_eq!(stroke(&["cmd", "a"]), plain(0x0C));
        assert_eq!(stroke(&["cmd", "w"]), plain(0x06));
        assert_eq!(stroke(&["cmd", "1"]), plain(0x12));
        assert_eq!(stroke(&["1"]).flags, flags::SHIFT);
        assert_eq!(stroke(&["cmd", "period"]).flags, flags::SHIFT);
        // Not layout dependent.
        assert_eq!(stroke(&["cmd", "left"]), plain(0x7B));
        assert_eq!(stroke(&["return"]), plain(KEY_RETURN));
    }

    #[test]
    fn arrows_carry_the_flags_of_a_real_keyboard() {
        assert_eq!(implicit_flags(0x7B), flags::FN | flags::NUMERIC_PAD);
        assert_eq!(implicit_flags(0x7A), flags::FN);
        assert_eq!(implicit_flags(0x00), 0);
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
    fn a_lost_chunk_is_found() {
        // Whichever chunk is lost, putting it back where told restores the text.
        for text in [
            "Le vif zéphyr jubile sur les kumquats du clown gracieux. ".repeat(20),
            "« Bonjour ! » 😀 … l'été, 12 345 € (TTC) -- fin.\nPuis une autre ligne, plus longue."
                .to_string(),
        ] {
            let pieces = chunk_text(&text);
            let units = |p: &TextPiece| match p {
                TextPiece::Unicode(u) => u.clone(),
                TextPiece::Key(_) => vec![10],
            };
            for lost in 0..pieces.len() {
                let chunk = String::from_utf16(&units(&pieces[lost])).unwrap();
                if !chunk.contains(char::is_alphanumeric) {
                    continue;
                }
                let rest = [&pieces[..lost], &pieces[lost + 1..]].concat();
                let mut got: Vec<u16> = "Avant 😀. ".encode_utf16().collect();
                got.extend(rest.iter().flat_map(units));
                got.extend(" Après.".encode_utf16());
                let (found, at) = missing_chunk(&text, &String::from_utf16(&got).unwrap())
                    .unwrap_or_else(|| panic!("chunk {lost} not noticed"));
                got.splice(at..at, found.encode_utf16());
                let repaired = String::from_utf16(&got).unwrap();
                assert_eq!(repaired, format!("Avant 😀. {text} Après."), "chunk {lost}");
            }
        }
        // Seen in Safari: two neighbours swapped.
        let text = "Le vif zéphyr jubile sur les kumquats du clown gracieux. ".repeat(20);
        let chars: Vec<char> = text.chars().collect();
        let swapped: String = [&chars[..40], &chars[60..80], &chars[40..60], &chars[80..]]
            .concat()
            .into_iter()
            .collect();
        assert!(out_of_order(&text, &swapped));
        assert!(!out_of_order(&text, &text) && !out_of_order(&text, "autre chose"));
        // Complete, whatever the app did to case and punctuation.
        let text = "Le vif zéphyr jubile. Le clown gracieux aussi.";
        let rewritten = text.to_uppercase().replace('.', " …");
        assert_eq!(
            missing_chunk(text, &format!("avant {rewritten} après")),
            None
        );
        // Not comparable (an editor that only exposes part of its text).
        assert_eq!(missing_chunk(text, "autre chose"), None);
        assert_eq!(missing_chunk("un texte de vingt caractères", ""), None);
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
