//! Secrets the user dictates (card numbers, security codes, expiry dates,
//! passwords) never reach the model, the history or the log. What the user
//! said gets a tag in their place, `[secret:carte-1]`; the model types the tag
//! with `type_text`, and the real value replaces it only when the keys are
//! sent. Values live in memory, for [`KEEP_FOR`] at most.

use std::collections::HashSet;
use std::time::{Duration, Instant};

/// How long a secret stays usable: long enough to finish a checkout.
pub const KEEP_FOR: Duration = Duration::from_secs(1800);

const TAG_OPEN: &str = "[secret:";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Card,
    Code,
    Expiry,
    Password,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Card => "carte",
            Kind::Code => "code",
            Kind::Expiry => "expiration",
            Kind::Password => "mot-de-passe",
        }
    }
}

struct Entry {
    label: String,
    kind: Kind,
    value: String,
    at: Instant,
}

#[derive(Default)]
pub struct Vault {
    entries: Vec<Entry>,
    /// Secrets the user agreed to type on a site: (label, site).
    approved: HashSet<(String, String)>,
    counter: u32,
}

impl std::fmt::Debug for Vault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Labels only: a value must never reach a log through `{:?}`.
        let labels: Vec<&str> = self.entries.iter().map(|e| e.label.as_str()).collect();
        f.debug_struct("Vault").field("labels", &labels).finish()
    }
}

/// Words before a card number.
const CARD_WORDS: &[&str] = &["carte", "card", "cb", "visa", "mastercard"];
/// Words before a security code.
const CODE_WORDS: &[&str] = &[
    "cvv",
    "cvc",
    "cryptogramme",
    "code de sécurité",
    "security code",
    "code secret",
    "code pin",
    "pin",
];
const EXPIRY_WORDS: &[&str] = &["expiration", "expire", "expiry", "validité"];
const PASSWORD_WORDS: &[&str] = &["mot de passe", "password", "mdp", "passcode"];
/// Said between "mot de passe" and the password itself.
const FILLER: &[&str] = &[
    "c'est", "c’est", "cest", "est", "is", ":", "=", "le", "mon", "my", "it's", "it’s",
];
/// Field names whose value is masked on the screen, whoever typed it.
const PAYMENT_FIELDS: &[&str] = &[
    "carte",
    "card",
    "cvv",
    "cvc",
    "crypto",
    "expiration",
    "expiry",
    "security code",
    "code de sécurité",
];

/// How far after its word a value may come.
const REACH: usize = 30;
/// Digits in a row that are a card number even without the word.
const CARD_DIGITS: usize = 12;

impl Vault {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn expire(&mut self) {
        self.entries.retain(|e| e.at.elapsed() < KEEP_FOR);
        let live: HashSet<&str> = self.entries.iter().map(|e| e.label.as_str()).collect();
        self.approved.retain(|(l, _)| live.contains(l.as_str()));
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.approved.clear();
    }

    /// What the user said, with the secrets in it put in the vault and
    /// replaced by their tags.
    pub fn conceal(&mut self, text: &str) -> String {
        self.expire();
        let mut chars: Vec<char> = text.chars().collect();
        // Keyword-led first: "code 1234" is a code, not part of a card number.
        for (words, kind) in [
            (CODE_WORDS, Kind::Code),
            (EXPIRY_WORDS, Kind::Expiry),
            (PASSWORD_WORDS, Kind::Password),
            (CARD_WORDS, Kind::Card),
        ] {
            while let Some((start, end, value)) = find_after(&chars, words, kind) {
                let tag = self.store(kind, value);
                chars.splice(start..end, tag.chars());
            }
        }
        // A long number on its own.
        while let Some((start, end, digits)) = digit_runs(&chars, " .-")
            .into_iter()
            .find(|r| r.2.len() >= CARD_DIGITS)
        {
            let tag = self.store(Kind::Card, digits);
            chars.splice(start..end, tag.chars());
        }
        chars.into_iter().collect()
    }

    /// Put `value` in the vault, or update the entry it continues (a number
    /// said in pieces, heard again as the sentence goes on). Returns its tag.
    fn store(&mut self, kind: Kind, value: String) -> String {
        let found = self.entries.iter_mut().rev().find(|e| {
            e.kind == kind
                && (e.value == value || (kind != Kind::Password && value.starts_with(&e.value)))
        });
        let label = match found {
            Some(e) => {
                e.value = value;
                e.at = Instant::now();
                e.label.clone()
            }
            None => {
                self.counter += 1;
                let label = format!("{}-{}", kind.name(), self.counter);
                self.entries.push(Entry {
                    label: label.clone(),
                    kind,
                    value,
                    at: Instant::now(),
                });
                label
            }
        };
        format!("{TAG_OPEN}{label}]")
    }

    /// Text about the screen with the vault's values replaced by their tags,
    /// and the values of payment fields masked whoever typed them.
    pub fn hide_on_screen(&mut self, text: &str) -> String {
        self.expire();
        let mut out: Vec<String> = Vec::new();
        for line in text.split('\n') {
            let mut chars: Vec<char> = line.chars().collect();
            for e in &self.entries {
                let tag: Vec<char> = format!("{TAG_OPEN}{}]", e.label).chars().collect();
                match e.kind {
                    Kind::Password => {
                        if e.value.chars().count() >= 4 {
                            chars = line_replace(&chars, &e.value, &tag);
                        }
                    }
                    _ if e.value.len() >= 6 => {
                        while let Some((s, end, _)) = digit_runs(&chars, " .-/")
                            .into_iter()
                            .find(|r| r.2.contains(&e.value))
                        {
                            chars.splice(s..end, tag.iter().copied());
                        }
                    }
                    // Short codes only where a field holds exactly them.
                    _ => {
                        for (s, end) in values(&chars) {
                            let digits: String = chars[s..end]
                                .iter()
                                .filter(|c| c.is_ascii_digit())
                                .collect();
                            if digits == e.value {
                                chars.splice(s..end, tag.iter().copied());
                                break;
                            }
                        }
                    }
                }
            }
            let lower = line.to_lowercase();
            if PAYMENT_FIELDS.iter().any(|w| lower.contains(w)) {
                for (s, end) in values(&chars) {
                    for i in s..end {
                        if chars[i].is_ascii_digit() && !in_tag(&chars, i) {
                            chars[i] = '•';
                        }
                    }
                }
            }
            out.push(chars.into_iter().collect());
        }
        out.join("\n")
    }

    /// Whether a payment field on this screen holds digits: then a
    /// screenshot would show them.
    pub fn shows_payment_details(screen: &str) -> bool {
        screen.split('\n').any(|line| {
            let lower = line.to_lowercase();
            PAYMENT_FIELDS.iter().any(|w| lower.contains(w))
                && values(&line.chars().collect::<Vec<_>>())
                    .iter()
                    .any(|&(s, e)| line.chars().skip(s).take(e - s).any(|c| c.is_ascii_digit()))
        })
    }

    /// The labels of the tags in `text`.
    pub fn tags_in(text: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut rest = text;
        while let Some(i) = rest.find(TAG_OPEN) {
            let after = &rest[i + TAG_OPEN.len()..];
            let Some(end) = after.find(']') else { break };
            out.push(after[..end].to_string());
            rest = &after[end..];
        }
        out
    }

    pub fn knows(&mut self, label: &str) -> bool {
        self.expire();
        self.entries.iter().any(|e| e.label == label)
    }

    /// `text` with each tag replaced by its value. `Err` names a tag the vault
    /// does not hold.
    pub fn reveal(&mut self, text: &str) -> Result<String, String> {
        self.expire();
        let mut out = text.to_string();
        for label in Self::tags_in(text) {
            let e = self
                .entries
                .iter()
                .find(|e| e.label == label)
                .ok_or_else(|| label.clone())?;
            out = out.replace(&format!("{TAG_OPEN}{label}]"), &e.value);
        }
        Ok(out)
    }

    pub fn approved(&self, label: &str, site: &str) -> bool {
        self.approved
            .contains(&(label.to_string(), site.to_string()))
    }

    pub fn approve(&mut self, label: &str, site: &str) {
        self.approved.insert((label.to_string(), site.to_string()));
    }
}

fn line_replace(chars: &[char], value: &str, tag: &[char]) -> Vec<char> {
    let line: String = chars.iter().collect();
    let tag: String = tag.iter().collect();
    line.replace(value, &tag).chars().collect()
}

/// Ranges inside `value="…"`.
fn values(chars: &[char]) -> Vec<(usize, usize)> {
    let opener: Vec<char> = "value=\"".chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i + opener.len() <= chars.len() {
        if chars[i..i + opener.len()] == opener[..] {
            let s = i + opener.len();
            let end = chars[s..]
                .iter()
                .position(|c| *c == '"')
                .map_or(chars.len(), |p| s + p);
            out.push((s, end));
            i = end;
        } else {
            i += 1;
        }
    }
    out
}

/// Runs of digits, at most one separator from `seps` between two digits,
/// not glued to a letter before. Returns (start, end, digits).
fn digit_runs(chars: &[char], seps: &str) -> Vec<(usize, usize, String)> {
    let mut runs = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if !chars[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        let mut digits = String::new();
        let mut end = i;
        while i < chars.len() {
            if chars[i].is_ascii_digit() {
                digits.push(chars[i]);
                i += 1;
                end = i;
            } else if seps.contains(chars[i]) && chars.get(i + 1).is_some_and(char::is_ascii_digit)
            {
                i += 1;
            } else {
                break;
            }
        }
        if start == 0 || !chars[start - 1].is_alphabetic() {
            runs.push((start, end, digits));
        }
    }
    runs
}

/// The first value of `kind` that comes after one of `words`: (start, end,
/// value). Tags already there are skipped.
fn find_after(chars: &[char], words: &[&str], kind: Kind) -> Option<(usize, usize, String)> {
    let lower: Vec<char> = chars.iter().flat_map(|c| c.to_lowercase()).collect();
    if lower.len() != chars.len() {
        return None;
    }
    let seps = match kind {
        Kind::Expiry => " .-/",
        _ => " .-",
    };
    for word in words {
        let w: Vec<char> = word.chars().collect();
        let mut i = 0;
        while i + w.len() <= lower.len() {
            let starts = i == 0 || !lower[i - 1].is_alphanumeric();
            let ends = lower.get(i + w.len()).is_none_or(|c| !c.is_alphanumeric());
            if !(lower[i..i + w.len()] == w[..] && starts && ends) {
                i += 1;
                continue;
            }
            let after = i + w.len();
            i = after;
            if kind == Kind::Password {
                if let Some(found) = password_after(chars, after) {
                    return Some(found);
                }
                continue;
            }
            let run = digit_runs(chars, seps)
                .into_iter()
                .find(|(s, _, _)| *s >= after && *s <= after + REACH);
            let Some((s, end, digits)) = run else {
                continue;
            };
            if in_tag(chars, s) {
                continue;
            }
            let fits = match kind {
                Kind::Code => (3..=4).contains(&digits.len()),
                Kind::Expiry => (3..=6).contains(&digits.len()),
                Kind::Card => digits.len() >= 4,
                Kind::Password => false,
            };
            if fits {
                return Some((s, end, digits));
            }
        }
    }
    None
}

/// The word after "mot de passe (c'est)".
fn password_after(chars: &[char], from: usize) -> Option<(usize, usize, String)> {
    let mut i = from;
    loop {
        while chars.get(i).is_some_and(|c| c.is_whitespace() || *c == ':') {
            i += 1;
        }
        let start = i;
        while chars.get(i).is_some_and(|c| !c.is_whitespace()) {
            i += 1;
        }
        if start == i {
            return None;
        }
        let word: String = chars[start..i].iter().collect();
        if FILLER.contains(&word.to_lowercase().as_str()) {
            continue;
        }
        if word.starts_with(TAG_OPEN) {
            return None;
        }
        // The sentence's full stop is not part of it.
        let trimmed = word.trim_end_matches(['.', ',', '!', '?']);
        if trimmed.is_empty() {
            return None;
        }
        return Some((start, start + trimmed.chars().count(), trimmed.to_string()));
    }
}

fn in_tag(chars: &[char], at: usize) -> bool {
    let before: String = chars[..at].iter().collect();
    before
        .rfind(TAG_OPEN)
        .is_some_and(|open| !before[open..].contains(']'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dictated_card_never_shows() {
        let mut v = Vault::default();
        let said = v.conceal(
            "Alors numéro de carte 12 34 56 78 90 12 34 56, la date d'expiration c'est 12-31 et le CVV c'est 123.",
        );
        assert_eq!(
            said,
            "Alors numéro de carte [secret:carte-3], la date d'expiration c'est [secret:expiration-2] et le CVV c'est [secret:code-1]."
        );
        assert_eq!(v.reveal("[secret:carte-3]").unwrap(), "1234567890123456");
        assert_eq!(v.reveal("[secret:expiration-2]").unwrap(), "1231");
        assert_eq!(v.reveal("[secret:code-1]").unwrap(), "123");
        assert!(!format!("{v:?}").contains("1234"));
    }

    #[test]
    fn a_number_said_in_pieces_keeps_its_tag() {
        let mut v = Vault::default();
        assert_eq!(
            v.conceal("numéro de carte 12 34"),
            "numéro de carte [secret:carte-1]"
        );
        assert_eq!(
            v.conceal("numéro de carte 12 34 56 78"),
            "numéro de carte [secret:carte-1]"
        );
        assert_eq!(v.reveal("[secret:carte-1]").unwrap(), "12345678");
    }

    #[test]
    fn passwords_and_long_numbers_alone() {
        let mut v = Vault::default();
        assert_eq!(
            v.conceal("mon mot de passe c'est Soleil42!"),
            "mon mot de passe c'est [secret:mot-de-passe-1]!"
        );
        assert_eq!(v.reveal("[secret:mot-de-passe-1]").unwrap(), "Soleil42");
        assert_eq!(
            v.conceal("tape 4111 1111 1111 1111"),
            "tape [secret:carte-2]"
        );
    }

    #[test]
    fn ordinary_words_stay() {
        let mut v = Vault::default();
        for s in [
            "Nom sur la carte, c'est le mien.",
            "mets-en 2, le total fait 65,98 €",
            "téléphone 06 12 34 56 78",
            "va sur la carte de la page 3",
        ] {
            assert_eq!(v.conceal(s), s);
        }
        assert!(v.is_empty());
    }

    #[test]
    fn the_screen_shows_tags_not_values() {
        let mut v = Vault::default();
        v.conceal("carte 1234 5678 9012 3456 et cvv 123");
        let screen = "[4] textfield \"Numéro de carte\" value=\"1234 5678 9012 3456\"\n\
                      [5] textfield \"Code\" value=\"123\"\n\
                      [6] statictext \"123 avis\"\n\
                      [7] textfield \"Date d'expiration\" value=\"09/29\"";
        assert_eq!(
            v.hide_on_screen(screen),
            "[4] textfield \"Numéro de carte\" value=\"[secret:carte-2]\"\n\
             [5] textfield \"Code\" value=\"[secret:code-1]\"\n\
             [6] statictext \"123 avis\"\n\
             [7] textfield \"Date d'expiration\" value=\"••/••\""
        );
    }

    #[test]
    fn filled_payment_fields_are_noticed() {
        assert!(Vault::shows_payment_details(
            "[3] button \"Payer\"\n[4] textfield \"Numéro de la carte\" value=\"4111 1111\""
        ));
        assert!(!Vault::shows_payment_details(
            "[4] textfield \"Numéro de la carte\" value=\"\"\n[5] statictext \"Carte 2 sur 3\""
        ));
    }

    #[test]
    fn unknown_tags_are_refused() {
        let mut v = Vault::default();
        assert_eq!(v.reveal("[secret:carte-9]"), Err("carte-9".into()));
        assert_eq!(
            Vault::tags_in("a [secret:x-1] b [secret:y-2]"),
            vec!["x-1", "y-2"]
        );
    }
}
