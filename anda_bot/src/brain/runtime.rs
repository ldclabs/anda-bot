use anda_core::{AgentOutput, BoxError, BoxPinFut, CompletionRequest, Json, ModelEffort};
use anda_db::{database::DBConfig, storage::StorageConfig, unix_ms};
use anda_engine::{
    management::{BaseManagement, Visibility},
    model::{CompletionFeaturesDyn, Model, Models},
};
use axum::{Router, routing};
use object_store::ObjectStore;
use std::sync::Arc;

use crate::{config, daemon::DB_CACHE_MAX_BYTES, identity::Ed25519PubKey};
use anda_brain::{agents::SELF_USER_ID, handler::*, space::AppState};

/// Dynamic completer proxy that resolves the current primary model from
/// `Arc<Models>` on every call. `anda_brain` snapshots `Models` when it loads a
/// `Space` (wrapping the completer inside its own concurrency semaphore), so
/// installing this proxy lets `RuntimeModels::reload_from_config` swap models
/// and credentials live without restarting the daemon.
struct LiveBrainCompleter(Arc<Models>);

impl CompletionFeaturesDyn for LiveBrainCompleter {
    fn model_name(&self) -> String {
        self.0
            .get_model()
            .map(|m| m.model_name())
            .unwrap_or_else(|| "unconfigured".into())
    }

    fn completion(&self, req: CompletionRequest) -> BoxPinFut<Result<AgentOutput, BoxError>> {
        let model = self.0.get_model();
        Box::pin(async move {
            // The model itself caps the output budget, and leaves one that
            // Brain did not set unset.
            model
                .ok_or("No model configured for Brain")?
                .completion(req)
                .await
        })
    }

    fn prune_unanswered_tool_calls(&self, history: &mut Vec<Json>, start: usize) {
        if let Some(model) = self.0.get_model() {
            model.completer.prune_unanswered_tool_calls(history, start);
        }
    }

    fn prune_tool_interactions(&self, history: &mut Vec<Json>) {
        if let Some(model) = self.0.get_model() {
            model.completer.prune_tool_interactions(history);
        }
    }

    fn prune_inline_media(&self, history: &mut Vec<Json>) {
        if let Some(model) = self.0.get_model() {
            model.completer.prune_inline_media(history);
        }
    }

    fn count_inline_media(&self, history: &[Json]) -> usize {
        self.0
            .get_model()
            .map_or(0, |model| model.completer.count_inline_media(history))
    }

    fn prune_oldest_inline_media(&self, history: &mut Vec<Json>, max_evict: usize) -> usize {
        self.0.get_model().map_or(0, |model| {
            model
                .completer
                .prune_oldest_inline_media(history, max_evict)
        })
    }

    fn prune_stale_tool_outputs(
        &self,
        history: &mut Vec<Json>,
        keep_recent: usize,
        min_bytes: usize,
        retain: &mut dyn FnMut(String) -> Option<String>,
    ) -> usize {
        self.0.get_model().map_or(0, |model| {
            model
                .completer
                .prune_stale_tool_outputs(history, keep_recent, min_bytes, retain)
        })
    }

    fn supports_tool_additions(&self, effort: Option<ModelEffort>) -> bool {
        self.0
            .get_model()
            .is_some_and(|model| model.completer.supports_tool_additions(effort))
    }
}

fn live_brain_models(source: Arc<Models>) -> Arc<Models> {
    let Some(initial) = source.get_model() else {
        return source;
    };
    let proxy = Models::default();
    let mut live = Model::new(Arc::new(LiveBrainCompleter(source)));
    // Brain keeps this for its lifetime; `RuntimeModels` warns when a reload
    // brings a smaller window.
    live.context_window = initial.context_window;
    proxy.set_model(live);
    Arc::new(proxy)
}

pub struct BrainConfig {
    pub managers: Vec<Ed25519PubKey>,
    /// The daemon's outbound client, shared with the Engine.
    pub http_client: reqwest::Client,
    pub models: Arc<Models>,
    pub runtime_config: Option<anda_brain::runtime_api::config::RuntimeConfig>,
    pub auto_sleep: anda_brain::space::AutoSleepConfig,
}

pub struct Brain {
    pub state: AppState,
}

impl Brain {
    pub async fn new(
        object_store: Arc<dyn ObjectStore>,
        cfg: BrainConfig,
    ) -> Result<Self, BoxError> {
        Self::new_with_secrets(object_store, cfg, |name| std::env::var(name).ok()).await
    }

    async fn new_with_secrets(
        object_store: Arc<dyn ObjectStore>,
        cfg: BrainConfig,
        resolve_secret: impl FnMut(&str) -> Option<String>,
    ) -> Result<Self, BoxError> {
        let management = Arc::new(BaseManagement {
            controller: SELF_USER_ID,
            managers: cfg.managers.iter().map(|k| k.id()).collect(),
            visibility: Visibility::Protected,
        });

        let db_config = DBConfig {
            name: "brain_db".to_string(),
            description: "Anda Brain database".to_string(),
            storage: StorageConfig {
                cache_max_capacity: 100000,
                cache_max_bytes: Some(DB_CACHE_MAX_BYTES),
                compress_level: 3,
                object_chunk_size: 256 * 1024,
                bucket_overload_size: 1024 * 1024,
                max_small_object_size: 1024 * 1024 * 10,
            },
            lock: None,
        };

        let admin = cfg
            .managers
            .first()
            .map(|k| k.id())
            .ok_or("At least one manager is required")?;
        let app_models = live_brain_models(cfg.models);
        let mut app_state = AppState::new(
            object_store,
            Arc::new(db_config),
            management.clone(),
            cfg.http_client,
            app_models,
            Arc::new(cfg.managers.into_iter().map(|k| k.into()).collect()),
            config::APP_NAME.to_string(),
            config::APP_VERSION.to_string(),
            0,
        )
        // Browser tokens exported before 0.13 name no audience. This Brain
        // serves the Bot's one Space to the Bot's own trusted users, so they
        // keep working without a re-export; signature, expiry, subject and
        // scope are still verified.
        .with_audience_free_cwt()
        .with_auto_sleep(cfg.auto_sleep);

        if let Some(runtime_config) = cfg.runtime_config {
            app_state = app_state.with_runtime_config(runtime_config, resolve_secret)?;
        }

        if let Err(error) = app_state.load_space(config::ANDA_BOT_SPACE_ID, true).await {
            if !matches!(
                error.downcast_ref::<anda_db::error::DBError>(),
                Some(anda_db::error::DBError::NotFound { .. })
            ) {
                return Err(error);
            }
            log::warn!(
                target: "brain",
                name = "brain";
                "Space '{}' not found, creating a new one",
                config::ANDA_BOT_SPACE_ID
            );
            app_state
                .admin_create_space(
                    admin,
                    admin,
                    config::ANDA_BOT_SPACE_ID.to_string(),
                    7,
                    unix_ms(),
                )
                .await?;
            log::warn!(
                target: "brain",
                name = "brain";
                "Space '{}' created successfully",
                config::ANDA_BOT_SPACE_ID
            );
            app_state
                .load_space(config::ANDA_BOT_SPACE_ID, true)
                .await?;
        }
        Ok(Self { state: app_state })
    }

    pub fn into_router(self) -> Router<()> {
        let app: Router<()> = Router::new()
            .route("/health", routing::get(get_health))
            .route("/v1/{space_id}/info", routing::get(get_info))
            .route("/v1/{space_id}/status", routing::get(get_info))
            .route(
                "/v1/{space_id}/formation_status",
                routing::get(get_formation_status),
            )
            .route("/v1/{space_id}/memory", routing::post(post_memory))
            .route(
                "/v1/{space_id}/memory/sources",
                routing::post(post_memory_source),
            )
            .route(
                "/v1/{space_id}/memory/sources/{source_ref}",
                routing::get(get_memory_source),
            )
            .route(
                "/v1/{space_id}/memory/receipts/{receipt_ref}",
                routing::get(get_memory_receipt),
            )
            .route(
                "/v1/{space_id}/memory/plans/{plan_ref}",
                routing::get(get_memory_plan),
            )
            .route(
                "/v1/{space_id}/memory/attention",
                routing::get(get_memory_attention),
            )
            .route(
                "/v1/{space_id}/memory_status",
                routing::get(get_memory_status),
            )
            .route("/v1/{space_id}/formation", routing::post(post_formation))
            .route("/v1/{space_id}/recall", routing::post(post_recall))
            .route(
                "/v1/{space_id}/recall_structured",
                routing::post(post_recall_structured),
            )
            .route("/v1/{space_id}/attention", routing::get(get_attention))
            .route(
                "/v1/{space_id}/attention/{id}/responses",
                routing::post(post_attention_response),
            )
            .route("/v1/{space_id}/outcomes", routing::post(post_outcome))
            .route(
                "/v1/{space_id}/runtime/status",
                routing::get(get_runtime_status),
            )
            .route(
                "/v1/{space_id}/maintenance",
                routing::post(post_maintenance),
            )
            .route(
                "/v1/{space_id}/execute_kip_readonly",
                routing::post(execute_kip_readonly),
            )
            .route(
                "/v1/{space_id}/get_or_init_user",
                routing::post(get_or_init_user),
            )
            .route(
                "/v1/{space_id}/conversations/{conversation_id}",
                routing::get(get_conversation),
            )
            .route(
                "/v1/{space_id}/conversations",
                routing::get(list_conversations),
            )
            .route(
                "/v1/{space_id}/management/space_tokens",
                routing::get(list_space_tokens),
            )
            .route(
                "/v1/{space_id}/management/add_space_token",
                routing::post(add_space_token),
            )
            .route(
                "/v1/{space_id}/management/revoke_space_token",
                routing::post(revoke_space_token),
            )
            .route(
                "/v1/{space_id}/management/update_space",
                routing::patch(update_space),
            )
            .route(
                "/v1/{space_id}/management/restart_formation",
                routing::patch(restart_formation),
            )
            .route(
                "/v1/{space_id}/management/space_byok",
                routing::patch(update_byok),
            )
            .route(
                "/v1/{space_id}/management/space_byok",
                routing::get(get_byok),
            )
            .route(
                "/admin/{space_id}/update_space_tier",
                routing::post(update_space_tier),
            )
            .route("/admin/create_space", routing::post(create_space))
            .with_state(self.state);
        app
    }
}

#[cfg(test)]
mod tests {
    mod integration;
    use super::*;
    use crate::identity::Ed25519Key;
    use crate::util::http_client::new_reqwest_client;
    use anda_engine::model::ModelConfig;
    use object_store::memory::InMemory;

    pub(super) fn brain_models() -> Arc<Models> {
        let models = Models::from_configs(
            &[ModelConfig {
                family: "openai".to_string(),
                model: "test-model".to_string(),
                api_base: "https://api.example.test/v1".to_string(),
                api_key: "sk-test".to_string(),
                ..Default::default()
            }],
            new_reqwest_client(),
        );
        let model = models.get("test-model").expect("test model");
        models.set_model(model);
        Arc::new(models)
    }

    #[tokio::test]
    async fn live_brain_model_leaves_an_unset_output_budget_unset() {
        #[derive(Clone, Default)]
        struct BudgetCompleter(Arc<parking_lot::Mutex<Vec<Option<usize>>>>);

        impl CompletionFeaturesDyn for BudgetCompleter {
            fn model_name(&self) -> String {
                "budget".to_string()
            }

            fn completion(
                &self,
                req: CompletionRequest,
            ) -> BoxPinFut<Result<AgentOutput, BoxError>> {
                self.0.lock().push(req.max_output_tokens);
                Box::pin(futures::future::ready(Ok(AgentOutput::default())))
            }
        }

        let budgets = BudgetCompleter::default();
        let mut model = Model::new(Arc::new(budgets.clone()));
        model.max_output = 100;
        let source = Models::default();
        source.set_model(model);
        let brain = live_brain_models(Arc::new(source)).get_model().unwrap();
        for max_output_tokens in [None, Some(1_000)] {
            brain
                .completion(CompletionRequest {
                    max_output_tokens,
                    ..Default::default()
                })
                .await
                .unwrap();
        }
        assert_eq!(*budgets.0.lock(), [None, Some(100)]);
    }

    #[tokio::test]
    async fn brain_creates_missing_space_and_builds_router() {
        let object_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let manager = Ed25519Key::new([9; 32]).pubkey();

        let brain = Brain::new(
            object_store,
            BrainConfig {
                managers: vec![manager],
                http_client: new_reqwest_client(),
                models: brain_models(),
                runtime_config: None,
                auto_sleep: Default::default(),
            },
        )
        .await
        .unwrap();

        // The space was created on first load and the router registers the
        // public API routes without panicking.
        let _router = brain.into_router();
    }

    #[tokio::test]
    async fn embedded_brain_accepts_browser_tokens_exported_before_audiences() {
        let owner = Ed25519Key::new([23; 32]);
        let brain = Brain::new(
            Arc::new(InMemory::new()),
            BrainConfig {
                managers: vec![owner.pubkey()],
                http_client: new_reqwest_client(),
                models: brain_models(),
                runtime_config: None,
                auto_sleep: Default::default(),
            },
        )
        .await
        .unwrap();
        // A pre-0.13 `anda browser token`: signed by a trusted user, no audience.
        let legacy = |key: &Ed25519Key| {
            let mut claims =
                crate::identity::expiring_claims(std::time::Duration::from_secs(60)).unwrap();
            claims
                .extra
                .insert(crate::identity::iana::CWTClaimScope, "*");
            key.sign_cwt(claims).unwrap()
        };
        let now_ms = anda_engine::unix_ms();
        let auth = brain
            .state
            .check_auth(
                &legacy(&owner),
                config::ANDA_BOT_SPACE_ID,
                anda_brain::types::TokenScope::Read,
                now_ms,
            )
            .unwrap();
        assert_eq!(auth.user, owner.id());
        // The signature is still what admits it.
        assert!(
            brain
                .state
                .check_auth(
                    &legacy(&Ed25519Key::new([24; 32])),
                    config::ANDA_BOT_SPACE_ID,
                    anda_brain::types::TokenScope::Read,
                    now_ms,
                )
                .is_err()
        );
    }

    #[tokio::test]
    async fn embedded_brain_kip2_client_and_graph_queries_use_real_nexus_shapes() {
        let key = Ed25519Key::new([17; 32]);
        let brain = Brain::new(
            Arc::new(InMemory::new()),
            BrainConfig {
                managers: vec![key.pubkey()],
                http_client: new_reqwest_client(),
                models: brain_models(),
                runtime_config: None,
                auto_sleep: Default::default(),
            },
        )
        .await
        .unwrap();
        let mut claims =
            crate::identity::expiring_claims(std::time::Duration::from_secs(60)).unwrap();
        claims.audience = Some("*".into());
        claims
            .extra
            .insert(crate::identity::iana::CWTClaimScope, "*");
        let token = key.sign_cwt(claims).unwrap();
        let space = brain
            .state
            .load_space(config::ANDA_BOT_SPACE_ID, true)
            .await
            .unwrap();
        let base_url = crate::test_support::spawn_http_mock(brain.into_router()).await;
        let client = crate::brain::Client::new(format!("{base_url}/v1/anda_bot"), Some(token));
        let primer = client.describe_primer().await.unwrap();
        assert!(primer.get("cognitive_identity").is_some());
        let person = client
            .user_info("contract-person".into(), Some("Contract Person".into()))
            .await
            .unwrap();
        assert_eq!(person["kind"], "concept");
        assert!(person["schema_ref"].as_str().unwrap().ends_with("/Person"));
        let id = person["id"].as_str().unwrap();
        // The browser submits these together. Single-operation checks cannot
        // catch a missing mandatory execution mode on a real KIP 2.0 batch.
        let mut batch = serde_json::json!({
            "kip": "2.0",
            "operations": [
                {"command": "LIST TYPES LIMIT 500"},
                {"command": "LIST PREDICATES LIMIT 500"}
            ]
        });
        let invalid: anda_kip::Request = serde_json::from_value(batch.clone()).unwrap();
        assert!(invalid.validate().is_err());
        batch["execution"] = serde_json::json!({"mode": "independent"});
        let valid: anda_kip::Request = serde_json::from_value(batch).unwrap();
        valid.validate().unwrap();
        let response = client.execute_kip_readonly(valid).await.unwrap();
        assert_eq!(response.status, anda_kip::TopLevelStatus::Succeeded);
        assert_eq!(response.results.len(), 2);
        for result in response.results {
            assert_eq!(result.status, anda_kip::OperationStatus::Succeeded);
            assert!(result.result.unwrap().is_array());
        }
        for command in [
            "LIST TYPES LIMIT 500".to_string(),
            "LIST PREDICATES LIMIT 500".to_string(),
            r#"FIND(?node) WHERE { ?node CONCEPT {type: "Person"} } LIMIT 12"#.to_string(),
            format!(
                r#"FIND(?link, ?o) WHERE {{ ?node CONCEPT {{id: "{id}"}} ?link (?node, ?predicate, ?o) }} LIMIT 180"#
            ),
            format!(
                r#"FIND(?s, ?link) WHERE {{ ?node CONCEPT {{id: "{id}"}} ?link (?s, ?predicate, ?node) }} LIMIT 180"#
            ),
            r#"SEARCH CONCEPT "Contract Person" LIMIT 32"#.to_string(),
        ] {
            let response = client
                .execute_kip_readonly(anda_kip::Request::single(&command))
                .await
                .unwrap();
            assert_eq!(
                response.status,
                anda_kip::TopLevelStatus::Succeeded,
                "{command}: {response:?}"
            );
            assert_eq!(
                response.results[0].status,
                anda_kip::OperationStatus::Succeeded
            );
            let value = response.first_result().unwrap();
            if command.starts_with("LIST") {
                assert!(
                    value
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|row| row["ref"].is_string() && row["local_name"].is_string())
                );
            } else if command.starts_with("SEARCH") {
                assert!(value["hits"].is_array());
                assert!(
                    value["hits"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|hit| hit["element"]["id"] == id)
                );
                assert!(value.get("search_context").is_some());
            }
        }
        space.close().await.unwrap();
    }

    #[tokio::test]
    async fn nonempty_graph_expansion_projects_real_nexus_tuples() {
        use anda_cognitive_nexus::{
            CognitiveNexus,
            nexus::DEFAULT_SPACE,
            schema::{PackageState, SchemaLock, SchemaPackage},
        };
        use anda_kip::{Executor, Request, TopLevelStatus};
        let db = crate::test_support::memory_db("graph_wire_contract").await;
        let nexus = CognitiveNexus::connect(db.clone()).await.unwrap();
        nexus
            .install_package(
                &SchemaPackage::parse(anda_cognitive_nexus::profiles::COGNITIVE_MEMORY).unwrap(),
                "test",
            )
            .await
            .unwrap();
        let mut lock = SchemaLock::default();
        lock.packages
            .insert("kip://profiles/cognitive-memory".into(), "2.0.0".into());
        lock.states.insert(
            "kip://profiles/cognitive-memory".into(),
            PackageState::Active,
        );
        nexus.activate_schema(DEFAULT_SPACE, lock).await.unwrap();
        let commands = [
            r#"DEFINE CONCEPT TYPE "ColorScheme" {description: "A display color scheme"}"#,
            r#"MUTATE {
                CREATE CONCEPT ?person { TYPE "Person" NAME "Graph Person" }
                CREATE CONCEPT ?preference { TYPE "ColorScheme" NAME "Dark mode" }
                ENSURE PROPOSITION ?p (?person, "prefers", ?preference)
            }"#,
            r#"FIND(?link, ?o) WHERE { ?node CONCEPT {name: "Graph Person"} ?link (?node, ?predicate, ?o) } LIMIT 180"#,
            r#"FIND(?s, ?link) WHERE { ?node CONCEPT {name: "Dark mode"} ?link (?s, ?predicate, ?node) } LIMIT 180"#,
        ];
        for (index, command) in commands.iter().enumerate() {
            let request = Request::single(*command);
            let response = nexus
                .execute(
                    anda_kip::parse_kip(command).unwrap(),
                    &request,
                    &request.operations[0],
                )
                .await;
            assert_eq!(
                response.status,
                TopLevelStatus::Succeeded,
                "{command}: {response:?}"
            );
            if index > 1 {
                let rows = response.first_result().unwrap().as_array().unwrap();
                assert_eq!(rows.len(), 1);
                let tuple = rows[0].as_array().unwrap();
                assert_eq!(tuple.len(), 2);
                let proposition = &tuple[if index == 2 { 0 } else { 1 }];
                let concept = &tuple[if index == 2 { 1 } else { 0 }];
                assert_eq!(proposition["kind"], "proposition");
                assert!(
                    proposition["predicate_ref"]
                        .as_str()
                        .unwrap()
                        .ends_with("/prefers")
                );
                assert!(proposition["subject"]["id"].is_string());
                assert!(proposition["object"]["id"].is_string());
                assert_eq!(concept["kind"], "concept");
                assert!(concept["schema_ref"].is_string());
            }
        }
        db.close().await.unwrap();
    }

    #[tokio::test]
    async fn brain_requires_at_least_one_manager() {
        let object_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());

        let err = Brain::new(
            object_store,
            BrainConfig {
                managers: Vec::new(),
                http_client: new_reqwest_client(),
                models: brain_models(),
                runtime_config: None,
                auto_sleep: Default::default(),
            },
        )
        .await
        .map(|_| ())
        .unwrap_err();
        assert!(err.to_string().contains("At least one manager"));
    }

    #[tokio::test]
    async fn live_brain_models_reflect_hot_reloaded_registry() {
        struct NamedCompleter(&'static str);
        impl CompletionFeaturesDyn for NamedCompleter {
            fn model_name(&self) -> String {
                self.0.into()
            }
            fn completion(&self, _: CompletionRequest) -> BoxPinFut<Result<AgentOutput, BoxError>> {
                let tag = self.0.to_string();
                Box::pin(futures::future::ready(Ok(AgentOutput {
                    content: tag,
                    ..Default::default()
                })))
            }
        }

        let source = Arc::new(Models::default());
        source.set_model(Model::new(Arc::new(NamedCompleter("model-v1"))));
        let snapshot = Models::from_clone(&live_brain_models(source.clone()));
        assert_eq!(snapshot.get_model().unwrap().model_name(), "model-v1");
        let out_v1 = snapshot
            .get_model()
            .unwrap()
            .completer
            .completion(CompletionRequest::default())
            .await
            .unwrap();
        assert_eq!(out_v1.content, "model-v1");

        let next = Models::default();
        next.set_model(Model::new(Arc::new(NamedCompleter("model-v2"))));
        source.replace(&next);

        assert_eq!(snapshot.get_model().unwrap().model_name(), "model-v2");
        let out_v2 = snapshot
            .get_model()
            .unwrap()
            .completer
            .completion(CompletionRequest::default())
            .await
            .unwrap();
        assert_eq!(out_v2.content, "model-v2");
    }

    #[test]
    fn live_brain_completer_forwards_inline_media_window_hooks() {
        struct MediaCompleter;
        impl CompletionFeaturesDyn for MediaCompleter {
            fn model_name(&self) -> String {
                "media".into()
            }
            fn completion(&self, _: CompletionRequest) -> BoxPinFut<Result<AgentOutput, BoxError>> {
                Box::pin(futures::future::ready(Ok(AgentOutput::default())))
            }
            fn count_inline_media(&self, history: &[Json]) -> usize {
                history.len() * 2
            }
            fn prune_oldest_inline_media(
                &self,
                history: &mut Vec<Json>,
                max_evict: usize,
            ) -> usize {
                let removed = history.len().min(max_evict);
                history.drain(..removed);
                removed
            }
        }

        let source = Arc::new(Models::default());
        source.set_model(Model::new(Arc::new(MediaCompleter)));
        let live = live_brain_models(source).get_model().unwrap();
        let mut history = vec![
            serde_json::json!("a"),
            serde_json::json!("b"),
            serde_json::json!("c"),
        ];
        assert_eq!(live.completer.count_inline_media(&history), 6);
        assert_eq!(live.completer.prune_oldest_inline_media(&mut history, 2), 2);
        assert_eq!(history, vec![serde_json::json!("c")]);
    }

    #[tokio::test]
    async fn embedded_brain_router_serves_health_and_memory_interface_routes() {
        let key = Ed25519Key::new([29; 32]);
        let brain = Brain::new(
            Arc::new(InMemory::new()),
            BrainConfig {
                managers: vec![key.pubkey()],
                http_client: new_reqwest_client(),
                models: Arc::new(Models::default()),
                runtime_config: None,
                auto_sleep: Default::default(),
            },
        )
        .await
        .unwrap();
        let mut claims =
            crate::identity::expiring_claims(std::time::Duration::from_secs(60)).unwrap();
        claims.audience = Some("*".into());
        claims
            .extra
            .insert(crate::identity::iana::CWTClaimScope, "*");
        let token = key.sign_cwt(claims).unwrap();
        let space = brain
            .state
            .load_space(config::ANDA_BOT_SPACE_ID, true)
            .await
            .unwrap();
        let base_url = crate::test_support::spawn_http_mock(brain.into_router()).await;
        let http = new_reqwest_client();

        let health: serde_json::Value = http
            .get(format!("{base_url}/health"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(health["status"], "ok");
        assert_eq!(health["name"], config::APP_NAME);
        assert_eq!(health["version"], config::APP_VERSION);

        // Model-free `recall({ mode: "resume" })` works on a Space with no model.
        let resume: serde_json::Value = http
            .post(format!("{base_url}/v1/anda_bot/memory"))
            .bearer_auth(&token)
            .json(&serde_json::json!({
                "kip_memory": "2.0",
                "operation": "recall",
                "input": { "mode": "resume", "detail": "brief" }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(resume["status"], "succeeded", "{resume}");
        assert!(resume["result"]["basis_ref"].is_string());

        // `stage` via `/v1/{space_id}/memory` captures a source and returns a handle.
        let staged: serde_json::Value = http
            .post(format!("{base_url}/v1/anda_bot/memory"))
            .bearer_auth(&token)
            .json(&serde_json::json!({
                "kip_memory": "2.0",
                "operation": "stage",
                "idempotency_key": "stage-route-test-1",
                "input": {
                    "content": "Prefer concise release notes.",
                    "kind": "message"
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(staged["status"], "succeeded", "{staged}");
        assert!(staged["result"]["source_ref"].is_string());
        space.close().await.unwrap();
    }
}
