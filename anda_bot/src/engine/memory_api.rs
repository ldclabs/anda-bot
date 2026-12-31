//! Authenticated control-plane API, separate from model-callable tools.
//!
//! The HTTP routes and the WebSocket methods decode into one [`MemoryRequest`]
//! and share its authorization, execution and response shape.

// Replies carry the shared ToolResponse error contract by value.
#![allow(clippy::result_large_err)]

use anda_core::{BoxError, Principal};
use anda_engine_server::handler::AppState;
use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode},
    response::Response,
    routing,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::sync::Arc;

pub(crate) use super::control_rpc::control_error as error;
use super::control_rpc::{
    ControlReply as Reply, MAX_CONTROL_RPC_BYTES, authenticate_bearer, check_rpc_params_size,
    control_ok as ok, into_control_response as reply,
};
use crate::{
    brain::{
        MemoryService,
        activity::ActivityQuery,
        agents::GrantRequest,
        catalog::RecordQuery,
        entity::{EntityQuery, EntitySearchQuery},
        mutation::{ChangeRequest, CommitRequest},
        product::{BackfillRequest, SearchRequest, WatchQuery, WatchRequest},
    },
    util::tool_response::ToolResponse,
};

#[derive(Clone)]
pub(crate) struct MemoryApiState {
    pub app: AppState,
    pub owner: Principal,
    pub service: MemoryService,
    pub bot: Option<Arc<super::AndaBot>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyQuery {}

/// One memory operation, whichever transport carried it.
enum MemoryRequest {
    Overview,
    Activity(ActivityQuery),
    Records(RecordQuery),
    Record(String),
    Entity(EntityQuery),
    EntitySearch(EntitySearchQuery),
    Search(SearchRequest),
    Watches(WatchQuery),
    Watch(WatchRequest),
    CancelWatch(String),
    SetupPrepare,
    SetupCommit(CommitRequest),
    ChangePrepare(ChangeRequest),
    ChangeCommit(String, CommitRequest),
    ChangeStatus(String),
    ChangeDiscard(String),
    Agents,
    AgentCreate(GrantRequest),
    AgentRevoke(String),
    BackfillList,
    BackfillRun(BackfillRequest),
}

impl MemoryRequest {
    fn from_websocket(method: &str, params: Value) -> Result<Self, ToolResponse> {
        fn one<T: DeserializeOwned>(params: Value, message: &str) -> Result<T, ToolResponse> {
            serde_json::from_value::<(T,)>(params)
                .map(|(value,)| value)
                .map_err(|_| error("invalid_request", message))
        }
        fn none(params: &Value, message: &str) -> Result<(), ToolResponse> {
            if params == &json!([]) {
                Ok(())
            } else {
                Err(error("invalid_request", message))
            }
        }
        Ok(match method {
            "memory_overview" => {
                none(
                    &params,
                    "memory_overview requires an empty parameter array.",
                )?;
                Self::Overview
            }
            "memory_activity" => {
                Self::Activity(one(params, "memory_activity requires one query object.")?)
            }
            "memory_records" => {
                Self::Records(one(params, "memory_records requires one query object.")?)
            }
            "memory_record" => Self::Record(one(params, "memory_record requires one record id.")?),
            "memory_entity" => {
                Self::Entity(one(params, "memory_entity requires one query object.")?)
            }
            "memory_entity_search" => {
                Self::EntitySearch(one(params, "Expected one entity search query.")?)
            }
            "memory_search" => Self::Search(one(params, "Expected one search request.")?),
            "memory_watches" if params == json!([]) => Self::Watches(WatchQuery::default()),
            "memory_watches" => Self::Watches(one(params, "Expected one watch query.")?),
            "memory_watch" => Self::Watch(one(params, "Expected one record watch request.")?),
            "memory_watch_cancel" => {
                Self::CancelWatch(one(params, "Expected one watch operation id.")?)
            }
            "memory_inbox_setup_prepare" => {
                none(&params, "Setup preview accepts no parameters.")?;
                Self::SetupPrepare
            }
            "memory_inbox_setup_commit" => {
                Self::SetupCommit(one(params, "Expected the setup preview digest.")?)
            }
            "memory_change_prepare" => {
                Self::ChangePrepare(one(params, "Expected one change request.")?)
            }
            "memory_change_commit" => {
                let (id, request) = serde_json::from_value::<(String, CommitRequest)>(params)
                    .map_err(|_| {
                        error(
                            "invalid_request",
                            "Expected an operation id and preview digest.",
                        )
                    })?;
                Self::ChangeCommit(id, request)
            }
            "memory_change_status" => {
                Self::ChangeStatus(one(params, "Expected one operation id.")?)
            }
            "memory_change_discard" => {
                Self::ChangeDiscard(one(params, "Expected one operation id.")?)
            }
            "memory_agents" => {
                none(&params, "memory_agents requires an empty parameter array.")?;
                Self::Agents
            }
            "memory_agent_create" => {
                Self::AgentCreate(one(params, "Expected one agent grant request.")?)
            }
            "memory_agent_revoke" => {
                Self::AgentRevoke(one(params, "Expected one grant id or client.")?)
            }
            "memory_backfill_list" => {
                none(
                    &params,
                    "memory_backfill_list requires an empty parameter array.",
                )?;
                Self::BackfillList
            }
            "memory_backfill_run" => {
                Self::BackfillRun(one(params, "Expected one backfill request.")?)
            }
            _ => {
                return Err(error(
                    "unsupported_capability",
                    "This memory method is unavailable.",
                ));
            }
        })
    }
}

impl MemoryApiState {
    pub async fn websocket_dispatch(
        &self,
        headers: &HeaderMap,
        method: &str,
        params: Value,
    ) -> Value {
        let (caller, token) = match self.authenticate(headers) {
            Ok(identity) => identity,
            Err((_, error)) => return json!(error),
        };
        if let Err((_, error)) = check_rpc_params_size(&params, "Memory") {
            return json!(error);
        }
        if method != "memory_activity"
            && let Err((_, error)) = self.authorize_caller(caller)
        {
            return json!(error);
        }
        match MemoryRequest::from_websocket(method, params) {
            Ok(request) => json!(self.execute(caller, token, request).await.1),
            Err(error) => json!(error),
        }
    }

    /// Runs an authorized request. Activity is scoped to the caller's own
    /// conversations; every other operation acts for the owner.
    async fn execute(&self, caller: Principal, token: String, request: MemoryRequest) -> Reply {
        let owner = self.owner;
        let service = &self.service;
        match request {
            MemoryRequest::Overview => {
                let mut overview = service.overview(token).await;
                overview.caller = Some(owner.to_string());
                ok(json!(overview), None)
            }
            MemoryRequest::Activity(query) => self.activity(caller, query).await,
            MemoryRequest::Records(query) => paged(service.records(owner, query).await),
            MemoryRequest::Record(id) => respond(
                service
                    .record(owner, &id)
                    .await
                    .map(|record| json!({"schema_version":1,"record":record})),
            ),
            MemoryRequest::Entity(query) => paged(service.entity(owner, query).await),
            MemoryRequest::EntitySearch(query) => {
                respond(service.entity_search(owner, query).await)
            }
            MemoryRequest::Search(request) => respond(service.search(owner, token, request).await),
            MemoryRequest::Watches(query) => {
                paged(service.watches(owner, query).await.map(|mut page| {
                    let next_cursor = page.next_cursor.take();
                    (page, next_cursor)
                }))
            }
            MemoryRequest::Watch(request) => watch_reply(service.watch(owner, request).await),
            MemoryRequest::CancelWatch(id) => watch_reply(service.cancel_watch(owner, id).await),
            MemoryRequest::SetupPrepare => respond(service.setup_preview(owner).await),
            MemoryRequest::SetupCommit(request) => {
                respond(service.setup_commit(owner, &request.preview_digest).await)
            }
            MemoryRequest::ChangePrepare(request) => {
                respond(service.prepare_change(owner, request).await)
            }
            MemoryRequest::ChangeCommit(id, request) => {
                respond(service.commit_change(owner, id, request).await)
            }
            MemoryRequest::ChangeStatus(id) => respond(service.change(owner, &id).await),
            MemoryRequest::ChangeDiscard(id) => respond(
                service
                    .discard_change(owner, &id)
                    .await
                    .map(|()| json!({"schema_version":1,"discarded":true})),
            ),
            MemoryRequest::Agents => match service.agents() {
                Ok(agents) => ok(
                    json!(agents.grants.list(anda_engine::unix_ms()).await),
                    None,
                ),
                Err(error) => service_error(error),
            },
            MemoryRequest::AgentCreate(request) => {
                let issued = match service.agents() {
                    Ok(agents) => agents.grants.create(request, anda_engine::unix_ms()).await,
                    Err(error) => Err(error),
                };
                if let Ok(issued) = &issued {
                    log::warn!(
                        name = "memory";
                        "memory agent grant {} created for {} ({:?})",
                        issued.grant.id,
                        issued.grant.client,
                        issued.grant.scope
                    );
                }
                respond(issued)
            }
            MemoryRequest::AgentRevoke(target) => {
                let revoked = match service.agents() {
                    Ok(agents) => agents.grants.revoke(&target, anda_engine::unix_ms()).await,
                    Err(error) => Err(error),
                };
                if let Ok(revoked) = &revoked {
                    for grant in &revoked.revoked {
                        log::warn!(
                            name = "memory";
                            "memory agent grant {} revoked for {}",
                            grant.id,
                            grant.client
                        );
                    }
                }
                respond(revoked)
            }
            MemoryRequest::BackfillList => match &self.bot {
                Some(bot) => respond(bot.list_rejected_formations().await),
                None => service_error("unsupported_capability".into()),
            },
            MemoryRequest::BackfillRun(request) => match &self.bot {
                Some(bot) => respond(bot.backfill_rejected_formations(request).await),
                None => service_error("unsupported_capability".into()),
            },
        }
    }

    fn authenticate(&self, headers: &HeaderMap) -> Result<(Principal, String), Reply> {
        authenticate_bearer(&self.app, headers)
    }

    fn authorize(&self, headers: &HeaderMap) -> Result<(Principal, String), Reply> {
        let (caller, token) = self.authenticate(headers)?;
        self.authorize_caller(caller)?;
        Ok((caller, token))
    }

    fn authorize_caller(&self, caller: Principal) -> Result<(), Reply> {
        if caller != self.owner {
            return Err((
                StatusCode::FORBIDDEN,
                error(
                    "forbidden",
                    "Only the local owner can access this memory operation.",
                ),
            ));
        }
        Ok(())
    }

    async fn activity(&self, caller: Principal, query: ActivityQuery) -> Reply {
        if query.conversation.is_none() && caller != self.owner {
            return (
                StatusCode::FORBIDDEN,
                error("forbidden", "Select one of your conversations."),
            );
        }
        let page = self.service.activity(caller, query).await.map(|mut page| {
            let next_cursor = page.next_cursor.take();
            (page, next_cursor)
        });
        match page {
            Err(err) => match err.to_string().as_str() {
                // Activity reads conversations, so its messages say so.
                "invalid_request" => (
                    StatusCode::BAD_REQUEST,
                    error("invalid_request", "Invalid conversation or page limit."),
                ),
                "not_found" => (
                    StatusCode::NOT_FOUND,
                    error("not_found", "Conversation not found."),
                ),
                "unsupported_capability" => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    error(
                        "unsupported_capability",
                        "Activity is unavailable in this server.",
                    ),
                ),
                _ => service_error(err),
            },
            page => paged(page),
        }
    }

    pub fn into_router(self) -> Router {
        Router::new()
            .route("/daemon/memory/v1/overview", routing::get(overview))
            .route("/daemon/memory/v1/search", routing::post(search))
            .route("/daemon/memory/v1/activity", routing::get(activity))
            .route("/daemon/memory/v1/records", routing::get(records))
            .route("/daemon/memory/v1/records/{id}", routing::get(record))
            .route("/daemon/memory/v1/entity", routing::get(entity))
            .route("/daemon/memory/v1/entities", routing::get(entity_search))
            .route(
                "/daemon/memory/v1/watches",
                routing::post(create_watch).get(list_watches),
            )
            .route(
                "/daemon/memory/v1/watches/{id}/cancel",
                routing::post(cancel_watch),
            )
            .route(
                "/daemon/memory/v1/inbox/setup/prepare",
                routing::post(setup_preview),
            )
            .route(
                "/daemon/memory/v1/inbox/setup/commit",
                routing::post(setup_commit),
            )
            .route(
                "/daemon/memory/v1/changes/prepare",
                routing::post(prepare_change),
            )
            .route(
                "/daemon/memory/v1/changes/{id}",
                routing::get(change_status),
            )
            .route(
                "/daemon/memory/v1/changes/{id}/commit",
                routing::post(commit_change),
            )
            .route(
                "/daemon/memory/v1/changes/{id}/discard",
                routing::post(discard_change),
            )
            .route(
                "/daemon/memory/v1/agents",
                routing::get(list_agents).post(create_agent),
            )
            .route(
                "/daemon/memory/v1/agents/{target}/revoke",
                routing::post(revoke_agent),
            )
            .route(
                "/daemon/memory/v1/backfill",
                routing::get(list_backfill).post(run_backfill),
            )
            .layer(DefaultBodyLimit::max(MAX_CONTROL_RPC_BYTES))
            .with_state(self)
    }
}

fn respond<T: Serialize>(result: Result<T, BoxError>) -> Reply {
    paged(result.map(|value| (value, None)))
}

fn paged<T: Serialize>(result: Result<(T, Option<String>), BoxError>) -> Reply {
    match result {
        Ok((value, next_cursor)) => ok(json!(value), next_cursor),
        Err(error) => service_error(error),
    }
}

fn watch_reply(result: Result<anda_brain::runtime_api::RecordWatch, BoxError>) -> Reply {
    respond(result.map(|watch| json!({"schema_version":1,"watch":watch})))
}

fn service_error(err: BoxError) -> Reply {
    if let Some(native) = err.downcast_ref::<anda_brain::runtime_api::RuntimeError>() {
        use anda_brain::runtime_api::RuntimeError;
        let (status, code) = match native {
            RuntimeError::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized"),
            RuntimeError::Forbidden => (StatusCode::FORBIDDEN, "forbidden"),
            RuntimeError::NotFound => (StatusCode::NOT_FOUND, "not_found"),
            RuntimeError::Conflict(_) => (StatusCode::CONFLICT, "revision_conflict"),
            RuntimeError::Invalid(_) => (StatusCode::BAD_REQUEST, "invalid_request"),
            _ => (StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
        };
        return (
            status,
            error(
                code,
                "The native memory runtime could not authorize or complete this request.",
            ),
        );
    }
    match err.to_string().as_str() {
        "external_config_override" => (
            StatusCode::CONFLICT,
            error(
                "external_config_override",
                "BRAIN_RUNTIME_CONFIG overrides config.yaml. Update that deployment configuration explicitly.",
            ),
        ),
        "custom_runtime_config" | "runtime_file_exists" => (
            StatusCode::CONFLICT,
            error(
                "custom_runtime_config",
                "Existing runtime configuration was preserved. Merge the inbox configuration explicitly.",
            ),
        ),
        "revision_conflict" | "idempotency_conflict" | "preview_expired" => (
            StatusCode::CONFLICT,
            error(
                "revision_conflict",
                "The preview changed or expired. Review a new preview before confirming.",
            ),
        ),
        "unsupported_scope" | "unsupported_correction" => (
            StatusCode::UNPROCESSABLE_ENTITY,
            error(
                "unsupported_scope",
                "The complete source or change scope could not be verified.",
            ),
        ),
        "invalid_agent" => (
            StatusCode::BAD_REQUEST,
            error(
                "invalid_agent",
                "An agent client is 1-40 lowercase letters, digits, '.', '_' or '-', its name at most 64 characters, and a grant lasts 1-3650 days.",
            ),
        ),
        "agent_not_found" => (
            StatusCode::NOT_FOUND,
            error(
                "agent_not_found",
                "No active agent grant has this id or client.",
            ),
        ),
        "agent_capacity" => (
            StatusCode::CONFLICT,
            error(
                "agent_capacity",
                "At most 32 agent grants may be active; revoke one first.",
            ),
        ),
        "memory_change_pending" => (
            StatusCode::CONFLICT,
            error(
                "memory_change_pending",
                "Another memory change is still reconciling.",
            ),
        ),
        "backfill_in_progress" => (
            StatusCode::CONFLICT,
            error(
                "backfill_in_progress",
                "Another memory backfill is already in progress.",
            ),
        ),
        "backfill_not_found" => (
            StatusCode::NOT_FOUND,
            error(
                "backfill_not_found",
                "No rejected formation backlog was found for that conversation.",
            ),
        ),
        "capacity" => (
            StatusCode::TOO_MANY_REQUESTS,
            error("capacity", "Too many memory requests are in progress."),
        ),
        "payload_too_large" => (
            StatusCode::PAYLOAD_TOO_LARGE,
            error("payload_too_large", "Query exceeds 8192 UTF-8 bytes."),
        ),
        "search_result_unknown" => (
            StatusCode::SERVICE_UNAVAILABLE,
            error(
                "search_result_unknown",
                "No complete search result was received. A new search may incur another model charge.",
            ),
        ),
        "invalid_request" => (
            StatusCode::BAD_REQUEST,
            error("invalid_request", "Invalid memory request."),
        ),
        "invalid_cursor" => (
            StatusCode::CONFLICT,
            error("invalid_cursor", "Refresh from the first page."),
        ),
        "not_found" => (
            StatusCode::NOT_FOUND,
            error("not_found", "Memory record not found."),
        ),
        "entity_not_found" => (
            StatusCode::NOT_FOUND,
            error("not_found", "No memory you can see is about this entity."),
        ),
        "unsupported_capability" => (
            StatusCode::SERVICE_UNAVAILABLE,
            error(
                "unsupported_capability",
                "This memory capability is not installed.",
            ),
        ),
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            error("service_unavailable", "Memory data could not be read."),
        ),
    }
}

fn invalid(message: &str) -> Response {
    reply((StatusCode::BAD_REQUEST, error("invalid_request", message)))
}

fn from_json<T>(
    body: Result<Json<T>, JsonRejection>,
    into: impl FnOnce(T) -> MemoryRequest,
) -> Result<MemoryRequest, Response> {
    body.map(|Json(body)| into(body)).map_err(|rejection| {
        let (status, reason) = if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            (StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large")
        } else {
            (StatusCode::BAD_REQUEST, "invalid_request")
        };
        reply((
            status,
            error(reason, "Invalid or oversized memory request."),
        ))
    })
}

fn from_query<T>(
    query: Result<Query<T>, QueryRejection>,
    into: impl FnOnce(T) -> MemoryRequest,
    message: &str,
) -> Result<MemoryRequest, Response> {
    query
        .map(|Query(query)| into(query))
        .map_err(|_| invalid(message))
}

/// Serves one HTTP route: identity first, then the input the route's
/// extractors produced. Every route but the caller's own activity is the
/// owner's.
async fn serve(
    state: &MemoryApiState,
    headers: &HeaderMap,
    owner_only: bool,
    request: Result<MemoryRequest, Response>,
) -> Response {
    let identity = if owner_only {
        state.authorize(headers)
    } else {
        state.authenticate(headers)
    };
    let (caller, token) = match identity {
        Ok(identity) => identity,
        Err(rejected) => return reply(rejected),
    };
    match request {
        Ok(request) => reply(state.execute(caller, token, request).await),
        Err(response) => response,
    }
}

async fn owner_route(
    state: &MemoryApiState,
    headers: &HeaderMap,
    request: Result<MemoryRequest, Response>,
) -> Response {
    serve(state, headers, true, request).await
}

async fn overview(
    State(state): State<MemoryApiState>,
    headers: HeaderMap,
    query: Result<Query<EmptyQuery>, QueryRejection>,
) -> Response {
    let request = from_query(
        query,
        |_| MemoryRequest::Overview,
        "The overview accepts no query parameters.",
    );
    owner_route(&state, &headers, request).await
}

async fn search(
    State(state): State<MemoryApiState>,
    headers: HeaderMap,
    body: Result<Json<SearchRequest>, JsonRejection>,
) -> Response {
    let request = from_json(body, MemoryRequest::Search);
    owner_route(&state, &headers, request).await
}

async fn activity(
    State(state): State<MemoryApiState>,
    headers: HeaderMap,
    query: Result<Query<ActivityQuery>, QueryRejection>,
) -> Response {
    let request = from_query(query, MemoryRequest::Activity, "Invalid activity query.");
    serve(&state, &headers, false, request).await
}

async fn records(
    State(state): State<MemoryApiState>,
    headers: HeaderMap,
    query: Result<Query<RecordQuery>, QueryRejection>,
) -> Response {
    let request = from_query(query, MemoryRequest::Records, "Invalid memory query.");
    owner_route(&state, &headers, request).await
}

async fn record(
    State(state): State<MemoryApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    owner_route(&state, &headers, Ok(MemoryRequest::Record(id))).await
}

async fn entity(
    State(state): State<MemoryApiState>,
    headers: HeaderMap,
    query: Result<Query<EntityQuery>, QueryRejection>,
) -> Response {
    let request = from_query(query, MemoryRequest::Entity, "Invalid entity query.");
    owner_route(&state, &headers, request).await
}

async fn entity_search(
    State(state): State<MemoryApiState>,
    headers: HeaderMap,
    query: Result<Query<EntitySearchQuery>, QueryRejection>,
) -> Response {
    let request = from_query(query, MemoryRequest::EntitySearch, "Invalid entity search.");
    owner_route(&state, &headers, request).await
}

async fn create_watch(
    State(state): State<MemoryApiState>,
    headers: HeaderMap,
    body: Result<Json<WatchRequest>, JsonRejection>,
) -> Response {
    let request = from_json(body, MemoryRequest::Watch);
    owner_route(&state, &headers, request).await
}

async fn list_watches(
    State(state): State<MemoryApiState>,
    headers: HeaderMap,
    query: Result<Query<WatchQuery>, QueryRejection>,
) -> Response {
    let request = from_query(query, MemoryRequest::Watches, "Invalid watch query.");
    owner_route(&state, &headers, request).await
}

async fn cancel_watch(
    State(state): State<MemoryApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    owner_route(&state, &headers, Ok(MemoryRequest::CancelWatch(id))).await
}

async fn setup_preview(State(state): State<MemoryApiState>, headers: HeaderMap) -> Response {
    owner_route(&state, &headers, Ok(MemoryRequest::SetupPrepare)).await
}

async fn setup_commit(
    State(state): State<MemoryApiState>,
    headers: HeaderMap,
    body: Result<Json<CommitRequest>, JsonRejection>,
) -> Response {
    let request = from_json(body, MemoryRequest::SetupCommit);
    owner_route(&state, &headers, request).await
}

async fn prepare_change(
    State(state): State<MemoryApiState>,
    headers: HeaderMap,
    body: Result<Json<ChangeRequest>, JsonRejection>,
) -> Response {
    let request = from_json(body, MemoryRequest::ChangePrepare);
    owner_route(&state, &headers, request).await
}

async fn commit_change(
    State(state): State<MemoryApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<CommitRequest>, JsonRejection>,
) -> Response {
    let request = from_json(body, |body| MemoryRequest::ChangeCommit(id, body));
    owner_route(&state, &headers, request).await
}

async fn change_status(
    State(state): State<MemoryApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    owner_route(&state, &headers, Ok(MemoryRequest::ChangeStatus(id))).await
}

async fn discard_change(
    State(state): State<MemoryApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    owner_route(&state, &headers, Ok(MemoryRequest::ChangeDiscard(id))).await
}

async fn list_agents(State(state): State<MemoryApiState>, headers: HeaderMap) -> Response {
    owner_route(&state, &headers, Ok(MemoryRequest::Agents)).await
}

async fn create_agent(
    State(state): State<MemoryApiState>,
    headers: HeaderMap,
    body: Result<Json<GrantRequest>, JsonRejection>,
) -> Response {
    let request = from_json(body, MemoryRequest::AgentCreate);
    owner_route(&state, &headers, request).await
}

async fn revoke_agent(
    State(state): State<MemoryApiState>,
    headers: HeaderMap,
    Path(target): Path<String>,
) -> Response {
    owner_route(&state, &headers, Ok(MemoryRequest::AgentRevoke(target))).await
}

async fn list_backfill(
    State(state): State<MemoryApiState>,
    headers: HeaderMap,
    query: Result<Query<EmptyQuery>, QueryRejection>,
) -> Response {
    let request = from_query(
        query,
        |_| MemoryRequest::BackfillList,
        "Backfill list accepts no query parameters.",
    );
    owner_route(&state, &headers, request).await
}

async fn run_backfill(
    State(state): State<MemoryApiState>,
    headers: HeaderMap,
    body: Result<Json<BackfillRequest>, JsonRejection>,
) -> Response {
    let request = from_json(body, MemoryRequest::BackfillRun);
    owner_route(&state, &headers, request).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{brain::Client, identity::Ed25519Key};
    use std::{collections::BTreeMap, sync::Arc, time::Duration};

    fn fixture() -> (MemoryApiState, Ed25519Key, Ed25519Key) {
        let owner = Ed25519Key::new([71; 32]);
        let other = Ed25519Key::new([72; 32]);
        let app = AppState {
            engines: Arc::new(BTreeMap::new()),
            default_engine: owner.id(),
            start_time_ms: 0,
            extra_info: Arc::new(BTreeMap::new()),
            ed25519_pubkeys: Arc::new(vec![owner.pubkey().into(), other.pubkey().into()]),
        };
        (
            MemoryApiState {
                app,
                owner: owner.id(),
                service: MemoryService::new(Client::new("http://127.0.0.1:0".into(), None)),
                bot: None,
            },
            owner,
            other,
        )
    }
    fn headers(key: &Ed25519Key, expired: bool) -> HeaderMap {
        let mut claims = crate::identity::expiring_claims(Duration::from_secs(60)).unwrap();
        if expired {
            claims.issued_at = Some(1i64.into());
            claims.expiration = Some(2i64.into());
        }
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::AUTHORIZATION,
            format!("Bearer {}", key.sign_cwt(claims).unwrap())
                .parse()
                .unwrap(),
        );
        headers
    }
    #[tokio::test]
    async fn memory_api_ws_checks_identity_before_payload_limits_and_search_budget() {
        let (state, owner, _) = fixture();
        let oversized = json!([{"query":"x".repeat(70*1024)}]);
        assert_eq!(
            state
                .websocket_dispatch(&HeaderMap::new(), "memory_search", oversized.clone())
                .await["error"]["code"],
            "unauthorized"
        );
        assert_eq!(
            state
                .websocket_dispatch(&headers(&owner, false), "memory_search", oversized)
                .await["error"]["code"],
            "payload_too_large"
        );
        assert_eq!(
            state
                .websocket_dispatch(
                    &headers(&owner, false),
                    "memory_search",
                    json!([{"query":"x","budget":{"tokenizer":"unknown"}}])
                )
                .await["error"]["code"],
            "invalid_request"
        );
    }
    #[tokio::test]
    async fn memory_api_checks_owner_and_expiration_on_every_ws_request() {
        let (state, owner, other) = fixture();
        assert!(state.authorize(&headers(&owner, false)).is_ok());
        assert_eq!(
            state.authorize(&HeaderMap::new()).unwrap_err().0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            state.authorize(&headers(&other, false)).unwrap_err().0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            state
                .websocket_dispatch(&headers(&owner, true), "memory_overview", json!([]))
                .await["error"]["code"],
            "unauthorized"
        );
        assert_eq!(
            state
                .websocket_dispatch(
                    &headers(&owner, false),
                    "memory_overview",
                    json!([{"caller":"forged"}])
                )
                .await["error"]["code"],
            "invalid_request"
        );
    }
    #[tokio::test]
    async fn memory_api_http_matches_ws_and_rejects_extra_query_fields() {
        let (state, owner, other) = fixture();
        let url = crate::test_support::spawn_http_mock(state.into_router()).await;
        let client = crate::util::http_client::new_reqwest_client();
        for (headers, status) in [
            (HeaderMap::new(), 401),
            (headers(&other, false), 403),
            (headers(&owner, true), 401),
        ] {
            let response = client
                .get(format!("{url}/daemon/memory/v1/overview"))
                .headers(headers)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), status);
            assert!(response.json::<Value>().await.unwrap()["error"]["code"].is_string());
        }
        let response = client
            .get(format!("{url}/daemon/memory/v1/overview?caller=forged"))
            .headers(headers(&owner, false))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        // Every JSON route reports an oversized body the same way.
        let response = client
            .post(format!("{url}/daemon/memory/v1/watches"))
            .headers(headers(&owner, false))
            .json(&json!({"operation_id":"x".repeat(70 * 1024),"record_id":"A-1"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        // Activity alone admits other callers, and only for a conversation.
        for (path, status) in [("activity", 403), ("activity?conversation=1", 503)] {
            let response = client
                .get(format!("{url}/daemon/memory/v1/{path}"))
                .headers(headers(&other, false))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), status, "{path}");
        }
    }

    #[tokio::test]
    async fn memory_entity_requires_the_owner_and_a_well_formed_query() {
        let (state, owner, other) = fixture();
        let auth = headers(&owner, false);
        assert_eq!(
            state
                .websocket_dispatch(&headers(&other, false), "memory_entity", json!([{}]))
                .await["error"]["code"],
            "forbidden"
        );
        for (method, params) in [
            ("memory_entity", json!([{"id":"C-1","caller":"forged"}])),
            ("memory_entity", json!([])),
            ("memory_entity_search", json!([{"query":"x","limit":5}])),
        ] {
            assert_eq!(
                state.websocket_dispatch(&auth, method, params).await["error"]["code"],
                "invalid_request"
            );
        }
        // This service has no embedded Brain to read entities from.
        for (method, params) in [
            ("memory_entity", json!([{"id":null}])),
            ("memory_entity_search", json!([{"query":"x"}])),
        ] {
            assert_eq!(
                state.websocket_dispatch(&auth, method, params).await["error"]["code"],
                "unsupported_capability"
            );
        }
        let url = crate::test_support::spawn_http_mock(state.into_router()).await;
        let client = crate::util::http_client::new_reqwest_client();
        for (path, headers, status) in [
            ("entity?id=C-1", headers(&other, false), 403),
            ("entity?id=C-1&caller=forged", auth.clone(), 400),
            ("entities?query=x", headers(&other, false), 403),
            ("entities?query=x", auth.clone(), 503),
        ] {
            let response = client
                .get(format!("{url}/daemon/memory/v1/{path}"))
                .headers(headers)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), status, "{path}");
        }
    }

    #[tokio::test]
    async fn memory_agent_grants_are_owner_only_and_round_trip() {
        use crate::brain::{
            Journal,
            agents::{AgentAccess, AgentGrants, AgentScope, GrantRequest},
        };
        let (mut state, owner, other) = fixture();
        let db = crate::test_support::memory_db("memory_api_agents").await;
        let conversations = Arc::new(
            crate::engine::ConversationsTool::connect(db.clone(), "bot".into(), "/tmp".into())
                .await
                .unwrap(),
        );
        let client = Client::new("http://127.0.0.1:0".into(), None);
        state.service = MemoryService::new(client.clone()).with_agents(AgentAccess::new(
            AgentGrants::load(Journal::new(db.object_store()))
                .await
                .unwrap(),
            client,
            conversations,
            owner.id(),
        ));
        let auth = headers(&owner, false);
        assert_eq!(
            state
                .websocket_dispatch(&headers(&other, false), "memory_agents", json!([]))
                .await["error"]["code"],
            "forbidden"
        );
        assert_eq!(
            state
                .websocket_dispatch(
                    &auth,
                    "memory_agent_create",
                    json!([{"client":"Claude Code","scope":"read"}])
                )
                .await["error"]["code"],
            "invalid_agent"
        );
        let created = state
            .websocket_dispatch(
                &auth,
                "memory_agent_create",
                json!([{"client":"cursor","scope":"read"}]),
            )
            .await;
        assert_eq!(created["result"]["grant"]["name"], "Cursor", "{created}");

        // The CLI's client reads the same routes, refusals included.
        let url = crate::test_support::spawn_http_mock(state.into_router()).await;
        let mut claims = crate::identity::expiring_claims(Duration::from_secs(60)).unwrap();
        claims.audience = Some("*".into());
        let cli = crate::gateway::Client::new(url.clone(), owner.sign_cwt(claims).unwrap());
        let issued = cli
            .memory_agent_create(&GrantRequest {
                client: "codex".into(),
                name: None,
                scope: AgentScope::Write,
                days: Some(7),
            })
            .await
            .unwrap();
        assert!(issued.token.starts_with("anda_mem_"));
        assert_eq!(issued.grant.name, "Codex");
        let listed = cli.memory_agents().await.unwrap();
        assert_eq!(listed.items.len(), 2);
        assert!(
            !serde_json::to_string(&listed)
                .unwrap()
                .contains(&issued.token)
        );
        let revoked = cli.memory_agent_revoke("codex").await.unwrap();
        assert_eq!(revoked.revoked[0].id, issued.grant.id);
        assert_eq!(
            cli.memory_agent_revoke("codex")
                .await
                .unwrap_err()
                .to_string(),
            "No active agent grant has this id or client."
        );
        let response = crate::util::http_client::new_reqwest_client()
            .get(format!("{url}/daemon/memory/v1/agents"))
            .headers(headers(&other, false))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn memory_search_preserves_validation_and_unknown_result_errors() {
        let (mut state, owner, _) = fixture();
        let brain = axum::Router::new().route(
            "/recall_structured",
            axum::routing::post(|| async {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"error":"accepted work result unavailable"})),
                )
            }),
        );
        let brain_url = crate::test_support::spawn_http_mock(brain).await;
        state.service = MemoryService::new(Client::new(brain_url, None));
        let auth = headers(&owner, false);
        assert_eq!(
            state
                .websocket_dispatch(&auth, "memory_search", json!([{"query":"x"}]))
                .await["error"]["code"],
            "search_result_unknown"
        );
        assert_eq!(
            state
                .websocket_dispatch(&auth, "memory_search", json!([{"query":"中".repeat(3000)}]))
                .await["error"]["code"],
            "payload_too_large"
        );

        let api_url = crate::test_support::spawn_http_mock(state.into_router()).await;
        let response = crate::util::http_client::new_reqwest_client()
            .post(format!("{api_url}/daemon/memory/v1/search"))
            .headers(auth)
            .json(&json!({"query":"中".repeat(3000)}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"]["code"],
            "payload_too_large"
        );
    }

    #[tokio::test]
    async fn memory_backfill_routes_require_owner_and_validate_requests() {
        let (mut state, owner, other) = fixture();
        let http_client = crate::util::http_client::new_reqwest_client();
        let store = Arc::new(object_store::memory::InMemory::new());
        let brain = crate::brain::Brain::new(
            store.clone(),
            crate::brain::BrainConfig {
                managers: vec![owner.pubkey()],
                http_client: http_client.clone(),
                models: Arc::new(anda_engine::model::Models::default()),
                runtime_config: None,
                auto_sleep: Default::default(),
            },
        )
        .await
        .unwrap();
        let journal = crate::brain::Journal::new(store);
        let host = crate::brain::Host::new(brain.state.clone(), None)
            .unwrap()
            .with_journal(journal.clone());
        let client = Client::new("http://127.0.0.1:0".into(), None)
            .with_http_client(http_client.clone())
            .with_host(host, journal.clone());
        let db = crate::test_support::memory_db("memory_api_backfill").await;
        let conversations =
            crate::engine::ConversationsTool::connect(db.clone(), "bot".into(), "/tmp".into())
                .await
                .unwrap();
        let mut conversation = anda_engine::memory::Conversation {
            user: owner.id(),
            messages: (0..20)
                .map(|i| {
                    json!(anda_core::Message {
                        role: "assistant".into(),
                        content: vec![anda_core::ContentPart::Text {
                            text: format!("msg {i}")
                        }],
                        ..Default::default()
                    })
                })
                .collect(),
            ..Default::default()
        };
        let conv_id = conversations
            .conversations
            .add_conversation(anda_engine::memory::ConversationRef::from(&conversation))
            .await
            .unwrap();
        conversation._id = conv_id;
        journal
            .write(
                &format!("formation/{conv_id}/0"),
                &crate::brain::FormationSubmission {
                    bot_conversation: conv_id,
                    window_start: 0,
                    window_end: 20,
                    submitted_at: 1_790_000_000_000,
                    observed_at: None,
                    brain_conversation: None,
                    state: crate::brain::FormationState::Failed,
                    error: Some("a staged source holds 1..=16 messages".into()),
                    provenance: Some(crate::brain::FormationProvenance {
                        policy_revision: None,
                        version: 1,
                        caller: owner.id().to_string(),
                        session: Some("sess-1".into()),
                        source_identity: None,
                        source: "cli:test".into(),
                        reply_target: None,
                        thread: None,
                        external_user: false,
                        counterparty: Some("$self".into()),
                        source_messages: Vec::new(),
                        input_digest: None,
                    }),
                    updated_at: None,
                    failure_stage: Some(crate::brain::FormationFailure::SubmissionRejected),
                    receipt_ref: None,
                    attempt: 1,
                },
            )
            .await
            .unwrap();
        let bot = Arc::new(crate::engine::AndaBot::new(
            client,
            Arc::new(anda_engine::model::Models::default()),
            std::env::temp_dir(),
            Arc::new(conversations),
            Arc::new(crate::engine::ResourceStore::connect(db).await.unwrap()),
            vec![],
            vec![],
            crate::engine::SkillLibrary::for_test(
                std::env::temp_dir().join("memory_api_backfill_home"),
            ),
            Arc::new(crate::engine::ChromeBrowserTool::tabs(Arc::new(
                crate::engine::BrowserBridge::new(),
            ))),
            None,
            None,
            vec![],
        ));
        state.bot = Some(bot);

        let url = crate::test_support::spawn_http_mock(state.into_router()).await;
        let owner_headers = headers(&owner, false);
        let other_headers = headers(&other, false);

        // Non-owner is forbidden for both listing and running backfill.
        let forbidden_get = http_client
            .get(format!("{url}/daemon/memory/v1/backfill"))
            .headers(other_headers.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(forbidden_get.status(), StatusCode::FORBIDDEN);
        let forbidden_post = http_client
            .post(format!("{url}/daemon/memory/v1/backfill"))
            .headers(other_headers)
            .json(&json!({"all": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(forbidden_post.status(), StatusCode::FORBIDDEN);

        // Empty or contradictory request body is rejected with 400.
        let bad = http_client
            .post(format!("{url}/daemon/memory/v1/backfill"))
            .headers(owner_headers.clone())
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

        // Owner lists the rejected conversation, then submits it explicitly.
        let listed = http_client
            .get(format!("{url}/daemon/memory/v1/backfill"))
            .headers(owner_headers.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(listed.status(), StatusCode::OK);
        let listed_json: Value = listed.json().await.unwrap();
        assert_eq!(listed_json["result"]["items"].as_array().unwrap().len(), 1);
        assert_eq!(listed_json["result"]["items"][0]["conversation"], conv_id);
        assert_eq!(listed_json["result"]["items"][0]["estimated_windows"], 2);

        let ran = http_client
            .post(format!("{url}/daemon/memory/v1/backfill"))
            .headers(owner_headers)
            .json(&json!({"conversation": conv_id}))
            .send()
            .await
            .unwrap();
        assert_eq!(ran.status(), StatusCode::OK);
        let ran_json: Value = ran.json().await.unwrap();
        assert_eq!(ran_json["result"]["submitted"], 1);
        assert_eq!(ran_json["result"]["windows"], 2);
        assert_eq!(ran_json["result"]["remaining"], 0);
    }
}
