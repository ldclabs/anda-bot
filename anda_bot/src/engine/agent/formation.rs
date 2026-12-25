//! Formation windows: the spans of a conversation handed to Brain to remember.
//!
//! Brain takes a bounded source, so a long turn is submitted as several
//! windows. Each has its own journal row, keyed by the index it starts at.

use anda_brain::types::InputContext;
use anda_core::{BoxError, Message};
use anda_engine::{memory::Conversation, rfc3339_datetime};
use serde_json::Value;
use std::{
    ops::Range,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

use super::{AndaBot, memory_policy::MemoryPolicy};
use crate::brain::{
    FormationProvenance, FormationState, FormationSubmission, Journal, SourceMessageRef,
};
use crate::engine::{is_action_message_value, system::mark_special_user_messages};

/// Brain's limits for one staged source, which it does not export. A larger
/// one is refused, and with it everything the window holds.
const MAX_SOURCE_MESSAGES: usize = 16;
const MAX_SOURCE_BYTES: usize = 1024 * 1024;
/// Upper bound on waiting for one conversation's resubmitted windows to settle
/// before moving on to the next backlog entry.
const FORMATION_SETTLE_TIMEOUT: Duration = Duration::from_secs(60);
const FORMATION_SETTLE_POLL: Duration = Duration::from_secs(1);

/// The next span of a conversation Brain can take as one source.
struct FormationWindow {
    /// Index after the last conversation message this window covers.
    end: usize,
    /// One reference per entry of `messages`.
    sources: Vec<SourceMessageRef>,
    messages: Vec<Message>,
}

/// Collects messages from `range` until Brain's source limits. Messages with
/// nothing to remember, such as bare tool results, are covered but not sent. A
/// message too large on its own gets a window of its own.
fn next_window(conversation: u64, saved: &[Value], range: Range<usize>) -> FormationWindow {
    let mut window = FormationWindow {
        end: range.end,
        sources: Vec::new(),
        messages: Vec::new(),
    };
    // The serialized array's brackets, then each message with its comma.
    let mut bytes = 2;
    for index in range {
        let value = &saved[index];
        if is_action_message_value(value) {
            continue;
        }
        let Ok(content_digest) = anda_cognitive_nexus::content_digest(value) else {
            continue;
        };
        let Ok(mut message) = serde_json::from_value::<Message>(value.clone()) else {
            continue;
        };
        let pruned = message.prune_content();
        if message.content.is_empty() || pruned > 0 && message.content.len() <= 1 {
            continue;
        }
        mark_special_user_messages(std::slice::from_mut(&mut message));
        let size = serde_json::to_vec(&message).map_or(0, |bytes| bytes.len() + 1);
        if window.messages.len() == MAX_SOURCE_MESSAGES
            || !window.messages.is_empty() && bytes + size > MAX_SOURCE_BYTES
        {
            window.end = index;
            break;
        }
        bytes += size;
        window.sources.push(SourceMessageRef {
            conversation: conversation.to_string(),
            index: index.to_string(),
            role: message.role.clone(),
            content_digest,
            submitted_digest: None,
        });
        window.messages.push(message);
    }
    window
}

impl AndaBot {
    /// Submits `range` of a saved conversation window by window. Returns the
    /// index it got to, and the error that stopped it there: a window Brain
    /// may still accept later. One Brain refuses for good is passed over.
    ///
    /// The source references are indices and digests of the conversation's
    /// messages, which the memory activity view checks against the stored
    /// record, so callers persist the conversation first.
    pub(super) async fn submit_formation_windows(
        &self,
        conversation: &Conversation,
        range: Range<usize>,
        submitted_at: u64,
        provenance: &FormationProvenance,
        context: &Option<InputContext>,
    ) -> (usize, Result<(), BoxError>) {
        let timestamp = rfc3339_datetime(submitted_at);
        let mut start = range.start;
        while start < range.end {
            let window = next_window(conversation._id, &conversation.messages, start..range.end);
            if window.messages.is_empty() {
                return (range.end, Ok(()));
            }
            let submission = FormationSubmission {
                bot_conversation: conversation._id,
                window_start: start,
                window_end: window.end,
                submitted_at,
                observed_at: None,
                brain_conversation: None,
                state: FormationState::Pending,
                error: None,
                provenance: Some(FormationProvenance {
                    source_messages: window.sources,
                    ..provenance.clone()
                }),
                updated_at: None,
                failure_stage: None,
                receipt_ref: None,
                attempt: 0,
            };
            match self
                .submit_formation(submission, &window.messages, context, &timestamp)
                .await
            {
                Ok(submission) => {
                    if submission.rejected() {
                        log::error!(
                            conversation = conversation._id;
                            "Brain refused formation window {start}..{}: {}",
                            submission.window_end,
                            submission.error.as_deref().unwrap_or("no reason given")
                        );
                    }
                    start = submission.window_end;
                }
                Err(error) => return (start, Err(error)),
            }
        }
        (range.end, Ok(()))
    }

    /// Submits again what a finished session left out of memory: a window
    /// Brain rejected holds back everything after it in its conversation, and
    /// nothing retries it once the session is gone. Conversations go one at a
    /// time (with a bounded settlement wait) so new ones are not queued behind
    /// a long backlog and an unanswered Brain model cannot leak the task.
    pub(super) async fn resubmit_rejected_formations(&self) {
        let cancel = CancellationToken::new();
        self.resubmit_rejected_formations_with(FORMATION_SETTLE_TIMEOUT, &cancel)
            .await;
    }

    pub(super) async fn resubmit_rejected_formations_with(
        &self,
        settle_timeout: Duration,
        cancel: &CancellationToken,
    ) {
        let Some(journal) = self.inner.brain.journal() else {
            return;
        };
        let rows = match journal.rejected_session_windows().await {
            Ok(rows) => rows,
            Err(error) => {
                log::warn!("rejected formation windows could not be listed: {error}");
                return;
            }
        };
        for row in rows {
            if cancel.is_cancelled() {
                break;
            }
            let id = row.bot_conversation;
            match self
                .resubmit_formation(&journal, row, settle_timeout, cancel)
                .await
            {
                Ok(0) => {}
                Ok(messages) => {
                    log::info!(conversation = id; "resubmitted {messages} message(s) to memory")
                }
                Err(error) => {
                    log::warn!(conversation = id; "formation was not resubmitted: {error}")
                }
            }
        }
    }

    async fn resubmit_formation(
        &self,
        journal: &Journal,
        row: FormationSubmission,
        settle_timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<usize, BoxError> {
        let provenance = row.provenance.ok_or("the window has no provenance")?;
        let has_live_session = self.with_live_sessions(|sessions| {
            sessions.values().any(|session| {
                !session.sender.is_closed()
                    && session
                        .conversation_id
                        .load(std::sync::atomic::Ordering::SeqCst)
                        == row.bot_conversation
            })
        });
        if has_live_session {
            return Ok(0);
        }
        let conversation = self
            .inner
            .conversations
            .conversations
            .get_conversation(row.bot_conversation)
            .await?;
        if conversation.user.to_string() != provenance.caller
            || !MemoryPolicy::from_conversation(&conversation)?.may_write()
        {
            return Err("the conversation may not be remembered".into());
        }
        if row.window_start >= conversation.messages.len() {
            return Ok(0);
        }
        let context = Some(InputContext {
            counterparty: provenance.counterparty.clone(),
            agent: Some(Self::NAME.to_string()),
            source: Some(provenance.source.clone()),
            topic: None,
        });
        let range = row.window_start..conversation.messages.len();
        let (reached, result) = self
            .submit_formation_windows(
                &conversation,
                range.clone(),
                row.submitted_at,
                &provenance,
                &context,
            )
            .await;
        result?;
        let deadline = Instant::now() + settle_timeout;
        while !journal.formations_settled(conversation._id).await? {
            let now = Instant::now();
            if now >= deadline {
                log::warn!(
                    conversation = conversation._id;
                    "timed out after {settle_timeout:?} waiting for resubmitted formation windows to settle; continuing"
                );
                break;
            }
            let wait = (deadline - now).min(FORMATION_SETTLE_POLL);
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(wait) => {}
            }
        }
        Ok(reached.saturating_sub(range.start))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brain::{Brain, BrainConfig, Client, Host};
    use crate::engine::{
        BrowserBridge, ChromeBrowserTool, ConversationsTool, ResourceStore, SkillLibrary,
    };
    use anda_core::{ContentPart, Principal};
    use anda_engine::memory::ConversationRef;
    use std::sync::Arc;

    fn message(role: &str, text: impl Into<String>) -> Value {
        serde_json::json!(Message {
            role: role.into(),
            content: vec![ContentPart::Text { text: text.into() }],
            ..Default::default()
        })
    }

    fn turn(messages: usize) -> Vec<Value> {
        (0..messages)
            .map(|index| message("assistant", format!("step {index}")))
            .collect()
    }

    #[test]
    fn windows_stay_within_the_source_limits_and_cover_every_message() {
        let saved = turn(MAX_SOURCE_MESSAGES * 2 + 3);
        let mut covered = Vec::new();
        let mut start = 0;
        while start < saved.len() {
            let window = next_window(7, &saved, start..saved.len());
            assert!(window.messages.len() <= MAX_SOURCE_MESSAGES);
            assert_eq!(window.messages.len(), window.sources.len());
            covered.extend(window.sources.into_iter().map(|source| source.index));
            start = window.end;
        }
        let every: Vec<_> = (0..saved.len()).map(|index| index.to_string()).collect();
        assert_eq!(covered, every);

        // Two of these do not fit one source, and an oversized one is alone.
        let large = "x".repeat(MAX_SOURCE_BYTES / 2);
        let saved = [
            message("user", large.clone()),
            message("assistant", large),
            message("user", "y".repeat(MAX_SOURCE_BYTES * 2)),
            message("assistant", "done"),
        ];
        let ends: Vec<_> = (0..saved.len())
            .map(|start| next_window(7, &saved, start..saved.len()).end)
            .collect();
        assert_eq!(ends, vec![1, 2, 3, 4]);
    }

    /// A bot whose client reaches an embedded Brain. Its model answers
    /// nothing, so accepted windows stay queued.
    async fn embedded_bot() -> (AndaBot, Journal, Brain) {
        let http_client = crate::util::http_client::new_reqwest_client();
        let store = Arc::new(object_store::memory::InMemory::new());
        let brain = Brain::new(
            store.clone(),
            BrainConfig {
                managers: vec![crate::identity::Ed25519Key::new([71; 32]).pubkey()],
                http_client: http_client.clone(),
                models: Arc::new(anda_engine::model::Models::default()),
                runtime_config: None,
            },
        )
        .await
        .unwrap();
        let journal = Journal::new(store);
        let host = Host::new(brain.state.clone(), None)
            .unwrap()
            .with_journal(journal.clone());
        let client = Client::new("http://127.0.0.1:0".into(), None)
            .with_http_client(http_client)
            .with_host(host, journal.clone());
        let db = crate::test_support::memory_db("formation_windows").await;
        let conversations = ConversationsTool::connect(db.clone(), "bot".into(), "/tmp".into())
            .await
            .unwrap();
        let bot = AndaBot::new(
            client,
            Arc::new(anda_engine::model::Models::default()),
            std::env::temp_dir(),
            Arc::new(conversations),
            Arc::new(ResourceStore::connect(db).await.unwrap()),
            vec![],
            vec![],
            SkillLibrary::for_test(std::env::temp_dir().join("formation_windows_home")),
            Arc::new(ChromeBrowserTool::tabs(Arc::new(BrowserBridge::new()))),
            None,
            None,
            vec![],
        );
        (bot, journal, brain)
    }

    async fn saved_conversation(bot: &AndaBot, messages: Vec<Value>) -> Conversation {
        let mut conversation = Conversation {
            user: Principal::management_canister(),
            messages,
            ..Default::default()
        };
        conversation._id = bot
            .inner
            .conversations
            .conversations
            .add_conversation(ConversationRef::from(&conversation))
            .await
            .unwrap();
        conversation
    }

    fn provenance() -> FormationProvenance {
        FormationProvenance {
            policy_revision: None,
            version: 1,
            caller: Principal::management_canister().to_string(),
            session: Some("session-1".into()),
            source_identity: None,
            source: "cli:test".into(),
            reply_target: None,
            thread: None,
            external_user: false,
            counterparty: Some("$self".into()),
            source_messages: Vec::new(),
            input_digest: None,
        }
    }

    #[tokio::test]
    async fn long_turns_reach_brain_and_a_refused_window_does_not_block_the_rest() {
        let (bot, journal, _brain) = embedded_bot().await;
        let mut messages = turn(MAX_SOURCE_MESSAGES + 4);
        messages.push(message("user", "y".repeat(MAX_SOURCE_BYTES + 1)));
        messages.push(message("assistant", "last"));
        let conversation = Conversation {
            _id: 7,
            messages,
            ..Default::default()
        };
        let (reached, result) = bot
            .submit_formation_windows(&conversation, 0..22, 1, &provenance(), &None)
            .await;
        result.unwrap();
        assert_eq!(reached, 22);

        let mut windows = Vec::new();
        for start in [0, 16, 20, 21] {
            let key = format!("formation/{}/{start}", conversation._id);
            let row: FormationSubmission = journal.read(&key).await.unwrap().unwrap();
            windows.push((row.window_end, row.state.clone(), row.rejected()));
        }
        assert_eq!(
            windows,
            vec![
                (16, FormationState::Accepted, false),
                (20, FormationState::Accepted, false),
                (21, FormationState::Failed, true),
                (22, FormationState::Accepted, false),
            ]
        );
        // A single oversized message cannot be split, so startup resubmission
        // does not retry it on every restart.
        assert!(journal.rejected_session_windows().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_rejected_window_is_resubmitted_with_everything_after_it() {
        let (bot, journal, _brain) = embedded_bot().await;
        let conversation = saved_conversation(&bot, turn(40)).await;
        // What a session left behind before windows were split.
        let row = FormationSubmission {
            bot_conversation: conversation._id,
            window_start: 0,
            window_end: 30,
            submitted_at: 1,
            observed_at: None,
            brain_conversation: None,
            state: FormationState::Failed,
            error: Some("a staged source holds 1..=16 messages".into()),
            provenance: Some(provenance()),
            updated_at: None,
            failure_stage: Some(crate::brain::FormationFailure::SubmissionRejected),
            receipt_ref: None,
            attempt: 9,
        };
        let key = |start: usize| format!("formation/{}/{start}", conversation._id);
        journal.write(&key(0), &row).await.unwrap();
        // Another agent's note is not a session's to resubmit.
        let note = FormationSubmission {
            bot_conversation: conversation._id + 1,
            provenance: Some(FormationProvenance {
                session: None,
                ..provenance()
            }),
            ..row.clone()
        };
        journal
            .write(&format!("formation/{}/0", note.bot_conversation), &note)
            .await
            .unwrap();
        let rows = journal.rejected_session_windows().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].bot_conversation, conversation._id);

        // Resubmission splits and submits the windows, then respects its bounded
        // settlement timeout instead of looping forever when Brain never answers.
        let cancel = CancellationToken::new();
        tokio::time::timeout(
            Duration::from_secs(2),
            bot.resubmit_rejected_formations_with(Duration::from_millis(50), &cancel),
        )
        .await
        .expect("bounded settlement timeout must finish cleanly");
        for (start, end) in [(0, 16), (16, 32), (32, 40)] {
            let row: FormationSubmission = journal.read(&key(start)).await.unwrap().unwrap();
            assert_eq!((row.window_end, row.state), (end, FormationState::Accepted));
        }
        assert!(journal.rejected_session_windows().await.unwrap().is_empty());
        assert!(!journal.formations_settled(conversation._id).await.unwrap());

        // An unaccepted Pending row (from an interrupted submission) is never
        // refreshed by ActivityStore, so it must not stall formations_settled.
        let orphan = FormationSubmission {
            bot_conversation: conversation._id + 2,
            state: FormationState::Pending,
            brain_conversation: None,
            failure_stage: None,
            error: None,
            ..row
        };
        journal
            .write(&format!("formation/{}/0", orphan.bot_conversation), &orphan)
            .await
            .unwrap();
        assert!(
            journal
                .formations_settled(orphan.bot_conversation)
                .await
                .unwrap()
        );
    }
}
