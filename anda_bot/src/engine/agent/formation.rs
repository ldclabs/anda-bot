//! Formation windows: the spans of a conversation handed to Brain to remember.
//!
//! Brain takes a bounded source, so a long turn is submitted as several
//! windows. Each has its own journal row, keyed by the index it starts at.

use anda_brain::types::InputContext;
use anda_core::{BoxError, Message};
use anda_engine::{memory::Conversation, rfc3339_datetime};
use serde_json::Value;
use std::ops::Range;

use super::{AndaBot, memory_policy::MemoryPolicy};
use crate::brain::{
    FormationProvenance, FormationState, FormationSubmission, SourceMessageRef,
    product::{
        BackfillCandidate, BackfillItemResult, BackfillItemStatus, BackfillList, BackfillRequest,
        BackfillResult,
    },
};
use crate::engine::{is_action_message_value, system::mark_special_user_messages};

/// Brain's limits for one staged source, which it does not export. A larger
/// one is refused, and with it everything the window holds.
const MAX_SOURCE_MESSAGES: usize = 16;
const MAX_SOURCE_BYTES: usize = 1024 * 1024;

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
    let end = range.end.min(saved.len());
    let start = range.start.min(end);
    let mut window = FormationWindow {
        end,
        sources: Vec::new(),
        messages: Vec::new(),
    };
    // The serialized array's brackets, then each message with its comma.
    let mut bytes = 2;
    for (index, value) in saved.iter().enumerate().take(end).skip(start) {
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

/// Counts how many non-empty Brain formation windows `range` would split into
/// without writing anything or calling Brain.
fn estimate_windows(conversation: &Conversation, range: Range<usize>) -> usize {
    let mut windows = 0;
    let mut start = range.start;
    while start < range.end {
        let window = next_window(conversation._id, &conversation.messages, start..range.end);
        if window.messages.is_empty() {
            break;
        }
        windows += 1;
        start = window.end;
    }
    windows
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
        let (reached, _, result) = self
            .submit_formation_windows_counted(
                conversation,
                range,
                submitted_at,
                provenance,
                context,
            )
            .await;
        (reached, result)
    }

    async fn submit_formation_windows_counted(
        &self,
        conversation: &Conversation,
        range: Range<usize>,
        submitted_at: u64,
        provenance: &FormationProvenance,
        context: &Option<InputContext>,
    ) -> (usize, usize, Result<(), BoxError>) {
        let timestamp = rfc3339_datetime(submitted_at);
        let end = range.end.min(conversation.messages.len());
        let mut start = range.start.min(end);
        let mut accepted_windows = 0;
        while start < end {
            let window = next_window(conversation._id, &conversation.messages, start..end);
            if window.messages.is_empty() {
                return (end, accepted_windows, Ok(()));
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
                    } else if submission.state != FormationState::Suppressed {
                        accepted_windows += 1;
                    }
                    start = submission.window_end;
                }
                Err(error) => return (start, accepted_windows, Err(error)),
            }
        }
        (end, accepted_windows, Ok(()))
    }

    fn has_live_session_for(&self, conversation_id: u64) -> bool {
        self.with_live_sessions(|sessions| {
            sessions.values().any(|session| {
                !session.sender.is_closed()
                    && session
                        .conversation_id
                        .load(std::sync::atomic::Ordering::SeqCst)
                        == conversation_id
            })
        })
    }

    /// Lists historical conversations whose memory formation was previously
    /// rejected and can be split into bounded windows. Read-only: calls no
    /// model and submits nothing.
    pub(crate) async fn list_rejected_formations(&self) -> Result<BackfillList, BoxError> {
        let journal = self.inner.brain.journal().ok_or("unsupported_capability")?;
        let rows = journal.rejected_session_windows().await?;
        let mut items = Vec::with_capacity(rows.len());
        for row in rows {
            items.push(self.inspect_rejected_formation(&row).await);
        }
        Ok(BackfillList {
            schema_version: 1,
            items,
        })
    }

    async fn inspect_rejected_formation(&self, row: &FormationSubmission) -> BackfillCandidate {
        let mut candidate = BackfillCandidate {
            conversation: row.bot_conversation,
            window_start: row.window_start,
            window_end: row.window_end,
            total_messages: 0,
            estimated_windows: 0,
            submitted_at: row.submitted_at,
            error: row.error.clone(),
            eligible: false,
            skip_reason: None,
        };
        let Some(provenance) = row.provenance.as_ref() else {
            candidate.skip_reason = Some("missing_provenance".into());
            return candidate;
        };
        if self.has_live_session_for(row.bot_conversation) {
            candidate.skip_reason = Some("active_session".into());
            return candidate;
        }
        let conversation = match self
            .inner
            .conversations
            .conversations
            .get_conversation(row.bot_conversation)
            .await
        {
            Ok(conversation) => conversation,
            Err(_) => {
                candidate.skip_reason = Some("conversation_not_found".into());
                return candidate;
            }
        };
        candidate.total_messages = conversation.messages.len();
        if conversation.user.to_string() != provenance.caller
            || !MemoryPolicy::from_conversation(&conversation)
                .map(|policy| policy.may_write())
                .unwrap_or(false)
        {
            candidate.skip_reason = Some("memory_policy_disallows_write".into());
            return candidate;
        }
        if row.window_start >= conversation.messages.len() {
            candidate.skip_reason = Some("empty_range".into());
            return candidate;
        }
        candidate.estimated_windows =
            estimate_windows(&conversation, row.window_start..conversation.messages.len());
        if candidate.estimated_windows == 0 {
            candidate.skip_reason = Some("no_formable_messages".into());
            return candidate;
        }
        candidate.eligible = true;
        candidate
    }

    /// Explicitly submits previously rejected historical formation windows to
    /// Brain, scoped by `request` (`conversation`, `limit`, or `all`).
    ///
    /// Windows are staged immediately for Brain's background Formation queue;
    /// this does not wait for LLM processing to settle and never runs
    /// automatically at daemon startup.
    pub(crate) async fn backfill_rejected_formations(
        &self,
        request: BackfillRequest,
    ) -> Result<BackfillResult, BoxError> {
        request.validate().map_err(BoxError::from)?;
        let _guard = self
            .inner
            .backfill_lock
            .try_lock()
            .map_err(|_| "backfill_in_progress")?;
        let journal = self.inner.brain.journal().ok_or("unsupported_capability")?;
        let rows = journal.rejected_session_windows().await?;
        let selected: Vec<FormationSubmission> =
            match (request.conversation, request.limit, request.all) {
                (Some(id), None, false) => {
                    let row = rows
                        .into_iter()
                        .find(|row| row.bot_conversation == id)
                        .ok_or("backfill_not_found")?;
                    vec![row]
                }
                (None, Some(limit), false) => rows.into_iter().take(limit).collect(),
                (None, None, true) => rows,
                _ => return Err("invalid_request".into()),
            };

        let mut submitted = 0usize;
        let mut skipped = 0usize;
        let mut failed = 0usize;
        let mut total_windows = 0usize;
        let mut total_messages = 0usize;
        let mut items = Vec::with_capacity(selected.len());

        for row in selected {
            let id = row.bot_conversation;
            let item = self.resubmit_formation(row).await;
            match item.status {
                BackfillItemStatus::Submitted => {
                    submitted += 1;
                    total_windows += item.windows;
                    total_messages += item.messages;
                    log::info!(
                        conversation = id;
                        "backfill submitted {} window(s) ({} message(s)) to memory",
                        item.windows,
                        item.messages
                    );
                }
                BackfillItemStatus::Skipped => {
                    skipped += 1;
                }
                BackfillItemStatus::Failed => {
                    failed += 1;
                    log::warn!(
                        conversation = id;
                        "backfill failed for conversation: {}",
                        item.reason.as_deref().unwrap_or("unknown error")
                    );
                }
            }
            items.push(item);
        }

        // Refreshing the marker index removes markers whose rows were accepted
        // and yields the exact remaining count.
        let remaining = journal
            .rejected_session_windows()
            .await
            .map(|rows| rows.len())
            .unwrap_or(0);

        Ok(BackfillResult {
            schema_version: 1,
            submitted,
            skipped,
            failed,
            windows: total_windows,
            messages: total_messages,
            remaining,
            items,
        })
    }

    async fn resubmit_formation(&self, row: FormationSubmission) -> BackfillItemResult {
        let id = row.bot_conversation;
        let Some(provenance) = row.provenance else {
            return BackfillItemResult {
                conversation: id,
                status: BackfillItemStatus::Skipped,
                windows: 0,
                messages: 0,
                reason: Some("missing_provenance".into()),
            };
        };
        if self.has_live_session_for(id) {
            return BackfillItemResult {
                conversation: id,
                status: BackfillItemStatus::Skipped,
                windows: 0,
                messages: 0,
                reason: Some("active_session".into()),
            };
        }
        let conversation = match self
            .inner
            .conversations
            .conversations
            .get_conversation(id)
            .await
        {
            Ok(conversation) => conversation,
            Err(error) => {
                return BackfillItemResult {
                    conversation: id,
                    status: BackfillItemStatus::Failed,
                    windows: 0,
                    messages: 0,
                    reason: Some(error.to_string()),
                };
            }
        };
        let may_write = conversation.user.to_string() == provenance.caller
            && MemoryPolicy::from_conversation(&conversation)
                .map(|policy| policy.may_write())
                .unwrap_or(false);
        if !may_write {
            return BackfillItemResult {
                conversation: id,
                status: BackfillItemStatus::Skipped,
                windows: 0,
                messages: 0,
                reason: Some("memory_policy_disallows_write".into()),
            };
        }
        if row.window_start >= conversation.messages.len() {
            return BackfillItemResult {
                conversation: id,
                status: BackfillItemStatus::Skipped,
                windows: 0,
                messages: 0,
                reason: Some("empty_range".into()),
            };
        }
        let context = Some(InputContext {
            counterparty: provenance.counterparty.clone(),
            agent: Some(Self::NAME.to_string()),
            source: Some(provenance.source.clone()),
            topic: None,
        });
        let range = row.window_start..conversation.messages.len();
        let (reached, windows, result) = self
            .submit_formation_windows_counted(
                &conversation,
                range.clone(),
                row.submitted_at,
                &provenance,
                &context,
            )
            .await;
        let messages = reached.saturating_sub(range.start);
        match result {
            Ok(()) if windows > 0 => BackfillItemResult {
                conversation: id,
                status: BackfillItemStatus::Submitted,
                windows,
                messages,
                reason: None,
            },
            Ok(()) => BackfillItemResult {
                conversation: id,
                status: BackfillItemStatus::Skipped,
                windows: 0,
                messages: 0,
                reason: Some("no_windows_accepted".into()),
            },
            Err(error) => BackfillItemResult {
                conversation: id,
                status: BackfillItemStatus::Failed,
                windows,
                messages,
                reason: Some(error.to_string()),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brain::{Brain, BrainConfig, Client, Host, Journal};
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
                auto_sleep: Default::default(),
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

    fn rejected_row(conversation: u64, window_end: usize) -> FormationSubmission {
        FormationSubmission {
            bot_conversation: conversation,
            window_start: 0,
            window_end,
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
        // A single oversized message cannot be split, so manual backfill does
        // not offer it.
        assert!(journal.rejected_session_windows().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn manual_backfill_lists_and_resubmits_by_limit_conversation_and_all() {
        let (bot, journal, _brain) = embedded_bot().await;
        let first = saved_conversation(&bot, turn(40)).await;
        let second = saved_conversation(&bot, turn(20)).await;
        let third = saved_conversation(&bot, turn(25)).await;
        journal
            .write(
                &format!("formation/{}/0", first._id),
                &rejected_row(first._id, 30),
            )
            .await
            .unwrap();
        journal
            .write(
                &format!("formation/{}/0", second._id),
                &rejected_row(second._id, 20),
            )
            .await
            .unwrap();
        journal
            .write(
                &format!("formation/{}/0", third._id),
                &rejected_row(third._id, 25),
            )
            .await
            .unwrap();
        // Another agent's note is not a session's to resubmit.
        let mut note = rejected_row(third._id + 1, 20);
        note.provenance.as_mut().unwrap().session = None;
        journal
            .write(&format!("formation/{}/0", note.bot_conversation), &note)
            .await
            .unwrap();

        let listed = bot.list_rejected_formations().await.unwrap();
        assert_eq!(listed.items.len(), 3);
        assert_eq!(listed.items[0].conversation, first._id);
        assert_eq!(listed.items[0].total_messages, 40);
        assert_eq!(listed.items[0].estimated_windows, 3);
        assert!(listed.items[0].eligible);
        assert_eq!(listed.items[1].estimated_windows, 2);
        assert_eq!(listed.items[2].estimated_windows, 2);

        // Invalid request combinations are rejected before touching the journal.
        for bad in [
            BackfillRequest::default(),
            BackfillRequest {
                limit: Some(0),
                ..Default::default()
            },
            BackfillRequest {
                conversation: Some(first._id),
                all: true,
                limit: None,
            },
        ] {
            assert!(bot.backfill_rejected_formations(bad).await.is_err());
        }

        // Backfill one specific conversation (second) without touching first or third.
        let one = bot
            .backfill_rejected_formations(BackfillRequest {
                conversation: Some(second._id),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(one.submitted, 1);
        assert_eq!(one.windows, 2);
        assert_eq!(one.messages, 20);
        assert_eq!(one.remaining, 2);

        // Requesting an already-submitted conversation returns backfill_not_found.
        let missing = bot
            .backfill_rejected_formations(BackfillRequest {
                conversation: Some(second._id),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(missing.to_string(), "backfill_not_found");

        // Backfill with limit=1 takes the oldest remaining (first) and splits all 40 messages.
        let limited = bot
            .backfill_rejected_formations(BackfillRequest {
                limit: Some(1),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(limited.submitted, 1);
        assert_eq!(limited.windows, 3);
        assert_eq!(limited.messages, 40);
        assert_eq!(limited.remaining, 1);
        for (start, end) in [(0, 16), (16, 32), (32, 40)] {
            let row: FormationSubmission = journal
                .read(&format!("formation/{}/{start}", first._id))
                .await
                .unwrap()
                .unwrap();
            assert_eq!((row.window_end, row.state), (end, FormationState::Accepted));
        }

        // Backfill all remaining submits third and clears the backlog.
        let rest = bot
            .backfill_rejected_formations(BackfillRequest {
                all: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(rest.submitted, 1);
        assert_eq!(rest.windows, 2);
        assert_eq!(rest.messages, 25);
        assert_eq!(rest.remaining, 0);
        assert!(
            bot.list_rejected_formations()
                .await
                .unwrap()
                .items
                .is_empty()
        );
    }
}
