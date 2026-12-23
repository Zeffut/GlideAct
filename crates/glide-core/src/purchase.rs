//! Actions that place an order or pay: money leaves, nothing brings it back.
//!
//! They are held to more than the other irreversible actions: found by rules
//! alone (never left to the judge, which may be slow or down), confirmed
//! whatever the settings, with the site and the amount, and never tried twice
//! on one approval.

use crate::action::{Action, Target};
use crate::observation::{Observation, Point, UiElement};
use crate::safety::contains_word;

/// What the last button of an order says. Whatever its role: some shops make
/// theirs a checkbox.
const ORDER_PHRASES: &[&str] = &[
    // en
    "place order",
    "place your order",
    "place my order",
    "submit order",
    "submit your order",
    "confirm order",
    "confirm your order",
    "complete order",
    "complete purchase",
    "confirm purchase",
    "complete payment",
    "confirm payment",
    "confirm and pay",
    "order and pay",
    "pay now",
    "buy now",
    "order now",
    "send money",
    // fr
    "passer la commande",
    "passer ma commande",
    "passer votre commande",
    "passer commande",
    "valider la commande",
    "valider ma commande",
    "valider votre commande",
    "confirmer la commande",
    "confirmer ma commande",
    "finaliser la commande",
    "commander et payer",
    "valider et payer",
    "confirmer et payer",
    "confirmer l'achat",
    "confirmer le paiement",
    "valider le paiement",
    "obligation de paiement",
    "payer maintenant",
    "acheter maintenant",
    "commander maintenant",
    "envoyer de l'argent",
    "faire un virement",
    // es / de
    "realizar pedido",
    "comprar ahora",
    "pagar ahora",
    "jetzt kaufen",
    "jetzt bezahlen",
    "zahlungspflichtig bestellen",
];

/// Words that mean the same on a button, but not on a link ("How to buy") nor
/// on the box of a to-do ("Pay the rent"), unless an amount goes with them.
const MONEY_WORDS: &[&str] = &[
    "pay",
    "buy",
    "purchase",
    "payer",
    "acheter",
    "commander",
    "souscrire",
    "virement",
    "pagar",
    "comprar",
    "bezahlen",
    "kaufen",
];

/// Longer than this, it is a sentence about ordering ("By clicking Place
/// order you agree…"), except on a button.
const LABEL_MAX: usize = 80;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Purchase {
    /// What the button says, as far as it can be told.
    pub label: String,
    /// What the screen says it costs.
    pub total: Option<String>,
}

fn text_of(e: &UiElement) -> String {
    [e.name.as_deref(), e.description.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('’', "'")
}

fn everything(obs: &Observation) -> impl Iterator<Item = &UiElement> {
    obs.elements.iter().chain(&obs.beyond)
}

/// The words that make this element one that orders or pays.
fn orders(e: &UiElement) -> Option<String> {
    let text = text_of(e);
    let button = matches!(e.role.as_str(), "button" | "menuitem");
    if !button && text.chars().count() > LABEL_MAX {
        return None;
    }
    let has = |words: &[&str]| words.iter().any(|w| contains_word(&text, w));
    let pays = has(MONEY_WORDS) && (button || amount(&text).is_some());
    (has(ORDER_PHRASES) || pays).then(|| text.chars().take(LABEL_MAX).collect())
}

/// Same, for a button without a name of its own: what is written in it counts.
fn orders_with_content(e: &UiElement, obs: &Observation) -> Option<String> {
    orders(e).or_else(|| {
        let bare = e.is_interactive() && text_of(e).trim().is_empty() && e.frame.h < 200.0;
        let mut within = everything(obs).filter(|i| e.frame.contains(i.frame.center()));
        bare.then(|| within.find_map(orders)).flatten()
    })
}

fn is_field(e: &UiElement) -> bool {
    matches!(
        e.role.as_str(),
        "textfield" | "textarea" | "combobox" | "searchfield"
    )
}

fn is_search(e: &UiElement) -> bool {
    let text = text_of(e).to_lowercase();
    e.role == "searchfield"
        || ["search", "recherche", "buscar", "suche"]
            .iter()
            .any(|w| text.contains(w))
}

/// The button that orders on this page, if it has one.
fn order_button(obs: &Observation) -> Option<String> {
    everything(obs)
        .filter(|e| e.is_interactive() && e.role != "link")
        .find_map(orders)
}

pub fn has_order_button(obs: &Observation) -> bool {
    order_button(obs).is_some()
}

fn is_payment_page(obs: &Observation) -> bool {
    let Some(url) = obs.url.as_deref().map(str::to_lowercase) else {
        return false;
    };
    let path = url.split("://").nth(1).unwrap_or(&url);
    let path = path.split(['?', '#']).next().unwrap_or(path);
    ["checkout", "payment", "paiement"]
        .iter()
        .any(|w| path.contains(w))
}

/// Return, wherever the keyboard is: on the button itself, or in a field of
/// the form that the button sends.
fn by_return(obs: &Observation, focus: Option<&UiElement>) -> Option<String> {
    match focus {
        Some(e) if is_search(e) => None,
        Some(e) if !is_field(e) => orders_with_content(e, obs),
        _ => order_button(obs),
    }
}

/// Does this key press validate something?
pub fn validates(action: &Action) -> bool {
    match action {
        Action::PressKeys { keys } => keys.iter().any(|k| {
            matches!(
                k.to_lowercase().as_str(),
                "return" | "enter" | "space" | " "
            )
        }),
        Action::TypeText { submit, text, .. } => *submit || text.contains('\n'),
        _ => false,
    }
}

/// `Some` if doing this would, or may well, place an order or pay.
pub fn of(action: &Action, obs: &Observation, focus: Option<&UiElement>) -> Option<Purchase> {
    let label = match action {
        Action::Click { .. } | Action::Drag { .. } => {
            action.targets().iter().find_map(|t| match t {
                Target::Element { element } => orders_with_content(obs.element(*element)?, obs),
                Target::Point { x, y } => {
                    let at = Point { x: *x, y: *y };
                    let under = || obs.elements.iter().filter(|e| e.frame.contains(at));
                    let unknown = !under().any(UiElement::is_interactive);
                    under().find_map(orders).or_else(|| {
                        // Something the screen reader does not see.
                        (unknown && is_payment_page(obs)).then(|| "?".to_string())
                    })
                }
            })
        }
        Action::PressKeys { keys } if validates(action) => {
            let space = |k: &String| matches!(k.to_lowercase().as_str(), "space" | " ");
            if keys.iter().any(space) {
                // Presses a button, does not send a form.
                focus
                    .filter(|e| !is_field(e))
                    .and_then(|e| orders_with_content(e, obs))
            } else {
                by_return(obs, focus)
            }
        }
        Action::TypeText { target, .. } if validates(action) => match target {
            Some(Target::Element { element }) => by_return(obs, obs.element(*element)),
            Some(_) => by_return(obs, None),
            None => by_return(obs, focus),
        },
        Action::SelectMenu { path } => {
            let text = path.join(" ").replace('’', "'");
            let hit = ORDER_PHRASES.iter().any(|w| contains_word(&text, w));
            hit.then_some(text)
        }
        _ => None,
    }?;
    let total = amount(&label).or_else(|| total_due(obs));
    Some(Purchase { label, total })
}

/// The total written on the screen: next to the word, or on its line.
pub fn total_due(obs: &Observation) -> Option<String> {
    let is_total = |t: &str| {
        let t = t.to_lowercase();
        ["total", "à payer", "amount due", "montant dû"]
            .iter()
            .any(|w| contains_word(&t, w))
            && !["sub", "sous-total", "sous total"]
                .iter()
                .any(|w| t.contains(w))
    };
    everything(obs)
        .filter(|e| is_total(&text_of(e)) && text_of(e).chars().count() <= LABEL_MAX)
        .filter_map(|e| {
            amount(&text_of(e)).or_else(|| {
                let at = e.frame.center();
                everything(obs)
                    .filter(|o| {
                        let c = o.frame.center();
                        (c.y - at.y).abs() < 14.0 && c.x > at.x
                    })
                    .filter_map(|o| Some((o.frame.x, amount(&text_of(o))?)))
                    .min_by(|a, b| a.0.total_cmp(&b.0))
                    .map(|(_, sum)| sum)
            })
        })
        .last()
}

/// The last sum of money in a text, such as `€17.14` or `12,50 €`.
fn amount(text: &str) -> Option<String> {
    let chars: Vec<char> = text.replace("EUR", "€").chars().collect();
    let part = |c: char| c.is_ascii_digit() || c == '.' || c == ',';
    let blank = |c: char| c.is_whitespace();
    let (mut found, mut used) = (None, 0);
    for (i, sign) in chars.iter().enumerate() {
        if !matches!(sign, '€' | '$' | '£') {
            continue;
        }
        let after = |mut from: usize| {
            while chars.get(from).is_some_and(|c| blank(*c)) {
                from += 1;
            }
            let n = chars[from..].iter().take_while(|c| part(**c)).count();
            (from, from + n)
        };
        let before = {
            let mut to = i;
            while to > used && blank(chars[to - 1]) {
                to -= 1;
            }
            let n = chars[used..to].iter().rev().take_while(|c| part(**c));
            (to - n.count(), to)
        };
        let glued = chars.get(i + 1).is_some_and(char::is_ascii_digit);
        let (from, to) = match before.0 < before.1 && !glued {
            true => before,
            false => after(i + 1),
        };
        let sum: String = chars[from..to].iter().collect();
        let sum = sum.trim_matches(['.', ',']);
        if sum.chars().any(|c| c.is_ascii_digit()) {
            found = Some(format!("{sign}{sum}"));
            used = to.max(i + 1);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observation::tests::sample;
    use crate::observation::Rect;

    fn element(id: u32, role: &str, name: &str, y: f64, x: f64) -> UiElement {
        let mut e = sample().elements[2].clone();
        e.id = id;
        e.role = role.into();
        e.name = Some(name.into());
        e.description = None;
        e.focused = false;
        e.frame = Rect {
            x,
            y,
            w: 40.0,
            h: 20.0,
        };
        e
    }

    /// The end of a real order, as the screen reader tells it.
    fn checkout() -> Observation {
        let mut obs = sample();
        obs.url = Some("https://www.ubereats.com/checkout".into());
        obs.elements = vec![
            element(0, "checkbox", "Place order", 0.0, 0.0),
            element(1, "text", "Subtotal", 100.0, 0.0),
            element(2, "text", "€13.20", 100.0, 300.0),
            element(3, "text", "Total", 140.0, 0.0),
            element(4, "text", "€17.14", 140.0, 300.0),
            element(5, "textfield", "Note for the courier", 180.0, 0.0),
            element(6, "radio", "Standard delivery", 220.0, 0.0),
            element(7, "text", "Saving €4.79 with promotions", 260.0, 0.0),
        ];
        obs
    }

    fn click(id: u32) -> Action {
        serde_json::from_value(serde_json::json!({"action": "click", "target": {"element": id}}))
            .unwrap()
    }

    fn keys(k: &[&str]) -> Action {
        Action::PressKeys {
            keys: k.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn an_order_is_seen_however_it_is_placed() {
        let obs = checkout();
        let found = of(&click(0), &obs, None).expect("the button, though a checkbox");
        assert_eq!(found.total.as_deref(), Some("€17.14"));
        let point = Action::Click {
            target: Target::Point { x: 10.0, y: 10.0 },
            button: Default::default(),
            count: 1,
            with: vec![],
        };
        assert!(of(&point, &obs, None).is_some());
        for k in ["return", "enter", "space"] {
            assert!(of(&keys(&[k]), &obs, obs.element(0)).is_some(), "{k}");
        }
        // Return in a field sends the form; so it may when nobody knows where
        // the keyboard is.
        assert!(of(&keys(&["return"]), &obs, obs.element(5)).is_some());
        assert!(of(&keys(&["cmd", "return"]), &obs, None).is_some());
        let note = Action::TypeText {
            text: "2e étage".into(),
            target: Some(Target::Element { element: 5 }),
            submit: true,
        };
        assert!(of(&note, &obs, None).is_some());
    }

    #[test]
    fn a_button_named_by_what_it_holds() {
        let mut obs = checkout();
        obs.elements[0] = element(0, "button", "", 0.0, 0.0);
        obs.elements.push(element(8, "text", "Payer", 0.0, 0.0));
        obs.elements
            .push(element(9, "text", "Passer la commande", 0.0, 0.0));
        assert!(of(&click(0), &obs, None).is_some());
    }

    #[test]
    fn the_rest_of_the_page_is_free() {
        let obs = checkout();
        assert_eq!(of(&click(6), &obs, None), None);
        assert_eq!(of(&click(5), &obs, None), None);
        assert_eq!(of(&keys(&["space"]), &obs, obs.element(5)), None);
        assert_eq!(of(&keys(&["tab"]), &obs, None), None);
        assert_eq!(of(&keys(&["return"]), &obs, obs.element(6)), None);
        let mut other = checkout();
        for (role, name) in [
            ("checkbox", "Payer le loyer"),
            ("link", "Comment acheter un vélo"),
            ("button", "Add 1 to order • €11.70"),
            ("button", "Ajouter au panier"),
            ("link", "Go to checkout"),
        ] {
            other.elements[0] = element(0, role, name, 0.0, 0.0);
            assert_eq!(of(&click(0), &other, None), None, "{name}");
        }
        for (role, name) in [
            ("button", "Payer"),
            ("button", "Acheter"),
            ("button", "Souscrire"),
            ("link", "Payer 17,14 €"),
            ("button", "Confirmer l’achat"),
        ] {
            other.elements[0] = element(0, role, name, 0.0, 0.0);
            assert!(of(&click(0), &other, None).is_some(), "{name}");
        }
    }

    #[test]
    fn sums_are_read_both_ways() {
        let read = |t: &str| amount(t);
        assert_eq!(read("€17.14").as_deref(), Some("€17.14"));
        assert_eq!(read("Payer 17,14 €").as_deref(), Some("€17,14"));
        assert_eq!(read("Payer 17,14\u{a0}€.").as_deref(), Some("€17,14"));
        assert_eq!(read("12,50 € 2 avis").as_deref(), Some("€12,50"));
        assert_eq!(read("€13.20 €2.24").as_deref(), Some("€2.24"));
        assert_eq!(read("$ 5").as_deref(), Some("$5"));
        assert_eq!(read("17 articles"), None);
        assert_eq!(read("€"), None);
    }
}
