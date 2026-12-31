//! Desktop transport state. Notifications invalidate caller-scoped snapshots;
//! they are deliberately coalesced, not a log of individual model tokens.
use anda_core::BoxError;
use futures::FutureExt;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha3::{Digest, Sha3_384};
use std::{
    collections::HashMap,
    future::Future,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};
use tokio::{io::AsyncWriteExt, sync::watch};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "lowercase")]
pub enum SubmissionState {
    Accepted,
    Completed,
    Failed,
    Unknown,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct AppCapabilities {
    pub state_invalidation: bool,
    pub submission_receipts: bool,
    pub computer_use_v1: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct ComputerWindowSelection {
    pub window_id: String,
    pub app_id: String,
    pub app_name: String,
    pub title: String,
    pub pid: u32,
    #[serde(default)]
    #[cfg_attr(test, ts(type = "number"))]
    pub process_start_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum LeaseScope {
    ObserveOnly,
    BackgroundEdit,
    InteractiveInput,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
#[allow(clippy::enum_variant_names)]
pub enum ModalityGrant {
    AxOnly,
    AxAndLocalOcr,
    AxOcrAndVision,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct ComputerGrantSubmit {
    pub grant_id: String,
    pub target: String,
    pub windows: Vec<ComputerWindowSelection>,
    pub scope: LeaseScope,
    pub modality: ModalityGrant,
    #[serde(default)]
    pub local_only: bool,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct AppInitialize {
    pub protocol_version: u32,
    pub instance_id: String,
    pub capabilities: AppCapabilities,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct StateChanged {
    pub instance_id: String,
    pub revision: String,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct AppSubmit {
    pub request_id: String,
    #[cfg_attr(test, ts(type = "unknown"))]
    pub input: anda_core::AgentInput,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub computer_grant: Option<ComputerGrantSubmit>,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SubmissionRead {
    pub source: String,
    pub request_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct PendingActionChoiceSnapshot {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub description: Option<String>,
    #[serde(default)]
    pub requires_input: bool,
}

/// One row of an approval card: a file, a message to send, a tool's arguments.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct PendingActionDetailSnapshot {
    pub label: String,
    #[cfg_attr(test, ts(type = "unknown"))]
    pub value: Value,
    pub format: String,
}

/// What an approval or choice card shows. It carries everything the chat card
/// does, so nobody approves something they cannot see.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct PendingActionSnapshot {
    pub action_id: String,
    pub session_id: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub conversation_id: u64,
    // `"tool_approval"` | `"choice"`
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub tool: Option<String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<PendingActionDetailSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub approve_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub deny_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub remember_label: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<PendingActionChoiceSnapshot>,
    #[cfg_attr(test, ts(type = "number"))]
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct LiveSessionSnapshot {
    pub session_id: String,
    pub source: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub conversation_id: u64,
    pub title: String,
    // `"thinking"` | `"working"` | `"waiting_approval"` | `"computer_use"`
    pub phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub model: Option<String>,
    #[cfg_attr(test, ts(type = "number"))]
    pub started_at_ms: u64,
    #[cfg_attr(test, ts(type = "number"))]
    pub active_at_ms: u64,
    #[cfg_attr(test, ts(type = "number"))]
    pub context_tokens: u64,
    #[cfg_attr(test, ts(type = "number"))]
    pub context_window: u64,
    #[cfg_attr(test, ts(type = "number"))]
    pub total_tokens: u64,
    pub has_goal: bool,
    #[cfg_attr(test, ts(type = "number"))]
    pub background_task_count: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_actions: Vec<PendingActionSnapshot>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStopRequest {
    pub session_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRespondActionRequest {
    pub action_id: String,
    #[serde(default)]
    pub conversation_id: u64,
    #[serde(default)]
    pub approve: Option<bool>,
    #[serde(default)]
    pub remember: Option<bool>,
    #[serde(default)]
    pub choice_id: Option<String>,
    #[serde(default)]
    pub choice_text: Option<String>,
}

pub struct AppEvents {
    pub instance: String,
    callers: Mutex<HashMap<String, watch::Sender<u64>>>,
    pub(super) speech: super::speech::Replies,
}

impl Default for AppEvents {
    fn default() -> Self {
        Self {
            instance: ic_auth_types::Xid::new().to_string(),
            callers: Mutex::new(HashMap::new()),
            speech: Default::default(),
        }
    }
}

impl AppEvents {
    pub fn subscribe(&self, caller: &str) -> watch::Receiver<u64> {
        let mut callers = self.callers.lock();
        callers.retain(|_, sender| sender.receiver_count() > 0);
        callers
            .entry(caller.to_owned())
            .or_insert_with(|| watch::channel(0).0)
            .subscribe()
    }

    pub fn changed(&self, caller: &str) {
        if let Some(sender) = self.callers.lock().get(caller) {
            sender.send_modify(|revision| *revision += 1);
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SubmissionReceipt {
    pub request_id: String,
    pub source: String,
    pub state: SubmissionState,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional, type = "unknown"))]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub error: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Record {
    schema: u32,
    digest: String,
    receipt: SubmissionReceipt,
}

/// The durable intent precedes execution. A process crash leaves `unknown` on
/// restart; we never re-enqueue that intent. A live duplicate joins the result.
pub struct Submissions {
    directory: PathBuf,
    active: Mutex<HashMap<String, watch::Receiver<SubmissionReceipt>>>,
    key_locks: Mutex<HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    dir_ready: AtomicBool,
    pruned: AtomicBool,
}

/// Receipts answer replays after a reconnect, which happen within minutes of
/// a submission. Older ones are removed once per process instead of piling up
/// one file per desktop message.
const RECEIPT_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// URL-safe SHA3-384 digest; Anda Desktop recomputes it for offline configs.
pub(super) fn hash(bytes: &[u8]) -> String {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    URL_SAFE_NO_PAD.encode(Sha3_384::digest(bytes))
}

fn key(caller: &str, source: &str, id: &str) -> Result<String, String> {
    if source.is_empty() || source.len() > 2048 || id.is_empty() || id.len() > 128 {
        return Err("Invalid submission identity".into());
    }
    Ok(hash(
        &serde_json::to_vec(&(caller, source, id)).map_err(|e| e.to_string())?,
    ))
}

impl Submissions {
    pub fn new(home: &Path) -> Arc<Self> {
        Arc::new(Self {
            directory: home.join("desktop-submissions"),
            active: Default::default(),
            key_locks: Default::default(),
            dir_ready: AtomicBool::new(false),
            pruned: AtomicBool::new(false),
        })
    }

    fn key_mutex(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.key_locks.lock();
        if let Some(existing) = locks.get(key).and_then(std::sync::Weak::upgrade) {
            return existing;
        }
        locks.retain(|_, weak| weak.strong_count() > 0);
        let mutex = Arc::new(tokio::sync::Mutex::new(()));
        locks.insert(key.to_string(), Arc::downgrade(&mutex));
        mutex
    }

    async fn prune_expired_receipts(&self) {
        if self.pruned.swap(true, Ordering::Relaxed) {
            return;
        }
        let Some(cutoff) = SystemTime::now().checked_sub(RECEIPT_RETENTION) else {
            return;
        };
        let Ok(mut entries) = tokio::fs::read_dir(&self.directory).await else {
            return;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let expired = entry
                .metadata()
                .await
                .and_then(|meta| meta.modified())
                .is_ok_and(|modified| modified < cutoff);
            if expired && entry.path().extension().is_some_and(|ext| ext == "json") {
                let _ = tokio::fs::remove_file(entry.path()).await;
            }
        }
    }

    async fn record(&self, key: &str) -> Result<Option<Record>, String> {
        match tokio::fs::read(self.directory.join(format!("{key}.json"))).await {
            Ok(bytes) => {
                let record: Record = serde_json::from_slice(&bytes)
                    .map_err(|_| "Unreadable submission receipt; automatic replay is disabled")?;
                if record.schema != 1 {
                    return Err("Unsupported submission receipt schema".into());
                }
                Ok(Some(record))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    pub async fn read(
        &self,
        caller: &str,
        source: &str,
        id: &str,
    ) -> Result<Option<SubmissionReceipt>, String> {
        let key = key(caller, source, id)?;
        let key_lock = self.key_mutex(&key);
        let _guard = key_lock.lock().await;
        if let Some(receiver) = self.active.lock().get(&key).cloned() {
            return Ok(Some(receiver.borrow().clone()));
        }
        Ok(self.record(&key).await?.map(|mut r| {
            if r.receipt.state == SubmissionState::Accepted {
                r.receipt.state = SubmissionState::Unknown;
            }
            r.receipt
        }))
    }

    pub async fn submit<F>(
        self: &Arc<Self>,
        caller: &str,
        source: String,
        id: String,
        input: &Value,
        execute: F,
    ) -> Result<SubmissionReceipt, String>
    where
        F: Future<Output = Result<Value, String>> + Send + 'static,
    {
        let key = key(caller, &source, &id)?;
        self.prune_expired_receipts().await;
        let mut canonical = input.clone();
        canonical.sort_all_objects();
        let digest = hash(&serde_json::to_vec(&canonical).map_err(|e| e.to_string())?);
        let key_lock = self.key_mutex(&key);
        let key_guard = key_lock.lock().await;
        let mut receiver = if let Some(record) = self.record(&key).await? {
            if record.digest != digest {
                return Err("Submission identity already used with different input".into());
            }
            if let Some(receiver) = self.active.lock().get(&key).cloned() {
                receiver
            } else {
                let mut receipt = record.receipt;
                if receipt.state == SubmissionState::Accepted {
                    receipt.state = SubmissionState::Unknown;
                }
                return Ok(receipt);
            }
        } else {
            let receipt = SubmissionReceipt {
                request_id: id,
                source,
                state: SubmissionState::Accepted,
                result: None,
                error: None,
            };
            self.save(
                &key,
                &Record {
                    schema: 1,
                    digest: digest.clone(),
                    receipt: receipt.clone(),
                },
                true,
            )
            .await?;
            let (sender, receiver) = watch::channel(receipt.clone());
            self.active.lock().insert(key.clone(), receiver.clone());
            let this = self.clone();
            tokio::spawn(async move {
                // Independent of the transport task: a closed socket never
                // cancels an accepted request or permits duplicate execution.
                let mut receipt = receipt;
                match std::panic::AssertUnwindSafe(execute).catch_unwind().await {
                    Ok(Ok(result)) => {
                        receipt.state = SubmissionState::Completed;
                        receipt.result = Some(result);
                    }
                    Ok(Err(error)) => {
                        receipt.state = SubmissionState::Failed;
                        receipt.error = Some(error);
                    }
                    Err(_) => {
                        receipt.state = SubmissionState::Unknown;
                        receipt.error = Some(
                            "Submission execution panicked; inspect state before proceeding".into(),
                        );
                    }
                }
                let done_lock = this.key_mutex(&key);
                let _done_guard = done_lock.lock().await;
                if this
                    .save(
                        &key,
                        &Record {
                            schema: 1,
                            digest,
                            receipt: receipt.clone(),
                        },
                        false,
                    )
                    .await
                    .is_err()
                {
                    receipt.state = SubmissionState::Unknown;
                    receipt.result = None;
                    receipt.error =
                        Some("Could not persist submission result; do not replay".into());
                }
                sender.send_replace(receipt);
                this.active.lock().remove(&key);
            });
            receiver
        };
        drop(key_guard);
        loop {
            let receipt = receiver.borrow_and_update().clone();
            if receipt.state != SubmissionState::Accepted {
                return Ok(receipt);
            }
            if receiver.changed().await.is_err() {
                return Err("Submission outcome unknown".into());
            }
        }
    }

    async fn save(&self, key: &str, record: &Record, create: bool) -> Result<(), String> {
        async {
            if !self.dir_ready.load(Ordering::Acquire) {
                tokio::fs::create_dir_all(&self.directory).await?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    tokio::fs::set_permissions(
                        &self.directory,
                        std::fs::Permissions::from_mode(0o700),
                    )
                    .await?;
                }
                self.dir_ready.store(true, Ordering::Release);
            }
            let target = self.directory.join(format!("{key}.json"));
            let bytes = serde_json::to_vec(record)?;
            if create {
                let mut options = tokio::fs::OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                options.mode(0o600);
                let mut file = options.open(&target).await?;
                file.write_all(&bytes).await?;
                file.flush().await?;
                file.sync_all().await?;
            } else {
                crate::util::fs::write_file_atomically(&target, &bytes, true).await?;
            }
            // Both creating the intent and replacing it with its receipt
            // change the directory entry that a reconnect will read.
            #[cfg(unix)]
            tokio::fs::File::open(&self.directory)
                .await?
                .sync_all()
                .await?;
            Ok::<_, BoxError>(())
        }
        .await
        .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn desktop_protocol_types_match_rust() {
        use ts_rs::TS;
        let config = ts_rs::Config::default();
        let definitions = [
            SubmissionState::decl(&config),
            SubmissionReceipt::decl(&config),
            AppCapabilities::decl(&config),
            AppInitialize::decl(&config),
            StateChanged::decl(&config),
            ComputerWindowSelection::decl(&config),
            LeaseScope::decl(&config),
            ModalityGrant::decl(&config),
            ComputerGrantSubmit::decl(&config),
            AppSubmit::decl(&config),
            SubmissionRead::decl(&config),
            PendingActionChoiceSnapshot::decl(&config),
            PendingActionDetailSnapshot::decl(&config),
            PendingActionSnapshot::decl(&config),
            LiveSessionSnapshot::decl(&config),
        ];
        let generated = format!(
            "// Generated from engine/app_protocol.rs. Run ANDA_EXPORT_PROTOCOL=1 RUST_MIN_STACK=16777216 cargo test -p anda_bot desktop_protocol_types --bin anda.\n{}\n",
            definitions
                .map(|definition| format!("export {definition}"))
                .join("\n")
        );
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../desktop/src/shared/app-protocol.ts");
        if std::env::var_os("ANDA_EXPORT_PROTOCOL").is_some() {
            std::fs::write(&path, &generated).unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(path).unwrap().replace("\r\n", "\n"),
            generated,
            "Regenerate desktop protocol types"
        );
    }

    #[tokio::test]
    async fn subscriptions_are_caller_scoped_and_coalesce() {
        let events = AppEvents::default();
        let mut a = events.subscribe("a");
        let b = events.subscribe("b");
        for _ in 0..10_000 {
            events.changed("a");
        }
        a.changed().await.unwrap();
        assert_eq!(*a.borrow_and_update(), 10_000);
        assert!(!b.has_changed().unwrap());
    }

    #[tokio::test]
    async fn receipt_survives_disconnect_and_restart_without_replay() {
        let home = tempfile::tempdir().unwrap();
        let store = Submissions::new(home.path());
        let count = Arc::new(AtomicUsize::new(0));
        let executions = count.clone();
        let (release, ready) = tokio::sync::oneshot::channel();
        let task_store = store.clone();
        let task = tokio::spawn(async move {
            task_store
                .submit(
                    "a",
                    "chat".into(),
                    "id".into(),
                    &json!({"prompt":"hi"}),
                    async move {
                        executions.fetch_add(1, Ordering::SeqCst);
                        ready.await.unwrap();
                        Ok(json!({"conversation":42}))
                    },
                )
                .await
        });
        while count.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        task.abort();
        assert_eq!(
            store.read("a", "chat", "id").await.unwrap().unwrap().state,
            SubmissionState::Accepted
        );
        assert!(store.read("b", "chat", "id").await.unwrap().is_none());
        release.send(()).unwrap();
        let receipt = store
            .submit(
                "a",
                "chat".into(),
                "id".into(),
                &json!({"prompt":"hi"}),
                async { panic!("duplicate executed") },
            )
            .await
            .unwrap();
        assert_eq!(receipt.result, Some(json!({"conversation":42})));
        let restarted = Submissions::new(home.path());
        assert_eq!(
            restarted
                .read("a", "chat", "id")
                .await
                .unwrap()
                .unwrap()
                .state,
            SubmissionState::Completed
        );
        assert!(
            restarted
                .submit(
                    "a",
                    "chat".into(),
                    "id".into(),
                    &json!({"prompt":"different"}),
                    async { panic!() }
                )
                .await
                .is_err()
        );
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn expired_receipts_are_pruned_on_the_first_submission() {
        let home = tempfile::tempdir().unwrap();
        let store = Submissions::new(home.path());
        let directory = home.path().join("desktop-submissions");
        std::fs::create_dir_all(&directory).unwrap();
        let expired = directory.join("expired.json");
        let recent = directory.join("recent.json");
        for path in [&expired, &recent] {
            std::fs::write(path, b"{}").unwrap();
        }
        std::fs::File::options()
            .write(true)
            .open(&expired)
            .unwrap()
            .set_modified(SystemTime::now() - RECEIPT_RETENTION - Duration::from_secs(60))
            .unwrap();

        store
            .submit("a", "chat".into(), "id".into(), &json!({}), async {
                Ok(json!({}))
            })
            .await
            .unwrap();
        assert!(!expired.exists());
        assert!(recent.exists());
    }

    #[tokio::test]
    async fn unfinished_durable_intent_is_unknown_after_restart() {
        let home = tempfile::tempdir().unwrap();
        let store = Submissions::new(home.path());
        let k = key("a", "chat", "id").unwrap();
        store
            .save(
                &k,
                &Record {
                    schema: 1,
                    digest: hash(b"{}"),
                    receipt: SubmissionReceipt {
                        request_id: "id".into(),
                        source: "chat".into(),
                        state: SubmissionState::Accepted,
                        result: None,
                        error: None,
                    },
                },
                true,
            )
            .await
            .unwrap();
        let receipt = store
            .submit("a", "chat".into(), "id".into(), &json!({}), async {
                panic!("replayed uncertain intent")
            })
            .await
            .unwrap();
        assert_eq!(receipt.state, SubmissionState::Unknown);
    }

    #[tokio::test]
    async fn receipt_digest_ignores_json_object_key_order() {
        let home = tempfile::tempdir().unwrap();
        let store = Submissions::new(home.path());
        let a: Value =
            serde_json::from_str(r#"{"prompt":"hi","meta":{"source":"chat","language":"en"}}"#)
                .unwrap();
        let b: Value =
            serde_json::from_str(r#"{"meta":{"language":"en","source":"chat"},"prompt":"hi"}"#)
                .unwrap();
        let first = store
            .submit("owner", "chat".into(), "id".into(), &a, async {
                Ok(json!({"conversation":1}))
            })
            .await
            .unwrap();
        let repeated = store
            .submit("owner", "chat".into(), "id".into(), &b, async {
                panic!("equivalent input replayed")
            })
            .await
            .unwrap();
        assert_eq!(first.result, repeated.result);
        assert_eq!(repeated.state, SubmissionState::Completed);
    }
}
