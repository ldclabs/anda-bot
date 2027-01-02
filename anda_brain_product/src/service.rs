use super::{Client, HttpError, product::*};
use anda_core::{BoxError, BoxFut};
use serde::{Deserialize, Serialize};
use std::{future::Future, sync::LazyLock, time::Duration};

/// The bundled learning workflow contract, parsed once.
static WORKFLOW_TEMPLATE: LazyLock<serde_json::Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../assets/memory/workflow-template.json"))
        .expect("bundled workflow contract")
});

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SetupPreview {
    pub schema_version: u32,
    pub preview_digest: String,
    pub state: String,
    pub expires_at: u64,
    pub runtime_file: String,
    pub config_file: String,
    pub restart_required: bool,
    #[serde(default)]
    pub changes: Vec<serde_json::Value>,
    #[serde(default)]
    pub managed_runtime: String,
}

pub trait InboxSetupProvider: Send + Sync + 'static {
    fn prepare<'a>(
        &'a self,
        caller: anda_core::Principal,
    ) -> BoxFut<'a, Result<SetupPreview, BoxError>>;
    fn commit<'a>(
        &'a self,
        caller: anda_core::Principal,
        digest: &'a str,
    ) -> BoxFut<'a, Result<SetupPreview, BoxError>>;
    fn run<'a>(&'a self, cancel: tokio_util::sync::CancellationToken) -> BoxFut<'a, ()>;
}

#[derive(Clone)]
pub struct MemoryService {
    client: Client,
    activity: Option<std::sync::Arc<super::activity::ActivityStore>>,
    mutations: Option<std::sync::Arc<super::mutation::MutationService>>,
    setup: Option<std::sync::Arc<dyn InboxSetupProvider>>,
    agents: Option<std::sync::Arc<super::agents::AgentAccess>>,
    searches: std::sync::Arc<tokio::sync::Semaphore>,
}

impl MemoryService {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            activity: None,
            mutations: None,
            setup: None,
            agents: None,
            searches: std::sync::Arc::new(tokio::sync::Semaphore::new(2)),
        }
    }

    pub fn with_agents(mut self, agents: super::agents::AgentAccess) -> Self {
        self.agents = Some(std::sync::Arc::new(agents));
        self
    }

    /// Other agents' grants, notes and questions (`engine::memory_mcp`).
    pub fn agents(&self) -> Result<&std::sync::Arc<super::agents::AgentAccess>, BoxError> {
        self.agents
            .as_ref()
            .ok_or_else(|| "unsupported_capability".into())
    }

    pub fn with_activity(mut self, activity: super::activity::ActivityStore) -> Self {
        self.activity = Some(std::sync::Arc::new(activity));
        self
    }

    pub async fn search(
        &self,
        caller: anda_core::Principal,
        bearer: String,
        request: SearchRequest,
    ) -> Result<SearchResult, BoxError> {
        if request.query.len() > 8192 {
            return Err("payload_too_large".into());
        }
        if request.query.trim().is_empty() {
            return Err("invalid_request".into());
        }
        request.budget.validate().map_err(|_| "invalid_request")?;
        let _permit = self.searches.try_acquire().map_err(|_| "capacity")?;
        let result = self
            .client
            .with_auth_token(bearer)
            .recall_structured(&anda_brain::types::RecallInput {
                query: request.query,
                context: Some(anda_brain::types::InputContext {
                    counterparty: Some(caller.to_string()),
                    source: Some("memory-product-search".into()),
                    ..Default::default()
                }),
                budget: Some(request.budget),
            })
            .await
            .map_err(|error| {
                log::warn!("memory search failed for {caller}: {error}");
                "search_result_unknown"
            })?;
        let budget = result.memory_budget.ok_or("unsupported_capability")?;
        Ok(SearchResult {
            schema_version: 1,
            incomplete: result.failed_reason.is_some(),
            packet: result.answer,
            found: result.found,
            conversation: result.conversation.map(|id| id.to_string()),
            budget,
        })
    }

    pub async fn run_background(&self, cancel: tokio_util::sync::CancellationToken) {
        tokio::join!(
            async {
                if let Some(activity) = &self.activity {
                    activity.run(cancel.clone()).await;
                }
            },
            async {
                if let Some(mutations) = &self.mutations {
                    mutations.run(cancel.clone()).await;
                }
            },
            async {
                if let Some(setup) = &self.setup {
                    setup.run(cancel.clone()).await;
                }
            }
        );
    }

    pub fn with_setup(mut self, setup: impl InboxSetupProvider) -> Self {
        self.setup = Some(std::sync::Arc::new(setup));
        self
    }
    pub async fn setup_preview(
        &self,
        caller: anda_core::Principal,
    ) -> Result<SetupPreview, BoxError> {
        self.setup
            .as_ref()
            .ok_or("unsupported_capability")?
            .prepare(caller)
            .await
    }
    pub async fn setup_commit(
        &self,
        caller: anda_core::Principal,
        digest: &str,
    ) -> Result<SetupPreview, BoxError> {
        self.setup
            .as_ref()
            .ok_or("unsupported_capability")?
            .commit(caller, digest)
            .await
    }

    pub async fn watch(
        &self,
        caller: anda_core::Principal,
        input: WatchRequest,
    ) -> Result<anda_brain::runtime_api::RecordWatch, BoxError> {
        if input.operation_id.is_empty()
            || input.operation_id.len() > 128
            || !input
                .operation_id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        {
            return Err("invalid_request".into());
        }
        let host = self
            .client
            .embedded_host()
            .ok_or("unsupported_capability")?;
        let journal = self.client.journal().ok_or("unsupported_capability")?;
        if !host.has_subject(caller) {
            return Err(anda_brain::runtime_api::RuntimeError::Forbidden.into());
        }
        if !host.runtime_installed().await? {
            return Err(anda_brain::runtime_api::RuntimeError::Unavailable(
                "runtime bindings are not installed".into(),
            )
            .into());
        }
        let key = format!(
            "record-watch/{}",
            &anda_cognitive_nexus::content_digest(
                &serde_json::json!({"caller":caller.to_string(),"operation":input.operation_id})
            )?[7..]
        );
        let mut created = false;
        let intent = match journal.read::<WatchIntent>(&key).await? {
            Some(intent) => intent,
            None => {
                let record = self.record(caller, &input.record_id).await?;
                let summary: String = record.text.chars().take(512).collect();
                if summary.trim().is_empty() {
                    return Err("invalid_request".into());
                }
                let intent = WatchIntent {
                    operation_id: input.operation_id.clone(),
                    caller: caller.to_string(),
                    record_id: record.id,
                    summary,
                    cancelled: false,
                };
                if journal.create(&key, &intent).await? {
                    created = true;
                    intent
                } else {
                    // A concurrent request recorded it first; its intent wins.
                    journal
                        .read::<WatchIntent>(&key)
                        .await?
                        .ok_or("watch intent missing")?
                }
            }
        };
        if intent.caller != caller.to_string() || intent.record_id != input.record_id {
            return Err("idempotency_conflict".into());
        }
        match host
            .watch_record(caller, input.operation_id, input.record_id, intent.summary)
            .await
        {
            Ok(watch) => Ok(watch),
            Err(error) => {
                if created {
                    let definite_refusal = matches!(
                        error.downcast_ref::<anda_brain::runtime_api::RuntimeError>(),
                        Some(
                            anda_brain::runtime_api::RuntimeError::Unauthorized
                                | anda_brain::runtime_api::RuntimeError::Forbidden
                                | anda_brain::runtime_api::RuntimeError::Invalid(_)
                                | anda_brain::runtime_api::RuntimeError::Unavailable(_)
                                | anda_brain::runtime_api::RuntimeError::NotFound
                        )
                    ) || error.to_string() == "invalid record watch";
                    if definite_refusal {
                        let _ = journal.delete(&key).await;
                    }
                }
                Err(error)
            }
        }
    }
    pub async fn cancel_watch(
        &self,
        caller: anda_core::Principal,
        id: String,
    ) -> Result<anda_brain::runtime_api::RecordWatch, BoxError> {
        let watch = self
            .client
            .embedded_host()
            .ok_or("unsupported_capability")?
            .cancel_record_watch(caller, id.clone())
            .await?;
        if watch.state == "cancelled"
            && let Some(journal) = self.client.journal()
            && let Ok(digest) = anda_cognitive_nexus::content_digest(
                &serde_json::json!({"caller":caller.to_string(),"operation":id}),
            )
        {
            let key = format!("record-watch/{}", &digest[7..]);
            if let Ok(Some(mut intent)) = journal.read::<WatchIntent>(&key).await
                && !intent.cancelled
            {
                intent.cancelled = true;
                let _ = journal.write(&key, &intent).await;
            }
        }
        Ok(watch)
    }

    pub async fn watches(
        &self,
        caller: anda_core::Principal,
        query: WatchQuery,
    ) -> Result<WatchPage, BoxError> {
        use futures::{StreamExt, TryStreamExt};
        use std::collections::BTreeSet;
        let limit = query.limit.unwrap_or(50);
        if !(1..=50).contains(&limit) {
            return Err("invalid_request".into());
        }
        let caller_text = caller.to_string();
        let after = match query.cursor {
            Some(text) if text.len() <= 2048 => {
                let cursor: WatchCursor =
                    serde_json::from_str(&text).map_err(|_| "invalid_cursor")?;
                if cursor.caller != caller_text || !cursor.after.starts_with("record-watch/") {
                    return Err("invalid_cursor".into());
                }
                cursor.after
            }
            Some(_) => return Err("invalid_cursor".into()),
            None => String::new(),
        };
        let journal = self.client.journal().ok_or("unsupported_capability")?;
        let host = self
            .client
            .embedded_host()
            .ok_or("unsupported_capability")?;
        let store = journal.object_store();
        let prefix = object_store::path::Path::from("bot-brain/v1/record-watch/");
        let mut stream = store.list(Some(&prefix));
        // ObjectStore listing order is unspecified. Keep only the next bounded
        // set of keys, with a lookahead, so every skipped history row is resumable.
        let mut keys = BTreeSet::new();
        while let Some(meta) = stream.try_next().await? {
            if let Some(key) = meta.location.as_ref().strip_prefix("bot-brain/v1/")
                && key > after.as_str()
            {
                keys.insert(key.to_string());
                if keys.len() > 1001 {
                    keys.pop_last();
                }
            }
        }
        let mut more = keys.len() > 1000;
        let mut last = after;
        let mut items = Vec::new();
        let mut incomplete = false;
        let key_list: Vec<String> = keys.into_iter().take(1000).collect();
        let mut cancelled_updates: Vec<(String, WatchIntent)> = Vec::new();
        'chunks: for chunk in key_list.chunks(16) {
            if items.len() == limit {
                more = true;
                break;
            }
            let intents: Vec<(String, Option<WatchIntent>)> = futures::stream::iter(chunk.to_vec())
                .map(|key| {
                    let journal = journal.clone();
                    async move {
                        let intent = journal.read::<WatchIntent>(&key).await?;
                        Ok::<_, BoxError>((key, intent))
                    }
                })
                .buffered(8)
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .collect::<Result<Vec<_>, _>>()?;
            let mut active_ops = Vec::new();
            let mut op_slots = Vec::with_capacity(intents.len());
            for (_, intent) in &intents {
                if let Some(intent) = intent
                    && !intent.cancelled
                    && intent.caller == caller_text
                    && !intent.operation_id.is_empty()
                {
                    op_slots.push(Some(active_ops.len()));
                    active_ops.push(intent.operation_id.clone());
                } else {
                    op_slots.push(None);
                }
            }
            let mut batch_results = if active_ops.is_empty() {
                Ok(Vec::new())
            } else {
                host.record_watches_batch(caller, &active_ops).await
            };
            for ((key, intent), slot) in intents.into_iter().zip(op_slots) {
                if items.len() == limit {
                    more = true;
                    break 'chunks;
                }
                last = key.clone();
                let Some(slot) = slot else {
                    continue;
                };
                match &mut batch_results {
                    Ok(results) => {
                        match std::mem::replace(&mut results[slot], Err("consumed".into())) {
                            Ok(watch) if watch.state != "cancelled" => items.push(watch),
                            Ok(_) => {
                                if let Some(mut intent) = intent {
                                    intent.cancelled = true;
                                    cancelled_updates.push((key, intent));
                                }
                            }
                            Err(_) => incomplete = true,
                        }
                    }
                    Err(_) => incomplete = true,
                }
            }
        }
        // Best-effort backfill of `cancelled = true` so subsequent calls skip
        // historical cancelled watches without querying Brain again.
        if !cancelled_updates.is_empty() {
            let _: Vec<_> = futures::stream::iter(cancelled_updates)
                .map(|(key, intent)| {
                    let journal = journal.clone();
                    async move {
                        let _ = journal.write(&key, &intent).await;
                    }
                })
                .buffer_unordered(8)
                .collect()
                .await;
        }
        Ok(WatchPage {
            schema_version: 1,
            items,
            complete: !more && !incomplete,
            partial_reason: incomplete.then(|| "watch_status_unavailable".into()),
            next_cursor: if more {
                Some(serde_json::to_string(&WatchCursor {
                    caller: caller_text,
                    after: last,
                })?)
            } else {
                None
            },
        })
    }

    pub fn with_mutations(
        mut self,
        mutations: std::sync::Arc<super::mutation::MutationService>,
    ) -> Self {
        self.mutations = Some(mutations);
        self
    }

    pub async fn prepare_change(
        &self,
        caller: anda_core::Principal,
        input: super::mutation::ChangeRequest,
    ) -> Result<super::mutation::ChangeView, BoxError> {
        let mutations = self.mutations.as_ref().ok_or("unsupported_capability")?;
        if let Some(existing) = mutations.existing(caller, &input).await? {
            return Ok(existing);
        }
        let before = self.record(caller, &input.record_id).await?;
        mutations.prepare(caller, input, before).await
    }
    pub async fn commit_change(
        &self,
        caller: anda_core::Principal,
        id: String,
        request: super::mutation::CommitRequest,
    ) -> Result<super::mutation::ChangeView, BoxError> {
        self.mutations
            .as_ref()
            .ok_or("unsupported_capability")?
            .commit(caller, id, request.preview_digest)
            .await
    }
    pub async fn change(
        &self,
        caller: anda_core::Principal,
        id: &str,
    ) -> Result<super::mutation::ChangeView, BoxError> {
        self.mutations
            .as_ref()
            .ok_or("unsupported_capability")?
            .get(caller, id)
            .await
    }

    pub async fn discard_change(
        &self,
        caller: anda_core::Principal,
        id: &str,
    ) -> Result<(), BoxError> {
        self.mutations
            .as_ref()
            .ok_or("unsupported_capability")?
            .discard(caller, id)
            .await
    }

    /// Reads the governed ErasurePlan report behind a `forget` deletion so
    /// callers can inspect host surfaces and partial/blocked reasons.
    pub async fn erasure_plan(
        &self,
        caller: anda_core::Principal,
        plan_ref: &str,
    ) -> Result<serde_json::Value, BoxError> {
        self.client
            .embedded_host()
            .ok_or("unsupported_capability")?
            .erasure_plan(caller, plan_ref)
            .await
    }

    pub async fn activity(
        &self,
        caller: anda_core::Principal,
        query: super::activity::ActivityQuery,
    ) -> Result<super::activity::ActivityPage, BoxError> {
        self.activity
            .as_ref()
            .ok_or("unsupported_capability")?
            .page(caller, query)
            .await
    }

    pub async fn records(
        &self,
        caller: anda_core::Principal,
        query: super::catalog::RecordQuery,
    ) -> Result<(super::catalog::RecordPage, Option<String>), BoxError> {
        super::catalog::list(
            &self
                .client
                .embedded_host()
                .ok_or("unsupported_capability")?,
            self.activity.as_ref().ok_or("unsupported_capability")?,
            caller,
            query,
        )
        .await
    }

    pub async fn record(
        &self,
        caller: anda_core::Principal,
        id: &str,
    ) -> Result<super::catalog::MemoryRecordView, BoxError> {
        super::catalog::get(
            &self
                .client
                .embedded_host()
                .ok_or("unsupported_capability")?,
            self.activity.as_ref().ok_or("unsupported_capability")?,
            caller,
            id,
        )
        .await
    }

    pub async fn entity(
        &self,
        caller: anda_core::Principal,
        query: super::entity::EntityQuery,
    ) -> Result<(super::entity::EntityPage, Option<String>), BoxError> {
        super::entity::page(
            &self
                .client
                .embedded_host()
                .ok_or("unsupported_capability")?,
            self.activity.as_ref().ok_or("unsupported_capability")?,
            caller,
            query,
        )
        .await
    }

    pub async fn entity_search(
        &self,
        caller: anda_core::Principal,
        query: super::entity::EntitySearchQuery,
    ) -> Result<super::entity::EntitySearchPage, BoxError> {
        super::entity::search(
            &self
                .client
                .embedded_host()
                .ok_or("unsupported_capability")?,
            self.activity.as_ref().ok_or("unsupported_capability")?,
            caller,
            query,
        )
        .await
    }

    /// Only the transport's verified original bearer is accepted here. Never
    /// use the daemon credential for a caller's native runtime requests.
    pub async fn overview(&self, bearer: String) -> MemoryOverview {
        let client = self.client.with_auth_token(bearer);
        let (memory, runtime) = tokio::join!(
            read_status(client.brain_status()),
            read_status(client.runtime_status()),
        );
        let memory = match memory {
            Ok(status) => MemoryStatus {
                state: ReadState::Reachable,
                formation_active: Some(status.formation_processing),
                maintenance_active: Some(status.maintenance_processing),
                reason: None,
            },
            Err(state) => MemoryStatus {
                state,
                formation_active: None,
                maintenance_active: None,
                reason: Some("memory_status_unavailable".into()),
            },
        };
        let learning = runtime.as_ref().ok().map(|status| status.learning.clone());
        let runtime_read_failed = runtime.is_err();
        let inbox = match runtime {
            Ok(status) => InboxStatus {
                state: if status.configured && status.attention_enabled {
                    ReadState::Available
                } else {
                    ReadState::NotConfigured
                },
                visible_items: status.configured.then_some(status.visible_items),
                inventory_complete: status.inventory_complete,
                reason: if !status.configured {
                    Some("runtime_bindings_not_installed".into())
                } else if !status.attention_enabled {
                    Some("attention_disabled".into())
                } else {
                    None
                },
            },
            Err(state) => InboxStatus {
                state,
                visible_items: None,
                inventory_complete: false,
                reason: Some("inbox_status_unavailable".into()),
            },
        };
        let mut capabilities = [
            ("activity", "activity_projection_not_installed"),
            ("records", "native_record_contract_not_verified"),
            ("entities", "native_record_contract_not_verified"),
            ("changes", "native_mutation_contract_not_verified"),
        ]
        .into_iter()
        .map(|(name, reason)| (name.into(), Capability::unsupported(reason)))
        .collect::<std::collections::BTreeMap<_, _>>();
        capabilities.insert(
            "inbox".into(),
            Capability {
                state: match inbox.state {
                    ReadState::Available => CapabilityState::Available,
                    ReadState::Forbidden | ReadState::Unauthorized => CapabilityState::Forbidden,
                    ReadState::NotConfigured => CapabilityState::NotConfigured,
                    _ => CapabilityState::Unavailable,
                },
                reason: inbox.reason.clone(),
            },
        );
        let embedded = self.client.embedded_host().is_some();
        for (name, available) in [
            ("activity", self.activity.is_some()),
            ("records", self.activity.is_some() && embedded),
            ("entities", self.activity.is_some() && embedded),
            ("changes", self.mutations.is_some()),
            ("inbox_setup", self.setup.is_some()),
            // Formation windows, recall barriers, session briefings and
            // memory attention go through the embedded Memory Interface.
            ("memory_interface", embedded),
            (
                "record_watches",
                embedded && inbox.state == ReadState::Available,
            ),
            ("memory_policy", true),
            ("search", true),
        ] {
            if available {
                capabilities.insert(name.into(), Capability::available());
            }
        }
        capabilities.insert(
            "evaluation".into(),
            Capability {
                state: if cfg!(feature = "mib") {
                    CapabilityState::Available
                } else {
                    CapabilityState::Unsupported
                },
                reason: Some(
                    if cfg!(feature = "mib") {
                        "explicit_isolated_cli_only"
                    } else {
                        "not_compiled"
                    }
                    .into(),
                ),
            },
        );
        let readiness = learning.as_ref().and_then(|value|value.get("product_readiness")).cloned().unwrap_or_else(||serde_json::json!({"state":if cfg!(feature="learning"){"services_missing"}else{"not_compiled"},"next_step":if cfg!(feature="learning"){"install_supported_business_template"}else{"use_learning_enabled_build_for_business_workflows"}}));
        let mut readiness = if runtime_read_failed && cfg!(feature = "learning") {
            serde_json::json!({"state":"unavailable","next_step":"restore_runtime_status_access"})
        } else {
            readiness
        };
        readiness["template_contract"] = WORKFLOW_TEMPLATE.clone();
        readiness["scope"] = "isolated_learning".into();
        readiness["business_application_authorized"] = false.into();
        capabilities.insert(
            "learning".into(),
            Capability {
                state: if readiness["state"] == "ready" {
                    CapabilityState::Available
                } else if readiness["state"] == "unavailable" {
                    CapabilityState::Unavailable
                } else if !cfg!(feature = "learning") {
                    CapabilityState::Unsupported
                } else {
                    CapabilityState::NotConfigured
                },
                reason: readiness["state"].as_str().map(str::to_string),
            },
        );
        MemoryOverview {
            caller: None,
            learning: readiness,
            schema_version: 1,
            observed_at: anda_engine::unix_ms(),
            memory,
            inbox,
            capabilities,
        }
    }
}

async fn read_status<T>(future: impl Future<Output = Result<T, BoxError>>) -> Result<T, ReadState> {
    match tokio::time::timeout(Duration::from_secs(10), future).await {
        Err(_) => Err(ReadState::Timeout),
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(
            match error.downcast_ref::<HttpError>().map(|e| e.status.as_u16()) {
                Some(401) => ReadState::Unauthorized,
                Some(403) => ReadState::Forbidden,
                _ => ReadState::Unavailable,
            },
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, routing::get};
    use serde_json::json;

    #[tokio::test]
    async fn memory_search_never_retries_a_received_error_and_checks_utf8_budget_first() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let app = Router::new().route(
            "/recall_structured",
            axum::routing::post(
                move |headers: http::HeaderMap, Json(input): Json<serde_json::Value>| {
                    let count = count.clone();
                    async move {
                        assert_eq!(
                            headers[http::header::AUTHORIZATION],
                            "Bearer original-owner"
                        );
                        assert_eq!(input["budget"]["max_tokens"], 4096);
                        count.fetch_add(1, Ordering::SeqCst);
                        (
                            http::StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({"error":"accepted work result unavailable"})),
                        )
                    }
                },
            ),
        );
        let url = crate::test_support::spawn_http_mock(app).await;
        let client = Client::new(url, None);
        let service = MemoryService::new(client);
        let caller = anda_core::Principal::management_canister();
        let query = SearchRequest {
            query: "a preference".into(),
            budget: Default::default(),
        };
        assert!(
            service
                .search(caller, "original-owner".into(), query)
                .await
                .is_err()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let query = SearchRequest {
            query: "中".repeat(3000),
            budget: Default::default(),
        };
        assert_eq!(
            service
                .search(caller, "original-owner".into(), query)
                .await
                .unwrap_err()
                .to_string(),
            "payload_too_large"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn memory_overview_keeps_memory_when_runtime_forbids_and_forwards_original_bearer() {
        let app = Router::new()
            .route("/formation_status", get(|headers: http::HeaderMap| async move {
                assert_eq!(headers[http::header::AUTHORIZATION], "Bearer original-owner");
                Json(json!({"result": super::super::FormationStatus { formation_processing: true, ..Default::default() }}))
            }))
            .route("/runtime/status", get(|headers: http::HeaderMap| async move {
                assert_eq!(headers[http::header::AUTHORIZATION], "Bearer original-owner");
                (http::StatusCode::FORBIDDEN, Json(json!({"error":"private details must not be displayed"})))
            }));
        let url = crate::test_support::spawn_http_mock(app).await;
        let overview = MemoryService::new(Client::new(url, Some("daemon-secret".into())))
            .overview("original-owner".into())
            .await;
        assert!(overview.is_connected());
        assert_eq!(overview.inbox.state, ReadState::Forbidden);
        assert_eq!(overview.inbox.visible_items, None);
        assert_eq!(overview.memory.formation_active, Some(true));
        assert!(
            !serde_json::to_string(&overview)
                .unwrap()
                .contains("private details")
        );
    }

    #[tokio::test]
    async fn memory_overview_never_accepts_partial_rpc_error_as_success() {
        let app = Router::new().route("/formation_status", get(|| async {
            Json(json!({"error":{"code":500,"message":"failed"},"result":super::super::FormationStatus::default()}))
        }));
        let url = crate::test_support::spawn_http_mock(app).await;
        let overview = MemoryService::new(Client::new(url, None))
            .overview("owner".into())
            .await;
        assert!(!overview.is_connected());
        assert_eq!(overview.memory.formation_active, None);
        assert_eq!(overview.inbox.state, ReadState::Unavailable);
        assert_eq!(
            overview.capabilities["inbox"].state,
            CapabilityState::Unavailable
        );
    }

    #[tokio::test]
    async fn memory_overview_unconfigured_inbox_is_optional() {
        let runtime = json!({"supported":true,"configured":false,"scope":null,"attention_enabled":false,"actions_enabled":false,"observation_enabled":false,"observer_authenticated":false,"blocked_reasons":["runtime_bindings_not_installed"],"visible_items":0,"inventory_complete":false});
        let app = Router::new()
            .route(
                "/formation_status",
                get(|| async { Json(json!({"result":super::super::FormationStatus::default()})) }),
            )
            .route(
                "/runtime/status",
                get(move || {
                    let runtime = runtime.clone();
                    async move { Json(json!({"result":runtime})) }
                }),
            );
        let url = crate::test_support::spawn_http_mock(app).await;
        let overview = MemoryService::new(Client::new(url, None))
            .overview("owner".into())
            .await;
        assert!(overview.is_connected());
        assert_eq!(overview.inbox.state, ReadState::NotConfigured);
        assert_eq!(overview.inbox.visible_items, None);
        assert!(overview.render().contains("无需额外配置"));
    }
}
