use super::*;
use axum::{
    Json, Router,
    routing::{get, post},
};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio_util::sync::CancellationToken;

fn service(home: &Path) -> Arc<ChatGptService> {
    ChatGptService::open(
        home,
        &[3; 32],
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
    )
    .unwrap()
}

fn owner_api(service: Arc<ChatGptService>, home: &Path) -> (api::ChatGptApi, String) {
    let key = crate::identity::Ed25519Key::new([19; 32]);
    let mut claims = crate::identity::expiring_claims(Duration::from_secs(60)).unwrap();
    claims
        .extra
        .insert(crate::identity::iana::CWTClaimScope, "*");
    let token = key.sign_cwt(claims).unwrap();
    let api = api::ChatGptApi::for_setup(service, home.into(), key.id(), &key.pubkey());
    (api, token)
}

#[tokio::test]
async fn chatgpt_controls_are_owner_only_and_never_return_credentials() {
    let home = tempfile::tempdir().unwrap();
    let service = service(home.path());
    service.insert_connected_profile_for_testing("p").await;
    let (api, token) = owner_api(service, home.path());
    let base = crate::test_support::spawn_http_mock(api.router()).await;
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let path = format!("{base}/daemon/chatgpt");
    assert_eq!(
        http.post(&path)
            .json(&api::Request::Accounts)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    let result = http
        .post(&path)
        .bearer_auth(&token)
        .json(&api::Request::Accounts)
        .send()
        .await
        .unwrap();
    assert_eq!(result.status(), 200);
    let text = result.text().await.unwrap();
    assert!(!text.contains("access-1"));
    assert!(!text.contains("refresh-1"));
    assert!(!text.contains("id_token"));
    let result = http
        .post(&path)
        .bearer_auth(&token)
        .header("Origin", "chrome-extension://test")
        .json(&api::Request::TransferExport {
            profile_id: "p".into(),
            path: home.path().join("must-not-exist.json"),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(result.status(), 403);
    assert!(!home.path().join("must-not-exist.json").exists());
}

#[tokio::test]
async fn chatgpt_setup_activates_model_without_an_api_key_or_brain() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.yaml"),
        "model:\n  active: ''\n  providers: []\n",
    )
    .unwrap();
    let mut service = service(home.path());
    let base = crate::test_support::spawn_http_mock(Router::new().route(
        "/models",
        get(|| async {
            Json(serde_json::json!({
                "models": [{"slug": "test-model", "display_name": "Test model", "visibility": "list", "context_window": 500_000}]
            }))
        }),
    ))
    .await;
    Arc::get_mut(&mut service)
        .unwrap()
        .set_api_base_for_testing(base);
    service.insert_connected_profile_for_testing("p").await;
    let (api, token) = owner_api(service.clone(), home.path());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let cancel = CancellationToken::new();
    let task = tokio::spawn(setup::serve(api, addr, cancel.clone()));
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let base = format!("http://{addr}");
    for _ in 0..50 {
        if http
            .get(format!("{base}/daemon/status"))
            .send()
            .await
            .is_ok()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let state: serde_json::Value = http
        .get(format!("{base}/daemon/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(state["needs_setup"], true);
    assert!(state.get("setup_issues").is_none());
    assert_eq!(
        http.get(format!("{base}/daemon/config"))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::FORBIDDEN
    );
    let config: serde_json::Value = http
        .get(format!("{base}/daemon/config"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(config["setup_issues"], serde_json::json!(["model.active"]));
    let response = http
        .post(format!("{base}/daemon/chatgpt"))
        .bearer_auth(&token)
        .json(&api::Request::ModelSelect {
            profile_id: "p".into(),
            model: "test-model".into(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    assert!(
        tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    );
    let saved = std::fs::read_to_string(home.path().join("config.yaml")).unwrap();
    assert!(!saved.contains("access-1"));
    assert!(!saved.contains("refresh-1"));
    let config = crate::config::Config::from_contents(&saved).unwrap();
    assert!(config.setup_issues().is_empty());
    assert_eq!(config.model.active, "chatgpt:p:test-model");
    assert_eq!(config.model.providers[0].context_window, 500_000);
    assert!(!home.path().join("db").exists());
    assert_eq!(
        config
            .models_with_chatgpt(http, Some(service))
            .await
            .get_model()
            .unwrap()
            .model_name(),
        "chatgpt:p:test-model"
    );
}

#[tokio::test]
async fn chatgpt_model_selection_repairs_unknown_window_and_preserves_explicit_budget() {
    let home = tempfile::tempdir().unwrap();
    let mut service = service(home.path());
    let base = crate::test_support::spawn_http_mock(Router::new().route(
        "/models",
        get(|| async {
            Json(serde_json::json!({"models": [{
                "slug": "test-model", "display_name": "Test", "visibility": "list",
                "context_window": 500_000
            }]}))
        }),
    ))
    .await;
    Arc::get_mut(&mut service)
        .unwrap()
        .set_api_base_for_testing(base);
    service.insert_connected_profile_for_testing("p").await;
    let (api, _) = owner_api(service, home.path());
    for (configured, expected) in [(0, 500_000), (250_000, 250_000)] {
        let config = serde_json::json!({"model": {
            "active": "chatgpt:p:test-model", "providers": [{
                "family": "openai-response", "model": "test-model", "api_base": API_BASE,
                "auth": {"type": "chatgpt", "profile": "p"},
                "context_window": configured, "max_output": 8192, "labels": ["memory"],
                "disabled": true
            }]
        }});
        std::fs::write(
            home.path().join("config.yaml"),
            serde_saphyr::to_string(&config).unwrap(),
        )
        .unwrap();
        api.execute(api::Request::AccountSelect {
            profile_id: "p".into(),
        })
        .await
        .unwrap();
        let saved = crate::config::Config::from_file(&home.path().join("config.yaml"))
            .await
            .unwrap();
        let provider = &saved.model.providers[0];
        assert_eq!(provider.context_window, expected);
        assert_eq!(provider.max_output, 8192);
        assert_eq!(provider.labels, ["memory"]);
        assert!(!provider.disabled);
    }
}

#[tokio::test]
async fn chatgpt_legacy_window_uses_catalog_before_first_turn_compaction_check() {
    use anda_core::CompletionRequest;
    use anda_engine::engine::EngineBuilder;
    let home = tempfile::tempdir().unwrap();
    let mut service = service(home.path());
    let catalog_calls = Arc::new(AtomicUsize::new(0));
    let seen_catalog = catalog_calls.clone();
    let response_calls = Arc::new(AtomicUsize::new(0));
    let seen_responses = response_calls.clone();
    let base = crate::test_support::spawn_http_mock(
        Router::new()
            .route(
                "/models",
                get(move || {
                    seen_catalog.fetch_add(1, Ordering::SeqCst);
                    async {
                        Json(serde_json::json!({"models": [{
                            "slug": "test-model", "display_name": "Test", "visibility": "list",
                            "context_window": 500_000
                        }, {
                            "slug": "mini", "display_name": "Mini", "visibility": "list",
                            "context_window": null
                        }]}))
                    }
                }),
            )
            .route(
                "/responses",
                post(move || {
                    let input_tokens = if seen_responses.fetch_add(1, Ordering::SeqCst) == 0 {
                        125_000
                    } else {
                        410_000
                    };
                    async move {
                        let response = serde_json::json!({"type": "response.completed", "response": {
                            "id": "r", "created_at": 1, "model": "test-model", "status": "completed",
                            "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Done"}]}],
                            "usage": {"input_tokens": input_tokens, "output_tokens": 100, "total_tokens": input_tokens + 100}
                        }});
                        ([("content-type", "text/event-stream")], format!("data: {response}\n\n"))
                    }
                }),
            ),
    )
    .await;
    Arc::get_mut(&mut service)
        .unwrap()
        .set_api_base_for_testing(base);
    service.insert_connected_profile_for_testing("p").await;
    let providers = ["test-model", "mini"].map(|model| {
        serde_json::json!({
            "family": "openai-response", "model": model, "api_base": API_BASE,
            "auth": {"type": "chatgpt", "profile": "p"}, "context_window": 0
        })
    });
    let mut config = crate::config::Config::from_contents(
        &serde_saphyr::to_string(&serde_json::json!({"model": {
            "active": "chatgpt:p:test-model", "providers": providers
        }}))
        .unwrap(),
    )
    .unwrap();
    let models = config
        .models_with_chatgpt(service.http_client().clone(), Some(service.clone()))
        .await;
    let model = models.get_model().unwrap();
    assert_eq!(model.context_window, 500_000);
    assert_eq!(models.get("chatgpt:p:mini").unwrap().context_window, 0);
    assert_eq!(catalog_calls.load(Ordering::SeqCst), 1);
    let ctx = EngineBuilder::new().with_model(model).mock_ctx();
    let mut runner = ctx
        .completion_iter(
            CompletionRequest {
                prompt: "A short first turn".into(),
                ..Default::default()
            },
            vec![],
        )
        .unbound();
    assert!(runner.next().await.unwrap().is_some());
    assert_eq!(runner.current_usage().input_tokens, 125_000);
    assert!(!runner.needs_compaction_with(|| 0));
    runner.follow_up("Continue".to_string());
    assert!(runner.next().await.unwrap().is_some());
    assert!(runner.needs_compaction_with(|| 0));
    assert_eq!(response_calls.load(Ordering::SeqCst), 2);

    for provider in &mut config.model.providers {
        provider.context_window = 250_000;
    }
    let models = config
        .models_with_chatgpt(service.http_client().clone(), Some(service))
        .await;
    assert_eq!(models.get_model().unwrap().context_window, 250_000);
    assert_eq!(catalog_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn chatgpt_setup_template_presets_load_with_only_an_api_key() {
    let template = crate::config::Config::default_template();
    let count = crate::config::Config::from_contents(template)
        .unwrap()
        .model
        .providers
        .len();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    for index in 0..count {
        let mut config = crate::config::Config::from_contents(template).unwrap();
        let provider = &mut config.model.providers[index];
        provider.api_key = "test-onboarding-key".into();
        provider.disabled = false;
        config.model.active = provider.selection_id();
        assert!(config.setup_issues().is_empty(), "{}", config.model.active);
        let model = config.models(http.clone()).get_model().unwrap();
        assert_eq!(model.model_name(), config.model.active);
    }
}
