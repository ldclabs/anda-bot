//! Ephemeral, single-use pairing between a voice socket and a foreground
//! request by the same caller. A preview never blocks or modifies inference.
use anda_core::Principal;
use anda_engine::model::{CompletionText, TextObserver};
use parking_lot::Mutex;
use serde_json::{Map, Value};
use std::{collections::HashMap, sync::Arc};
use tokio::sync::{mpsc, oneshot};

use crate::util::request_meta::keys;

type Input = mpsc::Receiver<Option<String>>;

#[derive(Default)]
pub(super) struct Replies(Mutex<HashMap<(Principal, String), oneshot::Sender<Input>>>);

impl Replies {
    pub fn register(&self, caller: Principal, id: String) -> oneshot::Receiver<Input> {
        let (tx, rx) = oneshot::channel();
        let mut pending = self.0.lock();
        pending.retain(|_, tx| !tx.is_closed());
        pending.insert((caller, id), tx);
        rx
    }

    pub fn claim(&self, caller: &Principal, meta: &Map<String, Value>) -> Option<SpokenReply> {
        if !meta.get(keys::VOICE_REPLY)?.as_bool()? {
            return None;
        }
        let id = meta.get(keys::VOICE_STREAM)?.as_str()?;
        let pending = self.0.lock().remove(&(*caller, id.to_owned()))?;
        let (tx, rx) = mpsc::channel(64);
        pending.send(rx).ok()?;
        Some(SpokenReply(Arc::new(Mutex::new(Preview {
            tx: Some(tx),
            ..Default::default()
        }))))
    }
}

pub(super) struct SpokenReply(Arc<Mutex<Preview>>);

impl SpokenReply {
    pub fn observer(&self) -> TextObserver {
        let preview = self.0.clone();
        Arc::new(move |event| preview.lock().update(event))
    }

    pub fn finish(self) {
        let mut preview = self.0.lock();
        if !preview.suppressed {
            preview.flush();
            if let Some(tx) = preview.tx.take() {
                let _ = tx.try_send(None);
            }
        }
    }
}

#[derive(Default)]
struct Preview {
    tx: Option<mpsc::Sender<Option<String>>>,
    pending: String,
    sent: bool,
    suppressed: bool,
}

impl Preview {
    fn update(&mut self, event: CompletionText<'_>) {
        if self.tx.is_none() {
            return;
        }
        match event {
            CompletionText::Start | CompletionText::Suppress => {
                self.pending.clear();
                self.suppressed = event == CompletionText::Suppress;
                // Audio already heard cannot be retracted or replayed on retry.
                if self.sent {
                    self.tx = None;
                }
            }
            CompletionText::Delta(s) if !self.suppressed => {
                // Some compatible models put <think> in ordinary text. Stop
                // before the opening delimiter, even if the tag spans deltas.
                if s.contains('<') || self.pending.len() + s.len() > 65536 {
                    self.update(CompletionText::Suppress);
                    return;
                }
                self.pending.push_str(s);
                if s.contains(['。', '！', '？', '，', '!', '?', '.', ',', '\n'])
                    || self.pending.chars().count() >= if self.sent { 48 } else { 12 }
                {
                    self.flush();
                }
            }
            _ => {}
        }
    }

    fn flush(&mut self) {
        if self.pending.trim().is_empty() {
            return;
        }
        if let Some(tx) = &self.tx {
            if tx.try_send(Some(std::mem::take(&mut self.pending))).is_ok() {
                self.sent = true;
            } else {
                self.tx = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anda_engine::model::CompletionText::*;
    use serde_json::json;

    #[tokio::test]
    async fn preview_is_caller_scoped_single_use_and_finishes_only_once() {
        let replies = Replies::default();
        let caller = Principal::anonymous();
        let rx = replies.register(caller, "id".into());
        let meta = json!({"voice_reply":true, "voice_stream":"id"});
        let meta = meta.as_object().unwrap();
        assert!(
            replies
                .claim(&Principal::management_canister(), meta)
                .is_none()
        );
        let reply = replies.claim(&caller, meta).unwrap();
        assert!(replies.claim(&caller, meta).is_none());
        let mut rx = rx.await.unwrap();
        let observe = reply.observer();
        for event in [
            Start,
            Delta("tool"),
            Suppress,
            Delta("skip."),
            Start,
            Delta("你好，"),
        ] {
            observe(event);
        }
        assert_eq!(rx.try_recv().unwrap().as_deref(), Some("你好，"));
        observe(Delta("世界"));
        reply.finish();
        assert_eq!(rx.recv().await.unwrap().as_deref(), Some("世界"));
        assert_eq!(rx.recv().await, Some(None));
        assert_eq!(rx.recv().await, None);
    }

    #[test]
    fn suppress_split_thinking_and_do_not_replay_retries() {
        let (tx, mut rx) = mpsc::channel(10);
        let mut preview = Preview {
            tx: Some(tx),
            ..Default::default()
        };
        for event in [
            Start,
            Delta("<th"),
            Delta("ink>hidden."),
            Start,
            Delta("once."),
            Start,
            Delta("once."),
        ] {
            preview.update(event);
        }
        assert_eq!(rx.try_recv().unwrap().as_deref(), Some("once."));
        assert!(rx.try_recv().is_err());
    }
}
