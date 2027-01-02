//! Small host associations, separate from model context and native authority.
//! Versioned object keys use the existing MetaStore's conditional writes.
use anda_brain::recall_receipt::RecallReceiptRef;
use anda_core::{BoxError, Usage};
use object_store::{ObjectStore, ObjectStoreExt, PutMode, PutOptions, path::Path};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Weak},
};

const TERMINAL_FORMATION_CACHE_CAP: usize = 512;

#[derive(Clone)]
pub struct Journal {
    store: Arc<dyn ObjectStore>,
    formation_locks: Arc<parking_lot::Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>>,
    changed: Arc<parking_lot::Mutex<BTreeSet<String>>>,
    reads: Arc<std::sync::atomic::AtomicUsize>,
    terminal_formations: Arc<parking_lot::Mutex<HashMap<String, Arc<FormationSubmission>>>>,
}

/// An in-process read optimization, not an execution queue. The durable journal
/// is scanned once on startup to pick up work a previous process left behind;
/// afterwards the change notifications of the daemon's one shared [`Journal`]
/// cover every write, and keys that still need work stay pending. Rescanning
/// periodically would reread the whole history, which only grows.
#[derive(Default)]
pub(super) struct JournalPoll {
    scanned: bool,
    pending: BTreeSet<String>,
}

impl JournalPoll {
    pub fn is_scanned(&self) -> bool {
        self.scanned
    }

    /// Returns pending keys to reconcile and the subset marked dirty in-process
    /// since the last poll (as opposed to keys discovered by the one-time
    /// startup directory scan).
    pub async fn keys(
        &mut self,
        journal: &Journal,
        prefixes: &[&str],
    ) -> Result<(Vec<String>, BTreeSet<String>), BoxError> {
        let mut dirty = BTreeSet::new();
        {
            let mut changed = journal.changed.lock();
            changed.retain(|key| {
                if prefixes.iter().any(|prefix| key.starts_with(prefix)) {
                    self.pending.insert(key.clone());
                    dirty.insert(key.clone());
                    false
                } else {
                    true
                }
            });
        }
        if !self.scanned {
            use futures::TryStreamExt;
            for prefix in prefixes {
                let path = Path::from(format!("bot-brain/v1/{prefix}"));
                let mut entries = journal.store.list(Some(&path));
                while let Some(entry) = entries.try_next().await? {
                    if let Some(key) = entry.location.as_ref().strip_prefix("bot-brain/v1/") {
                        self.pending.insert(key.into());
                    }
                }
            }
            self.scanned = true;
        }
        Ok((self.pending.iter().cloned().collect(), dirty))
    }

    pub fn finish(&mut self, key: &str, refresh: bool) {
        if !refresh {
            self.pending.remove(key);
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecallDelivery {
    pub invocation: String,
    pub caller: String,
    pub bot_conversation: Option<u64>,
    pub bot_turn: Option<String>,
    pub tool_call: Option<String>,
    pub brain_conversation: Option<u64>,
    pub receipt: Option<RecallReceiptRef>,
    pub delivered_at: u64,
    pub failed: bool,
    pub usage: Usage,
    pub tools_usage: HashMap<String, Usage>,
    /// Provider prices and omitted measurements are unknown, never zero.
    pub accounting_complete: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FormationSubmission {
    pub bot_conversation: u64,
    pub window_start: usize,
    pub window_end: usize,
    pub submitted_at: u64,
    /// The source time captured for this observe attempt, reused on replay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<String>,
    pub brain_conversation: Option<u64>,
    pub state: FormationState,
    pub error: Option<String>,
    #[serde(default)]
    pub provenance: Option<FormationProvenance>,
    #[serde(default)]
    pub updated_at: Option<u64>,
    #[serde(default)]
    pub failure_stage: Option<FormationFailure>,
    /// The Memory Interface receipt of this window's `observe`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_ref: Option<String>,
    /// Which submission of the window the observe key names; it moves on
    /// only after a definite rejection, so a retry replays, never re-forms.
    #[serde(default)]
    pub attempt: u32,
}

impl FormationSubmission {
    /// Whether Brain refused the window itself, so none of it was formed.
    pub fn rejected(&self) -> bool {
        self.state == FormationState::Failed
            && self.brain_conversation.is_none()
            && matches!(
                self.failure_stage,
                Some(FormationFailure::SubmissionRejected)
            )
    }

    /// Whether this row is a session-formed rejected window with >1 message
    /// that an explicit backfill can split and resubmit.
    pub fn is_splittable_rejected(&self) -> bool {
        self.rejected()
            && self.provenance.as_ref().is_some_and(|provenance| {
                provenance.session.is_some()
                    && (provenance.source_messages.len() > 1
                        || (provenance.source_messages.is_empty()
                            && self.window_end > self.window_start + 1))
            })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FormationProvenance {
    #[serde(default)]
    pub policy_revision: Option<String>,
    pub version: u32,
    pub caller: String,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub source_identity: Option<anda_brain::product::SourceIdentity>,
    pub source: String,
    pub reply_target: Option<String>,
    pub thread: Option<String>,
    pub external_user: bool,
    pub counterparty: Option<String>,
    pub source_messages: Vec<SourceMessageRef>,
    pub input_digest: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SourceMessageRef {
    // Public IDs/indices are strings to avoid loss of precision in JS.
    pub conversation: String,
    pub index: String,
    pub role: String,
    pub content_digest: String,
    #[serde(default)]
    pub submitted_digest: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FormationFailure {
    SubmissionRejected,
    NativeFailed,
    Unknown,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FormationState {
    Pending,
    Accepted,
    Processing,
    Completed,
    Failed,
    Unknown,
    Suppressed,
}

impl Journal {
    pub fn new(store: Arc<dyn ObjectStore>) -> Self {
        Self {
            store,
            formation_locks: Default::default(),
            changed: Default::default(),
            reads: Default::default(),
            terminal_formations: Default::default(),
        }
    }

    /// Reads a formation row, serving immutable terminal rows from a bounded
    /// in-process cache invalidated on any write/delete to the same key.
    pub(super) async fn read_cached_formation(
        &self,
        key: &str,
    ) -> Result<Option<Arc<FormationSubmission>>, BoxError> {
        if let Some(cached) = self.terminal_formations.lock().get(key).cloned() {
            return Ok(Some(cached));
        }
        let Some(row) = self.read::<FormationSubmission>(key).await? else {
            return Ok(None);
        };
        let terminal = matches!(
            row.state,
            FormationState::Completed | FormationState::Suppressed
        ) || (row.state == FormationState::Failed
            && row.brain_conversation.is_some());
        let row = Arc::new(row);
        if terminal {
            let mut cache = self.terminal_formations.lock();
            if cache.len() >= TERMINAL_FORMATION_CACHE_CAP && !cache.contains_key(key) {
                cache.clear();
            }
            cache.insert(key.into(), row.clone());
        }
        Ok(Some(row))
    }

    pub(super) fn invalidate_formation_cache(&self, key: &str) {
        if key.starts_with("formation/") {
            self.terminal_formations.lock().remove(key);
        }
    }

    pub(super) fn formation_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.formation_locks.lock();
        locks.retain(|_, lock| lock.strong_count() > 0);
        let lock = locks
            .get(key)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| Arc::new(tokio::sync::Mutex::new(())));
        locks.insert(key.into(), Arc::downgrade(&lock));
        lock
    }

    pub(super) fn object_store(&self) -> Arc<dyn ObjectStore> {
        self.store.clone()
    }

    pub(super) fn submission_in_flight(&self, key: &str) -> bool {
        self.formation_locks
            .lock()
            .get(key)
            .is_some_and(|lock| lock.strong_count() > 0)
    }
    pub async fn read<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>, BoxError> {
        self.reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        match self
            .store
            .get(&Path::from(format!("bot-brain/v1/{key}")))
            .await
        {
            Ok(value) => Ok(Some(serde_json::from_slice(&value.bytes().await?)?)),
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }
    pub fn read_count(&self) -> usize {
        self.reads.load(std::sync::atomic::Ordering::Relaxed)
    }
    pub async fn write<T: Serialize>(&self, key: &str, value: &T) -> Result<(), BoxError> {
        let bytes = serde_json::to_vec(value)?;
        self.prepare_rejected_marker(key, &bytes).await?;
        self.store
            .put(&Path::from(format!("bot-brain/v1/{key}")), bytes.into())
            .await?;
        self.invalidate_formation_cache(key);
        self.mark_changed(key);
        Ok(())
    }
    pub async fn create<T: Serialize>(&self, key: &str, value: &T) -> Result<bool, BoxError> {
        let bytes = serde_json::to_vec(value)?;
        self.prepare_rejected_marker(key, &bytes).await?;
        match self
            .store
            .put_opts(
                &Path::from(format!("bot-brain/v1/{key}")),
                bytes.into(),
                PutOptions {
                    mode: PutMode::Create,
                    ..Default::default()
                },
            )
            .await
        {
            Ok(_) => {
                self.invalidate_formation_cache(key);
                self.mark_changed(key);
                Ok(true)
            }
            Err(
                object_store::Error::AlreadyExists { .. }
                | object_store::Error::Precondition { .. },
            ) => Ok(false),
            Err(err) => Err(err.into()),
        }
    }

    pub(super) async fn delete(&self, key: &str) -> Result<(), BoxError> {
        match self
            .store
            .delete(&Path::from(format!("bot-brain/v1/{key}")))
            .await
        {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => {
                self.invalidate_formation_cache(key);
                Ok(())
            }
            Err(err) => Err(err.into()),
        }
    }

    /// Typed formation write that checks `is_splittable_rejected` directly
    /// without re-deserializing the freshly serialized JSON bytes.
    async fn write_formation(
        &self,
        key: &str,
        row: &FormationSubmission,
        clear_rejected_marker: bool,
    ) -> Result<(), BoxError> {
        let bytes = serde_json::to_vec(row)?;
        let splittable = row.is_splittable_rejected();
        if splittable && let Some(suffix) = key.strip_prefix("formation/") {
            let marker = Path::from(format!("bot-brain/v1/rejected/{suffix}"));
            self.store.put(&marker, Vec::<u8>::new().into()).await?;
        }
        self.store
            .put(&Path::from(format!("bot-brain/v1/{key}")), bytes.into())
            .await?;
        if clear_rejected_marker
            && !splittable
            && let Some(suffix) = key.strip_prefix("formation/")
        {
            let marker = Path::from(format!("bot-brain/v1/rejected/{suffix}"));
            let _ = self.store.delete(&marker).await;
        }
        self.invalidate_formation_cache(key);
        self.mark_changed(key);
        Ok(())
    }

    async fn create_formation(
        &self,
        key: &str,
        row: &FormationSubmission,
    ) -> Result<bool, BoxError> {
        let bytes = serde_json::to_vec(row)?;
        if row.is_splittable_rejected()
            && let Some(suffix) = key.strip_prefix("formation/")
        {
            let marker = Path::from(format!("bot-brain/v1/rejected/{suffix}"));
            self.store.put(&marker, Vec::<u8>::new().into()).await?;
        }
        match self
            .store
            .put_opts(
                &Path::from(format!("bot-brain/v1/{key}")),
                bytes.into(),
                PutOptions {
                    mode: PutMode::Create,
                    ..Default::default()
                },
            )
            .await
        {
            Ok(_) => {
                self.invalidate_formation_cache(key);
                self.mark_changed(key);
                Ok(true)
            }
            Err(
                object_store::Error::AlreadyExists { .. }
                | object_store::Error::Precondition { .. },
            ) => Ok(false),
            Err(err) => Err(err.into()),
        }
    }

    // Publish the marker first. Recovery verifies and removes stale markers,
    // but cannot discover a missing one after the initial scan.
    async fn prepare_rejected_marker(&self, key: &str, bytes: &[u8]) -> Result<(), BoxError> {
        if let Some(suffix) = key.strip_prefix("formation/")
            && serde_json::from_slice::<FormationSubmission>(bytes)
                .is_ok_and(|row| row.is_splittable_rejected())
        {
            let marker = Path::from(format!("bot-brain/v1/rejected/{suffix}"));
            self.store.put(&marker, Vec::<u8>::new().into()).await?;
        }
        Ok(())
    }
    fn mark_changed(&self, key: &str) {
        if ["formation/", "recall/", "changes/"]
            .iter()
            .any(|prefix| key.starts_with(prefix))
        {
            self.changed.lock().insert(key.into());
        }
    }
    /// The formation rows under `prefix`, `formation/` or one conversation's.
    async fn formations(&self, prefix: &str) -> Result<Vec<FormationSubmission>, BoxError> {
        use futures::TryStreamExt;
        let path = Path::from(format!("bot-brain/v1/{prefix}"));
        let entries: Vec<_> = self.store.list(Some(&path)).try_collect().await?;
        let mut rows = Vec::new();
        for entry in entries {
            if let Some(key) = entry.location.as_ref().strip_prefix("bot-brain/v1/")
                && let Some(row) = self.read(key).await?
            {
                rows.push(row);
            }
        }
        Ok(rows)
    }

    /// The first splittable window Brain rejected of each conversation a
    /// session formed, oldest conversation first. Notes other agents left are
    /// not a session's, and a single-message window cannot be split further.
    ///
    /// Uses the `bot-brain/v1/rejected/` marker index once initialized so
    /// backfill checks do not read every historical `formation/*` blob.
    pub async fn rejected_session_windows(&self) -> Result<Vec<FormationSubmission>, BoxError> {
        use futures::TryStreamExt;
        let sentinel = Path::from("bot-brain/v1/rejected/_initialized");
        let mut rows = if self.store.head(&sentinel).await.is_ok() {
            let prefix = Path::from("bot-brain/v1/rejected");
            let entries: Vec<_> = self.store.list(Some(&prefix)).try_collect().await?;
            let mut found = Vec::new();
            for entry in entries {
                let Some(suffix) = entry
                    .location
                    .as_ref()
                    .strip_prefix("bot-brain/v1/rejected/")
                else {
                    continue;
                };
                if suffix == "_initialized" {
                    continue;
                }
                let key = format!("formation/{suffix}");
                let lock = self.formation_lock(&key);
                let _guard = lock.lock().await;
                match self.read::<FormationSubmission>(&key).await? {
                    Some(row) if row.is_splittable_rejected() => found.push(row),
                    _ => {
                        let _ = self.store.delete(&entry.location).await;
                    }
                }
            }
            found
        } else {
            let mut all = self.formations("formation").await?;
            all.retain(FormationSubmission::is_splittable_rejected);
            for row in &all {
                let marker = Path::from(format!(
                    "bot-brain/v1/rejected/{}/{}",
                    row.bot_conversation, row.window_start
                ));
                self.store.put(&marker, Vec::<u8>::new().into()).await?;
            }
            self.store.put(&sentinel, Vec::<u8>::new().into()).await?;
            all
        };
        rows.sort_by_key(|row| (row.bot_conversation, row.window_start));
        rows.dedup_by_key(|row| row.bot_conversation);
        Ok(rows)
    }

    pub async fn record_recall(&self, delivery: &RecallDelivery) -> Result<(), BoxError> {
        self.write(&format!("recall/{}", delivery.invocation), delivery)
            .await
    }

    /// Submits a window through the embedded Memory Interface; see
    /// [`Self::observe_formation`].
    pub async fn submit_formation(
        &self,
        client: &super::Client,
        submission: FormationSubmission,
        input: anda_brain::types::FormationInputRef<'_>,
    ) -> Result<FormationSubmission, BoxError> {
        let host = client
            .embedded_host()
            .ok_or("memory formation needs the embedded Brain")?;
        let key = formation_key(&submission);
        let lock = self.formation_lock(&key);
        let _guard = lock.lock().await;
        self.observe_formation(client, &host, &key, submission, input)
            .await
    }

    pub async fn refresh_formation(
        &self,
        client: &super::Client,
        submission: &mut FormationSubmission,
    ) -> Result<(), BoxError> {
        let key = formation_key(submission);
        let lock = self.formation_lock(&key);
        let _guard = lock.lock().await;
        if let Some(latest) = self.read(&key).await? {
            *submission = latest;
        }
        self.refresh_formation_unlocked(client, submission).await
    }

    /// Submits a window through the Memory Interface: the window is staged
    /// under the Bot's source identity and observed under a key naming the
    /// window and its attempt, so a retry after an interruption replays the
    /// same receipt instead of forming the window twice. Only a definite
    /// rejection moves to the next attempt. A native Formation failure after
    /// acceptance is Brain's to retry, as before.
    ///
    /// Returns the row once Brain took the window or refused it for good, and
    /// an error while submitting it again can still help.
    async fn observe_formation(
        &self,
        client: &super::Client,
        host: &super::Host,
        key: &str,
        requested: FormationSubmission,
        input: anda_brain::types::FormationInputRef<'_>,
    ) -> Result<FormationSubmission, BoxError> {
        use anda_kip::KipErrorCode;
        let requested_at = requested.submitted_at;
        let mut submission = requested.clone();
        submission.observed_at = input
            .timestamp
            .clone()
            .or_else(|| anda_engine::rfc3339_datetime(submission.submitted_at));
        let requested_time = submission.observed_at.clone();
        bind_input_digest(&mut submission, &input)?;
        // The row holds the attempt about to be observed: a new window is
        // created with it, a replayed or replaced one is saved first.
        let created = self.create_formation(key, &submission).await?;
        let mut was_splittable_rejected = false;
        if !created {
            let mut existing: FormationSubmission = self
                .read(key)
                .await?
                .ok_or("formation journal disappeared")?;
            if matches!(
                existing.state,
                FormationState::Suppressed | FormationState::Completed
            ) {
                return Ok(existing);
            }
            if existing.brain_conversation.is_some()
                || (existing.receipt_ref.is_some() && existing.state != FormationState::Failed)
            {
                self.refresh_formation_unlocked(client, &mut existing)
                    .await?;
                return Ok(existing);
            }
            was_splittable_rejected = existing.is_splittable_rejected();
            let rejected = existing.state == FormationState::Failed;
            submission = FormationSubmission {
                attempt: existing.attempt + u32::from(rejected),
                state: FormationState::Pending,
                submitted_at: if rejected {
                    requested.submitted_at
                } else {
                    existing.submitted_at
                },
                observed_at: if rejected {
                    requested_time.clone()
                } else {
                    existing
                        .observed_at
                        .or_else(|| anda_engine::rfc3339_datetime(existing.submitted_at))
                },
                ..requested
            };
            bind_input_digest(&mut submission, &input)?;
        }
        let mut save = !created;
        let mut replaced = false;
        let outcome = loop {
            if save {
                self.write_formation(key, &submission, was_splittable_rejected)
                    .await?;
                was_splittable_rejected = false;
            }
            let timestamp = submission.observed_at.clone();
            let observed = anda_brain::types::FormationInputRef {
                messages: input.messages,
                context: input.context,
                timestamp: &timestamp,
            };
            match super::memory::observe_window(host, &submission, &observed).await {
                // The key was bound to other bytes (an interrupted, shorter
                // window): this window is a new submission.
                Err(error)
                    if !replaced
                        && error
                            .downcast_ref::<anda_kip::KipError>()
                            .is_some_and(|e| e.code == KipErrorCode::IdempotencyConflict) =>
                {
                    replaced = true;
                    submission.attempt += 1;
                    submission.submitted_at = requested_at;
                    submission.observed_at = requested_time.clone();
                    bind_input_digest(&mut submission, &input)?;
                    save = true;
                }
                outcome => break outcome,
            }
        };
        // A source outside Brain's limits is refused however often it is sent.
        let refused = outcome.as_ref().is_err_and(|error| {
            error
                .downcast_ref::<anda_kip::KipError>()
                .is_some_and(|error| {
                    matches!(
                        error.code,
                        KipErrorCode::InvalidRequestEnvelope | KipErrorCode::ResultLimitExceeded
                    )
                })
        });
        match outcome {
            Ok((receipt_ref, state)) => {
                submission.receipt_ref = Some(receipt_ref.clone());
                submission.brain_conversation = state.brain_conversation;
                apply_progress(&mut submission, &state.progress);
                if state.progress.phase == anda_kip::memory::binding::Phase::Recorded
                    && let Some(provenance) = &submission.provenance
                    && let Err(error) = host
                        .record_observation_receipt(
                            self,
                            &provenance.caller,
                            submission.bot_conversation,
                            &receipt_ref,
                        )
                        .await
                {
                    // The window row keeps the receipt; only recall's wait
                    // on it is lost.
                    log::warn!("formation {key}: receipt not kept for recall: {error}");
                }
            }
            Err(error) => {
                if matches!(
                    error.downcast_ref::<anda_brain::product::SourceAdmissionError>(),
                    Some(anda_brain::product::SourceAdmissionError::Suppressed)
                ) {
                    submission.state = FormationState::Suppressed;
                    submission.error = None;
                } else {
                    submission.state = FormationState::Failed;
                    submission.error = Some(error.to_string().chars().take(512).collect());
                    submission.failure_stage = Some(FormationFailure::SubmissionRejected);
                }
            }
        }
        submission.updated_at = Some(anda_engine::unix_ms());
        self.write_formation(key, &submission, was_splittable_rejected)
            .await?;
        match submission.state {
            FormationState::Suppressed | FormationState::Completed => Ok(submission),
            _ if submission.brain_conversation.is_some()
                || (submission.receipt_ref.is_some()
                    && submission.state != FormationState::Failed)
                || refused =>
            {
                Ok(submission)
            }
            state => Err(format!(
                "formation {key}: {state:?}: {}",
                submission.error.as_deref().unwrap_or("no reason given")
            )
            .into()),
        }
    }

    /// Reads a window's progress from its receipt; a row from before the
    /// Memory Interface has none and reads its native Formation conversation.
    async fn refresh_formation_unlocked(
        &self,
        client: &super::Client,
        submission: &mut FormationSubmission,
    ) -> Result<(), BoxError> {
        if matches!(
            submission.state,
            FormationState::Completed | FormationState::Failed | FormationState::Suppressed
        ) {
            return Ok(());
        }
        if let (Some(receipt), Some(host), Some(provenance)) = (
            &submission.receipt_ref,
            client.embedded_host(),
            &submission.provenance,
        ) {
            let state = host.memory_receipt(&provenance.caller, receipt).await?;
            submission.brain_conversation =
                state.brain_conversation.or(submission.brain_conversation);
            apply_progress(submission, &state.progress);
        } else {
            use anda_engine::memory::ConversationStatus;
            let id = submission
                .brain_conversation
                .ok_or("formation acceptance is unknown")?;
            let conversation = client.formation_conversation(id).await?;
            submission.state = match conversation.status {
                ConversationStatus::Submitted => FormationState::Accepted,
                ConversationStatus::Working | ConversationStatus::Idle => {
                    FormationState::Processing
                }
                ConversationStatus::Completed => FormationState::Completed,
                ConversationStatus::Failed | ConversationStatus::Cancelled => {
                    FormationState::Failed
                }
            };
            submission.error = conversation
                .failed_reason
                .map(|s| s.chars().take(512).collect());
            submission.failure_stage = (submission.state == FormationState::Failed)
                .then_some(FormationFailure::NativeFailed);
        }
        submission.updated_at = Some(anda_engine::unix_ms());
        self.write_formation(&formation_key(submission), submission, false)
            .await
    }
}

fn formation_key(submission: &FormationSubmission) -> String {
    format!(
        "formation/{}/{}",
        submission.bot_conversation, submission.window_start
    )
}

/// Records the bytes an attempt observes, its observation time included.
fn bind_input_digest(
    submission: &mut FormationSubmission,
    input: &anda_brain::types::FormationInputRef<'_>,
) -> Result<(), BoxError> {
    let observed = anda_brain::types::FormationInputRef {
        messages: input.messages,
        context: input.context,
        timestamp: &submission.observed_at,
    };
    let digest = anda_cognitive_nexus::content_digest(&serde_json::to_value(&observed)?)?;
    if let Some(provenance) = &mut submission.provenance {
        provenance.input_digest = Some(digest);
    }
    Ok(())
}

/// A receipt's phase as the window's state: recorded is accepted, processed
/// or available is completed, failed stays failed with its reason.
fn apply_progress(
    submission: &mut FormationSubmission,
    progress: &anda_kip::memory::binding::Progress,
) {
    use anda_kip::memory::binding::Phase;
    submission.state = match progress.phase {
        Phase::Recorded => FormationState::Accepted,
        Phase::Processed | Phase::Available => FormationState::Completed,
        Phase::Failed => FormationState::Failed,
    };
    submission.error = (progress.phase == Phase::Failed).then(|| {
        progress
            .reason
            .as_deref()
            .unwrap_or("memory processing failed")
            .chars()
            .take(512)
            .collect()
    });
    submission.failure_stage = (progress.phase == Phase::Failed).then(|| {
        if submission.brain_conversation.is_some() {
            FormationFailure::NativeFailed
        } else {
            FormationFailure::SubmissionRejected
        }
    });
}

/// Prepared by the host when the model emits tool calls. Only a unique match
/// receives the model's call id; ambiguous parallel duplicates remain unassigned.
#[derive(Clone, Default)]
pub struct RecallTurn(pub Arc<parking_lot::Mutex<RecallTurnState>>);
#[derive(Default)]
pub struct RecallTurnState {
    pub conversation: u64,
    pub turn: String,
    pub calls: Vec<(serde_json::Value, Option<String>)>,
}
impl RecallTurn {
    pub fn prepare(&self, conversation: u64, calls: &[anda_core::ToolCall]) {
        let mut state = self.0.lock();
        state.conversation = conversation;
        state.turn = ic_auth_types::Xid::new().to_string();
        state.calls = calls
            .iter()
            .filter(|call| call.result.is_none())
            .filter_map(|call| {
                let args = if call.name == super::Client::NAME {
                    call.args.clone()
                } else {
                    let proxy = anda_engine::context::ToolsCallArgs::from_tool_call(call)?;
                    if !proxy.name.eq_ignore_ascii_case(super::Client::NAME) {
                        return None;
                    }
                    proxy.arguments
                };
                serde_json::from_value::<anda_brain::types::RecallInput>(args)
                    .ok()
                    .and_then(|args| serde_json::to_value(args).ok())
                    .map(|args| (args, call.call_id.clone()))
            })
            .collect();
    }
    pub fn identify(
        &self,
        args: &anda_brain::types::RecallInput,
    ) -> (Option<u64>, Option<String>, Option<String>) {
        let state = self.0.lock();
        if state.conversation == 0 {
            return (None, None, None);
        }
        let args = serde_json::to_value(args).unwrap_or_default();
        let matches: Vec<_> = state
            .calls
            .iter()
            .filter(|(input, _)| *input == args)
            .collect();
        (
            Some(state.conversation),
            Some(state.turn.clone()),
            if matches.len() == 1 {
                matches[0].1.clone()
            } else {
                None
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing};
    use serde_json::json;

    fn submission() -> FormationSubmission {
        FormationSubmission {
            bot_conversation: 42,
            window_start: 0,
            window_end: 2,
            submitted_at: 1,
            observed_at: None,
            brain_conversation: None,
            state: FormationState::Pending,
            error: None,
            provenance: None,
            updated_at: None,
            failure_stage: None,
            receipt_ref: None,
            attempt: 0,
        }
    }

    #[tokio::test]
    async fn failed_marker_writes_leave_the_recovery_index_retryable() {
        let home = tempfile::tempdir().unwrap();
        let store =
            Arc::new(object_store::local::LocalFileSystem::new_with_prefix(home.path()).unwrap());
        let journal = Journal::new(store.clone());
        let key = "formation/42/0";
        let mut row = submission();
        row.state = FormationState::Failed;
        row.failure_stage = Some(FormationFailure::SubmissionRejected);
        row.provenance = Some(
            serde_json::from_value(json!({
                "version": 1, "session": "chat", "caller": "owner", "source": "test",
                "external_user": false, "source_messages": []
            }))
            .unwrap(),
        );

        // A file in place of the marker directory makes only that write fail.
        let blocker = Path::from("bot-brain/v1/rejected/42");
        store.put(&blocker, Vec::<u8>::new().into()).await.unwrap();
        assert!(journal.write(key, &row).await.is_err());
        assert!(
            journal
                .read::<FormationSubmission>(key)
                .await
                .unwrap()
                .is_none()
        );

        // A legacy row must still be found after a failed initial scan.
        store
            .put(
                &Path::from("bot-brain/v1/formation/42/0"),
                serde_json::to_vec(&row).unwrap().into(),
            )
            .await
            .unwrap();
        assert!(journal.rejected_session_windows().await.is_err());
        store.delete(&blocker).await.unwrap();
        assert_eq!(journal.rejected_session_windows().await.unwrap().len(), 1);
        let restarted = Journal::new(store);
        assert_eq!(restarted.rejected_session_windows().await.unwrap().len(), 1);
        restarted.write(key, &submission()).await.unwrap();
        assert!(
            restarted
                .rejected_session_windows()
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn rows_from_before_the_memory_interface_refresh_from_their_native_conversation() {
        let app = Router::new().route("/conversations/7", routing::get(|| async {
            axum::Json(json!({"result": anda_engine::memory::Conversation { _id:7, status: anda_engine::memory::ConversationStatus::Completed, ..Default::default() }}))
        }));
        let client = crate::Client::new(crate::test_support::spawn_http_mock(app).await, None);
        let journal = Journal::new(Arc::new(object_store::memory::InMemory::new()));
        let mut accepted = submission();
        accepted.brain_conversation = Some(7);
        accepted.state = FormationState::Accepted;
        journal.write("formation/42/0", &accepted).await.unwrap();

        let mut row = submission();
        journal.refresh_formation(&client, &mut row).await.unwrap();
        assert_eq!(row.state, FormationState::Completed);
        let stored: FormationSubmission = journal.read("formation/42/0").await.unwrap().unwrap();
        assert_eq!(stored.state, FormationState::Completed);

        // Without a native conversation, acceptance stays unknown.
        let mut unknown = submission();
        unknown.window_start = 2;
        assert!(
            journal
                .refresh_formation(&client, &mut unknown)
                .await
                .is_err()
        );
        // Only the embedded Brain observes windows.
        let input = anda_brain::types::FormationInputRef {
            messages: &[],
            context: &None,
            timestamp: &None,
        };
        assert!(
            journal
                .submit_formation(&client, submission(), input)
                .await
                .is_err()
        );
    }

    #[test]
    fn recall_turn_preserves_unique_call_identity_without_guessing_duplicates() {
        let trace = RecallTurn::default();
        let call = anda_core::ToolCall {
            name: crate::Client::NAME.into(),
            args: json!({"query":"prior task","context":null,"budget":null}),
            call_id: Some("call-1".into()),
            ..Default::default()
        };
        let args = serde_json::from_value(call.args.clone()).unwrap();
        trace.prepare(9, std::slice::from_ref(&call));
        assert_eq!(trace.identify(&args).2.as_deref(), Some("call-1"));
        let proxy = anda_core::ToolCall {
            name: anda_engine::context::TOOLS_CALL_NAME.into(),
            args: json!({"name": call.name, "arguments": call.args}),
            call_id: Some("proxy-id".into()),
            ..call.clone()
        };
        trace.prepare(9, std::slice::from_ref(&proxy));
        assert_eq!(trace.identify(&args).2.as_deref(), Some("proxy-id"));
        trace.prepare(9, &[call, proxy]);
        assert_eq!(trace.identify(&args).2, None);
    }

    #[test]
    fn recall_turn_returns_none_before_prepare() {
        let trace = RecallTurn::default();
        let args: anda_brain::types::RecallInput =
            serde_json::from_value(json!({"query":"hello","context":null,"budget":null})).unwrap();
        assert_eq!(trace.identify(&args), (None, None, None));
    }

    #[tokio::test]
    async fn acknowledge_session_receipt_if_present_is_noop_when_absent_and_cleans_when_present() {
        let journal = Journal::new(Arc::new(object_store::memory::InMemory::new()));
        journal
            .acknowledge_session_receipt_if_present("owner", "42", "rcpt-1")
            .await
            .unwrap();
        // Absent session does not create a session file.
        assert!(
            journal
                .memory_session("owner", "42")
                .await
                .unwrap()
                .outstanding()
                .is_empty()
        );
        journal
            .update_memory_session("owner", "42", |session| {
                session.record_receipt(crate::DEFAULT_SPACE_ID, "rcpt-1")?;
                session.record_receipt(crate::DEFAULT_SPACE_ID, "rcpt-2")?;
                Ok(())
            })
            .await
            .unwrap();
        journal
            .acknowledge_session_receipt_if_present("owner", "42", "rcpt-1")
            .await
            .unwrap();
        assert_eq!(
            journal
                .memory_session("owner", "42")
                .await
                .unwrap()
                .outstanding(),
            &["rcpt-2".to_string()]
        );
    }
}
