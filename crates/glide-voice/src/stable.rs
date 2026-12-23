//! The part of a sentence in progress that is safe to act on.
//!
//! Each [`VoiceEvent::Partial`](crate::VoiceEvent::Partial) transcribes the
//! whole utterance so far, and its last words are often cut or still guessed.
//! Words on which two transcriptions in a row agree rarely change after: they
//! are what an agent may start working on while the user goes on talking.

/// Turns successive partial transcripts into a growing stable prefix.
#[derive(Debug, Default, Clone)]
pub struct Stabilizer {
    last: Vec<String>,
    stable: usize,
}

/// Lowercase letters and digits only, so that "Safari," and "safari" agree.
fn key(word: &str) -> String {
    word.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

impl Stabilizer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Forget the utterance (a new one starts).
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Words found stable so far.
    pub fn stable_words(&self) -> usize {
        self.stable
    }

    /// Take the next partial transcript. Returns the stable prefix, in the
    /// words of this transcript, when it has grown; it never shrinks, even if a
    /// later transcript changes its mind (the final one settles that).
    pub fn push(&mut self, partial: &str) -> Option<String> {
        let words: Vec<String> = partial.split_whitespace().map(str::to_string).collect();
        let agreed = self
            .last
            .iter()
            .zip(&words)
            .take_while(|(a, b)| {
                let (a, b) = (key(a), key(b));
                !a.is_empty() && a == b
            })
            .count();
        self.last = words;
        if agreed <= self.stable {
            return None;
        }
        self.stable = agreed;
        let text = self.last[..agreed].join(" ");
        Some(text.trim_end_matches([',', ';', ':', '…']).to_string())
    }
}

/// Little words that do not end a request: "ouvre le", "va dans les".
const LEADING_ON: &[&str] = &[
    "le", "la", "les", "l", "un", "une", "des", "du", "de", "d", "au", "aux", "à", "a", "en",
    "dans", "sur", "sous", "pour", "par", "avec", "et", "ou", "puis", "mon", "ma", "mes", "ton",
    "ta", "tes", "son", "sa", "ses", "ce", "cette", "ces", "qui", "que", "qu", "the", "an", "to",
    "in", "on", "of", "for", "with", "and", "or", "then", "my", "your", "this", "that", "tu", "je",
    "j", "il", "i", "you",
];

/// Words that announce the request rather than make it: "tu peux", "je
/// voudrais", "tu peux me".
const ASKING: &[&str] = &[
    "peux", "peut", "pouvez", "pourrais", "pourrait", "pourriez", "veux", "voudrais", "voulez",
    "dois", "faut", "faudrait", "aimerais", "besoin", "estce", "me", "m", "te", "t", "can",
    "could", "would", "want", "need",
];

/// Words people say while they think of what comes next.
const HESITATIONS: &[&str] = &[
    "euh", "heu", "hum", "genre", "alors", "donc", "mais", "um", "uh",
];

/// A sentence cut short: it ends with a comma, a little word ("et", "de",
/// "sur") or a hesitation ("euh"). The user is likely to go on after a pause.
pub fn sounds_unfinished(text: &str) -> bool {
    let text = text.trim_end();
    if text.ends_with([',', ';', ':']) {
        return true;
    }
    let last = text.split_whitespace().last().map(key).unwrap_or_default();
    let last = last.as_str();
    LEADING_ON.contains(&last) || HESITATIONS.contains(&last) || ASKING.contains(&last)
}

/// Words of `stable` that make sense on their own: the little words it ends
/// with are dropped. Returns how many are left.
pub fn meaningful_words(stable: &str) -> usize {
    let words: Vec<String> = stable.split_whitespace().map(key).collect();
    let end = words
        .iter()
        .rposition(|w| {
            !w.is_empty() && !LEADING_ON.contains(&w.as_str()) && !ASKING.contains(&w.as_str())
        })
        .map_or(0, |i| i + 1);
    end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hears_a_sentence_cut_short() {
        for t in [
            "Va sur le Discord de Celeste SMP,",
            "Ouvre Safari et",
            "va sur le.",
            "Euh...",
            "Tu peux",
            "Est-ce que tu pourrais me",
        ] {
            assert!(sounds_unfinished(t), "{t}");
        }
        for t in ["Ouvre Safari.", "Ferme tous les onglets", ""] {
            assert!(!sounds_unfinished(t), "{t}");
        }
    }

    #[test]
    fn announcing_a_request_is_not_making_one() {
        assert_eq!(meaningful_words("Tu peux"), 0);
        assert_eq!(meaningful_words("Tu peux me"), 0);
        assert_eq!(meaningful_words("Ok je veux que tu"), 1);
        assert_eq!(meaningful_words("Tu peux ouvrir Safari"), 4);
    }

    #[test]
    fn waits_for_two_transcripts_to_agree() {
        let mut s = Stabilizer::new();
        assert_eq!(s.push("ouvre saf"), None);
        assert_eq!(s.push("Ouvre Safari et"), Some("Ouvre".into()));
        assert_eq!(
            s.push("Ouvre Safari, et va sur"),
            Some("Ouvre Safari, et".into())
        );
        assert_eq!(
            s.push("Ouvre Safari, et va sur YouTube"),
            Some("Ouvre Safari, et va sur".into())
        );
        assert_eq!(s.stable_words(), 5);
    }

    #[test]
    fn never_takes_words_back() {
        let mut s = Stabilizer::new();
        s.push("ouvre les notes");
        assert_eq!(s.push("ouvre les notes"), Some("ouvre les notes".into()));
        // Whisper changed its mind: nothing new is stable, nothing is retracted.
        assert_eq!(s.push("ouvre l'appli notes"), None);
        assert_eq!(s.stable_words(), 3);
        s.reset();
        assert_eq!(s.push("bonjour"), None);
    }

    #[test]
    fn little_words_at_the_end_do_not_count() {
        assert_eq!(meaningful_words("Ouvre le"), 1);
        assert_eq!(meaningful_words("Va dans les"), 1);
        assert_eq!(meaningful_words("Ouvre les notes et"), 3);
        assert_eq!(meaningful_words("Ouvre Safari"), 2);
        assert_eq!(meaningful_words("ouvre l'"), 1);
    }
}
