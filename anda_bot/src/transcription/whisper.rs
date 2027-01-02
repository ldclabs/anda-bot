use anda_core::BoxError;
use async_trait::async_trait;
use reqwest::multipart::Form;
use std::time::Duration;

use super::{
    MAX_AUDIO_BYTES, TRANSCRIPTION_TIMEOUT, TranscriptionProvider, check_audio_size, http_url,
    parse_text_response, required, whisper_file_part,
};
use crate::config;

const OPENAI_TRANSCRIPTIONS_URL: &str = "https://api.openai.com/v1/audio/transcriptions";

/// Whisper-compatible cloud or self-hosted API (Groq, OpenAI, or local faster-whisper):
/// a multipart upload answered with `{ "text": "..." }`.
pub struct WhisperApiProvider {
    service: &'static str,
    api_url: String,
    api_key: Option<String>,
    model: Option<String>,
    language: Option<String>,
    prompt: Option<String>,
    max_audio_bytes: usize,
    timeout: Duration,
    http: reqwest::Client,
}

impl WhisperApiProvider {
    pub fn groq(
        config: &config::GroqSttConfig,
        initial_prompt: Option<&str>,
        http: reqwest::Client,
    ) -> Result<Self, BoxError> {
        Ok(Self {
            service: "Groq",
            api_key: Some(required(&config.api_key, "groq.api_key")?),
            api_url: http_url(&config.api_url, "groq.api_url")?,
            model: Some(required(&config.model, "groq.model")?),
            language: config::normalize_optional(&config.language),
            prompt: initial_prompt.and_then(config::normalize_string),
            max_audio_bytes: MAX_AUDIO_BYTES,
            timeout: TRANSCRIPTION_TIMEOUT,
            http,
        })
    }

    pub fn openai(
        config: &config::OpenAiSttConfig,
        initial_prompt: Option<&str>,
        http: reqwest::Client,
    ) -> Result<Self, BoxError> {
        Ok(Self {
            service: "OpenAI",
            api_key: Some(required(&config.api_key, "openai.api_key")?),
            api_url: OPENAI_TRANSCRIPTIONS_URL.to_string(),
            model: Some(required(&config.model, "openai.model")?),
            language: None,
            prompt: initial_prompt.and_then(config::normalize_string),
            max_audio_bytes: MAX_AUDIO_BYTES,
            timeout: TRANSCRIPTION_TIMEOUT,
            http,
        })
    }

    pub fn local_whisper(
        config: &config::LocalWhisperConfig,
        http: reqwest::Client,
    ) -> Result<Self, BoxError> {
        let api_url = http_url(&config.url, "local_whisper.url")?;
        if config.max_audio_bytes == 0 {
            return Err(
                "`transcription.local_whisper.max_audio_bytes` must be greater than zero".into(),
            );
        }
        if config.timeout_secs == 0 {
            return Err(
                "`transcription.local_whisper.timeout_secs` must be greater than zero".into(),
            );
        }
        Ok(Self {
            service: "local Whisper endpoint",
            api_url,
            api_key: config::normalize_optional(&config.bearer_token),
            model: None,
            language: None,
            prompt: None,
            max_audio_bytes: config.max_audio_bytes,
            timeout: Duration::from_secs(config.timeout_secs),
            http,
        })
    }
}

#[async_trait]
impl TranscriptionProvider for WhisperApiProvider {
    async fn transcribe(&self, audio: Vec<u8>, file_name: &str) -> Result<String, BoxError> {
        check_audio_size(&audio, self.max_audio_bytes)?;
        let mut form = Form::new().part("file", whisper_file_part(audio, file_name)?);
        if let Some(model) = &self.model {
            form = form
                .text("model", model.clone())
                .text("response_format", "json");
        }
        if let Some(language) = &self.language {
            form = form.text("language", language.clone());
        }
        if let Some(prompt) = &self.prompt {
            form = form.text("prompt", prompt.clone());
        }

        let mut req = self.http.post(&self.api_url);
        if let Some(api_key) = &self.api_key {
            req = req.bearer_auth(api_key);
        }
        let resp = req
            .multipart(form)
            .timeout(self.timeout)
            .send()
            .await
            .map_err(|err| {
                format!(
                    "Failed to send transcription request to {}: {:?}",
                    self.service,
                    err.without_url()
                )
            })?;

        parse_text_response(resp, "Transcription").await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::http_client::new_reqwest_client;
    use axum::{Router, routing};

    async fn spawn_mock(app: Router) -> String {
        let base_url = crate::test_support::spawn_http_mock(app).await;
        format!("{base_url}/transcribe")
    }

    fn groq_config(api_url: String, language: Option<String>) -> config::GroqSttConfig {
        config::GroqSttConfig {
            api_key: "gsk-test".to_string(),
            api_url,
            model: "whisper-large-v3".to_string(),
            language,
        }
    }

    fn local_config(url: &str) -> config::LocalWhisperConfig {
        config::LocalWhisperConfig {
            url: url.to_string(),
            bearer_token: None,
            max_audio_bytes: 1024,
            timeout_secs: 5,
        }
    }

    fn groq(api_url: String) -> WhisperApiProvider {
        WhisperApiProvider::groq(&groq_config(api_url, None), None, new_reqwest_client()).unwrap()
    }

    fn error(provider: Result<WhisperApiProvider, BoxError>) -> String {
        provider.map(|_| ()).unwrap_err().to_string()
    }

    #[test]
    fn constructors_validate_and_normalize_fields() {
        let http = new_reqwest_client;
        assert!(
            error(WhisperApiProvider::groq(&Default::default(), None, http()))
                .contains("`transcription.groq.api_key` must not be empty")
        );
        let mut cfg = groq_config(" ".into(), None);
        assert!(
            error(WhisperApiProvider::groq(&cfg, None, http()))
                .contains("`transcription.groq.api_url` must not be empty")
        );
        cfg.api_url = "ftp://api.groq.com".into();
        assert!(error(WhisperApiProvider::groq(&cfg, None, http())).contains("http or https"));

        let oai = config::OpenAiSttConfig {
            api_key: " ".into(),
            model: "whisper-1".into(),
            ..Default::default()
        };
        assert!(
            error(WhisperApiProvider::openai(&oai, None, http()))
                .contains("`transcription.openai.api_key` must not be empty")
        );

        assert!(
            error(WhisperApiProvider::local_whisper(
                &local_config(" "),
                http()
            ))
            .contains("`transcription.local_whisper.url` must not be empty")
        );
        let mut loc = local_config("http://localhost:8000");
        loc.max_audio_bytes = 0;
        assert!(
            error(WhisperApiProvider::local_whisper(&loc, http()))
                .contains("`transcription.local_whisper.max_audio_bytes`")
        );
        loc.max_audio_bytes = 1024;
        loc.timeout_secs = 0;
        assert!(
            error(WhisperApiProvider::local_whisper(&loc, http()))
                .contains("`transcription.local_whisper.timeout_secs`")
        );

        let mut loc = local_config(" http://localhost:8000 ");
        loc.bearer_token = Some(" secret ".into());
        let p = WhisperApiProvider::local_whisper(&loc, http()).unwrap();
        assert_eq!(p.api_url, "http://localhost:8000");
        assert_eq!(p.api_key.as_deref(), Some("secret"));
        loc.bearer_token = Some("  ".into());
        let p = WhisperApiProvider::local_whisper(&loc, http()).unwrap();
        assert_eq!(p.api_key, None);
    }

    async fn failure(provider: &WhisperApiProvider, audio: &[u8], file_name: &str) -> String {
        provider
            .transcribe(audio.to_vec(), file_name)
            .await
            .unwrap_err()
            .to_string()
    }

    #[tokio::test]
    async fn transcribe_cloud_and_local_endpoints() {
        // The mock echoes the multipart body back as the transcript, for
        // requests that carry a configured key.
        let app = Router::new().route(
            "/transcribe",
            routing::post(
                |headers: http::HeaderMap, body: axum::body::Bytes| async move {
                    let key = headers
                        .get(http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok());
                    if !matches!(key, Some("Bearer gsk-test" | "Bearer secret")) {
                        return (
                            http::StatusCode::UNAUTHORIZED,
                            axum::Json(serde_json::json!({"error": "unauthorized"})),
                        );
                    }
                    (
                        http::StatusCode::OK,
                        axum::Json(serde_json::json!({"text": String::from_utf8_lossy(&body)})),
                    )
                },
            ),
        );
        let url = spawn_mock(app).await;
        let provider = WhisperApiProvider::groq(
            &groq_config(url.clone(), Some("zh".into())),
            None,
            new_reqwest_client(),
        )
        .unwrap();
        let body = provider
            .transcribe("你好".as_bytes().to_vec(), "voice.oga")
            .await
            .unwrap();
        for part in [
            "filename=\"voice.ogg\"",
            "Content-Type: audio/ogg\r\n\r\n你好\r\n",
            "name=\"model\"\r\n\r\nwhisper-large-v3\r\n",
            "name=\"language\"\r\n\r\nzh\r\n",
        ] {
            assert!(body.contains(part), "{part}: {body}");
        }

        let mut loc = local_config(&url);
        let local = WhisperApiProvider::local_whisper(&loc, new_reqwest_client()).unwrap();
        let message = failure(&local, b"data", "voice.ogg").await;
        assert!(
            message.contains("Transcription API error (401"),
            "{message}"
        );
        loc.bearer_token = Some("secret".into());
        let local = WhisperApiProvider::local_whisper(&loc, new_reqwest_client()).unwrap();
        let local_body = local
            .transcribe(b"data".to_vec(), "voice.ogg")
            .await
            .unwrap();
        assert!(!local_body.contains("name=\"model\""));
    }

    #[tokio::test]
    async fn transcribe_surfaces_errors_and_validates_audio() {
        // Port 9 is never contacted: validation fails first.
        let closed = "http://127.0.0.1:9/transcribe";
        let provider = groq(closed.into());
        assert!(
            failure(&provider, b"data", "voice.xyz")
                .await
                .contains("Unsupported audio format")
        );
        assert!(
            failure(&provider, b"", "voice.wav")
                .await
                .contains("must not be empty")
        );
        let mut loc = local_config(closed);
        loc.max_audio_bytes = 4;
        let local = WhisperApiProvider::local_whisper(&loc, new_reqwest_client()).unwrap();
        assert!(
            failure(&local, b"12345", "voice.mp3")
                .await
                .contains("Audio file too large")
        );

        let app = Router::new().route(
            "/transcribe",
            routing::post(|| async {
                (http::StatusCode::INTERNAL_SERVER_ERROR, "model overloaded")
            }),
        );
        let message = failure(&groq(spawn_mock(app).await), b"data", "voice.mp3").await;
        assert!(
            message.contains("Transcription API error (500")
                && message.contains("model overloaded"),
            "{message}"
        );

        let app = Router::new().route(
            "/transcribe",
            routing::post(|| async { axum::Json(serde_json::json!({"status": "ok"})) }),
        );
        let message = failure(&groq(spawn_mock(app).await), b"data", "voice.wav").await;
        assert!(message.contains("missing field `text`"), "{message}");

        // A connection error names its cause, but not the URL's credentials.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let url = format!("http://{addr}/transcribe?api_key=do-not-expose");
        let message = failure(&groq(url), b"audio", "voice.wav").await;
        assert!(message.to_lowercase().contains("connect"), "{message}");
        assert!(!message.contains("do-not-expose"), "{message}");
    }
}
