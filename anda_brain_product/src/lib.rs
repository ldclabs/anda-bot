//! KIP 2.0 Memory Product layer: embedded Brain host, durable journal, recall
//! client, rebuildable activity store, catalog/entity views, reversible
//! mutations, external agent memory grants, and memory service facade.

mod access;
pub mod activity;
pub mod agents;
mod attention;
pub mod catalog;
mod client;
pub mod entity;
mod host;
mod journal;
mod kip;
pub mod memory;
pub mod mutation;
pub mod product;
mod service;

pub use access::{MemoryAccess, MemoryEpoch};
pub use attention::*;
pub use client::*;
pub use host::*;
pub use journal::*;
pub use kip::http_kip_args;
pub use service::{InboxSetupProvider, MemoryService, SetupPreview};

pub const DEFAULT_SPACE_ID: &str = "anda_bot";

pub fn memory_tool_group() -> anda_core::ToolGroupInfo {
    anda_core::ToolGroupInfo {
        id: "memory".to_string(),
        title: "Memory & Brain Runtime".to_string(),
        description: "Recall long-term memory and interact with the durable Brain inbox, runtime status, and feedback.".to_string(),
        instructions: Some(
            "Use `recall_memory` for past knowledge missing from the current conversation. Use `brain_attention`, `brain_respond`, `brain_runtime_status`, and `brain_feedback` for durable owner inbox items and runtime diagnostics; external users cannot access the Brain runtime.".to_string(),
        ),
    }
}

pub(crate) fn install_default_crypto_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

#[cfg(test)]
pub(crate) mod test_support {
    use anda_db::{
        database::{AndaDB, DBConfig},
        storage::StorageConfig,
    };
    use axum::Router;
    use object_store::{ObjectStore, memory::InMemory};
    use serde_json::Value;
    use std::{collections::BTreeSet, sync::Arc};

    pub fn test_principal(seed: u8) -> anda_core::Principal {
        anda_core::Principal::self_authenticating([seed; 32])
    }

    pub fn new_reqwest_client() -> reqwest::Client {
        crate::install_default_crypto_provider();
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("test reqwest client")
    }

    pub async fn memory_db(name: &str) -> Arc<AndaDB> {
        db_on_object_store(Arc::new(InMemory::new()), name).await
    }

    pub async fn db_on_object_store(object_store: Arc<dyn ObjectStore>, name: &str) -> Arc<AndaDB> {
        let config = DBConfig {
            name: name.to_string(),
            description: format!("{name} test db"),
            storage: StorageConfig {
                cache_max_capacity: 1024,
                cache_max_bytes: None,
                compress_level: 1,
                object_chunk_size: 256 * 1024,
                bucket_overload_size: 256 * 1024,
                max_small_object_size: 1024 * 1024,
            },
            lock: None,
        };
        Arc::new(AndaDB::connect(object_store, config).await.unwrap())
    }

    pub async fn spawn_http_mock(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    pub fn assert_openai_strict_parameters(schema: &Value) {
        fn check(node: &Value, path: &str) {
            let Some(obj) = node.as_object() else {
                return;
            };
            for forbidden in ["oneOf", "anyOf", "allOf"] {
                assert!(
                    !obj.contains_key(forbidden),
                    "{path}: forbidden keyword `{forbidden}`"
                );
            }
            if let Some(props) = obj.get("properties").and_then(Value::as_object) {
                assert_eq!(
                    obj.get("additionalProperties"),
                    Some(&Value::Bool(false)),
                    "{path}: object must set additionalProperties: false"
                );
                let required: BTreeSet<&str> = obj
                    .get("required")
                    .and_then(Value::as_array)
                    .expect("required array")
                    .iter()
                    .filter_map(Value::as_str)
                    .collect();
                let keys: BTreeSet<&str> = props.keys().map(String::as_str).collect();
                assert_eq!(required, keys, "{path}: required must match properties");
                for (key, value) in props {
                    check(value, &format!("{path}.{key}"));
                }
            }
            if let Some(items) = obj.get("items") {
                check(items, &format!("{path}[]"));
            }
        }
        check(schema, "$");
    }
}
