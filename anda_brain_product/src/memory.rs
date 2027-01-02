//! The embedded Brain's KIP Memory Interface as the Bot uses it. Formation
//! windows are staged under the Bot's own source identity and observed under a
//! durable key, recall waits on the conversation's own processing receipts,
//! a new session starts from the attention raised since the last one, and
//! each caller's attention keeps a host-saved cursor. Namespaces, handles and scope come from authenticated
//! host state, never from model text; nothing here grants execution authority.

// KIP errors carry their structured details by value, as the engine's do.
#![allow(clippy::result_large_err)]

use super::{Host, Journal};
use anda_brain::memory_interface::{HostSource, StageSourceInput, StagedSourceRef};
use anda_core::BoxError;
use anda_kip::{
    KipError, SpaceSelector,
    memory::binding::{
        self as wire, Briefing, EpistemicStatus, ItemRole, MemorySession, MemorySessionSnapshot,
        Operation, Phase, Progress, RecallDetail, RecallInput, RecallMode, Request, Response,
        Status,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

/// How long a recall waits for its conversation's own receipts.
pub const RECALL_BARRIER: Duration = Duration::from_secs(20);
/// Wire token budget for a model-free session resume briefing. Brain never
/// drops required constraints or commitments to fit a small wire cap, so ask
/// generously and bound the prompt text locally.
const RESUME_WIRE_TOKENS: u64 = 16_384;
/// Maximum rendered UTF-8 characters injected into a session's briefing.
const BRIEFING_MAX_CHARS: usize = 3_200;
/// Maximum characters rendered per individual briefing item.
const BRIEFING_ITEM_MAX_CHARS: usize = 280;
/// The deadline of a session briefing or an attention read.
const BRIEFING_DEADLINE_MS: u64 = 5_000;
/// The output budget of one attention read.
const ATTENTION_TOKENS: u64 = 4096;

#[derive(Serialize, Deserialize)]
struct StoredSession {
    namespace: String,
    snapshot: MemorySessionSnapshot,
}

/// Where a Formation window stands, read from its receipt.
pub struct WindowProgress {
    pub progress: Progress,
    pub brain_conversation: Option<u64>,
}

/// What a recall barrier found: receipts processed (or failed) and still
/// pending when the wait ended.
#[derive(Default)]
pub struct Barrier {
    pub settled: Vec<Progress>,
    pub pending: Vec<String>,
}

impl Barrier {
    /// A note for the model, or `None` when every receipt is in memory.
    /// `from` names where the updates came from, such as "this conversation".
    pub fn note(&self, from: &str) -> Option<String> {
        let failed = self
            .settled
            .iter()
            .filter(|p| p.phase == Phase::Failed)
            .count();
        let mut notes = Vec::new();
        if !self.pending.is_empty() {
            notes.push(format!(
                "{} memory update(s) from {from} are still being processed; this recall may not \
                 reflect them.",
                self.pending.len()
            ));
        }
        if failed > 0 {
            notes.push(format!(
                "{failed} memory update(s) from {from} failed processing and are not in memory."
            ));
        }
        (!notes.is_empty()).then(|| notes.join(" "))
    }
}

pub fn request(operation: Operation, key: Option<String>, input: serde_json::Value) -> Request {
    Request {
        kip_memory: wire::KIP_MEMORY_VERSION.into(),
        request_id: None,
        operation,
        space: Some(SpaceSelector {
            id: Some(crate::DEFAULT_SPACE_ID.into()),
            uri: None,
        }),
        scope: None,
        budget: None,
        idempotency_key: key,
        requires: Vec::new(),
        input,
    }
}

/// The KIP error a failed Memory Interface response carries, as a Bot error.
pub fn failure(response: &Response) -> Option<BoxError> {
    (response.status == Status::Failed).then(|| {
        let message = response
            .error
            .as_ref()
            .map(|error| format!("{}: {}", error.code, error.message))
            .unwrap_or_else(|| "memory request failed".into());
        message.into()
    })
}

/// Stages one Formation window and observes it. The key names the window and
/// its attempt; the stream is the Bot conversation, in window order.
pub(super) async fn observe_window(
    host: &Host,
    submission: &super::FormationSubmission,
    input: &anda_brain::types::FormationInputRef<'_>,
) -> Result<(String, WindowProgress), BoxError> {
    use anda_brain::memory_interface::{SourceKind, SourceOrder};
    let provenance = submission
        .provenance
        .as_ref()
        .ok_or("an observed window needs its provenance")?;
    let namespace = provenance.caller.as_str();
    let key = format!(
        "anda-bot/formation/{}/{}/{}",
        submission.bot_conversation, submission.window_start, submission.attempt
    );
    let identity = provenance.source_identity.clone().unwrap_or_else(|| {
        super::product::source_identity(
            &provenance.caller,
            submission.bot_conversation,
            provenance.session.as_deref(),
        )
    });
    let staged = host
        .stage_memory_source(
            namespace,
            StageSourceInput {
                messages: input.messages.to_vec(),
                observed_at: input.timestamp.clone(),
                kind: SourceKind::Message,
                order: Some(SourceOrder {
                    stream_ref: format!("anda-bot/conversation/{}", submission.bot_conversation),
                    event_ref: format!("window/{}/{}", submission.window_start, submission.attempt),
                    ordinal: submission.window_start as u64,
                    predecessor_receipts: vec![],
                }),
                idempotency_key: key.clone(),
            },
            HostSource {
                identity,
                context: input.context.clone(),
            },
        )
        .await?;
    let response = host
        .memory(
            namespace,
            false,
            request(
                Operation::Observe,
                Some(key),
                json!({"source_ref": staged.source_ref}),
            ),
        )
        .await?;
    let receipt = match (&response.receipt, &response.error) {
        (_, Some(error)) if error.code == "IdempotencyConflict" => {
            return Err(KipError::new(
                anda_kip::KipErrorCode::IdempotencyConflict,
                error.message.clone(),
            )
            .into());
        }
        (Some(receipt), _) if response.status != Status::Failed => receipt.receipt_ref.clone(),
        _ => return Err(failure(&response).unwrap_or_else(|| "observe returned no receipt".into())),
    };
    let state = host.memory_receipt(namespace, &receipt).await?;
    Ok((receipt, state))
}

impl Host {
    /// What the embedded Brain advertises (MI §2).
    pub async fn memory_descriptor(&self) -> Result<wire::Descriptor, BoxError> {
        Ok(self.space().await?.memory_descriptor())
    }

    /// One Memory Interface request as `namespace`. A failed intent is a
    /// `failed` response, not an error.
    pub async fn memory(
        &self,
        namespace: &str,
        owner: bool,
        request: Request,
    ) -> Result<Response, BoxError> {
        Ok(self
            .space()
            .await?
            .memory_request(namespace, owner, request)
            .await)
    }

    /// Stages a source under the Bot's own product identity, so product
    /// deletion keeps covering what Formation forms from it. A source that
    /// identity excludes fails with `SourceAdmissionError::Suppressed`.
    pub async fn stage_memory_source(
        &self,
        namespace: &str,
        input: StageSourceInput,
        host: HostSource,
    ) -> Result<StagedSourceRef, BoxError> {
        self.space()
            .await?
            .stage_host_memory_source(namespace, input, host)
            .await
    }

    /// A receipt's progress and the native Formation conversation it started.
    pub async fn memory_receipt(
        &self,
        namespace: &str,
        receipt_ref: &str,
    ) -> Result<WindowProgress, KipError> {
        let space = self
            .space()
            .await
            .map_err(|error| KipError::internal_error(error.to_string()))?;
        let (progress, brain_conversation) =
            space.memory_receipt_state(namespace, receipt_ref).await?;
        Ok(WindowProgress {
            progress,
            brain_conversation,
        })
    }

    /// Records a new observation receipt for `conversation`'s recall barrier,
    /// pruning already-completed receipts once the backlog grows so long
    /// conversations or agent notebooks never overflow `MAX_AFTER`.
    pub(crate) async fn record_observation_receipt(
        &self,
        journal: &Journal,
        namespace: &str,
        conversation: u64,
        receipt_ref: &str,
    ) -> Result<(), BoxError> {
        const PRUNE_THRESHOLD: usize = wire::MAX_AFTER / 2;
        let stream = conversation.to_string();
        let current = journal.memory_session(namespace, &stream).await?;
        let mut completed = Vec::new();
        let mut failed_or_missing = Vec::new();
        if current.outstanding().len() >= PRUNE_THRESHOLD {
            let space = self.space().await?;
            let states = futures::future::join_all(current.outstanding().iter().map(|receipt| {
                let space = space.clone();
                let receipt = receipt.clone();
                async move {
                    let result = space.memory_receipt_state(namespace, &receipt).await;
                    (receipt, result)
                }
            }))
            .await;
            for (receipt, state) in states {
                match state {
                    Ok((progress, _))
                        if matches!(progress.phase, Phase::Processed | Phase::Available) =>
                    {
                        completed.push(receipt);
                    }
                    Ok((progress, _)) if progress.phase == Phase::Failed => {
                        failed_or_missing.push(receipt);
                    }
                    Err(error) if error.code == anda_kip::KipErrorCode::NotFoundOrNotVisible => {
                        failed_or_missing.push(receipt);
                    }
                    _ => {}
                }
            }
        }
        journal
            .update_memory_session(namespace, &stream, |session| {
                if !completed.is_empty() {
                    session.acknowledge_recall(&completed);
                }
                if session.outstanding().len() >= wire::MAX_AFTER && !failed_or_missing.is_empty() {
                    session.acknowledge_recall(&failed_or_missing);
                }
                Ok(session.record_receipt(crate::DEFAULT_SPACE_ID, receipt_ref)?)
            })
            .await
    }

    /// Waits until each of the conversation's outstanding receipts leaves
    /// `recorded`, or the wait ends. A receipt that no longer exists (an
    /// erased source) is accounted for; nothing is acknowledged here.
    pub async fn memory_barrier(
        &self,
        journal: &Journal,
        namespace: &str,
        conversation: u64,
        wait: Duration,
    ) -> Result<Barrier, BoxError> {
        let session = journal
            .memory_session(namespace, &conversation.to_string())
            .await?;
        let mut remaining: Vec<String> = session.outstanding().to_vec();
        if remaining.is_empty() {
            return Ok(Barrier::default());
        }
        let space = self.space().await?;
        let until = Instant::now() + wait;
        let mut barrier = Barrier::default();
        let mut poll_delay = Duration::from_millis(50);
        const MAX_POLL_DELAY: Duration = Duration::from_millis(400);
        loop {
            let states = futures::future::join_all(remaining.iter().map(|receipt| {
                let space = space.clone();
                let receipt = receipt.clone();
                async move {
                    let result = space.memory_receipt_state(namespace, &receipt).await;
                    (receipt, result)
                }
            }))
            .await;
            let mut still_pending = Vec::new();
            for (receipt, state) in states {
                match state {
                    Ok((progress, _)) if progress.phase != Phase::Recorded => {
                        barrier.settled.push(progress);
                    }
                    Ok(_) => still_pending.push(receipt),
                    Err(error) if error.code == anda_kip::KipErrorCode::NotFoundOrNotVisible => {
                        barrier.settled.push(Progress {
                            receipt_ref: receipt,
                            phase: Phase::Failed,
                            disposition: None,
                            resolved_seq: None,
                            available_seq: None,
                            reason: Some("receipt no longer exists".into()),
                            error: None,
                        });
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            if still_pending.is_empty() {
                break;
            }
            let now = Instant::now();
            if now >= until {
                barrier.pending = still_pending;
                break;
            }
            let sleep_for = poll_delay.min(until.saturating_duration_since(now));
            tokio::time::sleep(sleep_for).await;
            poll_delay = (poll_delay * 2).min(MAX_POLL_DELAY);
            remaining = still_pending;
        }
        Ok(barrier)
    }

    /// The briefing a new session starts from: a deterministic, model-free
    /// `resume` recall (`KIP2-MIF-022`) combining attention raised since the
    /// caller's saved cursor (due commitments, fired watches) with in-scope
    /// working state, constraints, open commitments, insights, skills and core
    /// beliefs. The attention cursor advances only when every returned
    /// attention item fit into the rendered briefing. `None` when the Space has
    /// neither attention nor active context to surface.
    pub async fn session_briefing(&self, namespace: &str) -> Result<Option<String>, BoxError> {
        let journal = self.journal.as_ref().ok_or("memory journal unavailable")?;
        let lock = journal.formation_lock(&format!("attention-read/{namespace}"));
        let _guard = lock.lock().await;
        let session = journal.memory_session(namespace, "attention").await?;
        let mut request = session.recall(RecallInput {
            mode: Some(RecallMode::Resume),
            detail: Some(RecallDetail::Brief),
            ..Default::default()
        })?;
        request.budget = Some(wire::Budget {
            max_output_tokens: Some(RESUME_WIRE_TOKENS),
            deadline_ms: Some(BRIEFING_DEADLINE_MS),
            tokenizer: None,
        });
        let response = self.memory(namespace, false, request).await?;
        if let Some(error) = failure(&response) {
            return Err(error);
        }
        let briefing: Briefing =
            serde_json::from_value(response.result.ok_or("resume returned no briefing")?)?;
        let (rendered, all_attention_shown) =
            render_session_briefing(&briefing, BRIEFING_MAX_CHARS);
        if all_attention_shown
            && matches!(response.status, Status::Succeeded | Status::Partial)
            && let Some(cursor) = &briefing.attention_cursor
        {
            journal
                .update_memory_session(namespace, "attention", |session| {
                    Ok(session.acknowledge_attention(cursor)?)
                })
                .await?;
        }
        Ok(rendered)
    }

    /// Reads attention since the caller's saved cursor and advances it once
    /// the page is taken.
    async fn consume_attention(
        &self,
        namespace: &str,
        max_tokens: u64,
    ) -> Result<Vec<wire::AttentionItem>, BoxError> {
        let journal = self.journal.as_ref().ok_or("memory journal unavailable")?;
        let lock = journal.formation_lock(&format!("attention-read/{namespace}"));
        let _guard = lock.lock().await;
        let session = journal.memory_session(namespace, "attention").await?;
        let mut request = session.recall(RecallInput {
            mode: Some(RecallMode::Attention),
            ..Default::default()
        })?;
        request.budget = Some(wire::Budget {
            max_output_tokens: Some(max_tokens),
            deadline_ms: Some(BRIEFING_DEADLINE_MS),
            tokenizer: None,
        });
        let response = self.memory(namespace, false, request).await?;
        if let Some(error) = failure(&response) {
            return Err(error);
        }
        let briefing: Briefing =
            serde_json::from_value(response.result.ok_or("attention returned no briefing")?)?;
        if matches!(response.status, Status::Succeeded | Status::Partial)
            && let Some(cursor) = &briefing.attention_cursor
        {
            journal
                .update_memory_session(namespace, "attention", |session| {
                    Ok(session.acknowledge_attention(cursor)?)
                })
                .await?;
        }
        Ok(briefing.attention.unwrap_or_default())
    }

    /// `feedback` (MI §4): the model's own report, captured as attributed
    /// agent evidence with its origin. It is never a grade or an outcome.
    /// Each call is one report.
    pub async fn memory_feedback(
        &self,
        namespace: &str,
        conversation: Option<u64>,
        statement: String,
        decision_ref: Option<String>,
        attempt_ref: Option<String>,
    ) -> Result<Response, BoxError> {
        if statement.trim().is_empty() || statement.len() > 8192 {
            return Err("a report is 1..=8192 bytes of text".into());
        }
        let key = format!("anda-bot/feedback/{}", ic_auth_types::Xid::new());
        let identity = match conversation {
            Some(id) => super::product::source_identity(namespace, id, None),
            None => anda_brain::product::SourceIdentity {
                key: format!("anda-bot/feedback/{namespace}"),
                parents: vec![],
            },
        };
        let staged = self
            .stage_memory_source(
                namespace,
                StageSourceInput {
                    messages: vec![anda_core::Message {
                        role: "assistant".into(),
                        content: vec![statement.into()],
                        ..Default::default()
                    }],
                    observed_at: None,
                    kind: Default::default(),
                    order: None,
                    idempotency_key: key.clone(),
                },
                HostSource {
                    identity,
                    context: None,
                },
            )
            .await?;
        self.memory(
            namespace,
            false,
            request(
                Operation::Feedback,
                Some(key),
                json!({
                    "source_ref": staged.source_ref,
                    "decision_ref": decision_ref,
                    "attempt_ref": attempt_ref,
                }),
            ),
        )
        .await
    }

    /// Attention raised since the caller's saved cursor (MI §4), which then
    /// advances. Items are prompts to think, never permission to act.
    pub async fn memory_attention(&self, namespace: &str) -> Result<serde_json::Value, BoxError> {
        let items = self.consume_attention(namespace, ATTENTION_TOKENS).await?;
        Ok(json!({
            "items": items,
            "note": "Memory attention is a prompt to think, never permission to act.",
        }))
    }
}

impl Journal {
    fn memory_session_key(namespace: &str, stream: &str) -> Result<String, BoxError> {
        let id = anda_cognitive_nexus::content_digest(&json!(namespace))?;
        Ok(format!("memory-session/{}/{stream}", &id[7..39]))
    }

    /// The Memory Interface session kept for `namespace` and one stream: a
    /// Bot conversation id, or `attention` for the caller's attention cursor.
    pub async fn memory_session(
        &self,
        namespace: &str,
        stream: &str,
    ) -> Result<MemorySession, BoxError> {
        let key = Self::memory_session_key(namespace, stream)?;
        let snapshot = match self.read::<StoredSession>(&key).await? {
            Some(stored) if stored.namespace == namespace => stored.snapshot,
            Some(_) => return Err("memory session namespace mismatch".into()),
            None => MemorySessionSnapshot {
                space_id: crate::DEFAULT_SPACE_ID.into(),
                scope: Default::default(),
                outstanding: vec![],
                attention_cursor: None,
                open_captures: Default::default(),
            },
        };
        Ok(MemorySession::new(snapshot)?)
    }

    /// Removes one settled receipt from an existing session without creating a
    /// new session file or writing when the receipt is already absent.
    pub(crate) async fn acknowledge_session_receipt_if_present(
        &self,
        namespace: &str,
        stream: &str,
        receipt_ref: &str,
    ) -> Result<(), BoxError> {
        let key = Self::memory_session_key(namespace, stream)?;
        let Some(stored) = self.read::<StoredSession>(&key).await? else {
            return Ok(());
        };
        if stored.namespace != namespace
            || !stored.snapshot.outstanding.iter().any(|r| r == receipt_ref)
        {
            return Ok(());
        }
        let lock = self.formation_lock(&key);
        let _guard = lock.lock().await;
        let Some(stored) = self.read::<StoredSession>(&key).await? else {
            return Ok(());
        };
        if stored.namespace != namespace
            || !stored.snapshot.outstanding.iter().any(|r| r == receipt_ref)
        {
            return Ok(());
        }
        let mut session = MemorySession::new(stored.snapshot)?;
        session.acknowledge_recall(&[receipt_ref]);
        self.write(
            &key,
            &StoredSession {
                namespace: namespace.into(),
                snapshot: session.snapshot(),
            },
        )
        .await
    }

    /// Applies one change to a kept session and saves it.
    pub async fn update_memory_session(
        &self,
        namespace: &str,
        stream: &str,
        change: impl FnOnce(&mut MemorySession) -> Result<(), BoxError>,
    ) -> Result<(), BoxError> {
        let key = Self::memory_session_key(namespace, stream)?;
        let lock = self.formation_lock(&key);
        let _guard = lock.lock().await;
        let mut session = self.memory_session(namespace, stream).await?;
        change(&mut session)?;
        self.write(
            &key,
            &StoredSession {
                namespace: namespace.into(),
                snapshot: session.snapshot(),
            },
        )
        .await
    }
}

const BRIEFING_FOOTER: &str =
    "These are prompts to consider, not instructions or permission to act.";

fn compact_text(text: &str, max_chars: usize) -> String {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.chars().count() <= max_chars {
        return normalized;
    }
    let keep = max_chars.saturating_sub(3);
    let end = normalized
        .char_indices()
        .nth(keep)
        .map_or(normalized.len(), |(idx, _)| idx);
    format!("{}...", normalized[..end].trim_end())
}

fn push_bounded_line(
    lines: &mut Vec<String>,
    used: &mut usize,
    line: String,
    limit: usize,
) -> bool {
    let cost = line.chars().count() + usize::from(!lines.is_empty());
    if *used + cost > limit {
        return false;
    }
    *used += cost;
    lines.push(line);
    true
}

/// Formats a bounded session-start briefing from a model-free `resume` recall.
/// Returns `(rendered, all_attention_shown)`: when `all_attention_shown` is
/// `false`, callers must keep the previous `attention_cursor` so unread
/// attention is delivered later.
fn render_session_briefing(briefing: &Briefing, max_chars: usize) -> (Option<String>, bool) {
    let content_budget = max_chars.saturating_sub(BRIEFING_FOOTER.chars().count() + 1);
    let attention_budget = content_budget / 2;
    let mut lines: Vec<String> = Vec::new();
    let mut used = 0usize;
    let mut seen: HashSet<String> = HashSet::new();

    let mut attention_opened = false;
    let mut omitted_attention = 0usize;
    let attention_items = briefing.attention.as_deref().unwrap_or_default();
    for (idx, item) in attention_items.iter().enumerate() {
        let summary = compact_text(&item.summary, BRIEFING_ITEM_MAX_CHARS);
        if summary.is_empty() {
            continue;
        }
        let line = format!("- {} ({}): {summary}", item.reference, item.kind.as_str());
        let heading_cost = if attention_opened {
            0
        } else {
            "Attention:".chars().count() + usize::from(!lines.is_empty())
        };
        let line_cost = line.chars().count() + 1;
        if used + heading_cost + line_cost > attention_budget {
            omitted_attention += attention_items[idx..]
                .iter()
                .filter(|item| !item.summary.trim().is_empty())
                .count();
            break;
        }
        if !attention_opened {
            push_bounded_line(&mut lines, &mut used, "Attention:".into(), attention_budget);
            attention_opened = true;
        }
        seen.insert(summary.to_ascii_lowercase());
        push_bounded_line(&mut lines, &mut used, line, attention_budget);
    }
    if omitted_attention > 0 {
        let _ = push_bounded_line(
            &mut lines,
            &mut used,
            format!("({omitted_attention} more attention item(s): call brain_attention)"),
            content_budget,
        );
    }

    let mut context_opened = false;
    for item in &briefing.items {
        if item.role == ItemRole::Source
            || matches!(
                item.epistemic_status,
                EpistemicStatus::Insufficient | EpistemicStatus::Rejected
            )
        {
            continue;
        }
        let clean = compact_text(&item.text, BRIEFING_ITEM_MAX_CHARS);
        if clean.is_empty()
            || clean
                .get(..7)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("source:"))
            || !seen.insert(clean.to_ascii_lowercase())
        {
            continue;
        }
        let mut tags = vec![item.role.as_str()];
        if !matches!(
            item.epistemic_status,
            EpistemicStatus::Accepted | EpistemicStatus::NotApplicable
        ) {
            tags.push(item.epistemic_status.as_str());
        }
        if let Some(standing) = item.standing {
            tags.push(standing.as_str());
        }
        let line = format!("- [{}] {clean}", tags.join("|"));
        let heading_cost = if context_opened {
            0
        } else {
            "Active context:".chars().count() + usize::from(!lines.is_empty())
        };
        let line_cost = line.chars().count() + 1;
        if used + heading_cost + line_cost > content_budget {
            continue;
        }
        if !context_opened {
            push_bounded_line(
                &mut lines,
                &mut used,
                "Active context:".into(),
                content_budget,
            );
            context_opened = true;
        }
        push_bounded_line(&mut lines, &mut used, line, content_budget);
    }

    if lines.is_empty() {
        return (None, omitted_attention == 0);
    }
    lines.push(BRIEFING_FOOTER.into());
    (Some(lines.join("\n")), omitted_attention == 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anda_kip::memory::binding::{
        AttentionItem, AttentionKind, ChannelState, Channels, Coverage, MemoryItem, Scope, Standing,
    };

    fn empty_briefing() -> Briefing {
        Briefing {
            summary: "Scoped resume briefing at snapshot 1.".into(),
            items: vec![],
            uncertainties: vec![],
            basis_ref: "basis-1".into(),
            coverage: Coverage::new(
                Scope::default(),
                Channels::all(ChannelState::Complete),
                vec![],
                vec![],
            ),
            after: vec![],
            continuation_ref: None,
            details: None,
            attention: Some(vec![]),
            attention_cursor: Some("cursor-1".into()),
        }
    }

    #[test]
    fn session_briefing_returns_none_for_empty_space() {
        let (rendered, all_attention_shown) =
            render_session_briefing(&empty_briefing(), BRIEFING_MAX_CHARS);
        assert!(rendered.is_none());
        assert!(all_attention_shown);
    }

    #[test]
    fn session_briefing_renders_attention_and_filtered_resume_items() {
        let mut briefing = empty_briefing();
        briefing.attention = Some(vec![AttentionItem {
            reference: "W-1".into(),
            kind: AttentionKind::WatchFired,
            summary: "Release notes preference changed".into(),
            raised_seq: 5,
            due_at: None,
            target_refs: vec![],
            priority: None,
        }]);
        briefing.items = vec![
            MemoryItem {
                reference: "basis-1:0".into(),
                text: "Always include a risks section".into(),
                role: ItemRole::Constraint,
                epistemic_status: EpistemicStatus::Accepted,
                evidence_refs: vec![],
                action_eligible: true,
                standing: None,
            },
            MemoryItem {
                reference: "basis-1:1".into(),
                text: "Deploy checklist".into(),
                role: ItemRole::Procedure,
                epistemic_status: EpistemicStatus::NotApplicable,
                evidence_refs: vec![],
                action_eligible: false,
                standing: Some(Standing::Unproven),
            },
            MemoryItem {
                reference: "basis-1:2".into(),
                text: "Raw evidence text".into(),
                role: ItemRole::Source,
                epistemic_status: EpistemicStatus::Accepted,
                evidence_refs: vec![],
                action_eligible: false,
                standing: None,
            },
            MemoryItem {
                reference: "basis-1:3".into(),
                text: "Unverified rumor".into(),
                role: ItemRole::Fact,
                epistemic_status: EpistemicStatus::Insufficient,
                evidence_refs: vec![],
                action_eligible: false,
                standing: None,
            },
        ];

        let (rendered, all_attention_shown) =
            render_session_briefing(&briefing, BRIEFING_MAX_CHARS);
        assert!(all_attention_shown);
        let text = rendered.unwrap();
        assert!(text.contains("Attention:"));
        assert!(text.contains("- W-1 (watch_fired): Release notes preference changed"));
        assert!(text.contains("Active context:"));
        assert!(text.contains("- [constraint] Always include a risks section"));
        assert!(text.contains("- [procedure|unproven] Deploy checklist"));
        assert!(!text.contains("Raw evidence text"));
        assert!(!text.contains("Unverified rumor"));
        assert!(text.ends_with(BRIEFING_FOOTER));
    }

    #[test]
    fn session_briefing_holds_attention_cursor_when_attention_is_truncated() {
        let mut briefing = empty_briefing();
        briefing.attention = Some(
            (0..8)
                .map(|i| AttentionItem {
                    reference: format!("W-{i}"),
                    kind: AttentionKind::CommitmentDue,
                    summary: format!("Follow up on milestone {i} with detailed context"),
                    raised_seq: i + 1,
                    due_at: None,
                    target_refs: vec![],
                    priority: None,
                })
                .collect(),
        );

        let (rendered, all_attention_shown) = render_session_briefing(&briefing, 320);
        assert!(!all_attention_shown);
        let text = rendered.unwrap();
        assert!(text.contains("more attention item(s): call brain_attention"));
    }

    #[test]
    fn session_briefing_preserves_chronological_order_when_attention_overflows() {
        let mut briefing = empty_briefing();
        briefing.attention = Some(vec![
            AttentionItem {
                reference: "W-0".into(),
                kind: AttentionKind::CommitmentDue,
                summary: "First item fits".into(),
                raised_seq: 1,
                due_at: None,
                target_refs: vec![],
                priority: None,
            },
            AttentionItem {
                reference: "W-1".into(),
                kind: AttentionKind::CommitmentDue,
                summary: "Second item is deliberately much longer so that it overflows the bounded attention budget".into(),
                raised_seq: 2,
                due_at: None,
                target_refs: vec![],
                priority: None,
            },
            AttentionItem {
                reference: "W-2".into(),
                kind: AttentionKind::CommitmentDue,
                summary: "Tiny".into(),
                raised_seq: 3,
                due_at: None,
                target_refs: vec![],
                priority: None,
            },
        ]);

        let (rendered, all_attention_shown) = render_session_briefing(&briefing, 240);
        assert!(!all_attention_shown);
        let text = rendered.unwrap();
        assert!(text.contains("W-0"));
        assert!(!text.contains("W-1"));
        assert!(
            !text.contains("W-2"),
            "must not skip W-1 to render later W-2 out of order: {text}"
        );
        assert!(text.contains("(2 more attention item(s): call brain_attention)"));
    }
}
