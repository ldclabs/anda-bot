//! Capability-scoped `ComputerLease` lifecycle, Party/RunScope security gates,
//! model-destination enforcement, and composer pre-grant binding.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use anda_core::{Principal, RequestMeta, StateFeatures};
use anda_engine::{context::BaseCtx, unix_ms};
use ic_auth_types::Xid;
use parking_lot::{Mutex, RwLock};
use tokio::sync::Mutex as AsyncMutex;

use super::{
    policy::{TargetPolicyVerdict, check_target_app_policy},
    protocol::{ApplyCommand, ObservationPayload, StopReason},
};
use crate::{
    config::{ComputerTargetKind, ComputerUseConfig},
    engine::{
        agent::{Party, SessionRequestMeta, is_external_user},
        app_protocol::{ComputerGrantSubmit, ComputerWindowSelection, LeaseScope, ModalityGrant},
        goal::GoalToolState,
    },
    util::request_meta::{keys, request_meta_extra_as},
};

/// Internal one-time pre-grant token key stored by `handle_app_submit` on `/ws/app/v1`
/// and stripped from untrusted HTTP/WS inputs.
pub const INTERNAL_COMPUTER_GRANT_TOKEN_KEY: &str = "_anda_internal_computer_grant_token";

fn validate_host_windows(windows: &[ComputerWindowSelection]) -> Result<(), String> {
    if !(1..=3).contains(&windows.len())
        || windows.iter().enumerate().any(|(i, win)| {
            win.window_id.is_empty() || windows[..i].iter().any(|w| w.window_id == win.window_id)
        })
    {
        return Err("Select between 1 and 3 distinct host windows".into());
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct PreApprovedGrant {
    pub caller: Principal,
    pub ws_connection_id: u64,
    pub source: String,
    pub request_id: String,
    pub grant: ComputerGrantSubmit,
    pub created_at_ms: u64,
}

#[derive(Debug)]
pub struct ComputerLease {
    pub lease_id: String,
    pub daemon_instance_id: String,
    pub ws_connection_id: u64,
    pub owner: Principal,
    pub session_id: String,
    pub request_id: String,
    pub target: ComputerTargetKind,
    pub allowed_windows: Vec<ComputerWindowSelection>,
    pub scope: LeaseScope,
    pub modality: ModalityGrant,
    pub local_only: bool,
    pub expires_at_ms: u64,
    pub epoch: u64,
    next_seq: AtomicU64,
    pub revoked: tokio_util::sync::CancellationToken,
    revoke_reason: Mutex<Option<StopReason>>,
    /// Serializes mutating actions inside one lease so concurrent tool calls can never interleave.
    action_lock: AsyncMutex<()>,
    /// Recent observations indexed by `observation_id` (in-memory only, dropped with lease).
    observations: RwLock<HashMap<String, ObservationPayload>>,
}

impl ComputerLease {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        lease_id: String,
        daemon_instance_id: String,
        ws_connection_id: u64,
        owner: Principal,
        session_id: String,
        request_id: String,
        target: ComputerTargetKind,
        allowed_windows: Vec<ComputerWindowSelection>,
        scope: LeaseScope,
        modality: ModalityGrant,
        local_only: bool,
        ttl_secs: u64,
    ) -> Self {
        let now = unix_ms();
        Self {
            lease_id,
            daemon_instance_id,
            ws_connection_id,
            owner,
            session_id,
            request_id,
            target,
            allowed_windows,
            scope,
            modality,
            local_only,
            expires_at_ms: now.saturating_add(ttl_secs.saturating_mul(1000)),
            epoch: 1,
            next_seq: AtomicU64::new(1),
            revoked: tokio_util::sync::CancellationToken::new(),
            revoke_reason: Mutex::new(None),
            action_lock: AsyncMutex::new(()),
            observations: RwLock::new(HashMap::new()),
        }
    }

    pub fn is_active(&self) -> bool {
        !self.revoked.is_cancelled() && unix_ms() < self.expires_at_ms
    }

    pub fn check_active(&self) -> Result<(), String> {
        if self.revoked.is_cancelled() {
            let reason = *self.revoke_reason.lock();
            return Err(format!(
                "Computer lease {} has been revoked ({:?}).",
                self.lease_id, reason
            ));
        }
        if unix_ms() >= self.expires_at_ms {
            self.revoke(StopReason::LeaseExpired);
            return Err(format!("Computer lease {} has expired.", self.lease_id));
        }
        Ok(())
    }

    pub fn revoke(&self, reason: StopReason) {
        self.revoke_reason.lock().get_or_insert(reason);
        self.revoked.cancel();
        self.observations.write().clear();
    }

    pub fn revoke_reason(&self) -> Option<StopReason> {
        *self.revoke_reason.lock()
    }

    pub fn allocate_seq(&self) -> u64 {
        self.next_seq.fetch_add(1, Ordering::SeqCst)
    }

    pub async fn lock_action(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.action_lock.lock().await
    }

    pub fn window_for_slot(&self, slot: usize) -> Result<&ComputerWindowSelection, String> {
        self.allowed_windows
            .get(slot)
            .ok_or_else(|| format!("window_slot {slot} is outside this lease's allowed windows"))
    }

    pub fn invalidate_observations(&self) {
        self.observations.write().clear();
    }

    pub fn has_observations(&self) -> bool {
        !self.observations.read().is_empty()
    }

    /// Check every observation path, including grounding, post-action and reconciliation.
    pub fn validate_observation(
        &self,
        obs: &mut ObservationPayload,
        slot: usize,
    ) -> Result<(), String> {
        self.check_active()?;
        if obs.window_slot != slot {
            return Err("Observation has a different window slot".into());
        }
        if self.target != ComputerTargetKind::Sandbox || !self.allowed_windows.is_empty() {
            let win = self.window_for_slot(slot)?;
            if win.window_id != obs.snapshot.window_id
                || win.pid != obs.snapshot.pid
                || win.app_id != obs.snapshot.app_id
            {
                return Err("Observation does not belong to the leased window".into());
            }
        } else if slot != 0 {
            return Err("Only the primary sandbox window is available".into());
        }
        if (!self.permits_vision() && obs.image_base64.is_some())
            || (!self.permits_local_ocr() && !obs.ocr_nodes.is_empty())
        {
            return Err("Observation exceeds the granted modality".into());
        }
        obs.snapshot.sanitize_in_place();
        if let Some(diff) = &mut obs.diff {
            for node in diff.added.iter_mut().chain(&mut diff.changed) {
                node.sanitize_in_place();
            }
        }
        Ok(())
    }

    pub fn record_observation(&self, obs: ObservationPayload) {
        let mut map = self.observations.write();
        // Bound transient observation cache per lease.
        if map.len() >= 16
            && let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, v)| v.captured_at_ms)
                .map(|(k, _)| k.clone())
        {
            map.remove(&oldest_key);
        }
        map.insert(obs.observation_id.clone(), obs);
    }

    pub fn get_observation(&self, observation_id: &str) -> Option<ObservationPayload> {
        self.observations.read().get(observation_id).cloned()
    }

    #[allow(dead_code)]
    pub fn latest_observation(&self, window_slot: usize) -> Option<ObservationPayload> {
        self.observations
            .read()
            .values()
            .filter(|o| o.window_slot == window_slot)
            .max_by_key(|o| o.captured_at_ms)
            .cloned()
    }

    pub fn permits_foreground(&self) -> bool {
        self.scope == LeaseScope::InteractiveInput
    }

    pub fn permits_edit(&self) -> bool {
        matches!(
            self.scope,
            LeaseScope::BackgroundEdit | LeaseScope::InteractiveInput
        )
    }

    pub fn permits_vision(&self) -> bool {
        self.modality == ModalityGrant::AxOcrAndVision
    }

    pub fn permits_local_ocr(&self) -> bool {
        matches!(
            self.modality,
            ModalityGrant::AxAndLocalOcr | ModalityGrant::AxOcrAndVision
        )
    }
}

/// Validates whether a configured model endpoint is strictly loopback when `local_only` is set.
pub fn is_loopback_api_base(api_base: &str) -> bool {
    reqwest::Url::parse(api_base.trim())
        .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && is_loopback_url(&url))
}

pub(super) fn is_loopback_url(url: &reqwest::Url) -> bool {
    url.username().is_empty()
        && url.password().is_none()
        && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

/// Evaluates whether the calling `BaseCtx` is permitted to acquire a Computer Use lease for `target`.
///
/// Security invariants:
/// - `Party::External(_)` and `is_external_user(ctx)` are unconditionally rejected on all targets.
/// - `Party::McpTrigger(_)` is unconditionally rejected on all targets.
/// - Callers other than `owner` (including trusted shared network `users:` in `config.yaml`) are
///   rejected on all host/virtual-display targets (and require owner everywhere).
/// - `Party::CronJob(_)` and active `/goal` runs are rejected on `HostWindow` and `VirtualDisplay`
///   regardless of `--full-access` or `ApprovalMode::FullAccess`. They are allowed **only** on
///   `ComputerTargetKind::Sandbox` when `cfg.sandbox.enabled && cfg.sandbox.allow_unattended_goal_and_cron`.
pub fn check_party_and_scope_permission(
    ctx: &BaseCtx,
    owner: Principal,
    target: ComputerTargetKind,
    cfg: &ComputerUseConfig,
) -> Result<(), String> {
    if !cfg.enabled {
        return Err(
            "Computer Use is disabled. Enable `computer_use.enabled: true` in config.yaml to opt in."
                .into(),
        );
    }
    if is_external_user(ctx) {
        return Err("External IM senders are never permitted to use Computer Use.".into());
    }
    if *ctx.caller() != owner {
        return Err("Only the local owner may invoke Computer Use.".into());
    }

    let live_meta: RequestMeta = ctx
        .get_state::<SessionRequestMeta>()
        .map(|m| m.get())
        .unwrap_or_else(|| ctx.meta().clone());
    let party = ctx
        .get_state::<SessionRequestMeta>()
        .map(|m| m.party())
        .unwrap_or_else(|| {
            if request_meta_extra_as::<bool>(&live_meta, keys::EXTERNAL_USER).unwrap_or(false) {
                Party::External(0)
            } else if let Some(id) = request_meta_extra_as::<u64>(&live_meta, keys::CRON_JOB_ID) {
                Party::CronJob(id)
            } else if let Some(id) = request_meta_extra_as::<u64>(&live_meta, keys::MCP_TRIGGER_ID)
            {
                Party::McpTrigger(id)
            } else {
                Party::Owner
            }
        });

    match party {
        Party::External(_) => {
            return Err("External IM senders are never permitted to use Computer Use.".into());
        }
        Party::McpTrigger(_) => {
            return Err("MCP event triggers are never permitted to use Computer Use.".into());
        }
        Party::CronJob(_) => {
            if target != ComputerTargetKind::Sandbox {
                return Err(
                    "Scheduled cron jobs cannot operate the host desktop; target an isolated `sandbox` instead."
                        .into(),
                );
            }
            if !cfg.sandbox.enabled || !cfg.sandbox.allow_unattended_goal_and_cron {
                return Err(
                    "Unattended cron Computer Use requires `computer_use.sandbox.enabled: true` and `allow_unattended_goal_and_cron: true`."
                        .into(),
                );
            }
        }
        Party::Owner => {
            let in_goal = ctx
                .get_state::<GoalToolState>()
                .is_some_and(|goal| goal.is_active());
            let from_im_channel = live_meta
                .get_extra_as::<String>(keys::REPLY_TARGET)
                .is_some();
            if in_goal && target != ComputerTargetKind::Sandbox {
                return Err(
                    "Autonomous `/goal` mode cannot operate the host desktop without an isolated `sandbox` target."
                        .into(),
                );
            }
            if in_goal
                && target == ComputerTargetKind::Sandbox
                && (!cfg.sandbox.enabled || !cfg.sandbox.allow_unattended_goal_and_cron)
            {
                return Err(
                    "Autonomous `/goal` Computer Use requires `computer_use.sandbox.enabled: true` and `allow_unattended_goal_and_cron: true`."
                        .into(),
                );
            }
            if from_im_channel && target != ComputerTargetKind::Sandbox {
                return Err(
                    "Remote IM chats cannot operate the local host desktop; use Anda Desktop locally or target a sandbox."
                        .into(),
                );
            }
        }
    }

    if target == ComputerTargetKind::Sandbox && !cfg.sandbox.enabled {
        return Err("Sandbox Computer Use target is not enabled in config.yaml.".into());
    }

    Ok(())
}

/// Manages active leases, single-host-writer exclusivity, and composer pre-grants.
pub struct ComputerLeaseManager {
    daemon_instance_id: String,
    owner: Principal,
    cfg: RwLock<ComputerUseConfig>,
    active_leases: RwLock<HashMap<String, Arc<ComputerLease>>>,
    pre_grants: Mutex<HashMap<String, PreApprovedGrant>>,
}

impl ComputerLeaseManager {
    pub fn new(daemon_instance_id: String, owner: Principal, cfg: ComputerUseConfig) -> Self {
        Self {
            daemon_instance_id,
            owner,
            cfg: RwLock::new(cfg),
            active_leases: RwLock::new(HashMap::new()),
            pre_grants: Mutex::new(HashMap::new()),
        }
    }

    pub fn config(&self) -> ComputerUseConfig {
        self.cfg.read().clone()
    }

    pub fn is_enabled(&self) -> bool {
        self.cfg.read().enabled
    }

    pub fn owner(&self) -> Principal {
        self.owner
    }

    /// Registers a composer-initiated pre-grant bound to an authenticated `/ws/app/v1` submission.
    /// Returns a one-time random token consumed when `computer_task` starts.
    pub fn register_pre_grant(
        &self,
        caller: Principal,
        ws_connection_id: u64,
        source: String,
        request_id: String,
        grant: ComputerGrantSubmit,
    ) -> Result<String, String> {
        if caller != self.owner {
            return Err("Only the local owner may submit a computer grant".into());
        }
        let cfg = self.cfg.read();
        if !cfg.enabled {
            return Err("Computer Use is disabled in config.yaml".into());
        }
        let target = parse_target_kind(&grant.target)?;
        validate_host_windows(&grant.windows)?;
        for win in &grant.windows {
            if let TargetPolicyVerdict::Forbidden(reason) =
                check_target_app_policy(target, &win.app_id, &win.app_name, &win.title, &cfg.safety)
            {
                return Err(reason);
            }
        }
        let token = Xid::new().to_string();
        let mut grants = self.pre_grants.lock();
        let now = unix_ms();
        // Prune stale unconsumed pre-grants older than 5 minutes.
        grants.retain(|_, g| now.saturating_sub(g.created_at_ms) < 5 * 60 * 1000);
        grants.insert(
            token.clone(),
            PreApprovedGrant {
                caller,
                ws_connection_id,
                source,
                request_id,
                grant,
                created_at_ms: now,
            },
        );
        Ok(token)
    }

    /// Consumes a one-time pre-grant token, verifying caller and source match.
    pub fn take_pre_grant(
        &self,
        token: &str,
        caller: Principal,
        source: Option<&str>,
    ) -> Option<PreApprovedGrant> {
        let mut grants = self.pre_grants.lock();
        let entry = grants.remove(token)?;
        if entry.caller != caller {
            return None;
        }
        if source != Some(entry.source.as_str()) {
            return None;
        }
        if unix_ms().saturating_sub(entry.created_at_ms) > 5 * 60 * 1000 {
            return None;
        }
        Some(entry)
    }

    /// Mints and registers a new lease, enforcing single-active-writer exclusivity on Host targets.
    #[allow(clippy::too_many_arguments)]
    pub fn activate_lease(
        &self,
        lease_id: String,
        ws_connection_id: u64,
        session_id: String,
        request_id: String,
        target: ComputerTargetKind,
        windows: Vec<ComputerWindowSelection>,
        scope: LeaseScope,
        modality: ModalityGrant,
        local_only: bool,
    ) -> Result<Arc<ComputerLease>, String> {
        let cfg = self.cfg.read().clone();
        if lease_id.is_empty()
            || lease_id.len() > 128
            || !lease_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err("Invalid Computer Use grant ID".into());
        }
        if target != ComputerTargetKind::Sandbox {
            validate_host_windows(&windows)?;
        }
        if target == ComputerTargetKind::VirtualDisplay && scope == LeaseScope::InteractiveInput {
            return Err("Virtual displays cannot use the host keyboard or pointer".into());
        }
        if cfg.perception.default_mode == crate::config::PerceptionPreference::AxOnly
            && modality != ModalityGrant::AxOnly
        {
            return Err("Computer Use is configured for AX only".into());
        }
        for win in &windows {
            if let TargetPolicyVerdict::Forbidden(reason) =
                check_target_app_policy(target, &win.app_id, &win.app_name, &win.title, &cfg.safety)
            {
                return Err(reason);
            }
        }

        let mut active = self.active_leases.write();
        active.retain(|_, lease| lease.is_active());

        if active.contains_key(&lease_id) {
            return Err("Computer Use lease already active".into());
        }
        // Desktop manages a single HUD, helper observation cache and emergency shortcut.
        if target != ComputerTargetKind::Sandbox {
            let conflict = active.values().any(|existing| {
                existing.target != ComputerTargetKind::Sandbox && existing.is_active()
            });
            if conflict {
                return Err(
                    "Another Computer Use task is already active on this desktop. Wait for it to finish or stop it first."
                        .into(),
                );
            }
        }

        let lease = Arc::new(ComputerLease::new(
            lease_id,
            self.daemon_instance_id.clone(),
            ws_connection_id,
            self.owner,
            session_id,
            request_id,
            target,
            windows,
            scope,
            modality,
            local_only,
            cfg.limits.lease_ttl_secs,
        ));
        active.insert(lease.lease_id.clone(), lease.clone());
        Ok(lease)
    }

    pub fn release_lease(&self, lease_id: &str, reason: StopReason) {
        if let Some(lease) = self.active_leases.write().remove(lease_id) {
            lease.revoke(reason);
        }
    }

    pub fn release_from_connection(&self, connection_id: u64, lease_id: &str, reason: StopReason) {
        let mut active = self.active_leases.write();
        if let Some(lease) = active.get(lease_id)
            && lease.ws_connection_id == connection_id
        {
            lease.revoke(reason);
            active.remove(lease_id);
        }
    }

    pub fn revoke_by_connection(&self, ws_connection_id: u64, reason: StopReason) -> usize {
        self.pre_grants
            .lock()
            .retain(|_, g| g.ws_connection_id != ws_connection_id);
        let mut active = self.active_leases.write();
        let mut count = 0usize;
        active.retain(|_, lease| {
            if lease.ws_connection_id == ws_connection_id {
                lease.revoke(reason);
                count += 1;
                false
            } else {
                true
            }
        });
        count
    }

    pub fn revoke_by_session(&self, session_id: &str, reason: StopReason) -> usize {
        self.pre_grants.lock().retain(|_, g| g.source != session_id);
        let mut active = self.active_leases.write();
        let mut count = 0usize;
        active.retain(|_, lease| {
            if lease.session_id == session_id {
                lease.revoke(reason);
                count += 1;
                false
            } else {
                true
            }
        });
        count
    }

    pub fn revoke_all(&self, reason: StopReason) -> usize {
        self.pre_grants.lock().clear();
        let mut active = self.active_leases.write();
        let count = active.len();
        for lease in active.values() {
            lease.revoke(reason);
        }
        active.clear();
        count
    }

    pub fn active_summaries(&self) -> Vec<LeaseSummary> {
        let active = self.active_leases.read();
        active
            .values()
            .filter(|l| l.is_active())
            .map(|l| LeaseSummary {
                lease_id: l.lease_id.clone(),
                daemon_instance_id: l.daemon_instance_id.clone(),
                session_id: l.session_id.clone(),
                request_id: l.request_id.clone(),
                target: l.target.as_str().to_string(),
                scope: l.scope,
                modality: l.modality,
                local_only: l.local_only,
                window_count: l.allowed_windows.len(),
                expires_at_ms: l.expires_at_ms,
            })
            .collect()
    }
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseSummary {
    pub lease_id: String,
    pub daemon_instance_id: String,
    pub session_id: String,
    pub request_id: String,
    pub target: String,
    pub scope: LeaseScope,
    pub modality: ModalityGrant,
    pub local_only: bool,
    pub window_count: usize,
    pub expires_at_ms: u64,
}

pub fn parse_target_kind(raw: &str) -> Result<ComputerTargetKind, String> {
    match raw {
        "host_window" => Ok(ComputerTargetKind::HostWindow),
        "virtual_display" => Ok(ComputerTargetKind::VirtualDisplay),
        "sandbox" => Ok(ComputerTargetKind::Sandbox),
        other => Err(format!(
            "Unsupported Computer Use target '{other}'. Expected host_window, virtual_display, or sandbox."
        )),
    }
}

/// Validates an outgoing `ApplyCommand` against its `ComputerLease` before dispatching to any driver.
pub fn validate_apply_against_lease(
    lease: &ComputerLease,
    cmd: &ApplyCommand,
) -> Result<(), String> {
    lease.check_active()?;
    if cmd.lease_id != lease.lease_id || cmd.epoch != lease.epoch {
        return Err("ApplyCommand lease/epoch mismatch".into());
    }
    if !lease.allowed_windows.is_empty()
        && lease.window_for_slot(cmd.window_slot)?.window_id != cmd.window_id
    {
        return Err("ApplyCommand window does not match its leased slot".into());
    }
    if !lease.permits_edit() {
        return Err("Current lease is observe_only; edit actions are forbidden".into());
    }
    if (cmd.allow_foreground || cmd.steps.iter().any(|s| s.op.requires_foreground()))
        && !lease.permits_foreground()
    {
        return Err(
            "Foreground input requires an interactive_input lease; current lease is background_edit."
                .into(),
        );
    }
    if cmd.steps.is_empty() || cmd.steps.len() > super::protocol::COMPUTER_MAX_MICRO_STEPS {
        return Err(format!(
            "Micro-batch must contain 1..={} steps",
            super::protocol::COMPUTER_MAX_MICRO_STEPS
        ));
    }
    Ok(())
}
