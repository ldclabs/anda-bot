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

    pub fn next_step(&self) {
        let mut preview = self.0.lock();
        preview.pending.clear();
        preview.needs_break |= preview.ever_sent;
        preview.step_sent = false;
        preview.suppressed = false;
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
    step_sent: bool,
    ever_sent: bool,
    needs_break: bool,
    suppressed: bool,
}

enum ThinkTag {
    None,
    Maybe,
    Detected,
}

/// Detect `<think` (case-insensitive) even when split across deltas, without
/// suppressing ordinary `<` text such as `< 5` or `<https://...>`.
fn think_tag_state(pending: &str) -> ThinkTag {
    const TAG: &[u8] = b"<think";
    let mut maybe = false;
    let bytes = pending.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b != b'<' {
            continue;
        }
        let tail = &bytes[i..];
        if tail.len() >= TAG.len() {
            if tail[..TAG.len()].eq_ignore_ascii_case(TAG) {
                return ThinkTag::Detected;
            }
        } else if TAG[..tail.len()].eq_ignore_ascii_case(tail) {
            maybe = true;
        }
    }
    if maybe {
        ThinkTag::Maybe
    } else {
        ThinkTag::None
    }
}

impl Preview {
    fn update(&mut self, event: CompletionText<'_>) {
        if self.tx.is_none() {
            return;
        }
        match event {
            CompletionText::Start => {
                self.pending.clear();
                self.suppressed = false;
                // Audio already heard in this attempt cannot be retracted or replayed on retry.
                if self.step_sent {
                    self.tx = None;
                }
            }
            CompletionText::Suppress => {
                self.pending.clear();
                self.suppressed = true;
            }
            CompletionText::Delta(s) if !self.suppressed => {
                if self.pending.len() + s.len() > 65536 {
                    self.update(CompletionText::Suppress);
                    return;
                }
                self.pending.push_str(s);
                match think_tag_state(&self.pending) {
                    ThinkTag::Detected => {
                        self.update(CompletionText::Suppress);
                        return;
                    }
                    ThinkTag::Maybe => return,
                    ThinkTag::None => {}
                }
                if s.contains(['。', '！', '？', '，', '!', '?', '.', ',', '\n'])
                    || self.pending.chars().count() >= if self.ever_sent { 48 } else { 12 }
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
            let mut text = std::mem::take(&mut self.pending);
            if self.needs_break {
                text.insert(0, '\n');
                self.needs_break = false;
            }
            if tx.try_send(Some(text)).is_ok() {
                self.step_sent = true;
                self.ever_sent = true;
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

    #[tokio::test]
    async fn continues_live_speech_across_tool_steps_and_allows_ordinary_angle_brackets() {
        let replies = Replies::default();
        let caller = Principal::anonymous();
        let rx = replies.register(caller, "id".into());
        let meta = json!({"voice_reply":true, "voice_stream":"id"});
        let reply = replies.claim(&caller, meta.as_object().unwrap()).unwrap();
        let mut rx = rx.await.unwrap();
        let observe = reply.observer();

        // Step 1 speaks a progress note before invoking a tool.
        for event in [Start, Delta("我帮你查一下。"), Suppress, Delta("ignored")] {
            observe(event);
        }
        assert_eq!(rx.try_recv().unwrap().as_deref(), Some("我帮你查一下。"));
        reply.next_step();

        // Step 2 speaks the final answer, including an ordinary `<` comparison split across deltas.
        for event in [Start, Delta("温度 "), Delta("<"), Delta(" 5 度。")] {
            observe(event);
        }
        reply.finish();
        assert_eq!(rx.recv().await.unwrap().as_deref(), Some("\n温度 < 5 度。"));
        assert_eq!(rx.recv().await, Some(None));
        assert_eq!(rx.recv().await, None);
    }
}
