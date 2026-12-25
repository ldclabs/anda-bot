use crate::util::tool_effect::effect_by_args;
use crate::util::tool_response::ToolResponse as Response;
use anda_core::{
    BoxError, ContentPart, Document, FunctionDefinition, Json, Message, Principal, RequestMeta,
    Resource, StateFeatures, Tool, ToolEffect, ToolGroupInfo, ToolOutput, ToolPresentation, Usage,
};
use anda_db::{collection::Collection, database::AndaDB, schema::Fv};
use anda_engine::{
    context::BaseCtx,
    grapheme_safe_cutoff,
    memory::{Conversation, ConversationStatus, Conversations},
    rfc3339_datetime,
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use super::plan::PLAN_KEY;
use crate::util::request_meta::{keys, request_meta_extra_as};

/// Key of [`ContextUsage`] in a conversation's `extra` and in the
/// `GetConversation` and `GetConversationDelta` results.
pub const CONTEXT_USAGE_KEY: &str = "context_usage";

/// The context the conversation's latest model request filled. A
/// conversation's `usage` sums every request, recall runs included, so it says
/// what the conversation consumed, not how full the context is.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct ContextUsage {
    /// Input and output tokens of the latest model request.
    pub tokens: u64,
    /// The model's context window; 0 when it is not configured.
    pub window: u64,
}

impl ContextUsage {
    pub fn of(conversation: &Conversation) -> Option<Self> {
        let value = conversation.extra.as_ref()?.get(CONTEXT_USAGE_KEY)?;
        serde_json::from_value(value.clone()).ok()
    }

    pub fn save(self, conversation: &mut Conversation) {
        let value = json!(self);
        match &mut conversation.extra {
            Some(Value::Object(extra)) => {
                extra.insert(CONTEXT_USAGE_KEY.to_string(), value);
            }
            extra @ None => *extra = Some(json!({ CONTEXT_USAGE_KEY: value })),
            Some(_) => {}
        }
    }
}

/// Arguments for "conversation_api" tool
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type")]
pub enum ConversationsToolArgs {
    /// Get the source-bound conversation state from request metadata
    GetSourceState {},
    /// List the state of all conversations associated with sources.
    ListSourceState {},
    /// Delete the state of a source-bound conversation without deleting conversation records.
    DeleteSourceState {
        /// The source key to delete
        source: String,
    },
    /// Get a conversation by ID
    GetConversation {
        /// The ID of the conversation to get
        _id: u64,
        /// The first message to return, counted from 0
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset: Option<usize>,
        /// The most messages to return; all remaining ones by default
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    /// For clients that poll a conversation; not in the model's schema.
    GetConversationDelta {
        /// The ID of the conversation to get
        _id: u64,
        /// The messages offset for the conversation delta
        #[serde(default)]
        messages_offset: usize,
        /// The artifacts offset for the conversation delta
        #[serde(default)]
        artifacts_offset: usize,
    },
    /// For clients that load many conversations; not in the model's schema.
    BatchGetConversations {
        /// The IDs of the conversations to get
        ids: Vec<u64>,
    },
    /// List previous conversations
    ListPrevConversations {
        /// The cursor for pagination
        cursor: Option<String>,
        /// The limit for pagination, default to 10
        limit: Option<usize>,
    },
    /// Search conversations
    SearchConversations {
        /// The query string to search
        query: String,
        /// The max number of conversations to return, default to 10
        limit: Option<usize>,
    },
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SourceState {
    #[serde(rename = "c", alias = "conv_id")]
    pub conv_id: u64,
    #[serde(default, rename = "s", alias = "status")]
    pub status: ConversationStatus,
    #[serde(default, rename = "t", alias = "timestamp")]
    pub timestamp: u64,
    /// Owner of the bound conversation, so ownership checks need not load it.
    /// States saved by earlier releases lack it until the startup scan
    /// records it; until then they belong to nobody.
    #[serde(default, rename = "u", skip_serializing_if = "Option::is_none")]
    pub user: Option<Principal>,
    /// Set by a bare `/new`: the previous conversation stays for ancestor
    /// links, while the next message starts a standalone conversation with its
    /// own memory policy instead of continuing or inheriting from it.
    #[serde(
        default,
        rename = "f",
        alias = "fresh",
        skip_serializing_if = "is_false"
    )]
    pub fresh: bool,
}

impl SourceState {
    pub fn owned_by(&self, caller: &Principal) -> bool {
        self.user.as_ref() == Some(caller)
    }
}

/// What the startup scan read for a source's conversation, applied only while
/// the source still holds the binding it observed.
pub struct SourceStateRepair {
    pub observed: SourceState,
    pub status: ConversationStatus,
    pub user: Principal,
}

/// Source bindings kept at most; the least recently rebound are dropped
/// first. Every IM thread and CLI workspace is a source, so the map would
/// otherwise grow for the daemon's lifetime, and it is saved whole.
const MAX_SOURCE_STATES: usize = 1024;
const TOOL_AFFINITY_EXTENSION: &str = "tool_affinity_v1";
/// Half-life for contextual tool affinity scores (14 days).
const TOOL_AFFINITY_HALF_LIFE_MS: f64 = 14.0 * 24.0 * 3600.0 * 1000.0;
const TOOL_AFFINITY_MIN_SCORE: f64 = 0.01;
const MAX_AFFINITY_BUCKETS: usize = 64;
const MAX_AFFINITY_TOOLS_PER_BUCKET: usize = 64;

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ToolAffinityEntry {
    pub score: f64,
    pub updated_at_ms: u64,
}

impl ToolAffinityEntry {
    pub fn decayed(&self, now_ms: u64) -> f64 {
        if !self.score.is_finite() || self.score <= 0.0 {
            return 0.0;
        }
        let elapsed_ms = now_ms.saturating_sub(self.updated_at_ms) as f64;
        if elapsed_ms <= 0.0 {
            self.score
        } else {
            self.score * 0.5_f64.powf(elapsed_ms / TOOL_AFFINITY_HALF_LIFE_MS)
        }
    }
}

type ToolAffinityMap = HashMap<String, HashMap<String, ToolAffinityEntry>>;

fn prune_source_states(states: &mut HashMap<String, SourceState>) {
    while states.len() > MAX_SOURCE_STATES {
        let Some(oldest) = states
            .iter()
            .min_by_key(|(_, state)| state.timestamp)
            .map(|(source, _)| source.clone())
        else {
            break;
        };
        states.remove(&oldest);
    }
}

fn prune_tool_affinity(affinity: &mut ToolAffinityMap, now_ms: u64) {
    for entries in affinity.values_mut() {
        entries.retain(|_, entry| entry.decayed(now_ms) >= TOOL_AFFINITY_MIN_SCORE);
        if entries.len() > MAX_AFFINITY_TOOLS_PER_BUCKET {
            let mut ranked: Vec<(String, f64)> = entries
                .iter()
                .map(|(tool, entry)| (tool.clone(), entry.decayed(now_ms)))
                .collect();
            ranked.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let keep: HashSet<String> = ranked
                .into_iter()
                .take(MAX_AFFINITY_TOOLS_PER_BUCKET)
                .map(|(tool, _)| tool)
                .collect();
            entries.retain(|tool, _| keep.contains(tool));
        }
    }
    affinity.retain(|_, entries| !entries.is_empty());
    while affinity.len() > MAX_AFFINITY_BUCKETS {
        let Some(oldest_bucket) = affinity
            .iter()
            .min_by_key(|(_, entries)| {
                entries
                    .values()
                    .map(|entry| entry.updated_at_ms)
                    .max()
                    .unwrap_or(0)
            })
            .map(|(bucket, _)| bucket.clone())
        else {
            break;
        };
        affinity.remove(&oldest_bucket);
    }
}

#[derive(Serialize)]
pub struct SourceStateDisplay {
    pub conv_id: u64,
    pub status: ConversationStatus,
    pub timestamp: String,
}

impl From<SourceState> for SourceStateDisplay {
    fn from(state: SourceState) -> Self {
        Self {
            conv_id: state.conv_id,
            status: state.status,
            timestamp: rfc3339_datetime(state.timestamp).unwrap_or_default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RequestState {
    pub workspace: String,
    pub source: String,
    pub source_key: String,
    pub source_state: SourceState,
    pub conversation: u64,
}

/// Marks a context whose tool calls come from an agent rather than a client,
/// which gets display-friendly and memory-policy-filtered results.
#[derive(Debug, Clone)]
pub struct AgentCaller;

/// A tool for conversation API
pub struct ConversationsTool {
    pub events: Arc<super::app_protocol::AppEvents>,
    memory_host: Option<crate::brain::Host>,
    pub conversations: Conversations,
    // The collection `conversations` wraps. anda_engine keeps its own handle
    // private, so this second handle — the same cached `Arc` AndaDB hands out
    // for the name — is how the tool reaches the collection-level extension
    // slots it persists its state in, and the document count for the status
    // report.
    store: Arc<Collection>,
    default_workspace: String,
    tools_usage: RwLock<HashMap<String, Usage>>,
    tool_affinity: RwLock<ToolAffinityMap>,
    source_conversation: RwLock<HashMap<String, SourceState>>,
    // Serializes extension persistence so concurrent updates cannot save
    // snapshots out of order: a stale snapshot written last would win on the
    // next daemon start.
    extension_save_lock: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for ConversationsTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConversationsTool")
            .field("default_workspace", &self.default_workspace)
            .finish_non_exhaustive()
    }
}

impl ConversationsTool {
    pub const NAME: &'static str = "conversations_api";

    /// Opens the named conversations collection and creates the tool over it.
    pub async fn connect(
        db: Arc<AndaDB>,
        name: String,
        default_workspace: String,
    ) -> Result<Self, BoxError> {
        let conversations =
            super::conversation_index::connect_conversations(db.clone(), name.clone()).await?;
        // The collection is registered already, so this returns the very
        // handle `conversations` holds rather than a second instance.
        let store = db.open_collection(name, async |_| Ok(())).await?;
        Ok(Self {
            events: Arc::new(super::app_protocol::AppEvents::default()),
            memory_host: None,
            conversations,
            store,
            default_workspace,
            tools_usage: RwLock::new(HashMap::new()),
            tool_affinity: RwLock::new(HashMap::new()),
            source_conversation: RwLock::new(HashMap::new()),
            extension_save_lock: tokio::sync::Mutex::new(()),
        })
    }

    pub fn with_memory_host(mut self, host: crate::brain::Host) -> Self {
        self.memory_host = Some(host);
        self
    }

    pub(crate) async fn may_reuse_memory(
        &self,
        conversation: &Conversation,
    ) -> Result<bool, BoxError> {
        let space = self.memory_space().await?;
        memory_reusable(space.as_deref(), conversation)
    }

    pub(crate) async fn filter_memory_sources(
        &self,
        conversations: Vec<Conversation>,
    ) -> Result<Vec<Conversation>, BoxError> {
        let space = self.memory_space().await?;
        let mut visible = Vec::with_capacity(conversations.len());
        for conversation in conversations {
            if memory_reusable(space.as_deref(), &conversation)? {
                visible.push(conversation)
            }
        }
        Ok(visible)
    }

    /// The Space whose source controls decide memory reuse, when a memory
    /// host is attached.
    async fn memory_space(&self) -> Result<Option<Arc<anda_brain::space::Space>>, BoxError> {
        match &self.memory_host {
            Some(host) => Ok(Some(
                host.state
                    .load_space(crate::config::ANDA_BOT_SPACE_ID, true)
                    .await?,
            )),
            None => Ok(None),
        }
    }

    /// Number of stored conversations.
    pub fn conversations_len(&self) -> usize {
        self.store.len()
    }

    pub fn get_source_state(&self, source: &str) -> Option<SourceState> {
        self.source_conversation.read().get(source).cloned()
    }

    pub fn source_conversations(&self) -> HashMap<String, SourceState> {
        self.source_conversation.read().clone()
    }

    pub fn state_from_meta(&self, meta: &RequestMeta) -> RequestState {
        let (workspace, source) = match (
            request_meta_extra_as::<String>(meta, keys::WORKSPACE),
            request_meta_extra_as::<String>(meta, keys::SOURCE),
        ) {
            (Some(workspace), Some(source)) => (workspace, source),
            (Some(workspace), None) => (workspace.clone(), format!("cli:{workspace}")),
            (None, Some(source)) => {
                let workspace = if let Some(v) = source.strip_prefix("cli:") {
                    v.to_string()
                } else {
                    self.default_workspace.clone()
                };
                (workspace, source)
            }
            (None, None) => {
                let workspace = self.default_workspace.clone();
                let source = format!("cli:{workspace}");
                (workspace, source)
            }
        };

        let reply_target = request_meta_extra_as::<String>(meta, keys::REPLY_TARGET);
        let thread = request_meta_extra_as::<String>(meta, keys::THREAD);
        let source_key =
            source_conversation_key(&source, reply_target.as_deref(), thread.as_deref());
        let source_state = self.get_source_state(&source_key).unwrap_or_default();
        let conversation = request_meta_extra_as::<u64>(meta, keys::CONVERSATION)
            .filter(|conv_id| *conv_id > 0)
            .unwrap_or(source_state.conv_id);
        RequestState {
            workspace,
            source,
            source_key,
            source_state,
            conversation,
        }
    }

    pub async fn update_source_state(
        &self,
        source: String,
        state: SourceState,
    ) -> Result<(), BoxError> {
        let user = state.user;
        let _guard = self.extension_save_lock.lock().await;
        let fv = {
            let mut map = self.source_conversation.write();
            map.insert(source, state);
            prune_source_states(&mut map);
            Fv::serialized(&*map, None)
        }?;
        self.store
            .save_extension("source_conversation".to_string(), fv)
            .await?;
        if let Some(user) = user {
            self.events.changed(&user.to_string());
        }
        Ok(())
    }

    /// Records `conversation`'s status in the sources bound to it, so clients
    /// can show a channel's state without loading its conversation.
    pub async fn sync_source_status(&self, conversation: &Conversation) -> Result<(), BoxError> {
        let stale = |state: &SourceState| {
            state.conv_id == conversation._id && state.status != conversation.status
        };
        // Most saves keep the status; they need no save lock.
        if self.source_conversation.read().values().any(stale) {
            self.update_source_states(|_, state| {
                if !stale(state) {
                    return false;
                }
                state.status = conversation.status.clone();
                true
            })
            .await?;
        }
        Ok(())
    }

    /// Applies what the startup scan read: the owner of states saved before
    /// owners were recorded, and statuses recorded before they were kept in
    /// sync. A source rebound, or a status recorded, since the scan read it
    /// is newer and kept.
    pub async fn repair_source_states(
        &self,
        repairs: HashMap<String, SourceStateRepair>,
    ) -> Result<(), BoxError> {
        if repairs.is_empty() {
            return Ok(());
        }
        let changed = self
            .update_source_states(|source, state| {
                let Some(repair) = repairs.get(source) else {
                    return false;
                };
                if state.conv_id != repair.observed.conv_id {
                    return false;
                }
                let mut changed = false;
                if state.user.is_none() {
                    state.user = Some(repair.user);
                    changed = true;
                }
                if state.status == repair.observed.status && state.status != repair.status {
                    state.status = repair.status.clone();
                    changed = true;
                }
                changed
            })
            .await?;
        if changed {
            let users: HashSet<_> = repairs.values().map(|repair| repair.user).collect();
            for user in users {
                self.events.changed(&user.to_string());
            }
        }
        Ok(())
    }

    /// Runs `update` over every source binding and saves them once if it
    /// changed any. Returns whether it did.
    async fn update_source_states(
        &self,
        mut update: impl FnMut(&str, &mut SourceState) -> bool,
    ) -> Result<bool, BoxError> {
        let _guard = self.extension_save_lock.lock().await;
        let fv = {
            let mut map = self.source_conversation.write();
            let mut changed = false;
            for (source, state) in map.iter_mut() {
                changed |= update(source, state);
            }
            if !changed {
                return Ok(false);
            }
            Fv::serialized(&*map, None)?
        };
        self.store
            .save_extension("source_conversation".to_string(), fv)
            .await?;
        Ok(true)
    }

    pub async fn delete_source_state(
        &self,
        source: &str,
        caller: &Principal,
    ) -> Result<Option<SourceState>, BoxError> {
        let _guard = self.extension_save_lock.lock().await;
        let (removed, fv) = {
            let mut map = self.source_conversation.write();
            match map.get(source) {
                None => return Ok(None),
                Some(state) if !state.owned_by(caller) => {
                    return Err("permission denied".into());
                }
                Some(_) => {}
            }
            (map.remove(source), Fv::serialized(&*map, None)?)
        };
        self.store
            .save_extension("source_conversation".to_string(), fv)
            .await?;
        self.events.changed(&caller.to_string());
        Ok(removed)
    }

    fn caller_source_states(&self, caller: &Principal) -> HashMap<String, SourceState> {
        self.source_conversation
            .read()
            .iter()
            .filter(|(_, state)| state.owned_by(caller))
            .map(|(source, state)| (source.clone(), state.clone()))
            .collect()
    }

    /// Fails unless `caller` owns `conversation` and, when an agent asks,
    /// memory policy lets it be reused.
    async fn check_readable(
        &self,
        conversation: &Conversation,
        caller: &Principal,
        is_agent: bool,
    ) -> Result<(), BoxError> {
        if &conversation.user != caller {
            return Err("permission denied".into());
        }
        if is_agent && !self.may_reuse_memory(conversation).await? {
            return Err("This conversation is excluded from automatic memory reuse.".into());
        }
        Ok(())
    }

    /// Agents get the conversations memory policy lets them reuse, as pruned
    /// documents; clients get the records as stored.
    async fn render_conversations(
        &self,
        conversations: Vec<Conversation>,
        is_agent: bool,
    ) -> Result<Value, BoxError> {
        if !is_agent {
            return Ok(json!(conversations));
        }
        let docs = self
            .filter_memory_sources(conversations)
            .await?
            .into_iter()
            .map(Document::from)
            .collect::<Vec<_>>();
        Ok(json!(docs))
    }

    pub fn tools_usage(&self) -> HashMap<String, Usage> {
        self.tools_usage.read().clone()
    }

    /// Context bucket for decayed Top-N tool preloading so coding workspaces,
    /// IM channels, and unattended automations do not pollute one another.
    /// Returns `None` for untrusted external IM users so they neither read nor
    /// write owner affinity buckets.
    pub fn tool_affinity_bucket(&self, meta: &RequestMeta) -> Option<String> {
        if request_meta_extra_as::<bool>(meta, keys::EXTERNAL_USER).unwrap_or(false) {
            return None;
        }
        if request_meta_extra_as::<u64>(meta, keys::MCP_TRIGGER_ID).is_some() {
            return request_meta_extra_as::<String>(meta, keys::MCP_TRIGGER_SERVER_ID)
                .filter(|id| !id.is_empty())
                .map(|id| format!("mcp:{id}"));
        }
        if request_meta_extra_as::<u64>(meta, keys::CRON_JOB_ID).is_some() {
            return Some("automation".to_string());
        }
        if request_meta_extra_as::<String>(meta, keys::REPLY_TARGET)
            .is_some_and(|target| !target.trim().is_empty())
        {
            let source = request_meta_extra_as::<String>(meta, keys::SOURCE)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "default".to_string());
            return Some(format!("im:{source}"));
        }
        // A CLI source can carry the project path without a workspace field.
        let workspace = self.state_from_meta(meta).workspace;
        Some(format!("workspace:{workspace}"))
    }

    /// Selects up to `limit` recently frequent tools for the request's context
    /// bucket (excluding already-loaded/ineligible tools). Returns the chosen
    /// names in deterministic alphabetical order to keep prompt prefixes stable.
    pub fn select_top_tools(
        &self,
        meta: &RequestMeta,
        available_tools: &[String],
        excluded_tools: &[String],
        limit: usize,
        now_ms: u64,
    ) -> Vec<String> {
        if limit == 0 || available_tools.is_empty() {
            return Vec::new();
        }
        let excluded: HashSet<&str> = excluded_tools.iter().map(String::as_str).collect();
        let mut selected: Vec<_> = self
            .ranked_tools(meta, now_ms)
            .into_iter()
            // Engine accounts by lowercase name, including SA_ callables.
            .filter_map(|tool| {
                available_tools
                    .iter()
                    .find(|s| s.eq_ignore_ascii_case(&tool))
            })
            .filter(|tool| !excluded.contains(tool.as_str()))
            .take(limit)
            .cloned()
            .collect();
        selected.sort_unstable();
        selected
    }

    /// At most 64 names. Lifetime usage also counts external and restricted
    /// requests and has no routing or expiry information, so never fall back to it.
    pub(super) fn ranked_tools(&self, meta: &RequestMeta, now_ms: u64) -> Vec<String> {
        let Some(bucket) = self.tool_affinity_bucket(meta) else {
            return Vec::new();
        };
        let affinity = self.tool_affinity.read();
        let Some(entries) = affinity.get(&bucket) else {
            return Vec::new();
        };
        let mut ranked: Vec<_> = entries
            .iter()
            .filter_map(|(tool, entry)| {
                let score = entry.decayed(now_ms);
                (score >= TOOL_AFFINITY_MIN_SCORE).then_some((tool, score))
            })
            .collect();
        ranked.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        ranked.into_iter().map(|(tool, _)| tool.clone()).collect()
    }

    /// Accumulates lifetime tool usage and, when `bucket` is given, updates
    /// that context bucket's time-decayed tool affinity (+1.0 per distinct tool
    /// used in the flush so a single `code_exec` loop cannot monopolize Top-N).
    pub async fn accumulate_tool_usage_for_bucket(
        &self,
        bucket: Option<&str>,
        tools_usage_delta: HashMap<String, Usage>,
        now_ms: u64,
    ) -> Result<(), BoxError> {
        if tools_usage_delta.is_empty() {
            return Ok(());
        }

        let active_tools: Vec<String> = tools_usage_delta
            .iter()
            .filter(|(_, usage)| usage.requests > 0)
            .map(|(tool, _)| tool.clone())
            .collect();

        let _guard = self.extension_save_lock.lock().await;
        let tools_usage = {
            let mut tools_usage = self.tools_usage.write();
            for (tool, usage) in tools_usage_delta {
                tools_usage.entry(tool).or_default().accumulate(&usage);
            }
            Fv::serialized(&*tools_usage, None)
        }?;
        self.store
            .save_extension("tools_usage".to_string(), tools_usage)
            .await?;

        if let Some(bucket) = bucket
            && !active_tools.is_empty()
        {
            let affinity_fv = {
                let mut affinity = self.tool_affinity.write();
                let entries = affinity.entry(bucket.to_string()).or_default();
                for tool in active_tools {
                    let entry = entries.entry(tool).or_default();
                    let next = entry.decayed(now_ms) + 1.0;
                    entry.score = next;
                    entry.updated_at_ms = now_ms;
                }
                prune_tool_affinity(&mut affinity, now_ms);
                Fv::serialized(&*affinity, None)
            }?;
            self.store
                .save_extension(TOOL_AFFINITY_EXTENSION.to_string(), affinity_fv)
                .await?;
        }
        Ok(())
    }
}

/// Whether memory policy and, when there is one, the memory Space's source
/// controls let `conversation` be reused.
fn memory_reusable(
    space: Option<&anda_brain::space::Space>,
    conversation: &Conversation,
) -> Result<bool, BoxError> {
    if !crate::engine::MemoryPolicy::from_conversation(conversation)?.may_write() {
        return Ok(false);
    }
    let Some(space) = space else {
        return Ok(true);
    };
    let session = conversation.thread.as_ref().map(ToString::to_string);
    let mut source = crate::brain::product::source_identity(
        &conversation.user.to_string(),
        conversation._id,
        session.as_deref(),
    );
    if let Some(parents) = conversation
        .extra
        .as_ref()
        .and_then(|value| value.get("memory_source_parents"))
    {
        source.parents.extend(Vec::<String>::deserialize(parents)?);
        source.parents.sort();
        source.parents.dedup();
    }
    Ok(space.product_source_allowed(&source))
}

/// What the session runner records in a conversation's `extra` about the
/// work in progress: the context in use and the turn plan.
struct LiveState {
    context: Option<ContextUsage>,
    plan: Option<Value>,
}

impl LiveState {
    fn of(conversation: &Conversation) -> Self {
        Self {
            context: ContextUsage::of(conversation),
            plan: conversation
                .extra
                .as_ref()
                .and_then(|extra| extra.get(PLAN_KEY))
                .cloned(),
        }
    }

    /// Lifts the state to the top level, beside `usage`, where a client
    /// polling deltas finds it.
    fn lift(self, mut result: Value) -> Value {
        if let Some(result) = result.as_object_mut() {
            if let Some(context) = self.context {
                result.insert(CONTEXT_USAGE_KEY.to_string(), json!(context));
            }
            if let Some(plan) = self.plan {
                result.insert(PLAN_KEY.to_string(), plan);
            }
        }
        result
    }
}

fn ok(result: Value) -> ToolOutput<Response> {
    ToolOutput::new(Response::Ok {
        result,
        next_cursor: None,
    })
}

const MAX_AGENT_VIEW_BYTES: usize = 32 * 1024;
const MAX_EXCERPT_BYTES: usize = 240;
const MAX_LISTED_MESSAGE_BYTES: usize = 4 * 1024;
const MAX_LISTED_TOOL_BYTES: usize = 512;

fn message_body_text(value: &Value, max_tool_bytes: usize) -> String {
    let Ok(message) = Message::deserialize(value) else {
        return value.to_string();
    };
    let clip = |v: &Value| {
        let text = match v {
            Value::String(s) => s.clone(),
            other => ToolPresentation::from_output(other)
                .map(|view| view.text)
                .unwrap_or_else(|| other.to_string()),
        };
        if text.len() > max_tool_bytes {
            let cut = grapheme_safe_cutoff(&text, max_tool_bytes);
            format!("{}... ({} bytes)", &text[..cut], text.len())
        } else {
            text
        }
    };
    message
        .content
        .iter()
        .filter_map(|part| match part {
            ContentPart::Text { text } => Some(text.trim().to_string()),
            ContentPart::Reasoning { .. } => None,
            ContentPart::ToolCall { name, args, .. } => {
                Some(format!("[call {name}] {}", clip(args)))
            }
            ContentPart::ToolOutput { name, output, .. } => {
                Some(format!("[output of {name}] {}", clip(output)))
            }
            ContentPart::FileData { file_uri, .. } if file_uri.starts_with("data:") => {
                Some("[file]".to_string())
            }
            ContentPart::FileData { file_uri, .. } => Some(format!("[file {file_uri}]")),
            ContentPart::InlineData { mime_type, .. } => Some(format!("[inline {mime_type}]")),
            ContentPart::Action { name, payload, .. } => {
                Some(format!("[action {name}] {}", clip(payload)))
            }
            ContentPart::Any(v) => Some(clip(v)),
        })
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn message_excerpt(value: &Value) -> Option<Value> {
    let role = value.get("role")?.as_str()?;
    let flat = message_body_text(value, MAX_EXCERPT_BYTES)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let excerpt = if flat.len() > MAX_EXCERPT_BYTES {
        let cut = grapheme_safe_cutoff(&flat, MAX_EXCERPT_BYTES);
        format!("{}...", &flat[..cut])
    } else {
        flat
    };
    Some(json!({ "role": role, "excerpt": excerpt }))
}

fn query_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty() && !matches!(s.as_str(), "and" | "or" | "not"))
        .collect();
    if terms.is_empty() && !query.trim().is_empty() {
        terms.push(query.trim().to_lowercase());
    }
    terms.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    terms.dedup();
    terms
}

fn find_query_matches(messages: &[Value], terms: &[String]) -> Vec<Value> {
    if terms.is_empty() {
        return Vec::new();
    }
    let mut found: Vec<(usize, usize, Value)> = messages
        .iter()
        .enumerate()
        .filter_map(|(index, msg)| {
            let text = message_body_text(msg, usize::MAX);
            let lower = text.to_lowercase();
            let mut hit_count = 0usize;
            let mut first_pos = None;
            for term in terms {
                if let Some(pos) = lower.find(term.as_str()) {
                    hit_count += 1;
                    if first_pos.is_none() {
                        first_pos = Some((pos, term.len()));
                    }
                }
            }
            let (pos, len) = first_pos?;
            let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
            let preview = if flat.len() <= MAX_EXCERPT_BYTES {
                flat
            } else {
                let half = MAX_EXCERPT_BYTES / 2;
                let mut start = pos.min(text.len()).saturating_sub(half);
                while start > 0 && !text.is_char_boundary(start) {
                    start -= 1;
                }
                let mut end = (pos + len + half).min(text.len());
                while end < text.len() && !text.is_char_boundary(end) {
                    end += 1;
                }
                text[start..end]
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            let role = msg["role"].as_str().unwrap_or("unknown");
            Some((
                hit_count,
                index,
                json!({ "message": index, "role": role, "text": preview }),
            ))
        })
        .collect();
    found.sort_by_key(|(hits, idx, _)| (std::cmp::Reverse(*hits), *idx));
    found.truncate(3);
    found.sort_by_key(|(_, idx, _)| *idx);
    found.into_iter().map(|(_, _, row)| row).collect()
}

fn present_agent_summaries(
    conversations: &[Conversation],
    next_cursor: Option<&str>,
    query: Option<&str>,
) -> ToolPresentation {
    let terms = query.map(query_terms).unwrap_or_default();
    let summaries: Vec<Value> = conversations
        .iter()
        .map(|conv| {
            let mut obj = Map::new();
            obj.insert("_id".into(), json!(conv._id));
            obj.insert("status".into(), json!(conv.status));
            if let Some(label) = &conv.label {
                obj.insert("label".into(), json!(label));
            }
            obj.insert("created_at".into(), json!(conv.created_at));
            obj.insert("updated_at".into(), json!(conv.updated_at));
            obj.insert("messages_count".into(), json!(conv.messages.len()));
            if !conv.resources.is_empty() {
                obj.insert("resources_count".into(), json!(conv.resources.len()));
            }
            if !conv.artifacts.is_empty() {
                obj.insert("artifacts_count".into(), json!(conv.artifacts.len()));
            }
            if let Some(first) = conv.messages.first().and_then(message_excerpt) {
                obj.insert("first_message".into(), first);
            }
            let matches = find_query_matches(&conv.messages, &terms);
            if !matches.is_empty() {
                obj.insert("matches".into(), Value::Array(matches));
            } else if conv.messages.len() > 1
                && let Some(last) = conv.messages.last().and_then(message_excerpt)
            {
                obj.insert("last_message".into(), last);
            }
            Value::Object(obj)
        })
        .collect();
    let mut payload = Map::new();
    payload.insert("conversations".into(), Value::Array(summaries));
    if let Some(cursor) = next_cursor {
        payload.insert("next_cursor".into(), json!(cursor));
    }
    let mut text = serde_json::to_string(&payload).unwrap_or_default();
    for fields in [
        &["first_message", "last_message", "label"][..],
        &["matches"],
    ] {
        if text.len() <= MAX_AGENT_VIEW_BYTES {
            break;
        }
        if let Some(Value::Array(rows)) = payload.get_mut("conversations") {
            for row in rows.iter_mut().filter_map(Value::as_object_mut) {
                row.retain(|key, _| !fields.contains(&key.as_str()));
            }
        }
        payload.insert("excerpts_omitted".into(), Value::Bool(true));
        text = serde_json::to_string(&payload).unwrap_or_default();
    }
    ToolPresentation {
        text,
        media: Vec::new(),
    }
}

fn present_agent_page(
    conversation: &Conversation,
    offset: usize,
    total_messages: usize,
) -> ToolPresentation {
    let budget = MAX_AGENT_VIEW_BYTES - 1024;
    let format_entry = |msg: &Value, number: usize, body: String| {
        let role = msg["role"].as_str().unwrap_or("unknown");
        let time = msg["timestamp"]
            .as_u64()
            .and_then(rfc3339_datetime)
            .map(|t| format!(" {t}"))
            .unwrap_or_default();
        format!("#{number} {role}{time}:\n{body}\n")
    };
    let (body_text, shown) = if let [msg] = conversation.messages.as_slice() {
        (
            format_entry(msg, offset, message_body_text(msg, usize::MAX)),
            1,
        )
    } else {
        let mut acc = String::new();
        let mut count = 0usize;
        for (i, msg) in conversation.messages.iter().enumerate() {
            let number = offset + i;
            let mut body = message_body_text(msg, MAX_LISTED_TOOL_BYTES);
            if body.len() > MAX_LISTED_MESSAGE_BYTES {
                body.truncate(grapheme_safe_cutoff(&body, MAX_LISTED_MESSAGE_BYTES));
                body.push_str(&format!(
                    "\n[message cut; read it alone with offset={number}, limit=1]"
                ));
            }
            let entry = format_entry(msg, number, body);
            if count > 0 && acc.len() + entry.len() > budget {
                break;
            }
            acc.push_str(&entry);
            count += 1;
        }
        (acc, count)
    };
    let end = offset + shown;
    let mut text = format!(
        "[conversation {} | {} | {shown} of {total_messages} messages]\n{body_text}",
        conversation._id, conversation.status
    );
    if end < total_messages {
        text.push_str(&format!("[more messages; pass offset={end}]"));
    }
    if text.len() > MAX_AGENT_VIEW_BYTES {
        let suffix = "\n[message truncated]";
        let cut = grapheme_safe_cutoff(&text, MAX_AGENT_VIEW_BYTES.saturating_sub(suffix.len()));
        text.truncate(cut);
        text.push_str(suffix);
    }
    ToolPresentation {
        text,
        media: Vec::new(),
    }
}

/// The engine's summary of conversations, without those that memory policy
/// left out of `documents`. The model reads this; scripts get the documents.
#[cfg(test)]
fn permitted_rows(view: Option<ToolPresentation>, documents: &Value) -> Option<ToolPresentation> {
    let mut view = view?;
    let permitted: HashSet<u64> = documents
        .as_array()?
        .iter()
        .filter_map(|document| document["metadata"]["_id"].as_u64())
        .collect();
    let mut summary: Value = serde_json::from_str(&view.text).ok()?;
    summary["conversations"].as_array_mut()?.retain(|row| {
        row["_id"]
            .as_u64()
            .is_some_and(|id| permitted.contains(&id))
    });
    view.text = summary.to_string();
    Some(view)
}

fn conversations_tool_parameters() -> Value {
    use crate::util::json_schema::{enum_prop, opt_int, opt_str, strict_object};
    strict_object([
        (
            "type",
            enum_prop(
                &[
                    "GetSourceState",
                    "ListSourceState",
                    "DeleteSourceState",
                    "GetConversation",
                    "ListPrevConversations",
                    "SearchConversations",
                ],
                "Conversation operation to perform. Prefer ListSourceState to inspect all source-bound conversation states and discover conv_id values, DeleteSourceState to remove a source binding without deleting conversations, GetConversation to read a conversation by _id page by page, and SearchConversations to locate history by keyword when the _id is unknown.",
            ),
        ),
        (
            "source",
            opt_str(
                "Source key to delete. Only for DeleteSourceState; use a key returned by ListSourceState.",
            ),
        ),
        (
            "_id",
            opt_int(
                "Conversation ID to load. Use the conv_id returned by GetSourceState or ListSourceState. For GetConversation, _id = 0 resolves to the caller's latest conversation.",
            ),
        ),
        (
            "offset",
            opt_int(
                "Only for GetConversation. First message to read, counted from 0: the `message` number of a search match, or the offset the previous page names. Null starts at the beginning.",
            ),
        ),
        (
            "cursor",
            opt_str(
                "Pagination cursor from a previous ListPrevConversations response. Omit for the first page.",
            ),
        ),
        (
            "limit",
            opt_int(
                "For ListPrevConversations and SearchConversations, the most conversations to return (default 10). For GetConversation, the most messages to read (default: as many as fit in a page); 1 gives one long message the whole page.",
            ),
        ),
        (
            "query",
            opt_str(
                "Keyword, phrase, participant, or topic to search in historical conversations. Required for SearchConversations when the conversation _id is unknown.",
            ),
        ),
    ])
}

pub(super) fn workspace_data_tool_group() -> ToolGroupInfo {
    ToolGroupInfo {
        id: "workspace_data".to_string(),
        title: "Conversations, Resources & Bookmarks".to_string(),
        description: "Search past conversations, download stored attachment resources, and manage saved message bookmarks.".to_string(),
        instructions: Some(
            "Use `conversations_api` to search or read earlier conversations, `resources_api` (`DownloadResource`) to save an attachment's bytes to a workspace file for local processing, and `bookmarks_api` to list or organize saved messages.".to_string(),
        ),
    }
}

impl Tool<BaseCtx> for ConversationsTool {
    type Args = ConversationsToolArgs;
    type Output = Response;

    fn name(&self) -> String {
        Self::NAME.to_string()
    }

    fn description(&self) -> String {
        concat!(
            "Read the caller's conversation state and conversation history. ",
            "Use ListSourceState to inspect all tracked conversation sources and discover each source's current conversation _id. ",
            "Use GetConversation to read one conversation, a page at a time, when you already have its _id. ",
            "Use DeleteSourceState to remove a source binding without deleting conversation records. ",
            "Use SearchConversations to find earlier conversations by keyword, topic, or phrase when the _id is unknown. ",
            "Each result shows its matching messages; pass a match's `message` number as offset to GetConversation to read on from there."
        ).to_string()
    }

    fn definition(&self) -> FunctionDefinition {
        FunctionDefinition {
            name: self.name(),
            description: self.description(),
            parameters: conversations_tool_parameters(),
            strict: Some(true),
        }
    }

    fn effect(&self, args: &Json) -> ToolEffect {
        effect_by_args(args, |args: &ConversationsToolArgs| {
            !matches!(args, ConversationsToolArgs::DeleteSourceState { .. })
        })
    }

    fn group(&self) -> Option<ToolGroupInfo> {
        Some(workspace_data_tool_group())
    }

    async fn init(&self, _ctx: BaseCtx) -> Result<(), BoxError> {
        let mut source_conversation: HashMap<String, SourceState> = self
            .store
            .get_extension_as("source_conversation")
            .unwrap_or_default();
        prune_source_states(&mut source_conversation);
        *self.source_conversation.write() = source_conversation;

        *self.tools_usage.write() = self
            .store
            .get_extension_as("tools_usage")
            .unwrap_or_default();

        let mut tool_affinity: ToolAffinityMap = self
            .store
            .get_extension_as(TOOL_AFFINITY_EXTENSION)
            .unwrap_or_default();
        prune_tool_affinity(&mut tool_affinity, anda_engine::unix_ms());
        *self.tool_affinity.write() = tool_affinity;
        Ok(())
    }

    async fn call(
        &self,
        ctx: BaseCtx,
        args: Self::Args,
        _resources: Vec<Resource>,
    ) -> Result<ToolOutput<Self::Output>, BoxError> {
        let is_agent = ctx.get_state::<AgentCaller>().is_some();
        if is_agent && super::is_external_user(&ctx) {
            return Err("conversations_api is unavailable to external IM users".into());
        }
        let caller = ctx.caller();
        match args {
            ConversationsToolArgs::GetSourceState {} => {
                let mut state = self.state_from_meta(ctx.meta()).source_state;
                if !state.owned_by(caller) {
                    state = SourceState::default();
                }
                Ok(ok(if is_agent {
                    json!(SourceStateDisplay::from(state))
                } else {
                    json!(state)
                }))
            }
            ConversationsToolArgs::ListSourceState {} => {
                let states = self.caller_source_states(caller);
                Ok(ok(if is_agent {
                    json!(
                        states
                            .into_iter()
                            .map(|(source, state)| (source, SourceStateDisplay::from(state)))
                            .collect::<HashMap<_, _>>()
                    )
                } else {
                    json!(states)
                }))
            }
            ConversationsToolArgs::DeleteSourceState { source } => {
                let source = source.trim();
                if source.is_empty() {
                    return Err("source is required".into());
                }

                let removed = self.delete_source_state(source, caller).await?;
                let deleted = removed.is_some();
                let state = if is_agent {
                    json!(removed.map(SourceStateDisplay::from))
                } else {
                    json!(removed)
                };
                Ok(ok(json!({
                    "source": source,
                    "deleted": deleted,
                    "state": state,
                })))
            }
            ConversationsToolArgs::GetConversation { _id, offset, limit } => {
                // `_id == 0` means "the caller's latest conversation" — the
                // globally latest document may belong to another manager and
                // would make this stably fail with "permission denied".
                let mut conversation = if _id == 0 {
                    let (conversations, _) = self
                        .conversations
                        .list_conversations_by_user(caller, None, Some(1))
                        .await?;
                    conversations
                        .into_iter()
                        .next()
                        .ok_or("no conversations found")?
                } else {
                    self.conversations.get_conversation(_id).await?
                };
                self.check_readable(&conversation, caller, is_agent).await?;

                let total_messages = conversation.messages.len();
                let offset = offset.unwrap_or(0).min(total_messages);
                conversation.messages.drain(..offset);
                if let Some(limit) = limit {
                    conversation.messages.truncate(limit.max(1));
                }
                if !is_agent {
                    return Ok(ok(LiveState::of(&conversation).lift(json!(conversation))));
                }
                let model_output = Some(present_agent_page(&conversation, offset, total_messages));
                Ok(ToolOutput {
                    model_output,
                    ..ok(json!(Document::from(conversation)))
                })
            }
            ConversationsToolArgs::GetConversationDelta {
                _id,
                messages_offset,
                artifacts_offset,
            } => {
                let conversation = self.conversations.get_conversation(_id).await?;
                self.check_readable(&conversation, caller, is_agent).await?;

                let live = LiveState::of(&conversation);
                Ok(ok(live.lift(json!(
                    conversation.into_delta(messages_offset, artifacts_offset)
                ))))
            }
            ConversationsToolArgs::BatchGetConversations { ids } => {
                let conversations = self
                    .conversations
                    .batch_get_conversations(caller, ids)
                    .await?;
                Ok(ok(self
                    .render_conversations(conversations, is_agent)
                    .await?))
            }
            ConversationsToolArgs::ListPrevConversations { cursor, limit } => {
                let limit = limit.unwrap_or(10).max(1);
                let (conversations, next_cursor) = self
                    .conversations
                    .list_conversations_by_user(caller, cursor, Some(limit))
                    .await?;
                if !is_agent {
                    return Ok(ToolOutput::new(Response::Ok {
                        result: json!(conversations),
                        next_cursor,
                    }));
                }
                let permitted = self.filter_memory_sources(conversations).await?;
                let model_output = Some(present_agent_summaries(
                    &permitted,
                    next_cursor.as_deref(),
                    None,
                ));
                let docs: Vec<Document> = permitted.into_iter().map(Document::from).collect();
                Ok(ToolOutput {
                    model_output,
                    ..ToolOutput::new(Response::Ok {
                        result: json!(docs),
                        next_cursor,
                    })
                })
            }
            ConversationsToolArgs::SearchConversations { query, limit } => {
                let limit = limit.unwrap_or(10).max(1);
                let conversations = self
                    .conversations
                    .search_conversations(caller, query.clone(), Some(limit))
                    .await?;
                if !is_agent {
                    return Ok(ok(json!(conversations)));
                }
                let permitted = self.filter_memory_sources(conversations).await?;
                let model_output = Some(present_agent_summaries(&permitted, None, Some(&query)));
                let docs: Vec<Document> = permitted.into_iter().map(Document::from).collect();
                Ok(ToolOutput {
                    model_output,
                    ..ok(json!(docs))
                })
            }
        }
    }
}

pub fn source_conversation_key(
    source: &str,
    reply_target: Option<&str>,
    thread: Option<&str>,
) -> String {
    match reply_target {
        Some(reply_target) => format!(
            "{source}:reply_target:{reply_target}:thread:{}",
            thread.unwrap_or_default()
        ),
        None => source.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::json_schema::assert_openai_strict_parameters;

    fn get_conversation(_id: u64) -> ConversationsToolArgs {
        ConversationsToolArgs::GetConversation {
            _id,
            offset: None,
            limit: None,
        }
    }

    #[test]
    fn conversations_api_schema_is_openai_strict() {
        assert_openai_strict_parameters(&conversations_tool_parameters());
    }

    #[test]
    fn conversation_tool_args_parse_tagged_variants() {
        let args: ConversationsToolArgs = serde_json::from_value(json!({
            "type": "GetSourceState",
            "source": null,
            "_id": null,
            "offset": null,
            "cursor": null,
            "limit": null,
            "query": null,
        }))
        .expect("source state variant should parse");

        assert_eq!(args, ConversationsToolArgs::GetSourceState {});

        let args: ConversationsToolArgs = serde_json::from_value(json!({
            "type": "DeleteSourceState",
            "source": "browser:chrome:123",
        }))
        .expect("delete source state variant should parse");

        assert_eq!(
            args,
            ConversationsToolArgs::DeleteSourceState {
                source: "browser:chrome:123".to_string(),
            }
        );

        let args: ConversationsToolArgs = serde_json::from_value(json!({
            "type": "GetConversationDelta",
            "_id": 42,
            "messages_offset": 3,
            "artifacts_offset": 5,
        }))
        .expect("tagged variant should parse");

        assert_eq!(
            args,
            ConversationsToolArgs::GetConversationDelta {
                _id: 42,
                messages_offset: 3,
                artifacts_offset: 5,
            }
        );
    }

    #[test]
    fn conversation_tool_args_default_optional_list_fields() {
        let args: ConversationsToolArgs = serde_json::from_value(json!({
            "type": "ListPrevConversations",
        }))
        .expect("missing optional list fields should parse");

        assert_eq!(
            args,
            ConversationsToolArgs::ListPrevConversations {
                cursor: None,
                limit: None,
            }
        );
    }

    #[test]
    fn conversation_tool_args_reject_missing_required_variant_fields() {
        let err = serde_json::from_value::<ConversationsToolArgs>(json!({
            "type": "SearchConversations",
        }))
        .expect_err("search query is required");

        assert!(err.to_string().contains("query"));

        let err = serde_json::from_value::<ConversationsToolArgs>(json!({
            "type": "DeleteSourceState",
        }))
        .expect_err("delete source state requires a source key");

        assert!(err.to_string().contains("source"));
    }

    #[test]
    fn source_conversation_key_is_route_aware_for_channels() {
        assert_eq!(
            source_conversation_key("cli:/tmp/app", None, None),
            "cli:/tmp/app"
        );
        assert_eq!(
            source_conversation_key("telegram", Some("chat-1"), None),
            "telegram:reply_target:chat-1:thread:"
        );
        assert_ne!(
            source_conversation_key("telegram", Some("chat-1"), Some("thread-a")),
            source_conversation_key("telegram", Some("chat-1"), Some("thread-b"))
        );
    }

    use anda_core::Principal;
    use anda_engine::{
        engine::EngineBuilder,
        memory::{Conversation, ConversationRef},
    };

    async fn test_tool() -> ConversationsTool {
        let db = crate::test_support::memory_db("conversations").await;
        ConversationsTool::connect(
            db,
            "conversations".to_string(),
            "/tmp/default-ws".to_string(),
        )
        .await
        .unwrap()
    }

    fn meta_with_extra(entries: &[(&str, Value)]) -> RequestMeta {
        let mut extra = serde_json::Map::new();
        for (key, value) in entries {
            extra.insert((*key).to_string(), value.clone());
        }
        RequestMeta {
            extra,
            ..Default::default()
        }
    }

    fn ok_result(output: ToolOutput<Response>) -> Value {
        match output.output {
            Response::Ok { result, .. } => result,
            other => panic!("expected ok response, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn state_from_meta_resolves_workspace_and_source() {
        let tool = test_tool().await;

        let state = tool.state_from_meta(&meta_with_extra(&[
            ("workspace", json!("/tmp/ws")),
            ("source", json!("telegram")),
            ("reply_target", json!("chat-1")),
            ("thread", json!("topic-2")),
            ("conversation", json!(7)),
        ]));
        assert_eq!(state.workspace, "/tmp/ws");
        assert_eq!(state.source, "telegram");
        assert_eq!(
            state.source_key,
            "telegram:reply_target:chat-1:thread:topic-2"
        );
        assert_eq!(state.conversation, 7);

        let state = tool.state_from_meta(&meta_with_extra(&[("workspace", json!("/tmp/ws"))]));
        assert_eq!(state.source, "cli:/tmp/ws");

        let state = tool.state_from_meta(&meta_with_extra(&[("source", json!("cli:/tmp/other"))]));
        assert_eq!(state.workspace, "/tmp/other");

        let state = tool.state_from_meta(&meta_with_extra(&[("source", json!("discord"))]));
        assert_eq!(state.workspace, "/tmp/default-ws");
        assert_eq!(state.source, "discord");

        let state = tool.state_from_meta(&RequestMeta::default());
        assert_eq!(state.workspace, "/tmp/default-ws");
        assert_eq!(state.source, "cli:/tmp/default-ws");
        assert_eq!(state.conversation, 0);
    }

    #[tokio::test]
    async fn source_state_round_trips_through_extension_storage() {
        let tool = test_tool().await;
        let ctx = EngineBuilder::new().mock_ctx().base;
        let conversation = Conversation {
            user: *ctx.caller(),
            ..Default::default()
        };
        let id = tool
            .conversations
            .add_conversation(ConversationRef::from(&conversation))
            .await
            .unwrap();

        tool.update_source_state(
            "telegram".to_string(),
            SourceState {
                conv_id: id,
                status: ConversationStatus::Working,
                timestamp: 1_750_000_000_000,
                user: Some(*ctx.caller()),
                fresh: false,
            },
        )
        .await
        .unwrap();

        assert_eq!(tool.get_source_state("telegram").unwrap().conv_id, id);
        assert_eq!(tool.source_conversations().len(), 1);

        // `fresh: false` is omitted from serialized JSON so persisted states stay compact
        // and legacy states without `f` default to `fresh: false`.
        let compact = serde_json::to_value(tool.get_source_state("telegram").unwrap()).unwrap();
        assert!(compact.get("f").is_none());
        let legacy: SourceState = serde_json::from_value(compact).unwrap();
        assert!(!legacy.fresh);
        let fresh_json = serde_json::to_value(SourceState {
            conv_id: id,
            fresh: true,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(fresh_json["f"], true);
        let decoded_fresh: SourceState = serde_json::from_value(fresh_json).unwrap();
        assert!(decoded_fresh.fresh);

        // init() reloads the persisted map after the in-memory copy is lost.
        tool.source_conversation.write().clear();
        tool.init(ctx.clone()).await.unwrap();
        assert_eq!(tool.get_source_state("telegram").unwrap().conv_id, id);

        let removed = tool
            .delete_source_state("telegram", ctx.caller())
            .await
            .unwrap();
        assert_eq!(removed.map(|state| state.conv_id), Some(id));
        assert!(
            tool.delete_source_state("telegram", ctx.caller())
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn source_states_record_owners_and_stay_bounded() {
        let tool = test_tool().await;
        let ctx = EngineBuilder::new().mock_ctx().base;
        // Owner-bound states answer ownership without loading a conversation.
        for (source, user) in [
            ("mine", *ctx.caller()),
            ("theirs", Principal::management_canister()),
        ] {
            tool.update_source_state(
                source.into(),
                SourceState {
                    conv_id: 7,
                    user: Some(user),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        }
        let states = tool.caller_source_states(ctx.caller());
        assert!(states.contains_key("mine"));
        assert!(!states.contains_key("theirs"));
        let theirs = tool.get_source_state("theirs").unwrap();
        assert!(!theirs.owned_by(ctx.caller()));

        let mut states = (0..MAX_SOURCE_STATES as u64 + 2)
            .map(|i| {
                (
                    format!("source-{i}"),
                    SourceState {
                        conv_id: i,
                        timestamp: i,
                        ..Default::default()
                    },
                )
            })
            .collect::<HashMap<_, _>>();
        prune_source_states(&mut states);
        assert_eq!(states.len(), MAX_SOURCE_STATES);
        assert!(!states.contains_key("source-0"));
        assert!(!states.contains_key("source-1"));
        assert!(states.contains_key("source-2"));
    }

    #[tokio::test]
    async fn source_statuses_follow_their_conversation() {
        let tool = test_tool().await;
        for (source, conv_id) in [("a", 7), ("b", 7), ("c", 8)] {
            tool.update_source_state(
                source.into(),
                SourceState {
                    conv_id,
                    status: ConversationStatus::Submitted,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        }
        // The startup scan reads the bindings before a turn records a status.
        let observed_a = tool.get_source_state("a").unwrap();
        let observed_c = tool.get_source_state("c").unwrap();

        let conversation = Conversation {
            _id: 7,
            status: ConversationStatus::Idle,
            ..Default::default()
        };
        tool.sync_source_status(&conversation).await.unwrap();
        let status = |source| tool.get_source_state(source).unwrap().status;
        assert_eq!(status("a"), ConversationStatus::Idle);
        assert_eq!(status("b"), ConversationStatus::Idle);
        assert_eq!(status("c"), ConversationStatus::Submitted);

        let repair = |observed, status| SourceStateRepair {
            observed,
            status,
            user: Principal::anonymous(),
        };
        tool.repair_source_states(HashMap::from([
            (
                "a".to_string(),
                repair(observed_a, ConversationStatus::Working),
            ),
            (
                "c".to_string(),
                repair(observed_c, ConversationStatus::Completed),
            ),
        ]))
        .await
        .unwrap();
        // A repair must not undo a status recorded after it was read, but
        // still records the owner the binding was saved without.
        assert_eq!(status("a"), ConversationStatus::Idle);
        assert_eq!(status("c"), ConversationStatus::Completed);
        let user = |source| tool.get_source_state(source).unwrap().user;
        assert_eq!(user("a"), Some(Principal::anonymous()));
        assert_eq!(user("b"), None);
        assert_eq!(user("c"), Some(Principal::anonymous()));

        let saved: HashMap<String, SourceState> =
            tool.store.get_extension_as("source_conversation").unwrap();
        assert_eq!(saved["b"].status, ConversationStatus::Idle);
        assert_eq!(saved["c"].status, ConversationStatus::Completed);
        assert_eq!(saved["a"].user, Some(Principal::anonymous()));

        // A source rebound since the scan read it is left alone.
        tool.update_source_state(
            "b".into(),
            SourceState {
                conv_id: 9,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mut stale = tool.get_source_state("b").unwrap();
        stale.conv_id = 7;
        tool.repair_source_states(HashMap::from([(
            "b".to_string(),
            repair(stale, ConversationStatus::Failed),
        )]))
        .await
        .unwrap();
        let b = tool.get_source_state("b").unwrap();
        assert_eq!(b.conv_id, 9);
        assert_eq!(b.user, None);
        assert_eq!(b.status, ConversationStatus::default());
    }

    #[tokio::test]
    async fn conversations_len_sees_writes_made_through_conversations() {
        let tool = test_tool().await;
        assert_eq!(tool.conversations_len(), 0);

        let conv = Conversation {
            user: Principal::anonymous(),
            ..Default::default()
        };
        tool.conversations
            .add_conversation(ConversationRef::from(&conv))
            .await
            .unwrap();

        // The extension handle and `Conversations` must be the one collection
        // instance AndaDB registered for the name: a second, independently
        // loaded instance would keep its own document index and report 0.
        assert_eq!(tool.conversations_len(), 1);
    }

    #[tokio::test]
    async fn tool_usage_accumulates_and_persists() {
        let tool = test_tool().await;

        tool.accumulate_tool_usage_for_bucket(None, HashMap::new(), 0)
            .await
            .unwrap();
        assert!(tool.tools_usage().is_empty());

        let delta = HashMap::from([(
            "shell".to_string(),
            Usage {
                input_tokens: 5,
                output_tokens: 3,
                cached_tokens: 1,
                requests: 1,
            },
        )]);
        tool.accumulate_tool_usage_for_bucket(None, delta.clone(), 0)
            .await
            .unwrap();
        tool.accumulate_tool_usage_for_bucket(None, delta, 0)
            .await
            .unwrap();

        let total = tool.tools_usage().get("shell").cloned().unwrap();
        assert_eq!(total.input_tokens, 10);
        assert_eq!(total.requests, 2);
    }

    #[tokio::test]
    async fn tool_call_reads_source_states_and_conversations() {
        let tool = test_tool().await;
        let ctx = EngineBuilder::new().mock_ctx().base;
        let conversation = Conversation {
            user: *ctx.caller(),
            ..Default::default()
        };
        let id = tool
            .conversations
            .add_conversation(ConversationRef::from(&conversation))
            .await
            .unwrap();

        // GetSourceState falls back to an empty default state.
        let result = ok_result(
            tool.call(
                ctx.clone(),
                ConversationsToolArgs::GetSourceState {},
                Vec::new(),
            )
            .await
            .unwrap(),
        );
        assert_eq!(result["c"], 0);

        tool.update_source_state(
            "telegram".to_string(),
            SourceState {
                conv_id: id,
                status: ConversationStatus::Idle,
                timestamp: 1_750_000_000_000,
                user: Some(*ctx.caller()),
                fresh: false,
            },
        )
        .await
        .unwrap();

        let result = ok_result(
            tool.call(
                ctx.clone(),
                ConversationsToolArgs::ListSourceState {},
                Vec::new(),
            )
            .await
            .unwrap(),
        );
        assert_eq!(result["telegram"]["c"], id);

        // The agent-facing variant renders display-friendly fields.
        let agent_ctx = ctx.clone();
        agent_ctx.set_state(AgentCaller);
        let result = ok_result(
            tool.call(
                agent_ctx.clone(),
                ConversationsToolArgs::ListSourceState {},
                Vec::new(),
            )
            .await
            .unwrap(),
        );
        assert_eq!(result["telegram"]["conv_id"], id);
        assert!(result["telegram"]["timestamp"].is_string());

        let err = tool
            .call(
                ctx.clone(),
                ConversationsToolArgs::DeleteSourceState {
                    source: "  ".to_string(),
                },
                Vec::new(),
            )
            .await
            .map(|_| ())
            .unwrap_err();
        assert!(err.to_string().contains("source is required"));

        let result = ok_result(
            tool.call(
                ctx.clone(),
                ConversationsToolArgs::DeleteSourceState {
                    source: "telegram".to_string(),
                },
                Vec::new(),
            )
            .await
            .unwrap(),
        );
        assert_eq!(result["deleted"], true);

        let result = ok_result(
            tool.call(
                ctx.clone(),
                ConversationsToolArgs::DeleteSourceState {
                    source: "telegram".to_string(),
                },
                Vec::new(),
            )
            .await
            .unwrap(),
        );
        assert_eq!(result["deleted"], false);
    }

    #[tokio::test]
    async fn tool_call_enforces_conversation_ownership() {
        let tool = test_tool().await;
        let ctx = EngineBuilder::new().mock_ctx().base;

        let mut mine = Conversation {
            user: Principal::anonymous(),
            messages: vec![json!({"role": "user", "content": "hello world"})],
            extra: Some(json!({"workspace": "/work"})),
            ..Default::default()
        };
        let context = ContextUsage {
            tokens: 47_279,
            window: 400_000,
        };
        context.save(&mut mine);
        assert_eq!(ContextUsage::of(&mine), Some(context));
        assert_eq!(mine.extra.as_ref().unwrap()["workspace"], "/work");
        let plan = json!([{"content": "Run tests", "status": "in_progress"}]);
        mine.extra
            .as_mut()
            .and_then(Value::as_object_mut)
            .unwrap()
            .insert(PLAN_KEY.to_string(), plan.clone());
        let my_id = tool
            .conversations
            .add_conversation(ConversationRef::from(&mine))
            .await
            .unwrap();

        let theirs = Conversation {
            user: Principal::management_canister(),
            ..Default::default()
        };
        let their_id = tool
            .conversations
            .add_conversation(ConversationRef::from(&theirs))
            .await
            .unwrap();

        let result = ok_result(
            tool.call(ctx.clone(), get_conversation(my_id), Vec::new())
                .await
                .unwrap(),
        );
        assert_eq!(result["_id"], my_id);
        assert_eq!(result[CONTEXT_USAGE_KEY], json!(context));
        assert_eq!(result[PLAN_KEY], plan);

        let err = tool
            .call(ctx.clone(), get_conversation(their_id), Vec::new())
            .await
            .map(|_| ())
            .unwrap_err();
        assert!(err.to_string().contains("permission denied"));

        let result = ok_result(
            tool.call(
                ctx.clone(),
                ConversationsToolArgs::GetConversationDelta {
                    _id: my_id,
                    messages_offset: 0,
                    artifacts_offset: 0,
                },
                Vec::new(),
            )
            .await
            .unwrap(),
        );
        assert_eq!(result["messages"].as_array().map(Vec::len), Some(1));
        assert_eq!(result[CONTEXT_USAGE_KEY], json!(context));
        assert_eq!(result[PLAN_KEY], plan);

        let err = tool
            .call(
                ctx.clone(),
                ConversationsToolArgs::GetConversationDelta {
                    _id: their_id,
                    messages_offset: 0,
                    artifacts_offset: 0,
                },
                Vec::new(),
            )
            .await
            .map(|_| ())
            .unwrap_err();
        assert!(err.to_string().contains("permission denied"));

        // Batch get only returns the caller's conversations.
        let result = ok_result(
            tool.call(
                ctx.clone(),
                ConversationsToolArgs::BatchGetConversations {
                    ids: vec![my_id, their_id],
                },
                Vec::new(),
            )
            .await
            .unwrap(),
        );
        assert_eq!(result.as_array().map(Vec::len), Some(1));

        let result = ok_result(
            tool.call(
                ctx.clone(),
                ConversationsToolArgs::ListPrevConversations {
                    cursor: None,
                    limit: None,
                },
                Vec::new(),
            )
            .await
            .unwrap(),
        );
        assert_eq!(result.as_array().map(Vec::len), Some(1));

        let result = ok_result(
            tool.call(
                ctx,
                ConversationsToolArgs::SearchConversations {
                    query: "hello".to_string(),
                    limit: None,
                },
                Vec::new(),
            )
            .await
            .unwrap(),
        );
        assert!(result.is_array());
    }

    #[tokio::test]
    async fn agents_read_search_matches_and_pages_instead_of_whole_conversations() {
        let tool = test_tool().await;
        let ctx = EngineBuilder::new().mock_ctx().base;
        ctx.set_state(AgentCaller);
        let mut messages: Vec<Value> = (0..40)
            .map(|i| {
                json!({
                    "role": "user",
                    "content": [{"type": "Text", "text": format!("note {i} {}", "filler ".repeat(300))}],
                })
            })
            .collect();
        messages[30]["content"][0]["text"] = json!("the narwhal launch moved to Friday");
        let id = tool
            .conversations
            .add_conversation(ConversationRef::from(&Conversation {
                user: *ctx.caller(),
                messages,
                created_at: 1,
                updated_at: 1,
                ..Default::default()
            }))
            .await
            .unwrap();
        let read = async |args: ConversationsToolArgs| {
            let output = tool.call(ctx.clone(), args, Vec::new()).await.unwrap();
            (output.model_output.clone().unwrap().text, ok_result(output))
        };

        let (view, documents) = read(ConversationsToolArgs::SearchConversations {
            query: "narwhal".to_string(),
            limit: None,
        })
        .await;
        assert!(view.len() < 2_000, "{}", view.len());
        let summary: Value = serde_json::from_str(&view).unwrap();
        let found = &summary["conversations"][0];
        assert_eq!(found["_id"], id);
        assert_eq!(found["matches"][0]["message"], 30);
        assert!(view.contains("moved to Friday"));
        // Scripts still get every message.
        assert_eq!(documents[0]["content"].as_array().unwrap().len(), 40);
        // Memory policy filters the documents, and the summary follows them.
        let hidden = permitted_rows(
            Some(ToolPresentation {
                text: view.clone(),
                media: Vec::new(),
            }),
            &json!([]),
        );
        assert!(!hidden.unwrap().text.contains("narwhal"));

        let (listed, _) = read(ConversationsToolArgs::ListPrevConversations {
            cursor: None,
            limit: None,
        })
        .await;
        assert!(listed.len() < 2_000 && listed.contains("\"messages_count\":40"));

        let (page, _) = read(ConversationsToolArgs::GetConversation {
            _id: id,
            offset: Some(30),
            limit: Some(2),
        })
        .await;
        assert!(page.contains("#30 user:\nthe narwhal launch"), "{page}");
        assert!(page.contains("#31 user") && !page.contains("#32 user"));
        assert!(page.contains("pass offset=32"), "{page}");
        let (page, document) = read(get_conversation(id)).await;
        assert!(page.len() <= 32 * 1024 && page.contains("pass offset="));
        assert_eq!(document["content"].as_array().unwrap().len(), 40);
    }

    #[tokio::test]
    async fn conversation_tool_get_delta_batch_and_list_variants() {
        let tool = test_tool().await;
        let ctx = EngineBuilder::new().mock_ctx().base;
        let caller = *ctx.caller();

        let conv = Conversation {
            user: caller,
            messages: vec![json!(anda_core::Message {
                role: "user".to_string(),
                content: vec![anda_core::ContentPart::Text {
                    text: "hi".to_string()
                }],
                ..Default::default()
            })],
            created_at: 1,
            updated_at: 1,
            ..Default::default()
        };
        let id = tool
            .conversations
            .add_conversation(ConversationRef::from(&conv))
            .await
            .unwrap();

        // Fetch by explicit id and by 0 (latest).
        tool.call(ctx.clone(), get_conversation(id), Vec::new())
            .await
            .unwrap();
        tool.call(ctx.clone(), get_conversation(0), Vec::new())
            .await
            .unwrap();

        // Delta, batch, and list variants.
        tool.call(
            ctx.clone(),
            ConversationsToolArgs::GetConversationDelta {
                _id: id,
                messages_offset: 0,
                artifacts_offset: 0,
            },
            Vec::new(),
        )
        .await
        .unwrap();
        tool.call(
            ctx.clone(),
            ConversationsToolArgs::BatchGetConversations { ids: vec![id] },
            Vec::new(),
        )
        .await
        .unwrap();
        tool.call(
            ctx.clone(),
            ConversationsToolArgs::ListPrevConversations {
                cursor: None,
                limit: Some(10),
            },
            Vec::new(),
        )
        .await
        .unwrap();

        // Agent-facing variants render Document/display forms.
        let agent_ctx = ctx.clone();
        agent_ctx.set_state(AgentCaller);
        tool.call(agent_ctx.clone(), get_conversation(id), Vec::new())
            .await
            .unwrap();
        tool.call(
            agent_ctx,
            ConversationsToolArgs::ListPrevConversations {
                cursor: None,
                limit: Some(5),
            },
            Vec::new(),
        )
        .await
        .unwrap();

        // A conversation owned by someone else is permission-denied.
        let other = Conversation {
            user: anda_core::Principal::management_canister(),
            created_at: 1,
            updated_at: 1,
            ..Default::default()
        };
        let other_id = tool
            .conversations
            .add_conversation(ConversationRef::from(&other))
            .await
            .unwrap();
        assert!(
            tool.call(ctx, get_conversation(other_id), Vec::new())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn source_state_api_isolates_callers_and_preserves_other_bindings() {
        let tool = test_tool().await;
        let ctx = EngineBuilder::new().mock_ctx().base;
        for (source, user) in [
            ("mine", *ctx.caller()),
            ("cli:/tmp/default-ws", Principal::management_canister()),
        ] {
            let conversation = Conversation {
                user,
                ..Default::default()
            };
            let id = tool
                .conversations
                .add_conversation(ConversationRef::from(&conversation))
                .await
                .unwrap();
            tool.update_source_state(
                source.into(),
                SourceState {
                    conv_id: id,
                    user: Some(user),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        }
        // A binding saved before owners were recorded belongs to nobody
        // until the startup scan records its owner.
        tool.update_source_state(
            "legacy".into(),
            SourceState {
                conv_id: tool.get_source_state("mine").unwrap().conv_id,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        tool.init(ctx.clone()).await.unwrap();
        let listed = ok_result(
            tool.call(
                ctx.clone(),
                ConversationsToolArgs::ListSourceState {},
                vec![],
            )
            .await
            .unwrap(),
        );
        assert!(listed.get("mine").is_some());
        assert!(listed.get("cli:/tmp/default-ws").is_none());
        assert!(listed.get("legacy").is_none());
        assert!(
            tool.delete_source_state("legacy", ctx.caller())
                .await
                .is_err()
        );
        let foreign_ctx = ctx.clone();
        let state = ok_result(
            tool.call(
                foreign_ctx,
                ConversationsToolArgs::GetSourceState {},
                vec![],
            )
            .await
            .unwrap(),
        );
        assert_eq!(state["c"], 0);
        assert!(
            tool.call(
                ctx.clone(),
                ConversationsToolArgs::DeleteSourceState {
                    source: "cli:/tmp/default-ws".into()
                },
                vec![]
            )
            .await
            .is_err()
        );
        assert!(tool.get_source_state("cli:/tmp/default-ws").is_some());
        assert!(
            tool.call(
                ctx,
                ConversationsToolArgs::DeleteSourceState {
                    source: "mine".into()
                },
                vec![]
            )
            .await
            .is_ok()
        );
    }

    #[tokio::test]
    async fn affinity_never_falls_back_to_unscoped_or_expired_usage() {
        let tool = test_tool().await;
        let now = anda_engine::unix_ms();
        let owner = meta_with_extra(&[("source", json!("cli:/tmp/project"))]);
        let bucket = tool.tool_affinity_bucket(&owner).unwrap();
        assert_eq!(bucket, "workspace:/tmp/project");
        let available = ["edit_file".to_string()];
        let usage = HashMap::from([(
            "edit_file".to_string(),
            Usage {
                requests: 42,
                ..Default::default()
            },
        )]);
        tool.accumulate_tool_usage_for_bucket(None, usage.clone(), now)
            .await
            .unwrap();
        assert!(
            tool.select_top_tools(&owner, &available, &[], 3, now)
                .is_empty()
        );
        tool.accumulate_tool_usage_for_bucket(Some(&bucket), usage, 1)
            .await
            .unwrap();
        tool.init(EngineBuilder::new().mock_ctx().base)
            .await
            .unwrap();
        assert!(
            tool.select_top_tools(&owner, &available, &[], 3, now)
                .is_empty()
        );
        assert_eq!(tool.tools_usage()["edit_file"].requests, 84);
    }

    #[tokio::test]
    async fn tool_affinity_isolates_buckets_decays_old_uses_and_caps_bursts() {
        let db = crate::test_support::memory_db("tool_affinity").await;
        let tool = ConversationsTool::connect(db, "bot".into(), "/tmp/default".into())
            .await
            .unwrap();
        let available: Vec<String> = [
            "edit_file",
            "write_file",
            "mcp_github_issue",
            "send_im_message",
            "list_cron_jobs",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let mut ws_meta = RequestMeta::default();
        ws_meta
            .extra
            .insert("workspace".into(), json!("/tmp/repo-a"));
        let ws_bucket = tool.tool_affinity_bucket(&ws_meta).unwrap();
        assert_eq!(ws_bucket, "workspace:/tmp/repo-a");

        let mut im_meta = RequestMeta::default();
        im_meta.extra.insert("source".into(), json!("telegram"));
        im_meta.extra.insert("reply_target".into(), json!("chat-1"));
        let im_bucket = tool.tool_affinity_bucket(&im_meta).unwrap();
        assert_eq!(im_bucket, "im:telegram");

        let mut external_im_meta = im_meta.clone();
        external_im_meta
            .extra
            .insert("external_user".into(), json!(true));
        assert_eq!(tool.tool_affinity_bucket(&external_im_meta), None);

        let mut cron_meta = RequestMeta::default();
        cron_meta.extra.insert("cron_job_id".into(), json!(7));
        assert_eq!(
            tool.tool_affinity_bucket(&cron_meta).as_deref(),
            Some("automation")
        );

        let day_ms: u64 = 24 * 3600 * 1000;
        let t0 = 1_000_000_000_000u64;

        // A 200-call burst in one code_exec turn counts as +1.0, not +200.
        tool.accumulate_tool_usage_for_bucket(
            Some(&ws_bucket),
            HashMap::from([(
                "mcp_github_issue".into(),
                Usage {
                    requests: 200,
                    ..Default::default()
                },
            )]),
            t0,
        )
        .await
        .unwrap();

        // Two separate turns using edit_file beat the single 200-call burst.
        for offset in [1, 2] {
            tool.accumulate_tool_usage_for_bucket(
                Some(&ws_bucket),
                HashMap::from([(
                    "edit_file".into(),
                    Usage {
                        requests: 1,
                        ..Default::default()
                    },
                )]),
                t0 + offset * 1000,
            )
            .await
            .unwrap();
        }
        assert_eq!(
            tool.select_top_tools(&ws_meta, &available, &[], 1, t0 + 3000),
            vec!["edit_file".to_string()]
        );

        // Workspace coding tools never bleed into an untouched IM bucket.
        assert!(
            tool.select_top_tools(&im_meta, &available, &[], 3, t0 + 3000)
                .is_empty()
        );

        // External users never inherit owner IM bucket tools or legacy usage.
        tool.accumulate_tool_usage_for_bucket(
            Some(&im_bucket),
            HashMap::from([(
                "send_im_message".into(),
                Usage {
                    requests: 5,
                    ..Default::default()
                },
            )]),
            t0 + 4000,
        )
        .await
        .unwrap();
        assert_eq!(
            tool.select_top_tools(&im_meta, &available, &[], 3, t0 + 5000),
            vec!["send_im_message".to_string()]
        );
        assert!(
            tool.select_top_tools(&external_im_meta, &available, &[], 3, t0 + 5000)
                .is_empty()
        );

        // After 60 days (~4.3 half-lives), old edit_file score decays below a fresh write_file use.
        let t_later = t0 + 60 * day_ms;
        tool.accumulate_tool_usage_for_bucket(
            Some(&ws_bucket),
            HashMap::from([(
                "write_file".into(),
                Usage {
                    requests: 1,
                    ..Default::default()
                },
            )]),
            t_later,
        )
        .await
        .unwrap();
        assert_eq!(
            tool.select_top_tools(&ws_meta, &available, &[], 1, t_later),
            vec!["write_file".to_string()]
        );

        // Returned top-N tools are sorted alphabetically for KV-cache stability.
        assert_eq!(
            tool.select_top_tools(&ws_meta, &available, &[], 2, t_later),
            vec!["edit_file".to_string(), "write_file".to_string()]
        );
    }
}
