use anda_core::BoxError;
use icu_properties::{CodePointSetData, props::UnifiedIdeograph};
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde::Serialize;
use tokio::sync::mpsc;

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

impl DeepSeekTtsProvider {
    async fn request(
        &self,
        text: &str,
        format: &'static str,
    ) -> Result<reqwest::Response, BoxError> {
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
            .header(ACCEPT, format!("audio/{format}"))
            .json(&SpeechRequest {
                text,
                voice_id: &self.voice_id,
                format,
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

        check_http_response(resp, "DeepSeek TTS").await
    }
}

#[async_trait::async_trait]
impl TtsProvider for DeepSeekTtsProvider {
    fn audio_format(&self) -> &'static str {
        "wav"
    }

    fn pcm_rate(&self) -> Option<u32> {
        Some(24_000)
    }

    async fn play(&self, text: &str, audio: mpsc::Sender<Vec<u8>>) -> Result<(), BoxError> {
        let mut response = self.request(text, "pcm").await?;
        let mime = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .unwrap_or_default()
            .trim();
        if !mime.eq_ignore_ascii_case("audio/pcm") {
            return Err("DeepSeek TTS expected audio/pcm".into());
        }

        // HTTP chunks can split a sample. Reblock into 120 ms frames, so
        // the first frame can play while the rest is still being synthesized.
        const FRAME_BYTES: usize = 24_000 * 2 * 120 / 1000;
        let mut frame = Vec::with_capacity(FRAME_BYTES);
        let mut sent = false;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| format!("Failed to read DeepSeek PCM stream: {:?}", e.without_url()))?
        {
            let mut data = chunk.as_ref();
            while !data.is_empty() {
                let n = data.len().min(FRAME_BYTES - frame.len());
                frame.extend_from_slice(&data[..n]);
                data = &data[n..];
                if frame.len() == FRAME_BYTES {
                    audio.send(frame).await.map_err(|_| "Playback stopped")?;
                    sent = true;
                    frame = Vec::with_capacity(FRAME_BYTES);
                }
            }
        }
        if (!sent && frame.is_empty()) || !frame.len().is_multiple_of(2) {
            return Err("DeepSeek TTS returned empty or truncated PCM audio".into());
        }
        if !frame.is_empty() {
            audio.send(frame).await.map_err(|_| "Playback stopped")?;
        }
        Ok(())
    }

    async fn synthesize(&self, text: &str) -> Result<Vec<u8>, BoxError> {
        let resp = self.request(text, self.audio_format()).await?;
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
    async fn pcm_rejects_empty_truncated_and_unexpected_responses() {
        let app = Router::new()
            .route(
                "/empty",
                post(|| async { ([("content-type", "audio/pcm")], "") }),
            )
            .route(
                "/short",
                post(|| async { ([("content-type", "audio/pcm")], vec![1; 3]) }),
            )
            .route(
                "/error",
                post(|| async { Json(json!({"error": "not audio"})) }),
            )
            .route(
                "/busy",
                post(|| async { (http::StatusCode::SERVICE_UNAVAILABLE, "busy") }),
            );
        let base = crate::test_support::spawn_http_mock(app).await;
        for (path, expected) in [
            ("empty", "empty"),
            ("short", "truncated"),
            ("error", "audio/pcm"),
            ("busy", "503"),
        ] {
            let provider = DeepSeekTtsProvider::new(
                &config::DeepSeekTtsConfig {
                    api_key: "test".into(),
                    api_url: format!("{base}/{path}"),
                    ..Default::default()
                },
                new_reqwest_client(),
            )
            .unwrap();
            let (tx, mut rx) = mpsc::channel(1);
            let err = provider.play("test", tx).await.unwrap_err().to_string();
            assert!(err.contains(expected), "{err}");
            assert!(rx.recv().await.is_none());
        }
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
