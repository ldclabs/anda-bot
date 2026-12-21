//! Short-lived playback scoped to one authenticated socket. Clients pull
//! audio, keeping slow speakers from filling the socket's shared writer.
use super::{TtsManager, WsConnection, params_from_value};
use anda_core::BoxError;
use base64::{Engine, engine::general_purpose::STANDARD};
use ic_auth_types::Xid;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio_util::task::AbortOnDropHandle;

#[derive(Default)]
pub(super) struct Playback(Mutex<HashMap<String, Segment>>);

struct Segment {
    audio: Arc<AsyncMutex<mpsc::Receiver<Vec<u8>>>>,
    task: AbortOnDropHandle<Result<(), BoxError>>,
    last_read: Instant,
}

pub(super) async fn dispatch(
    connection: &WsConnection,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let (arg,): (String,) = params_from_value(params)?;
    let playback = &connection.playback;
    match method {
        "voice/open" => {
            let tts = connection
                .state
                .voice_capabilities
                .tts
                .clone()
                .filter(|_| {
                    !connection
                        .engine
                        .tools(Some(&[TtsManager::NAME.to_string()]))
                        .is_empty()
                })
                .ok_or("Speech playback unavailable")?;
            let permit = connection.state.admission.enter().map_err(str::to_string)?;
            let mut segments = playback.0.lock();
            // A renderer can go away without closing its shared host socket.
            segments.retain(|_, segment| segment.last_read.elapsed() < Duration::from_secs(65));
            if segments.len() >= 4 {
                return Err("Too many simultaneous voice segments".into());
            }
            let (tx, rx) = mpsc::channel(4);
            let id = Xid::new().to_string();
            let task = AbortOnDropHandle::new(tokio::spawn(async move {
                let _permit = permit;
                tokio::time::timeout(Duration::from_secs(65), tts.play(&arg, tx))
                    .await
                    .map_err(|_| "Voice playback timed out")?
            }));
            segments.insert(
                id.clone(),
                Segment {
                    audio: Arc::new(AsyncMutex::new(rx)),
                    task,
                    last_read: Instant::now(),
                },
            );
            Ok(json!(id))
        }
        "voice/cancel" => {
            playback.0.lock().remove(&arg);
            Ok(json!(true))
        }
        _ => playback.read(&arg).await,
    }
}

impl Playback {
    async fn read(&self, id: &str) -> Result<Value, String> {
        let audio = {
            let mut segments = self.0.lock();
            let segment = segments.get_mut(id).ok_or("Unknown voice segment")?;
            segment.last_read = Instant::now();
            segment.audio.clone()
        };
        let mut rx = audio.try_lock().map_err(|_| "Concurrent voice read")?;
        if let Some(frame) = rx.recv().await {
            return Ok(json!(STANDARD.encode(frame)));
        }
        // EOF is successful only after a clean upstream finish. Cancellation
        // or disconnect drops the task even when a read is still pending.
        let segment = self.0.lock().remove(id).ok_or("Voice playback stopped")?;
        segment
            .task
            .await
            .map_err(|err| err.to_string())?
            .map_err(|err| err.to_string())?;
        Ok(Value::Null)
    }
}
