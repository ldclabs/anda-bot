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
use tokio_util::sync::CancellationToken;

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
            "Prefer file, shell, MCP, and browser_* tools first. Only use `computer_task` when a native desktop app lacks structured APIs; pass long or CJK text via `inputs` for zero-copy value_ref writing and set `stop_before_commit=true` for drafts."
                .to_string(),
        ),
    }
}

/// Shared runtime wired into `Engines` and `/ws/app/v1`.
#[derive(Clone)]
pub struct ComputerRuntime {
    pub bridge: Arc<ComputerBridge>,
    pub sandbox: Arc<SandboxDriver>,
    pub models: Arc<Models>,
    pub home_dir: PathBuf,
    pub provider_bases: Arc<Vec<(String, String)>>,
}

impl ComputerRuntime {
    pub fn new(
        daemon_instance_id: String,
        owner: Principal,
        cfg: ComputerUseConfig,
        models: Arc<Models>,
        home_dir: PathBuf,
        provider_bases: Vec<(String, String)>,
    ) -> Self {
        let sandbox = Arc::new(SandboxDriver::new(cfg.sandbox.clone()));
        let leases = Arc::new(ComputerLeaseManager::new(daemon_instance_id, owner, cfg));
        let bridge = Arc::new(ComputerBridge::new(leases));
        Self {
            bridge,
            sandbox,
            models,
            home_dir,
            provider_bases: Arc::new(provider_bases),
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
        "Operate a user-leased native desktop application window (or isolated sandbox VM) inside a \
         privilege-isolated Computer Use subagent. Always prefer file/shell, MCP, and browser_* \
         tools before using GUI automation. Pass long drafts or CJK content via `inputs` so the \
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
                    str_prop("Clear, verifiable objective to perform inside the leased window."),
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
                        "Suggested application name or bundle ID for the local window picker, or null.",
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
            let request_id = ic_auth_types::Xid::new().to_string();

            let driver = this.driver(target);
            let requested_modality = match cfg.perception.default_mode {
                crate::config::PerceptionPreference::AxOnly => ModalityGrant::AxOnly,
                crate::config::PerceptionPreference::Auto => ModalityGrant::AxOcrAndVision,
            };

            let pre_grant =
                request_meta_extra_as::<String>(&live_meta, INTERNAL_COMPUTER_GRANT_TOKEN_KEY)
                    .and_then(|token| {
                        leases.take_pre_grant(&token, *ctx.caller(), source.as_deref())
                    });

            let (ws_conn_id, windows, granted_scope, granted_modality, local_only) =
                if let Some(pre) = pre_grant {
                    (
                        pre.ws_connection_id,
                        pre.grant.windows,
                        pre.grant.scope,
                        pre.grant.modality,
                        pre.grant.local_only,
                    )
                } else {
                    let prompt_req = LeasePromptRequest {
                        request_id: request_id.clone(),
                        goal: args.goal.clone(),
                        target: target.as_str().to_string(),
                        app_hint: args.app_hint.clone(),
                        required_scope: args.required_scope,
                        requested_modality,
                        input_keys: args.inputs.iter().map(|e| e.key.clone()).collect(),
                        stop_before_commit: args.stop_before_commit,
                    };
                    match driver.request_lease(*ctx.caller(), prompt_req).await {
                        Ok((conn_id, grant)) => (
                            conn_id,
                            grant.windows,
                            grant.scope,
                            grant.modality,
                            grant.local_only,
                        ),
                        Err(err) => return Ok(err_output("lease_denied", err)),
                    }
                };

            let lease = match leases.activate_lease(
                ws_conn_id,
                session_id,
                request_id,
                target,
                windows,
                granted_scope,
                granted_modality,
                local_only,
            ) {
                Ok(lease) => lease,
                Err(err) => return Ok(err_output("lease_activation_failed", err)),
            };

            let active_model = match this.runtime.models.get_model() {
                Some(model) => {
                    if local_only {
                        let name = model.model_name();
                        let is_local = this
                            .runtime
                            .provider_bases
                            .iter()
                            .find(|(m, _)| m == &name)
                            .is_some_and(|(_, base)| is_loopback_api_base(base));
                        if !is_local {
                            leases.release_lease(&lease.lease_id, StopReason::PolicyViolation);
                            return Ok(err_output(
                                "local_only_violation",
                                format!(
                                    "Lease requires local_only inference, but active model '{name}' is not a loopback endpoint."
                                ),
                            ));
                        }
                    }
                    model
                }
                None => {
                    leases.release_lease(&lease.lease_id, StopReason::PolicyViolation);
                    return Ok(err_output("no_active_model", "No active LLM model is loaded."));
                }
            };

            let inputs: HashMap<String, String> = args
                .inputs
                .into_iter()
                .map(|entry| (entry.key, entry.value))
                .collect();

            let may_write_profiles = MemoryPolicy::current(&ctx).may_write();
            let cancel = CancellationToken::new();

            let outcome = subagent::run_computer_subagent(subagent::ComputerSubagentRequest {
                goal: args.goal,
                owner: leases.owner(),
                lease: lease.clone(),
                driver: driver.clone(),
                models: this.runtime.models.clone(),
                active_model,
                cfg,
                home_dir: this.runtime.home_dir.clone(),
                may_write_profiles,
                stop_before_commit: args.stop_before_commit,
                inputs,
                provider_bases: (*this.runtime.provider_bases).clone(),
                cancel,
            })
            .await;

            let _ = driver.stop(&lease, StopReason::UserCompleted).await;
            leases.release_lease(&lease.lease_id, StopReason::UserCompleted);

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
            if crate::engine::agent::is_external_user(&ctx) || *ctx.caller() != leases.owner() {
                return Ok(err_output(
                    "permission_denied",
                    "Only the local owner may inspect Computer Use status.",
                ));
            }
            let cfg = leases.config();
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
