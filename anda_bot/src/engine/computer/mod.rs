//! Anda Bot HCCU (Hybrid Capability-Scoped Computer Use) engine subsystem.
//!
//! Public model-facing surface (registered only when `computer_use.enabled == true`):
//! - `computer_task` (`ToolEffect::Mutating`): acquires/uses a capability-scoped `ComputerLease`
//!   and delegates execution to the privilege-isolated `ComputerSubagent`.
//! - `computer_status` (`ToolEffect::ReadOnly`): reports driver health, permissions, and active leases.
//!
//! Client-only control API (always exported for `anda computer doctor|status|stop`, hidden from LLM):
//! - `computer_api`: owner-only diagnostics and emergency lease revocation.

pub mod adapters;
pub mod bridge;
pub mod grounding;
pub mod lease;
pub mod policy;
pub mod primitives;
pub mod protocol;
pub mod subagent;

#[cfg(test)]
mod tests;

use std::{collections::HashMap, path::PathBuf, sync::Arc};

use anda_core::{
    BoxError, FunctionDefinition, Principal, Resource, StateFeatures, Tool, ToolEffect,
    ToolGroupInfo, ToolOutput, ToolPresentation, Usage,
};
use anda_engine::{context::BaseCtx, model::Models};
use serde::Deserialize;
use serde_json::{Value, json};

pub use bridge::{
    ComputerBridge, ComputerDriver, ComputerRegisterArgs, ComputerStoppedNotification,
    ComputerWsCommand, LeasePromptRequest, SandboxDriver,
};
pub use lease::{
    ComputerLeaseManager, INTERNAL_COMPUTER_GRANT_TOKEN_KEY, check_party_and_scope_permission,
    is_loopback_api_base, parse_target_kind,
};
pub use protocol::StopReason;

use crate::{
    config::{ComputerTargetKind, ComputerUseConfig},
    engine::{
        agent::{SessionRequestMeta, memory_policy::MemoryPolicy},
        app_protocol::{LeaseScope, ModalityGrant},
    },
    util::{
        json_schema::{bool_prop, enum_prop, opt_str, str_prop, strict_object},
        request_meta::{keys, request_meta_extra_as},
        tool_response::{ToolError, ToolResponse as Response},
    },
};

/// Ephemeral binding for a local desktop submission. Never persisted in conversation metadata.
#[derive(serde::Serialize, Deserialize)]
pub(crate) struct DesktopOrigin {
    pub connection_id: u64,
    pub request_id: String,
    pub token: Option<String>,
}

pub const COMPUTER_GROUP_ID: &str = "computer";
pub const COMPUTER_TASK_NAME: &str = "computer_task";
pub const COMPUTER_STATUS_NAME: &str = "computer_status";
pub const COMPUTER_API_NAME: &str = "computer_api";

pub(crate) fn ok_output(
    result: Value,
    model_output: Option<ToolPresentation>,
    usage: Usage,
    is_error: Option<bool>,
) -> ToolOutput<Response> {
    let mut out = ToolOutput::new(Response::Ok {
        result,
        next_cursor: None,
    });
    out.usage = usage;
    out.is_error = is_error;
    out.model_output = model_output;
    out
}

pub(crate) fn err_output(code: &str, message: impl Into<String>) -> ToolOutput<Response> {
    let mut out = ToolOutput::new(Response::Err {
        error: ToolError {
            code: code.to_string(),
            message: message.into(),
            ..Default::default()
        },
        result: None,
    });
    out.is_error = Some(true);
    out
}

fn computer_group() -> ToolGroupInfo {
    ToolGroupInfo {
        id: COMPUTER_GROUP_ID.to_string(),
        title: "Computer Use".to_string(),
        description: "Window-scoped native desktop automation running inside a privilege-isolated subagent with local owner leases and readback verification.".to_string(),
        instructions: Some(
            "Prefer structured tools unless the user wants to operate a native app. Use one `computer_task` for the full workflow across up to three user-selected windows, including verification. Pass long or CJK text via `inputs` for value_ref writing and set `stop_before_commit=true` for drafts."
                .to_string(),
        ),
    }
}

/// A local-only lease uses dedicated clients, so a shared model name, a proxy or
/// a redirect cannot route a frame to a remote provider.
pub(crate) fn local_models(cfg: &crate::config::Config) -> Result<Models, BoxError> {
    if !cfg.computer_use.enabled {
        return Ok(Models::default());
    }
    let providers: Vec<_> = cfg
        .model
        .providers_with_env_api_keys()
        .into_iter()
        .filter(|p| {
            !p.disabled
                && matches!(p.auth, crate::config::ModelAuth::ApiKey)
                && is_loopback_api_base(&p.api_base)
        })
        .map(|p| p.engine_config())
        .collect();
    if providers.is_empty() {
        return Ok(Models::default());
    }
    let client = crate::util::http_client::build_http_client(None, |builder| {
        builder
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
    })?;
    Ok(Models::from_configs(&providers, client))
}

/// Shared runtime wired into `Engines` and `/ws/app/v1`.
#[derive(Clone)]
pub struct ComputerRuntime {
    pub bridge: Arc<ComputerBridge>,
    pub sandbox: Arc<SandboxDriver>,
    pub models: Arc<Models>,
    pub home_dir: PathBuf,
    pub local_models: Arc<Models>,
}

impl ComputerRuntime {
    pub fn new(
        daemon_instance_id: String,
        owner: Principal,
        cfg: ComputerUseConfig,
        models: Arc<Models>,
        home_dir: PathBuf,
        local_models: Arc<Models>,
    ) -> Self {
        let sandbox = Arc::new(SandboxDriver::new(cfg.sandbox.clone()));
        let leases = Arc::new(ComputerLeaseManager::new(daemon_instance_id, owner, cfg));
        let bridge = Arc::new(ComputerBridge::new(leases));
        Self {
            bridge,
            sandbox,
            models,
            home_dir,
            local_models,
        }
    }

    pub fn leases(&self) -> &Arc<ComputerLeaseManager> {
        self.bridge.leases()
    }

    pub fn is_enabled(&self) -> bool {
        self.leases().is_enabled()
    }

    pub fn driver_for_target(&self, target: ComputerTargetKind) -> Arc<dyn ComputerDriver> {
        match target {
            ComputerTargetKind::Sandbox => self.sandbox.clone(),
            ComputerTargetKind::HostWindow | ComputerTargetKind::VirtualDisplay => {
                self.bridge.clone()
            }
        }
    }
}

// A cancelled tool future may be dropped before it can await normal cleanup.
struct LeaseCleanup {
    leases: Arc<ComputerLeaseManager>,
    driver: Arc<dyn ComputerDriver>,
    lease: Arc<lease::ComputerLease>,
    stopped: bool,
}

impl Drop for LeaseCleanup {
    fn drop(&mut self) {
        if self.stopped {
            return;
        }
        let driver = self.driver.clone();
        let lease = self.lease.clone();
        self.leases
            .release_lease(&lease.lease_id, StopReason::SessionCancelled);
        tokio::spawn(async move {
            let _ = driver.stop(&lease, StopReason::SessionCancelled).await;
        });
    }
}

#[derive(Clone)]
pub struct ComputerTaskTool {
    runtime: ComputerRuntime,
    #[cfg(test)]
    test_driver: Option<Arc<dyn ComputerDriver>>,
}

impl ComputerTaskTool {
    pub fn new(runtime: ComputerRuntime) -> Self {
        Self {
            runtime,
            #[cfg(test)]
            test_driver: None,
        }
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub fn with_test_driver(mut self, driver: Arc<dyn ComputerDriver>) -> Self {
        self.test_driver = Some(driver);
        self
    }

    fn driver(&self, target: ComputerTargetKind) -> Arc<dyn ComputerDriver> {
        #[cfg(test)]
        if let Some(driver) = &self.test_driver {
            return driver.clone();
        }
        self.runtime.driver_for_target(target)
    }
}

#[derive(Debug, Deserialize)]
pub struct ComputerTaskInputEntry {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Deserialize)]
pub struct ComputerTaskArgs {
    pub goal: String,
    pub target: String,
    pub app_hint: Option<String>,
    pub required_scope: LeaseScope,
    pub inputs: Vec<ComputerTaskInputEntry>,
    pub stop_before_commit: bool,
}

impl Tool<BaseCtx> for ComputerTaskTool {
    type Args = ComputerTaskArgs;
    type Output = Response;

    fn name(&self) -> String {
        COMPUTER_TASK_NAME.to_string()
    }

    fn group(&self) -> Option<ToolGroupInfo> {
        Some(computer_group())
    }

    fn description(&self) -> String {
        "Operate one to three user-selected native application windows (or an isolated sandbox VM) inside a \
         privilege-isolated Computer Use subagent. Each call needs a fresh window grant. Include \
         all steps and verification in one goal. Do not re-request a declined lease or repeat \
         dispatched input. Prefer background_edit for accessible buttons and fields. \
         Pass long drafts or CJK content via `inputs` so the \
         executor writes them via `value_ref` with exact readback verification."
            .to_string()
    }

    fn definition(&self) -> FunctionDefinition {
        let input_item = strict_object([
            (
                "key",
                str_prop(
                    "Short identifier referenced as value_ref inside the UI task (e.g. draft_1).",
                ),
            ),
            (
                "value",
                str_prop("Exact text value to write into the approved target field."),
            ),
        ]);
        FunctionDefinition {
            name: self.name(),
            description: self.description(),
            parameters: strict_object([
                (
                    "goal",
                    str_prop(
                        "Verifiable objective. For work across windows, name the source and destination and include all steps in this goal.",
                    ),
                ),
                (
                    "target",
                    enum_prop(
                        &["host_window", "virtual_display", "sandbox"],
                        "Execution target: host_window (default interactive desktop), virtual_display, or sandbox (isolated VM/container).",
                    ),
                ),
                (
                    "app_hint",
                    opt_str(
                        "Primary application name or bundle ID for the local picker, or null. The user can add other windows in the same picker.",
                    ),
                ),
                (
                    "required_scope",
                    enum_prop(
                        &["observe_only", "background_edit", "interactive_input"],
                        "Minimum permission scope required. Prefer observe_only or background_edit over interactive_input.",
                    ),
                ),
                (
                    "inputs",
                    json!({
                        "type": "array",
                        "description": "Read-only key/value strings passed as value_ref references so long text is written verbatim without LLM re-copying.",
                        "items": input_item,
                    }),
                ),
                (
                    "stop_before_commit",
                    bool_prop(
                        "When true, stops before Send/Save/Submit/Publish/Delete/Pay and hands off the final confirmation step to the user.",
                    ),
                ),
            ]),
            strict: Some(true),
        }
    }

    fn effect(&self, _args: &Value) -> ToolEffect {
        ToolEffect::Mutating
    }

    async fn call(
        &self,
        ctx: BaseCtx,
        args: Self::Args,
        _resources: Vec<Resource>,
    ) -> Result<ToolOutput<Self::Output>, BoxError> {
        let this = self.clone();
        crate::util::boxed(async move {
            let target = match parse_target_kind(&args.target) {
                Ok(t) => t,
                Err(err) => return Ok(err_output("invalid_target", err)),
            };
            let leases = this.runtime.leases();
            let cfg = leases.config();

            if let Err(err) = check_party_and_scope_permission(&ctx, leases.owner(), target, &cfg) {
                return Ok(err_output("permission_denied", err));
            }

            let live_meta = ctx
                .get_state::<SessionRequestMeta>()
                .map(|m| m.get())
                .unwrap_or_else(|| ctx.meta().clone());
            let source = request_meta_extra_as::<String>(&live_meta, keys::SOURCE);
            let session_id = source.clone().unwrap_or_else(|| "local".to_string());
            let origin = request_meta_extra_as::<DesktopOrigin>(
                &live_meta,
                INTERNAL_COMPUTER_GRANT_TOKEN_KEY,
            );
            let request_id = origin
                .as_ref()
                .map(|o| o.request_id.clone())
                .unwrap_or_else(|| ic_auth_types::Xid::new().to_string());
            let models = Models::from_clone(&this.runtime.models);
            let Some(mut active_model) = models.get_model() else {
                return Ok(err_output(
                    "no_active_model",
                    "No active LLM model is loaded.",
                ));
            };

            let driver = this.driver(target);
            let requested_modality = match cfg.perception.default_mode {
                crate::config::PerceptionPreference::AxOnly => ModalityGrant::AxOnly,
                crate::config::PerceptionPreference::Auto => ModalityGrant::AxOcrAndVision,
            };

            let pre_grant = origin.as_ref().and_then(|o| {
                let pre =
                    leases.take_pre_grant(o.token.as_deref()?, *ctx.caller(), source.as_deref())?;
                (pre.request_id == o.request_id && pre.ws_connection_id == o.connection_id)
                    .then_some(pre)
            });

            let (ws_conn_id, grant) = if let Some(pre) = pre_grant {
                (pre.ws_connection_id, pre.grant)
            } else {
                let prompt_req = LeasePromptRequest {
                    connection_id: origin.as_ref().map(|o| o.connection_id),
                    request_id: request_id.clone(),
                    planner: active_model.model_name(),
                    grounding_model: (requested_modality == ModalityGrant::AxOcrAndVision)
                        .then(|| {
                            grounding::resolve_grounding_model(&models, &cfg)
                                .ok()
                                .map(|m| m.model_name())
                        })
                        .flatten(),
                    goal: args.goal.clone(),
                    target: target.as_str().to_string(),
                    app_hint: args.app_hint.clone(),
                    required_scope: args.required_scope,
                    requested_modality,
                    input_keys: args.inputs.iter().map(|e| e.key.clone()).collect(),
                    stop_before_commit: args.stop_before_commit,
                };
                match driver.request_lease(*ctx.caller(), prompt_req).await {
                    Ok(grant) => grant,
                    Err(err) => return Ok(err_output("lease_denied", err)),
                }
            };

            if grant.target != target.as_str() {
                driver
                    .discard_grant(ws_conn_id, *ctx.caller(), &grant.grant_id)
                    .await;
                return Ok(err_output(
                    "lease_denied",
                    "Grant does not match requested target",
                ));
            }
            // A wider composer grant cannot elevate a read-only task.
            let scope = std::cmp::min(grant.scope, args.required_scope);
            let grant_id = grant.grant_id.clone();
            let lease = match leases.activate_lease(
                grant.grant_id,
                ws_conn_id,
                session_id,
                request_id,
                target,
                grant.windows,
                scope,
                grant.modality,
                grant.local_only,
            ) {
                Ok(lease) => lease,
                Err(err) => {
                    // Desktop is waiting for this grant's first observation.
                    driver
                        .discard_grant(ws_conn_id, *ctx.caller(), &grant_id)
                        .await;
                    return Ok(err_output("lease_activation_failed", err));
                }
            };

            // Pin both planning and grounding for the duration of this lease.
            let mut cleanup = LeaseCleanup {
                leases: leases.clone(),
                driver: driver.clone(),
                lease: lease.clone(),
                stopped: false,
            };
            let models = if lease.local_only {
                let local = Models::from_clone(&this.runtime.local_models);
                let name = active_model.model_name();
                let Some(planner) = local.get(&name).filter(|m| m.model_name() == name) else {
                    return Ok(err_output(
                        "local_only_violation",
                        "Local-only lease requires a loopback planner.",
                    ));
                };
                active_model = planner;
                local.set_model(active_model.clone());
                local
            } else {
                models
            };

            let inputs: HashMap<String, String> = args
                .inputs
                .into_iter()
                .map(|entry| (entry.key, entry.value))
                .collect();

            let may_write_profiles = MemoryPolicy::current(&ctx).may_write();
            let cancel = ctx.cancellation_token();

            let outcome = subagent::run_computer_subagent(subagent::ComputerSubagentRequest {
                goal: args.goal,
                owner: leases.owner(),
                lease: lease.clone(),
                driver: driver.clone(),
                models: Arc::new(models),
                active_model,
                cfg,
                home_dir: this.runtime.home_dir.clone(),
                may_write_profiles,
                stop_before_commit: args.stop_before_commit,
                inputs,
                cancel,
            })
            .await;

            let reason = lease.revoke_reason().unwrap_or_else(|| {
                if outcome
                    .as_ref()
                    .is_ok_and(|o| o.status == subagent::ComputerTaskStatus::NeedsUser)
                {
                    StopReason::UserHandoff
                } else {
                    StopReason::UserCompleted
                }
            });
            leases.release_lease(&lease.lease_id, reason);
            let _ = driver.stop(&lease, reason).await;
            cleanup.stopped = true;

            match outcome {
                Ok(outcome) => Ok(ok_output(
                    serde_json::to_value(&outcome)?,
                    None,
                    outcome.usage,
                    None,
                )),
                Err(err) => Ok(err_output("computer_task_failed", err.to_string())),
            }
        })
        .await
    }
}

#[derive(Clone)]
pub struct ComputerStatusTool {
    runtime: ComputerRuntime,
}

impl ComputerStatusTool {
    pub fn new(runtime: ComputerRuntime) -> Self {
        Self { runtime }
    }
}

#[derive(Debug, Deserialize)]
pub struct ComputerStatusArgs {
    pub action: String,
}

impl Tool<BaseCtx> for ComputerStatusTool {
    type Args = ComputerStatusArgs;
    type Output = Response;

    fn name(&self) -> String {
        COMPUTER_STATUS_NAME.to_string()
    }

    fn group(&self) -> Option<ToolGroupInfo> {
        Some(computer_group())
    }

    fn description(&self) -> String {
        "Inspect Computer Use readiness, Desktop helper permissions (Accessibility / Screen Recording / UIA / Portal), sandbox availability, and active leases."
            .to_string()
    }

    fn definition(&self) -> FunctionDefinition {
        FunctionDefinition {
            name: self.name(),
            description: self.description(),
            parameters: strict_object([(
                "action",
                enum_prop(
                    &["health", "doctor", "active_lease"],
                    "Status inspection action.",
                ),
            )]),
            strict: Some(true),
        }
    }

    fn effect(&self, _args: &Value) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    async fn call(
        &self,
        ctx: BaseCtx,
        args: Self::Args,
        _resources: Vec<Resource>,
    ) -> Result<ToolOutput<Self::Output>, BoxError> {
        let runtime = self.runtime.clone();
        crate::util::boxed(async move {
            let leases = runtime.leases();
            let cfg = leases.config();
            if let Err(err) = check_party_and_scope_permission(
                &ctx,
                leases.owner(),
                ComputerTargetKind::HostWindow,
                &cfg,
            ) {
                return Ok(err_output("permission_denied", err));
            }
            match args.action.as_str() {
                "active_lease" => Ok(ok_output(
                    json!({
                        "enabled": cfg.enabled,
                        "activeLeases": leases.active_summaries(),
                    }),
                    None,
                    Usage::default(),
                    None,
                )),
                _ => {
                    let host_health = runtime.bridge.health(*ctx.caller()).await.ok();
                    let sandbox_health = runtime.sandbox.health(*ctx.caller()).await.ok();
                    Ok(ok_output(
                        json!({
                            "enabled": cfg.enabled,
                            "defaultTarget": cfg.default_target.as_str(),
                            "host": host_health,
                            "sandbox": sandbox_health,
                            "activeLeases": leases.active_summaries(),
                        }),
                        None,
                        Usage::default(),
                        None,
                    ))
                }
            }
        })
        .await
    }
}

/// Client-only control API exported for `anda computer doctor|status|stop|sandbox`.
/// Always hidden from the LLM via `catalog::is_hidden_model_tool`.
#[derive(Clone)]
pub struct ComputerApiTool {
    runtime: ComputerRuntime,
}

impl ComputerApiTool {
    pub fn new(runtime: ComputerRuntime) -> Self {
        Self { runtime }
    }
}

#[derive(Debug, Deserialize)]
pub struct ComputerApiArgs {
    pub action: String,
}

impl Tool<BaseCtx> for ComputerApiTool {
    type Args = ComputerApiArgs;
    type Output = Response;

    fn name(&self) -> String {
        COMPUTER_API_NAME.to_string()
    }

    fn description(&self) -> String {
        "Client control-plane API for Computer Use diagnostics and emergency lease stop."
            .to_string()
    }

    fn definition(&self) -> FunctionDefinition {
        FunctionDefinition {
            name: self.name(),
            description: self.description(),
            parameters: strict_object([(
                "action",
                enum_prop(
                    &["health", "doctor", "active_lease", "stop_all"],
                    "Control action.",
                ),
            )]),
            strict: Some(true),
        }
    }

    fn effect(&self, args: &Value) -> ToolEffect {
        crate::util::tool_effect::effect_by_args(args, |parsed: &ComputerApiArgs| {
            parsed.action != "stop_all"
        })
    }

    async fn call(
        &self,
        ctx: BaseCtx,
        args: Self::Args,
        _resources: Vec<Resource>,
    ) -> Result<ToolOutput<Self::Output>, BoxError> {
        let runtime = self.runtime.clone();
        crate::util::boxed(async move {
            let leases = runtime.leases();
            if crate::engine::agent::is_external_user(&ctx) || *ctx.caller() != leases.owner() {
                return Ok(err_output(
                    "permission_denied",
                    "Only the local owner may access computer_api.",
                ));
            }
            let cfg = leases.config();
            match args.action.as_str() {
                "stop_all" => {
                    let revoked = leases.revoke_all(StopReason::CliStop);
                    Ok(ok_output(
                        json!({ "revoked": revoked, "activeLeases": leases.active_summaries() }),
                        None,
                        Usage::default(),
                        None,
                    ))
                }
                "active_lease" => Ok(ok_output(
                    json!({
                        "enabled": cfg.enabled,
                        "activeLeases": leases.active_summaries(),
                    }),
                    None,
                    Usage::default(),
                    None,
                )),
                _ => {
                    let host_health = runtime.bridge.health(*ctx.caller()).await.ok();
                    let sandbox_health = runtime.sandbox.health(*ctx.caller()).await.ok();
                    Ok(ok_output(
                        json!({
                            "enabled": cfg.enabled,
                            "defaultTarget": cfg.default_target.as_str(),
                            "host": host_health,
                            "sandbox": sandbox_health,
                            "activeLeases": leases.active_summaries(),
                        }),
                        None,
                        Usage::default(),
                        None,
                    ))
                }
            }
        })
        .await
    }
}
