//! Rebuildable index over the journal; never an execution or retry queue.
use super::{
    Client, FormationFailure, FormationState, FormationSubmission, Journal, SourceMessageRef,
};
use anda_core::{BoxError, Principal};
use anda_db::{
    collection::{Collection, CollectionConfig},
    database::AndaDB,
    error::DBError,
    query::{Filter, Query, RangeQuery},
    schema::{AndaDBSchema, FieldTyped, Fv},
};
use anda_engine::memory::Conversations;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, Default, Serialize, Deserialize, FieldTyped, AndaDBSchema)]
struct ActivityIndex {
    _id: u64,
    user: String,
    conversation: u64,
    journal_key: String,
    submitted_at: u64,
    #[serde(default)]
    native_id: String,
    #[serde(default)]
    order: Option<String>,
    /// `Some(true)` once nothing changes the formation window any more, so that
    /// a startup scan skips its journal file. A window without a native
    /// conversation can still get one: the daemon may stop right after Brain
    /// accepted it, before this row follows.
    #[serde(default)]
    terminal: Option<bool>,
}

#[derive(Clone)]
pub struct ActivityStore {
    index: Arc<Collection>,
    journal: Journal,
    conversations: Conversations,
    client: Client,
    reconciliation: Arc<tokio::sync::Mutex<super::journal::JournalPoll>>,
    initialized: Arc<AtomicBool>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ActivityQuery {
    pub conversation: Option<String>,
    pub cursor: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ActivityPage {
    pub schema_version: u32,
    pub items: Vec<MemoryActivity>,
    pub next_cursor: Option<String>,
    pub complete: bool,
    pub partial_reason: Option<String>,
}

impl ActivityPage {
    pub fn render(&self) -> String {
        let mut text = "Memory processing / 记忆整理记录\n".to_string();
        for item in &self.items {
            text.push_str(&format!(
                "\n#{} · {} · {}{}",
                item.conversation,
                item.state_label(),
                item.id,
                if item.stale {
                    " (stale / 待刷新)"
                } else {
                    ""
                }
            ));
        }
        if self.items.is_empty() {
            text.push_str("\nNo visible processing records / 暂无可见的整理记录");
        }
        if let Some(reason) = &self.partial_reason {
            text.push_str(&format!("\nPartial inventory / 记录尚不完整: {reason}"));
        }
        if let Some(cursor) = &self.next_cursor {
            text.push_str(&format!("\nNext cursor / 后续游标: {cursor}"));
        }
        text.push_str("\n\nProcessing completion does not prove that every fact was saved. / 整理完成不代表每条事实已保存。");
        text
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct MemoryActivity {
    pub id: String,
    pub conversation: String,
    pub state: String,
    pub submitted_at: u64,
    pub last_checked_at: Option<u64>,
    pub stale: bool,
    pub source_messages: Vec<SourceMessageRef>,
    pub provenance_complete: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MemorySource {
    pub kind: String,
    pub conversation: Option<String>,
    pub index: Option<String>,
    pub role: String,
    pub text: Option<String>,
    #[serde(default)]
    pub text_truncated: bool,
    pub source: String,
}

impl MemoryActivity {
    pub fn state_label(&self) -> &str {
        match self.state.as_str() {
            "recalled" => "Memory search returned / 记忆检索已返回",
            "recall_failed" => "Memory search incomplete / 记忆检索未完成",
            "submitting" => "Submitting / 正在提交",
            "suppressed" => "Source excluded / 来源已停止自动整理",
            "accepted" => "Queued / 等待整理",
            "processing" => "Processing / 正在整理",
            "completed" => "Conversation processed / 对话整理完成",
            "rejected" => "Submission rejected / 提交失败",
            "failed" => "Processing failed / 整理未完成",
            "legacy_unattributed" => "Historical record / 历史处理记录",
            _ => "Acceptance unknown / 接受结果待确认",
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ActivityCursor {
    user: String,
    conversation: Option<String>,
    upper: u64,
    before: Option<String>,
    version: u32,
}

#[derive(Hash, PartialEq, Eq)]
struct SourceCacheKey {
    evidence_id: String,
    payload_digest: Option<String>,
    formation_conversation: Option<u64>,
    product_operation: Option<String>,
    message_index: Option<usize>,
    observed_at: Option<String>,
}

impl From<&anda_brain::product::RecordSource> for SourceCacheKey {
    fn from(source: &anda_brain::product::RecordSource) -> Self {
        Self {
            evidence_id: source.evidence_id.clone(),
            payload_digest: source.payload_digest.clone(),
            formation_conversation: source.formation_conversation,
            product_operation: source.product_operation.clone(),
            message_index: source.message_index,
            observed_at: source.observed_at.clone(),
        }
    }
}

/// A caller-bound cache that lives for one list or mutation request. Nothing
/// survives into another request, where ownership and message digests may differ.
pub(crate) struct SourceResolver<'a> {
    activity: &'a ActivityStore,
    caller: Principal,
    space: Option<Arc<anda_brain::space::Space>>,
    formations: HashMap<u64, Option<Arc<FormationSubmission>>>,
    conversations: HashMap<u64, Option<anda_engine::memory::Conversation>>,
    messages: HashMap<(u64, usize), (String, Option<String>, bool)>,
    resolved: HashMap<SourceCacheKey, Option<MemorySource>>,
}

impl ActivityStore {
    pub(crate) fn source_resolver(&self, caller: Principal) -> SourceResolver<'_> {
        SourceResolver {
            activity: self,
            caller,
            space: None,
            formations: HashMap::new(),
            conversations: HashMap::new(),
            messages: HashMap::new(),
            resolved: HashMap::new(),
        }
    }
}

impl SourceResolver<'_> {
    pub fn caller(&self) -> Principal {
        self.caller
    }
    pub async fn resolve(
        &mut self,
        source: &anda_brain::product::RecordSource,
    ) -> Result<Option<MemorySource>, BoxError> {
        // Include every native source coordinate, not just the evidence ID.
        let key = SourceCacheKey::from(source);
        if let Some(value) = self.resolved.get(&key) {
            return Ok(value.clone());
        }
        let value = self.resolve_uncached(source).await?;
        self.resolved.insert(key, value.clone());
        Ok(value)
    }

    async fn resolve_uncached(
        &mut self,
        source: &anda_brain::product::RecordSource,
    ) -> Result<Option<MemorySource>, BoxError> {
        if source.product_operation.is_some() {
            if self.space.is_none()
                && let Some(host) = self.activity.client.embedded_host()
            {
                self.space = Some(host.space().await?);
            }
            if let Some(space) = &self.space
                && let Some(text) = space.product_correction_source(self.caller, source).await?
            {
                return Ok(Some(MemorySource {
                    kind: "correction".into(),
                    conversation: None,
                    index: None,
                    role: "user".into(),
                    text_truncated: false,
                    text: Some(text),
                    source: "memory_change".into(),
                }));
            }
            return Ok(None);
        }
        let (Some(native), Some(index), Some(digest)) = (
            source.formation_conversation,
            source.message_index,
            source.payload_digest.as_ref(),
        ) else {
            return Ok(None);
        };
        if !self.formations.contains_key(&native) {
            let rows: Vec<ActivityIndex> = self
                .activity
                .index
                .search_as(Query {
                    search: None,
                    filter: Some(Filter::And(vec![
                        Box::new(eq("native_id", Fv::Text(native.to_string()))),
                        Box::new(eq("user", Fv::Text(self.caller.to_string()))),
                    ])),
                    limit: Some(2),
                })
                .await?;
            let row = if rows.len() == 1 {
                self.activity
                    .journal
                    .read_cached_formation(&rows[0].journal_key)
                    .await?
            } else {
                None
            };
            self.formations.insert(native, row);
        }
        let Some(submission) = self.formations.get(&native).and_then(Option::as_ref) else {
            return Ok(None);
        };
        if submission.brain_conversation != Some(native) {
            return Ok(None);
        }
        let Some(provenance) = &submission.provenance else {
            return Ok(None);
        };
        if provenance.caller != self.caller.to_string() {
            return Ok(None);
        }
        let Some(reference) = provenance.source_messages.get(index) else {
            return Ok(None);
        };
        if reference.submitted_digest.as_ref() != Some(digest) {
            return Ok(None);
        }
        let id = submission.bot_conversation;
        if !self.conversations.contains_key(&id) {
            let conversation = match self.activity.conversations.get_conversation(id).await {
                Ok(value) if value.user == self.caller => Some(value),
                Ok(_) | Err(DBError::NotFound { .. }) => None,
                Err(error) => return Err(error.into()),
            };
            self.conversations.insert(id, conversation);
        }
        let Some(conversation) = self.conversations.get(&id).and_then(Option::as_ref) else {
            return Ok(None);
        };
        let Ok(original_index) = reference.index.parse::<usize>() else {
            return Ok(None);
        };
        let Some(original) = conversation.messages.get(original_index) else {
            return Ok(None);
        };
        let (original_digest, text, truncated) = match self.messages.entry((id, original_index)) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let digest = anda_cognitive_nexus::content_digest(original)?;
                let text = serde_json::from_value::<anda_core::Message>(original.clone())
                    .ok()
                    .and_then(|message| message.text());
                let truncated = text
                    .as_ref()
                    .is_some_and(|text| text.chars().nth(4096).is_some());
                entry.insert((
                    digest,
                    text.map(|text| text.chars().take(4096).collect()),
                    truncated,
                ))
            }
        };
        if *original_digest != reference.content_digest {
            return Ok(None);
        }
        Ok(Some(MemorySource {
            kind: "conversation".into(),
            conversation: Some(id.to_string()),
            index: Some(reference.index.clone()),
            role: reference.role.clone(),
            text: text.clone(),
            text_truncated: *truncated,
            source: provenance.source.clone(),
        }))
    }
}

/// The index's chronological page key.
fn activity_order(user: &str, submitted_at: u64, journal_key: &str) -> String {
    format!("{user}/{submitted_at:020}/{journal_key}")
}

impl ActivityStore {
    pub async fn connect(
        db: Arc<AndaDB>,
        conversations: Conversations,
        journal: Journal,
        client: Client,
    ) -> Result<Self, BoxError> {
        let mut schema = ActivityIndex::schema()?;
        schema.with_version(2);
        let index = db
            .open_or_create_collection(
                schema,
                CollectionConfig {
                    name: "bot_memory_activity_v1".into(),
                    description: "Rebuildable memory processing index".into(),
                },
                async |collection| {
                    collection.create_btree_index_nx(&["user"]).await?;
                    collection.create_btree_index_nx(&["conversation"]).await?;
                    collection.create_btree_index_nx(&["journal_key"]).await?;
                    collection.create_btree_index_nx(&["native_id"]).await?;
                    collection.create_btree_index_nx(&["order"]).await?;
                    Ok::<(), DBError>(())
                },
            )
            .await?;
        Ok(Self {
            index,
            conversations,
            journal,
            client,
            reconciliation: Default::default(),
            initialized: Default::default(),
        })
    }

    async fn index_submission_with_existing(
        &self,
        key: &str,
        existing: Option<ActivityIndex>,
        row: &FormationSubmission,
    ) -> Result<bool, BoxError> {
        let native_id = row
            .brain_conversation
            .map(|id| id.to_string())
            .unwrap_or_default();
        let terminal = Some(match row.state {
            FormationState::Completed | FormationState::Suppressed => true,
            FormationState::Failed => row.brain_conversation.is_some(),
            _ => false,
        });
        // Ownership was verified when the row was first indexed; afterwards
        // only Brain's native id, terminal transition, a resubmission or a
        // legacy row without its order/terminal key changes it.
        if existing.as_ref().is_some_and(|old| {
            old.native_id == native_id
                && old.submitted_at == row.submitted_at
                && old.terminal == terminal
                && old.order.as_deref()
                    == Some(activity_order(&old.user, row.submitted_at, key).as_str())
        }) {
            return Ok(true);
        }
        let user = if let Some(old) = &existing {
            old.user.clone()
        } else {
            let conversation = match self
                .conversations
                .get_conversation(row.bot_conversation)
                .await
            {
                Ok(conversation) => conversation,
                Err(DBError::NotFound { .. }) => return Ok(false),
                Err(error) => return Err(error.into()),
            };
            if row
                .provenance
                .as_ref()
                .is_some_and(|p| p.caller != conversation.user.to_string())
            {
                return Err("Formation ownership mismatch".into());
            }
            conversation.user.to_string()
        };
        self.index_activity(
            existing,
            ActivityIndex {
                user,
                conversation: row.bot_conversation,
                journal_key: key.into(),
                submitted_at: row.submitted_at,
                native_id,
                terminal,
                ..Default::default()
            },
        )
        .await?;
        Ok(true)
    }

    async fn indexed(&self, key: &str) -> Result<Option<ActivityIndex>, BoxError> {
        let existing: Vec<ActivityIndex> = self
            .index
            .search_as(Query {
                search: None,
                filter: Some(eq("journal_key", Fv::Text(key.into()))),
                limit: Some(1),
            })
            .await?;
        Ok(existing.into_iter().next())
    }

    async fn index_activity(
        &self,
        existing: Option<ActivityIndex>,
        mut row: ActivityIndex,
    ) -> Result<(), BoxError> {
        let order = activity_order(&row.user, row.submitted_at, &row.journal_key);
        row.order = Some(order.clone());
        if let Some(old) = existing {
            if old.native_id != row.native_id
                || old.order != row.order
                || old.user != row.user
                || old.terminal != row.terminal
            {
                let mut fields = BTreeMap::from([
                    ("native_id".into(), Fv::Text(row.native_id)),
                    ("submitted_at".into(), Fv::U64(row.submitted_at)),
                    ("user".into(), Fv::Text(row.user)),
                    ("conversation".into(), Fv::U64(row.conversation)),
                    ("order".into(), Fv::Text(order)),
                ]);
                if let Some(terminal) = row.terminal {
                    fields.insert("terminal".into(), Fv::Bool(terminal));
                }
                self.index.update(old._id, fields).await?;
            }
            return Ok(());
        }
        self.index.add_from(&row).await?;
        Ok(())
    }

    pub async fn run(&self, cancel: CancellationToken) {
        loop {
            let result = tokio::select! { _ = cancel.cancelled() => break, result = self.reconcile() => result };
            let delay = if let Err(error) = result {
                log::warn!("Memory activity reconciliation incomplete: {error}");
                60
            } else {
                5
            };
            tokio::select! { _ = cancel.cancelled() => break, _ = tokio::time::sleep(Duration::from_secs(delay)) => {} }
        }
    }

    /// Refresh new/changed and nonterminal submissions. The startup scan
    /// repairs the rebuildable index; rows already indexed skip the
    /// conversation read.
    pub async fn reconcile(&self) -> Result<(), BoxError> {
        use futures::StreamExt;
        let mut poll = self.reconciliation.lock().await;
        let startup_scan = !poll.is_scanned();
        let (keys, dirty) = match poll.keys(&self.journal, &["formation/", "recall/"]).await {
            Ok(res) => res,
            Err(error) => {
                self.initialized.store(false, Ordering::SeqCst);
                return Err(error);
            }
        };
        if !keys.is_empty() {
            self.initialized.store(false, Ordering::SeqCst);
        }
        // On the one-time startup scan, load existing index rows in one
        // concurrent pass instead of issuing one DB BTree query per history key.
        let mut preloaded: Option<HashMap<String, ActivityIndex>> =
            if startup_scan && !keys.is_empty() && !self.index.is_empty() {
                let ids = self.index.ids();
                let mut map = HashMap::with_capacity(ids.len());
                let loaded: Vec<_> = futures::stream::iter(ids)
                    .map(|id| self.index.get_as::<ActivityIndex>(id))
                    .buffered(16)
                    .collect()
                    .await;
                for row in loaded.into_iter().flatten() {
                    map.entry(row.journal_key.clone()).or_insert(row);
                }
                Some(map)
            } else {
                None
            };
        let mut first_error = None;
        for (index, key) in keys.iter().enumerate() {
            let is_dirty = dirty.contains(key);
            let preloaded_existing = preloaded.as_mut().map(|map| map.remove(key.as_str()));
            if !is_dirty && let Some(Some(old)) = &preloaded_existing {
                let settled = if key.starts_with("formation/") {
                    old.terminal == Some(true) && old.order.is_some()
                } else {
                    old.order.is_some()
                };
                if settled {
                    poll.finish(key, false);
                    continue;
                }
            }
            match self
                .reconcile_one_with_existing(key, is_dirty, preloaded_existing)
                .await
            {
                Ok(refresh) => poll.finish(key, refresh),
                Err(error) => {
                    first_error.get_or_insert_with(|| format!("{key}: {error}"));
                }
            }
            if (index + 1).is_multiple_of(20) {
                tokio::task::yield_now().await;
            }
        }
        self.initialized
            .store(first_error.is_none(), Ordering::SeqCst);
        match first_error {
            Some(error) => Err(error.into()),
            None => Ok(()),
        }
    }

    /// Indexes one journal entry; `true` when it needs another refresh.
    async fn reconcile_one_with_existing(
        &self,
        key: &str,
        dirty: bool,
        preloaded: Option<Option<ActivityIndex>>,
    ) -> Result<bool, BoxError> {
        let existing = match preloaded {
            Some(row) => row,
            None => self.indexed(key).await?,
        };
        if key.starts_with("formation/") {
            if !dirty
                && existing
                    .as_ref()
                    .is_some_and(|old| old.terminal == Some(true) && old.order.is_some())
            {
                return Ok(false);
            }
            let Some(mut row) = self.journal.read::<FormationSubmission>(key).await? else {
                return Ok(false);
            };
            let needs_refresh = |row: &FormationSubmission| {
                (row.brain_conversation.is_some() || row.receipt_ref.is_some())
                    && !matches!(
                        row.state,
                        FormationState::Completed
                            | FormationState::Failed
                            | FormationState::Suppressed
                    )
            };
            let refreshed = if needs_refresh(&row) {
                tokio::time::timeout(
                    Duration::from_secs(10),
                    self.journal.refresh_formation(&self.client, &mut row),
                )
                .await
                .map_err(|error| -> BoxError { error.into() })
                .and_then(|result| result)
            } else {
                Ok(())
            };
            // A status outage must not hide an already accepted source mapping.
            let conversation_exists = self
                .index_submission_with_existing(key, existing, &row)
                .await?;
            if row.state == FormationState::Completed
                && let (Some(receipt), Some(provenance)) = (&row.receipt_ref, &row.provenance)
                && let Err(error) = self
                    .journal
                    .acknowledge_session_receipt_if_present(
                        &provenance.caller,
                        &row.bot_conversation.to_string(),
                        receipt,
                    )
                    .await
            {
                log::debug!("formation {key}: settled receipt cleanup skipped: {error}");
            }
            if !conversation_exists {
                return Ok(false);
            }
            refreshed?;
            Ok(needs_refresh(&row))
        } else {
            // A delivery never changes once indexed with its order key, so
            // the startup scan skips its journal read.
            if existing.as_ref().is_some_and(|old| old.order.is_some()) {
                return Ok(false);
            }
            let Some(row) = self.journal.read::<super::RecallDelivery>(key).await? else {
                return Ok(false);
            };
            let Some(id) = row.bot_conversation else {
                return Ok(false);
            };
            let conversation = match self.conversations.get_conversation(id).await {
                Ok(conversation) => conversation,
                Err(DBError::NotFound { .. }) => return Ok(false),
                Err(error) => return Err(error.into()),
            };
            if conversation.user.to_string() != row.caller {
                return Ok(false);
            }
            self.index_activity(
                existing,
                ActivityIndex {
                    user: row.caller,
                    conversation: id,
                    journal_key: key.into(),
                    submitted_at: row.delivered_at,
                    ..Default::default()
                },
            )
            .await?;
            Ok(false)
        }
    }

    pub async fn page(
        &self,
        caller: Principal,
        query: ActivityQuery,
    ) -> Result<ActivityPage, BoxError> {
        let limit = query.limit.unwrap_or(20);
        if !(1..=50).contains(&limit) {
            return Err("invalid_request".into());
        }
        let conversation = query
            .conversation
            .as_ref()
            .map(|s| s.parse::<u64>())
            .transpose()
            .map_err(|_| "invalid_request")?;
        // Read each conversation once: a page often lists many of one's rows.
        let mut conversations = HashMap::new();
        if let Some(id) = conversation {
            let conv = self
                .conversations
                .get_conversation(id)
                .await
                .map_err(|_| "not_found")?;
            if conv.user != caller {
                return Err("not_found".into());
            }
            conversations.insert(id, Some(conv));
        }
        let user = caller.to_string();
        let cursor = match &query.cursor {
            Some(text) if text.len() <= 2048 => {
                let cursor: ActivityCursor =
                    serde_json::from_str(text).map_err(|_| "invalid_cursor")?;
                if cursor.user != user
                    || cursor.conversation != query.conversation
                    || cursor.version != 2
                    || cursor
                        .before
                        .as_ref()
                        .is_some_and(|before| !before.starts_with(&format!("{user}/")))
                {
                    return Err("invalid_cursor".into());
                }
                cursor
            }
            Some(_) => return Err("invalid_cursor".into()),
            None => {
                let upper = self.index.max_document_id();
                ActivityCursor {
                    user: user.clone(),
                    conversation: query.conversation.clone(),
                    upper,
                    before: None,
                    version: 2,
                }
            }
        };
        use futures::StreamExt;
        let prefix = format!("{user}/");
        let upper_bound = cursor
            .before
            .clone()
            .unwrap_or_else(|| format!("{prefix}~"));
        let rows: Vec<ActivityIndex> = if let Some(id) = conversation {
            let matching_ids = self
                .index
                .query_all_ids(eq("conversation", Fv::U64(id)))
                .await?;
            if matching_ids.len() <= 500 {
                // Direct fetch avoids scanning the caller's entire historical
                // `order` BTree when filtering to one conversation.
                let eligible: Vec<_> = matching_ids
                    .into_iter()
                    .filter(|doc_id| *doc_id <= cursor.upper)
                    .collect();
                let loaded: Vec<_> = futures::stream::iter(eligible)
                    .map(|doc_id| self.index.get_as::<ActivityIndex>(doc_id))
                    .buffered(16)
                    .collect()
                    .await;
                let mut filtered = Vec::with_capacity(loaded.len());
                for row in loaded {
                    let row = row?;
                    if row.order.as_deref().is_some_and(|order| {
                        order >= prefix.as_str() && order < upper_bound.as_str()
                    }) {
                        filtered.push(row);
                    }
                }
                filtered.sort_by(|a, b| b.order.cmp(&a.order).then_with(|| b._id.cmp(&a._id)));
                filtered.truncate(limit);
                filtered
            } else {
                let allowed: HashSet<_> = matching_ids.into_iter().collect();
                let mut ids = Vec::new();
                self.index
                    .get_btree_index(&["order"])?
                    .try_range_query_ids(
                        RangeQuery::And(vec![
                            Box::new(RangeQuery::Ge(Fv::Text(prefix.clone()))),
                            Box::new(RangeQuery::Lt(Fv::Text(upper_bound))),
                        ]),
                        true,
                        |matches| {
                            for id in matches.iter().rev() {
                                if *id <= cursor.upper && allowed.contains(id) {
                                    ids.push(*id);
                                    if ids.len() == limit {
                                        return false;
                                    }
                                }
                            }
                            true
                        },
                    )?;
                let loaded: Vec<_> = futures::stream::iter(ids)
                    .map(|id| self.index.get_as::<ActivityIndex>(id))
                    .buffered(16)
                    .collect()
                    .await;
                loaded.into_iter().collect::<Result<Vec<_>, _>>()?
            }
        } else {
            let mut ids = Vec::new();
            self.index
                .get_btree_index(&["order"])?
                .try_range_query_ids(
                    RangeQuery::And(vec![
                        Box::new(RangeQuery::Ge(Fv::Text(prefix.clone()))),
                        Box::new(RangeQuery::Lt(Fv::Text(upper_bound))),
                    ]),
                    true,
                    |matches| {
                        for id in matches.iter().rev() {
                            if *id <= cursor.upper {
                                ids.push(*id);
                                if ids.len() == limit {
                                    return false;
                                }
                            }
                        }
                        true
                    },
                )?;
            let loaded: Vec<_> = futures::stream::iter(ids)
                .map(|id| self.index.get_as::<ActivityIndex>(id))
                .buffered(16)
                .collect()
                .await;
            loaded.into_iter().collect::<Result<Vec<_>, _>>()?
        };
        let next_cursor = if rows.len() == limit {
            Some(serde_json::to_string(&ActivityCursor {
                before: rows.last().and_then(|row| row.order.clone()),
                ..cursor
            })?)
        } else {
            None
        };
        // Preload missing conversations and journal blobs concurrently while
        // preserving exact page order.
        let mut missing_convs = Vec::new();
        let mut seen_convs: HashSet<u64> = conversations.keys().copied().collect();
        for row in &rows {
            if seen_convs.insert(row.conversation) {
                missing_convs.push(row.conversation);
            }
        }
        let fetched_convs: Vec<_> = futures::stream::iter(missing_convs)
            .map(|id| async move {
                let conv = self
                    .conversations
                    .get_conversation(id)
                    .await
                    .ok()
                    .filter(|conv| conv.user == caller);
                (id, conv)
            })
            .buffered(8)
            .collect()
            .await;
        for (id, conv) in fetched_convs {
            conversations.insert(id, conv);
        }
        enum PageBlob {
            MissingConversation,
            Recall(Option<Box<super::RecallDelivery>>),
            Formation(Option<Arc<FormationSubmission>>),
        }
        let loaded_rows: Vec<(ActivityIndex, PageBlob)> = futures::stream::iter(rows)
            .map(|row| {
                let has_conv = conversations
                    .get(&row.conversation)
                    .is_some_and(Option::is_some);
                async move {
                    if !has_conv {
                        return Ok::<_, BoxError>((row, PageBlob::MissingConversation));
                    }
                    let blob = if row.journal_key.starts_with("recall/") {
                        PageBlob::Recall(
                            self.journal
                                .read::<super::RecallDelivery>(&row.journal_key)
                                .await?
                                .map(Box::new),
                        )
                    } else {
                        PageBlob::Formation(
                            self.journal.read_cached_formation(&row.journal_key).await?,
                        )
                    };
                    Ok((row, blob))
                }
            })
            .buffered(8)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()?;
        let mut items = Vec::new();
        let mut partial = !self.initialized.load(Ordering::SeqCst);
        let caller_str = caller.to_string();
        for (row, blob) in loaded_rows {
            // Neither index ownership nor its cached state is authoritative.
            let Some(conv) = conversations
                .get(&row.conversation)
                .and_then(Option::as_ref)
            else {
                partial = true;
                continue;
            };
            match blob {
                PageBlob::MissingConversation => {
                    partial = true;
                }
                PageBlob::Recall(Some(recall)) => {
                    if recall.caller == caller_str && recall.bot_conversation == Some(conv._id) {
                        items.push(MemoryActivity {
                            id: row.journal_key,
                            conversation: conv._id.to_string(),
                            state: if recall.failed {
                                "recall_failed"
                            } else {
                                "recalled"
                            }
                            .into(),
                            submitted_at: recall.delivered_at,
                            last_checked_at: Some(recall.delivered_at),
                            stale: false,
                            source_messages: vec![],
                            provenance_complete: false,
                        });
                    }
                }
                PageBlob::Recall(None) | PageBlob::Formation(None) => {
                    partial = true;
                }
                PageBlob::Formation(Some(submission)) => {
                    if submission.bot_conversation != conv._id
                        || submission
                            .provenance
                            .as_ref()
                            .is_some_and(|p| p.caller != caller_str)
                    {
                        partial = true;
                        continue;
                    }
                    let mut view = project(&row.journal_key, &submission);
                    if submission.state == FormationState::Pending
                        && submission.provenance.is_some()
                        && self.journal.submission_in_flight(&row.journal_key)
                    {
                        view.state = "submitting".into();
                    }
                    // A changed source is no longer a valid message-level receipt.
                    view.source_messages.retain(|source| {
                        source
                            .index
                            .parse::<usize>()
                            .ok()
                            .and_then(|i| conv.messages.get(i))
                            .and_then(|v| anda_cognitive_nexus::content_digest(v).ok())
                            .is_some_and(|digest| digest == source.content_digest)
                    });
                    if view.source_messages.len()
                        != submission
                            .provenance
                            .as_ref()
                            .map_or(0, |p| p.source_messages.len())
                    {
                        view.provenance_complete = false;
                    }
                    items.push(view);
                }
            }
        }
        Ok(ActivityPage {
            schema_version: 1,
            items,
            complete: next_cursor.is_none() && !partial,
            next_cursor,
            partial_reason: partial.then(|| "projection_incomplete".into()),
        })
    }
}

fn eq(field: &str, value: Fv) -> Filter {
    Filter::Field((field.into(), RangeQuery::Eq(value)))
}

fn project(key: &str, row: &FormationSubmission) -> MemoryActivity {
    let state = if row.provenance.is_none() {
        "legacy_unattributed"
    } else {
        match row.state {
            FormationState::Pending | FormationState::Unknown => "unknown",
            FormationState::Accepted => "accepted",
            FormationState::Suppressed => "suppressed",
            FormationState::Processing => "processing",
            FormationState::Completed => "completed",
            FormationState::Failed
                if row.brain_conversation.is_none()
                    && matches!(
                        row.failure_stage,
                        Some(FormationFailure::SubmissionRejected)
                    ) =>
            {
                "rejected"
            }
            FormationState::Failed => "failed",
        }
    };
    MemoryActivity {
        id: key.into(),
        conversation: row.bot_conversation.to_string(),
        state: state.into(),
        submitted_at: row.submitted_at,
        last_checked_at: row.updated_at,
        stale: !matches!(
            row.state,
            FormationState::Completed | FormationState::Failed | FormationState::Suppressed
        ) && row
            .updated_at
            .is_none_or(|t| anda_engine::unix_ms().saturating_sub(t) > 30_000),
        source_messages: row
            .provenance
            .as_ref()
            .map(|p| p.source_messages.clone())
            .unwrap_or_default(),
        provenance_complete: row.provenance.as_ref().is_some_and(|p| {
            p.version == 1 && p.input_digest.is_some() && !p.source_messages.is_empty()
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FormationProvenance, SourceMessageRef};
    use anda_engine::memory::{Conversation, ConversationRef};
    use serde_json::json;

    async fn fixture() -> (ActivityStore, Arc<AndaDB>, Principal, u64) {
        let db = crate::test_support::memory_db("memory_activity").await;
        let conversations = Conversations::connect(db.clone(), "conversations".into())
            .await
            .unwrap();
        let owner = crate::test_support::test_principal(75);
        let mut conv = Conversation {
            user: owner,
            ..Default::default()
        };
        conv.append_messages(vec![anda_core::Message {
            role: "user".into(),
            content: vec!["source preference".to_string().into()],
            ..Default::default()
        }]);
        let id = conversations
            .add_conversation(ConversationRef::from(&conv))
            .await
            .unwrap();
        let journal = Journal::new(db.object_store());
        let store = ActivityStore::connect(
            db.clone(),
            conversations,
            journal,
            Client::new("http://127.0.0.1:0".into(), None),
        )
        .await
        .unwrap();
        (store, db, owner, id)
    }

    fn submission(id: u64) -> FormationSubmission {
        FormationSubmission {
            bot_conversation: id,
            window_start: 0,
            window_end: 1,
            submitted_at: 1,
            observed_at: None,
            brain_conversation: None,
            state: FormationState::Unknown,
            error: None,
            provenance: None,
            updated_at: None,
            failure_stage: None,
            receipt_ref: None,
            attempt: 0,
        }
    }

    #[tokio::test]
    async fn failed_status_refresh_still_indexes_the_new_activity_mapping() {
        let (mut store, _db, _owner, id) = fixture().await;
        let base = crate::test_support::spawn_http_mock(
            axum::Router::new().fallback(|| async { axum::http::StatusCode::SERVICE_UNAVAILABLE }),
        )
        .await;
        store.client = Client::new(base, None);
        let key = format!("formation/{id}/0");
        let mut row = submission(id);
        row.brain_conversation = Some(42);
        row.state = FormationState::Accepted;
        store.journal.write(&key, &row).await.unwrap();

        assert!(store.reconcile().await.is_err());
        assert_eq!(store.indexed(&key).await.unwrap().unwrap().native_id, "42");
    }

    #[tokio::test]
    async fn memory_activity_rebuilds_legacy_rows_but_never_assigns_fact_receipts() {
        let (store, db, owner, id) = fixture().await;
        let key = format!("formation/{id}/0");
        // Original JSON lacks all new optional fields.
        store.journal.write(&key,&json!({"bot_conversation":id,"window_start":0,"window_end":1,"submitted_at":1,"brain_conversation":null,"state":"completed","error":null})).await.unwrap();
        store.reconcile().await.unwrap();
        let reconnected = ActivityStore::connect(
            db,
            store.conversations.clone(),
            store.journal.clone(),
            store.client.clone(),
        )
        .await
        .unwrap();
        let page = reconnected
            .page(owner, ActivityQuery::default())
            .await
            .unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].state, "legacy_unattributed");
        assert!(!page.items[0].provenance_complete);
        assert!(page.items[0].source_messages.is_empty());
        assert!(
            !page.complete,
            "a new process has not completed its reconciliation scan"
        );
    }

    #[tokio::test]
    async fn memory_activity_enforces_caller_cursor_and_live_source_ownership() {
        let (store, _, owner, id) = fixture().await;
        let other = crate::test_support::test_principal(76);
        store
            .journal
            .write(&format!("formation/{id}/0"), &submission(id))
            .await
            .unwrap();
        store.reconcile().await.unwrap();
        let page = store
            .page(
                owner,
                ActivityQuery {
                    limit: Some(1),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(page.next_cursor.is_some());
        assert!(
            store
                .page(
                    other,
                    ActivityQuery {
                        conversation: Some(id.to_string()),
                        ..Default::default()
                    }
                )
                .await
                .unwrap_err()
                .to_string()
                .contains("not_found")
        );
        assert!(
            store
                .page(
                    other,
                    ActivityQuery {
                        cursor: page.next_cursor,
                        ..Default::default()
                    }
                )
                .await
                .unwrap_err()
                .to_string()
                .contains("invalid_cursor")
        );
        store.conversations.delete_conversation(id).await.unwrap();
        assert!(
            store
                .page(owner, ActivityQuery::default())
                .await
                .unwrap()
                .items
                .is_empty()
        );
    }

    #[tokio::test]
    async fn memory_activity_checks_source_digest_and_keeps_unknown_submission_unsent() {
        let (store, _, owner, id) = fixture().await;
        let mut row = submission(id);
        row.provenance = Some(FormationProvenance {
            policy_revision: None,
            version: 1,
            caller: owner.to_string(),
            session: None,
            source_identity: None,
            source: "cli".into(),
            reply_target: None,
            thread: None,
            external_user: false,
            counterparty: Some(owner.to_string()),
            source_messages: vec![SourceMessageRef {
                conversation: id.to_string(),
                index: "0".into(),
                role: "user".into(),
                content_digest: "changed".into(),
                submitted_digest: None,
            }],
            input_digest: Some("input".into()),
        });
        store
            .journal
            .write(&format!("formation/{id}/0"), &row)
            .await
            .unwrap();
        // No native ID: reconciliation succeeds even though its HTTP client
        // cannot connect. There must be no submission or status request.
        store.reconcile().await.unwrap();
        let page = store.page(owner, ActivityQuery::default()).await.unwrap();
        assert_eq!(page.items[0].state, "unknown");
        assert!(page.items[0].source_messages.is_empty());
        assert!(!page.items[0].provenance_complete);
    }

    #[tokio::test]
    async fn activity_orders_rebuilt_and_retried_rows_by_time_with_stable_pages() {
        let (store, db, owner, id) = fixture().await;
        for (start, at) in [(0, 100), (2, 200), (10, 300)] {
            let mut row = submission(id);
            row.window_start = start;
            row.window_end = start + 2;
            row.submitted_at = at;
            row.state = FormationState::Completed;
            store
                .journal
                .write(&format!("formation/{id}/{start}"), &row)
                .await
                .unwrap();
        }
        store.reconcile().await.unwrap();
        let page = store.page(owner, ActivityQuery::default()).await.unwrap();
        assert_eq!(
            page.items
                .iter()
                .map(|row| row.submitted_at)
                .collect::<Vec<_>>(),
            vec![300, 200, 100]
        );
        let mut cursor = None;
        let mut times = Vec::new();
        loop {
            let page = store
                .page(
                    owner,
                    ActivityQuery {
                        limit: Some(1),
                        cursor,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            times.extend(page.items.into_iter().map(|row| row.submitted_at));
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(times, vec![300, 200, 100]);
        let key = format!("formation/{id}/0");
        let mut retried: FormationSubmission = store.journal.read(&key).await.unwrap().unwrap();
        retried.submitted_at = 400;
        store.journal.write(&key, &retried).await.unwrap();
        store.reconcile().await.unwrap();
        assert_eq!(
            store
                .page(owner, ActivityQuery::default())
                .await
                .unwrap()
                .items[0]
                .submitted_at,
            400
        );
        let reads = store.journal.read_count();
        let searches = store.index.stats().search_count;
        store.reconcile().await.unwrap();
        assert_eq!(
            store.journal.read_count(),
            reads,
            "idle tick must not reread completed history"
        );
        assert_eq!(store.index.stats().search_count, searches);
        assert!(
            store
                .journal
                .rejected_session_windows()
                .await
                .unwrap()
                .is_empty()
        );

        // Simulated daemon restart: a fresh ActivityStore with a fresh
        // JournalPoll (and a fresh Journal sharing the same ObjectStore) must
        // skip reading already-terminal `formation/*` entries from disk.
        let fresh_journal = Journal::new(store.journal.object_store());
        let restarted = ActivityStore::connect(
            db,
            store.conversations.clone(),
            fresh_journal.clone(),
            store.client.clone(),
        )
        .await
        .unwrap();
        restarted.reconcile().await.unwrap();
        assert_eq!(
            fresh_journal.read_count(),
            0,
            "startup reconciliation must skip already-terminal formation blobs"
        );
        assert!(
            fresh_journal
                .rejected_session_windows()
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            fresh_journal.read_count(),
            0,
            "rejected_session_windows must use marker index without reading settled blobs"
        );
    }

    #[tokio::test]
    async fn restart_picks_up_a_window_accepted_after_it_was_indexed() {
        let (store, db, owner, id) = fixture().await;
        let key = format!("formation/{id}/0");
        let mut row = submission(id);
        store.journal.write(&key, &row).await.unwrap();
        store.reconcile().await.unwrap();

        // Brain took the window, and the daemon stopped before the next scan.
        row.brain_conversation = Some(77);
        row.state = FormationState::Accepted;
        store.journal.write(&key, &row).await.unwrap();
        let restarted = ActivityStore::connect(
            db,
            store.conversations.clone(),
            Journal::new(store.journal.object_store()),
            store.client.clone(),
        )
        .await
        .unwrap();
        // The status request itself fails: this client has no Brain.
        let _ = restarted.reconcile().await;
        assert_eq!(
            restarted.indexed(&key).await.unwrap().unwrap().native_id,
            "77"
        );
        assert_eq!(
            restarted
                .page(owner, ActivityQuery::default())
                .await
                .unwrap()
                .items
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn source_resolution_reuses_reads_but_revalidates_each_request_and_digest() {
        let (store, _, owner, id) = fixture().await;
        let conversation = store.conversations.get_conversation(id).await.unwrap();
        let digest = anda_cognitive_nexus::content_digest(&conversation.messages[0]).unwrap();
        let mut row = submission(id);
        row.brain_conversation = Some(77);
        row.state = FormationState::Completed;
        row.provenance = Some(FormationProvenance {
            policy_revision: None,
            version: 1,
            caller: owner.to_string(),
            session: None,
            source_identity: None,
            source: "cli".into(),
            reply_target: None,
            thread: None,
            external_user: false,
            counterparty: Some(owner.to_string()),
            input_digest: Some("input".into()),
            source_messages: vec![SourceMessageRef {
                conversation: id.to_string(),
                index: "0".into(),
                role: "user".into(),
                content_digest: digest.clone(),
                submitted_digest: Some(digest.clone()),
            }],
        });
        store
            .journal
            .write(&format!("formation/{id}/0"), &row)
            .await
            .unwrap();
        store.reconcile().await.unwrap();
        let mut source = anda_brain::product::RecordSource {
            evidence_id: "E-1".into(),
            payload_digest: Some(digest),
            formation_conversation: Some(77),
            product_operation: None,
            message_index: Some(0),
            observed_at: None,
        };
        let reads = store.journal.read_count();
        let searches = store.index.stats().search_count;
        let mut resolver = store.source_resolver(owner);
        for index in 1..=20 {
            source.evidence_id = format!("E-{index}");
            assert!(resolver.resolve(&source).await.unwrap().is_some());
        }
        assert_eq!(store.journal.read_count() - reads, 1);
        assert_eq!(store.index.stats().search_count - searches, 1);
        assert_eq!(resolver.conversations.len(), 1);
        assert_eq!(resolver.messages.len(), 1);
        let mut tampered = source.clone();
        tampered.payload_digest = Some("wrong".into());
        assert!(resolver.resolve(&tampered).await.unwrap().is_none());
        let other = crate::test_support::test_principal(76);
        assert!(
            store
                .source_resolver(other)
                .resolve(&source)
                .await
                .unwrap()
                .is_none()
        );
        store.conversations.delete_conversation(id).await.unwrap();
        assert!(
            store
                .source_resolver(owner)
                .resolve(&source)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn activity_upgrades_existing_index_and_backfills_chronological_keys() {
        #[derive(Serialize, FieldTyped, AndaDBSchema)]
        struct LegacyIndex {
            _id: u64,
            user: String,
            conversation: u64,
            journal_key: String,
            submitted_at: u64,
            native_id: String,
        }
        let object_store: Arc<dyn object_store::ObjectStore> =
            Arc::new(object_store::memory::InMemory::new());
        let db =
            crate::test_support::db_on_object_store(object_store.clone(), "activity_upgrade").await;
        let conversations = Conversations::connect(db.clone(), "conversations".into())
            .await
            .unwrap();
        let owner = crate::test_support::test_principal(75);
        let conv = Conversation {
            user: owner,
            ..Default::default()
        };
        let id = conversations
            .add_conversation(ConversationRef::from(&conv))
            .await
            .unwrap();
        let legacy = db
            .open_or_create_collection(
                LegacyIndex::schema().unwrap(),
                CollectionConfig {
                    name: "bot_memory_activity_v1".into(),
                    description: "old activity index".into(),
                },
                async |_| Ok::<(), DBError>(()),
            )
            .await
            .unwrap();
        let key = format!("formation/{id}/0");
        let recall_key = "recall/legacy-delivery";
        let mut legacy_ids = Vec::new();
        for journal_key in [key.as_str(), recall_key] {
            let index_id = legacy
                .add_from(&LegacyIndex {
                    _id: 0,
                    user: owner.to_string(),
                    conversation: id,
                    journal_key: journal_key.into(),
                    submitted_at: 1,
                    native_id: String::new(),
                })
                .await
                .unwrap();
            legacy_ids.push((journal_key.to_string(), index_id));
        }
        let journal = Journal::new(db.object_store());
        let mut row = submission(id);
        row.state = FormationState::Completed;
        journal.write(&key, &row).await.unwrap();
        journal
            .record_recall(&crate::RecallDelivery {
                invocation: "legacy-delivery".into(),
                caller: owner.to_string(),
                bot_conversation: Some(id),
                bot_turn: None,
                tool_call: None,
                brain_conversation: None,
                receipt: None,
                delivered_at: 1,
                failed: false,
                usage: Default::default(),
                tools_usage: Default::default(),
                accounting_complete: false,
            })
            .await
            .unwrap();
        db.close().await.unwrap();
        for round in 0..3 {
            let db =
                crate::test_support::db_on_object_store(object_store.clone(), "activity_upgrade")
                    .await;
            let conversations = Conversations::connect(db.clone(), "conversations".into())
                .await
                .unwrap();
            let store = ActivityStore::connect(
                db.clone(),
                conversations,
                Journal::new(db.object_store()),
                Client::new("http://127.0.0.1:0".into(), None),
            )
            .await
            .unwrap();
            store.reconcile().await.unwrap();
            // Once indexed with its order and terminal flags, neither a
            // delivery nor a settled formation window is reread on restart.
            assert_eq!(store.journal.read_count(), if round == 0 { 2 } else { 0 });
            let page = store.page(owner, ActivityQuery::default()).await.unwrap();
            assert_eq!(page.items.len(), 2);
            assert!(page.items.iter().any(|item| item.id == key));
            assert!(page.items.iter().any(|item| item.id == recall_key));
            assert_eq!(store.index.len(), 2);
            for (journal_key, index_id) in &legacy_ids {
                let row = store.indexed(journal_key).await.unwrap().unwrap();
                assert_eq!(row._id, *index_id);
                assert_eq!(
                    row.order,
                    Some(activity_order(&owner.to_string(), 1, journal_key))
                );
            }
            assert_eq!(store.index.schema().version(), 2);
            db.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn reconcile_drops_deleted_conversations_instead_of_stalling_forever() {
        let (store, _db, owner, id) = fixture().await;
        let mut row = submission(id);
        row.state = FormationState::Completed;
        store
            .journal
            .write(&format!("formation/{id}/0"), &row)
            .await
            .unwrap();
        store
            .journal
            .record_recall(&crate::RecallDelivery {
                invocation: "deleted-conv-recall".into(),
                caller: owner.to_string(),
                bot_conversation: Some(id),
                bot_turn: None,
                tool_call: None,
                brain_conversation: None,
                receipt: None,
                delivered_at: 10,
                failed: false,
                usage: Default::default(),
                tools_usage: Default::default(),
                accounting_complete: false,
            })
            .await
            .unwrap();
        // Delete the conversation before reconciliation ever runs.
        store.conversations.delete_conversation(id).await.unwrap();
        store.reconcile().await.unwrap();
        let page = store.page(owner, ActivityQuery::default()).await.unwrap();
        assert!(page.items.is_empty());
        assert!(page.complete, "reconciliation must finish cleanly");
        assert!(page.partial_reason.is_none());
        let reads = store.journal.read_count();
        store.reconcile().await.unwrap();
        assert_eq!(store.journal.read_count(), reads);
    }

    #[tokio::test]
    async fn conversation_filtered_page_and_terminal_formation_cache_work_and_invalidate() {
        let (store, _, owner, id) = fixture().await;
        let conversation = store.conversations.get_conversation(id).await.unwrap();
        let digest = anda_cognitive_nexus::content_digest(&conversation.messages[0]).unwrap();
        for (start, at, native) in [(0, 100, 71), (1, 200, 72), (2, 300, 73)] {
            let mut row = submission(id);
            row.window_start = start;
            row.window_end = start + 1;
            row.submitted_at = at;
            row.brain_conversation = Some(native);
            row.state = FormationState::Completed;
            row.provenance = Some(FormationProvenance {
                policy_revision: None,
                version: 1,
                caller: owner.to_string(),
                session: None,
                source_identity: None,
                source: "cli".into(),
                reply_target: None,
                thread: None,
                external_user: false,
                counterparty: Some(owner.to_string()),
                input_digest: Some("input".into()),
                source_messages: vec![SourceMessageRef {
                    conversation: id.to_string(),
                    index: "0".into(),
                    role: "user".into(),
                    content_digest: digest.clone(),
                    submitted_digest: Some(digest.clone()),
                }],
            });
            store
                .journal
                .write(&format!("formation/{id}/{start}"), &row)
                .await
                .unwrap();
        }
        store.reconcile().await.unwrap();
        let mut cursor = None;
        let mut times = Vec::new();
        loop {
            let page = store
                .page(
                    owner,
                    ActivityQuery {
                        conversation: Some(id.to_string()),
                        limit: Some(2),
                        cursor,
                    },
                )
                .await
                .unwrap();
            times.extend(page.items.into_iter().map(|item| item.submitted_at));
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(times, vec![300, 200, 100]);

        // Repeat SourceResolver calls reuse the bounded terminal formation
        // cache across requests, and a subsequent write invalidates it.
        let source = anda_brain::product::RecordSource {
            evidence_id: "E-1".into(),
            payload_digest: Some(digest),
            formation_conversation: Some(71),
            product_operation: None,
            message_index: Some(0),
            observed_at: None,
        };
        assert!(
            store
                .source_resolver(owner)
                .resolve(&source)
                .await
                .unwrap()
                .is_some()
        );
        let reads = store.journal.read_count();
        assert!(
            store
                .source_resolver(owner)
                .resolve(&source)
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(
            store.journal.read_count(),
            reads,
            "second request must serve immutable terminal formation from cache"
        );
        let mut updated: FormationSubmission = store
            .journal
            .read(&format!("formation/{id}/0"))
            .await
            .unwrap()
            .unwrap();
        updated.submitted_at = 999;
        store
            .journal
            .write(&format!("formation/{id}/0"), &updated)
            .await
            .unwrap();
        let reads_after_write = store.journal.read_count();
        assert!(
            store
                .source_resolver(owner)
                .resolve(&source)
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(
            store.journal.read_count(),
            reads_after_write + 1,
            "write must invalidate cached formation entry"
        );
    }
}
