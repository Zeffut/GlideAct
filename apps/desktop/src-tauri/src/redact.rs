//! Card numbers, security codes and phone numbers the user dictates end up in
//! the log: what they said, what was typed, what the screen shows. They are
//! masked before a line is written.

use std::io::{self, Write};

/// Digits in a row (spaces, dots or dashes between them allowed) from which a
/// number is masked: card, phone and account numbers, not prices or counts.
const LONG_NUMBER: usize = 8;

/// Words after which a short number is a secret code.
const CODE_WORDS: &[&str] = &[
    "cvv",
    "cvc",
    "cryptogramme",
    "code de sécurité",
    "security code",
    "code secret",
    "code pin",
    "pin",
    "mot de passe",
    "password",
];

/// How far after one of [`CODE_WORDS`] the code may come.
const CODE_REACH: usize = 40;

const MASK: char = '•';

/// `line` with its secrets masked. The first word (the time stamp) is kept.
pub fn redact(line: &str) -> String {
    let start = line.find(' ').map_or(0, |i| i + 1);
    let (stamp, rest) = line.split_at(start);
    // What the agent would keep out of the model's sight, as tags: a card
    // number said in pieces, a password after "mot de passe".
    let rest = without_numbers(&glide_core::vault::Vault::default().conceal(rest));
    let mut chars: Vec<char> = rest.chars().collect();
    mask_long_numbers(&mut chars);
    mask_codes(&mut chars);
    mask_typed_digits(&mut chars);
    let chars = without_emails(&chars);
    let mut out = String::with_capacity(line.len());
    out.push_str(stamp);
    out.extend(chars);
    out
}

/// "jane.doe@example.com" → "[email]": an account chooser or a sign-in
/// page puts the user's address in the screen listing.
fn without_emails(chars: &[char]) -> Vec<char> {
    let local = |c: char| c.is_alphanumeric() || "._%+-".contains(c);
    let domain = |c: char| c.is_alphanumeric() || ".-".contains(c);
    let mut out = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '@' {
            let mut start = i;
            while start > 0 && local(chars[start - 1]) {
                start -= 1;
            }
            let mut end = i + 1;
            while end < chars.len() && domain(chars[end]) {
                end += 1;
            }
            // Leave out a trailing dot: the end of a sentence.
            while end > i + 1 && chars[end - 1] == '.' {
                end -= 1;
            }
            let host: String = chars[i + 1..end].iter().collect();
            let dotted = host.split('.').filter(|p| !p.is_empty()).count() >= 2;
            if start < i && dotted {
                out.truncate(out.len() - (i - start));
                out.extend("[email]".chars());
                i = end;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// "[secret:carte-1]" → "[secret:carte]": the number would mean nothing in
/// the log, the agent numbers its own.
fn without_numbers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("[secret:") {
        let Some(end) = rest[i..].find(']').map(|e| i + e) else {
            break;
        };
        let tag = &rest[i..end];
        let kind = tag.rsplit_once('-').map_or(tag, |(k, n)| {
            if n.chars().all(|c| c.is_ascii_digit()) {
                k
            } else {
                tag
            }
        });
        out.push_str(&rest[..i]);
        out.push_str(kind);
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// Runs of digits with at most one separator between two digits.
fn digit_runs(chars: &[char]) -> Vec<(usize, usize, usize)> {
    let mut runs = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if !chars[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        let mut digits = 0;
        let mut end = i;
        while i < chars.len() {
            if chars[i].is_ascii_digit() {
                digits += 1;
                i += 1;
                end = i;
            } else if matches!(chars[i], ' ' | '\u{a0}' | '.' | '-')
                && chars.get(i + 1).is_some_and(char::is_ascii_digit)
            {
                i += 1;
            } else {
                break;
            }
        }
        // Part of a word or an id ("CELIO0308", "f260"): letters right before.
        let glued = start > 0 && chars[start - 1].is_alphabetic();
        runs.push((start, end, if glued { 0 } else { digits }));
    }
    runs
}

fn mask(chars: &mut [char], start: usize, end: usize) {
    for c in &mut chars[start..end] {
        if c.is_ascii_digit() {
            *c = MASK;
        }
    }
}

fn mask_long_numbers(chars: &mut [char]) {
    for (start, end, digits) in digit_runs(chars) {
        if digits >= LONG_NUMBER {
            mask(chars, start, end);
        }
    }
}

fn mask_codes(chars: &mut [char]) {
    let lower: String = chars.iter().flat_map(|c| c.to_lowercase()).collect();
    // Lowercasing keeps one char per char for the words looked for, but not
    // always elsewhere: positions are only trusted when the lengths agree.
    let lower: Vec<char> = lower.chars().collect();
    if lower.len() != chars.len() {
        return;
    }
    let runs = digit_runs(chars);
    for word in CODE_WORDS {
        let w: Vec<char> = word.chars().collect();
        let mut i = 0;
        while i + w.len() <= lower.len() {
            let at_word_start = i == 0 || !lower[i - 1].is_alphanumeric();
            let at_word_end = lower.get(i + w.len()).is_none_or(|c| !c.is_alphanumeric());
            if lower[i..i + w.len()] == w[..] && at_word_start && at_word_end {
                let after = i + w.len();
                if let Some(&(start, end, _)) = runs
                    .iter()
                    .find(|(s, _, _)| *s >= after && *s <= after + CODE_REACH)
                {
                    mask(chars, start, end);
                }
                i = after;
            } else {
                i += 1;
            }
        }
    }
}

/// What was typed, when it is only digits: `type "1231"`, `"text":"116"`.
fn mask_typed_digits(chars: &mut [char]) {
    let text: String = chars.iter().collect();
    for opener in ["type \"", "\"text\":\""] {
        let mut from = 0;
        while let Some(found) = text[from..].find(opener) {
            let start_byte = from + found + opener.len();
            let Some(len) = text[start_byte..].find('"') else {
                break;
            };
            let typed = &text[start_byte..start_byte + len];
            let digits = typed.chars().filter(char::is_ascii_digit).count();
            if digits >= 3
                && typed
                    .chars()
                    .all(|c| c.is_ascii_digit() || " /-.".contains(c))
            {
                let start = text[..start_byte].chars().count();
                let end = start + typed.chars().count();
                mask(chars, start, end);
            }
            from = start_byte + len;
        }
    }
}

/// Writes through `W`, each write redacted. The log formatter writes one
/// whole line at a time.
pub struct Redacting<W>(pub W);

impl<W: Write> Write for Redacting<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match std::str::from_utf8(buf) {
            Ok(text) => self.0.write_all(redact(text).as_bytes())?,
            Err(_) => self.0.write_all(buf)?,
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STAMP: &str = "2026-12-21T18:54:59.602Z ";

    fn r(s: &str) -> String {
        redact(&format!("{STAMP}{s}"))[STAMP.len()..].to_string()
    }

    #[test]
    fn emails_are_masked() {
        let line = "2026-12-21T21:29:49Z INFO click link \"Jane Doe jane.doe+x@mail.example.com\". Write to bob@test.org.";
        let out = redact(line);
        assert!(!out.contains("jane.doe"), "{out}");
        assert!(out.contains("Jane Doe [email]\""), "{out}");
        assert!(out.ends_with("Write to [email]."), "{out}");
        // Not addresses.
        assert_eq!(redact("t @x,y and a@b"), "t @x,y and a@b");
    }

    #[test]
    fn long_numbers_are_masked() {
        assert_eq!(
            r("heard: numéro de carte 12 34 56 78 90 12"),
            "heard: numéro de carte [secret:carte]"
        );
        assert_eq!(r("type \"0612345678\""), "type \"••••••••••\"");
        assert_eq!(r("téléphone 06.12.34.56.78"), "téléphone ••.••.••.••.••");
    }

    #[test]
    fn codes_after_their_name_are_masked() {
        assert_eq!(r("Et le CVV c'est 123."), "Et le CVV c'est [secret:code].");
        assert_eq!(
            r("[12] textfield \"Cryptogramme\" value=\"987\""),
            "[12] textfield \"Cryptogramme\" value=\"[secret:code]\""
        );
    }

    #[test]
    fn what_the_agent_hides_is_hidden_here_too() {
        assert_eq!(
            r("partial \"numéro de carte 12 34\""),
            "partial \"numéro de carte [secret:carte]\""
        );
        assert_eq!(
            r("heard: mon mot de passe c'est Soleil42"),
            "heard: mon mot de passe c'est [secret:mot-de-passe]"
        );
    }

    #[test]
    fn digits_typed_alone_are_masked() {
        assert_eq!(r("type \"1231\""), "type \"••••\"");
        assert_eq!(
            r("type_text {\"text\":\"116\"} → ok"),
            "type_text {\"text\":\"•••\"} → ok"
        );
        assert_eq!(r("type \"pantalon\""), "type \"pantalon\"");
    }

    #[test]
    fn ordinary_numbers_and_the_time_stamp_stay() {
        let plain = "done in 23 steps, 100464 ms: 2 articles, 65,98 €, livraison le 26 à 77700";
        assert_eq!(r(plain), plain);
        assert_eq!(
            r("@(735,550 30x20) step=12 model_ms=2602"),
            "@(735,550 30x20) step=12 model_ms=2602"
        );
        assert_eq!(r("commande CELIO03086024"), "commande CELIO03086024");
        assert!(redact(&format!("{STAMP}x")).starts_with(STAMP));
    }
}

/// Redact a whole log file: `GLIDE_REDACT_IN=… GLIDE_REDACT_OUT=… cargo test
/// redact_a_file -- --ignored`.
#[cfg(test)]
#[test]
#[ignore]
fn redact_a_file() {
    let input = std::env::var("GLIDE_REDACT_IN").expect("GLIDE_REDACT_IN");
    let output = std::env::var("GLIDE_REDACT_OUT").expect("GLIDE_REDACT_OUT");
    let text = std::fs::read_to_string(input).unwrap();
    let out: Vec<String> = text.lines().map(redact).collect();
    std::fs::write(output, out.join("\n") + "\n").unwrap();
}
