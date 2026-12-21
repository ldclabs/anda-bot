use anda_core::BoxError;
use reqwest::header::CONTENT_TYPE;
use serde_json::json;
use tokio::sync::mpsc;

use super::{TTS_TIMEOUT, TtsProvider, stream_pcm_response};
use crate::{config, util::http_client::check_http_response};

const OPENAI_TTS_URL: &str = "https://api.openai.com/v1/audio/speech";

/// OpenAI TTS provider (`POST /v1/audio/speech`).
pub struct OpenAiTtsProvider {
    api_url: String,
    api_key: String,
    model: String,
    speed: f64,
    voice: String,
    http: reqwest::Client,
}

impl OpenAiTtsProvider {
    pub fn new(config: &config::OpenAiTtsConfig, http: reqwest::Client) -> Result<Self, BoxError> {
        if config.api_key.trim().is_empty() {
            return Err("OpenAI TTS API key must not be empty".into());
        }

        Ok(Self {
            api_url: OPENAI_TTS_URL.to_string(),
            api_key: config.api_key.trim().to_string(),
            model: config.model.clone(),
            speed: config.speed,
            voice: config.voice.clone(),
            http,
        })
    }

    async fn request(&self, text: &str, format: &str) -> Result<reqwest::Response, BoxError> {
        let body = json!({
            "model": self.model,
            "input": text,
            "voice": self.voice,
            "speed": self.speed,
            "response_format": format,
        });

        let resp = self
            .http
            .post(&self.api_url)
            .bearer_auth(&self.api_key)
            .json(&body)
            .timeout(TTS_TIMEOUT)
            .send()
            .await
            .map_err(|err| format!("Failed to send OpenAI TTS request: {:?}", err.without_url()))?;

        check_http_response(resp, "OpenAI TTS").await
    }
}

#[async_trait::async_trait]
impl TtsProvider for OpenAiTtsProvider {
    fn pcm_rate(&self) -> Option<u32> {
        Some(24_000)
    }

    async fn play(&self, text: &str, audio: mpsc::Sender<Vec<u8>>) -> Result<(), BoxError> {
        let resp = self.request(text, "pcm").await?;
        let mime = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if mime.starts_with("text/") || mime == "application/json" {
            return Err(format!("OpenAI TTS returned unexpected content-type '{mime}'").into());
        }
        stream_pcm_response(resp, 24_000, audio, "OpenAI TTS").await
    }

    async fn synthesize(&self, text: &str) -> Result<Vec<u8>, BoxError> {
        let resp = self.request(text, "mp3").await?;
        let bytes = resp.bytes().await.map_err(|err| {
            format!(
                "Failed to read OpenAI TTS response body: {:?}",
                err.without_url()
            )
        })?;
        Ok(Vec::from(bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::http_client::new_reqwest_client;

    #[test]
    fn new_rejects_empty_api_key() {
        let config = config::OpenAiTtsConfig {
            api_key: "   ".to_string(),
            ..Default::default()
        };

        let err = OpenAiTtsProvider::new(&config, new_reqwest_client())
            .map(|_| ())
            .unwrap_err();
        assert!(err.to_string().contains("API key must not be empty"));
    }

    #[test]
    fn new_trims_api_key_and_copies_config() {
        let config = config::OpenAiTtsConfig {
            api_key: "  sk-test  ".to_string(),
            model: "tts-1-hd".to_string(),
            speed: 1.5,
            voice: "nova".to_string(),
        };

        let provider = OpenAiTtsProvider::new(&config, new_reqwest_client()).unwrap();
        assert_eq!(provider.api_key, "sk-test");
        assert_eq!(provider.model, "tts-1-hd");
        assert_eq!(provider.speed, 1.5);
        assert_eq!(provider.voice, "nova");
        assert_eq!(provider.audio_format(), "mp3");
        assert_eq!(provider.pcm_rate(), Some(24_000));
        assert!(provider.supports_live());
    }

    #[tokio::test]
    async fn play_streams_24khz_pcm_chunks() {
        use axum::{Json, Router, body::Body, routing::post};

        let app = Router::new().route(
            "/speech",
            post(|Json(body): Json<serde_json::Value>| async move {
                assert_eq!(body["response_format"], "pcm");
                assert_eq!(body["input"], "hello");
                let chunks = [
                    Ok::<_, std::io::Error>(vec![1u8; 1000]),
                    Ok(vec![2u8; 2000]),
                ];
                (
                    [("content-type", "application/octet-stream")],
                    Body::from_stream(futures::stream::iter(chunks)),
                )
            }),
        );
        let base = crate::test_support::spawn_http_mock(app).await;
        let provider = OpenAiTtsProvider {
            api_url: format!("{base}/speech"),
            api_key: "sk-test".into(),
            model: "tts-1".into(),
            speed: 1.0,
            voice: "alloy".into(),
            http: new_reqwest_client(),
        };
        let (tx, mut rx) = mpsc::channel(4);
        provider.play("hello", tx).await.unwrap();
        let first = rx.recv().await.unwrap();
        assert_eq!(first.len(), 2880);
        let second = rx.recv().await.unwrap();
        assert_eq!(second.len(), 120);
        assert!(rx.recv().await.is_none());
    }
}
