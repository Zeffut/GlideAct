//! The fast path: single-step commands executed from one Jev round-trip,
//! without calling the generative planner at all.
//!
//! One request carries two independent questions:
//! * `route` — is this a one-step request, and of which kind?
//! * `element` — if it is a click, which on-screen element?
//!
//! Only when Jev is confident on both do we act; otherwise the planner takes over
//! (and the ~100–300 ms spent here is the only cost).

use crate::action::{Action, MouseButton, Target};
use crate::judge::{Answer, FastJudge, Question, MAX_CHOICE_OPTIONS};
use crate::observation::Observation;
use crate::Result;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq)]
pub struct FastDecision {
    pub action: Action,
    pub confidence: f32,
    /// P(the request is irreversible), asked in the same round-trip so the
    /// safety gate does not need a second Jev call.
    pub p_irreversible: Option<f32>,
}

/// One-step intents and the action they map to (macOS shortcuts).
const ROUTES: &[(&str, &str)] = &[
    (
        "click",
        "The request is fully satisfied by clicking exactly ONE element that is visible on the screen \
         right now (button, link, tab, menu item, checkbox, list item...). Not when the click only opens \
         the thing and more is needed there, such as adding a product to a cart from the link to its page.",
    ),
    ("scroll_down", "The request is only to scroll down."),
    ("scroll_up", "The request is only to scroll up."),
    ("back", "The request is only to go back to the previous page or screen."),
    ("close_tab", "The request is only to close the current tab or window."),
    ("new_tab", "The request is only to open a new tab."),
    ("undo", "The request is only to undo the last change."),
    (
        "plan",
        "Anything else: several steps, typing or dictating text, opening an application or website, \
         information that is not visible, a question, or an ambiguous request.",
    ),
];

fn route_action(route: &str) -> Option<Action> {
    let keys = |k: &[&str]| Action::PressKeys {
        keys: k.iter().map(|s| s.to_string()).collect(),
    };
    Some(match route {
        "scroll_down" => Action::Scroll {
            target: None,
            dx: 0.0,
            dy: 500.0,
        },
        "scroll_up" => Action::Scroll {
            target: None,
            dx: 0.0,
            dy: -500.0,
        },
        "back" => keys(&["cmd", "["]),
        "close_tab" => keys(&["cmd", "w"]),
        "new_tab" => keys(&["cmd", "t"]),
        "undo" => keys(&["cmd", "z"]),
        _ => return None,
    })
}

/// Candidate elements for the `element` question: interactive, named, at most 255.
fn candidates(obs: &Observation) -> Vec<(String, String)> {
    obs.interactive()
        .filter(|e| {
            e.name.as_deref().is_some_and(|n| !n.trim().is_empty())
                || e.description
                    .as_deref()
                    .is_some_and(|d| !d.trim().is_empty())
        })
        .take(MAX_CHOICE_OPTIONS)
        .map(|e| {
            let mut d = e.label();
            if let Some(desc) = e.description.as_deref().filter(|d| !d.is_empty()) {
                d.push_str(&format!(" ({})", crate::observation::truncate(desc, 60)));
            }
            (e.id.to_string(), d)
        })
        .collect()
}

pub fn questions(obs: &Observation) -> BTreeMap<String, Question> {
    let mut q = BTreeMap::new();
    q.insert(
        "route".into(),
        Question::Choice {
            instructions: "Classify the user's request given what is on the screen.".into(),
            options: ROUTES
                .iter()
                .map(|(k, d)| (k.to_string(), d.to_string()))
                .collect(),
        },
    );
    q.insert(
        "irreversible".into(),
        Question::yes_no(
            "Would carrying out the user's request on this screen send or submit something to someone \
             else (a message, an order, an application, a form), publish content, delete data, pay or \
             buy, or have another effect the user cannot simply undo themselves? Adding, ticking, \
             selecting or changing an item that can be removed or changed back in the same place does \
             not count. Neither does putting an item in a cart, basket or bag, which is paid for later \
             on another screen.",
        ),
    );
    let cands = candidates(obs);
    if !cands.is_empty() {
        q.insert(
            "element".into(),
            Question::Choice {
                instructions:
                    "If the user's request is to click one visible element, which element is it?"
                        .into(),
                options: cands,
            },
        );
    }
    q
}

pub fn state(goal: &str, obs: &Observation) -> String {
    format!(
        "User request: {goal}\n\nScreen:\n{}",
        obs.to_compact_text(250)
    )
}

/// Turn Jev's answers into a decision, or `None` to defer to the planner.
pub fn interpret(answers: &BTreeMap<String, Answer>, min_confidence: f32) -> Option<FastDecision> {
    let p_irreversible = answers.get("irreversible").and_then(Answer::p_yes);
    let (route, route_conf) = answers.get("route")?.choice()?;
    if route_conf < min_confidence || route == "plan" {
        return None;
    }
    if route == "click" {
        let (el, el_conf) = answers.get("element")?.choice()?;
        if el_conf < min_confidence {
            return None;
        }
        let element: u32 = el.parse().ok()?;
        return Some(FastDecision {
            action: Action::Click {
                target: Target::Element { element },
                button: MouseButton::Left,
                count: 1,
                with: vec![],
            },
            confidence: route_conf.min(el_conf),
            p_irreversible,
        });
    }
    route_action(route).map(|action| FastDecision {
        action,
        confidence: route_conf,
        p_irreversible,
    })
}

pub async fn decide(
    judge: &dyn FastJudge,
    goal: &str,
    obs: &Observation,
    min_confidence: f32,
) -> Result<Option<FastDecision>> {
    let answers = judge.judge(&state(goal, obs), questions(obs)).await?;
    Ok(interpret(&answers, min_confidence).filter(|d| {
        // Never trust an id that is not in the observation.
        d.action.targets().iter().all(|t| t.resolve(obs).is_ok())
    }))
}

/// How sure the fast model must be that the words name that element. Less than
/// for a whole request: it is one light click, seen at once and easily undone,
/// and the planner reads the same words right after.
pub const MIN_NAMED: f32 = 0.65;
/// Talking about it ("les tenders, c'est pas bon") stays under 0.3.
const MIN_WANTED: f32 = 0.45;

/// What the user's latest words name on the screen, while they go on talking:
/// pressed at once, long before the planner has read them. Only something
/// named plainly; anything else is for the planner.
pub async fn named(
    judge: &dyn FastJudge,
    so_far: &str,
    latest: &str,
    done: impl Fn(u32) -> bool,
    obs: &Observation,
    min_confidence: f32,
) -> Result<Option<u32>> {
    let beyond = obs.beyond.iter().filter(|e| {
        let short = |n: &str| !n.trim().is_empty() && n.chars().count() <= 60;
        e.name.as_deref().is_some_and(short)
    });
    let mut options = vec![(
        "none".to_string(),
        "No element, or not sure: the latest words do not name one, name something the user does \
         not want (\"not\", \"pas\"), only talk about it, name something to find elsewhere, or \
         are cut too short to tell which one."
            .to_string(),
    )];
    options.extend(candidates(obs));
    options.extend(beyond.map(|e| (e.id.to_string(), e.label())));
    // Chosen already, it would only compete with what comes next.
    options.retain(|(id, _)| !id.parse().is_ok_and(&done));
    options.truncate(MAX_CHOICE_OPTIONS);
    let mut q = BTreeMap::new();
    q.insert(
        "element".to_string(),
        Question::Choice {
            instructions: "The user is giving spoken instructions, in the middle of a sentence. \
                           Which element of the screen do their latest words name, for it to be \
                           pressed, ticked, chosen or added now? An option can be called \
                           \"sans sauce\" or \"no drink\": saying it is naming it."
                .into(),
            options,
        },
    );
    q.insert(
        "wanted".to_string(),
        Question::yes_no(
            "Do the user's latest words ask for something that is on this screen to be pressed, \
             ticked, chosen, opened or added right now, and is it not done yet? \"Sans boisson\" or \
             \"no onions\" asks for the option of that name when the screen has one: yes.",
        ),
    );
    let state = format!(
        "What the user has said so far: {so_far}\nTheir latest words: {latest}\n\nScreen:\n{}",
        obs.to_compact_text(250)
    );
    let answers = judge.judge(&state, q).await?;
    let wanted = answers.get("wanted").and_then(Answer::p_yes).unwrap_or(0.0);
    let Some((id, sure)) = answers.get("element").and_then(Answer::choice) else {
        return Ok(None);
    };
    // Whole numbers: the log takes long decimals for card numbers.
    let percent = |p: f32| (p * 100.0).round() as u32;
    tracing::debug!(
        wanted = percent(wanted),
        sure = percent(sure),
        "\"{latest}\" names {id}"
    );
    let Ok(id) = id.parse::<u32>() else {
        return Ok(None);
    };
    // "Sans boisson" sounds like a refusal, and is the name of the option.
    let mut all = obs.elements.iter().chain(&obs.beyond);
    let name = all.find(|e| e.id == id).and_then(|e| e.name.as_deref());
    let without = name.is_some_and(|n| {
        let n = n.trim().to_lowercase();
        ["sans ", "no ", "without "]
            .iter()
            .any(|w| n.starts_with(w))
            && latest.to_lowercase().ends_with(&n)
    });
    let asked = wanted >= MIN_WANTED && sure >= min_confidence;
    Ok((asked || without && sure >= 0.5).then_some(id))
}

/// Probability that the goal has been reached, used to stop without another planner turn.
pub async fn goal_reached(
    judge: &dyn FastJudge,
    goal: &str,
    done_so_far: &[String],
    obs: &Observation,
) -> Result<f32> {
    let state = format!(
        "User request: {goal}\nActions already performed:\n- {}\n\nScreen now:\n{}",
        done_so_far.join("\n- "),
        obs.to_compact_text(250)
    );
    let mut q = BTreeMap::new();
    q.insert(
        "done".to_string(),
        Question::yes_no(
            "Looking at the screen now, has the user's request been completely fulfilled, with nothing \
             left to do?",
        ),
    );
    let a = judge.judge(&state, q).await?;
    Ok(a.get("done").and_then(Answer::p_yes).unwrap_or(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observation::tests::sample;

    fn choice(k: &str, c: f32) -> Answer {
        Answer::Choice {
            key: k.into(),
            confidence: c,
        }
    }

    #[test]
    fn questions_include_named_interactive_elements() {
        let q = questions(&sample());
        let Question::Choice { options, .. } = &q["element"] else {
            panic!()
        };
        let keys: Vec<_> = options.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, vec!["2", "3", "4"]);
    }

    #[test]
    fn confident_click() {
        let mut a = BTreeMap::new();
        a.insert("route".into(), choice("click", 0.95));
        a.insert("element".into(), choice("4", 0.9));
        let d = interpret(&a, 0.85).unwrap();
        assert_eq!(d.action.targets(), vec![Target::Element { element: 4 }]);
        assert_eq!(d.confidence, 0.9);
    }

    #[test]
    fn low_confidence_defers() {
        let mut a = BTreeMap::new();
        a.insert("route".into(), choice("click", 0.95));
        a.insert("element".into(), choice("4", 0.5));
        assert!(interpret(&a, 0.85).is_none());
        a.insert("route".into(), choice("plan", 0.99));
        assert!(interpret(&a, 0.85).is_none());
    }

    #[test]
    fn shortcut_routes() {
        let mut a = BTreeMap::new();
        a.insert("route".into(), choice("new_tab", 0.97));
        let d = interpret(&a, 0.85).unwrap();
        assert_eq!(
            d.action,
            Action::PressKeys {
                keys: vec!["cmd".into(), "t".into()]
            }
        );
    }
}
