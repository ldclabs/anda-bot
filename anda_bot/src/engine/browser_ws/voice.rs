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
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use tokio_util::task::AbortOnDropHandle;

#[derive(Default)]
pub(super) struct Playback {
    segments: Mutex<HashMap<String, Segment>>,
    utterances: Mutex<HashMap<String, LiveUtterance>>,
}

struct LiveUtterance {
    utterance: crate::transcription::Utterance,
    _caption_task: AbortOnDropHandle<()>,
    gate: oneshot::Receiver<()>,
}

/// Maximum pipelined `voice/read` RPCs allowed in flight per segment.
/// Keeps frames flowing back-to-back without letting a slow client exhaust the
/// shared WebSocket writer.
const MAX_CONCURRENT_READS: usize = 4;

struct Segment {
    audio: Arc<AsyncMutex<mpsc::Receiver<Vec<u8>>>>,
    task: AbortOnDropHandle<Result<(), BoxError>>,
    last_read: Instant,
    pending_reads: Arc<AtomicUsize>,
    finished_cleanly: Arc<AtomicBool>,
    read_gate: oneshot::Receiver<()>,
}

struct TurnGate {
    prev: oneshot::Receiver<()>,
    _next: oneshot::Sender<()>,
}

struct ReadReservation {
    audio: Arc<AsyncMutex<mpsc::Receiver<Vec<u8>>>>,
    _pending: PendingReadGuard,
    finished_cleanly: Arc<AtomicBool>,
    gate: TurnGate,
}

/// Per-segment/per-utterance FIFO ticket reserved synchronously in the
/// WebSocket read loop before spawning each request task, so concurrent
/// pipelined `voice/read` and `voice/asr_append` RPCs execute in arrival order.
pub(super) struct OrderTicket(OrderKind);

enum OrderKind {
    Read(Result<ReadReservation, &'static str>),
    Utterance(TurnGate),
}

fn ready_gate() -> oneshot::Receiver<()> {
    let (tx, rx) = oneshot::channel();
    let _ = tx.send(());
    rx
}

fn take_turn(tail: &mut oneshot::Receiver<()>) -> TurnGate {
    let (next_tx, next_rx) = oneshot::channel();
    let prev = std::mem::replace(tail, next_rx);
    TurnGate {
        prev,
        _next: next_tx,
    }
}

struct PendingReadGuard(Arc<AtomicUsize>);

impl Drop for PendingReadGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
pub(super) async fn dispatch(
    connection: &WsConnection,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    dispatch_ordered(connection, method, params, None).await
}

pub(super) async fn dispatch_ordered(
    connection: &WsConnection,
    method: &str,
    params: Value,
    order: Option<OrderTicket>,
) -> Result<Value, String> {
    if method.starts_with("voice/asr_") {
        let gate = match order {
            Some(OrderTicket(OrderKind::Utterance(gate))) => Some(gate),
            _ => None,
        };
        return recognition(connection, method, params, gate).await;
    }
    let live = method == "voice/reply";
    let arg = if live {
        if params != json!([]) {
            return Err("Unexpected voice reply parameters".into());
        }
        String::new()
    } else {
        let (arg,): (String,) = params_from_value(params)?;
        arg
    };
    let playback = &connection.playback;
    match method {
        "voice/open" | "voice/reply" => {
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
            let mut segments = playback.segments.lock();
            // A renderer can go away without closing its shared host socket;
            // keep segments whose read RPC is currently waiting on audio.
            segments.retain(|_, segment| {
                segment.pending_reads.load(Ordering::Acquire) > 0
                    || segment.audio.try_lock().is_err()
                    || segment.last_read.elapsed() < Duration::from_secs(65)
            });
            if segments.len() >= 4 {
                return Err("Too many simultaneous voice segments".into());
            }
            let (tx, rx) = mpsc::channel(8);
            let id = Xid::new().to_string();
            let reply = if live {
                if !tts.supports_live() {
                    return Err("Incremental speech unavailable".into());
                }
                Some(
                    connection
                        .state
                        .events
                        .speech
                        .register(connection.caller, id.clone()),
                )
            } else {
                None
            };
            let task = AbortOnDropHandle::new(tokio::spawn(async move {
                let _permit = permit;
                if let Some(reply) = reply {
                    let input = tokio::time::timeout(Duration::from_secs(15), reply)
                        .await
                        .map_err(|_| "Voice reply was not submitted")??;
                    tokio::time::timeout(Duration::from_secs(300), tts.play_live(input, tx))
                        .await
                        .map_err(|_| "Voice reply timed out")?
                } else {
                    tokio::time::timeout(Duration::from_secs(65), tts.play(&arg, tx))
                        .await
                        .map_err(|_| "Voice playback timed out")?
                }
            }));
            segments.insert(
                id.clone(),
                Segment {
                    audio: Arc::new(AsyncMutex::new(rx)),
                    task,
                    last_read: Instant::now(),
                    pending_reads: Arc::new(AtomicUsize::new(0)),
                    finished_cleanly: Arc::new(AtomicBool::new(false)),
                    read_gate: ready_gate(),
                },
            );
            Ok(json!(id))
        }
        "voice/cancel" => {
            playback.segments.lock().remove(&arg);
            Ok(json!(true))
        }
        _ => {
            let reserved = match order {
                Some(OrderTicket(OrderKind::Read(res))) => Some(res),
                _ => None,
            };
            playback.read(&arg, reserved).await
        }
    }
}

impl Playback {
    /// Synchronously reserves FIFO execution order for pipelined voice stream
    /// requests on the WebSocket read loop before spawning their request tasks.
    pub(super) fn reserve_order(
        &self,
        method: Option<&str>,
        params: &Value,
    ) -> Option<OrderTicket> {
        let arr = params.as_array()?;
        match method? {
            "voice/read" if arr.len() == 1 => {
                let id = arr[0].as_str()?;
                match self.reserve_read(id) {
                    Ok(reservation) => Some(OrderTicket(OrderKind::Read(Ok(reservation)))),
                    Err("Unknown voice segment") => None,
                    Err(err) => Some(OrderTicket(OrderKind::Read(Err(err)))),
                }
            }
            "voice/asr_append" if arr.len() == 2 => {
                let id = arr[0].as_str()?;
                let mut sessions = self.utterances.lock();
                let session = sessions.get_mut(id)?;
                Some(OrderTicket(OrderKind::Utterance(take_turn(
                    &mut session.gate,
                ))))
            }
            "voice/asr_commit" if arr.len() == 1 => {
                let id = arr[0].as_str()?;
                let mut sessions = self.utterances.lock();
                let session = sessions.get_mut(id)?;
                Some(OrderTicket(OrderKind::Utterance(take_turn(
                    &mut session.gate,
                ))))
            }
            _ => None,
        }
    }

    fn reserve_read(&self, id: &str) -> Result<ReadReservation, &'static str> {
        let mut segments = self.segments.lock();
        let segment = segments.get_mut(id).ok_or("Unknown voice segment")?;
        let current = segment.pending_reads.load(Ordering::Acquire);
        if current >= MAX_CONCURRENT_READS {
            return Err("Too many concurrent voice reads");
        }
        segment.pending_reads.fetch_add(1, Ordering::AcqRel);
        segment.last_read = Instant::now();
        Ok(ReadReservation {
            audio: segment.audio.clone(),
            _pending: PendingReadGuard(segment.pending_reads.clone()),
            finished_cleanly: segment.finished_cleanly.clone(),
            gate: take_turn(&mut segment.read_gate),
        })
    }

    async fn read(
        &self,
        id: &str,
        reserved: Option<Result<ReadReservation, &'static str>>,
    ) -> Result<Value, String> {
        let ReadReservation {
            audio,
            _pending,
            finished_cleanly,
            gate,
        } = match reserved {
            Some(res) => res?,
            None => self.reserve_read(id)?,
        };
        let TurnGate { prev, _next } = gate;
        let _ = prev.await;
        let mut rx = audio.lock().await;
        if let Some(frame) = rx.recv().await {
            drop(rx);
            drop(_next);
            return Ok(json!(STANDARD.encode(frame)));
        }
        // A preceding pipelined read already observed clean EOF and retired the segment.
        if finished_cleanly.load(Ordering::Acquire) {
            return Ok(Value::Null);
        }
        // EOF is successful only after a clean upstream finish. Cancellation
        // or disconnect drops the task even when a read is still pending.
        let segment = self
            .segments
            .lock()
            .remove(id)
            .ok_or("Voice playback stopped")?;
        segment
            .task
            .await
            .map_err(|err| err.to_string())?
            .map_err(|err| err.to_string())?;
        finished_cleanly.store(true, Ordering::Release);
        Ok(Value::Null)
    }
}

async fn recognition(
    connection: &WsConnection,
    method: &str,
    params: Value,
    gate: Option<TurnGate>,
) -> Result<Value, String> {
    let sessions = &connection.playback.utterances;
    let live_asr = || {
        connection
            .state
            .voice_capabilities
            .live_asr
            .as_ref()
            .filter(|_| {
                !connection
                    .engine
                    .tools(Some(&[super::TranscriptionManager::NAME.to_owned()]))
                    .is_empty()
            })
            .ok_or_else(|| "Live transcription unavailable".to_string())
    };
    match method {
        "voice/asr_warm" => {
            if params != json!([]) {
                return Err("Unexpected ASR parameters".into());
            }
            let live = live_asr()?;
            live.warm();
            Ok(json!(true))
        }
        "voice/asr_open" => {
            if params != json!([]) {
                return Err("Unexpected ASR parameters".into());
            }
            let live = live_asr()?;
            let permit = connection.state.admission.enter().map_err(str::to_string)?;
            let mut sessions = sessions.lock();
            sessions.retain(|_, s| !s.utterance.finished());
            if sessions.len() >= 2 {
                return Err("Too many live utterances".into());
            }
            let id = Xid::new().to_string();
            let utterance = live.start(Some(permit));
            let mut partial = utterance.subscribe_partial();
            let writer = connection.writer.clone();
            let push_id = id.clone();
            let caption_task = AbortOnDropHandle::new(tokio::spawn(async move {
                while partial.changed().await.is_ok() {
                    let text = partial.borrow_and_update().clone();
                    let payload = json!({
                        "jsonrpc": "2.0",
                        "method": "voice/asr_delta",
                        "params": { "id": push_id, "text": text },
                    })
                    .to_string();
                    if writer.try_send(payload).is_err() {
                        // Drop only if the channel closed; a full buffer skips
                        // one interim caption and delivers the next revision.
                        if writer.is_closed() {
                            break;
                        }
                    }
                }
            }));
            sessions.insert(
                id.clone(),
                LiveUtterance {
                    utterance,
                    _caption_task: caption_task,
                    gate: ready_gate(),
                },
            );
            Ok(json!(id))
        }
        "voice/asr_append" => {
            let (id, data): (String, String) = params_from_value(params)?;
            if data.len() > 42668 {
                return Err("ASR chunk too large".into());
            }
            let bytes = STANDARD.decode(data).map_err(|_| "Invalid PCM encoding")?;
            let _turn = if let Some(gate) = gate {
                let _ = gate.prev.await;
                Some(gate._next)
            } else {
                None
            };
            let mut sessions = sessions.lock();
            let session = sessions.get_mut(&id).ok_or("Unknown utterance")?;
            let text = session.utterance.append(bytes).map_err(|e| e.to_string())?;
            Ok(json!(text))
        }
        _ => {
            let (id,): (String,) = params_from_value(params)?;
            if method == "voice/asr_cancel" {
                sessions.lock().remove(&id);
                return Ok(json!(true));
            }
            let _turn = if let Some(gate) = gate {
                let _ = gate.prev.await;
                Some(gate._next)
            } else {
                None
            };
            let session = sessions.lock().remove(&id);
            drop(_turn);
            let text = session
                .ok_or("Unknown utterance")?
                .utterance
                .commit()
                .await
                .map_err(|e| e.to_string())?;
            Ok(json!(text))
        }
    }
}
