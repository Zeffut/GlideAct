//! "Ouvre Uber Eats pour me commander…": the app or site is open before the
//! sentence is over, and before any model has read it.
//!
//! Only opening something, only by a name that is known, and only when the
//! words before it are plainly a request: "n'ouvre pas…", "comment ouvrir…"
//! and names that may go on ("Google…") are left to the planner.

use crate::action::Action;
use crate::observation::Observation;

#[derive(Debug, Clone, PartialEq)]
pub struct Leap {
    pub action: Action,
    /// What it opens, as written.
    pub name: String,
    /// Nothing else was asked.
    pub only: bool,
}

/// Sites people call by name.
const SITES: &[(&str, &str)] = &[
    ("Uber Eats", "https://www.ubereats.com"),
    ("Deliveroo", "https://deliveroo.fr"),
    ("Just Eat", "https://www.just-eat.fr"),
    ("YouTube", "https://www.youtube.com"),
    ("Gmail", "https://mail.google.com"),
    ("Google", "https://www.google.com"),
    ("Google Drive", "https://drive.google.com"),
    ("Google Docs", "https://docs.google.com"),
    ("Google Maps", "https://www.google.com/maps"),
    ("Google Agenda", "https://calendar.google.com"),
    ("Google Traduction", "https://translate.google.com"),
    ("Netflix", "https://www.netflix.com"),
    ("Amazon", "https://www.amazon.fr"),
    ("Leboncoin", "https://www.leboncoin.fr"),
    ("Vinted", "https://www.vinted.fr"),
    ("Twitch", "https://www.twitch.tv"),
    ("Instagram", "https://www.instagram.com"),
    ("Facebook", "https://www.facebook.com"),
    ("Twitter", "https://x.com"),
    ("LinkedIn", "https://www.linkedin.com"),
    ("Reddit", "https://www.reddit.com"),
    ("GitHub", "https://github.com"),
    ("Wikipédia", "https://fr.wikipedia.org"),
    ("ChatGPT", "https://chatgpt.com"),
    ("TikTok", "https://www.tiktok.com"),
    ("Pinterest", "https://www.pinterest.fr"),
    ("Airbnb", "https://www.airbnb.fr"),
    ("Doctolib", "https://www.doctolib.fr"),
];

/// Apps of macOS whose name in French is not the one of their file.
const ALIASES: &[(&str, &str)] = &[
    ("calculatrice", "Calculator"),
    ("réglages", "System Settings"),
    ("réglages système", "System Settings"),
    ("calendrier", "Calendar"),
    ("rappels", "Reminders"),
    ("musique", "Music"),
    ("plans", "Maps"),
    ("app store", "App Store"),
];

const VERBS: &[&str] = &[
    "ouvre", "ouvres", "ouvrir", "ouvrez", "lance", "lances", "lancer", "lancez", "open", "launch",
];
/// "va sur", "aller sur": only before a site or an app known by name.
const GOING: &[&str] = &["va", "vas", "aller", "ailles", "allez", "retourne", "go"];
const TO: &[&str] = &["sur", "dans", "à", "to"];
/// "Commande un tacos sur Uber Eats", "cherche une vidéo sur YouTube": the
/// site named after "sur". Said right after "commande", it is the site too.
const ORDERING: &[&str] = &["commande", "commandes", "commander", "commandez", "order"];
const SEEKING: &[&str] = &[
    "cherche",
    "cherches",
    "chercher",
    "cherchez",
    "recherche",
    "recherches",
    "rechercher",
    "trouve",
    "trouves",
    "trouver",
    "regarde",
    "regardes",
    "regarder",
    "search",
    "find",
];

/// What may come before the verb without changing what is asked.
const LEAD_IN: &[&str] = &[
    "ok",
    "okay",
    "alors",
    "bon",
    "bah",
    "ben",
    "donc",
    "euh",
    "heu",
    "hey",
    "salut",
    "bonjour",
    "oui",
    "vasy",
    "vas",
    "y",
    "tu",
    "peux",
    "peut",
    "pourrais",
    "vous",
    "pouvez",
    "pourriez",
    "je",
    "j",
    "jaimerais",
    "aimerais",
    "voudrais",
    "veux",
    "que",
    "est",
    "ce",
    "estce",
    "il",
    "faut",
    "faudrait",
    "maintenant",
    "stp",
    "sil",
    "te",
    "plaît",
    "plait",
    "s",
    "please",
    "can",
    "could",
    "you",
    "now",
    "i",
    "want",
    "to",
    "d",
    "abord",
    "dabord",
    "moi",
];
const ARTICLES: &[&str] = &[
    "le",
    "la",
    "l",
    "les",
    "moi",
    "mon",
    "ma",
    "mes",
    "lapp",
    "app",
    "application",
    "site",
    "de",
    "the",
    "my",
];
/// What can follow a complete name.
const GOES_ON: &[&str] = &[
    "pour",
    "et",
    "puis",
    "afin",
    "ensuite",
    "stp",
    "sil",
    "s",
    "to",
    "and",
    "then",
    "please",
    "parce",
    "car",
    "que",
    "où",
    "là",
    "maintenant",
];

/// Apps with the name of what they hold.
const COMMON: &[&str] = &[
    "mail",
    "notes",
    "note",
    "photos",
    "messages",
    "music",
    "plans",
    "musique",
    "livres",
    "terminal",
    "contacts",
    "calendrier",
    "rappels",
];

fn key(word: &str) -> String {
    word.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// The same name, give or take what speech recognition writes ("Uber Eat").
fn same(heard: &str, name: &str) -> bool {
    heard == name
        || (name.chars().count() >= 7 && heard.len() >= 6 && super::edits(heard, name) <= 1)
}

fn known(heard: &str, apps: &[String]) -> Option<(Action, String)> {
    let app = |name: &str| {
        let found = apps
            .iter()
            .find(|a| same(heard, &key(name)) && *a == name)?;
        Some((
            Action::OpenApp {
                name: found.clone(),
            },
            found.clone(),
        ))
    };
    if let Some(found) = apps.iter().find_map(|a| app(a)) {
        return Some(found);
    }
    if let Some((_, name)) = ALIASES.iter().find(|(said, _)| key(said) == heard) {
        let name = name.to_string();
        if apps.contains(&name) {
            return Some((Action::OpenApp { name: name.clone() }, name));
        }
    }
    let (name, url) = SITES.iter().find(|(n, _)| same(heard, &key(n)))?;
    let url = url.to_string();
    Some((Action::OpenUrl { url }, name.to_string()))
}

/// The longest known name that starts there, and its number of words.
fn named(said: &[String], at: usize, apps: &[String]) -> Option<(usize, (Action, String))> {
    (1..=4)
        .rev()
        .filter(|n| at + n <= said.len())
        .find_map(|n| Some((n, known(&said[at..at + n].concat(), apps)?)))
}

/// These last words may be the start of a longer name: "Google" of "Google
/// Docs".
fn may_go_on(words: &[String], apps: &[String]) -> bool {
    let so_far = words.concat();
    let names = apps.iter().map(String::as_str);
    let names = names.chain(SITES.iter().chain(ALIASES).map(|(n, _)| *n));
    names
        .map(key)
        .any(|n| n.len() > so_far.len() + 1 && n.starts_with(&so_far))
}

/// What the words ask to open. `complete`: the user has stopped talking.
pub fn find(words: &str, complete: bool, apps: &[String]) -> Option<Leap> {
    // "l'app" is two words, "Uber Eats," one.
    let raw: Vec<&str> = words
        .split(|c: char| c.is_whitespace() || matches!(c, '\'' | '’' | '-'))
        .collect();
    let said: Vec<String> = raw
        .iter()
        .map(|w| key(w))
        .filter(|w| !w.is_empty())
        .collect();
    let is = |i: usize, list: &[&str]| said.get(i).is_some_and(|w| list.contains(&w.as_str()));
    let looks = |i: usize| is(i, ORDERING) || is(i, SEEKING);
    let verb =
        (0..said.len()).find(|&i| is(i, VERBS) || looks(i) || (is(i, GOING) && is(i + 1, TO)))?;
    if !(0..verb).all(|i| is(i, LEAD_IN)) {
        return None;
    }
    if looks(verb) {
        let direct = (verb + 1..=verb + 1).filter(|_| is(verb, ORDERING));
        let after = (verb + 1..said.len())
            .filter(|&i| is(i, &["sur", "on"]))
            .map(|i| i + 1);
        return direct.chain(after).find_map(|at| {
            let (n, (action, name)) = named(&said, at, apps)?;
            let site = matches!(action, Action::OpenUrl { .. });
            let sure = complete || at + n < said.len() || !may_go_on(&said[at..], apps);
            (site && sure).then_some(Leap {
                action,
                name,
                only: false,
            })
        });
    }
    let mut at = verb + if is(verb, VERBS) { 1 } else { 2 };
    let from = at;
    while is(at, ARTICLES) {
        at += 1;
    }
    // "Ouvre le mail", "mes photos": more likely one on the screen.
    if at > from && !is(at - 1, &["app", "lapp", "application"]) && is(at, COMMON) {
        return None;
    }
    let (n, (action, name)) = named(&said, at, apps)?;
    let next = at + n;
    let ends = next == said.len();
    let whole = complete || !may_go_on(&said[at..], apps);
    if !(ends && whole || is(next, GOES_ON)) {
        return None;
    }
    Some(Leap {
        action,
        name,
        only: ends && complete,
    })
}

/// It is what the user has in front of them already.
pub fn already_there(leap: &Leap, obs: &Observation) -> bool {
    match &leap.action {
        Action::OpenApp { name } => obs
            .app
            .as_ref()
            .is_some_and(|a| a.name.eq_ignore_ascii_case(name)),
        Action::OpenUrl { url } => {
            let host = |u: &str| {
                let u = u.split("://").last().unwrap_or(u);
                let h = u.split(['/', '?']).next().unwrap_or(u);
                h.trim_start_matches("www.").to_string()
            };
            obs.url.as_deref().is_some_and(|u| host(u) == host(url))
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(words: &str, complete: bool) -> Option<(String, bool)> {
        let apps = ["Safari", "Discord", "Calculator", "Google Chrome", "Mail"].map(String::from);
        find(words, complete, &apps).map(|l| (l.name, l.only))
    }

    #[test]
    fn opens_what_is_named_before_the_end() {
        for (words, complete, name, only) in [
            (
                "Ok, je veux que tu ouvres Uber Eat pour me",
                false,
                "Uber Eats",
                false,
            ),
            ("ouvre Safari", true, "Safari", true),
            (
                "Ouvre-moi la calculatrice, s'il te plaît.",
                true,
                "Calculator",
                false,
            ),
            (
                "Est-ce que tu peux ouvrir Discord et",
                false,
                "Discord",
                false,
            ),
            ("va sur YouTube.", true, "YouTube", true),
            ("ouvre Google Chrome", true, "Google Chrome", true),
            ("lance l'app Mail", true, "Mail", true),
            // No need for the next word once the name is whole.
            ("ouvre Safari", false, "Safari", false),
            (
                "Ok, je veux que tu commandes Uber Eats",
                false,
                "Uber Eats",
                false,
            ),
            (
                "commande-moi un tacos sur Uber Eat",
                false,
                "Uber Eats",
                false,
            ),
            (
                "cherche une vidéo de chat sur YouTube",
                false,
                "YouTube",
                false,
            ),
        ] {
            assert_eq!(found(words, complete), Some((name.into(), only)), "{words}");
        }
    }

    #[test]
    fn leaves_the_rest_to_the_planner() {
        for (words, complete) in [
            // More of the name may come.
            ("ouvre Uber", false),
            ("ouvre Google", false),
            ("ouvre Google Safari", true),
            ("cherche un vélo sur Google", false),
            ("commande un livre sur les chats", true),
            ("cherche Amazon", true),
            ("ouvre Safari non", false),
            // Not a request to open it.
            ("n'ouvre pas Safari", true),
            ("comment ouvrir Safari", true),
            ("pourquoi tu ouvres Safari", true),
            ("ferme Discord et ouvre Safari", true),
            // Something inside it.
            ("va sur le Discord de Celeste", true),
            ("ouvre le mail de Paul", true),
            ("ouvre le dossier Photos", true),
            ("ouvre le mail", true),
        ] {
            assert_eq!(found(words, complete), None, "{words}");
        }
    }
}
