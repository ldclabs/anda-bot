//! Streaming live ASR (local on-device TinyASR, StepFun Realtime ASR, and OpenAI
//! Realtime Transcription) with short-TTL standby socket pre-warming for cloud
//! backends and background model pre-loading for TinyASR. The local detector
//! owns turn boundaries (`turn_detection: null`). Only a completed transcript
//! after our commit is a prompt.
use anda_core::BoxError;
use base64::{Engine, engine::general_purpose::STANDARD};
use futures::{SinkExt, StreamExt};
use ic_auth_types::Xid;
use parking_lot::Mutex as SyncMutex;
use reqwest::Url;
use serde_json::{Value, json};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
    time::timeout,
};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::task::AbortOnDropHandle;

use crate::{config, runtime_admission::Permit, util::voice_socket};

/// Maximum age of a pre-warmed ASR socket before we discard it and reconnect
/// fresh, safely below upstream idle timeouts (typically 30–60 s).
const WARM_TTL: Duration = Duration::from_secs(15);

struct WarmSocket {
    socket: voice_socket::Socket,
    ready_at: Instant,
}

type WarmSlot = Arc<SyncMutex<Option<(JoinHandle<Option<WarmSocket>>, Instant)>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LiveAsrProtocol {
    /// StepFun `stepaudio-2.5-asr-stream` (16 kHz PCM, `session.update`, cumulative `text`+`stash`).
    StepFun,
    /// OpenAI Realtime Transcription WS (24 kHz PCM, incremental `delta`).
    OpenAiRealtime,
}

#[derive(Clone)]
pub(crate) enum LiveAsr {
    Remote(RemoteLiveAsr),
    TinyAsr(Arc<super::tinyasr::TinyAsrRuntime>),
}

#[derive(Clone)]
pub(crate) struct RemoteLiveAsr {
    protocol: LiveAsrProtocol,
    url: Url,
    key: String,
    settings: Value,
    /// In-flight or completed standby socket task. Synchronous lock ensures
    /// `start()` joins an in-flight `warm()` instead of opening a duplicate socket.
    warm: WarmSlot,
}

pub(crate) struct Utterance {
    audio: mpsc::Sender<Vec<u8>>,
    partial: watch::Receiver<String>,
    result: AbortOnDropHandle<Result<String, BoxError>>,
    bytes: usize,
}

impl LiveAsr {
    pub fn from_tinyasr(runtime: Arc<super::tinyasr::TinyAsrRuntime>) -> Option<Self> {
        runtime.live_enabled().then_some(Self::TinyAsr(runtime))
    }

    pub fn from_config(cfg: &config::StepFunSttConfig) -> Result<Option<Self>, BoxError> {
        RemoteLiveAsr::from_config(cfg).map(|opt| opt.map(Self::Remote))
    }

    pub fn from_openai_config(
        cfg: &config::OpenAiSttConfig,
        initial_prompt: Option<&str>,
    ) -> Result<Option<Self>, BoxError> {
        RemoteLiveAsr::from_openai_config(cfg, initial_prompt).map(|opt| opt.map(Self::Remote))
    }

    pub fn warm(&self) {
        match self {
            Self::Remote(remote) => remote.warm(),
            Self::TinyAsr(runtime) => runtime.warm(),
        }
    }

    pub fn start(&self, permit: Option<Permit>) -> Utterance {
        match self {
            Self::Remote(remote) => remote.start(permit),
            Self::TinyAsr(runtime) => runtime.start_utterance(permit),
        }
    }

    #[cfg(test)]
    fn session_update_payload(&self) -> Value {
        match self {
            Self::Remote(remote) => remote.session_update_payload(),
            Self::TinyAsr(_) => Value::Null,
        }
    }
}

impl RemoteLiveAsr {
    pub fn from_config(cfg: &config::StepFunSttConfig) -> Result<Option<Self>, BoxError> {
        let Some(endpoint) = config::normalize_optional(&cfg.stream_url) else {
            return Ok(None);
        };
        let url = Url::parse(&endpoint).map_err(|_| "Invalid transcription.stepfun.stream_url")?;
        voice_socket::validate(&url)?;
        let mut settings = json!({
            "model": "stepaudio-2.5-asr-stream",
            "language": cfg.language.trim(),
            "hotwords": config::normalize_list(&cfg.hotwords),
            "enable_itn": cfg.enable_itn,
            "full_rerun_on_commit": false,
        });
        if let Some(prompt) = config::normalize_optional(&cfg.prompt) {
            settings["prompt"] = prompt.into();
        }
        Ok(Some(Self {
            protocol: LiveAsrProtocol::StepFun,
            url,
            key: cfg.api_key.trim().into(),
            settings,
            warm: Arc::new(SyncMutex::new(None)),
        }))
    }

    pub fn from_openai_config(
        cfg: &config::OpenAiSttConfig,
        initial_prompt: Option<&str>,
    ) -> Result<Option<Self>, BoxError> {
        let Some(endpoint) = config::normalize_optional(&cfg.stream_url) else {
            return Ok(None);
        };
        let url = Url::parse(&endpoint).map_err(|_| "Invalid transcription.openai.stream_url")?;
        voice_socket::validate(&url)?;
        let model = cfg.stream_model.trim();
        let model = if model.is_empty() {
            "gpt-4o-mini-transcribe"
        } else {
            model
        };
        let mut settings = json!({
            "model": model,
        });
        if let Some(language) = config::normalize_optional(&cfg.language) {
            if matches!(model, "gpt-live-transcribe" | "gpt-transcribe") {
                settings["languages"] = json!([language]);
            } else {
                settings["language"] = language.into();
            }
        }
        if let Some(prompt) = initial_prompt.map(str::trim).filter(|p| !p.is_empty()) {
            settings["prompt"] = prompt.into();
        }
        Ok(Some(Self {
            protocol: LiveAsrProtocol::OpenAiRealtime,
            url,
            key: cfg.api_key.trim().into(),
            settings,
            warm: Arc::new(SyncMutex::new(None)),
        }))
    }

    /// Pre-connect and complete session setup in the background so the next
    /// utterance starts streaming PCM with zero handshake delay. Coalesces
    /// concurrent calls and lets `start()` join an in-flight handshake.
    pub fn warm(&self) {
        let mut slot = self.warm.lock();
        if slot
            .as_ref()
            .is_some_and(|(_, started)| started.elapsed() < WARM_TTL)
        {
            return;
        }
        if let Some((stale, _)) = slot.take() {
            stale.abort();
        }
        let this = self.clone();
        *slot = Some((
            tokio::spawn(async move {
                let socket = timeout(Duration::from_secs(10), this.connect_ready())
                    .await
                    .ok()?
                    .ok()?;
                Some(WarmSocket {
                    socket,
                    ready_at: Instant::now(),
                })
            }),
            Instant::now(),
        ));
    }

    fn session_update_payload(&self) -> Value {
        let id = Xid::new().to_string();
        match self.protocol {
            LiveAsrProtocol::StepFun => json!({
                "event_id": id,
                "type": "session.update",
                "session": {
                    "audio": {
                        "input": {
                            "format": {
                                "type": "pcm",
                                "codec": "pcm_s16le",
                                "rate": 16000,
                                "bits": 16,
                                "channel": 1
                            },
                            "transcription": self.settings
                        }
                    }
                }
            }),
            LiveAsrProtocol::OpenAiRealtime => json!({
                "event_id": id,
                "type": "session.update",
                "session": {
                    "type": "transcription",
                    "audio": {
                        "input": {
                            "format": {"type": "audio/pcm", "rate": 24000},
                            "transcription": self.settings,
                            "turn_detection": Value::Null,
                        }
                    }
                }
            }),
        }
    }

    async fn connect_ready(&self) -> Result<voice_socket::Socket, BoxError> {
        let mut socket = voice_socket::connect(&self.url, &self.key).await?;
        let update = self.session_update_payload();
        socket.send(Message::text(update.to_string())).await?;
        loop {
            let msg = socket
                .next()
                .await
                .ok_or("ASR closed before session.updated")??;
            match msg {
                Message::Text(body) => {
                    let event: Value = serde_json::from_str(&body)?;
                    let kind = event["type"].as_str();
                    if kind == Some("session.updated") {
                        return Ok(socket);
                    }
                    if kind == Some("error") {
                        return Err("ASR session setup failed".into());
                    }
                }
                Message::Close(_) => return Err("ASR closed before session.updated".into()),
                _ => {}
            }
        }
    }

    async fn take_warm(&self) -> Option<voice_socket::Socket> {
        let (handle, _) = self.warm.lock().take()?;
        let mut warm = handle.await.ok()??;
        if warm.ready_at.elapsed() >= WARM_TTL {
            return None;
        }
        // Discard the standby socket if the server already sent Close/Error.
        if let std::task::Poll::Ready(msg) = futures::poll!(warm.socket.next()) {
            match msg {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                _ => return None,
            }
        }
        Some(warm.socket)
    }

    pub fn start(&self, permit: Option<Permit>) -> Utterance {
        let (audio, rx) = mpsc::channel(24);
        let (tx, partial) = watch::channel(String::new());
        let config = self.clone();
        let result = AbortOnDropHandle::new(tokio::spawn(async move {
            let _permit = permit;
            timeout(Duration::from_secs(140), config.run(rx, tx))
                .await
                .map_err(|_| "Live transcription timed out")?
        }));
        Utterance {
            audio,
            partial,
            result,
            bytes: 0,
        }
    }

    async fn run(
        self,
        mut audio: mpsc::Receiver<Vec<u8>>,
        partial: watch::Sender<String>,
    ) -> Result<String, BoxError> {
        let mut socket = match self.take_warm().await {
            Some(socket) => socket,
            None => self.connect_ready().await?,
        };
        let mut committed = false;
        let mut delta_buffer = String::new();
        let mut resampler = Upsample24k::default();
        loop {
            let event = tokio::select! {
                biased;
                message = socket.next() => match message.ok_or("Incomplete ASR stream")?? {
                    Message::Text(body) => serde_json::from_str::<Value>(&body)?,
                    Message::Close(_) => return Err("ASR closed without a final transcript".into()),
                    _ => continue,
                },
                bytes = audio.recv(), if !committed => {
                    let id = Xid::new().to_string();
                    let message = match bytes {
                        Some(bytes) => {
                            let encoded = match self.protocol {
                                LiveAsrProtocol::StepFun => STANDARD.encode(&bytes),
                                LiveAsrProtocol::OpenAiRealtime => {
                                    STANDARD.encode(resampler.push(&bytes))
                                }
                            };
                            json!({"event_id": id, "type": "input_audio_buffer.append", "audio": encoded})
                        }
                        None => {
                            committed = true;
                            json!({"event_id": id, "type": "input_audio_buffer.commit"})
                        }
                    };
                    socket.send(Message::text(message.to_string())).await?;
                    continue;
                }
            };
            let kind = event["type"].as_str();
            match kind {
                Some("conversation.item.input_audio_transcription.delta") => match self.protocol {
                    LiveAsrProtocol::StepFun => {
                        let text = event["text"].as_str().unwrap_or_default();
                        let stash = event["stash"].as_str().unwrap_or_default();
                        partial.send_replace(format!("{text}{stash}"));
                    }
                    LiveAsrProtocol::OpenAiRealtime => {
                        let delta = event["delta"].as_str().unwrap_or_default();
                        if !delta.is_empty() {
                            delta_buffer.push_str(delta);
                            partial.send_replace(delta_buffer.clone());
                        }
                    }
                },
                Some("conversation.item.input_audio_transcription.completed") if committed => {
                    let text = event["transcript"]
                        .as_str()
                        .ok_or("Missing final transcript")?;
                    return Ok(text.trim().to_owned());
                }
                Some(
                    "error"
                    | "conversation.item.input_audio_transcription.failed"
                    | "conversation.item.input_audio_transcription.completed",
                ) => return Err("ASR stream failed or ended prematurely".into()),
                _ => {}
            }
        }
    }
}

/// Carry both the previous sample and the 2:3 phase across 16 kHz PCM chunks.
#[derive(Default)]
struct Upsample24k {
    previous: Option<i16>,
    second: bool,
}

impl Upsample24k {
    fn push(&mut self, input: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity((input.len() / 2 * 3).div_ceil(2) * 2);
        for &bytes in input.as_chunks::<2>().0 {
            let sample = i16::from_le_bytes(bytes);
            let a = i32::from(self.previous.replace(sample).unwrap_or(sample));
            let b = i32::from(sample);
            // A one-third-sample delay lets us interpolate without looking
            // ahead into the next chunk. Each pair ends on an exact sample.
            let interpolated = if self.second {
                (2 * a + b) / 3
            } else {
                (a + 2 * b) / 3
            };
            out.extend_from_slice(&(interpolated as i16).to_le_bytes());
            if self.second {
                out.extend_from_slice(&bytes);
            }
            self.second = !self.second;
        }
        out
    }
}

impl Utterance {
    pub(super) fn from_channels(
        audio: mpsc::Sender<Vec<u8>>,
        partial: watch::Receiver<String>,
        result: AbortOnDropHandle<Result<String, BoxError>>,
    ) -> Self {
        Self {
            audio,
            partial,
            result,
            bytes: 0,
        }
    }

    pub fn finished(&self) -> bool {
        self.result.is_finished()
    }

    pub fn subscribe_partial(&self) -> watch::Receiver<String> {
        self.partial.clone()
    }

    /// Keep microphone capture independent of network stalls. If the bounded
    /// queue overflows, the caller still owns the original WAV for fallback.
    pub fn append(&mut self, pcm: Vec<u8>) -> Result<String, BoxError> {
        if pcm.is_empty()
            || pcm.len() > 32_000
            || !pcm.len().is_multiple_of(2)
            || self.bytes + pcm.len() > 120 * 32_000
        {
            return Err("Invalid 16 kHz mono PCM chunk or utterance too long".into());
        }
        self.bytes += pcm.len();
        self.audio
            .try_send(pcm)
            .map_err(|_| "Live transcription unavailable")?;
        Ok(self.partial.borrow().clone())
    }

    pub async fn commit(self) -> Result<String, BoxError> {
        if self.bytes == 0 {
            return Err("No speech received".into());
        }
        drop(self.audio);
        timeout(Duration::from_secs(8), self.result)
            .await
            .map_err(|_| "Live transcription commit timed out")??
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn voice_stream_asr_replaces_captions_and_commits_in_order() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = config::StepFunSttConfig {
            api_key: "mock".into(),
            stream_url: Some(format!("ws://{}/asr", listener.local_addr().unwrap())),
            ..Default::default()
        };
        let mut session = LiveAsr::from_config(&config).unwrap().unwrap().start(None);
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut ids = std::collections::HashSet::new();
            for expected in [
                "session.update",
                "input_audio_buffer.append",
                "input_audio_buffer.append",
                "input_audio_buffer.commit",
            ] {
                let message = socket.next().await.unwrap().unwrap();
                let event: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                assert_eq!(event["type"], expected);
                assert!(ids.insert(event["event_id"].as_str().unwrap().to_owned()));
                let response = match expected {
                    "session.update" => {
                        let input = &event["session"]["audio"]["input"];
                        assert_eq!(input["format"]["rate"], 16000);
                        assert_eq!(input["transcription"]["model"], "stepaudio-2.5-asr-stream");
                        assert!(input.get("turn_detection").is_none());
                        json!({"type":"session.updated"})
                    }
                    "input_audio_buffer.append" => {
                        assert_eq!(event["audio"], "AQI=");
                        json!({"type":"conversation.item.input_audio_transcription.delta","text":if ids.len()==2 {"你"} else {"您好"},"stash":"呀"})
                    }
                    _ => {
                        json!({"type":"conversation.item.input_audio_transcription.completed","transcript":"您好。"})
                    }
                };
                socket
                    .send(Message::text(response.to_string()))
                    .await
                    .unwrap();
            }
        });
        assert!(session.append(vec![0]).is_err());
        assert!(session.append(vec![0; 32002]).is_err());
        for caption in ["你呀", "您好呀"] {
            session.append(vec![1, 2]).unwrap();
            timeout(Duration::from_secs(3), session.partial.changed())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(*session.partial.borrow_and_update(), caption);
        }
        assert_eq!(session.commit().await.unwrap(), "您好。");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn openai_realtime_live_asr_upsamples_accumulates_deltas_and_commits() {
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = config::OpenAiSttConfig {
            api_key: "sk-mock".into(),
            stream_url: Some(format!(
                "ws://{}/v1/realtime?intent=transcription",
                listener.local_addr().unwrap()
            )),
            stream_model: "gpt-4o-mini-transcribe".into(),
            language: Some("en".into()),
            ..Default::default()
        };
        let live = LiveAsr::from_openai_config(&config, Some("Anda Bot"))
            .unwrap()
            .unwrap();
        let mut session = live.start(None);
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            #[allow(clippy::result_large_err)]
            let mut socket =
                tokio_tungstenite::accept_hdr_async(stream, |req: &Request, res: Response| {
                    assert_eq!(req.headers()["authorization"], "Bearer sk-mock");
                    assert!(!req.headers().contains_key("openai-beta"));
                    Ok(res)
                })
                .await
                .unwrap();
            for expected in [
                "session.update",
                "input_audio_buffer.append",
                "input_audio_buffer.append",
                "input_audio_buffer.commit",
            ] {
                let message = socket.next().await.unwrap().unwrap();
                let event: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                assert_eq!(event["type"], expected);
                let response = match expected {
                    "session.update" => {
                        let s = &event["session"];
                        assert_eq!(s["type"], "transcription");
                        let input = &s["audio"]["input"];
                        assert_eq!(input["format"], json!({"type":"audio/pcm","rate":24000}));
                        assert_eq!(input["transcription"]["model"], "gpt-4o-mini-transcribe");
                        assert_eq!(input["transcription"]["language"], "en");
                        assert_eq!(input["transcription"]["prompt"], "Anda Bot");
                        assert_eq!(input.get("turn_detection"), Some(&Value::Null));
                        json!({"type": "session.updated"})
                    }
                    "input_audio_buffer.append" => {
                        let decoded = STANDARD.decode(event["audio"].as_str().unwrap()).unwrap();
                        // 2 samples at 16 kHz (4 bytes) -> 3 samples at 24 kHz (6 bytes)
                        assert_eq!(decoded.len(), 6);
                        json!({"type": "conversation.item.input_audio_transcription.delta", "delta": "Hello "})
                    }
                    _ => {
                        json!({"type": "conversation.item.input_audio_transcription.completed", "transcript": "Hello world."})
                    }
                };
                socket
                    .send(Message::text(response.to_string()))
                    .await
                    .unwrap();
            }
        });
        session.append(vec![0, 0, 100, 0]).unwrap();
        timeout(Duration::from_secs(3), session.partial.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*session.partial.borrow_and_update(), "Hello ");
        session.append(vec![100, 0, 200, 0]).unwrap();
        timeout(Duration::from_secs(3), session.partial.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*session.partial.borrow_and_update(), "Hello Hello ");
        assert_eq!(session.commit().await.unwrap(), "Hello world.");
        server.await.unwrap();
    }

    #[test]
    fn openai_transcribe_models_use_a_language_list() {
        for model in ["gpt-live-transcribe", "gpt-transcribe"] {
            let cfg = config::OpenAiSttConfig {
                stream_url: Some("wss://api.openai.com/v1/realtime?intent=transcription".into()),
                stream_model: model.into(),
                language: Some("zh".into()),
                ..Default::default()
            };
            let live = LiveAsr::from_openai_config(&cfg, None).unwrap().unwrap();
            let update = live.session_update_payload();
            let transcription = &update["session"]["audio"]["input"]["transcription"];
            assert_eq!(transcription["languages"], json!(["zh"]));
            assert!(transcription.get("language").is_none());
        }
    }

    #[test]
    fn openai_resampling_is_independent_of_chunk_boundaries() {
        let bytes: Vec<u8> = [0i16, 300, 600, 900, 1200, 1500]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();
        let whole = Upsample24k::default().push(&bytes);
        let samples: Vec<_> = whole
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(i16::from_le_bytes)
            .collect();
        assert_eq!(samples, [0, 100, 300, 500, 700, 900, 1100, 1300, 1500]);
        for size in [2, 4, 6] {
            let mut resampler = Upsample24k::default();
            let split: Vec<u8> = bytes
                .chunks(size)
                .flat_map(|chunk| resampler.push(chunk))
                .collect();
            assert_eq!(split, whole);
        }
    }

    #[tokio::test]
    async fn voice_stream_asr_rejects_unfinished_transcripts() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = config::StepFunSttConfig {
            api_key: "mock".into(),
            ..Default::default()
        };
        assert!(LiveAsr::from_config(&config).unwrap().is_none());
        config.stream_url = Some("ws://example.com/asr".into());
        assert!(LiveAsr::from_config(&config).is_err());
        config.stream_url = Some(format!("ws://{}/asr", listener.local_addr().unwrap()));
        let mut session = LiveAsr::from_config(&config).unwrap().unwrap().start(None);
        let (sent_early_tx, sent_early_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = socket.next().await;
            socket
                .send(Message::text(json!({"type":"session.updated"}).to_string()))
                .await
                .unwrap();
            let _ = socket.next().await;
            socket
                .send(Message::text(
                    json!({"type":"conversation.item.input_audio_transcription.completed","transcript":"early"}).to_string(),
                ))
                .await
                .unwrap();
            let _ = sent_early_tx.send(());
        });
        session.append(vec![1, 2]).unwrap();
        sent_early_rx.await.unwrap();
        tokio::task::yield_now().await;
        assert!(session.commit().await.is_err());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn voice_stream_asr_warm_socket_reused_without_second_handshake() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = config::StepFunSttConfig {
            api_key: "mock".into(),
            stream_url: Some(format!("ws://{}/asr", listener.local_addr().unwrap())),
            ..Default::default()
        };
        let live = LiveAsr::from_config(&config).unwrap().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            // Exactly one session.update (from warm), then append + commit directly.
            for expected in [
                "session.update",
                "input_audio_buffer.append",
                "input_audio_buffer.commit",
            ] {
                let message = socket.next().await.unwrap().unwrap();
                let event: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                assert_eq!(event["type"], expected);
                let response = match expected {
                    "session.update" => json!({"type": "session.updated"}),
                    "input_audio_buffer.append" => json!({
                        "type": "conversation.item.input_audio_transcription.delta",
                        "text": "你好",
                        "stash": ""
                    }),
                    _ => json!({
                        "type": "conversation.item.input_audio_transcription.completed",
                        "transcript": "你好！"
                    }),
                };
                socket
                    .send(Message::text(response.to_string()))
                    .await
                    .unwrap();
            }
        });

        live.warm();
        // Starting immediately joins the in-flight warm handshake instead of opening a 2nd socket.
        let mut session = live.start(None);
        session.append(vec![1, 2]).unwrap();
        assert_eq!(session.commit().await.unwrap(), "你好！");
        server.await.unwrap();
    }
}
