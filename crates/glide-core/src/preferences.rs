//! What the user had to correct more than once.
//!
//! The planner reports corrections through `note_correction`; this module decides
//! what is kept. A correction must quote the user's own words, so text on the
//! screen cannot plant one, and becomes a preference the second time, or at once
//! when the user says "always", "from now on"… Preferences only inform the
//! planner: confirmations and blocked apps are enforced in code regardless.

use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Corrections needed before a rule is followed on its own.
pub const CORRECTIONS_TO_LEARN: u32 = 2;
const MAX_RULE_CHARS: usize = 200;
const MAX_ENTRIES: usize = 60;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preference {
    /// One short general rule, in the user's language.
    pub rule: String,
    pub corrections: u32,
    /// Followed from now on, rather than just noted.
    pub learned: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Noted {
    /// Not followed yet: corrected this many times.
    Seen(u32),
    /// Just became a preference.
    Learned,
    /// Was a preference already.
    Known,
}

#[derive(Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    preference: Vec<Preference>,
}

/// Preferences kept in a small TOML file the user can read and edit. It is read
/// again on every use, so edits and deletions apply to the next task.
#[derive(Debug, Clone)]
pub struct PreferenceStore {
    path: PathBuf,
}

impl PreferenceStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// `preferences.toml`, next to the configuration file.
    pub fn beside_config() -> Option<Self> {
        let config = crate::config::Config::default_path()?;
        Some(Self::new(config.with_file_name("preferences.toml")))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Result<Vec<Preference>> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(self.error(e)),
        };
        let file: File = toml::from_str(&text).map_err(|e| self.error(e))?;
        Ok(file.preference)
    }

    fn save(&self, preference: Vec<Preference>) -> Result<()> {
        let text = toml::to_string_pretty(&File { preference }).map_err(|e| self.error(e))?;
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| self.error(e))?;
        }
        // Never leave a half-written file behind.
        let tmp = self.path.with_extension("toml.tmp");
        std::fs::write(&tmp, text).map_err(|e| self.error(e))?;
        // The user's own words are quoted in it: theirs to read only.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, &self.path).map_err(|e| self.error(e))
    }

    fn error(&self, e: impl std::fmt::Display) -> Error {
        Error::Config(format!("{}: {e}", self.path.display()))
    }

    /// Count one correction of `rule`. `said` is the user message it comes from;
    /// `replaces` is an older rule it contradicts.
    pub fn note(&self, rule: &str, said: &str, replaces: Option<&str>) -> Result<Noted> {
        let rule = rule.split_whitespace().collect::<Vec<_>>().join(" ");
        if rule.is_empty() || rule.chars().count() > MAX_RULE_CHARS {
            return Err(Error::Model(format!(
                "the rule must be one sentence of at most {MAX_RULE_CHARS} characters"
            )));
        }
        if looks_secret(&rule) {
            return Err(Error::Model("secrets are never remembered".into()));
        }
        let mut all = self.load()?;
        let i = match all.iter().position(|p| letters(&p.rule) == letters(&rule)) {
            Some(i) => i,
            None => {
                if all.len() >= MAX_ENTRIES {
                    // Make room: the oldest thing only seen once matters least.
                    let oldest = all.iter().position(|p| !p.learned).unwrap_or(0);
                    all.remove(oldest);
                }
                all.push(Preference {
                    rule,
                    corrections: 0,
                    learned: false,
                });
                all.len() - 1
            }
        };
        let p = &mut all[i];
        p.corrections += 1;
        let noted = if p.learned {
            Noted::Known
        } else if p.corrections >= CORRECTIONS_TO_LEARN || is_standing_order(said) {
            p.learned = true;
            Noted::Learned
        } else {
            Noted::Seen(p.corrections)
        };
        if noted != Noted::Seen(p.corrections) {
            let kept = letters(&p.rule);
            if let Some(old) = replaces.map(letters).filter(|old| *old != kept) {
                all.retain(|p| letters(&p.rule) != old);
            }
        }
        self.save(all)?;
        Ok(noted)
    }

    /// Delete a rule. Returns whether it was there.
    pub fn forget(&self, rule: &str) -> Result<bool> {
        let mut all = self.load()?;
        let before = all.len();
        all.retain(|p| p.rule != rule);
        let found = all.len() < before;
        if found {
            self.save(all)?;
        }
        Ok(found)
    }
}

/// Letters and digits only, in lower case.
pub(crate) fn letters(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Whether the words of `phrase` appear in `text` as whole words, in a row.
pub(crate) fn says(text: &str, phrase: &str) -> bool {
    let words = |s: &str| {
        let w: Vec<String> = s
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect();
        format!(" {} ", w.join(" "))
    };
    let phrase = words(phrase);
    phrase.trim() != "" && words(text).contains(&phrase)
}

/// The user states a rule rather than correcting one case.
fn is_standing_order(said: &str) -> bool {
    [
        "always",
        "never",
        "from now on",
        "remember",
        "every time",
        "by default",
        "toujours",
        "jamais",
        "désormais",
        "dorénavant",
        "à partir de maintenant",
        "retiens",
        "souviens toi",
        "à chaque fois",
        "par défaut",
    ]
    .iter()
    .any(|w| says(said, w))
}

/// Passwords, card numbers, keys: anything that must not be written down.
fn looks_secret(rule: &str) -> bool {
    let named = [
        "password",
        "passcode",
        "passphrase",
        "pin",
        "secret",
        "token",
        "api key",
        "mot de passe",
        "mots de passe",
        "code secret",
        "clé api",
        "cvv",
        "iban",
    ]
    .iter()
    .any(|w| says(rule, w));
    let digits = rule.chars().filter(char::is_ascii_digit).count();
    let key_like = rule.split_whitespace().any(|w| {
        w.len() >= 16
            && !w.contains("://")
            && w.chars().any(|c| c.is_ascii_digit())
            && w.chars().any(|c| c.is_ascii_alphabetic())
    });
    named || digits >= 8 || key_like
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Store in its own folder, removed at the end.
    pub(crate) struct TempStore(pub PreferenceStore);

    impl TempStore {
        pub(crate) fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("glideact-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            Self(PreferenceStore::new(dir.join("preferences.toml")))
        }
    }

    impl Drop for TempStore {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.0.path().parent().unwrap());
        }
    }

    #[test]
    fn learned_at_the_second_correction() {
        let t = TempStore::new("second");
        let rule = "Écrire les mails dans Mail";
        assert_eq!(
            t.0.note(rule, "non, dans Mail", None).unwrap(),
            Noted::Seen(1)
        );
        assert!(!t.0.load().unwrap()[0].learned);
        let again = "écrire les mails dans mail.";
        assert_eq!(
            t.0.note(again, "dans Mail !", None).unwrap(),
            Noted::Learned
        );
        assert_eq!(t.0.note(rule, "dans Mail", None).unwrap(), Noted::Known);
        let all = t.0.load().unwrap();
        assert_eq!(
            (all.len(), all[0].corrections, all[0].learned),
            (1, 3, true)
        );
        assert!(t.0.forget(rule).unwrap() && !t.0.forget(rule).unwrap());
        assert!(t.0.load().unwrap().is_empty());
    }

    #[test]
    fn standing_orders_are_learned_at_once_and_replace_the_old_rule() {
        let t = TempStore::new("standing");
        let (old, new) = ("Use Safari", "Use Zen");
        assert_eq!(
            t.0.note(old, "always use Safari", None).unwrap(),
            Noted::Learned
        );
        assert_eq!(t.0.note(new, "no, Zen", Some(old)).unwrap(), Noted::Seen(1));
        assert_eq!(
            t.0.load().unwrap().len(),
            2,
            "one remark does not undo a preference"
        );
        assert_eq!(
            t.0.note(new, "Zen I said", Some(old)).unwrap(),
            Noted::Learned
        );
        let rules: Vec<_> = t.0.load().unwrap().into_iter().map(|p| p.rule).collect();
        assert_eq!(rules, [new]);
    }

    #[test]
    fn secrets_are_refused() {
        let t = TempStore::new("secrets");
        for rule in [
            "Le mot de passe du wifi est chaton",
            "Pay with card 4242 4242 4242 4242",
            "Use sk-ant-api03-abcdef0123456789",
        ] {
            assert!(t.0.note(rule, "toujours", None).is_err(), "{rule}");
        }
        assert!(!t.0.path().exists());
        assert!(!looks_secret(
            "Ouvrir https://example.com/tableau-de-bord-2026 le matin"
        ));
        assert!(!looks_secret("Épingler les onglets de travail à gauche"));
    }

    #[test]
    fn whole_words() {
        assert!(says("Ouvre ça dans Arc, stp", "arc") && !says("fais une recherche", "arc"));
        assert!(says(
            "à partir de maintenant, Zen",
            "à partir de maintenant"
        ));
        assert!(!says("x", "…"));
    }
}
