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
    project_fs::read_for_code_mode_open,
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
    workspaces: Vec<PathBuf>,
    grants: CliWorkspaceGrants,
    digest_key: [u8; 48],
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

    fn tool_output_hint(&self, name: &str) -> Option<&'static str> {
        match name {
            "list_cron_runs" | "list_cron_jobs" => {
                Some("dict: page['result'] is a list; use page.get('next_cursor')")
            }
            "shell" => Some(
                "dict: out.get('stdout'), out.get('stderr'), out['state'], out.get('exit_code'), out['task_id']",
            ),
            "shell_session" => {
                Some("dict: out.get('command'), out.get('sessions'), out.get('log')")
            }
            "recall_memory" => Some("str: recalled memory context or bounded recall packet"),
            "skills_list" => Some("dict: out['skills'] (list); use out.get('next_cursor')"),
            "skills_read" => Some(
                "dict: out['content'], out['execution'], out['base_dir'], out.get('resources', []), out.get('next_cursor')",
            ),
            "mcp_resources" => Some(
                "dict: out.get('resources')/out.get('servers')/out.get('templates')/out.get('contents')/out.get('skills')/out.get('text')",
            ),
            "synthesize_speech" => {
                Some("dict: out['artifact'], out['mime_type'], out['format'], out['size']")
            }
            "transcribe_audio" => Some("dict: out['text'], out['provider'], out['file_name']"),
            "conversations_api"
            | "resources_api"
            | "bookmarks_api"
            | "list_im_channels"
            | "send_im_message"
            | "list_mcp_events"
            | "create_event_trigger"
            | "manage_event_trigger"
            | "add_mcp_server"
            | "connect_mcp_server"
            | "manage_mcp_server"
            | "brain_attention"
            | "brain_respond"
            | "brain_runtime_status"
            | "brain_feedback"
            | "browser_tabs"
            | "browser_page"
            | "browser_input"
            | "browser_script"
            | "goal"
            | "update_plan"
            | "create_cron_job"
            | "update_cron_job"
            | "manage_cron_job"
            | "skills_api" => Some("dict: out['result'] (and optional out.get('next_cursor'))"),
            _ => None,
        }
    }

    fn receipt_target(&self, tool: &str, args: &Value) -> Option<String> {
        if !tool.eq_ignore_ascii_case("send_im_message") {
            return None;
        }
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        use sha3::{Digest, Sha3_384};
        let mut bytes = self.digest_key.to_vec();
        serde_json::to_writer(
            &mut bytes,
            &(&args["channel"], &args["recipient"], &args["thread"]),
        )
        .ok()?;
        let encoded = URL_SAFE_NO_PAD.encode(Sha3_384::digest(&bytes));
        Some(encoded[..16].to_owned())
    }

    fn classify_dispatch_error(&self, err: &BoxError) -> Option<&'static str> {
        let message = err.to_string();
        if message.contains("action denied:")
            || (message.contains("approval for the") && message.contains("expired:"))
        {
            Some("approval_denied")
        } else if message.contains("approval_required")
            || message.contains("nobody can")
            || message.contains("requires user approval")
        {
            Some("approval_required")
        } else if message.contains("external users may only")
            || message.contains("External users cannot")
        {
            Some("scope_denied")
        } else {
            None
        }
    }

    fn read_file_for_open<'a>(
        &'a self,
        ctx: &'a BaseCtx,
        path: &'a str,
        for_append: bool,
        max_bytes: usize,
    ) -> BoxFut<'a, Option<Result<Value, BoxError>>> {
        Box::pin(async move {
            Some(
                read_for_code_mode_open(
                    &self.workspaces,
                    &self.grants,
                    ctx,
                    path,
                    for_append,
                    max_bytes,
                )
                .await,
            )
        })
    }
}

pub(crate) fn new_code_mode(
    home: PathBuf,
    default_workspace: PathBuf,
    workspaces: Vec<PathBuf>,
    owner: Principal,
    grants: CliWorkspaceGrants,
    digest_key: [u8; 48],
) -> CodeMode {
    let mode = CodeMode::new(
        home,
        default_workspace,
        owner,
        Arc::new(BotCodeModeHooks {
            workspaces,
            grants,
            digest_key,
        }),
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
