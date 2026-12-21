//! One StepFun WebSocket per utterance. The local detector owns turn
//! boundaries. Only a completed transcript after our commit is a prompt.
use anda_core::BoxError;
use base64::{Engine, engine::general_purpose::STANDARD};
use futures::{SinkExt, StreamExt};
use ic_auth_types::Xid;
use reqwest::Url;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    sync::{mpsc, watch},
    time::timeout,
};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::task::AbortOnDropHandle;

use crate::{config, runtime_admission::Permit, util::voice_socket};

#[derive(Clone)]
pub(crate) struct LiveAsr {
    url: Url,
    key: String,
    settings: Value,
}

pub(crate) struct Utterance {
    audio: mpsc::Sender<Vec<u8>>,
    partial: watch::Receiver<String>,
    result: AbortOnDropHandle<Result<String, BoxError>>,
    bytes: usize,
}

impl LiveAsr {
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
            url,
            key: cfg.api_key.trim().into(),
            settings,
        }))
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
        let mut socket = voice_socket::connect(&self.url, &self.key).await?;
        let update = json!({
            "event_id": Xid::new().to_string(), "type":"session.update",
            "session":{"audio":{"input":{
                "format":{"type":"pcm","codec":"pcm_s16le","rate":16000,"bits":16,"channel":1},
                "transcription":self.settings
            }}}
        });
        socket.send(Message::text(update.to_string())).await?;
        let mut ready = false;
        let mut committed = false;
        loop {
            let event = tokio::select! {
                bytes = audio.recv(), if ready && !committed => {
                    let id = Xid::new().to_string();
                    let message = match bytes {
                        Some(bytes) => json!({"event_id":id,"type":"input_audio_buffer.append","audio":STANDARD.encode(bytes)}),
                        None => {
                            committed = true;
                            json!({"event_id":id,"type":"input_audio_buffer.commit"})
                        }
                    };
                    socket.send(Message::text(message.to_string())).await?;
                    continue;
                }
                message = socket.next() => match message.ok_or("Incomplete ASR stream")?? {
                    Message::Text(body) => serde_json::from_str::<Value>(&body)?,
                    Message::Close(_) => return Err("ASR closed without a final transcript".into()),
                    _ => continue,
                }
            };
            match event["type"].as_str() {
                Some("session.updated") => ready = true,
                Some("conversation.item.input_audio_transcription.delta") => {
                    let text = event["text"].as_str().unwrap_or_default();
                    let stash = event["stash"].as_str().unwrap_or_default();
                    partial.send_replace(format!("{text}{stash}"));
                }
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

impl Utterance {
    pub fn finished(&self) -> bool {
        self.result.is_finished()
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
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = socket.next().await;
            socket
                .send(Message::text(r#"{"type":"session.updated"}"#))
                .await
                .unwrap();
            let _ = socket.next().await;
            socket.send(Message::text(r#"{"type":"conversation.item.input_audio_transcription.delta","text":"partial"}"#)).await.unwrap();
            socket.close(None).await.unwrap();
        });
        session.append(vec![1, 2]).unwrap();
        assert!(session.commit().await.is_err());
        server.await.unwrap();
    }
}
