//! OpenAI Chat Completions and compatible servers.

use crate::sse::SseEvent;
use crate::stream::{drive, error_for_status, parse_args, Mapper};
use async_trait::async_trait;
use futures::stream::BoxStream;
use glide_core::model::{
    ChatMessage, ContentPart, LanguageModel, ModelEvent, ModelRequest, Role, StopReason, Usage,
};
use glide_core::{Error, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;

const DEFAULT_BASE: &str = "https://api.openai.com/v1";

pub struct OpenAiCompatModel {
    client: reqwest::Client,
    api_key: Option<String>,
    model: String,
    id: String,
    base: String,
    max_tokens: u32,
    vision: bool,
}

impl OpenAiCompatModel {
    /// `api_key` is optional: local servers (Ollama, vLLM, LM Studio) need none.
    pub fn new(
        api_key: Option<String>,
        model: String,
        base_url: Option<String>,
        max_tokens: u32,
        vision: bool,
    ) -> Result<Self> {
        let base = base_url
            .as_deref()
            .unwrap_or(DEFAULT_BASE)
            .trim_end_matches('/')
            .to_string();
        let id = match base_url {
            None => format!("openai/{model}"),
            Some(_) => format!("{}/{model}", crate::host_of(&base)),
        };
        Ok(Self {
            client: crate::http_client()?,
            api_key,
            model,
            id,
            base,
            max_tokens,
            vision,
        })
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let rb = self.client.request(method, format!("{}{path}", self.base));
        match &self.api_key {
            Some(k) => rb.bearer_auth(k),
            None => rb,
        }
    }
}

#[async_trait]
impl LanguageModel for OpenAiCompatModel {
    fn id(&self) -> &str {
        &self.id
    }

    fn supports_vision(&self) -> bool {
        self.vision
    }

    async fn stream(&self, req: ModelRequest) -> Result<BoxStream<'static, Result<ModelEvent>>> {
        let body = build_body(&self.model, self.max_tokens, &req);
        let resp = self
            .request(reqwest::Method::POST, "/chat/completions")
            .json(&body)
            .send()
            .await
            .map_err(|e| Error::Connection(format!("{} request failed: {e}", self.id)))?;
        if !resp.status().is_success() {
            return Err(error_for_status(&self.id, resp).await);
        }
        Ok(drive(resp, OpenAiMapper::default()))
    }

    async fn warm_up(&self) {
        if let Err(e) = self.request(reqwest::Method::GET, "/models").send().await {
            tracing::debug!("{} warm-up failed: {e}", self.id);
        }
    }
}

pub(crate) fn build_body(model: &str, default_max_tokens: u32, req: &ModelRequest) -> Value {
    let max_tokens = if req.max_tokens > 0 {
        req.max_tokens
    } else {
        default_max_tokens
    };
    let mut messages = Vec::with_capacity(req.messages.len() + 1);
    if !req.system.is_empty() {
        messages.push(json!({"role": "system", "content": req.system}));
    }
    for m in &req.messages {
        push_message(&mut messages, m);
    }
    let mut body = json!({
        "model": model,
        "messages": messages,
        "stream": true,
        "stream_options": {"include_usage": true},
        "max_tokens": max_tokens,
    });
    if !req.tools.is_empty() {
        body["tools"] = req
            .tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {"name": t.name, "description": t.description, "parameters": t.input_schema}
                })
            })
            .collect();
    }
    if let Some(t) = req.temperature {
        body["temperature"] = json!(t);
    }
    body
}

fn push_message(out: &mut Vec<Value>, m: &ChatMessage) {
    match m.role {
        Role::Assistant => {
            let text: Vec<&str> = m
                .content
                .iter()
                .filter_map(|p| match p {
                    ContentPart::Text { text } if !text.is_empty() => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            let calls: Vec<Value> = m
                .content
                .iter()
                .filter_map(|p| match p {
                    ContentPart::ToolUse { id, name, input } => {
                        let arguments = match input {
                            Value::String(raw) => raw.clone(),
                            other => other.to_string(),
                        };
                        Some(json!({
                            "id": id,
                            "type": "function",
                            "function": {"name": name, "arguments": arguments}
                        }))
                    }
                    _ => None,
                })
                .collect();
            let mut msg = json!({
                "role": "assistant",
                "content": if text.is_empty() { Value::Null } else { Value::String(text.join("\n\n")) },
            });
            if !calls.is_empty() {
                msg["tool_calls"] = Value::Array(calls);
            }
            out.push(msg);
        }
        Role::User => {
            // Tool results must directly follow the assistant message that
            // requested them, so they go before any user text.
            for p in &m.content {
                if let ContentPart::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } = p
                {
                    let content = if *is_error {
                        format!("Error: {content}")
                    } else {
                        content.clone()
                    };
                    out.push(
                        json!({"role": "tool", "tool_call_id": tool_use_id, "content": content}),
                    );
                }
            }
            let parts: Vec<&ContentPart> = m
                .content
                .iter()
                .filter(|p| match p {
                    ContentPart::Text { text } => !text.is_empty(),
                    ContentPart::Image { .. } => true,
                    _ => false,
                })
                .collect();
            if parts.is_empty() {
                return;
            }
            let has_image = parts.iter().any(|p| matches!(p, ContentPart::Image { .. }));
            let content =
                if has_image {
                    Value::Array(
                    parts
                        .iter()
                        .map(|p| match p {
                            ContentPart::Image { media_type, data_b64 } => json!({
                                "type": "image_url",
                                "image_url": {"url": format!("data:{media_type};base64,{data_b64}")}
                            }),
                            ContentPart::Text { text } => json!({"type": "text", "text": text}),
                            _ => unreachable!("filtered above"),
                        })
                        .collect(),
                )
                } else {
                    // Plain string content: accepted by every compatible server.
                    Value::String(
                        parts
                            .iter()
                            .filter_map(|p| match p {
                                ContentPart::Text { text } => Some(text.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n\n"),
                    )
                };
            out.push(json!({"role": "user", "content": content}));
        }
    }
}

#[derive(Default)]
struct PartialCall {
    id: String,
    name: String,
    args: String,
}

#[derive(Default)]
pub(crate) struct OpenAiMapper {
    calls: BTreeMap<u64, PartialCall>,
    /// Indices below this have been emitted.
    emitted_below: u64,
    any_call: bool,
    usage: Usage,
    stop_reason: Option<StopReason>,
    done: bool,
}

impl OpenAiMapper {
    /// Emit every buffered call with index < `below`, in order.
    fn flush_below(&mut self, below: u64, out: &mut Vec<ModelEvent>) {
        let ready: Vec<u64> = self.calls.range(..below).map(|(k, _)| *k).collect();
        for idx in ready {
            let c = self.calls.remove(&idx).expect("key from range");
            let id = if c.id.is_empty() {
                format!("call_{idx}")
            } else {
                c.id
            };
            out.push(ModelEvent::ToolCall {
                id,
                name: c.name,
                input: parse_args(&c.args),
            });
            self.any_call = true;
        }
        self.emitted_below = self.emitted_below.max(below);
    }

    fn finish(&mut self, out: &mut Vec<ModelEvent>) {
        if self.done {
            return;
        }
        self.flush_below(u64::MAX, out);
        self.done = true;
        let stop_reason = self.stop_reason.clone().unwrap_or(if self.any_call {
            StopReason::ToolUse
        } else {
            StopReason::EndTurn
        });
        out.push(ModelEvent::Done {
            usage: self.usage,
            stop_reason,
        });
    }

    fn on_tool_delta(&mut self, d: &Value, out: &mut Vec<ModelEvent>) {
        let id = d
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        // Some servers omit `index`: infer it from the id (new id = new call).
        let index = match d.get("index").and_then(Value::as_u64) {
            Some(i) => i,
            None => {
                let last = self
                    .calls
                    .iter()
                    .next_back()
                    .map(|(k, c)| (*k, c.id.clone()));
                match (last, id) {
                    (Some((k, last_id)), Some(id)) if last_id != id => k + 1,
                    (Some((k, _)), _) => k,
                    (None, _) => self.emitted_below,
                }
            }
        };
        // A delta for a later call means every earlier call is complete.
        if index > self.emitted_below {
            self.flush_below(index, out);
        }
        let c = self.calls.entry(index).or_default();
        if let Some(id) = id {
            c.id = id.to_string();
        }
        if let Some(f) = d.get("function") {
            if let Some(n) = f.get("name").and_then(Value::as_str) {
                c.name.push_str(n);
            }
            if let Some(a) = f.get("arguments").and_then(Value::as_str) {
                c.args.push_str(a);
            }
        }
    }
}

impl Mapper for OpenAiMapper {
    fn on_event(&mut self, ev: &SseEvent) -> Result<Vec<ModelEvent>> {
        let mut out = Vec::new();
        if self.done {
            return Ok(out);
        }
        if ev.data.trim() == "[DONE]" {
            self.finish(&mut out);
            return Ok(out);
        }
        let v: Value = serde_json::from_str(&ev.data)
            .map_err(|e| Error::Model(format!("bad stream JSON ({e}): {}", ev.data)))?;
        if let Some(err) = v.get("error") {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string);
            return Err(Error::Model(msg.unwrap_or_else(|| err.to_string())));
        }
        if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
            let prompt = u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
            let cached = u
                .pointer("/prompt_tokens_details/cached_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            self.usage = Usage {
                input_tokens: prompt.saturating_sub(cached),
                output_tokens: u
                    .get("completion_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                cache_read_tokens: cached,
            };
        }
        let Some(choice) = v
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
        else {
            return Ok(out);
        };
        let delta = &choice["delta"];
        if let Some(t) = delta
            .get("content")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
        {
            out.push(ModelEvent::TextDelta(t.to_string()));
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for d in calls {
                self.on_tool_delta(d, &mut out);
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            // All calls are complete; the usage chunk and [DONE] may follow.
            self.flush_below(u64::MAX, &mut out);
            self.stop_reason = Some(match reason {
                "tool_calls" | "function_call" => StopReason::ToolUse,
                "stop" => {
                    if self.any_call {
                        StopReason::ToolUse
                    } else {
                        StopReason::EndTurn
                    }
                }
                "length" => StopReason::MaxTokens,
                other => StopReason::Other(other.to_string()),
            });
        }
        Ok(out)
    }

    fn on_end(&mut self) -> Result<Vec<ModelEvent>> {
        let mut out = Vec::new();
        if self.done {
            return Ok(out);
        }
        if self.stop_reason.is_some() {
            // Server closed without `[DONE]` (seen with some local servers).
            self.finish(&mut out);
            Ok(out)
        } else {
            Err(Error::Connection(
                "stream ended before a finish_reason".into(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::{run_fixture, Pump};
    use glide_core::model::ToolSpec;

    fn chunk(delta: Value, finish: Option<&str>) -> String {
        format!(
            "data: {}\n\n",
            json!({"id": "c1", "object": "chat.completion.chunk", "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
        )
    }

    fn fixture() -> Vec<String> {
        vec![
            chunk(json!({"role": "assistant", "content": ""}), None),
            chunk(json!({"content": "On it."}), None),
            chunk(
                json!({"tool_calls": [{"index": 0, "id": "call_a", "type": "function", "function": {"name": "click", "arguments": ""}}]}),
                None,
            ),
            chunk(
                json!({"tool_calls": [{"index": 0, "function": {"arguments": "{\"element\""}}]}),
                None,
            ),
            chunk(
                json!({"tool_calls": [{"index": 0, "function": {"arguments": ": 7}"}}]}),
                None,
            ),
            chunk(
                json!({"tool_calls": [{"index": 1, "id": "call_b", "type": "function", "function": {"name": "type_text", "arguments": "{\"text\":"}}]}),
                None,
            ),
            chunk(
                json!({"tool_calls": [{"index": 1, "function": {"arguments": "\"hi\", \"submit\": true}"}}]}),
                None,
            ),
            chunk(json!({}), Some("tool_calls")),
            format!(
                "data: {}\n\n",
                json!({"id": "c1", "choices": [], "usage": {"prompt_tokens": 1000, "completion_tokens": 30, "prompt_tokens_details": {"cached_tokens": 800}}})
            ),
            "data: [DONE]\n\n".to_string(),
        ]
    }

    #[test]
    fn parallel_tool_calls_stream_in_order() {
        let fx = fixture();
        let mut pump = Pump::new(OpenAiMapper::default());
        let mut per_chunk = Vec::new();
        for c in &fx {
            per_chunk.push(
                pump.feed(c.as_bytes())
                    .into_iter()
                    .map(Result::unwrap)
                    .collect::<Vec<_>>(),
            );
        }
        assert!(pump.end().is_empty());
        assert_eq!(per_chunk[1], vec![ModelEvent::TextDelta("On it.".into())]);
        // Call 0 is emitted as soon as call 1 starts, not at the end.
        assert!(per_chunk[4].is_empty());
        assert_eq!(
            per_chunk[5],
            vec![ModelEvent::ToolCall {
                id: "call_a".into(),
                name: "click".into(),
                input: json!({"element": 7})
            }]
        );
        assert_eq!(
            per_chunk[7],
            vec![ModelEvent::ToolCall {
                id: "call_b".into(),
                name: "type_text".into(),
                input: json!({"text": "hi", "submit": true})
            }]
        );
        assert!(per_chunk[8].is_empty());
        assert_eq!(
            per_chunk[9],
            vec![ModelEvent::Done {
                usage: Usage {
                    input_tokens: 200,
                    output_tokens: 30,
                    cache_read_tokens: 800
                },
                stop_reason: StopReason::ToolUse
            }]
        );
    }

    #[test]
    fn whole_fixture_in_one_chunk_and_missing_index() {
        let all = fixture().concat();
        let evs = run_fixture(OpenAiMapper::default(), &[&all]);
        assert_eq!(
            evs.iter()
                .filter(|e| matches!(e, Ok(ModelEvent::ToolCall { .. })))
                .count(),
            2
        );

        // Server without `index` and without `[DONE]`.
        let no_index = [
            chunk(json!({"tool_calls": [{"id": "x1", "function": {"name": "wait", "arguments": "{\"ms\":100}"}}]}), None),
            chunk(json!({"tool_calls": [{"id": "x2", "function": {"name": "done", "arguments": "{\"summary\":\"ok\"}"}}]}), None),
            chunk(json!({}), Some("stop")),
        ]
        .concat();
        let evs: Vec<_> = run_fixture(OpenAiMapper::default(), &[&no_index])
            .into_iter()
            .map(Result::unwrap)
            .collect();
        assert_eq!(evs.len(), 3);
        assert!(
            matches!(&evs[0], ModelEvent::ToolCall { id, name, .. } if id == "x1" && name == "wait")
        );
        assert!(
            matches!(&evs[1], ModelEvent::ToolCall { id, name, .. } if id == "x2" && name == "done")
        );
        assert!(matches!(
            &evs[2],
            ModelEvent::Done {
                stop_reason: StopReason::ToolUse,
                ..
            }
        ));
    }

    #[test]
    fn text_only_and_errors() {
        let evs: Vec<_> = run_fixture(
            OpenAiMapper::default(),
            &[
                &chunk(json!({"content": "Hello"}), None),
                &chunk(json!({}), Some("stop")),
                "data: [DONE]\n\n",
            ],
        )
        .into_iter()
        .map(Result::unwrap)
        .collect();
        assert_eq!(evs[0], ModelEvent::TextDelta("Hello".into()));
        assert!(matches!(
            &evs[1],
            ModelEvent::Done {
                stop_reason: StopReason::EndTurn,
                ..
            }
        ));

        let err = run_fixture(
            OpenAiMapper::default(),
            &["data: {\"error\":{\"message\":\"rate limited\"}}\n\n"],
        );
        assert!(err[0]
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("rate limited"));
        let cut = run_fixture(
            OpenAiMapper::default(),
            &[&chunk(json!({"content": "Hel"}), None)],
        );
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
                    content: vec![
                        ContentPart::Text { text: "ok".into() },
                        ContentPart::ToolUse {
                            id: "t1".into(),
                            name: "click".into(),
                            input: json!({"element": 1}),
                        },
                        ContentPart::ToolUse {
                            id: "t2".into(),
                            name: "wait".into(),
                            input: json!({"ms": 100}),
                        },
                    ],
                },
                ChatMessage {
                    role: Role::User,
                    content: vec![
                        ContentPart::Text {
                            text: "screen".into(),
                        },
                        ContentPart::Image {
                            media_type: "image/jpeg".into(),
                            data_b64: "QUJD".into(),
                        },
                        ContentPart::ToolResult {
                            tool_use_id: "t1".into(),
                            content: "ok".into(),
                            is_error: false,
                        },
                        ContentPart::ToolResult {
                            tool_use_id: "t2".into(),
                            content: "boom".into(),
                            is_error: true,
                        },
                    ],
                },
            ],
            tools: vec![ToolSpec {
                name: "click".into(),
                description: "c".into(),
                input_schema: json!({"type":"object"}),
            }],
            max_tokens: 0,
            temperature: None,
        };
        let b = build_body("gpt-x", 1024, &req);
        assert_eq!(b["max_tokens"], 1024);
        assert_eq!(b["stream_options"]["include_usage"], true);
        assert!(b.get("temperature").is_none());
        assert_eq!(b["tools"][0]["function"]["parameters"]["type"], "object");
        let msgs = b["messages"].as_array().unwrap();
        let roles: Vec<&str> = msgs.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(
            roles,
            ["system", "user", "assistant", "tool", "tool", "user"]
        );
        assert_eq!(msgs[1]["content"], "goal");
        assert_eq!(msgs[2]["content"], "ok");
        assert_eq!(
            msgs[2]["tool_calls"][0]["function"]["arguments"],
            "{\"element\":1}"
        );
        assert_eq!(msgs[3]["tool_call_id"], "t1");
        assert_eq!(msgs[4]["content"], "Error: boom");
        assert_eq!(
            msgs[5]["content"][1]["image_url"]["url"],
            "data:image/jpeg;base64,QUJD"
        );

        // Assistant message with only tool calls has null content.
        let only_calls = ModelRequest {
            messages: vec![ChatMessage {
                role: Role::Assistant,
                content: vec![ContentPart::ToolUse {
                    id: "t".into(),
                    name: "n".into(),
                    input: json!({}),
                }],
            }],
            ..Default::default()
        };
        assert!(build_body("m", 1, &only_calls)["messages"][0]["content"].is_null());
    }
}
