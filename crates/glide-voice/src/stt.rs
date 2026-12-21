//! Speech-to-text backends.
//!
//! [`SpeechToText`] is the pluggable interface (`Arc<dyn SpeechToText>`).
//! [`OpenAiCompatibleStt`] talks to any OpenAI-compatible
//! `/audio/transcriptions` endpoint: Groq (default, fastest hosted Whisper),
//! OpenAI, a local `whisper.cpp` server, etc. `LocalWhisper` runs in-process
//! (macOS).

use async_trait::async_trait;
use glide_core::config::SttConfig;
use glide_core::{Error, Result};
use std::time::Duration;

#[async_trait]
pub trait SpeechToText: Send + Sync {
    /// Transcribe a WAV file. `language` is a BCP-47 hint (`None` = auto/default).
    async fn transcribe(&self, wav: Vec<u8>, language: Option<&str>) -> Result<String>;

    /// Transcribe an utterance that is still going on, only to show it: may
    /// trade accuracy for speed.
    async fn transcribe_partial(&self, wav: Vec<u8>, language: Option<&str>) -> Result<String> {
        self.transcribe(wav, language).await
    }

    /// Open the connection ahead of time so the first transcription does not
    /// pay for DNS + TCP + TLS. Best effort.
    async fn warm_up(&self) {}
}

pub(crate) fn stt_error(msg: impl std::fmt::Display) -> Error {
    Error::Other(anyhow::anyhow!("speech-to-text: {msg}"))
}

/// Client for OpenAI-compatible `POST {base_url}/audio/transcriptions`.
#[derive(Clone)]
pub struct OpenAiCompatibleStt {
    client: reqwest::Client,
    base_url: String,
    model: String,
    api_key: Option<String>,
    default_language: Option<String>,
}

impl std::fmt::Debug for OpenAiCompatibleStt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiCompatibleStt")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "<set>"))
            .finish()
    }
}

/// HTTP client tuned for many small, latency-sensitive requests to one host.
pub fn latency_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .tcp_nodelay(true)
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(300))
        .pool_max_idle_per_host(4)
        .tcp_keepalive(Duration::from_secs(30))
        .http2_keep_alive_interval(Duration::from_secs(20))
        .http2_keep_alive_timeout(Duration::from_secs(10))
        .http2_keep_alive_while_idle(true)
        .build()
        .map_err(stt_error)
}

impl OpenAiCompatibleStt {
    /// Build from config. The API key is read from `api_key_env` if set.
    pub fn from_config(cfg: &SttConfig) -> Result<Self> {
        let api_key = cfg
            .api_key_env
            .as_deref()
            .and_then(|v| std::env::var(v).ok())
            .filter(|k| !k.is_empty());
        Self::new(
            &cfg.base_url,
            &cfg.model,
            api_key,
            Some(cfg.language.as_str()),
        )
    }

    pub fn new(
        base_url: &str,
        model: &str,
        api_key: Option<String>,
        default_language: Option<&str>,
    ) -> Result<Self> {
        if base_url.trim().is_empty() {
            return Err(Error::Config("voice.stt.base_url is empty".into()));
        }
        Ok(Self {
            client: latency_client()?,
            base_url: base_url.trim_end_matches('/').to_string(),
            model: model.to_string(),
            api_key,
            default_language: default_language
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string),
        })
    }

    pub fn endpoint(&self) -> String {
        format!("{}/audio/transcriptions", self.base_url)
    }

    fn authed(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.api_key {
            Some(k) => req.bearer_auth(k),
            None => req,
        }
    }
}

#[derive(serde::Deserialize)]
struct TranscriptionResponse {
    text: String,
}

#[async_trait]
impl SpeechToText for OpenAiCompatibleStt {
    async fn transcribe(&self, wav: Vec<u8>, language: Option<&str>) -> Result<String> {
        let file = reqwest::multipart::Part::bytes(wav)
            .file_name("audio.wav")
            .mime_str("audio/wav")
            .map_err(stt_error)?;
        let mut form = reqwest::multipart::Form::new()
            .part("file", file)
            .text("model", self.model.clone())
            .text("response_format", "json");
        let language = language
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .or(self.default_language.as_deref());
        if let Some(lang) = language {
            form = form.text("language", lang.to_string());
        }
        let resp = self
            .authed(self.client.post(self.endpoint()))
            .multipart(form)
            .send()
            .await
            .map_err(stt_error)?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let body: String = body.chars().take(300).collect();
            return Err(stt_error(format!("HTTP {status}: {body}")));
        }
        let parsed: TranscriptionResponse = resp.json().await.map_err(stt_error)?;
        Ok(parsed.text)
    }

    async fn warm_up(&self) {
        // Any request to the host establishes TCP + TLS (+ HTTP/2) in the
        // pool; the response itself is irrelevant.
        let req = self.authed(self.client.get(format!("{}/models", self.base_url)));
        match tokio::time::timeout(Duration::from_secs(5), req.send()).await {
            Ok(Ok(_)) => tracing::debug!("stt connection warmed up"),
            Ok(Err(e)) => tracing::debug!("stt warm-up failed: {e}"),
            Err(_) => tracing::debug!("stt warm-up timed out"),
        }
    }
}

/// Exact (normalised) transcripts Whisper commonly hallucinates on silence or noise.
const HALLUCINATIONS: &[&str] = &[
    "you",
    "thank you",
    "thanks",
    "thank you so much",
    "thanks for watching",
    "thank you for watching",
    "thank you very much",
    "bye",
    "bye bye",
    "so",
    "merci",
    "merci beaucoup",
    "merci d'avoir regardé",
    "merci d'avoir regardé cette vidéo",
    "sous-titrage st' 501",
    "sous-titrage société radio-canada",
    "amara.org",
    "...",
];

/// Prefixes of hallucinated subtitle credits.
const HALLUCINATION_PREFIXES: &[&str] = &[
    "sous-titres réalisés par",
    "sous-titres réalisés para",
    "sous-titrage",
    "subtitles by",
    "untertitel",
    "transcribed by",
    "merci d'avoir regardé",
    "thanks for watching",
    "thank you for watching",
];

fn normalise(s: &str) -> String {
    let lowered = s.trim().to_lowercase().replace('’', "'");
    let trimmed = lowered.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'');
    trimmed.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Trim a transcript and drop it if it is empty, only punctuation/music
/// symbols, or a well-known Whisper hallucination. Returns the cleaned text.
pub fn clean_transcript(raw: &str) -> Option<String> {
    let text = raw.trim();
    if !text.chars().any(char::is_alphanumeric) {
        return None;
    }
    let n = normalise(text);
    if n.is_empty()
        || HALLUCINATIONS.contains(&n.as_str())
        || HALLUCINATION_PREFIXES.iter().any(|p| n.starts_with(p))
    {
        return None;
    }
    if one_word_over_and_over(&n) || foreign_scrap(text) {
        return None;
    }
    Some(without_repeats(text))
}

/// "Cough, cough, cough, cough", "ha ha ha ha": Whisper on a cough or a
/// laugh. Nobody gives an order by saying one word four times.
fn one_word_over_and_over(normalised: &str) -> bool {
    let words: Vec<String> = normalised
        .split_whitespace()
        .map(|w| w.chars().filter(|c| c.is_alphanumeric()).collect())
        .filter(|w: &String| !w.is_empty())
        .collect();
    words.len() >= 4 && words.iter().all(|w| *w == words[0])
}

/// A character or two in a script the user does not speak ("喂?" on a noise).
/// Latin, Greek and Cyrillic words are left alone, and so is a longer text.
fn foreign_scrap(text: &str) -> bool {
    let letters: Vec<char> = text.chars().filter(|c| c.is_alphabetic()).collect();
    letters.len() <= 3 && letters.iter().all(|c| (*c as u32) > 0x052F)
}

/// Whisper sometimes says a short sentence twice ("Ouvre la calculatrice.
/// Ouvre la calculatrice."), mostly on short clips: keep it once.
fn without_repeats(text: &str) -> String {
    // Sentences, each with its closing punctuation.
    let mut sentences: Vec<&str> = Vec::new();
    let mut start = 0;
    for (i, c) in text.char_indices() {
        if matches!(c, '.' | '!' | '?' | '…') {
            let end = i + c.len_utf8();
            sentences.push(text[start..end].trim());
            start = end;
        }
    }
    let rest = text[start..].trim();
    if !rest.is_empty() {
        sentences.push(rest);
    }
    let mut kept: Vec<&str> = Vec::new();
    for s in sentences {
        if kept.last().is_none_or(|k| normalise(k) != normalise(s)) {
            kept.push(s);
        }
    }
    let joined = kept.join(" ");
    // The same words twice without punctuation between them.
    let words: Vec<&str> = joined.split_whitespace().collect();
    let half = words.len() / 2;
    if words.len().is_multiple_of(2)
        && half >= 2
        && normalise(&words[..half].join(" ")) == normalise(&words[half..].join(" "))
    {
        return words[half..].join(" ");
    }
    joined
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hallucinations_are_dropped() {
        for s in [
            "",
            "   ",
            " Thank you. ",
            "you",
            "Thanks for watching!",
            "Sous-titres réalisés par la communauté d'Amara.org",
            "Sous-titres réalisés para la communauté d'Amara.org",
            "Merci d'avoir regardé cette vidéo !",
            "♪ ♪",
            "...",
            "Bye.",
            "Cough, Cough, Cough, Cough, Cough, Cough",
            "Ha, ha, ha, ha, ha, ha, ha, ha",
            "喂?",
        ] {
            assert_eq!(clean_transcript(s), None, "{s:?} should be dropped");
        }
    }

    #[test]
    fn real_commands_are_kept() {
        assert_eq!(
            clean_transcript("  Ouvre Safari et va sur YouTube. "),
            Some("Ouvre Safari et va sur YouTube.".into())
        );
        assert_eq!(
            clean_transcript("Thank you, send it to Bob"),
            Some("Thank you, send it to Bob".into())
        );
        assert_eq!(
            clean_transcript("Merci, ferme l’onglet"),
            Some("Merci, ferme l’onglet".into())
        );
        assert_eq!(clean_transcript("Scroll down"), Some("Scroll down".into()));
    }

    #[test]
    fn a_sentence_said_twice_is_kept_once() {
        let once = |s: &str| clean_transcript(s).unwrap();
        assert_eq!(
            once("Ouvre la calculatrice. Ouvre la calculatrice."),
            "Ouvre la calculatrice."
        );
        assert_eq!(
            once("ouvre la calculatrice ouvre la calculatrice"),
            "ouvre la calculatrice"
        );
        // Repeated on purpose, or only partly: left alone.
        assert_eq!(once("Non. Non. Pas ça."), "Non. Pas ça.");
        assert_eq!(once("tape bonjour bonjour"), "tape bonjour bonjour");
        assert_eq!(
            once("Ouvre Safari. Puis ouvre Notes."),
            "Ouvre Safari. Puis ouvre Notes."
        );
    }

    /// Minimal one-shot HTTP/1.1 server returning `body` and capturing the request.
    async fn one_shot_server(body: &'static str) -> (String, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = Vec::new();
            let mut buf = [0u8; 8192];
            loop {
                let n = sock.read(&mut buf).await.unwrap();
                req.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&req);
                if n == 0 || (text.contains("\r\n\r\n") && text.trim_end().ends_with("--")) {
                    break;
                }
            }
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&req).into_owned()
        });
        (format!("http://{addr}/v1"), handle)
    }

    #[tokio::test]
    async fn posts_multipart_and_parses_text() {
        let (base, server) = one_shot_server(r#"{"text":" Ouvre Safari "}"#).await;
        let stt = OpenAiCompatibleStt::new(
            &base,
            "whisper-large-v3-turbo",
            Some("k-123".into()),
            Some("en"),
        )
        .unwrap();
        let wav = crate::wav::encode_wav(&[0.0; 160], 16_000);
        let text = stt.transcribe(wav, Some("fr")).await.unwrap();
        assert_eq!(text, " Ouvre Safari ");
        let req = server.await.unwrap();
        assert!(
            req.starts_with("POST /v1/audio/transcriptions HTTP/1.1"),
            "{req}"
        );
        let lower = req.to_lowercase();
        assert!(lower.contains("authorization: bearer k-123"));
        assert!(req.contains("name=\"file\"; filename=\"audio.wav\""));
        assert!(lower.contains("content-type: audio/wav"));
        assert!(req.contains("name=\"model\"\r\n\r\nwhisper-large-v3-turbo"));
        assert!(req.contains("name=\"response_format\"\r\n\r\njson"));
        // The per-call language overrides the default one.
        assert!(req.contains("name=\"language\"\r\n\r\nfr"));
    }

    #[tokio::test]
    async fn http_errors_are_reported() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let body = r#"{"error":"bad key"}"#;
            let resp = format!(
                "HTTP/1.1 401 Unauthorized\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });
        let stt = OpenAiCompatibleStt::new(&format!("http://{addr}"), "m", None, None).unwrap();
        let err = stt
            .transcribe(crate::wav::encode_wav(&[], 16_000), None)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("401") && msg.contains("bad key"), "{msg}");
    }

    #[test]
    fn config_building() {
        let stt =
            OpenAiCompatibleStt::new("https://api.groq.com/openai/v1/", "whisper", None, Some(""))
                .unwrap();
        assert_eq!(
            stt.endpoint(),
            "https://api.groq.com/openai/v1/audio/transcriptions"
        );
        assert!(stt.default_language.is_none());
        assert!(OpenAiCompatibleStt::new(" ", "m", None, None).is_err());
        let from_cfg = OpenAiCompatibleStt::from_config(&SttConfig {
            api_key_env: Some("GLIDE_VOICE_TEST_UNSET_KEY".into()),
            language: "fr".into(),
            ..SttConfig::default()
        })
        .unwrap();
        assert!(from_cfg.api_key.is_none());
        assert_eq!(from_cfg.default_language.as_deref(), Some("fr"));
        assert!(!format!("{from_cfg:?}").contains("Bearer"));
    }
}
