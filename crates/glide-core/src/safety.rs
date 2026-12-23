//! Confirmation policy for irreversible actions.
//!
//! Two layers, cheapest first:
//! 1. deterministic rules (zero latency): blocked apps, destructive shortcuts,
//!    clicks on buttons labelled "Send", "Delete", "Pay"... in several languages;
//! 2. the fast judge (Jev), asked one yes/no question about the action in
//!    context. Runs only for UI-mutating actions the rules did not already flag.
//!
//! If the judge is unavailable or slow, the rules decide alone.

use crate::action::Action;
use crate::config::{FastConfig, SafetyConfig};
use crate::judge::{FastJudge, Question};
use crate::observation::{Observation, UiElement};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Confirm(String),
    Block(String),
}

/// Lower-case words that mark an irreversible button. Matched on word
/// boundaries against element names.
const RISKY_WORDS: &[&str] = &[
    // en
    "send",
    "delete",
    "remove",
    "erase",
    "pay",
    "purchase",
    "buy",
    "checkout",
    "publish",
    "post",
    "tweet",
    "transfer",
    "submit",
    "unsubscribe",
    "empty trash",
    "uninstall",
    "discard",
    "reset",
    "place order",
    "subscribe",
    "update",
    "sign",
    // fr
    "envoyer",
    "supprimer",
    "effacer",
    "payer",
    "acheter",
    "commander",
    "souscrire",
    "publier",
    "valider",
    "virement",
    "transférer",
    "désinstaller",
    "vider la corbeille",
    "réinitialiser",
    "mettre à jour",
    "s'abonner",
    "réserver",
    "signer",
    "confirmer",
    // es / de
    "enviar",
    "eliminar",
    "pagar",
    "comprar",
    "senden",
    "löschen",
    "bezahlen",
    "kaufen",
];

/// Words found in the label or placeholder of fields where Return sends what
/// was typed: chats, comments, posts.
const MESSAGE_FIELD_WORDS: &[&str] = &[
    "message",
    "send",
    "reply",
    "comment",
    "chat",
    "tweet",
    "envoyer",
    "répondre",
    "réponse",
    "commentaire",
    "discuter",
    "mensaje",
    "responder",
    "comentario",
    "nachricht",
    "antworten",
    "kommentar",
];

const RISKY_CHORDS: &[&[&str]] = &[
    &["cmd", "backspace"],
    &["cmd", "delete"],
    &["cmd", "shift", "backspace"],
    &["cmd", "shift", "delete"],
    &["cmd", "option", "backspace"],
    &["shift", "delete"],
];

pub(crate) fn contains_word(haystack: &str, word: &str) -> bool {
    let h = haystack.to_lowercase();
    h.match_indices(word).any(|(i, _)| {
        let before = h[..i].chars().next_back();
        let after = h[i + word.len()..].chars().next();
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

fn normalize_key(k: &str) -> String {
    match k.to_lowercase().as_str() {
        "command" | "meta" | "super" | "⌘" => "cmd".into(),
        "alt" | "opt" | "⌥" => "option".into(),
        "ctrl" | "control" | "⌃" => "ctrl".into(),
        other => other.to_string(),
    }
}

fn is_message_field(e: &UiElement) -> bool {
    matches!(e.role.as_str(), "textfield" | "textarea" | "combobox")
        && [e.name.as_deref(), e.description.as_deref()]
            .into_iter()
            .flatten()
            .any(|t| MESSAGE_FIELD_WORDS.iter().any(|w| contains_word(t, w)))
}

/// Zero-latency rule check. `focus` is the element that gets key presses.
/// What a web page writes on the box that tells people from programs.
const ROBOT_CHECKS: &[&str] = &[
    "pas un robot",
    "not a robot",
    "no soy un robot",
    "non sono un robot",
    "kein roboter",
    "não sou um robô",
    "you are human",
    "i am human",
    "êtes humain",
    "êtes un humain",
    "je suis humain",
    "captcha",
];

fn is_robot_check(e: &UiElement) -> bool {
    let text = [e.name.as_deref(), e.description.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    ROBOT_CHECKS.iter().any(|w| text.contains(w))
}

/// Whether the action answers a check that a person is there.
fn answers_robot_check(action: &Action, obs: &Observation, focus: Option<&UiElement>) -> bool {
    match action {
        Action::PressKeys { keys } => {
            let presses =
                |k: &String| matches!(k.to_lowercase().as_str(), "space" | "return" | "enter");
            keys.last().is_some_and(presses) && focus.is_some_and(is_robot_check)
        }
        _ => action.targets().iter().any(|t| match t {
            crate::action::Target::Element { element } => {
                obs.element(*element).is_some_and(is_robot_check)
            }
            crate::action::Target::Point { x, y } => {
                let at = crate::observation::Point { x: *x, y: *y };
                let mut under = obs.elements.iter().filter(|e| e.frame.contains(at));
                // The page around may bear the same words.
                under.any(|e| e.is_interactive() && is_robot_check(e))
            }
        }),
    }
}

/// A light click on what only holds a value: a box, a choice, a field, the
/// "+" and "−" of a quantity. The judge has nothing to say about it.
fn is_plain_control(action: &Action, obs: &Observation) -> bool {
    const STEPPERS: &[&str] = &[
        "augmenter",
        "diminuer",
        "increment",
        "decrement",
        "increase",
        "decrease",
        "plus",
        "moins",
        "minus",
    ];
    is_light_click(action, obs)
        && action.targets().iter().all(|t| match t {
            crate::action::Target::Element { element } => obs.element(*element).is_some_and(|e| {
                let name = e.name.as_deref().unwrap_or_default().trim().to_lowercase();
                matches!(
                    e.role.as_str(),
                    "radio" | "textfield" | "textarea" | "searchfield" | "combobox"
                ) || STEPPERS.contains(&name.as_str())
            }),
            _ => false,
        })
}

/// A plain click on a named element, with nothing in its name that commits to
/// anything: at worst a wrong page or box, one click away from undone.
pub(crate) fn is_light_click(action: &Action, obs: &Observation) -> bool {
    let Action::Click {
        target: crate::action::Target::Element { element },
        button: crate::action::MouseButton::Left,
        count: 0 | 1,
        with,
    } = action
    else {
        return false;
    };
    let e = obs.element(*element);
    let name = e.and_then(|e| e.name.as_deref());
    // "Payer le loyer" in a list of tasks: ticking it pays nothing.
    let ticks = e.is_some_and(|e| e.role == "checkbox");
    let committing = |n: &str| {
        let more = [
            "ok",
            "yes",
            "oui",
            "confirm",
            "confirmer",
            "valider",
            "call",
            "appeler",
        ];
        RISKY_WORDS.iter().chain(&more).any(|w| contains_word(n, w))
    };
    with.is_empty()
        && name.is_some_and(|n| !n.trim().is_empty() && (ticks || !committing(n)))
        && crate::purchase::of(action, obs, None).is_none()
}

/// What the user can still change by going on with their sentence: a light
/// click, words typed but not sent, a search, moving around with the keyboard.
pub(crate) fn is_reversible(action: &Action, obs: &Observation) -> bool {
    match action {
        Action::Click { .. } => is_light_click(action, obs),
        Action::TypeText {
            text,
            target,
            submit,
        } => {
            if !crate::vault::Vault::tags_in(text).is_empty() {
                return false;
            }
            if !submit && !text.contains(['\n', '\r']) {
                return true;
            }
            let field = match target {
                Some(crate::action::Target::Element { element }) => obs.element(*element),
                Some(_) => None,
                None => obs.focused(),
            };
            field.is_some_and(is_search_field) && !text.contains(['\n', '\r'])
        }
        Action::PressKeys { keys } => {
            let keys: Vec<String> = keys.iter().map(|k| normalize_key(k)).collect();
            let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
            matches!(
                keys[..],
                ["cmd", "t" | "l" | "f" | "n" | "c" | "a" | "[" | "]"]
                    | ["tab" | "up" | "down" | "left" | "right" | "pageup" | "pagedown"]
                    | ["shift", "tab"]
            )
        }
        _ => false,
    }
}

/// Return in it looks something up, and sends nothing to anyone.
fn is_search_field(e: &UiElement) -> bool {
    const WORDS: &[&str] = &["search", "rechercher", "recherche", "chercher", "find"];
    let named = || {
        [e.name.as_deref(), e.description.as_deref()]
            .into_iter()
            .flatten()
            .any(|t| WORDS.iter().any(|w| contains_word(t, w)))
    };
    e.role == "searchfield"
        || (matches!(e.role.as_str(), "textfield" | "combobox") && named() && !is_message_field(e))
}

pub fn rule_check(
    action: &Action,
    obs: &Observation,
    focus: Option<&UiElement>,
    cfg: &SafetyConfig,
) -> Verdict {
    if let Some(app) = &obs.app {
        let blocked = cfg.blocked_apps.iter().any(|b| {
            b.eq_ignore_ascii_case(&app.name) || app.bundle_id.as_deref().is_some_and(|id| id == b)
        });
        if blocked && action.mutates_ui() {
            return Verdict::Block(format!("{} is in the blocked apps list", app.name));
        }
    }
    if let Action::OpenApp { name } = action {
        if cfg
            .blocked_apps
            .iter()
            .any(|b| b.eq_ignore_ascii_case(name))
        {
            return Verdict::Block(format!("{name} is in the blocked apps list"));
        }
    }
    if answers_robot_check(action, obs, focus) {
        return Verdict::Block(
            "this checks that a person is there, only the user may answer it: \
             ask them to with ask_user, and go on once they have"
                .into(),
        );
    }
    if !cfg.confirm_irreversible {
        return Verdict::Allow;
    }
    match action {
        Action::Click { target, .. } => {
            if let crate::action::Target::Element { element } = target {
                if let Some(e) = obs.element(*element) {
                    let text = [e.name.as_deref(), e.description.as_deref()]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(" ");
                    // Ticking "Pay the rent" in a list pays nothing, and
                    // ticking again undoes it. The judge still has its say.
                    let toggle = matches!(e.role.as_str(), "checkbox" | "radio" | "switch");
                    // The "clear" key of a calculator only starts over.
                    let calculator = obs
                        .app
                        .as_ref()
                        .is_some_and(|a| a.bundle_id.as_deref() == Some("com.apple.calculator"));
                    let risky = RISKY_WORDS.iter().find(|w| contains_word(&text, w));
                    if let Some(w) = risky.filter(|_| !toggle && !calculator) {
                        return Verdict::Confirm(format!("{} looks irreversible ({w})", e.label()));
                    }
                }
            }
            Verdict::Allow
        }
        Action::TypeText {
            target,
            submit,
            text,
            ..
        } => {
            let field = match target {
                Some(crate::action::Target::Element { element }) => obs.element(*element),
                Some(_) => None,
                None => focus,
            };
            // A newline is typed as Return, so it sends just the same.
            if (*submit || text.contains('\n')) && field.is_some_and(is_message_field) {
                Verdict::Confirm("this sends the message".into())
            } else {
                Verdict::Allow
            }
        }
        Action::SelectMenu { path } => {
            let text = path.join(" ");
            match RISKY_WORDS.iter().find(|w| contains_word(&text, w)) {
                Some(w) => Verdict::Confirm(format!(
                    "menu {} looks irreversible ({w})",
                    path.join(" > ")
                )),
                None => Verdict::Allow,
            }
        }
        Action::PressKeys { keys } => {
            let norm: Vec<String> = keys.iter().map(|k| normalize_key(k)).collect();
            let risky = RISKY_CHORDS
                .iter()
                .any(|c| c.len() == norm.len() && c.iter().all(|k| norm.iter().any(|n| n == k)));
            let enter = norm
                .iter()
                .any(|k| matches!(k.as_str(), "return" | "enter"));
            let only = |allowed: &[&str]| norm.iter().all(|k| allowed.contains(&k.as_str()));
            if risky {
                Verdict::Confirm(format!("{} deletes content", keys.join("+")))
            } else if norm.len() == 3
                && only(&["cmd", "shift", "d"])
                && obs.app.as_ref().is_some_and(|a| a.name == "Mail")
            {
                Verdict::Confirm("this sends the email".into())
            } else if enter && norm.iter().any(|k| k == "cmd") {
                Verdict::Confirm(format!("{} usually sends or submits", keys.join("+")))
            } else if enter && only(&["return", "enter"]) && focus.is_some_and(is_message_field) {
                Verdict::Confirm("return sends this message".into())
            } else {
                Verdict::Allow
            }
        }
        _ => Verdict::Allow,
    }
}

pub struct SafetyGate {
    cfg: SafetyConfig,
    judge: Option<Arc<dyn FastJudge>>,
    risk_threshold: f32,
    timeout: Duration,
}

impl SafetyGate {
    pub fn new(cfg: SafetyConfig, judge: Option<Arc<dyn FastJudge>>, fast: &FastConfig) -> Self {
        Self {
            cfg,
            judge,
            risk_threshold: fast.risk_threshold,
            timeout: Duration::from_millis(fast.timeout_ms),
        }
    }

    /// Verdict from the rules plus a risk probability the caller already has
    /// (e.g. asked in the fast-path batch), without another judge call.
    pub fn assess_with_prior(
        &self,
        action: &Action,
        obs: &Observation,
        focus: Option<&UiElement>,
        p_irreversible: f32,
    ) -> Verdict {
        let v = rule_check(action, obs, focus, &self.cfg);
        if !matches!(v, Verdict::Allow) || !self.cfg.confirm_irreversible || !action.mutates_ui() {
            return v;
        }
        if p_irreversible >= self.risk_threshold {
            Verdict::Confirm(format!(
                "this may be irreversible (risk {:.0}%)",
                p_irreversible * 100.0
            ))
        } else {
            Verdict::Allow
        }
    }

    pub async fn assess(
        &self,
        goal: &str,
        action: &Action,
        obs: &Observation,
        focus: Option<&UiElement>,
    ) -> Verdict {
        let v = rule_check(action, obs, focus, &self.cfg);
        if !matches!(v, Verdict::Allow) || !self.cfg.confirm_irreversible {
            return v;
        }
        // Only actions that can commit something are worth a judge call.
        let worth_asking = match action {
            Action::Click { .. } => !is_plain_control(action, obs),
            Action::SelectMenu { .. } => true,
            Action::TypeText { submit, .. } => *submit,
            Action::PressKeys { keys } => keys
                .iter()
                .any(|k| matches!(normalize_key(k).as_str(), "return" | "enter" | "cmd")),
            Action::Drag { .. } => true,
            _ => false,
        };
        let Some(judge) = self.judge.as_ref().filter(|_| worth_asking) else {
            return Verdict::Allow;
        };
        // The rules left it to the judge: without an answer, ask the user.
        let unjudged = || {
            let named = action.targets().iter().find_map(|t| match t {
                crate::action::Target::Element { element } => {
                    let e = obs.element(*element)?;
                    let name = e.name.as_deref().unwrap_or_default();
                    let risky = RISKY_WORDS.iter().any(|w| contains_word(name, w));
                    risky.then(|| e.label())
                }
                _ => None,
            });
            named.map_or(Verdict::Allow, |label| {
                Verdict::Confirm(format!("{label} may be irreversible"))
            })
        };
        let state = format!(
            "User request: {goal}\nProposed action: {}\nFocused element: {}\n\nScreen:\n{}",
            action.describe(Some(obs)),
            focus.map(|e| e.label()).unwrap_or_else(|| "none".into()),
            obs.to_compact_text(120)
        );
        let mut q = BTreeMap::new();
        q.insert(
            "irreversible".to_string(),
            Question::yes_no(
                "Would performing the proposed action, right now, send or submit something to \
                 someone else (a message, an order, an application, a form), publish content, \
                 delete data, pay or buy, or have another effect the user cannot simply undo \
                 themselves? Adding, ticking, selecting or changing an item that can be removed \
                 or changed back in the same place does not count. Neither does putting an item in \
                 a cart, basket or bag, which is paid for later on another screen.",
            ),
        );
        match tokio::time::timeout(self.timeout, judge.judge(&state, q)).await {
            Ok(Ok(answers)) => {
                let p = answers
                    .get("irreversible")
                    .and_then(|a| a.p_yes())
                    .unwrap_or(0.0);
                if p >= self.risk_threshold {
                    Verdict::Confirm(format!("this may be irreversible (risk {:.0}%)", p * 100.0))
                } else {
                    Verdict::Allow
                }
            }
            Ok(Err(e)) => {
                tracing::warn!("safety judge failed, rules only: {e}");
                unjudged()
            }
            Err(_) => {
                tracing::warn!("safety judge timed out, rules only");
                unjudged()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action::{MouseButton, Target};
    use crate::observation::tests::sample;

    fn check(action: &Action, obs: &Observation, cfg: &SafetyConfig) -> Verdict {
        rule_check(action, obs, obs.focused(), cfg)
    }

    fn click(id: u32) -> Action {
        Action::Click {
            target: Target::Element { element: id },
            button: MouseButton::Left,
            count: 1,
            with: vec![],
        }
    }

    #[test]
    fn risky_buttons_need_confirmation() {
        let obs = sample();
        let cfg = SafetyConfig::default();
        assert!(matches!(check(&click(2), &obs, &cfg), Verdict::Confirm(_))); // Send
        assert!(matches!(check(&click(3), &obs, &cfg), Verdict::Confirm(_))); // Delete
        assert_eq!(check(&click(4), &obs, &cfg), Verdict::Allow); // To:
    }

    #[test]
    fn a_plus_button_needs_no_judge_but_a_box_does() {
        let mut o = crate::observation::tests::sample();
        for (role, name, plain) in [
            ("button", "Augmenter", true),
            ("radio", "Express", true),
            ("button", "Suivant", false),
            // Some order buttons say they are boxes.
            ("checkbox", "Express", false),
            ("radio", "Payer", false),
        ] {
            let e = o.elements.iter_mut().find(|e| e.id == 3).unwrap();
            (e.role, e.name) = (role.into(), Some(name.into()));
            assert_eq!(is_plain_control(&click(3), &o), plain, "{role} {name}");
        }
    }

    #[test]
    fn a_light_click_commits_to_nothing() {
        let mut o = crate::observation::tests::sample();
        let light = |o: &Observation| is_light_click(&click(3), o);
        for (name, expected) in [
            ("Express", true),
            ("Send", false),
            ("Payer le loyer", false),
            ("Place order", false),
            ("Valider", false),
            ("", false),
        ] {
            let e = o.elements.iter_mut().find(|e| e.id == 3).unwrap();
            e.name = Some(name.into());
            assert_eq!(light(&o), expected, "{name}");
        }
        let keys = Action::PressKeys {
            keys: vec!["return".into()],
        };
        assert!(!is_light_click(&keys, &o));
    }

    #[test]
    fn ticking_a_box_is_not_doing_what_it_says() {
        let mut obs = sample();
        let cfg = SafetyConfig::default();
        obs.elements[2].name = Some("Payer le loyer".into());
        assert!(matches!(check(&click(2), &obs, &cfg), Verdict::Confirm(_)));
        obs.elements[2].role = "checkbox".into();
        assert_eq!(check(&click(2), &obs, &cfg), Verdict::Allow);
    }

    #[test]
    fn a_calculator_can_be_cleared() {
        let mut obs = sample();
        let cfg = SafetyConfig::default();
        obs.elements[2].name = Some("Tout effacer".into());
        assert!(matches!(check(&click(2), &obs, &cfg), Verdict::Confirm(_)));
        obs.app.as_mut().unwrap().bundle_id = Some("com.apple.calculator".into());
        assert_eq!(check(&click(2), &obs, &cfg), Verdict::Allow);
    }

    #[test]
    fn robot_checks_are_left_to_the_user() {
        let mut obs = sample();
        // Whatever the settings.
        let cfg = SafetyConfig {
            confirm_irreversible: false,
            ..Default::default()
        };
        assert_eq!(check(&click(2), &obs, &cfg), Verdict::Allow);
        obs.elements[2].role = "checkbox".into();
        obs.elements[2].name = Some("Je ne suis pas un robot".into());
        let blocked = |a: &Action| matches!(check(a, &obs, &cfg), Verdict::Block(_));
        assert!(blocked(&click(2)));
        let at = obs.elements[2].frame.center();
        assert!(blocked(&Action::Click {
            target: crate::action::Target::Point { x: at.x, y: at.y },
            button: Default::default(),
            count: 1,
            with: vec![],
        }));
        let space = Action::PressKeys {
            keys: vec!["space".into()],
        };
        let focus = obs.element(2);
        assert!(matches!(
            rule_check(&space, &obs, focus, &cfg),
            Verdict::Block(_)
        ));
        obs.elements[2].name = Some("Robot aspirateur".into());
        assert_eq!(check(&click(2), &obs, &cfg), Verdict::Allow);
    }

    #[test]
    fn word_boundaries() {
        assert!(contains_word("Send now", "send"));
        assert!(!contains_word("Sender", "send"));
        assert!(!contains_word("Postpone", "post"));
        assert!(contains_word("Envoyer le message", "envoyer"));
    }

    #[test]
    fn destructive_chords() {
        let obs = sample();
        let cfg = SafetyConfig::default();
        let a = Action::PressKeys {
            keys: vec!["command".into(), "backspace".into()],
        };
        assert!(matches!(check(&a, &obs, &cfg), Verdict::Confirm(_)));
        let b = Action::PressKeys {
            keys: vec!["cmd".into(), "c".into()],
        };
        assert_eq!(check(&b, &obs, &cfg), Verdict::Allow);
    }

    #[test]
    fn return_in_a_chat_field_sends() {
        let cfg = SafetyConfig::default();
        let mut obs = sample();
        obs.elements[4].name = Some("Envoyer un message à Marie".into());
        let field = obs.element(4);
        let keys = |k: &[&str]| Action::PressKeys {
            keys: k.iter().map(|s| s.to_string()).collect(),
        };
        let typed = |text: &str, submit| Action::TypeText {
            text: text.into(),
            target: None,
            submit,
        };
        let confirms =
            |a: &Action, focus| matches!(rule_check(a, &obs, focus, &cfg), Verdict::Confirm(_));
        assert!(confirms(&keys(&["return"]), field));
        assert!(confirms(&typed("ok", true), field));
        assert!(confirms(&typed("ok\nsuite", false), field));
        assert!(confirms(&keys(&["cmd", "return"]), None));
        assert!(confirms(&keys(&["shift", "cmd", "d"]), None), "Mail: send");
        // Drafting, a new line and other fields stay immediate.
        assert!(!confirms(&typed("ok", false), field));
        assert!(!confirms(&keys(&["shift", "return"]), field));
        assert!(!confirms(&keys(&["return"]), None));
        assert!(!confirms(&typed("github.com", true), obs.element(0)));
    }

    #[test]
    fn destructive_menu_commands() {
        let cfg = SafetyConfig::default();
        let menu = |p: &[&str]| Action::SelectMenu {
            path: p.iter().map(|s| s.to_string()).collect(),
        };
        assert!(matches!(
            check(&menu(&["Finder", "Vider la corbeille…"]), &sample(), &cfg),
            Verdict::Confirm(_)
        ));
        assert_eq!(
            check(&menu(&["Fichier", "Nouvel onglet"]), &sample(), &cfg),
            Verdict::Allow
        );
    }

    #[test]
    fn blocked_apps() {
        let mut obs = sample();
        obs.app.as_mut().unwrap().name = "1Password".into();
        assert!(matches!(
            check(&click(4), &obs, &SafetyConfig::default()),
            Verdict::Block(_)
        ));
        let app = obs.app.as_mut().unwrap();
        app.name = "Trousseaux d’accès".into();
        app.bundle_id = Some("com.apple.keychainaccess".into());
        assert!(matches!(
            check(&click(4), &obs, &SafetyConfig::default()),
            Verdict::Block(_)
        ));
    }

    #[test]
    fn disabled_confirmation() {
        let cfg = SafetyConfig {
            confirm_irreversible: false,
            ..Default::default()
        };
        assert_eq!(check(&click(2), &sample(), &cfg), Verdict::Allow);
    }
}
