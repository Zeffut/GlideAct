//! Tool definitions exposed to the planner, and parsing of tool calls into [`Action`]s.
//!
//! Targets are flattened into each tool's input (`element`, or `x`/`y`) because
//! models fill flat schemas more reliably and with fewer tokens than nested ones.

use crate::action::{Action, MouseButton, Target};
use crate::model::ToolSpec;
use crate::{Error, Result};
use serde_json::{json, Value};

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
                    "button": {"type": "string", "enum": ["left", "right", "middle"]},
                    "count": {"type": "integer", "minimum": 1, "maximum": 3, "description": "2 = double-click"}
                }),
                &[],
            ),
        ),
        spec(
            "type_text",
            "Type text. If an element/point is given it is clicked first to focus it.",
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
            "open_url",
            "Open a URL in the default browser.",
            json!({"type": "object", "properties": {"url": {"type": "string"}}, "required": ["url"]}),
        ),
        spec(
            "wait",
            "Wait for the UI (page load, animation). Max 5000 ms.",
            json!({"type": "object", "properties": {"ms": {"type": "integer", "minimum": 50, "maximum": 5000}}, "required": ["ms"]}),
        ),
        spec(
            "done",
            "The task is complete. Summary is shown/spoken to the user: one short sentence, in the user's language.",
            json!({"type": "object", "properties": {"summary": {"type": "string"}}, "required": ["summary"]}),
        ),
        spec(
            "ask_user",
            "Ask the user a short question when the request is ambiguous or information is missing.",
            json!({"type": "object", "properties": {"question": {"type": "string"}}, "required": ["question"]}),
        ),
    ]
}

fn target_from(input: &Value, prefix: &str) -> Option<Target> {
    let get = |k: &str| input.get(format!("{prefix}{k}"));
    if let Some(id) = get("element").and_then(Value::as_u64) {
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
            keys: input
                .get("keys")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|k| k.as_str().map(str::to_string))
                        .collect::<Vec<_>>()
                })
                .filter(|k| !k.is_empty())
                .ok_or_else(|| Error::Model("press_keys needs `keys`".into()))?,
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
        },
        "ask_user" => Action::AskUser {
            question: str_field(input, "question")?,
        },
        other => return Err(Error::Model(format!("unknown tool `{other}`"))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn click_without_target_is_an_error() {
        assert!(parse_tool_call("click", &json!({})).is_err());
        assert!(parse_tool_call("nope", &json!({})).is_err());
    }
}
