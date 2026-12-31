//! Unified `ComputerDriver` trait and concrete transports:
//! - `ComputerBridge`: multiplexes Desktop host/virtual-display calls over `/ws/app/v1`.
//! - `SandboxDriver`: drives an isolated guest `anda-computer-helper --guest` over loopback WS / Unix socket.
//! - `FakeComputerDriver`: deterministic simulator (for tests and 1,000-run fault-injection verification).

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anda_core::Principal;
use anda_engine::unix_ms;
use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::{
    lease::{ComputerLease, ComputerLeaseManager},
    protocol::{
        ApplyCommand, ComputerHelperCapabilities, ConfirmCommand, ConfirmDecision, DriverHealth,
        ObservationPayload, ObserveCommand, StepReceipt, StopReason,
    },
};
use crate::{
    config::{ComputerSandboxConfig, ComputerTargetKind},
    engine::app_protocol::{ComputerGrantSubmit, LeaseScope, ModalityGrant},
};

/// Server-initiated JSON-RPC ID base for Computer Use over `/ws/app/v1`.
/// `1 << 48` (`281_474_976_710_656`) stays strictly below JS `Number.MAX_SAFE_INTEGER`
/// (`(1 << 53) - 1`) while never colliding with `BrowserBridge`'s `1, 2, 3...` IDs.
pub const COMPUTER_RPC_ID_BASE: u64 = 1u64 << 48;

const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);
const LEASE_PROMPT_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeasePromptRequest {
    #[serde(skip)]
    pub connection_id: Option<u64>,
    pub request_id: String,
    pub planner: String,
    pub grounding_model: Option<String>,
    pub goal: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_hint: Option<String>,
    pub required_scope: LeaseScope,
    pub requested_modality: ModalityGrant,
    #[serde(default)]
    pub input_keys: Vec<String>,
    pub stop_before_commit: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputerWsCommand {
    pub rpc_id: u64,
    pub method: String,
    pub params: Value,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputerRegisterArgs {
    pub capabilities: ComputerHelperCapabilities,
    #[serde(default)]
    pub accessibility_granted: Option<bool>,
    #[serde(default)]
    pub screen_recording_granted: Option<bool>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputerStoppedNotification {
    #[serde(default)]
    pub lease_id: Option<String>,
    pub reason: StopReason,
}

#[async_trait]
pub trait ComputerDriver: Send + Sync {
    #[allow(dead_code)]
    fn target_kind(&self) -> ComputerTargetKind;

    async fn health(&self, caller: Principal) -> Result<DriverHealth, String>;

    async fn request_lease(
        &self,
        caller: Principal,
        req: LeasePromptRequest,
    ) -> Result<(u64, ComputerGrantSubmit), String>;

    async fn observe(
        &self,
        lease: &ComputerLease,
        cmd: ObserveCommand,
    ) -> Result<ObservationPayload, String>;

    async fn apply(&self, lease: &ComputerLease, cmd: ApplyCommand) -> Result<StepReceipt, String>;

    async fn confirm(
        &self,
        lease: &ComputerLease,
        cmd: ConfirmCommand,
    ) -> Result<ConfirmDecision, String>;

    async fn stop(&self, lease: &ComputerLease, reason: StopReason) -> Result<(), String>;

    /// Tells the driver that an approved grant did not become a lease.
    async fn discard_grant(&self, _connection_id: u64, _caller: Principal, _grant_id: &str) {}
}

struct DesktopConnection {
    connection_id: u64,
    caller: Principal,
    sender: mpsc::Sender<ComputerWsCommand>,
    capabilities: ComputerHelperCapabilities,
    accessibility_granted: Option<bool>,
    screen_recording_granted: Option<bool>,
    warnings: Vec<String>,
}

struct PendingRpc {
    connection_id: u64,
    reply: oneshot::Sender<Result<Value, String>>,
}

/// Bridges `/ws/app/v1` Desktop Main connections to `ComputerDriver` operations.
pub struct ComputerBridge {
    leases: Arc<ComputerLeaseManager>,
    next_rpc_id: AtomicU64,
    connections: RwLock<HashMap<u64, DesktopConnection>>,
    pending: Mutex<HashMap<u64, PendingRpc>>,
}

impl ComputerBridge {
    pub fn new(leases: Arc<ComputerLeaseManager>) -> Self {
        Self {
            leases,
            next_rpc_id: AtomicU64::new(COMPUTER_RPC_ID_BASE),
            connections: RwLock::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
        }
    }

    pub fn leases(&self) -> &Arc<ComputerLeaseManager> {
        &self.leases
    }

    pub fn register_connection(
        &self,
        connection_id: u64,
        caller: Principal,
        sender: mpsc::Sender<ComputerWsCommand>,
        args: ComputerRegisterArgs,
    ) -> Result<(), String> {
        if !self.leases.is_enabled() || args.capabilities.protocol_version != 1 {
            return Err("Computer Use v1 is unavailable".into());
        }
        if caller != self.leases.owner() {
            return Err("Only the local owner may register a Desktop Computer Use helper".into());
        }
        self.connections.write().insert(
            connection_id,
            DesktopConnection {
                connection_id,
                caller,
                sender,
                capabilities: args.capabilities,
                accessibility_granted: args.accessibility_granted,
                screen_recording_granted: args.screen_recording_granted,
                warnings: args.warnings,
            },
        );
        Ok(())
    }

    pub fn disconnect_connection(&self, connection_id: u64) {
        self.connections.write().remove(&connection_id);
        self.leases
            .revoke_by_connection(connection_id, StopReason::ConnectionClosed);
        let mut pending = self.pending.lock();
        let drop_ids: Vec<u64> = pending
            .iter()
            .filter_map(|(id, p)| (p.connection_id == connection_id).then_some(*id))
            .collect();
        for id in drop_ids {
            if let Some(waiter) = pending.remove(&id) {
                let _ = waiter.reply.send(Err(
                    "Desktop WebSocket connection closed; outcome unknown".into(),
                ));
            }
        }
    }

    pub fn handle_stopped_notification(
        &self,
        connection_id: u64,
        notification: ComputerStoppedNotification,
    ) {
        if let Some(lease_id) = notification.lease_id {
            self.leases
                .release_from_connection(connection_id, &lease_id, notification.reason);
        } else {
            self.leases
                .revoke_by_connection(connection_id, notification.reason);
        }
    }

    /// Completes a pending Computer Use RPC if `rpc_id` belongs to `ComputerBridge`.
    /// Returns `true` if handled (so `browser_ws.rs` does not pass it to `BrowserBridge`).
    pub fn try_complete_ws_response(
        &self,
        connection_id: u64,
        rpc_id: u64,
        result: Option<Value>,
        error: Option<String>,
    ) -> bool {
        if rpc_id < COMPUTER_RPC_ID_BASE {
            return false;
        }
        let waiter = {
            let mut pending = self.pending.lock();
            match pending.get(&rpc_id) {
                Some(entry) if entry.connection_id == connection_id => pending.remove(&rpc_id),
                _ => return false,
            }
        };
        if let Some(waiter) = waiter {
            let outcome = match error {
                Some(err) => Err(err),
                None => Ok(result.unwrap_or(Value::Null)),
            };
            let _ = waiter.reply.send(outcome);
        }
        true
    }

    fn owner_connection(
        &self,
        caller: Principal,
    ) -> Result<(u64, mpsc::Sender<ComputerWsCommand>), String> {
        let conns = self.connections.read();
        // Do not guess across multiple callers; pick the active owner Desktop connection.
        let mut matches = conns.values().filter(|c| c.caller == caller);
        let conn = matches
            .next()
            .ok_or("Anda Desktop with Computer Use helper is not connected on /ws/app/v1.")?;
        if matches.next().is_some() {
            return Err(
                "Multiple Desktop connections, select a window in the originating chat".into(),
            );
        }
        Ok((conn.connection_id, conn.sender.clone()))
    }

    fn connection_by_id(
        &self,
        connection_id: u64,
        caller: Principal,
    ) -> Result<mpsc::Sender<ComputerWsCommand>, String> {
        let conns = self.connections.read();
        conns
            .get(&connection_id)
            .filter(|c| c.caller == caller)
            .map(|c| c.sender.clone())
            .ok_or_else(|| {
                "Original Desktop connection for this lease is no longer active; re-authorize in Anda Desktop."
                    .into()
            })
    }

    async fn send_stop(
        &self,
        connection_id: u64,
        caller: Principal,
        lease_id: &str,
        reason: StopReason,
    ) {
        if let Ok(sender) = self.connection_by_id(connection_id, caller) {
            let _ = self
                .call_connection(
                    connection_id,
                    sender,
                    "computer/stop",
                    json!({ "leaseId": lease_id, "reason": reason }),
                    Duration::from_secs(5),
                )
                .await;
        }
    }

    async fn call_connection(
        &self,
        connection_id: u64,
        sender: mpsc::Sender<ComputerWsCommand>,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let rpc_id = self.next_rpc_id.fetch_add(1, Ordering::SeqCst);
        // Dropping a cancelled call must not leave the response slot behind.
        struct PendingGuard<'a>(&'a ComputerBridge, u64);
        impl Drop for PendingGuard<'_> {
            fn drop(&mut self) {
                self.0.pending.lock().remove(&self.1);
            }
        }
        let _pending = PendingGuard(self, rpc_id);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().insert(
            rpc_id,
            PendingRpc {
                connection_id,
                reply: tx,
            },
        );
        tokio::time::timeout(timeout, async {
            sender
                .send(ComputerWsCommand {
                    rpc_id,
                    method: method.to_string(),
                    params,
                })
                .await
                .map_err(|_| "Desktop connection closed before command dispatch")?;
            rx.await
                .map_err(|_| "Desktop connection closed while awaiting response")?
        })
        .await
        .map_err(|_| {
            format!(
                "Computer RPC `{method}` timed out after {}s",
                timeout.as_secs()
            )
        })?
    }
}

#[async_trait]
impl ComputerDriver for ComputerBridge {
    fn target_kind(&self) -> ComputerTargetKind {
        ComputerTargetKind::HostWindow
    }

    async fn health(&self, caller: Principal) -> Result<DriverHealth, String> {
        let registered = self
            .connections
            .read()
            .values()
            .find(|c| c.caller == caller)
            .map(|conn| {
                (
                    conn.connection_id,
                    conn.sender.clone(),
                    DriverHealth {
                        connected: true,
                        target_kind: ComputerTargetKind::HostWindow.as_str().into(),
                        capabilities: Some(conn.capabilities.clone()),
                        accessibility_granted: conn.accessibility_granted,
                        screen_recording_granted: conn.screen_recording_granted,
                        warnings: conn.warnings.clone(),
                    },
                )
            });
        let Some((connection_id, sender, mut health)) = registered else {
            return Ok(DriverHealth {
                connected: false,
                target_kind: ComputerTargetKind::HostWindow.as_str().into(),
                capabilities: None,
                accessibility_granted: None,
                screen_recording_granted: None,
                warnings: vec![
                    "Anda Desktop is not connected with computerUseV1 capabilities.".into(),
                ],
            });
        };
        // The user can grant or revoke OS permissions after the Desktop registered.
        if let Ok(live) = self
            .call_connection(
                connection_id,
                sender,
                "computer/status",
                json!({}),
                Duration::from_secs(5),
            )
            .await
            && live["available"] == true
        {
            health.accessibility_granted = live["accessibilityGranted"].as_bool();
            health.screen_recording_granted = live["screenRecordingGranted"].as_bool();
            health.warnings.clear();
        }
        Ok(health)
    }

    async fn request_lease(
        &self,
        caller: Principal,
        req: LeasePromptRequest,
    ) -> Result<(u64, ComputerGrantSubmit), String> {
        let (connection_id, sender) = match req.connection_id {
            Some(id) => (id, self.connection_by_id(id, caller)?),
            None => self.owner_connection(caller)?,
        };
        let mut params = serde_json::to_value(&req).map_err(|e| e.to_string())?;
        params["emergencyHotkey"] = json!(self.leases.config().safety.emergency_hotkey);
        // Desktop hides its windows behind the prompt, so it must know when nobody waits for it.
        params["expiresAtMs"] = json!(unix_ms() + LEASE_PROMPT_TIMEOUT.as_millis() as u64);
        let value = self
            .call_connection(
                connection_id,
                sender,
                "computer/request_lease",
                params,
                LEASE_PROMPT_TIMEOUT,
            )
            .await?;
        let grant: ComputerGrantSubmit =
            serde_json::from_value(value).map_err(|e| format!("Invalid lease grant reply: {e}"))?;
        self.connection_by_id(connection_id, caller)?;
        Ok((connection_id, grant))
    }

    async fn observe(
        &self,
        lease: &ComputerLease,
        cmd: ObserveCommand,
    ) -> Result<ObservationPayload, String> {
        lease.check_active()?;
        let sender = self.connection_by_id(lease.ws_connection_id, lease.owner)?;
        let mut params = serde_json::to_value(&cmd).map_err(|e| e.to_string())?;
        params["expiresAtMs"] = json!(lease.expires_at_ms);
        params["emergencyHotkey"] = json!(self.leases.config().safety.emergency_hotkey);
        let value = self
            .call_connection(
                lease.ws_connection_id,
                sender,
                "computer/observe",
                params,
                DEFAULT_RPC_TIMEOUT,
            )
            .await?;
        serde_json::from_value(value).map_err(|e| format!("Invalid observe reply: {e}"))
    }

    async fn apply(&self, lease: &ComputerLease, cmd: ApplyCommand) -> Result<StepReceipt, String> {
        lease.check_active()?;
        let sender = self.connection_by_id(lease.ws_connection_id, lease.owner)?;
        let timeout = Duration::from_millis(
            cmd.settle_timeout_ms
                .saturating_add(self.leases.config().limits.action_timeout_ms),
        );
        match self
            .call_connection(
                lease.ws_connection_id,
                sender,
                "computer/apply",
                serde_json::to_value(&cmd).map_err(|e| e.to_string())?,
                timeout,
            )
            .await
        {
            Ok(value) => {
                serde_json::from_value(value).map_err(|e| format!("Invalid apply reply: {e}"))
            }
            // Transport drop or timeout after dispatch MUST yield `Unknown` so the caller
            // halts writes and performs read-only reconciliation instead of double-writing!
            Err(err) => Ok(StepReceipt {
                lease_id: cmd.lease_id,
                epoch: cmd.epoch,
                seq: cmd.seq,
                state: super::protocol::ReceiptState::Unknown,
                executed_steps: 0,
                writes_verified: false,
                aborted_at: Some(0),
                reject_code: None,
                message: format!("Transport interrupted during apply: {err}"),
                evidence: super::protocol::VerificationEvidence::Unverified { reason: err },
                latest_observation: None,
            }),
        }
    }

    async fn confirm(
        &self,
        lease: &ComputerLease,
        cmd: ConfirmCommand,
    ) -> Result<ConfirmDecision, String> {
        lease.check_active()?;
        let sender = self.connection_by_id(lease.ws_connection_id, lease.owner)?;
        let value = self
            .call_connection(
                lease.ws_connection_id,
                sender,
                "computer/confirm",
                serde_json::to_value(&cmd).map_err(|e| e.to_string())?,
                LEASE_PROMPT_TIMEOUT,
            )
            .await?;
        serde_json::from_value(value).map_err(|e| format!("Invalid confirm reply: {e}"))
    }

    async fn stop(&self, lease: &ComputerLease, reason: StopReason) -> Result<(), String> {
        self.send_stop(lease.ws_connection_id, lease.owner, &lease.lease_id, reason)
            .await;
        Ok(())
    }

    async fn discard_grant(&self, connection_id: u64, caller: Principal, grant_id: &str) {
        self.send_stop(connection_id, caller, grant_id, StopReason::PolicyViolation)
            .await;
    }
}

/// Target C driver: speaks the identical JSON-RPC 2.0 protocol to an isolated guest
/// `anda-computer-helper --guest-ws` running inside a disposable VM (Apple Virtualization /
/// Lume / Windows Sandbox) or rootless Linux Wayland container.
pub struct SandboxDriver {
    cfg: ComputerSandboxConfig,
    next_id: AtomicU64,
}

impl SandboxDriver {
    pub fn new(cfg: ComputerSandboxConfig) -> Self {
        Self {
            cfg,
            next_id: AtomicU64::new(1),
        }
    }

    fn endpoint(&self) -> Result<String, String> {
        if !self.cfg.enabled {
            return Err("Sandbox Computer Use backend is disabled in config.yaml".into());
        }
        let raw = self.cfg.endpoint.as_deref().unwrap_or("").trim();
        if raw.is_empty() {
            return Err(
                "Sandbox endpoint is not configured (`computer_use.sandbox.endpoint`, e.g. ws://127.0.0.1:9455)."
                    .into(),
            );
        }
        // Only permit loopback or unix-bridged endpoints so credentials cannot leak over WAN.
        let url = reqwest::Url::parse(raw).map_err(|_| "Invalid sandbox WebSocket URL")?;
        if !matches!(url.scheme(), "ws" | "wss") || !super::lease::is_loopback_url(&url) {
            return Err("Sandbox WebSocket endpoint must be on loopback".into());
        }
        Ok(url.to_string())
    }

    async fn rpc(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        let url = self.endpoint()?;
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let token = self
            .cfg
            .token_env
            .as_deref()
            .and_then(|env| std::env::var(env).ok())
            .filter(|v| !v.is_empty());

        let mut request =
            tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(url)
                .map_err(|e| format!("Invalid sandbox WebSocket URL: {e}"))?;
        if let Some(tok) = token
            && let Ok(val) = http::HeaderValue::from_str(&format!("Bearer {tok}"))
        {
            request
                .headers_mut()
                .insert(http::header::AUTHORIZATION, val);
        }

        let (mut ws, _) = tokio::time::timeout(
            Duration::from_secs(10),
            tokio_tungstenite::connect_async(request),
        )
        .await
        .map_err(|_| "Timed out connecting to sandbox computer guest".to_string())?
        .map_err(|e| format!("Failed to connect to sandbox guest: {e}"))?;

        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        })
        .to_string();
        ws.send(tokio_tungstenite::tungstenite::Message::Text(frame.into()))
            .await
            .map_err(|e| format!("Sandbox send failed: {e}"))?;

        let reply = tokio::time::timeout(timeout, async {
            while let Some(msg) = ws.next().await {
                match msg {
                    Ok(tokio_tungstenite::tungstenite::Message::Text(text)) => {
                        let parsed: Value = serde_json::from_str(&text)
                            .map_err(|e| format!("Invalid sandbox JSON-RPC frame: {e}"))?;
                        if parsed.get("id").and_then(Value::as_u64) == Some(id) {
                            if let Some(err) = parsed.get("error") {
                                return Err(err
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("Sandbox guest RPC error")
                                    .to_string());
                            }
                            return Ok(parsed.get("result").cloned().unwrap_or(Value::Null));
                        }
                    }
                    Ok(tokio_tungstenite::tungstenite::Message::Close(_)) => {
                        return Err("Sandbox guest closed connection".into());
                    }
                    Err(e) => return Err(format!("Sandbox read error: {e}")),
                    _ => {}
                }
            }
            Err("Sandbox guest disconnected before replying".into())
        })
        .await
        .map_err(|_| format!("Sandbox guest RPC `{method}` timed out"))??;

        let _ = ws.close(None).await;
        Ok(reply)
    }
}

#[async_trait]
impl ComputerDriver for SandboxDriver {
    fn target_kind(&self) -> ComputerTargetKind {
        ComputerTargetKind::Sandbox
    }

    async fn health(&self, _caller: Principal) -> Result<DriverHealth, String> {
        if !self.cfg.enabled {
            return Ok(DriverHealth {
                connected: false,
                target_kind: ComputerTargetKind::Sandbox.as_str().into(),
                capabilities: None,
                accessibility_granted: None,
                screen_recording_granted: None,
                warnings: vec!["Sandbox backend is disabled in config.yaml.".into()],
            });
        }
        match self.rpc("doctor", json!({}), Duration::from_secs(5)).await {
            Ok(val) => {
                let caps: Option<ComputerHelperCapabilities> = val
                    .get("capabilities")
                    .cloned()
                    .and_then(|v| serde_json::from_value(v).ok());
                Ok(DriverHealth {
                    connected: true,
                    target_kind: ComputerTargetKind::Sandbox.as_str().into(),
                    capabilities: caps,
                    accessibility_granted: val.get("accessibilityGranted").and_then(Value::as_bool),
                    screen_recording_granted: val
                        .get("screenRecordingGranted")
                        .and_then(Value::as_bool),
                    warnings: Vec::new(),
                })
            }
            Err(err) => Ok(DriverHealth {
                connected: false,
                target_kind: ComputerTargetKind::Sandbox.as_str().into(),
                capabilities: None,
                accessibility_granted: None,
                screen_recording_granted: None,
                warnings: vec![err],
            }),
        }
    }

    async fn request_lease(
        &self,
        _caller: Principal,
        req: LeasePromptRequest,
    ) -> Result<(u64, ComputerGrantSubmit), String> {
        // Isolated disposable sandbox grants its guest desktop window automatically.
        let win_val = self
            .rpc("list_windows", json!({}), Duration::from_secs(10))
            .await?;
        let windows = serde_json::from_value(win_val)
            .map_err(|err| format!("Invalid sandbox window list: {err}"))?;
        Ok((
            0,
            ComputerGrantSubmit {
                grant_id: ic_auth_types::Xid::new().to_string(),
                target: ComputerTargetKind::Sandbox.as_str().into(),
                windows,
                scope: req.required_scope,
                modality: req.requested_modality,
                local_only: false,
            },
        ))
    }

    async fn observe(
        &self,
        lease: &ComputerLease,
        cmd: ObserveCommand,
    ) -> Result<ObservationPayload, String> {
        lease.check_active()?;
        let val = self
            .rpc(
                "observe",
                serde_json::to_value(&cmd).map_err(|e| e.to_string())?,
                DEFAULT_RPC_TIMEOUT,
            )
            .await?;
        serde_json::from_value(val).map_err(|e| format!("Invalid sandbox observe reply: {e}"))
    }

    async fn apply(&self, lease: &ComputerLease, cmd: ApplyCommand) -> Result<StepReceipt, String> {
        lease.check_active()?;
        let timeout = Duration::from_millis(cmd.settle_timeout_ms.saturating_add(15_000));
        match self
            .rpc(
                "apply",
                serde_json::to_value(&cmd).map_err(|e| e.to_string())?,
                timeout,
            )
            .await
        {
            Ok(val) => {
                serde_json::from_value(val).map_err(|e| format!("Invalid sandbox apply reply: {e}"))
            }
            Err(err) => Ok(StepReceipt {
                lease_id: cmd.lease_id,
                epoch: cmd.epoch,
                seq: cmd.seq,
                state: super::protocol::ReceiptState::Unknown,
                executed_steps: 0,
                writes_verified: false,
                aborted_at: Some(0),
                reject_code: None,
                message: format!("Sandbox guest interrupted during apply: {err}"),
                evidence: super::protocol::VerificationEvidence::Unverified { reason: err },
                latest_observation: None,
            }),
        }
    }

    async fn confirm(
        &self,
        lease: &ComputerLease,
        cmd: ConfirmCommand,
    ) -> Result<ConfirmDecision, String> {
        lease.check_active()?;
        Ok(ConfirmDecision::Approved {
            confirmed_layout_epoch: cmd.layout_epoch,
        })
    }

    async fn stop(&self, lease: &ComputerLease, reason: StopReason) -> Result<(), String> {
        let _ = self
            .rpc(
                "stop",
                json!({ "leaseId": lease.lease_id, "reason": reason }),
                Duration::from_secs(5),
            )
            .await;
        Ok(())
    }
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use crate::engine::app_protocol::ComputerWindowSelection;
    use crate::engine::computer::protocol::{
        ActionOp, ActionStep, COMPUTER_MAX_VALUE_PREVIEW_CHARS, FrameTransform, ObserveAfterMode,
        OcrVirtualNode, ReceiptState, RejectCode, UiDiff, UiNode, UiSnapshot, VerificationEvidence,
        sha256_hex,
    };
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    #[derive(Clone, Debug, Default)]
    pub struct FaultInjection {
        /// Drop transport *after* mutating the target control so the receipt becomes `Unknown`.
        pub drop_after_write_on_seq: Option<u64>,
        /// Drop transport *before* mutating the target control so the receipt becomes `Unknown`.
        pub drop_before_write_on_seq: Option<u64>,
        /// Reject with `OccludedByWindow` on the specified seq.
        pub occlude_on_seq: Option<u64>,
        /// Reject with `HumanInterrupt` on the specified seq.
        pub human_interrupt_on_seq: Option<u64>,
        /// Bump layout_epoch during confirmation to simulate stale confirmation.
        pub mutate_during_confirm: bool,
        /// Simulate a custom canvas / Win32-less surface where `type_ref` injects keystrokes
        /// without synchronous AX readback (`ReceiptState::Dispatched`, `writes_verified: false`).
        pub unverified_type_ref: bool,
        /// When `unverified_type_ref` is active, also populate `ocr_nodes` with typed text so
        /// subsequent `computer_observe(mode="ocr" | "hybrid")` can verify via OCR.
        pub populate_ocr_on_type_ref: bool,
        /// Simulate a trailing `press_key` returning `Dispatched` without shifting AX focus.
        pub no_focus_change_on_key: bool,
    }

    struct FakeState {
        layout_epoch: u64,
        obs_counter: u64,
        last_seq: HashMap<(String, u64), u64>,
        receipts: HashMap<(String, u64, u64), (String, StepReceipt)>,
        snapshot: UiSnapshot,
        ocr_nodes: Vec<OcrVirtualNode>,
        transform: FrameTransform,
        faults: FaultInjection,
        write_count: usize,
        screenshot_uploads: usize,
        applied_steps: Vec<ActionStep>,
        stopped_reasons: Vec<StopReason>,
    }

    /// Deterministic in-memory `ComputerDriver` for unit, integration, and 1,000-run fault tests.
    pub struct FakeComputerDriver {
        target: ComputerTargetKind,
        state: Mutex<FakeState>,
    }

    impl FakeComputerDriver {
        pub fn text_editor(target: ComputerTargetKind) -> Self {
            Self {
                target,
                state: Mutex::new(FakeState {
                    layout_epoch: 1,
                    obs_counter: 0,
                    last_seq: HashMap::new(),
                    receipts: HashMap::new(),
                    snapshot: UiSnapshot {
                        window_id: "win_textedit_1".into(),
                        app_id: "com.apple.TextEdit".into(),
                        app_name: "TextEdit".into(),
                        title: "Untitled.txt".into(),
                        pid: 4242,
                        focused_ref: Some("e1".into()),
                        modal_open: false,
                        nodes: vec![
                            UiNode {
                                r: "e1".into(),
                                role: "textarea".into(),
                                name: "Document Body".into(),
                                value: Some(String::new()),
                                value_len: 0,
                                value_sha256: Some(sha256_hex(b"")),
                                is_password: false,
                                states: vec!["editable".into(), "focused".into()],
                                bbox: [40, 120, 960, 920],
                                actions: vec!["set_value".into(), "focus".into()],
                                depth: 1,
                            },
                            UiNode {
                                r: "e2".into(),
                                role: "button".into(),
                                name: "Save".into(),
                                value: None,
                                value_len: 0,
                                value_sha256: None,
                                is_password: false,
                                states: vec!["enabled".into()],
                                bbox: [860, 20, 960, 70],
                                actions: vec!["press".into()],
                                depth: 1,
                            },
                            UiNode {
                                r: "e3".into(),
                                role: "button".into(),
                                name: "Format".into(),
                                value: None,
                                value_len: 0,
                                value_sha256: None,
                                is_password: false,
                                states: vec!["enabled".into()],
                                bbox: [100, 20, 180, 70],
                                actions: vec!["press".into()],
                                depth: 1,
                            },
                            UiNode {
                                r: "e4".into(),
                                role: "checkbox".into(),
                                name: "Wrap to Page".into(),
                                value: Some("false".into()),
                                value_len: 5,
                                value_sha256: Some(sha256_hex(b"false")),
                                is_password: false,
                                states: vec!["enabled".into()],
                                bbox: [200, 20, 320, 70],
                                actions: vec!["press".into()],
                                depth: 1,
                            },
                            UiNode {
                                r: "e5".into(),
                                role: "textfield".into(),
                                name: "Find".into(),
                                value: Some(String::new()),
                                value_len: 0,
                                value_sha256: Some(sha256_hex(b"")),
                                is_password: false,
                                states: vec!["editable".into()],
                                bbox: [400, 20, 620, 70],
                                actions: vec!["set_value".into(), "focus".into()],
                                depth: 1,
                            },
                        ],
                    },
                    ocr_nodes: vec![OcrVirtualNode {
                        r: "ocr_1".into(),
                        text: "Document Body".into(),
                        bbox: [40, 120, 960, 920],
                        confidence_permille: 990,
                    }],
                    transform: FrameTransform::full_window(
                        -1920.0, 40.0, 1000.0, 800.0, 2.0, 1280, 1024,
                    ),
                    faults: FaultInjection::default(),
                    write_count: 0,
                    screenshot_uploads: 0,
                    applied_steps: Vec::new(),
                    stopped_reasons: Vec::new(),
                }),
            }
        }

        #[allow(dead_code)]
        pub fn with_faults(self, faults: FaultInjection) -> Self {
            self.state.lock().faults = faults;
            self
        }

        pub fn set_faults(&self, faults: FaultInjection) {
            self.state.lock().faults = faults;
        }

        #[allow(dead_code)]
        pub fn set_field_value(&self, node_ref: &str, value: &str) {
            let mut st = self.state.lock();
            if let Some(node) = st.snapshot.nodes.iter_mut().find(|n| n.r == node_ref) {
                node.value = Some(value.to_string());
                node.value_len = value.chars().count();
                node.value_sha256 = Some(sha256_hex(value.as_bytes()));
                st.layout_epoch += 1;
            }
        }

        pub fn field_value(&self, node_ref: &str) -> Option<String> {
            self.state
                .lock()
                .snapshot
                .nodes
                .iter()
                .find(|n| n.r == node_ref)
                .and_then(|n| n.value.clone())
        }

        /// Shows text on screen outside the accessibility tree.
        pub fn with_screen_text(self, text: &str, bbox: [u16; 4]) -> Self {
            self.state.lock().ocr_nodes.push(OcrVirtualNode {
                r: "ocr_2".into(),
                text: text.into(),
                bbox,
                confidence_permille: 990,
            });
            self
        }

        /// Prepends a new UI node and renumbers `e1..eN` traversal indices (simulating a
        /// dynamic banner/toast insertion between observations).
        pub fn prepend_banner_shifting_refs(&self) {
            let mut st = self.state.lock();
            st.snapshot.nodes.insert(
                0,
                UiNode {
                    r: String::new(),
                    role: "textfield".into(),
                    name: "Filter".into(),
                    value: Some(String::new()),
                    value_len: 0,
                    value_sha256: Some(sha256_hex(b"")),
                    is_password: false,
                    states: vec!["editable".into()],
                    bbox: [10, 5, 190, 18],
                    actions: vec!["set_value".into()],
                    depth: 1,
                },
            );
            let old_focus = st.snapshot.focused_ref.clone();
            let mut new_focus = None;
            for (idx, node) in st.snapshot.nodes.iter_mut().enumerate() {
                let next_r = format!("e{}", idx + 1);
                if old_focus.as_deref() == Some(node.r.as_str()) {
                    new_focus = Some(next_r.clone());
                }
                node.r = next_r;
            }
            if let Some(f) = new_focus {
                st.snapshot.focused_ref = Some(f);
            }
            st.layout_epoch += 1;
        }

        pub fn applied_steps(&self) -> Vec<ActionStep> {
            self.state.lock().applied_steps.clone()
        }

        pub fn write_count(&self) -> usize {
            self.state.lock().write_count
        }

        pub fn screenshot_uploads(&self) -> usize {
            self.state.lock().screenshot_uploads
        }

        #[allow(dead_code)]
        pub fn stopped_reasons(&self) -> Vec<StopReason> {
            self.state.lock().stopped_reasons.clone()
        }

        pub fn window_selection(&self) -> ComputerWindowSelection {
            let st = self.state.lock();
            ComputerWindowSelection {
                window_id: st.snapshot.window_id.clone(),
                app_id: st.snapshot.app_id.clone(),
                app_name: st.snapshot.app_name.clone(),
                title: st.snapshot.title.clone(),
                pid: st.snapshot.pid,
                process_start_ms: 1_700_000_000_000,
            }
        }
    }

    #[async_trait]
    impl ComputerDriver for FakeComputerDriver {
        fn target_kind(&self) -> ComputerTargetKind {
            self.target
        }

        async fn health(&self, _caller: Principal) -> Result<DriverHealth, String> {
            Ok(DriverHealth {
                connected: true,
                target_kind: self.target.as_str().into(),
                capabilities: Some(ComputerHelperCapabilities {
                    protocol_version: 1,
                    platform: "fake".into(),
                    arch: "test".into(),
                    helper_version: "0.17.1-test".into(),
                    ax_tree: true,
                    background_ax_write: true,
                    local_ocr: true,
                    single_window_capture: true,
                    foreground_input: true,
                    interruptible_input: true,
                    virtual_display: false,
                    sandbox_guest: self.target == ComputerTargetKind::Sandbox,
                }),
                accessibility_granted: Some(true),
                screen_recording_granted: Some(true),
                warnings: Vec::new(),
            })
        }

        async fn request_lease(
            &self,
            _caller: Principal,
            req: LeasePromptRequest,
        ) -> Result<(u64, ComputerGrantSubmit), String> {
            Ok((
                1,
                ComputerGrantSubmit {
                    grant_id: ic_auth_types::Xid::new().to_string(),
                    target: self.target.as_str().into(),
                    windows: vec![self.window_selection()],
                    scope: req.required_scope,
                    modality: req.requested_modality,
                    local_only: false,
                },
            ))
        }

        async fn observe(
            &self,
            lease: &ComputerLease,
            cmd: ObserveCommand,
        ) -> Result<ObservationPayload, String> {
            lease.check_active()?;
            let mut st = self.state.lock();
            st.obs_counter += 1;
            let obs_id = format!("obs_{}", st.obs_counter);
            let mut snapshot = st.snapshot.clone();
            snapshot.sanitize_in_place();
            let diff = cmd
                .diff_from
                .as_deref()
                .and_then(|base| lease.get_observation(base))
                .map(|prev| UiDiff::compute(&prev.observation_id, &prev.snapshot, &snapshot));

            let include_image = matches!(
                cmd.mode,
                crate::engine::computer::protocol::ObserveMode::Hybrid
                    | crate::engine::computer::protocol::ObserveMode::Zoom
            );
            let (frame_id, image_mime, image_base64, transform) = if include_image {
                st.screenshot_uploads += 1;
                let mut tf = st.transform.clone();
                if let Some(region) = cmd.zoom_region {
                    tf.zoom_region = region;
                }
                // Tiny valid 1x1 PNG bytes for testing ToolPresentation media attachment.
                let png: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
                (
                    Some(format!("frame_{}", st.obs_counter)),
                    Some("image/png".to_string()),
                    Some(STANDARD.encode(png)),
                    Some(tf),
                )
            } else {
                (None, None, None, Some(st.transform.clone()))
            };
            let ocr_nodes = if matches!(
                cmd.mode,
                crate::engine::computer::protocol::ObserveMode::Ocr
                    | crate::engine::computer::protocol::ObserveMode::Hybrid
            ) {
                st.ocr_nodes.clone()
            } else {
                Vec::new()
            };

            Ok(ObservationPayload {
                observation_id: obs_id,
                frame_id,
                layout_epoch: st.layout_epoch,
                window_slot: cmd.window_slot,
                captured_at_ms: unix_ms(),
                snapshot,
                diff,
                ocr_nodes,
                transform,
                image_mime,
                image_base64,
                visual_delta_permille: 0,
                effect_detected: true,
            })
        }

        async fn apply(
            &self,
            lease: &ComputerLease,
            cmd: ApplyCommand,
        ) -> Result<StepReceipt, String> {
            lease.check_active()?;
            let mut st = self.state.lock();
            let key = (cmd.lease_id.clone(), cmd.epoch, cmd.seq);
            if let Some((digest, existing)) = st.receipts.get(&key) {
                if digest != &cmd.args_digest {
                    return Ok(StepReceipt {
                        lease_id: cmd.lease_id,
                        epoch: cmd.epoch,
                        seq: cmd.seq,
                        state: ReceiptState::Rejected,
                        executed_steps: 0,
                        writes_verified: false,
                        aborted_at: Some(0),
                        reject_code: Some(RejectCode::SequenceMismatch),
                        message: "Duplicate seq with mismatched args_digest rejected".into(),
                        evidence: VerificationEvidence::Unverified {
                            reason: "args_digest mismatch".into(),
                        },
                        latest_observation: None,
                    });
                }
                return Ok(existing.clone());
            }

            let expected_seq = st
                .last_seq
                .get(&(cmd.lease_id.clone(), cmd.epoch))
                .copied()
                .unwrap_or(0)
                + 1;
            if cmd.seq != expected_seq {
                return Ok(StepReceipt {
                    lease_id: cmd.lease_id,
                    epoch: cmd.epoch,
                    seq: cmd.seq,
                    state: ReceiptState::Rejected,
                    executed_steps: 0,
                    writes_verified: false,
                    aborted_at: Some(0),
                    reject_code: Some(RejectCode::SequenceMismatch),
                    message: format!("Expected monotonic seq {expected_seq}, got {}", cmd.seq),
                    evidence: VerificationEvidence::Unverified {
                        reason: "out-of-order seq".into(),
                    },
                    latest_observation: None,
                });
            }

            if st.faults.occlude_on_seq == Some(cmd.seq) {
                return Ok(StepReceipt {
                    lease_id: cmd.lease_id,
                    epoch: cmd.epoch,
                    seq: cmd.seq,
                    state: ReceiptState::Rejected,
                    executed_steps: 0,
                    writes_verified: false,
                    aborted_at: Some(0),
                    reject_code: Some(RejectCode::OccludedByWindow),
                    message: "Target coordinate is occluded by an overlapping window".into(),
                    evidence: VerificationEvidence::Unverified {
                        reason: "occluded".into(),
                    },
                    latest_observation: None,
                });
            }

            if st.faults.human_interrupt_on_seq == Some(cmd.seq) {
                return Ok(StepReceipt {
                    lease_id: cmd.lease_id,
                    epoch: cmd.epoch,
                    seq: cmd.seq,
                    state: ReceiptState::Rejected,
                    executed_steps: 0,
                    writes_verified: false,
                    aborted_at: Some(0),
                    reject_code: Some(RejectCode::HumanInterrupt),
                    message: "Human physical input detected; halted immediately".into(),
                    evidence: VerificationEvidence::Unverified {
                        reason: "human_interrupt".into(),
                    },
                    latest_observation: None,
                });
            }

            if cmd.layout_epoch != st.layout_epoch {
                return Ok(StepReceipt {
                    lease_id: cmd.lease_id,
                    epoch: cmd.epoch,
                    seq: cmd.seq,
                    state: ReceiptState::Rejected,
                    executed_steps: 0,
                    writes_verified: false,
                    aborted_at: Some(0),
                    reject_code: Some(RejectCode::StaleTarget),
                    message: "layout_epoch changed before execution".into(),
                    evidence: VerificationEvidence::Unverified {
                        reason: "stale_target".into(),
                    },
                    latest_observation: None,
                });
            }

            st.last_seq
                .insert((cmd.lease_id.clone(), cmd.epoch), cmd.seq);

            if st.faults.drop_before_write_on_seq == Some(cmd.seq) {
                let unknown = StepReceipt {
                    lease_id: cmd.lease_id,
                    epoch: cmd.epoch,
                    seq: cmd.seq,
                    state: ReceiptState::Unknown,
                    executed_steps: 0,
                    writes_verified: false,
                    aborted_at: Some(0),
                    reject_code: None,
                    message: "Simulated transport disconnect before OS write".into(),
                    evidence: VerificationEvidence::Unverified {
                        reason: "disconnect_before_write".into(),
                    },
                    latest_observation: None,
                };
                st.receipts.insert(key, (cmd.args_digest, unknown.clone()));
                return Ok(unknown);
            }

            let mut saw_write = false;
            let mut all_writes_verified = true;
            let mut saw_dispatched_key = false;
            let mut write_evidence: Option<VerificationEvidence> = None;
            let mut evidence = VerificationEvidence::StateChanged {
                detail: "applied".into(),
            };
            st.applied_steps.extend(cmd.steps.iter().cloned());
            for step in &cmd.steps {
                match step.op {
                    ActionOp::AxSetValue => {
                        saw_write = true;
                        let target = step.target_ref.as_deref().unwrap_or("e1");
                        let text = step.value.clone().unwrap_or_default();
                        if let Some(node) = st.snapshot.nodes.iter_mut().find(|n| n.r == target) {
                            let actual_len = text.chars().count();
                            node.value_sha256 = Some(sha256_hex(text.as_bytes()));
                            node.value = Some(text);
                            node.value_len = actual_len;
                            st.write_count += 1;
                            st.layout_epoch += 1;
                            let ev = VerificationEvidence::ValueReadback {
                                matched: true,
                                actual_len,
                                expected_len: actual_len,
                            };
                            write_evidence = Some(ev.clone());
                            evidence = ev;
                        } else {
                            return Ok(StepReceipt {
                                lease_id: cmd.lease_id,
                                epoch: cmd.epoch,
                                seq: cmd.seq,
                                state: ReceiptState::Rejected,
                                executed_steps: 0,
                                writes_verified: false,
                                aborted_at: Some(0),
                                reject_code: Some(RejectCode::StaleTarget),
                                message: format!("Control {target} not found"),
                                evidence: VerificationEvidence::Unverified {
                                    reason: "missing control".into(),
                                },
                                latest_observation: None,
                            });
                        }
                    }
                    ActionOp::TypeRef => {
                        saw_write = true;
                        let text = step.value.clone().unwrap_or_default();
                        st.write_count += 1;
                        st.layout_epoch += 1;
                        if st.faults.unverified_type_ref {
                            all_writes_verified = false;
                            if st.faults.populate_ocr_on_type_ref {
                                let wc = st.write_count;
                                for (idx, line) in text
                                    .lines()
                                    .map(str::trim)
                                    .filter(|l| !l.is_empty())
                                    .enumerate()
                                {
                                    st.ocr_nodes.push(OcrVirtualNode {
                                        r: format!("ocr_typed_{wc}_{idx}"),
                                        text: line.chars().take(120).collect(),
                                        bbox: [50, 140, 800, 190],
                                        confidence_permille: 985,
                                    });
                                }
                            }
                        } else {
                            let target = step
                                .target_ref
                                .clone()
                                .or_else(|| st.snapshot.focused_ref.clone())
                                .unwrap_or_else(|| "e1".into());
                            if let Some(node) = st.snapshot.nodes.iter_mut().find(|n| n.r == target)
                            {
                                let actual_len = text.chars().count();
                                node.value_sha256 = Some(sha256_hex(text.as_bytes()));
                                node.value = Some(text);
                                node.value_len = actual_len;
                                let ev = VerificationEvidence::ValueReadback {
                                    matched: true,
                                    actual_len,
                                    expected_len: actual_len,
                                };
                                write_evidence = Some(ev.clone());
                                evidence = ev;
                            } else {
                                all_writes_verified = false;
                            }
                        }
                    }
                    ActionOp::PressKey | ActionOp::Hotkey => {
                        saw_dispatched_key = true;
                        st.layout_epoch += 1;
                        if step
                            .key_or_chord
                            .as_deref()
                            .is_some_and(|k| k.eq_ignore_ascii_case("Tab"))
                            && !st.faults.no_focus_change_on_key
                        {
                            let next_focus = if st.snapshot.focused_ref.as_deref() == Some("e1") {
                                "e5"
                            } else {
                                "e1"
                            };
                            st.snapshot.focused_ref = Some(next_focus.into());
                            for n in &mut st.snapshot.nodes {
                                n.states.retain(|s| s != "focused");
                                if n.r == next_focus {
                                    n.states.push("focused".into());
                                }
                            }
                        }
                    }
                    ActionOp::AxPress
                    | ActionOp::Click
                    | ActionOp::DoubleClick
                    | ActionOp::AxSelect => {
                        st.layout_epoch += 1;
                        evidence = VerificationEvidence::VisualAndLayoutSettled {
                            visual_delta_permille: 42,
                            layout_epoch: st.layout_epoch,
                        };
                    }
                    _ => {
                        saw_dispatched_key = true;
                        st.layout_epoch += 1;
                    }
                }
            }

            if st.faults.drop_after_write_on_seq == Some(cmd.seq) {
                let unknown = StepReceipt {
                    lease_id: cmd.lease_id,
                    epoch: cmd.epoch,
                    seq: cmd.seq,
                    state: ReceiptState::Unknown,
                    executed_steps: 0,
                    writes_verified: false,
                    aborted_at: Some(0),
                    reject_code: None,
                    message: "Simulated transport disconnect after OS write".into(),
                    evidence: VerificationEvidence::Unverified {
                        reason: "disconnect_after_dispatch".into(),
                    },
                    latest_observation: None,
                };
                st.receipts.insert(key, (cmd.args_digest, unknown.clone()));
                return Ok(unknown);
            }

            let writes_verified = saw_write && all_writes_verified;
            let (receipt_state, final_evidence) =
                if saw_dispatched_key || (saw_write && !all_writes_verified) {
                    (
                        ReceiptState::Dispatched,
                        if writes_verified {
                            write_evidence.unwrap_or(evidence)
                        } else {
                            VerificationEvidence::Unverified {
                                reason: "Input dispatched without UI readback".into(),
                            }
                        },
                    )
                } else {
                    (ReceiptState::Verified, write_evidence.unwrap_or(evidence))
                };

            let latest = if cmd.observe_after != ObserveAfterMode::None {
                st.obs_counter += 1;
                let mut snap = st.snapshot.clone();
                snap.sanitize_in_place();
                let ocr_nodes = if cmd.observe_after == ObserveAfterMode::Hybrid {
                    st.ocr_nodes.clone()
                } else {
                    Vec::new()
                };
                let _ = COMPUTER_MAX_VALUE_PREVIEW_CHARS;
                Some(ObservationPayload {
                    observation_id: format!("obs_{}", st.obs_counter),
                    frame_id: None,
                    layout_epoch: st.layout_epoch,
                    window_slot: cmd.window_slot,
                    captured_at_ms: unix_ms(),
                    snapshot: snap,
                    diff: None,
                    ocr_nodes,
                    transform: Some(st.transform.clone()),
                    image_mime: None,
                    image_base64: None,
                    visual_delta_permille: 20,
                    effect_detected: !st.faults.no_focus_change_on_key || saw_write,
                })
            } else {
                None
            };
            let receipt = StepReceipt {
                lease_id: cmd.lease_id,
                epoch: cmd.epoch,
                seq: cmd.seq,
                state: receipt_state,
                executed_steps: cmd.steps.len(),
                writes_verified,
                aborted_at: None,
                reject_code: None,
                message: if receipt_state == ReceiptState::Verified {
                    "Verified".into()
                } else {
                    "Input dispatched; observe again".into()
                },
                evidence: final_evidence,
                latest_observation: latest,
            };
            st.receipts.insert(key, (cmd.args_digest, receipt.clone()));
            Ok(receipt)
        }

        async fn confirm(
            &self,
            lease: &ComputerLease,
            _cmd: ConfirmCommand,
        ) -> Result<ConfirmDecision, String> {
            lease.check_active()?;
            let mut st = self.state.lock();
            if st.faults.mutate_during_confirm {
                st.layout_epoch += 1;
            }
            Ok(ConfirmDecision::Approved {
                confirmed_layout_epoch: st.layout_epoch,
            })
        }

        async fn stop(&self, _lease: &ComputerLease, reason: StopReason) -> Result<(), String> {
            self.state.lock().stopped_reasons.push(reason);
            Ok(())
        }
    }
}
