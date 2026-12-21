use anda_core::BoxError;
use icu_properties::{CodePointSetData, props::UnifiedIdeograph};
use reqwest::header::ACCEPT;
use serde::Serialize;

use super::{TTS_TIMEOUT, TtsProvider};
use crate::{
    config,
    util::{http_client::check_http_response, wav},
};

const MAX_BILLED_CHARS: usize = 10_000;

pub struct DeepSeekTtsProvider {
    api_url: reqwest::Url,
    api_key: String,
    voice_id: String,
    filter_markdown: bool,
    http: reqwest::Client,
}

impl DeepSeekTtsProvider {
    pub fn new(
        config: &config::DeepSeekTtsConfig,
        http: reqwest::Client,
    ) -> Result<Self, BoxError> {
        let (api_url, api_key) =
            config::deepseek_speech_endpoint("tts", &config.api_url, &config.api_key)?;
        let voice_id = config.voice_id.trim();
        if !matches!(voice_id, "stella" | "tide") {
            return Err("`tts.deepseek.voice_id` must be stella or tide".into());
        }
        Ok(Self {
            api_url,
            api_key,
            voice_id: voice_id.to_string(),
            filter_markdown: config.filter_markdown,
            http,
        })
    }
}

#[derive(Serialize)]
struct SpeechRequest<'a> {
    text: &'a str,
    voice_id: &'a str,
    format: &'static str,
    filter_markdown: bool,
}

#[async_trait::async_trait]
impl TtsProvider for DeepSeekTtsProvider {
    fn audio_format(&self) -> &'static str {
        "wav"
    }

    async fn synthesize(&self, text: &str) -> Result<Vec<u8>, BoxError> {
        // Han characters count twice. Even with six-byte JSON escapes, this
        // limit keeps the request (including the fixed fields) below 64 KiB.
        let han = CodePointSetData::new::<UnifiedIdeograph>();
        let billed: usize = text.chars().map(|c| 1 + usize::from(han.contains(c))).sum();
        if billed > MAX_BILLED_CHARS {
            return Err(format!(
                "DeepSeek TTS text too long ({billed} billed characters, max {MAX_BILLED_CHARS})"
            )
            .into());
        }

        let resp = self
            .http
            .post(self.api_url.clone())
            .bearer_auth(&self.api_key)
            .header(ACCEPT, "audio/wav")
            .json(&SpeechRequest {
                text,
                voice_id: &self.voice_id,
                format: self.audio_format(),
                filter_markdown: self.filter_markdown,
            })
            .timeout(TTS_TIMEOUT)
            .send()
            .await
            .map_err(|err| {
                format!(
                    "Failed to send DeepSeek TTS request: {:?}",
                    err.without_url()
                )
            })?;

        // Await the complete HTTP stream so an interrupted synthesis never
        // becomes a partial audio artifact.
        let resp = check_http_response(resp, "DeepSeek TTS").await?;
        let bytes = resp.bytes().await.map_err(|err| {
            format!(
                "Failed to read DeepSeek TTS response: {:?}",
                err.without_url()
            )
        })?;
        let mut audio = Vec::from(bytes);
        wav::finish_stream(&mut audio)
            .ok_or("DeepSeek TTS returned invalid or incomplete WAV audio")?;
        Ok(audio)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tts::{TtsArgs, TtsManager};
    use crate::util::{http_client::new_reqwest_client, wav::test_wav};
    use anda_core::Tool;
    use anda_engine::engine::EngineBuilder;
    use axum::{Json, Router, body::Body, http::HeaderMap, routing::post};
    use serde_json::{Value, json};

    #[tokio::test]
    async fn deepseek_tts_tool_streams_wav_with_configured_voice() {
        let app = Router::new().route("/v1/tools/tts", post(
            |headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(headers["authorization"], "Bearer sk-test");
                assert_eq!(headers["accept"], "audio/wav");
                assert_eq!(body, json!({
                    "text": "**你好**", "voice_id": "tide", "format": "wav", "filter_markdown": false
                }));
                let mut header = test_wav(1);
                let samples = header.split_off(44);
                let stream = futures::stream::iter([Ok::<_, std::io::Error>(header), Ok(samples)]);
                ([("content-type", "audio/wav")], Body::from_stream(stream))
            },
        ));
        let base = crate::test_support::spawn_http_mock(app).await;
        let config = config::TtsConfig {
            enabled: true,
            default_provider: "deepseek".into(),
            deepseek: Some(config::DeepSeekTtsConfig {
                api_key: " sk-test ".into(),
                api_url: format!("{base}/v1/tools/tts"),
                voice_id: " tide ".into(),
                filter_markdown: false,
            }),
            ..Default::default()
        };
        let manager = TtsManager::new(&config, new_reqwest_client())
            .unwrap()
            .unwrap();
        assert_eq!(manager.supported_audio_formats(), ["wav"]);
        let result = manager
            .call(
                EngineBuilder::new().mock_ctx().base,
                TtsArgs {
                    text: "**你好**".into(),
                    artifact_name: Some("greeting.mp3".into()),
                    ..Default::default()
                },
                vec![],
            )
            .await
            .unwrap();
        assert_eq!(result.output.provider, "deepseek");
        assert_eq!(result.output.artifact, "greeting.wav");
        assert_eq!(result.output.mime_type, "audio/wav");
        assert_eq!(result.artifacts[0].blob.as_ref().unwrap().0, test_wav(1));
    }

    #[tokio::test]
    async fn deepseek_tts_enforces_voice_and_billed_character_limits() {
        let app = Router::new().route(
            "/tts",
            post(|Json(body): Json<Value>| async move {
                assert_eq!(body["voice_id"], "stella");
                assert_eq!(body["filter_markdown"], true);
                test_wav(1)
            }),
        );
        let base = crate::test_support::spawn_http_mock(app).await;
        let mut config = config::DeepSeekTtsConfig {
            api_key: "sk-test".into(),
            api_url: format!("{base}/tts"),
            ..Default::default()
        };
        let provider = DeepSeekTtsProvider::new(&config, new_reqwest_client()).unwrap();
        let text = format!("{}{}", "汉".repeat(4000), "x".repeat(2000));
        provider.synthesize(&text).await.unwrap();
        let err = provider.synthesize(&(text + "a")).await.unwrap_err();
        assert!(err.to_string().contains("10001 billed characters"));
        config.voice_id = "unknown".into();
        assert!(DeepSeekTtsProvider::new(&config, new_reqwest_client()).is_err());
    }

    #[tokio::test]
    async fn deepseek_tts_rejects_errors_and_incomplete_audio() {
        let app = Router::new()
            .route(
                "/limit",
                post(|| async { (http::StatusCode::TOO_MANY_REQUESTS, "slow down") }),
            )
            .route(
                "/short",
                post(|| async {
                    let mut wav = test_wav(1);
                    wav.truncate(100);
                    wav
                }),
            )
            .route("/empty", post(|| async { "" }));
        let base = crate::test_support::spawn_http_mock(app).await;
        for (path, expected) in [
            ("limit", "429"),
            ("short", "incomplete WAV"),
            ("empty", "incomplete WAV"),
        ] {
            let config = config::DeepSeekTtsConfig {
                api_key: "sk-test".into(),
                api_url: format!("{base}/{path}"),
                ..Default::default()
            };
            let provider = DeepSeekTtsProvider::new(&config, new_reqwest_client()).unwrap();
            let err = provider.synthesize("hello").await.unwrap_err().to_string();
            assert!(err.contains(expected), "{err}");
        }
    }
}
