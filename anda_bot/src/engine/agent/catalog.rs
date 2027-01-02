//! Request-scoped model tool visibility and policy catalog.
//!
//! Always installed on `AndaBot` session contexts (directly via
//! [`BotToolCatalog`], or delegated through `CodeMode` when Code Mode is active)
//! so `MemoryPolicy`, client-only API hiding, and external-user guards apply
//! consistently across `ctx.definitions`, `ctx.tool_groups`, `tools_search`,
//! `tools_select`, `tools_groups`, and `CompletionRunner`.

use anda_core::{AgentContext, CompletionRequest, StateFeatures, ToolProvider};
use anda_engine::{
    context::{
        AgentCtx, BaseCtx, RequestCatalog, TOOLS_CALL_NAME, TOOLS_GROUPS_NAME, TOOLS_SEARCH_NAME,
        TOOLS_SELECT_NAME,
    },
    extension::output::ReadOutputTool,
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use super::{
    AndaBot, SHELL_SESSION_NAME, memory_policy::MemoryPolicy, session::SessionRequestMeta,
};
use crate::{
    channel,
    engine::{ActionsTool, McpResourcesTool, multimodal},
    transcription::TranscriptionManager,
    tts::TtsManager,
    util::request_meta::{keys, request_meta_extra_as},
};

/// The runner executes pending calls and prepares the next model request
/// inside the same next(). Keep the definition in the runner and let its
/// catalog expose it as soon as the shell hook reports a task or a log.
#[derive(Clone, Default)]
struct ShellSessionReady(Arc<AtomicBool>);

pub(super) fn defer_shell_session(ctx: &AgentCtx, req: &mut CompletionRequest) {
    if req.tools.iter().any(|def| def.name == SHELL_SESSION_NAME) {
        return;
    }
    req.tools
        .extend(ctx.tool_definitions(Some(&[SHELL_SESSION_NAME.into()])));
    ctx.base.set_state(ShellSessionReady::default());
}

pub(super) fn activate_shell_session(ctx: &BaseCtx) {
    if ctx.agent == AndaBot::NAME
        && let Some(ready) = ctx.get_state::<ShellSessionReady>()
    {
        ready.0.store(true, Ordering::Relaxed);
    }
}

/// Hides `shell_session` in the root session until a shell result needs it.
/// Engine discovery uses the same visibility, so `tools_select` cannot return
/// it before then. Nested agents and execution checks are unaffected.
pub(crate) fn shell_session_deferred(ctx: &BaseCtx, name: &str) -> bool {
    name == SHELL_SESSION_NAME
        && ctx.agent == AndaBot::NAME
        && ctx
            .get_state::<ShellSessionReady>()
            .is_some_and(|ready| !ready.0.load(Ordering::Relaxed))
}

/// Tools registered in the engine only for client/control-plane APIs (or self
/// recursion) that should never appear in the LLM's tool catalog, discovery,
/// or Code Mode execution.
pub(crate) fn is_hidden_model_tool(lowercase_name: &str) -> bool {
    matches!(
        lowercase_name,
        AndaBot::NAME
            | ActionsTool::NAME
            | AndaBot::TOOL_NAME
            | crate::engine::computer::COMPUTER_API_NAME
    )
}

/// Explicit allowlist of model tools callable during an untrusted external IM
/// user turn. Everything owner-scoped (shell, local files, browser, private
/// memory/conversations/bookmarks/resources, goal mode, cron, skills, and MCP
/// server management) is excluded by default; `send_im_message` is further
/// locked to the original route by `approve_im_send`, and `mcp_*` tools/resources
/// are gated per server by `allow_external_users`.
fn is_external_user_allowed_tool(lowercase_name: &str) -> bool {
    matches!(
        lowercase_name,
        TOOLS_CALL_NAME
            | TOOLS_SEARCH_NAME
            | TOOLS_SELECT_NAME
            | TOOLS_GROUPS_NAME
            | ReadOutputTool::NAME
            | channel::SendImMessageTool::NAME
            | multimodal::IMAGE_UNDERSTANDING_AGENT_NAME
            | multimodal::AUDIO_UNDERSTANDING_AGENT_NAME
            | multimodal::VIDEO_UNDERSTANDING_AGENT_NAME
            | multimodal::OTHER_UNDERSTANDING_AGENT_NAME
            | TtsManager::NAME
            | TranscriptionManager::NAME
            | McpResourcesTool::NAME
    ) || lowercase_name.starts_with("mcp_")
}

pub(crate) fn is_external_user(ctx: &BaseCtx) -> bool {
    // Inside a session, `SessionRequestMeta` tells whose turn is running.
    // Outside a session, fall back to `ctx.meta()`.
    if let Some(state) = ctx.get_state::<SessionRequestMeta>() {
        return state.is_external_user();
    }
    request_meta_extra_as::<bool>(ctx.meta(), keys::EXTERNAL_USER).unwrap_or(false)
}

/// Single source of truth for whether `name` is visible/callable to the model
/// in `ctx` under the host's client-API hiding, `MemoryPolicy`, and
/// external-user boundaries.
pub(crate) fn is_model_tool_visible(ctx: &BaseCtx, name: &str) -> bool {
    let lowercase = name.to_ascii_lowercase();
    if is_hidden_model_tool(&lowercase) {
        return false;
    }
    if !MemoryPolicy::current(ctx).allows_tool(&lowercase) {
        return false;
    }
    if is_external_user(ctx) && !is_external_user_allowed_tool(&lowercase) {
        return false;
    }
    true
}

/// Base [`RequestCatalog`] installed whenever Code Mode is inactive, so policy
/// and client-API filtering remain active independent of `code_mode`.
#[derive(Clone, Default)]
pub(crate) struct BotToolCatalog;

impl RequestCatalog for BotToolCatalog {
    fn provider(&self, _ctx: &BaseCtx) -> Option<Arc<dyn ToolProvider<BaseCtx>>> {
        None
    }

    fn visible(&self, ctx: &BaseCtx, name: &str) -> bool {
        !shell_session_deferred(ctx, name) && is_model_tool_visible(ctx, name)
    }

    fn executable(&self, ctx: &BaseCtx, name: &str) -> bool {
        is_model_tool_visible(ctx, name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        brain,
        engine::{
            BookmarksTool, ChromeBrowserTool, ConversationsTool, GoalTool, ListMcpEventsTool,
            ManageMcpServerTool, ResourceStore, SkillLibrary, agent::memory_policy::MemoryMode,
        },
    };
    use anda_core::{AgentContext, RequestMeta, Tool};
    use anda_engine::{
        context::RequestToolCatalog,
        extension::{
            fs::{EditFileTool, ReadFileTool, SearchContentTool, WriteFileTool},
            shell::ShellTool,
        },
    };
    use serde_json::json;

    #[test]
    fn hidden_client_apis_are_excluded_from_model_catalog() {
        let ctx = anda_engine::engine::EngineBuilder::new().mock_ctx();
        assert!(!is_model_tool_visible(&ctx.base, AndaBot::NAME));
        assert!(!is_model_tool_visible(&ctx.base, ActionsTool::NAME));
        assert!(!is_model_tool_visible(&ctx.base, AndaBot::TOOL_NAME));
        assert!(!is_model_tool_visible(
            &ctx.base,
            crate::engine::computer::COMPUTER_API_NAME
        ));
        assert!(is_model_tool_visible(&ctx.base, SkillLibrary::NAME));
        assert!(is_model_tool_visible(&ctx.base, brain::Client::NAME));
    }

    #[test]
    fn memory_policy_filters_catalog_even_without_code_mode() {
        let ctx = anda_engine::engine::EngineBuilder::new().mock_ctx();
        ctx.base
            .set_state(RequestToolCatalog(Arc::new(BotToolCatalog)));

        ctx.base.set_state(MemoryPolicy::new(MemoryMode::NoStore));
        assert!(is_model_tool_visible(&ctx.base, brain::Client::NAME));
        assert!(!is_model_tool_visible(&ctx.base, SkillLibrary::NAME));
        assert!(!is_model_tool_visible(&ctx.base, "brain_attention"));
        assert!(!is_model_tool_visible(&ctx.base, "create_cron_job"));
        for name in [
            "create_event_trigger",
            "manage_event_trigger",
            "SA_review",
            "subagents_manager",
            "image_understanding",
        ] {
            assert!(!is_model_tool_visible(&ctx.base, name), "{name}");
        }
        for name in ["list_cron_jobs", "tools_select", "tools_call", "read_file"] {
            assert!(is_model_tool_visible(&ctx.base, name), "{name}");
        }

        ctx.base.set_state(MemoryPolicy::new(MemoryMode::Off));
        assert!(!is_model_tool_visible(&ctx.base, brain::Client::NAME));
    }

    #[tokio::test]
    async fn external_user_hides_owner_only_tools() {
        struct NoopAgent;
        impl anda_core::Agent<anda_engine::context::AgentCtx> for NoopAgent {
            fn name(&self) -> String {
                "noop".into()
            }
            fn description(&self) -> String {
                String::new()
            }
            async fn run(
                &self,
                _ctx: anda_engine::context::AgentCtx,
                _prompt: String,
                _resources: Vec<anda_core::Resource>,
            ) -> Result<anda_core::AgentOutput, anda_core::BoxError> {
                Ok(anda_core::AgentOutput::default())
            }
        }

        let ctx = anda_engine::engine::EngineBuilder::new().mock_ctx();
        let mut meta = RequestMeta::default();
        meta.extra
            .insert(keys::EXTERNAL_USER.to_string(), json!(true));
        ctx.base.set_state(SessionRequestMeta::new(meta.clone()));

        assert!(!is_model_tool_visible(&ctx.base, SkillLibrary::NAME));
        assert!(!is_model_tool_visible(&ctx.base, "brain_attention"));
        assert!(!is_model_tool_visible(&ctx.base, brain::Client::NAME));
        assert!(!is_model_tool_visible(&ctx.base, GoalTool::NAME));
        assert!(!is_model_tool_visible(&ctx.base, ShellTool::NAME));
        assert!(!is_model_tool_visible(&ctx.base, SHELL_SESSION_NAME));
        assert!(!is_model_tool_visible(&ctx.base, ReadFileTool::NAME));
        assert!(!is_model_tool_visible(&ctx.base, WriteFileTool::NAME));
        assert!(!is_model_tool_visible(&ctx.base, EditFileTool::NAME));
        assert!(!is_model_tool_visible(&ctx.base, SearchContentTool::NAME));
        assert!(!is_model_tool_visible(&ctx.base, ConversationsTool::NAME));
        assert!(!is_model_tool_visible(&ctx.base, BookmarksTool::NAME));
        assert!(!is_model_tool_visible(&ctx.base, ResourceStore::NAME));
        assert!(!is_model_tool_visible(
            &ctx.base,
            channel::ListImChannelsTool::NAME
        ));
        assert!(!is_model_tool_visible(
            &ctx.base,
            ChromeBrowserTool::TABS_NAME
        ));
        assert!(!is_model_tool_visible(&ctx.base, ListMcpEventsTool::NAME));
        assert!(!is_model_tool_visible(&ctx.base, ManageMcpServerTool::NAME));
        for name in [
            "create_cron_job",
            "update_cron_job",
            "manage_cron_job",
            "list_cron_jobs",
            "list_cron_runs",
            "code_exec",
            "subagents_manager",
        ] {
            assert!(!is_model_tool_visible(&ctx.base, name), "{name}");
        }
        for allowed in [
            TOOLS_SEARCH_NAME,
            TOOLS_SELECT_NAME,
            TOOLS_CALL_NAME,
            channel::SendImMessageTool::NAME,
            multimodal::IMAGE_UNDERSTANDING_AGENT_NAME,
            McpResourcesTool::NAME,
            "mcp_docs_search",
        ] {
            assert!(is_model_tool_visible(&ctx.base, allowed), "{allowed}");
        }

        // In a mixed group session, a pure owner turn clears EXTERNAL_USER in
        // `SessionRequestMeta` and restores owner tools, while standalone
        // contexts without `SessionRequestMeta` honor `ctx.meta()`.
        let owner = anda_core::Principal::anonymous();
        let engine = anda_engine::engine::EngineBuilder::new()
            .with_management(Arc::new(anda_engine::management::BaseManagement {
                controller: owner,
                managers: std::collections::BTreeSet::new(),
                visibility: anda_engine::management::Visibility::Public,
            }))
            .register_agent(Arc::new(NoopAgent), None)
            .unwrap()
            .build("noop".to_string())
            .await
            .unwrap();
        let standalone_ext = engine
            .ctx_with(owner, "noop", "noop", meta.clone())
            .unwrap()
            .base;
        assert!(!is_model_tool_visible(&standalone_ext, SkillLibrary::NAME));
        assert!(!is_model_tool_visible(&standalone_ext, GoalTool::NAME));

        let mixed_session_ctx = engine.ctx_with(owner, "noop", "noop", meta).unwrap().base;
        let live_meta = SessionRequestMeta::new(RequestMeta::default());
        mixed_session_ctx.set_state(live_meta);
        assert!(is_model_tool_visible(
            &mixed_session_ctx,
            SkillLibrary::NAME
        ));
        assert!(is_model_tool_visible(
            &mixed_session_ctx,
            brain::Client::NAME
        ));

        // `recall_memory` answers that owner turn, though an external user's
        // request opened the session. A standalone external request is refused
        // with and without the host's gate.
        let url = crate::test_support::spawn_http_mock(axum::Router::new().route(
            "/recall",
            axum::routing::post(|| async {
                axum::Json(serde_json::json!({
                    "result": anda_core::AgentOutput {
                        content: "memory found".into(),
                        ..Default::default()
                    }
                }))
            }),
        ))
        .await;
        let ungated = brain::Client::new(url.clone(), None);
        let recall = brain::Client::new(url, None).with_recall_gate(brain::bot_recall_gate);
        let input = || brain::RecallInput {
            query: "release date".into(),
            context: None,
            budget: None,
        };
        let answer = recall
            .call(mixed_session_ctx, input(), Vec::new())
            .await
            .unwrap();
        assert_eq!(answer.output, "memory found");
        for client in [&recall, &ungated] {
            let error = client
                .call(standalone_ext.clone(), input(), Vec::new())
                .await
                .unwrap_err();
            assert!(error.to_string().contains("external IM users"), "{error}");
        }
    }

    #[tokio::test]
    async fn bot_tool_catalog_filters_agent_ctx_definitions() {
        let ctx = anda_engine::engine::EngineBuilder::new()
            .register_tool(Arc::new(brain::Client::new(
                "http://127.0.0.1:0".into(),
                None,
            )))
            .unwrap()
            .mock_ctx();
        ctx.base
            .set_state(RequestToolCatalog(Arc::new(BotToolCatalog)));
        ctx.base.set_state(MemoryPolicy::new(MemoryMode::Off));

        let defs = ctx
            .definitions(Some(&[brain::Client::NAME.to_string()]))
            .await;
        assert!(
            defs.is_empty(),
            "recall_memory schema must be hidden when MemoryMode::Off even without Code Mode"
        );
    }
}
