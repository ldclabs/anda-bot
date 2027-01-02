//! Host integration binding [`anda_code_mode`] to `anda_bot`'s policy,
//! workspace grants, and approval flow.

pub(crate) use anda_code_mode::*;

#[cfg(test)]
use anda_core::{FunctionDefinition, Resource, Tool, ToolEffect, ToolOutput};
#[cfg(test)]
use anda_engine::context::{
    AgentCtx, RequestCatalog, TOOLS_CALL_NAME, TOOLS_SEARCH_NAME, TOOLS_SELECT_NAME,
};
#[cfg(test)]
use serde_json::json;

use super::{
    SessionRequestMeta,
    action::{approve_script_change, live_request_meta},
    agent::catalog::{is_model_tool_visible, shell_session_deferred},
    is_external_user,
    shell_runtime::{CliWorkspaceGrants, call_workspace},
};
use crate::{
    engine::MemoryPolicy,
    util::request_meta::{keys, request_meta_extra_as},
};
use anda_core::{BoxError, BoxFut, Principal, RequestMeta, StateFeatures};
use anda_engine::context::BaseCtx;
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

struct BotCodeModeHooks {
    grants: CliWorkspaceGrants,
}

impl CodeModeHooks for BotCodeModeHooks {
    fn live_request_meta(&self, ctx: &BaseCtx) -> RequestMeta {
        live_request_meta(ctx)
    }

    fn is_external_user(&self, ctx: &BaseCtx) -> bool {
        is_external_user(ctx)
    }

    fn may_persist_receipts(&self, ctx: &BaseCtx) -> bool {
        MemoryPolicy::current(ctx).may_write()
    }

    fn is_tool_visible(&self, ctx: &BaseCtx, name: &str) -> bool {
        is_model_tool_visible(ctx, name)
    }

    fn is_tool_deferred(&self, ctx: &BaseCtx, name: &str) -> bool {
        shell_session_deferred(ctx, name)
    }

    fn proxied_tool_name(&self, name: &str, args: &Value) -> Option<String> {
        crate::util::proxied_tool_call(name, args).map(|call| call.name)
    }

    fn resolve_workspace<'a>(
        &'a self,
        ctx: &'a BaseCtx,
        meta: &'a RequestMeta,
        default_workspace: &'a Path,
    ) -> BoxFut<'a, Result<PathBuf, BoxError>> {
        Box::pin(async move {
            let base = ctx.with_caller(*ctx.caller());
            let request_meta = SessionRequestMeta::new(meta.clone());
            request_meta.set_cron_workspace(ctx.get_state::<crate::cron::CronWorkspaceGrant>());
            base.set_state(request_meta);
            match call_workspace(Some(&self.grants), &base).await? {
                Some(path) => Ok(path),
                None => {
                    let workspace = request_meta_extra_as::<PathBuf>(meta, keys::WORKSPACE)
                        .filter(|p| !p.as_os_str().is_empty());
                    Ok(tokio::fs::canonicalize(
                        workspace
                            .as_ref()
                            .map_or(default_workspace, PathBuf::as_path),
                    )
                    .await?)
                }
            }
        })
    }

    fn approve_script_change<'a>(
        &'a self,
        ctx: &'a BaseCtx,
        name: &'a str,
        action: &'a str,
        revision: Option<&'a str>,
        source: Option<&'a str>,
    ) -> BoxFut<'a, Result<(), BoxError>> {
        Box::pin(approve_script_change(ctx, name, action, revision, source))
    }
}

pub(crate) fn new_code_mode(
    home: PathBuf,
    workspace: PathBuf,
    owner: Principal,
    grants: CliWorkspaceGrants,
    digest_key: [u8; 48],
) -> CodeMode {
    let mode = CodeMode::new(
        home,
        workspace,
        owner,
        Arc::new(BotCodeModeHooks { grants }),
        digest_key,
    );
    #[cfg(test)]
    let mode = mode
        .with_worker_executable(test_worker_executable())
        .with_slot_wait(std::time::Duration::from_millis(300));
    mode
}

#[cfg(test)]
fn test_worker_executable() -> PathBuf {
    let executable = std::env::current_exe().expect("current_exe");
    let profile = executable
        .ancestors()
        .find(|dir| dir.ends_with("deps") || dir.ends_with("build"))
        .and_then(|dir| dir.parent())
        .expect("could not locate the Cargo profile directory");
    let name = format!("anda{}", std::env::consts::EXE_SUFFIX);
    let adjacent = profile.join(&name);
    if adjacent.is_file() {
        adjacent
    } else {
        let target = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../target"));
        target.join(profile.file_name().unwrap()).join(name)
    }
}

#[cfg(test)]
#[path = "code_mode_tests.rs"]
mod tests;
