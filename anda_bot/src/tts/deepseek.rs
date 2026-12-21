use anda_core::BoxError;
use futures::{SinkExt, StreamExt};
use icu_properties::{CodePointSetData, props::UnifiedIdeograph};
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::VecDeque;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use super::{SpeechEvent, TTS_TIMEOUT, TtsProvider, pcm_frame_bytes, stream_pcm_response};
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
    fn ws_url(&self) -> Result<reqwest::Url, BoxError> {
        let mut url = self.api_url.clone();
        url.set_scheme(if url.scheme() == "https" { "wss" } else { "ws" })
            .map_err(|_| "Invalid speech endpoint")?;
        url.query_pairs_mut()
            .append_pair("voice_id", &self.voice_id)
            .append_pair("format", "pcm")
            .append_pair(
                "filter_markdown",
                if self.filter_markdown {
                    "true"
                } else {
                    "false"
                },
            );
        Ok(url)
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

    fn supports_live(&self) -> bool {
        true
    }

    async fn play_live(
        &self,
        mut text: mpsc::Receiver<SpeechEvent>,
        audio: mpsc::Sender<Vec<u8>>,
        limit: usize,
    ) -> Result<(), BoxError> {
        let url = self.ws_url()?;
        let han = CodePointSetData::new::<UnifiedIdeograph>();
        let (mut chars, mut billed) = (0usize, 0usize);
        let mut ever_received = false;
        let first_bytes = pcm_frame_bytes(24_000, true);
        let steady_bytes = pcm_frame_bytes(24_000, false);

        'steps: loop {
            let mut pending: VecDeque<String> = VecDeque::new();
            let mut step_ended = false;
            let mut turn_finished = false;

            // Wait for a step to start (`Start` pre-connects the socket in
            // parallel with the LLM's first tokens; `Text` connects directly).
            match text.recv().await {
                Some(SpeechEvent::Start) => {}
                Some(SpeechEvent::Text(s)) => pending.push_back(s),
                Some(SpeechEvent::StepEnd) => continue 'steps,
                Some(SpeechEvent::Finish) => {
                    return if ever_received {
                        Ok(())
                    } else {
                        Err("No incremental reply".into())
                    };
                }
                None => {
                    return if ever_received {
                        Err("Live reply cancelled".into())
                    } else {
                        Err("No incremental reply".into())
                    };
                }
            }

            // Phase A: Connect upstream WS while buffering any arriving text.
            let connect = crate::util::voice_socket::connect(&url, &self.api_key);
            tokio::pin!(connect);
            let mut socket = loop {
                tokio::select! {
                    res = &mut connect => break res?,
                    ev = text.recv(), if !step_ended => match ev {
                        Some(SpeechEvent::Text(s)) => pending.push_back(s),
                        Some(SpeechEvent::StepEnd) => {
                            if pending.is_empty() {
                                continue 'steps;
                            }
                            step_ended = true;
                        }
                        Some(SpeechEvent::Finish) => {
                            if pending.is_empty() {
                                return if ever_received {
                                    Ok(())
                                } else {
                                    Err("No incremental reply".into())
                                };
                            }
                            step_ended = true;
                            turn_finished = true;
                        }
                        Some(SpeechEvent::Start) => {}
                        None => return Err("Live reply cancelled".into()),
                    }
                }
            };

            // Phase B: Stream this step's text and PCM audio. Closing the
            // socket cleanly on `StepEnd` ensures long tool executions do not
            // idle-drop the upstream connection before the next step speaks.
            let mut sent_any = false;
            let mut finish_text_sent = false;
            let mut step_received = false;
            let mut odd_byte = None;

            loop {
                while let Some(s) = pending.pop_front() {
                    for c in s.chars() {
                        chars += 1;
                        billed += 1 + usize::from(han.contains(c));
                    }
                    if chars > limit || billed > MAX_BILLED_CHARS {
                        return Err("Live reply exceeds speech limit".into());
                    }
                    let event = json!({"event":"text","text":s});
                    socket.send(Message::text(event.to_string())).await?;
                    sent_any = true;
                }
                if step_ended && !finish_text_sent {
                    if !sent_any {
                        if turn_finished {
                            return if ever_received {
                                Ok(())
                            } else {
                                Err("No incremental reply".into())
                            };
                        }
                        continue 'steps;
                    }
                    finish_text_sent = true;
                    socket
                        .send(Message::text(r#"{"event":"finish_text"}"#))
                        .await?;
                }

                let read_timeout = if finish_text_sent {
                    std::time::Duration::from_secs(15)
                } else if !sent_any {
                    // Guard against slow thinking models: if the pre-connected
                    // socket idles before any text is sent, drop it quietly and
                    // wait for the first `Text` event to reconnect.
                    std::time::Duration::from_secs(25)
                } else {
                    std::time::Duration::from_secs(60)
                };

                tokio::select! {
                    ev = text.recv(), if !step_ended => match ev {
                        Some(SpeechEvent::Text(s)) => pending.push_back(s),
                        Some(SpeechEvent::StepEnd) => step_ended = true,
                        Some(SpeechEvent::Finish) => {
                            step_ended = true;
                            turn_finished = true;
                        }
                        Some(SpeechEvent::Start) => {}
                        None => return Err("Live reply cancelled".into()),
                    },
                    incoming = tokio::time::timeout(read_timeout, socket.next()) => {
                        match incoming {
                            Err(_) if !sent_any => continue 'steps,
                            Err(_) => return Err("DeepSeek speech stream stalled".into()),
                            Ok(None) if !sent_any => continue 'steps,
                            Ok(None) => return Err("Incomplete DeepSeek speech stream".into()),
                            Ok(Some(Err(_))) if !sent_any => continue 'steps,
                            Ok(Some(Err(err))) => return Err(err.into()),
                            Ok(Some(Ok(Message::Binary(bytes)))) => {
                                let mut data = Vec::with_capacity(bytes.len() + 1);
                                data.extend(odd_byte.take());
                                data.extend_from_slice(&bytes);
                                if data.len() % 2 == 1 {
                                    odd_byte = data.pop();
                                }
                                let mut slice = data.as_slice();
                                while !slice.is_empty() {
                                    let chunk_len = if !ever_received {
                                        first_bytes
                                    } else {
                                        steady_bytes
                                    };
                                    let n = slice.len().min(chunk_len);
                                    audio
                                        .send(slice[..n].to_vec())
                                        .await
                                        .map_err(|_| "Playback stopped")?;
                                    slice = &slice[n..];
                                    step_received = true;
                                    ever_received = true;
                                }
                            }
                            Ok(Some(Ok(Message::Text(msg)))) => {
                                let event: Value = serde_json::from_str(&msg)?;
                                if event["event"] == "finish"
                                    && event["code"] == "success"
                                    && finish_text_sent
                                    && step_received
                                    && odd_byte.is_none()
                                {
                                    if turn_finished {
                                        return Ok(());
                                    }
                                    continue 'steps;
                                }
                                return Err("Invalid or failed DeepSeek speech stream".into());
                            }
                            Ok(Some(Ok(Message::Close(_)))) if !sent_any => continue 'steps,
                            Ok(Some(Ok(Message::Close(_)))) => {
                                return Err("Incomplete DeepSeek speech stream".into());
                            }
                            Ok(Some(Ok(_))) => {}
                        }
                    }
                }
            }
        }
    }

    async fn play(&self, text: &str, audio: mpsc::Sender<Vec<u8>>) -> Result<(), BoxError> {
        let response = self.request(text, "pcm").await?;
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
        stream_pcm_response(response, 24_000, audio, "DeepSeek TTS").await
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

    #[tokio::test]
    async fn deepseek_play_live_preconnects_and_reconnects_cleanly_across_step_end() {
        use tokio_tungstenite::accept_async;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let provider = DeepSeekTtsProvider::new(
            &config::DeepSeekTtsConfig {
                api_key: "sk-test".into(),
                api_url: format!("http://{addr}/tts"),
                ..Default::default()
            },
            new_reqwest_client(),
        )
        .unwrap();

        let server = tokio::spawn(async move {
            // Two separate WebSocket sessions: one per speaking step across a tool boundary.
            for (expected_text, sample) in
                [("我帮你查一下。", vec![1, 2]), ("查到了。", vec![3, 4])]
            {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = accept_async(stream).await.unwrap();
                let msg = ws.next().await.unwrap().unwrap();
                let ev: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                assert_eq!(ev, json!({"event": "text", "text": expected_text}));
                ws.send(Message::binary(sample)).await.unwrap();
                let fin = ws.next().await.unwrap().unwrap();
                assert_eq!(fin.to_text().unwrap(), r#"{"event":"finish_text"}"#);
                ws.send(Message::text(r#"{"event":"finish","code":"success"}"#))
                    .await
                    .unwrap();
            }
        });

        let (text_tx, text_rx) = mpsc::channel(16);
        let (audio_tx, mut audio_rx) = mpsc::channel(8);
        let run = tokio::spawn(async move { provider.play_live(text_rx, audio_tx, 1000).await });

        text_tx.send(SpeechEvent::Start).await.unwrap();
        text_tx
            .send(SpeechEvent::Text("我帮你查一下。".into()))
            .await
            .unwrap();
        text_tx.send(SpeechEvent::StepEnd).await.unwrap();
        assert_eq!(audio_rx.recv().await.unwrap(), vec![1, 2]);

        // Step 2 opens a fresh socket after the tool finishes.
        text_tx.send(SpeechEvent::Start).await.unwrap();
        text_tx
            .send(SpeechEvent::Text("查到了。".into()))
            .await
            .unwrap();
        text_tx.send(SpeechEvent::Finish).await.unwrap();
        assert_eq!(audio_rx.recv().await.unwrap(), vec![3, 4]);
        assert!(audio_rx.recv().await.is_none());

        run.await.unwrap().unwrap();
        server.await.unwrap();
    }
}
