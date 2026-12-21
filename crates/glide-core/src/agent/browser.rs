//! Web tasks go to the user's default browser unless they name another one.

use crate::preferences::says;

/// Names people and macOS give to each browser.
const BROWSERS: &[&[&str]] = &[
    &["Safari"],
    &["Google Chrome", "Chrome"],
    &["Firefox", "Mozilla Firefox"],
    &["Zen", "Zen Browser"],
    &["Arc"],
    &["Dia"],
    &["Brave Browser", "Brave"],
    &["Microsoft Edge", "Edge"],
    &["Opera"],
    &["Opera GX"],
    &["Vivaldi"],
    &["Chromium"],
    &["Orion"],
    &["LibreWolf"],
    &["DuckDuckGo"],
    &["Comet"],
    &["ChatGPT Atlas", "Atlas"],
    &["Tor Browser", "Tor"],
];

fn names(app: &str) -> Option<&'static [&'static str]> {
    let app = app.trim().trim_end_matches(".app");
    BROWSERS
        .iter()
        .find(|names| names.iter().any(|n| n.eq_ignore_ascii_case(app)))
        .copied()
}

/// Whether opening `app` would use a browser the user did not choose.
pub(super) fn is_unasked<'a>(
    app: &str,
    default: &str,
    mut said: impl Iterator<Item = &'a str>,
) -> bool {
    let Some(names) = names(app) else {
        return false;
    };
    let is_default = names.iter().any(|n| n.eq_ignore_ascii_case(default));
    !is_default && !said.any(|text| names.iter().any(|n| says(text, n)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_default_browser_unless_named() {
        let said = |text: &'static str| std::iter::once(text);
        assert!(is_unasked("Safari", "Zen", said("cherche un train")));
        assert!(!is_unasked(
            "Safari",
            "Zen",
            said("cherche un train dans safari")
        ));
        assert!(!is_unasked("Google Chrome", "Zen", said("ouvre Chrome")));
        assert!(!is_unasked("zen browser", "Zen", said("cherche un train")));
        assert!(is_unasked("Arc", "Zen", said("fais une recherche")));
        assert!(!is_unasked("Notes", "Zen", said("cherche un train")));
    }
}
