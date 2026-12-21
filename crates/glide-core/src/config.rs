//! User configuration (`~/.config/glideact/config.toml`).
//!
//! API keys are never stored in this file: each provider names the environment
//! variable (or OS keychain entry, resolved by the app) holding its key.

use crate::platform::ActionSpeed;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub planner: ProviderConfig,
    pub fast: FastConfig,
    pub voice: VoiceConfig,
    pub agent: AgentConfig,
    pub safety: SafetyConfig,
    pub ui: UiConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    Anthropic,
    /// OpenAI or any server speaking the OpenAI Chat Completions API.
    OpenaiCompatible,
}

/// A generative model endpoint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub provider: ProviderKind,
    pub model: String,
    /// Override the API base URL (e.g. `http://localhost:11434/v1` for Ollama,
    /// `https://openrouter.ai/api/v1`, `https://api.groq.com/openai/v1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Environment variable holding the API key. Optional for local servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Override vision support detection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision: Option<bool>,
    /// How much Claude thinks before acting: `low`, `medium`, `high`...
    /// Empty = `low`, the fastest. Only used by the Anthropic provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
}

fn default_max_tokens() -> u32 {
    2048
}

impl ProviderConfig {
    pub fn api_key(&self) -> Option<String> {
        self.api_key_env
            .as_deref()
            .and_then(|v| std::env::var(v).ok())
            .filter(|k| !k.is_empty())
    }
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            provider: ProviderKind::Anthropic,
            model: "claude-sonnet-5-5".into(),
            base_url: None,
            api_key_env: Some("ANTHROPIC_API_KEY".into()),
            vision: None,
            effort: None,
            max_tokens: default_max_tokens(),
        }
    }
}

/// Fast decision model (Jev).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FastConfig {
    pub enabled: bool,
    pub model: String,
    pub base_url: String,
    pub api_key_env: String,
    /// Run single-step commands without the planner when Jev is at least this confident.
    pub fast_path_min_confidence: f32,
    /// Ask for confirmation when P(irreversible) is above this.
    pub risk_threshold: f32,
    /// Finish without asking the planner when P(goal reached) is above this.
    pub completion_threshold: f32,
    /// Hard timeout for one judge round-trip; on timeout the agent falls back to the planner.
    pub timeout_ms: u64,
    /// Ask the planner while Jev decides instead of after it. Saves Jev's delay
    /// whenever the planner is needed; costs an unused planner request when not.
    pub speculate: bool,
}

impl Default for FastConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            model: "jev-latest".into(),
            base_url: "https://api.typesafe.ai".into(),
            api_key_env: "TYPESAFE_API_KEY".into(),
            fast_path_min_confidence: 0.85,
            risk_threshold: 0.5,
            completion_threshold: 0.9,
            timeout_ms: 1500,
            speculate: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceConfig {
    pub enabled: bool,
    /// Speech-to-text endpoint (OpenAI-compatible `/audio/transcriptions`).
    pub stt: SttConfig,
    /// RMS level (0..1) above which audio counts as speech.
    pub vad_threshold: f32,
    /// Silence that ends an utterance.
    pub end_of_speech_ms: u64,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            stt: SttConfig::default(),
            vad_threshold: 0.015,
            end_of_speech_ms: 600,
        }
    }
}

/// Where speech is turned into text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SttEngine {
    /// On this Mac: private, no key.
    #[default]
    Local,
    /// The endpoint at `base_url`.
    Api,
}

/// Speech model used by `SttEngine::Local`.
pub const LOCAL_STT_MODEL: &str = "ggml-large-v3-turbo-q5_0.bin";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SttConfig {
    pub engine: SttEngine,
    /// Model file for the local engine (whisper.cpp format). Empty = the default one.
    pub model_path: String,
    pub base_url: String,
    pub model: String,
    pub api_key_env: Option<String>,
    /// BCP-47 hint, e.g. `fr`. Empty = auto-detect.
    pub language: String,
}

impl SttConfig {
    /// File of the local model, whether it exists or not.
    pub fn model_file(&self) -> Option<PathBuf> {
        let home = || std::env::var_os("HOME").map(PathBuf::from);
        match self.model_path.trim() {
            "" => Some(
                home()?
                    .join("Library/Application Support/GlideAct/models")
                    .join(LOCAL_STT_MODEL),
            ),
            path => match path.strip_prefix("~/") {
                Some(rest) => Some(home()?.join(rest)),
                None => Some(path.into()),
            },
        }
    }

    /// Name of the API key in use, if any.
    pub fn key_name(&self) -> Option<&str> {
        match self.engine {
            SttEngine::Local => None,
            SttEngine::Api => self.api_key_env.as_deref(),
        }
    }
}

impl Default for SttConfig {
    fn default() -> Self {
        // Groq's hosted Whisper is the fastest widely available option; any
        // OpenAI-compatible endpoint (OpenAI, local whisper.cpp server, ...) works.
        Self {
            engine: SttEngine::default(),
            model_path: String::new(),
            base_url: "https://api.groq.com/openai/v1".into(),
            model: "whisper-large-v3-turbo".into(),
            api_key_env: Some("GROQ_API_KEY".into()),
            language: String::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScreenshotPolicy {
    /// Accessibility tree only; screenshots only when the tree is too poor.
    #[default]
    Auto,
    Always,
    Never,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    pub max_steps: u32,
    pub action_speed: ActionSpeed,
    pub screenshots: ScreenshotPolicy,
    pub max_screenshot_side: u32,
    /// Max accessibility lines sent to the planner per observation.
    pub max_observation_lines: usize,
    /// Delay after UI actions before re-observing, so apps can repaint.
    pub settle_ms: u64,
    /// Extra instructions appended to the system prompt ("Use Apple Mail for email").
    pub custom_instructions: String,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_steps: 40,
            action_speed: ActionSpeed::Fast,
            screenshots: ScreenshotPolicy::Auto,
            max_screenshot_side: 1280,
            max_observation_lines: 350,
            settle_ms: 120,
            custom_instructions: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SafetyConfig {
    /// Ask before actions that send, publish, delete, buy or pay.
    pub confirm_irreversible: bool,
    /// Apps the agent must never touch (by name or bundle id).
    pub blocked_apps: Vec<String>,
}

impl Default for SafetyConfig {
    fn default() -> Self {
        Self {
            confirm_irreversible: true,
            // Names depend on the language of the Mac, bundle ids do not.
            blocked_apps: [
                "Keychain Access",
                "com.apple.keychainaccess",
                "com.apple.Passwords",
                "1Password",
                "com.1password.1password",
            ]
            .map(String::from)
            .into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    /// Global shortcut that summons the overlay.
    pub hotkey: String,
    /// Push-to-talk: hold the hotkey to speak.
    pub push_to_talk: bool,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            // Alt+Space is what Claude, ChatGPT, Grok… already use.
            hotkey: "Alt+Shift+Space".into(),
            push_to_talk: false,
        }
    }
}

impl Config {
    /// `$XDG_CONFIG_HOME/glideact/config.toml` or `~/.config/glideact/config.toml`.
    pub fn default_path() -> Option<PathBuf> {
        if let Some(x) = std::env::var_os("XDG_CONFIG_HOME") {
            return Some(PathBuf::from(x).join("glideact/config.toml"));
        }
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config/glideact/config.toml"))
    }

    pub fn from_toml(s: &str) -> Result<Self> {
        toml::from_str(s).map_err(|e| Error::Config(e.to_string()))
    }

    pub fn load(path: &Path) -> Result<Self> {
        let s = std::fs::read_to_string(path)
            .map_err(|e| Error::Config(format!("{}: {e}", path.display())))?;
        Self::from_toml(&s)
    }

    /// Load the default file if it exists, defaults otherwise.
    pub fn load_or_default() -> Result<Self> {
        match Self::default_path() {
            Some(p) if p.exists() => Self::load(&p),
            _ => Ok(Self::default()),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let s = toml::to_string_pretty(self).map_err(|e| Error::Config(e.to_string()))?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| Error::Config(e.to_string()))?;
        }
        std::fs::write(path, s).map_err(|e| Error::Config(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_config_parses() {
        let s = include_str!("../../../config.example.toml");
        let c = Config::from_toml(s).unwrap();
        assert_eq!(c.fast.model, "jev-latest");
    }

    #[test]
    fn partial_config_uses_defaults() {
        let c = Config::from_toml(
            r#"
            [planner]
            provider = "openai-compatible"
            model = "llama3.3"
            base_url = "http://localhost:11434/v1"
            "#,
        )
        .unwrap();
        assert_eq!(c.planner.provider, ProviderKind::OpenaiCompatible);
        assert_eq!(c.planner.max_tokens, 2048);
        assert!(c.fast.enabled);
    }

    #[test]
    fn roundtrip() {
        let c = Config::default();
        let s = toml::to_string_pretty(&c).unwrap();
        assert_eq!(Config::from_toml(&s).unwrap(), c);
    }
}
