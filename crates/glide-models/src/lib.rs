//! Planner providers for GlideAct.
//!
//! * [`AnthropicModel`] — Anthropic Messages API (streaming, prompt caching).
//! * [`OpenAiCompatModel`] — OpenAI Chat Completions and every compatible
//!   server: OpenRouter, Groq, Together, Gemini's OpenAI endpoint, Ollama,
//!   vLLM, LM Studio...
//!
//! Both stream tool calls: a [`ModelEvent::ToolCall`](glide_core::model::ModelEvent)
//! is emitted as soon as its arguments are complete, so the agent can execute
//! the first action while later ones are still being generated.

mod anthropic;
mod openai;
mod sse;
mod stream;

pub use anthropic::AnthropicModel;
pub use openai::OpenAiCompatModel;
pub use sse::{SseEvent, SseParser};

use glide_core::config::{ProviderConfig, ProviderKind};
use glide_core::model::LanguageModel;
use glide_core::{Error, Result};
use std::sync::Arc;
use std::time::Duration;

/// Build the planner described by `cfg`.
pub fn build_model(cfg: &ProviderConfig) -> Result<Arc<dyn LanguageModel>> {
    let vision = cfg.vision.unwrap_or_else(|| guess_vision(&cfg.model));
    let key = cfg.api_key();
    Ok(match cfg.provider {
        ProviderKind::Anthropic => {
            let key = key.ok_or_else(|| {
                Error::Config(format!(
                    "Anthropic needs an API key: set {}",
                    cfg.api_key_env
                        .as_deref()
                        .unwrap_or("api_key_env in [planner]")
                ))
            })?;
            Arc::new(AnthropicModel::new(
                key,
                cfg.model.clone(),
                cfg.base_url.clone(),
                cfg.max_tokens,
                vision,
                cfg.effort.clone().filter(|e| !e.is_empty()),
            )?)
        }
        ProviderKind::OpenaiCompatible => Arc::new(OpenAiCompatModel::new(
            key,
            cfg.model.clone(),
            cfg.base_url.clone(),
            cfg.max_tokens,
            vision,
        )?),
    })
}

/// Name-based guess of image support, used when the config does not say.
pub fn guess_vision(model: &str) -> bool {
    let m = model.to_lowercase();
    let tokens: Vec<&str> = m
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '.')
        .collect();
    m.contains("claude")
        || m.contains("gpt-4o")
        || m.contains("gpt-4.1")
        || m.contains("gpt-5")
        || m.contains("gemini")
        || m.contains("vision")
        || m.contains("llava")
        || m.contains("pixtral")
        || tokens
            .iter()
            .any(|t| *t == "vl" || (t.len() > 2 && t.ends_with("vl")))
}

/// Shared HTTP client tuned for low latency streaming.
pub(crate) fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .http2_adaptive_window(true)
        .tcp_nodelay(true)
        .tcp_keepalive(Some(Duration::from_secs(30)))
        .pool_idle_timeout(Some(Duration::from_secs(90)))
        .pool_max_idle_per_host(4)
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(120))
        .user_agent(concat!("glideact/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| Error::Model(format!("http client: {e}")))
}

/// `https://host:port/path` → `host:port`.
pub(crate) fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    rest.split('/').next().unwrap_or(rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vision_heuristic() {
        for m in [
            "claude-sonnet-5-5",
            "anthropic/claude-opus-5-5",
            "gpt-4o-mini",
            "gpt-4.1",
            "gpt-5.2",
            "gemini-2.5-flash",
            "qwen2.5-vl:7b",
            "qwen3-vl",
            "llava:13b",
            "pixtral-12b",
            "llama-3.2-11b-vision",
        ] {
            assert!(guess_vision(m), "{m}");
        }
        for m in [
            "llama3.3",
            "gpt-3.5-turbo",
            "mistral-small",
            "deepseek-r1",
            "devstral",
        ] {
            assert!(!guess_vision(m), "{m}");
        }
    }

    #[test]
    fn host_parsing() {
        assert_eq!(host_of("http://localhost:11434/v1"), "localhost:11434");
        assert_eq!(host_of("https://api.groq.com/openai/v1"), "api.groq.com");
    }

    #[test]
    fn build_requires_anthropic_key() {
        let cfg = ProviderConfig {
            api_key_env: Some("GLIDE_TEST_MISSING_KEY_VAR".into()),
            ..Default::default()
        };
        assert!(build_model(&cfg).is_err());
        let ollama = ProviderConfig {
            provider: ProviderKind::OpenaiCompatible,
            model: "qwen3-vl".into(),
            base_url: Some("http://localhost:11434/v1".into()),
            api_key_env: None,
            vision: None,
            effort: None,
            max_tokens: 1024,
        };
        let m = build_model(&ollama).unwrap();
        assert_eq!(m.id(), "localhost:11434/qwen3-vl");
        assert!(m.supports_vision());
    }
}
