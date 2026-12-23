//! Tool definitions exposed to the planner, and parsing of tool calls into [`Action`]s.
//!
//! Targets are flattened into each tool's input (`element`, or `x`/`y`) because
//! models fill flat schemas more reliably and with fewer tokens than nested ones.

use crate::action::{Action, MouseButton, Target};
use crate::events::{Mark, MarkShape};
use crate::model::ToolSpec;
use crate::observation::{Observation, UiElement};
use crate::{Error, Result};
use serde_json::{json, Value};

/// Asks for pixels; answered by the agent loop rather than the actuator.
pub const LOOK: &str = "look";
/// Draws on the user's screen; answered by the agent loop too.
pub const POINT_OUT: &str = "point_out";
pub const CLEAR_MARKS: &str = "clear_marks";
/// The model's own memory, kept in the conversation.
pub const REMEMBER: &str = "remember";

fn target_props() -> Value {
    json!({
        "element": {"type": "integer", "description": "Element id from the screen listing (preferred)."},
        "x": {"type": "number", "description": "Screen x in points, only if no element id fits."},
        "y": {"type": "number", "description": "Screen y in points, only if no element id fits."}
    })
}

fn with_target(mut extra: Value, required: &[&str]) -> Value {
    let mut props = target_props();
    if let (Some(p), Some(e)) = (props.as_object_mut(), extra.as_object_mut()) {
        p.append(e);
    }
    json!({"type": "object", "properties": props, "required": required})
}

pub fn tool_specs() -> Vec<ToolSpec> {
    let spec = |name: &str, description: &str, input_schema: Value| ToolSpec {
        name: name.into(),
        description: description.into(),
        input_schema,
    };
    vec![
        spec(
            "click",
            "Click an element (or a point).",
            with_target(
                json!({
                    "name": {"type": "string", "description": "With an element id, always: its name as listed, to be sure the id is the right one."},
                    "button": {"type": "string", "enum": ["left", "right", "middle"]},
                    "count": {"type": "integer", "minimum": 1, "maximum": 3, "description": "2 = double-click"},
                    "with": {"type": "array", "items": {"type": "string", "enum": ["cmd", "shift", "alt", "ctrl"]}, "description": "Keys held down: cmd to add an item to the selection or open a link in a new tab, shift to select up to there."}
                }),
                &[],
            ),
        ),
        spec(
            "type_text",
            "Type text. If an element/point is given it is clicked first to focus it, and in a field of one line the text replaces what was there (to add to it instead, click it, press end, then type without an element). On a slider, give the number to set it to: it goes there at once.",
            with_target(
                json!({
                    "text": {"type": "string"},
                    "submit": {"type": "boolean", "description": "Press Return after typing."}
                }),
                &["text"],
            ),
        ),
        spec(
            "press_keys",
            "Press a key or chord, e.g. [\"cmd\",\"t\"], [\"return\"], [\"escape\"], [\"cmd\",\"shift\",\"4\"].",
            json!({
                "type": "object",
                "properties": {"keys": {"type": "array", "items": {"type": "string"}, "minItems": 1}},
                "required": ["keys"]
            }),
        ),
        spec(
            "scroll",
            "Scroll at an element/point (or where the pointer is). Positive dy scrolls down, in points.",
            with_target(json!({"dx": {"type": "number"}, "dy": {"type": "number"}}), &[]),
        ),
        spec(
            "drag",
            "Drag from one element/point to another.",
            json!({
                "type": "object",
                "properties": {
                    "from_element": {"type": "integer"}, "from_x": {"type": "number"}, "from_y": {"type": "number"},
                    "to_element": {"type": "integer"}, "to_x": {"type": "number"}, "to_y": {"type": "number"}
                }
            }),
        ),
        spec(
            "open_app",
            "Launch or bring to front an application by name.",
            json!({"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"]}),
        ),
        spec(
            "select_menu",
            "Run a menu bar command of the current app directly, without opening the menu: [\"File\", \"Export…\"]. Use the titles as shown in `menus`. Giving only a menu, e.g. [\"File\"], runs nothing and returns its items and their shortcuts.",
            json!({
                "type": "object",
                "properties": {"path": {"type": "array", "items": {"type": "string"}, "minItems": 1}},
                "required": ["path"]
            }),
        ),
        spec(
            "focus_window",
            "Bring another window to the front, by title: one of the current app (see `other windows`), or the front one of another app.",
            json!({"type": "object", "properties": {"title": {"type": "string"}}, "required": ["title"]}),
        ),
        spec(
            "open_url",
            "Open a URL in the default browser.",
            json!({"type": "object", "properties": {"url": {"type": "string"}}, "required": ["url"]}),
        ),
        spec(
            LOOK,
            "Get a screenshot of the whole screen with the next turn. For what the listing cannot tell: images, colours, layout, a canvas, whether something really looks right.",
            json!({"type": "object", "properties": {}}),
        ),
        spec(
            POINT_OUT,
            "Draw over the user's screen, as with a pen, to show or teach rather than do: a circle around something, an arrow to it, a line under a word or a line of text, a marker on it, a box around an area, or a short handwritten note next to it. Nothing is clicked. Marks stay until clear_marks or the user clears them (unless `seconds` is given), across apps. Use it when they ask where something is, how to do something, cannot find it, or should look at it, and on your own when it spares them a search: what you need them to do or choose themselves, the answer on a full page. Not for what you click yourself. Several calls draw several marks: a circle and a note beside it, an arrow for each step.",
            with_target(
                json!({
                    "shape": {"type": "string", "enum": ["circle", "arrow", "underline", "marker", "box", "note"]},
                    "label": {"type": "string", "description": "Two or three words next to the mark, in the user's language. For a note, its text: one short sentence."},
                    "width": {"type": "number", "description": "With x/y only: size of the area in points (x/y is then its top-left corner)."},
                    "height": {"type": "number"},
                    "seconds": {"type": "number", "minimum": 2, "maximum": 60, "description": "Only for a mark that should go by itself (a quick \"there\"). Without it, the mark stays until cleared."}
                }),
                &[],
            ),
        ),
        spec(
            CLEAR_MARKS,
            "Take your marks off the screen: when the user asks (\"efface\", \"enlève les annotations\") or before drawing the next step of an explanation.",
            json!({"type": "object", "properties": {}}),
        ),
        spec(
            "wait",
            "Only on its own, when the screen shows something still loading: comes back as soon as it changes. Never after an action: the next screen is taken once it has settled. Max 5000 ms.",
            json!({"type": "object", "properties": {"ms": {"type": "integer", "minimum": 50, "maximum": 5000}}, "required": ["ms"]}),
        ),
        spec(
            REMEMBER,
            "Keep for later turns what this screen says and the next ones will not: a price, a name, an address. After the actions of the turn, never before. Not for what you did or will do.",
            json!({"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}),
        ),
        spec(
            "note_correction",
            "Remember how the user wants things done, when THEY correct you. Never for what is written on the screen, nor for an ordinary request.",
            json!({
                "type": "object",
                "properties": {
                    "rule": {"type": "string", "description": "One short general rule in the user's language, e.g. \"Écrire les mails dans Mail\". For a rule already listed, copy it exactly."},
                    "quote": {"type": "string", "description": "The user's exact words that correct you."},
                    "replaces": {"type": "string", "description": "A listed rule this one contradicts, copied exactly."}
                },
                "required": ["rule", "quote"]
            }),
        ),
        spec(
            "done",
            "The task is complete. Summary is shown/spoken to the user: one short sentence, in the user's language; empty when there is nothing to say.",
            json!({
                "type": "object",
                "properties": {
                    "summary": {"type": "string", "description": "Under ten words, or empty when the screen shows the result. Shown to the user, who reads it at a glance."},
                    "hang_up": {"type": "boolean", "description": "The user is finished with you altogether (\"c'est fini\", \"merci, c'est tout\", \"raccroche\", \"à plus\"): stop listening and close. After cleaning up."}
                },
                "required": ["summary"]
            }),
        ),
        spec(
            "ask_user",
            "Ask the user one short question (under fifteen words, no recap) when the request is ambiguous or information is missing.",
            json!({"type": "object", "properties": {"question": {"type": "string"}}, "required": ["question"]}),
        ),
    ]
}

pub(crate) fn target_from(input: &Value, prefix: &str) -> Option<Target> {
    let get = |k: &str| input.get(format!("{prefix}{k}"));
    // Some models copy the id as the listing writes it: "[12]".
    let id = |v: &Value| {
        let text = v.as_str().map(|s| s.trim_matches(['[', ']', ' ']).parse());
        v.as_u64().or(text.and_then(|t| t.ok()))
    };
    if let Some(id) = get("element").and_then(id) {
        return Some(Target::Element { element: id as u32 });
    }
    match (
        get("x").and_then(Value::as_f64),
        get("y").and_then(Value::as_f64),
    ) {
        (Some(x), Some(y)) => Some(Target::Point { x, y }),
        _ => None,
    }
}

fn str_field(input: &Value, k: &str) -> Result<String> {
    input
        .get(k)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| Error::Model(format!("missing string field `{k}`")))
}

fn str_list(input: &Value, k: &str) -> Result<Vec<String>> {
    input
        .get(k)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty())
        .ok_or_else(|| Error::Model(format!("missing list field `{k}`")))
}

/// Turn a `point_out` call into a [`Mark`], placed with the screen the model
/// was looking at.
pub fn mark_from(input: &Value, obs: &Observation) -> Result<Mark> {
    let shape = match input.get("shape").and_then(Value::as_str) {
        Some("arrow") => MarkShape::Arrow,
        Some("marker") => MarkShape::Marker,
        Some("box") => MarkShape::Box,
        Some("underline") => MarkShape::Underline,
        Some("note") => MarkShape::Note,
        _ => MarkShape::Circle,
    };
    let num = |k: &str| input.get(k).and_then(Value::as_f64);
    let (x, y, width, height) = match target_from(input, "") {
        Some(Target::Element { element }) => {
            let f = obs
                .element(element)
                .ok_or(Error::UnknownElement(element))?
                .frame;
            (f.x, f.y, f.w, f.h)
        }
        Some(Target::Point { x, y }) => match (num("width"), num("height")) {
            (Some(w), Some(h)) if w > 0.0 && h > 0.0 => (x, y, w, h),
            // A point: a small area around it.
            _ => (x - 12.0, y - 12.0, 24.0, 24.0),
        },
        None => {
            return Err(Error::Model(
                "`point_out` needs `element` or `x`/`y`".into(),
            ))
        }
    };
    let label = input
        .get("label")
        .and_then(Value::as_str)
        .map(|l| {
            let max = if shape == MarkShape::Note { 120 } else { 40 };
            crate::observation::truncate(l.trim(), max).into_owned()
        })
        .filter(|l| !l.is_empty());
    Ok(Mark {
        shape,
        x,
        y,
        width,
        height,
        label,
        seconds: num("seconds").map_or(0.0, |s| s.clamp(2.0, 60.0)),
    })
}

/// Convert a planner tool call into an [`Action`].
pub fn parse_tool_call(name: &str, input: &Value) -> Result<Action> {
    if let Value::String(raw) = input {
        // Providers pass malformed argument JSON through as a string.
        return Err(Error::Model(format!(
            "arguments were not valid JSON: {raw}"
        )));
    }
    let missing_target = || Error::Model(format!("`{name}` needs `element` or `x`/`y`"));
    Ok(match name {
        "click" => Action::Click {
            target: target_from(input, "").ok_or_else(missing_target)?,
            button: match input.get("button").and_then(Value::as_str) {
                Some("right") => MouseButton::Right,
                Some("middle") => MouseButton::Middle,
                _ => MouseButton::Left,
            },
            count: input
                .get("count")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .clamp(1, 3) as u8,
            with: str_list(input, "with").unwrap_or_default(),
        },
        "type_text" => Action::TypeText {
            text: str_field(input, "text")?,
            target: target_from(input, ""),
            submit: input
                .get("submit")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        },
        "press_keys" => Action::PressKeys {
            keys: str_list(input, "keys")?,
        },
        "select_menu" => Action::SelectMenu {
            path: str_list(input, "path")?,
        },
        "focus_window" => Action::FocusWindow {
            title: str_field(input, "title")?,
        },
        "scroll" => Action::Scroll {
            target: target_from(input, ""),
            dx: input.get("dx").and_then(Value::as_f64).unwrap_or(0.0),
            dy: input.get("dy").and_then(Value::as_f64).unwrap_or(0.0),
        },
        "drag" => Action::Drag {
            from: target_from(input, "from_").ok_or_else(missing_target)?,
            to: target_from(input, "to_").ok_or_else(missing_target)?,
        },
        "open_app" => Action::OpenApp {
            name: str_field(input, "name")?,
        },
        "open_url" => Action::OpenUrl {
            url: str_field(input, "url")?,
        },
        "wait" => Action::Wait {
            ms: input
                .get("ms")
                .and_then(Value::as_u64)
                .unwrap_or(500)
                .clamp(50, 5000),
        },
        "done" => Action::Done {
            summary: str_field(input, "summary").unwrap_or_default(),
            hang_up: input
                .get("hang_up")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        },
        "ask_user" => Action::AskUser {
            question: str_field(input, "question")?,
        },
        // Names models reach for out of habit.
        "double_click" | "triple_click" | "left_click" | "right_click" | "middle_click" => {
            let mut input = input.clone();
            if let Some(o) = input.as_object_mut() {
                let (button, count) = match name {
                    "double_click" => ("left", 2),
                    "triple_click" => ("left", 3),
                    "right_click" => ("right", 1),
                    "middle_click" => ("middle", 1),
                    _ => ("left", 1),
                };
                o.entry("button").or_insert(json!(button));
                o.entry("count").or_insert(json!(count));
            }
            return parse_tool_call("click", &input);
        }
        other => {
            let names: Vec<String> = tool_specs().into_iter().map(|t| t.name).collect();
            return Err(Error::Model(format!(
                "there is no tool `{other}`; the tools are: {}",
                names.join(", ")
            )));
        }
    })
}

/// Models sometimes give the id of the next line. Why a click is refused: the
/// name it comes with is that of other elements, and not of this one.
pub fn wrong_id(input: &Value, obs: &Observation) -> Option<String> {
    let Target::Element { element } = target_from(input, "")? else {
        return None;
    };
    let words = |s: &str| -> Vec<String> {
        s.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(Into::into)
            .collect()
    };
    let said = words(input.get("name")?.as_str()?);
    let within = |a: &[String], b: &[String]| !a.is_empty() && a.iter().all(|w| b.contains(w));
    let fits = |e: &UiElement| {
        within(&said, &words(&e.label()))
            || within(&words(e.name.as_deref().unwrap_or_default()), &said)
    };
    let e = obs.element(element)?;
    // Without a name, or signs only ("+"), there is nothing to compare.
    if said.is_empty() || words(e.name.as_deref()?).is_empty() || fits(e) {
        return None;
    }
    let others: Vec<String> = obs
        .elements
        .iter()
        .chain(&obs.beyond)
        .filter(|o| o.is_interactive() && fits(o))
        .take(3)
        .map(|o| format!("[{}] {}", o.id, o.label()))
        .collect();
    (!others.is_empty()).then(|| {
        format!(
            "not clicked: [{element}] is {}; by that name there is {}",
            e.label(),
            others.join(", ")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_click_on_the_line_next_to_the_one_named_is_refused() {
        use crate::observation::tests::{el, sample};
        let mut obs = sample();
        let at = obs.elements[2].frame;
        obs.elements[2] = el(2, "link", "Otacos M à composer €9.20", at);
        obs.elements[3] = el(3, "link", "Otacos L à composer €11.70", at);
        let click = |id: u32, name: &str| wrong_id(&json!({"element": id, "name": name}), &obs);
        let why = click(2, "Otacos L à composer").unwrap();
        assert!(why.contains("[3] link"), "{why}");
        for (id, name) in [
            (3, "Otacos L"),
            (3, "Otacos L à composer €11.70 link"),
            (2, "the item"),
            (2, "+"),
        ] {
            assert_eq!(click(id, name), None, "{name}");
        }
        assert_eq!(wrong_id(&json!({"element": 2}), &obs), None);
    }

    #[test]
    fn an_id_copied_with_its_brackets_is_understood() {
        let target = target_from(&json!({"element": "[12]"}), "");
        assert_eq!(target, Some(Target::Element { element: 12 }));
        assert_eq!(target_from(&json!({"element": "Send"}), ""), None);
    }

    #[test]
    fn every_spec_parses_minimal_input() {
        let cases = [
            ("click", json!({"element": 3})),
            (
                "type_text",
                json!({"text": "hi", "element": 1, "submit": true}),
            ),
            ("press_keys", json!({"keys": ["cmd", "t"]})),
            ("scroll", json!({"dy": 300})),
            ("drag", json!({"from_element": 1, "to_x": 10, "to_y": 20})),
            ("open_app", json!({"name": "Safari"})),
            ("select_menu", json!({"path": ["File", "Save"]})),
            ("focus_window", json!({"title": "Inbox"})),
            ("open_url", json!({"url": "https://example.com"})),
            ("wait", json!({"ms": 10})),
            ("done", json!({"summary": "ok"})),
            ("ask_user", json!({"question": "which one?"})),
        ];
        let names: Vec<_> = tool_specs().into_iter().map(|t| t.name).collect();
        for (name, input) in cases {
            assert!(names.iter().any(|n| n == name), "{name} has no spec");
            parse_tool_call(name, &input).unwrap_or_else(|e| panic!("{name}: {e}"));
        }
        assert_eq!(
            parse_tool_call("wait", &json!({"ms": 10})).unwrap(),
            Action::Wait { ms: 50 }
        );
    }

    #[test]
    fn habitual_click_names_are_clicks() {
        assert_eq!(
            parse_tool_call("triple_click", &json!({"element": 4})).unwrap(),
            Action::Click {
                target: Target::Element { element: 4 },
                button: MouseButton::Left,
                count: 3,
                with: vec![],
            }
        );
        let held = json!({"element": 4, "with": ["cmd"]});
        let held = parse_tool_call("click", &held).unwrap();
        assert_eq!(held.describe(None), "cmd+click element #4");
        let e = parse_tool_call("move_placeholder", &json!({})).unwrap_err();
        assert!(e.to_string().contains("type_text"), "{e}");
    }

    #[test]
    fn done_can_hang_up() {
        assert_eq!(
            parse_tool_call("done", &json!({"summary": "", "hang_up": true})).unwrap(),
            Action::Done {
                summary: String::new(),
                hang_up: true
            }
        );
    }

    #[test]
    fn click_without_target_is_an_error() {
        assert!(parse_tool_call("click", &json!({})).is_err());
        assert!(parse_tool_call("nope", &json!({})).is_err());
    }

    #[test]
    fn point_out_places_the_mark_on_the_element() {
        let obs = crate::observation::tests::sample();
        let f = obs.element(2).unwrap().frame;
        let m = mark_from(
            &json!({"element": 2, "shape": "arrow", "label": "Ici"}),
            &obs,
        )
        .unwrap();
        assert_eq!((m.x, m.y, m.width, m.height), (f.x, f.y, f.w, f.h));
        assert_eq!(m.shape, MarkShape::Arrow);
        assert_eq!(m.label.as_deref(), Some("Ici"));
        assert_eq!(m.seconds, 0.0, "stays until cleared");
        let n = mark_from(&json!({"element": 2, "shape": "note", "label": "Clique ici puis valide", "seconds": 5}), &obs).unwrap();
        assert_eq!((n.shape, n.seconds), (MarkShape::Note, 5.0));
        let p = mark_from(&json!({"x": 100, "y": 50}), &obs).unwrap();
        assert_eq!((p.x, p.y, p.shape), (88.0, 38.0, MarkShape::Circle));
        assert!(mark_from(&json!({"element": 999}), &obs).is_err());
        assert!(tool_specs().iter().any(|t| t.name == POINT_OUT));
    }
}
