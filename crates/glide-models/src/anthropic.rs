//! Anthropic Messages API.

use crate::sse::SseEvent;
use crate::stream::{drive, error_for_status, parse_args, Mapper};
use async_trait::async_trait;
use futures::stream::BoxStream;
use glide_core::model::{
    ChatMessage, ContentPart, LanguageModel, ModelEvent, ModelRequest, Role, StopReason, Usage,
};
use glide_core::{Error, Result};
use serde_json::{json, Value};
use std::collections::HashMap;

const DEFAULT_BASE: &str = "https://api.anthropic.com";
const API_VERSION: &str = "2023-06-01";
/// Actions must start quickly: at `low`, Claude skips thinking on most requests.
/// Without it the API thinks at length before every step.
const DEFAULT_EFFORT: &str = "low";
/// Thinking counts towards `max_tokens`; keep it from cutting an action short.
const THINKING_ROOM: u32 = 4096;

pub struct AnthropicModel {
    client: reqwest::Client,
    api_key: String,
    model: String,
    id: String,
    base: String,
    max_tokens: u32,
    vision: bool,
    effort: Option<String>,
    /// The API refused `thinking: between_tools` once: no longer sent.
    thinks_anyway: std::sync::atomic::AtomicBool,
}

impl AnthropicModel {
    pub fn new(
        api_key: String,
        model: String,
        base_url: Option<String>,
        max_tokens: u32,
        vision: bool,
        effort: Option<String>,
    ) -> Result<Self> {
        let base = base_url.unwrap_or_else(|| DEFAULT_BASE.into());
        let base = base.trim_end_matches('/');
        let base = base.strip_suffix("/v1").unwrap_or(base).to_string();
        let effort = takes_effort(&model).then(|| effort.unwrap_or_else(|| DEFAULT_EFFORT.into()));
        Ok(Self {
            client: crate::http_client()?,
            id: format!("anthropic/{model}"),
            api_key,
            model,
            base,
            max_tokens,
            vision,
            effort,
            thinks_anyway: Default::default(),
        })
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.client
            .request(method, format!("{}{path}", self.base))
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", API_VERSION)
    }
}

#[async_trait]
impl LanguageModel for AnthropicModel {
    fn id(&self) -> &str {
        &self.id
    }

    fn supports_vision(&self) -> bool {
        self.vision
    }

    async fn stream(&self, req: ModelRequest) -> Result<BoxStream<'static, Result<ModelEvent>>> {
        use std::sync::atomic::Ordering;
        let mut body = build_body(&self.model, self.max_tokens, self.effort.as_deref(), &req);
        if self.thinks_anyway.load(Ordering::Relaxed) {
            if let Some(b) = body.as_object_mut() {
                b.remove("thinking");
            }
        }
        loop {
            let resp = self
                .request(reqwest::Method::POST, "/v1/messages")
                .json(&body)
                .send()
                .await
                .map_err(|e| Error::Connection(format!("anthropic request failed: {e}")))?;
            if resp.status().is_success() {
                return Ok(drive(resp, AnthropicMapper::default()));
            }
            let err = error_for_status("anthropic", resp).await;
            // Turning thinking off is the newest part of the request: if the
            // API will not have it, go on without it rather than fail.
            let refused =
                matches!(&err, Error::Model(m) if m.contains("HTTP 400") && m.contains("thinking"));
            let dropped = refused
                && body
                    .as_object_mut()
                    .and_then(|b| b.remove("thinking"))
                    .is_some();
            if !dropped {
                return Err(err);
            }
            tracing::warn!(
                "anthropic: thinking cannot be turned off here ({err}); going on with it"
            );
            self.thinks_anyway.store(true, Ordering::Relaxed);
        }
    }

    async fn warm_up(&self) {
        let r = self
            .request(reqwest::Method::GET, "/v1/models?limit=1")
            .send()
            .await;
        if let Err(e) = r {
            tracing::debug!("anthropic warm-up failed: {e}");
        }
    }
}

/// The `thinking` setting that turns thinking off, for the models that think
/// unless told not to and accept to be told.
fn no_thinking(model: &str) -> Option<&'static str> {
    if model.starts_with("claude-sonnet-5-5") {
        Some("between_tools")
    } else if model.starts_with("claude-haiku-5-5") {
        Some("disabled")
    } else {
        None
    }
}

/// Models from before the `effort` setting, which refuse it.
fn takes_effort(model: &str) -> bool {
    ![
        "claude-3",
        "haiku-4",
        "sonnet-4-0",
        "sonnet-4-2",
        "sonnet-4-5",
        "opus-4-0",
        "opus-4-1",
        "opus-4-2",
    ]
    .iter()
    .any(|old| model.contains(old))
}

pub(crate) fn build_body(
    model: &str,
    default_max_tokens: u32,
    effort: Option<&str>,
    req: &ModelRequest,
) -> Value {
    let max_tokens = if req.max_tokens > 0 {
        req.max_tokens
    } else {
        default_max_tokens
    };
    let mut body = json!({
        "model": model,
        "max_tokens": max_tokens,
        "stream": true,
        "messages": req.messages.iter().map(message_json).collect::<Vec<_>>(),
    });
    if let Some(effort) = effort {
        body["output_config"] = json!({ "effort": effort });
        body["max_tokens"] = json!(max_tokens.saturating_add(THINKING_ROOM));
        // Each step is one quick decision: no thinking before or between the
        // calls, which is the first token sooner. Accepted up to `high`.
        if let Some(off) =
            no_thinking(model).filter(|_| matches!(effort, "low" | "medium" | "high"))
        {
            body["thinking"] = json!({"type": off});
        }
    }
    // `tool_choice: any` would save Haiku the sentence it sometimes writes
    // before acting, but it then picks wrong options where it has to compare.
    // The history up to the previous turn is the same in the next request
    // (only the latest screen changes): cache it, so that each step reads
    // only what is new. The system prompt and the tools take two breakpoints.
    let users: Vec<usize> = req
        .messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == Role::User)
        .map(|(i, _)| i)
        .collect();
    if let Some(&i) = users.iter().rev().nth(1) {
        if let Some(last) = body["messages"][i]["content"]
            .as_array_mut()
            .and_then(|c| c.last_mut())
        {
            last["cache_control"] = json!({"type": "ephemeral"});
        }
    }
    if !req.system.is_empty() {
        body["system"] = json!([{
            "type": "text",
            "text": req.system,
            "cache_control": {"type": "ephemeral"}
        }]);
    }
    if !req.tools.is_empty() {
        let mut tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                json!({"name": t.name, "description": t.description, "input_schema": t.input_schema})
            })
            .collect();
        if let Some(last) = tools.last_mut() {
            last["cache_control"] = json!({"type": "ephemeral"});
        }
        body["tools"] = Value::Array(tools);
    }
    if let Some(t) = req.temperature {
        body["temperature"] = json!(t);
    }
    body
}

fn message_json(m: &ChatMessage) -> Value {
    let role = match m.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };
    // The API requires tool_result blocks to come first in a user turn.
    let (results, others): (Vec<&ContentPart>, Vec<&ContentPart>) = m
        .content
        .iter()
        .partition(|p| matches!(p, ContentPart::ToolResult { .. }));
    let content: Vec<Value> = results
        .into_iter()
        .chain(others)
        .filter_map(part_json)
        .collect();
    json!({"role": role, "content": content})
}

fn part_json(p: &ContentPart) -> Option<Value> {
    Some(match p {
        ContentPart::Text { text } if text.is_empty() => return None,
        ContentPart::Text { text } => json!({"type": "text", "text": text}),
        ContentPart::Image {
            media_type,
            data_b64,
        } => json!({
            "type": "image",
            "source": {"type": "base64", "media_type": media_type, "data": data_b64}
        }),
        ContentPart::ToolUse { id, name, input } => {
            let input = match input {
                Value::Object(_) => input.clone(),
                Value::String(raw) => json!({"raw_arguments": raw}),
                _ => json!({}),
            };
            json!({"type": "tool_use", "id": id, "name": name, "input": input})
        }
        ContentPart::ToolResult {
            tool_use_id,
            content,
            is_error,
        } => json!({
            "type": "tool_result",
            "tool_use_id": tool_use_id,
            "content": content,
            "is_error": is_error
        }),
    })
}

enum Block {
    Text,
    Tool {
        id: String,
        name: String,
        json: String,
    },
    Other,
}

#[derive(Default)]
pub(crate) struct AnthropicMapper {
    blocks: HashMap<u64, Block>,
    usage: Usage,
    stop_reason: Option<StopReason>,
    done: bool,
}

fn u64_at(v: &Value, ptr: &str) -> u64 {
    v.pointer(ptr).and_then(Value::as_u64).unwrap_or(0)
}

impl Mapper for AnthropicMapper {
    fn on_event(&mut self, ev: &SseEvent) -> Result<Vec<ModelEvent>> {
        if self.done {
            return Ok(vec![]);
        }
        let v: Value = serde_json::from_str(&ev.data)
            .map_err(|e| Error::Model(format!("anthropic: bad event JSON ({e}): {}", ev.data)))?;
        let kind = v
            .get("type")
            .and_then(Value::as_str)
            .or(ev.event.as_deref())
            .unwrap_or("");
        let mut out = Vec::new();
        match kind {
            "message_start" => {
                let u = &v["message"]["usage"];
                self.usage.input_tokens =
                    u64_at(u, "/input_tokens") + u64_at(u, "/cache_creation_input_tokens");
                self.usage.cache_read_tokens = u64_at(u, "/cache_read_input_tokens");
                self.usage.output_tokens = u64_at(u, "/output_tokens");
            }
            "content_block_start" => {
                let index = u64_at(&v, "/index");
                let cb = &v["content_block"];
                let block = match cb.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = cb
                            .get("text")
                            .and_then(Value::as_str)
                            .filter(|t| !t.is_empty())
                        {
                            out.push(ModelEvent::TextDelta(t.to_string()));
                        }
                        Block::Text
                    }
                    Some("tool_use") => Block::Tool {
                        id: cb["id"].as_str().unwrap_or_default().to_string(),
                        name: cb["name"].as_str().unwrap_or_default().to_string(),
                        json: String::new(),
                    },
                    _ => Block::Other,
                };
                self.blocks.insert(index, block);
            }
            "content_block_delta" => {
                let index = u64_at(&v, "/index");
                let d = &v["delta"];
                match (
                    d.get("type").and_then(Value::as_str),
                    self.blocks.get_mut(&index),
                ) {
                    (Some("text_delta"), _) => {
                        if let Some(t) = d
                            .get("text")
                            .and_then(Value::as_str)
                            .filter(|t| !t.is_empty())
                        {
                            out.push(ModelEvent::TextDelta(t.to_string()));
                        }
                    }
                    (Some("input_json_delta"), Some(Block::Tool { json, .. })) => {
                        json.push_str(d.get("partial_json").and_then(Value::as_str).unwrap_or(""));
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let index = u64_at(&v, "/index");
                if let Some(Block::Tool { id, name, json }) = self.blocks.remove(&index) {
                    out.push(ModelEvent::ToolCall {
                        id,
                        name,
                        input: parse_args(&json),
                    });
                }
            }
            "message_delta" => {
                if let Some(r) = v.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    if r == "refusal" {
                        // Not an answer: without this the task would look done.
                        let why = v
                            .pointer("/delta/stop_details/category")
                            .and_then(Value::as_str)
                            .map(|c| format!(" ({c})"))
                            .unwrap_or_default();
                        return Err(Error::Model(format!("Claude declined this request{why}")));
                    }
                    self.stop_reason = Some(match r {
                        "end_turn" => StopReason::EndTurn,
                        "tool_use" => StopReason::ToolUse,
                        "max_tokens" => StopReason::MaxTokens,
                        other => StopReason::Other(other.to_string()),
                    });
                }
                if let Some(o) = v.pointer("/usage/output_tokens").and_then(Value::as_u64) {
                    self.usage.output_tokens = o;
                }
            }
            "message_stop" => {
                self.done = true;
                out.push(ModelEvent::Done {
                    usage: self.usage,
                    stop_reason: self.stop_reason.clone().unwrap_or(StopReason::EndTurn),
                });
            }
            "error" => {
                let msg = v
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or(ev.data.as_str());
                let ty = v
                    .pointer("/error/type")
                    .and_then(Value::as_str)
                    .unwrap_or("error");
                let text = format!("anthropic {ty}: {msg}");
                return Err(if matches!(ty, "overloaded_error" | "api_error") {
                    Error::Connection(text)
                } else {
                    Error::Model(text)
                });
            }
            _ => {} // ping and future event types
        }
        Ok(out)
    }

    fn on_end(&mut self) -> Result<Vec<ModelEvent>> {
        if self.done {
            Ok(vec![])
        } else {
            Err(Error::Connection(
                "anthropic stream ended before message_stop".into(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::run_fixture;
    use glide_core::model::ToolSpec;

    const FIXTURE: &str = r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"claude-sonnet-5-5","stop_reason":null,"usage":{"input_tokens":12,"cache_creation_input_tokens":3,"cache_read_input_tokens":900,"output_tokens":1}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

event: ping
data: {"type": "ping"}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Opening "}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Mail."}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"click","input":{}}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"elem"}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"ent\": 4}"}}

event: content_block_stop
data: {"type":"content_block_stop","index":1}

event: content_block_start
data: {"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_2","name":"wait","input":{}}}

event: content_block_stop
data: {"type":"content_block_stop","index":2}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":42}}

event: message_stop
data: {"type":"message_stop"}

"#;

    #[test]
    fn maps_text_and_tool_calls() {
        // Split in awkward places to exercise buffering.
        let (a, rest) = FIXTURE.split_at(137);
        let (b, c) = rest.split_at(911);
        let evs: Vec<_> = run_fixture(AnthropicMapper::default(), &[a, b, c])
            .into_iter()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            evs,
            vec![
                ModelEvent::TextDelta("Opening ".into()),
                ModelEvent::TextDelta("Mail.".into()),
                ModelEvent::ToolCall {
                    id: "toolu_1".into(),
                    name: "click".into(),
                    input: json!({"element": 4})
                },
                ModelEvent::ToolCall {
                    id: "toolu_2".into(),
                    name: "wait".into(),
                    input: json!({})
                },
                ModelEvent::Done {
                    usage: Usage {
                        input_tokens: 15,
                        output_tokens: 42,
                        cache_read_tokens: 900
                    },
                    stop_reason: StopReason::ToolUse
                },
            ]
        );
    }

    #[test]
    fn tool_call_emitted_at_block_stop_not_at_message_end() {
        let stop_at = FIXTURE
            .find(r#"{"type":"content_block_stop","index":1}"#)
            .unwrap();
        let end_of_event = stop_at + FIXTURE[stop_at..].find("\n\n").unwrap() + 2;
        let mut pump = crate::stream::Pump::new(AnthropicMapper::default());
        let evs = pump.feed(&FIXTURE.as_bytes()[..end_of_event]);
        assert!(
            matches!(evs.last(), Some(Ok(ModelEvent::ToolCall { name, .. })) if name == "click")
        );
    }

    #[test]
    fn error_event_and_truncated_stream() {
        let err = run_fixture(
            AnthropicMapper::default(),
            &["event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n"],
        );
        assert_eq!(err.len(), 1);
        assert!(err[0]
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("Overloaded"));

        let cut = run_fixture(AnthropicMapper::default(), &[&FIXTURE[..400]]);
        assert!(cut.last().unwrap().is_err());
    }

    #[test]
    fn request_body() {
        let req = ModelRequest {
            system: "sys".into(),
            messages: vec![
                ChatMessage::user_text("goal"),
                ChatMessage {
                    role: Role::Assistant,
                    content: vec![ContentPart::ToolUse {
                        id: "t1".into(),
                        name: "click".into(),
                        input: json!({"element": 1}),
                    }],
                },
                ChatMessage {
                    role: Role::User,
                    content: vec![
                        ContentPart::Text {
                            text: "screen".into(),
                        },
                        ContentPart::Image {
                            media_type: "image/png".into(),
                            data_b64: "AAA".into(),
                        },
                        ContentPart::ToolResult {
                            tool_use_id: "t1".into(),
                            content: "ok".into(),
                            is_error: false,
                        },
                        ContentPart::Text {
                            text: String::new(),
                        },
                    ],
                },
            ],
            tools: vec![
                ToolSpec {
                    name: "a".into(),
                    description: "A".into(),
                    input_schema: json!({"type":"object"}),
                },
                ToolSpec {
                    name: "b".into(),
                    description: "B".into(),
                    input_schema: json!({"type":"object"}),
                },
            ],
            max_tokens: 0,
            temperature: Some(0.0),
        };
        let b = build_body("claude-x", 2048, None, &req);
        assert_eq!(b["max_tokens"], 2048);
        assert!(b.get("output_config").is_none());
        assert_eq!(b["stream"], true);
        assert_eq!(b["system"][0]["cache_control"]["type"], "ephemeral");
        assert!(b["tools"][0].get("cache_control").is_none());
        assert_eq!(b["tools"][1]["cache_control"]["type"], "ephemeral");
        let last = &b["messages"][2]["content"];
        assert_eq!(last.as_array().unwrap().len(), 3, "empty text dropped");
        assert_eq!(last[0]["type"], "tool_result");
        assert_eq!(last[1]["type"], "text");
        assert_eq!(last[2]["source"]["media_type"], "image/png");
        assert_eq!(b["messages"][1]["content"][0]["input"]["element"], 1);

        assert!(b.get("thinking").is_none());
        // The earlier user turn is cached for the next request, not the last.
        assert_eq!(
            b["messages"][0]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert!(last[2].get("cache_control").is_none());

        let b = build_body("claude-sonnet-5-5", 2048, Some("low"), &req);
        assert_eq!(b["output_config"]["effort"], "low");
        assert_eq!(b["max_tokens"], 2048 + THINKING_ROOM);
        assert_eq!(b["thinking"]["type"], "between_tools");
        let b = build_body("claude-opus-5-5", 2048, Some("low"), &req);
        assert!(b.get("thinking").is_none());
    }

    /// A server that refuses `thinking` once, then answers; returns the bodies.
    fn refusing_server() -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut bodies = Vec::new();
            for _ in 0..2 {
                let (c, _) = server.accept().unwrap();
                let mut r = BufReader::new(c);
                let mut len = 0;
                loop {
                    let mut line = String::new();
                    r.read_line(&mut line).unwrap();
                    if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0; len];
                r.read_exact(&mut body).unwrap();
                let body = String::from_utf8(body).unwrap();
                let mut c = r.into_inner();
                if body.contains("between_tools") {
                    let msg =
                        r#"{"error":{"message":"thinking.type: between_tools is not supported"}}"#;
                    let _ = write!(c, "HTTP/1.1 400 Bad Request\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{msg}", msg.len());
                } else {
                    let sse = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
                    let _ = write!(c, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{sse}", sse.len());
                }
                bodies.push(body);
                if !bodies.last().unwrap().contains("between_tools") {
                    break;
                }
            }
            bodies
        });
        (url, handle)
    }

    #[tokio::test]
    async fn goes_on_thinking_where_it_cannot_be_turned_off() {
        let (url, server) = refusing_server();
        let m = AnthropicModel::new(
            "k".into(),
            "claude-sonnet-5-5".into(),
            Some(url),
            512,
            true,
            None,
        )
        .unwrap();
        let req = ModelRequest {
            system: "s".into(),
            messages: vec![ChatMessage::user_text("hi")],
            tools: vec![],
            max_tokens: 0,
            temperature: None,
        };
        assert!(m.stream(req).await.is_ok());
        let bodies = server.join().unwrap();
        assert_eq!(bodies.len(), 2);
        assert!(bodies[0].contains("between_tools"));
        assert!(!bodies[1].contains("thinking"));
        assert!(m.thinks_anyway.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn fast_by_default_where_supported() {
        let effort = |model: &str, e: Option<&str>| {
            let e = e.map(String::from);
            AnthropicModel::new("k".into(), model.into(), None, 2048, true, e)
                .unwrap()
                .effort
        };
        assert_eq!(effort("claude-sonnet-5-5", None).as_deref(), Some("low"));
        assert_eq!(
            effort("claude-opus-5-5", Some("high")).as_deref(),
            Some("high")
        );
        assert_eq!(effort("claude-haiku-5-5", None).as_deref(), Some("low"));
        assert_eq!(effort("claude-haiku-4-5", Some("low")), None);
        assert_eq!(effort("claude-sonnet-4-5-20250929", None), None);
    }

    #[test]
    fn refusal_is_an_error() {
        let evs = run_fixture(
            AnthropicMapper::default(),
            &["event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\",\"stop_details\":{\"type\":\"refusal\",\"category\":\"cyber\"}}}\n\n"],
        );
        let e = evs[0].as_ref().unwrap_err().to_string();
        assert!(e.contains("declined") && e.contains("cyber"), "{e}");
    }
}
