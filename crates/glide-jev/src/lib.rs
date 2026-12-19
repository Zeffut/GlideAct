//! Jev client.
//!
//! Jev (TypeSafe AI's "System One" model) answers typed questions — yes/no
//! (`noul`), pick-one (`choice`) and graded (`score`) — about a state in a
//! single non-autoregressive pass, typically in 70–500 ms. Questions in one
//! request are independent and answered together, so GlideAct batches every
//! decision it needs for a step into one call.
//!
//! API reference: <https://docs.typesafe.ai/api> (`POST /v1/systemone`).

use async_trait::async_trait;
use glide_core::config::FastConfig;
use glide_core::judge::{Answer, FastJudge, Question, MAX_CHOICE_OPTIONS};
use glide_core::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::time::Duration;

#[derive(Debug, Serialize)]
struct Request<'a> {
    model: &'a str,
    state: &'a str,
    questions: Map<String, Value>,
}

#[derive(Debug, Deserialize)]
struct Response {
    answers: BTreeMap<String, RawAnswer>,
    #[serde(default)]
    usage: Option<Usage>,
}

#[derive(Debug, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum RawAnswer {
    Noul {
        noul: f32,
    },
    Choice {
        choice: String,
        #[serde(default)]
        confidence: Option<f32>,
        #[serde(default)]
        probabilities: BTreeMap<String, f32>,
    },
    Score {
        score: f32,
        #[serde(default)]
        confidence: Option<f32>,
    },
    #[serde(other)]
    Unknown,
}

impl RawAnswer {
    fn into_answer(self) -> Option<Answer> {
        Some(match self {
            RawAnswer::Noul { noul } => Answer::YesNo { p_yes: noul },
            RawAnswer::Choice {
                choice,
                confidence,
                probabilities,
            } => {
                let confidence = confidence
                    .or_else(|| probabilities.get(&choice).copied())
                    .unwrap_or(0.0);
                Answer::Choice {
                    key: choice,
                    confidence,
                }
            }
            RawAnswer::Score { score, confidence } => Answer::Score {
                score,
                confidence: confidence.unwrap_or(0.0),
            },
            RawAnswer::Unknown => return None,
        })
    }
}

fn question_json(q: &Question) -> Result<Value> {
    Ok(match q {
        Question::YesNo { instructions } => {
            serde_json::json!({"type": "noul", "instructions": instructions})
        }
        Question::Choice {
            instructions,
            options,
        } => {
            if options.is_empty() || options.len() > MAX_CHOICE_OPTIONS {
                return Err(Error::Judge(format!(
                    "choice questions need 1..={MAX_CHOICE_OPTIONS} options, got {}",
                    options.len()
                )));
            }
            let criteria: Map<String, Value> = options
                .iter()
                .map(|(k, d)| (k.clone(), Value::String(d.clone())))
                .collect();
            serde_json::json!({"type": "choice", "instructions": instructions, "criteria": criteria})
        }
        Question::Score {
            instructions,
            levels,
        } => {
            if levels.is_empty() || levels.len() > 10 {
                return Err(Error::Judge(format!(
                    "score questions need 1..=10 levels, got {}",
                    levels.len()
                )));
            }
            serde_json::json!({"type": "score", "instructions": instructions, "criteria": levels})
        }
    })
}

pub struct JevClient {
    http: reqwest::Client,
    base_url: String,
    model: String,
    api_key: String,
}

impl JevClient {
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("glideact/", env!("CARGO_PKG_VERSION")))
            .tcp_nodelay(true)
            .tcp_keepalive(Duration::from_secs(30))
            .pool_idle_timeout(Duration::from_secs(90))
            .http2_adaptive_window(true)
            .connect_timeout(Duration::from_secs(5))
            .build()
            .map_err(|e| Error::Judge(e.to_string()))?;
        Ok(Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            model: model.into(),
            api_key: api_key.into(),
        })
    }

    /// Build from config. Returns `Ok(None)` when Jev is disabled or no key is set,
    /// so the agent simply runs without a fast path.
    pub fn from_config(cfg: &FastConfig) -> Result<Option<Self>> {
        if !cfg.enabled {
            return Ok(None);
        }
        match std::env::var(&cfg.api_key_env)
            .ok()
            .filter(|k| !k.is_empty())
        {
            Some(key) => Ok(Some(Self::new(&cfg.base_url, &cfg.model, key)?)),
            None => {
                tracing::info!("{} not set: Jev fast path disabled", cfg.api_key_env);
                Ok(None)
            }
        }
    }

    fn build_body(&self, state: &str, questions: &BTreeMap<String, Question>) -> Result<Value> {
        let mut qs = Map::new();
        for (id, q) in questions {
            qs.insert(id.clone(), question_json(q)?);
        }
        serde_json::to_value(Request {
            model: &self.model,
            state,
            questions: qs,
        })
        .map_err(|e| Error::Judge(e.to_string()))
    }

    /// Raw call returning answers and token usage.
    pub async fn system_one(
        &self,
        state: &str,
        questions: &BTreeMap<String, Question>,
    ) -> Result<(BTreeMap<String, Answer>, Option<Usage>)> {
        let body = self.build_body(state, questions)?;
        let resp = self
            .http
            .post(format!("{}/v1/systemone", self.base_url))
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
            .map_err(|e| Error::Judge(e.to_string()))?;
        let status = resp.status();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| Error::Judge(e.to_string()))?;
        if !status.is_success() {
            return Err(Error::Judge(format!(
                "HTTP {status}: {}",
                String::from_utf8_lossy(&bytes)
            )));
        }
        parse_response(&bytes)
    }
}

fn parse_response(bytes: &[u8]) -> Result<(BTreeMap<String, Answer>, Option<Usage>)> {
    let r: Response =
        serde_json::from_slice(bytes).map_err(|e| Error::Judge(format!("bad response: {e}")))?;
    let answers = r
        .answers
        .into_iter()
        .filter_map(|(k, a)| a.into_answer().map(|a| (k, a)))
        .collect();
    Ok((answers, r.usage))
}

#[async_trait]
impl FastJudge for JevClient {
    async fn judge(
        &self,
        state: &str,
        questions: BTreeMap<String, Question>,
    ) -> Result<BTreeMap<String, Answer>> {
        let t = std::time::Instant::now();
        let (answers, usage) = self.system_one(state, &questions).await?;
        tracing::debug!(
            ms = t.elapsed().as_millis() as u64,
            questions = questions.len(),
            input_tokens = usage.map(|u| u.input_tokens).unwrap_or(0),
            "jev"
        );
        Ok(answers)
    }

    async fn warm_up(&self) {
        // Opens TLS + HTTP/2 so the first decision doesn't pay for the handshake.
        let _ = self
            .http
            .get(format!("{}/v1/models", self.base_url))
            .bearer_auth(&self.api_key)
            .send()
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn questions() -> BTreeMap<String, Question> {
        let mut q = BTreeMap::new();
        q.insert("done".into(), Question::yes_no("Is the goal reached?"));
        q.insert(
            "target".into(),
            Question::Choice {
                instructions: "Which element?".into(),
                options: vec![
                    ("2".into(), "button \"Send\"".into()),
                    ("3".into(), "button \"Delete\"".into()),
                ],
            },
        );
        q.insert(
            "risk".into(),
            Question::Score {
                instructions: "How risky?".into(),
                levels: vec!["low".into(), "high".into()],
            },
        );
        q
    }

    #[test]
    fn request_body_shape() {
        let c = JevClient::new("https://api.typesafe.ai/", "jev-latest", "k").unwrap();
        let body = c.build_body("state", &questions()).unwrap();
        assert_eq!(body["model"], "jev-latest");
        assert_eq!(body["state"], "state");
        assert_eq!(body["questions"]["done"]["type"], "noul");
        assert_eq!(
            body["questions"]["target"]["criteria"]["2"],
            "button \"Send\""
        );
        assert_eq!(body["questions"]["risk"]["criteria"][1], "high");
        assert_eq!(c.base_url, "https://api.typesafe.ai");
    }

    #[test]
    fn invalid_choice_rejected() {
        let c = JevClient::new("x", "m", "k").unwrap();
        let mut q = BTreeMap::new();
        q.insert(
            "c".into(),
            Question::Choice {
                instructions: "?".into(),
                options: vec![],
            },
        );
        assert!(c.build_body("s", &q).is_err());
    }

    #[test]
    fn response_parsing() {
        let json = br#"{
            "model": "jev-latest",
            "answers": {
                "done": {"type": "noul", "noul": 0.93},
                "target": {"type": "choice", "choice": "2", "probabilities": {"2": 0.88, "3": 0.12}, "confidence": 0.88},
                "risk": {"type": "score", "score": 0.4, "legend": {}, "probabilities": {}, "confidence": 0.7},
                "where": {"type": "box", "box": {"top": 0, "bottom": 1, "left": 0, "right": 1}, "confidence": null}
            },
            "usage": {"input_tokens": 120, "output_tokens": 12}
        }"#;
        let (a, usage) = parse_response(json).unwrap();
        assert_eq!(a["done"], Answer::YesNo { p_yes: 0.93 });
        assert_eq!(a["target"].choice(), Some(("2", 0.88)));
        assert!(matches!(a["risk"], Answer::Score { .. }));
        assert!(!a.contains_key("where"), "unsupported kinds are skipped");
        assert_eq!(usage.unwrap().input_tokens, 120);
    }

    #[test]
    fn choice_confidence_falls_back_to_probability() {
        let (a, _) = parse_response(
            br#"{"answers": {"t": {"type": "choice", "choice": "b", "probabilities": {"a": 0.3, "b": 0.7}}}}"#,
        )
        .unwrap();
        assert_eq!(a["t"].choice(), Some(("b", 0.7)));
    }

    /// End-to-end over a real socket with a one-shot HTTP/1.1 server.
    #[tokio::test]
    async fn http_roundtrip() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let mut req = Vec::new();
            loop {
                let n = sock.read(&mut buf).await.unwrap();
                req.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&req);
                if let Some(h) = text.find("\r\n\r\n") {
                    let len = text[..h]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if req.len() >= h + 4 + len {
                        break;
                    }
                }
            }
            let body = r#"{"answers":{"done":{"type":"noul","noul":0.2}}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            String::from_utf8(req).unwrap()
        });
        let c = JevClient::new(format!("http://{addr}"), "jev-latest", "secret").unwrap();
        let mut q = BTreeMap::new();
        q.insert("done".to_string(), Question::yes_no("done?"));
        let a = c.judge("state", q).await.unwrap();
        assert_eq!(a["done"].p_yes(), Some(0.2));
        let req = server.await.unwrap();
        assert!(req.starts_with("POST /v1/systemone"));
        assert!(req
            .to_ascii_lowercase()
            .contains("authorization: bearer secret"));
    }
}
