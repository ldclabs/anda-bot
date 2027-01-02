use anda_core::{AgentOutput, BoxError, Principal};
use anda_db::database::AndaDB;
use anda_engine::{
    context::{AgentCtx, TOOLS_CALL_NAME, TOOLS_GROUPS_NAME, TOOLS_SEARCH_NAME, TOOLS_SELECT_NAME},
    engine::{Engine, EngineRef},
    extension::{fs, mcp::McpToolProvider, output::ReadOutputTool, shell, skill},
    management::{BaseManagement, Visibility},
    model::{Models, reqwest},
    store::Store,
    unix_ms,
};
use anda_engine_server::handler::{AppState, anda_engine};
use async_trait::async_trait;
use axum::{
    Json as AxumJson, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

mod action;
mod agent;
mod app_protocol;
mod bookmark;
mod browser;
mod browser_ws;
pub mod computer;
pub(crate) mod control_rpc;
mod conversation;
mod conversation_index;
mod goal;
mod idle;
pub(crate) mod mcp;
mod memory_api;
mod memory_mcp;
mod speech;
pub(crate) use memory_mcp::MEMORY_MCP_PATH;
#[cfg(feature = "code-mode")]
pub(crate) mod code_mode;
mod multimodal;
mod plan;
mod project_fs;
mod prompt;
mod resources;
mod shell_runtime;
pub(crate) use action::approve_im_send;
pub(crate) use agent::is_external_user;
pub(crate) use shell_runtime::CliWorkspaceGrants;
mod side;
mod skill_library;
mod system;
mod workspace_picker;

use crate::{
    auto_update::AutoUpdater,
    brain, channel, config, cron,
    identity::{Ed25519Key, Ed25519PubKey, iana},
    transcription::TranscriptionManager,
    tts::TtsManager,
    util::http_client::NO_PROXY,
};
use browser_ws::{BrowserVoiceCapabilities, BrowserWebSocketState, browser_websocket};
pub(crate) use resources::SessionArtifacts;
use resources::record_artifacts;

#[cfg(test)]
pub(crate) use action::action_id_from_message;
pub(crate) use action::{
    ActionApiOutput, ActionDetail, ActionEvent, ActionResponseArgs, ActionRuntime, ActionSession,
    ActionStatus, ActionsTool, ActionsToolArgs, ApprovalMode, AskUserChoiceTool, McpApprovalCard,
    McpApprovalKind, McpInputAnswer, McpInputCard, UserChoiceInput, UserChoiceOption,
    action_id_from_message_value, apply_action_resolution_to_message, approval_detail,
    approval_scope, is_action_message_value, payload_action_id, payload_is_pending,
    payload_responded_at, request_mcp_resource_approval, request_mcp_tool_approval,
    require_mcp_approval, update_action_payload_resolution,
};
pub(crate) use agent::memory_policy::{MemoryMode, MemoryPolicy};
pub use agent::{
    AndaBot, AndaBotStatus, AndaBotToolArgs, SessionRequestMeta, SessionState, SessionSummary,
};
pub use bookmark::{BookmarkStore, BookmarksTool};
pub use browser::*;
pub use conversation::*;
pub use goal::GoalTool;
pub use idle::{BrainSleepIdleHook, IdleHook};
pub(crate) use mcp::{
    CreateEventTriggerTool, ListMcpEventsTool, ManageEventTriggerTool, ManageMcpServerTool,
    McpConnectTool, McpResourcesTool, McpServerTool,
};
pub use multimodal::MediaUnderstandingAgent;
pub(crate) use prompt::{PromptCommand, PromptTokenKind, scan_prompt_tokens};
pub use resources::ResourceStore;
pub use skill_library::{PromptSkill, SkillLibrary};
pub(crate) use system::{
    external_user_prompt_with_space, system_runtime_prompt, system_runtime_prompt_from,
};

// Empty model labels resolve through Models::get_model(), which tracks the active model.
const ACTIVE_MODEL_LABEL: &str = "";

pub struct Engines {
    state: AppState,
    brain_admission_auth: AppState,
    mcp: mcp::McpManager,
    mcp_events: mcp::McpEventRuntime,
    bot: Arc<AndaBot>,
    brain: brain::Client,
    pub(crate) memory: brain::MemoryService,
    browser_bridge: Arc<BrowserBridge>,
    computer_bridge: Arc<computer::ComputerBridge>,
    voice_capabilities: BrowserVoiceCapabilities,
    auto_updater: Arc<AutoUpdater>,
    runtime_models: RuntimeModels,
    config_write_lock: Arc<Mutex<()>>,
    cli_workspaces: shell_runtime::CliWorkspaceGrants,
    home_dir: PathBuf,
    chatgpt: Option<Arc<crate::chatgpt::ChatGptService>>,
}

#[async_trait]
pub trait CompletionHook: Send + Sync {
    async fn on_completion(&self, _ctx: &AgentCtx, _output: &AgentOutput) {}
}

pub struct EngineConfig {
    pub id_key: Ed25519Key,
    pub managers: Vec<Ed25519PubKey>,
    pub owner: Principal,
    pub models: Arc<Models>,
    pub brain_models: Arc<Models>,
    pub brain_base_url: String,
    #[cfg(feature = "code-mode")]
    pub code_mode_enabled: Option<bool>,
    pub home_dir: PathBuf,
    pub skills_dir: PathBuf,
    pub workspaces: Vec<PathBuf>,
    pub tts: config::TtsConfig,
    pub transcription: config::TranscriptionConfig,
    pub computer_use: config::ComputerUseConfig,
    pub local_computer_models: Arc<Models>,
    pub https_proxy: Option<String>,
    /// The daemon's outbound client (model providers, TTS, transcription, `https_call`).
    pub http_client: reqwest::Client,
    pub auto_updater: Arc<AutoUpdater>,
    /// Listener address; OAuth loopback redirects use the same IP family and port.
    pub gateway_addr: std::net::SocketAddr,
    pub chatgpt: Option<Arc<crate::chatgpt::ChatGptService>>,
}

#[derive(Clone)]
pub(crate) struct PlanAccess {
    auth: AppState,
    owner: Principal,
    models: Arc<Models>,
}
pub(crate) async fn plan_access(
    State(state): State<PlanAccess>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if request.uri().path() == "/health" {
        return next.run(request).await;
    }
    if uses_chatgpt_plan(&state.models) {
        let caller = verify_trusted_user(&state.auth, request.headers(), unix_ms());
        if !matches!(caller, Ok(caller) if caller == state.owner || caller == state.auth.default_engine)
        {
            return (
                StatusCode::FORBIDDEN,
                "ChatGPT plan providers are owner-only; use API-key providers for shared users",
            )
                .into_response();
        }
    }
    next.run(request).await
}

#[derive(Clone)]
struct AutoUpdateRouteState {
    app: AppState,
    auto_updater: Arc<AutoUpdater>,
}

#[derive(Clone)]
pub(crate) struct RuntimeModels {
    local_computer_models: Arc<Models>,
    models: Arc<Models>,
    brain_models: Arc<Models>,
    /// Context window of the Brain model at startup. The loaded Brain keeps
    /// compacting by it when a reload changes the model.
    brain_window: usize,
    config_path: PathBuf,
    http_client: reqwest::Client,
    reload_lock: Arc<Mutex<()>>,
    chatgpt: Option<Arc<crate::chatgpt::ChatGptService>>,
    bot: Option<Arc<AndaBot>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DaemonModelsResponse {
    active_model: Option<String>,
    model_names: Vec<String>,
}

#[derive(Clone)]
struct DaemonControlRouteState {
    app: AppState,
    bot: Arc<AndaBot>,
    cancel_token: CancellationToken,
    runtime_models: RuntimeModels,
    // Serializes config updates so concurrent PUTs cannot interleave
    // the backup check, backup copy, and file write.
    config_write_lock: Arc<Mutex<()>>,
    cli_workspaces: shell_runtime::CliWorkspaceGrants,
}

#[derive(Deserialize)]
struct RegisterCliWorkspaceRequest {
    workspace: PathBuf,
}

#[derive(Serialize)]
struct DaemonConfigResponse {
    path: String,
    content: String,
    revision: String,
    config: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    models: Option<DaemonModelsResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    models_error: Option<String>,
}

#[derive(Deserialize)]
struct DaemonConfigUpdateRequest {
    content: String,
    #[serde(default)]
    expected_revision: Option<String>,
}

impl RuntimeModels {
    pub(crate) fn new(
        models: Arc<Models>,
        brain_models: Arc<Models>,
        config_path: PathBuf,
        http_client: reqwest::Client,
    ) -> Self {
        Self {
            models,
            local_computer_models: Arc::default(),
            brain_window: brain_models
                .get_model()
                .map_or(0, |model| model.context_window),
            brain_models,
            config_path,
            http_client,
            reload_lock: Arc::new(Mutex::new(())),
            chatgpt: None,
            bot: None,
        }
    }

    pub(crate) fn check_plan_switch(&self, next_chatgpt: bool) -> Result<(), BoxError> {
        if (self.uses_chatgpt() || next_chatgpt)
            && self.bot.as_ref().is_some_and(|bot| bot.has_busy_sessions())
        {
            return Err("Wait for running tasks and subagents to finish before changing ChatGPT plan models".into());
        }
        Ok(())
    }

    pub(crate) fn uses_chatgpt(&self) -> bool {
        uses_chatgpt_plan(&self.models)
    }

    /// Read from the live registry, so it reports what the engine resolves.
    pub(crate) fn current(&self) -> DaemonModelsResponse {
        daemon_models_response(&self.models)
    }

    pub(crate) async fn reload_from_config(&self) -> Result<DaemonModelsResponse, BoxError> {
        let _reload_guard = self.reload_lock.lock().await;
        let config = config::Config::from_file(&self.config_path).await?;
        let model_issues = model_setup_issues(&config);
        if !model_issues.is_empty() {
            return Err(format!(
                "model configuration is incomplete: {}",
                model_issues.join(", ")
            )
            .into());
        }

        self.check_plan_switch(
            config
                .model
                .providers
                .iter()
                .any(|p| !p.disabled && matches!(p.auth, config::ModelAuth::Chatgpt { .. })),
        )?;
        let next_models = config
            .models_with_chatgpt(self.http_client.clone(), self.chatgpt.clone())
            .await;
        let next_brain_models =
            brain_models_from(&next_models).ok_or("No model found in config.yaml")?;

        let primary = |models: &Models| models.get_model().map(|model| model.model_name());
        let (brain_was, brain_is) = (primary(&self.brain_models), primary(&next_brain_models));
        self.local_computer_models
            .replace(&computer::local_models(&config)?);
        self.models.replace(&next_models);
        self.brain_models.replace(&next_brain_models);
        if brain_was != brain_is {
            log::info!("Brain model reloaded from {brain_was:?} to {brain_is:?}");
        }
        if let Some(model) = self.brain_models.get_model()
            && (1..self.brain_window).contains(&model.context_window)
        {
            log::warn!(
                "Brain model {} has a smaller context window than the one anda started with; restart anda so that Brain compacts in time",
                model.model_name()
            );
        }
        Ok(self.current())
    }
}

/// The skill registry: the [`skill::SkillManager`] that loads skill packages
/// from disk, and the [`SkillLibrary`] that decides which of them are enabled.
///
/// Returned as a pair because the two are wired to each other:
/// `SkillLibrary::reload` installs the disabled set on the manager, so callers
/// must reload the library before registering the manager as the engine's
/// subagent set.
///
/// `known_skill_tools` is the set of tool names a skill package may reference
/// without being reported as depending on a missing tool. It has to list every
/// tool `Engines::new` registers below plus the ones `anda_engine` provides
/// itself, so a tool added there needs a name added here.
fn build_skill_registry(
    home_dir: &Path,
    skills_dir: &Path,
    conversations_tool: Arc<ConversationsTool>,
) -> (Arc<skill::SkillManager>, Arc<SkillLibrary>) {
    // The user's OS home, not the `home_dir` parameter above (`~/.anda`):
    // shared skills are installed outside the bot's own state directory.
    let shared_skills_dirs = std::env::home_dir()
        .map(|user_home| vec![user_home.join(".agents").join("skills")])
        .unwrap_or_default();
    let bundled_skills_dir = home_dir.join("bundled-skills");
    let mut additional_skills_dirs = vec![bundled_skills_dir.clone()];
    additional_skills_dirs.extend(shared_skills_dirs.clone());
    let mut default_skill_tools = vec!["shell".to_string(), agent::SHELL_SESSION_NAME.to_string()];
    default_skill_tools.extend(project_fs::READ_ONLY_TOOLS.map(String::from));
    default_skill_tools.extend([
        TOOLS_GROUPS_NAME.to_string(),
        TOOLS_SEARCH_NAME.to_string(),
        TOOLS_SELECT_NAME.to_string(),
        TOOLS_CALL_NAME.to_string(),
        skill::SkillsReadTool::NAME.to_string(),
        ReadOutputTool::NAME.to_string(),
        AskUserChoiceTool::NAME.to_string(),
    ]);
    let skills_tool = Arc::new(
        skill::SkillManager::new_with_dirs(skills_dir.to_path_buf(), additional_skills_dirs)
            .with_default_skill_tools(default_skill_tools.clone())
            .with_limits(skill::SkillLimits {
                // Keep the inline catalog compact so large skill libraries do
                // not bloat every session's initial tool definitions; overflow
                // remains discoverable through `skills_list`.
                catalog_bytes: 4_000,
                ..Default::default()
            }),
    );
    let mut known_skill_tools = BTreeSet::from_iter(default_skill_tools.iter().cloned());
    known_skill_tools.extend(agent::base_tool_dependencies());
    known_skill_tools.extend(brain::RuntimeTool::NAMES.map(String::from));
    #[cfg(feature = "code-mode")]
    known_skill_tools
        .extend([code_mode::EXEC, code_mode::REGISTER, code_mode::LIST].map(String::from));
    known_skill_tools.extend(
        [
            SkillLibrary::NAME,
            McpConnectTool::NAME,
            ResourceStore::NAME,
            ConversationsTool::NAME,
            ActionsTool::NAME,
            BookmarksTool::NAME,
            AndaBot::NAME,
            AndaBot::TOOL_NAME,
            TtsManager::NAME,
            TranscriptionManager::NAME,
            channel::SendImMessageTool::NAME,
            channel::ListImChannelsTool::NAME,
        ]
        .into_iter()
        .map(str::to_string),
    );
    let skill_library = Arc::new(
        SkillLibrary::new(
            home_dir.to_path_buf(),
            skills_dir.to_path_buf(),
            bundled_skills_dir,
            shared_skills_dirs,
            skills_tool.clone(),
            known_skill_tools,
        )
        .with_tools_usage_reader(move || conversations_tool.tools_usage()),
    );
    (skills_tool, skill_library)
}

/// The agent's `shell` and `shell_session` tools over one runtime, so a
/// command that outlives the foreground wait stays reachable for polling, and
/// the environment a command inherits.
///
/// Deliberately unsandboxed: commands run with the daemon user's full
/// privileges. The safety gate is the approval flow in `engine/action.rs`
/// (static policy + risk model + human approval outside FullAccess mode),
/// installed per session as the `shell` tool's hook and documented in README.md
/// "Shell Command Execution and Security". Session stdin and PTYs stay disabled,
/// so `shell_session` cannot feed a running process new commands.
///
/// `ANDA_HOME` is always exported; the proxy variables only when the daemon
/// itself was configured with one, so a command inherits the same egress path
/// the daemon uses.
fn build_shell_tools(
    home_dir: &Path,
    https_proxy: Option<&str>,
    default_workspace: &Path,
    cli_workspaces: shell_runtime::CliWorkspaceGrants,
) -> (shell::ShellCommandTool, shell::ShellSessionTool) {
    let runtime: Arc<dyn shell::Executor> = Arc::new(
        shell_runtime::NativeShellRuntime::new(default_workspace.to_path_buf())
            .with_cli_workspaces(cli_workspaces)
            .insecure()
            .session_limits(shell::SessionLimits {
                // Long agent CLIs and builds keep running in the background,
                // as they did before sessions; `/stop_task` still ends them.
                max_runtime: SHELL_MAX_RUNTIME,
                ..Default::default()
            }),
    );
    let mut envs = vec![shell::CustomEnv {
        key: "ANDA_HOME".to_string(),
        value: home_dir.to_string_lossy().to_string(),
        default: true,
        description: "The home directory for AndaBot, used for storing data and configuration."
            .to_string(),
    }];

    if let Some(proxy) = https_proxy {
        envs.push(shell::CustomEnv {
            key: "http_proxy".to_string(),
            value: proxy.to_string(),
            default: true,
            description: "Proxy server for HTTP requests.".to_string(),
        });
        envs.push(shell::CustomEnv {
            key: "https_proxy".to_string(),
            value: proxy.to_string(),
            default: true,
            description: "Proxy server for HTTPS requests.".to_string(),
        });
        envs.push(shell::CustomEnv {
            key: "no_proxy".to_string(),
            value: NO_PROXY.to_string(),
            default: true,
            description: "Comma-separated list of hosts that should bypass the proxy.".to_string(),
        });
    }
    (
        shell::ShellCommandTool::new(runtime.clone(), envs),
        shell::ShellSessionTool::new(runtime),
    )
}

/// The longest a shell command may run, including in the background: the
/// engine's ceiling.
pub(crate) const SHELL_MAX_RUNTIME: std::time::Duration =
    std::time::Duration::from_secs(24 * 60 * 60);

fn model_setup_issues(config: &config::Config) -> Vec<String> {
    config
        .setup_issues()
        .into_iter()
        .filter(|issue| issue.starts_with("model."))
        .collect()
}

/// The Brain's registry: only its model (a `brain` or `memory` label, else the
/// active model), as the primary. `None` only when there is no model at all.
pub(crate) fn brain_models_from(models: &Models) -> Option<Models> {
    let model = models
        .get("brain")
        .or_else(|| models.get("memory"))
        .or_else(|| models.get_model())?;
    let brain_models = Models::default();
    brain_models.set_model(model);
    Some(brain_models)
}

/// ChatGPT plan models are owner-only, so any of them in the registry gates
/// shared and external callers.
pub(crate) fn uses_chatgpt_plan(models: &Models) -> bool {
    models
        .model_names()
        .iter()
        .any(|name| name.starts_with("chatgpt:"))
}

pub(crate) fn daemon_models_response(models: &Models) -> DaemonModelsResponse {
    DaemonModelsResponse {
        active_model: models.get_model().map(|model| model.model_name()),
        model_names: models.model_names().into_iter().collect(),
    }
}

impl Engines {
    pub async fn new(
        cfg: EngineConfig,
        db: Arc<AndaDB>,
        brain_host: brain::Host,
        engine_ref: Arc<EngineRef>,
        cron_runtime: Arc<cron::CronRuntime>,
        completion_hooks: Vec<Arc<dyn CompletionHook>>,
        channel_sender: channel::ChannelSender,
    ) -> Result<Self, BoxError> {
        let cli_workspaces = shell_runtime::CliWorkspaceGrants::new(cfg.owner);
        let active_im_channels = channel_sender.channels();
        let config_path = config::Config::file_path(&cfg.home_dir);
        let config_write_lock = Arc::new(Mutex::new(()));
        let outer_http_client = cfg.http_client.clone();
        let mut runtime_models = RuntimeModels::new(
            cfg.models.clone(),
            cfg.brain_models.clone(),
            config_path.clone(),
            outer_http_client.clone(),
        );

        runtime_models.chatgpt = cfg.chatgpt.clone();
        runtime_models.local_computer_models = cfg.local_computer_models.clone();

        let my_principal = cfg.id_key.id();

        let mut managers = BTreeSet::from([Principal::management_canister()]);
        managers.extend(cfg.managers.iter().map(|k| k.id()));
        let management = Arc::new(BaseManagement {
            controller: my_principal,
            managers,
            visibility: Visibility::Protected,
        });

        let object_store = db.object_store().clone();

        // The brain client keeps this token for the daemon's lifetime and has
        // no refresh path, so use the same ten-year maximum as exported browser
        // credentials while still satisfying the server's bounded-token rule.
        let mut claims =
            crate::identity::expiring_claims(Duration::from_secs(3650 * 24 * 60 * 60))?;
        claims.audience = Some("*".into());
        claims.extra.insert(iana::CWTClaimScope, "*");
        let brain_token = cfg.id_key.sign_cwt(claims)?;
        let brain_journal = brain_host
            .journal()
            .cloned()
            .ok_or("the Brain host has no journal")?;
        let brain_client = brain::Client::new(cfg.brain_base_url, Some(brain_token))
            .with_host(brain_host.clone(), brain_journal.clone())
            .with_recall_gate(brain::bot_recall_gate);

        let default_workspace = cfg
            .workspaces
            .first()
            .cloned()
            .ok_or("At least one workspace must be provided")?;
        let subagent_conversations =
            conversation_index::connect_conversations(db.clone(), "subagent".to_string()).await?;
        let resource_store = Arc::new(
            ResourceStore::connect(db.clone())
                .await?
                .with_download_roots(cfg.workspaces.clone()),
        );
        let conversations_tool = Arc::new(
            ConversationsTool::connect(
                db.clone(),
                "bot".to_string(),
                default_workspace.to_string_lossy().to_string(),
            )
            .await?
            .with_memory_host(brain_host.clone()),
        );
        let bookmarks_tool = Arc::new(BookmarksTool::with_models(
            BookmarkStore::connect(db.clone()).await?,
            cfg.models.clone(),
        ));
        let memory_access = Arc::new(brain::MemoryAccess::new(brain_host.clone()));
        let memory_activity = brain::activity::ActivityStore::connect(
            db.clone(),
            conversations_tool.conversations.clone(),
            brain_journal.clone(),
            brain_client.clone(),
        )
        .await?;
        let agent_grants = brain::agents::AgentGrants::load(brain_journal.clone()).await?;
        let conversation_events = conversations_tool.events.clone();
        let memory = brain::MemoryService::new(brain_client.clone())
            .with_activity(memory_activity.clone())
            .with_mutations(brain::mutation::MutationService::new(
                memory_access.clone(),
                brain_journal.clone(),
                memory_activity,
            ))
            .with_setup(brain::setup::InboxSetup::new(
                cfg.home_dir.clone(),
                brain_journal.clone(),
                config_write_lock.clone(),
            ))
            .with_agents(
                brain::agents::AgentAccess::new(
                    agent_grants,
                    brain_client.clone(),
                    conversations_tool.conversations.clone(),
                    cfg.owner,
                )
                .with_on_conversation_changed(move |owner| conversation_events.changed(owner)),
            );
        let browser_bridge = Arc::new(BrowserBridge::new());
        let [
            browser_tabs_tool,
            browser_page_tool,
            browser_input_tool,
            browser_script_tool,
        ] = [
            ChromeBrowserTool::tabs,
            ChromeBrowserTool::page,
            ChromeBrowserTool::input,
            ChromeBrowserTool::script,
        ]
        .map(|tool| {
            Arc::new(
                tool(browser_bridge.clone()).with_screenshot_workspace(default_workspace.clone()),
            )
        });
        let tts_manager = TtsManager::new(&cfg.tts, outer_http_client.clone())?.map(Arc::new);
        let transcription_manager = TranscriptionManager::new_with_home(
            &cfg.transcription,
            outer_http_client.clone(),
            Some(&cfg.home_dir),
        )?
        .map(|manager| Arc::new(manager.with_resource_store(resource_store.clone())));

        let (shell_tool, shell_session_tool) = build_shell_tools(
            &cfg.home_dir,
            cfg.https_proxy.as_deref(),
            &default_workspace,
            cli_workspaces.clone(),
        );
        let (skills_tool, skill_library) =
            build_skill_registry(&cfg.home_dir, &cfg.skills_dir, conversations_tool.clone());
        // Servers' questions during a call (elicitation) reach the user the
        // call runs for: the gate notes each call, the provider asks here.
        let mcp_elicitations = Arc::new(mcp::McpElicitations::default());
        let mcp_provider = {
            // OAuth refresh tokens persist here, so servers marked `oauth` in
            // mcp.json reconnect across restarts without a new browser flow.
            let credential_store = Arc::new(mcp::FileMcpCredentialStore::new(
                cfg.home_dir.join(mcp::MCP_CREDENTIALS_DIR_NAME),
            ));
            Arc::new(
                McpToolProvider::builder()
                    .credential_store(credential_store)
                    .elicitation_handler(mcp_elicitations.clone())
                    .build()?,
            )
        };
        // Registers the mcp.json servers; the engine connects them while it
        // initializes its providers.
        let mcp_manager = mcp::McpManager::open(mcp::McpManagerConfig {
            provider: mcp_provider,
            home_dir: cfg.home_dir.clone(),
            default_cwd: Some(default_workspace.clone()),
            write_lock: config_write_lock.clone(),
            gateway_addr: cfg.gateway_addr,
            elicitation: Some(mcp_elicitations),
        })
        .await;
        // Put the brain to sleep (full maintenance) once the bot has been
        // fully idle and the last sleep is more than 12 hours old.
        let idle_hooks: Vec<Arc<dyn IdleHook>> =
            vec![Arc::new(BrainSleepIdleHook::new(brain_client.clone()))];
        let bot = AndaBot::new(
            brain_client.clone(),
            cfg.models.clone(),
            cfg.home_dir.clone(),
            conversations_tool.clone(),
            resource_store.clone(),
            completion_hooks,
            idle_hooks,
            skill_library.clone(),
            browser_tabs_tool.clone(),
            tts_manager.clone(),
            transcription_manager.clone(),
            active_im_channels,
        )
        .with_plan_owner(cfg.owner)
        .with_voice_effort(cfg.tts.voice_effort)
        .with_admission(cron_runtime.admission.clone())
        .with_memory_access(memory_access.clone())
        .with_mcp_manager(mcp_manager.clone());
        #[cfg(feature = "code-mode")]
        let code_mode = if cfg.code_mode_enabled == Some(false) {
            None
        } else {
            let root_secret = <sha3::Sha3_384 as sha3::Digest>::digest(cfg.id_key.as_bytes());
            let mode = code_mode::new_code_mode(
                cfg.home_dir.clone(),
                default_workspace.clone(),
                cfg.workspaces.clone(),
                cfg.owner,
                cli_workspaces.clone(),
                root_secret.into(),
            )
            .with_effects(code_mode::engine_effects(engine_ref.clone(), cfg.owner));
            match mode.verify_platform().await {
                Ok(()) => Some(mode),
                Err(err) if cfg.code_mode_enabled == Some(true) => return Err(err),
                Err(err) => {
                    log::warn!("Code Mode unavailable: {err}");
                    None
                }
            }
        };
        #[cfg(feature = "code-mode")]
        let bot = bot.with_code_mode(code_mode.clone());
        let bot = Arc::new(bot);
        runtime_models.bot = Some(bot.clone());
        let media_agents = [
            MediaUnderstandingAgent::image,
            MediaUnderstandingAgent::audio,
            MediaUnderstandingAgent::video,
            MediaUnderstandingAgent::other,
        ]
        .map(|agent| {
            agent(cfg.workspaces.clone())
                .with_cli_workspaces(cli_workspaces.clone())
                .with_resource_store(resource_store.clone())
        });
        let voice_capabilities = BrowserVoiceCapabilities {
            live_asr: transcription_manager.as_ref().and_then(|m| m.live.clone()),
            transcription: transcription_manager
                .as_ref()
                .map(|manager| manager.supported_audio_formats())
                .unwrap_or_default(),
            tts: tts_manager.clone(),
        };
        // MCP event automations run like cron jobs, under the same admission.
        let mcp_events = mcp::McpEventRuntime::new(mcp::McpEventRuntimeConfig {
            store: mcp::TriggerStore::connect(db.clone()).await?,
            manager: mcp_manager.clone(),
            engine: engine_ref.clone(),
            admission: cron_runtime.admission.clone(),
        });
        let add_mcp_server_tool = Arc::new(McpServerTool::new(mcp_manager.clone()));
        let connect_mcp_server_tool = Arc::new(McpConnectTool::new(mcp_manager.clone()));
        let manage_mcp_server_tool = Arc::new(ManageMcpServerTool::new(mcp_manager.clone()));
        let mcp_resources_tool = Arc::new(McpResourcesTool::new(mcp_manager.clone()));
        // Unlike the edit and write tools, these also reach the chat's project.
        let read_file_tool: project_fs::ProjectFsTool<fs::ReadFileTool> =
            project_fs::ProjectFsTool::new(cfg.workspaces.clone(), cli_workspaces.clone());
        let search_file_tool: project_fs::ProjectFsTool<fs::SearchFileTool> =
            project_fs::ProjectFsTool::new(cfg.workspaces.clone(), cli_workspaces.clone());
        let search_content_tool: project_fs::ProjectFsTool<fs::SearchContentTool> =
            project_fs::ProjectFsTool::new(cfg.workspaces.clone(), cli_workspaces.clone());
        use agent::memory_policy::{MemoryPolicyAgent, MemoryPolicyTool};
        let mut hooks = anda_engine::hook::Hooks::new();
        hooks.add(Box::new(agent::memory_policy::MemoryPolicyHook));
        let writable_workspaces: Vec<PathBuf> = cfg
            .workspaces
            .iter()
            .filter(|path| *path != &cfg.skills_dir)
            .cloned()
            .collect();
        let mut engine_builder = Engine::builder()
            .with_hooks(Arc::new(hooks))
            .with_id(my_principal)
            .with_http_client(outer_http_client.clone())
            .with_store(Store::new(object_store))
            .with_management(management)
            .with_models(cfg.models.clone())
            .with_subagent_conversations(subagent_conversations)
            .register_tool(record_artifacts(Arc::new(brain_client.clone())))?
            .register_tool(record_artifacts(Arc::new(shell_tool)))?
            .register_tool(record_artifacts(Arc::new(shell_session_tool)))?
            .register_tool(record_artifacts(Arc::new(ActionsTool::new(
                bot.action_runtime(),
            ))))?
            .register_tool(record_artifacts(Arc::new(AskUserChoiceTool)))?
            .register_tool(record_artifacts(Arc::new(GoalTool::new())))?
            .register_tool(record_artifacts(Arc::new(plan::UpdatePlanTool)))?
            .register_tool(Arc::new(ReadOutputTool::new()))?
            .register_tool(record_artifacts(Arc::new(read_file_tool)))?
            .register_tool(record_artifacts(Arc::new(search_file_tool)))?
            .register_tool(record_artifacts(Arc::new(search_content_tool)))?
            .register_tool(record_artifacts(Arc::new(
                fs::EditFileTool::with_workspaces(writable_workspaces.clone()),
            )))?
            .register_tool(record_artifacts(Arc::new(
                fs::WriteFileTool::with_workspaces(writable_workspaces.clone()),
            )))?
            .register_tool(record_artifacts(Arc::new(
                fs::ApplyPatchTool::with_workspaces(writable_workspaces),
            )))?
            .register_tool(record_artifacts(Arc::new(MemoryPolicyTool::new(Arc::new(
                cron::CreateCronTool::new(cron_runtime.store.clone())
                    .with_workspace_grants(cli_workspaces.clone()),
            )))))?
            .register_tool(record_artifacts(Arc::new(cron::ListCronJobsTool::new(
                cron_runtime.store.clone(),
            ))))?
            .register_tool(record_artifacts(Arc::new(MemoryPolicyTool::new(Arc::new(
                cron::UpdateCronJobTool::new(cron_runtime.store.clone())
                    .with_workspace_grants(cli_workspaces.clone()),
            )))))?
            .register_tool(record_artifacts(Arc::new(MemoryPolicyTool::new(Arc::new(
                cron::ManageCronJobTool::new(cron_runtime.store.clone()),
            )))))?
            .register_tool(record_artifacts(Arc::new(cron::ListCronRunsTool::new(
                cron_runtime.store.clone(),
            ))))?
            .register_tool(record_artifacts(browser_tabs_tool))?
            .register_tool(record_artifacts(browser_page_tool))?
            .register_tool(record_artifacts(browser_input_tool))?
            .register_tool(record_artifacts(browser_script_tool))?
            .register_tool(record_artifacts(Arc::new(skill::SkillsListTool::new(
                skills_tool.clone(),
            ))))?
            .register_tool(record_artifacts(Arc::new(skill::SkillsReadTool::new(
                skills_tool.clone(),
            ))))?
            .register_tool(record_artifacts(Arc::new(MemoryPolicyTool::new(
                skill_library.clone(),
            ))))?
            .register_tool(record_artifacts(add_mcp_server_tool))?
            .register_tool(record_artifacts(connect_mcp_server_tool))?
            .register_tool(record_artifacts(manage_mcp_server_tool))?
            .register_tool(record_artifacts(mcp_resources_tool))?
            .register_tool(record_artifacts(Arc::new(ListMcpEventsTool::new(
                mcp_events.clone(),
            ))))?
            .register_tool(record_artifacts(Arc::new(MemoryPolicyTool::new(Arc::new(
                CreateEventTriggerTool::new(mcp_events.clone()),
            )))))?
            .register_tool(record_artifacts(Arc::new(MemoryPolicyTool::new(Arc::new(
                ManageEventTriggerTool::new(mcp_events.clone()),
            )))))?
            .register_tool(record_artifacts(resource_store.clone()))?
            .register_tool(record_artifacts(conversations_tool.clone()))?
            .register_tool(record_artifacts(Arc::new(MemoryPolicyTool::new(
                bookmarks_tool.clone(),
            ))))?
            .register_tool(record_artifacts(bot.clone()))?;

        for operation in [
            brain::RuntimeOperation::Attention,
            brain::RuntimeOperation::Respond,
            brain::RuntimeOperation::Status,
            brain::RuntimeOperation::Feedback,
        ] {
            engine_builder = engine_builder.register_tool(record_artifacts(Arc::new(
                brain::RuntimeTool::new(brain_host.clone(), operation),
            )))?;
        }

        if let Some(manager) = tts_manager {
            engine_builder = engine_builder.register_tool(record_artifacts(manager))?;
        }
        if let Some(manager) = transcription_manager {
            engine_builder = engine_builder.register_tool(record_artifacts(manager))?;
        }
        if !channel_sender.is_empty() {
            engine_builder = engine_builder
                .register_tool(record_artifacts(Arc::new(channel::SendImMessageTool::new(
                    channel_sender.clone(),
                ))))?
                .register_tool(record_artifacts(Arc::new(
                    channel::ListImChannelsTool::new(channel_sender),
                )))?;
        }
        let computer_runtime = computer::ComputerRuntime::new(
            bot.events().instance.clone(),
            cfg.owner,
            cfg.computer_use.clone(),
            cfg.models.clone(),
            cfg.home_dir.clone(),
            cfg.local_computer_models.clone(),
        );
        let computer_bridge = computer_runtime.bridge.clone();
        engine_builder = engine_builder.register_tool(record_artifacts(Arc::new(
            computer::ComputerApiTool::new(computer_runtime.clone()),
        )))?;
        if computer_runtime.is_enabled() {
            engine_builder = engine_builder
                .register_tool(record_artifacts(Arc::new(
                    computer::ComputerStatusTool::new(computer_runtime.clone()),
                )))?
                .register_tool(record_artifacts(Arc::new(computer::ComputerTaskTool::new(
                    computer_runtime,
                ))))?;
        }
        // Every agent call to an MCP tool passes the gate, which asks first
        // when the server's policy says so.
        #[cfg(feature = "code-mode")]
        if let Some(mode) = code_mode {
            for name in [code_mode::EXEC, code_mode::REGISTER, code_mode::LIST] {
                engine_builder =
                    engine_builder.register_tool(record_artifacts(Arc::new(mode.tool(name))))?;
            }
        }
        engine_builder = engine_builder.register_tool_provider(Arc::new(
            resources::ArtifactProvider(Arc::new(mcp::McpGate::new(mcp_manager.clone()))),
        ))?;
        for agent in media_agents {
            let label = agent.model_label().to_string();
            engine_builder = engine_builder.register_agent(
                Arc::new(MemoryPolicyAgent::new(Arc::new(agent))),
                Some(label),
            )?;
        }

        let engine = engine_builder
            .register_agent(
                Arc::new(MemoryPolicyAgent::new(bot.clone())),
                Some(ACTIVE_MODEL_LABEL.to_string()),
            )?
            .export_tools(vec![
                ConversationsTool::NAME.to_string(),
                ActionsTool::NAME.to_string(),
                ResourceStore::NAME.to_string(),
                BookmarksTool::NAME.to_string(),
                SkillLibrary::NAME.to_string(),
                AndaBot::TOOL_NAME.to_string(),
                computer::COMPUTER_API_NAME.to_string(),
            ]);

        let engine = engine.build(AndaBot::NAME.to_string()).await?;
        let engine = Arc::new(engine);
        engine_ref.bind(Arc::downgrade(&engine));
        // A failure scanning the skills directories (e.g. permissions on the
        // shared ~/.agents/skills) should not prevent the daemon from starting.
        // The reload also installs the library's disabled set on `skills_tool`,
        // so register it as the subagent set only afterwards.
        if let Err(err) = skill_library.reload().await {
            log::error!("failed to load skills, continuing without them: {err}");
        }
        engine.sub_agents_manager().insert(skills_tool);
        mcp_manager.start_supervisor();
        mcp_events.start();

        let default_engine = engine.id();
        let mut engines = BTreeMap::new();
        engines.insert(default_engine, engine);
        let engines = Arc::new(engines);

        let state = AppState {
            engines,
            default_engine,
            start_time_ms: unix_ms(),
            extra_info: Arc::new(BTreeMap::new()),
            ed25519_pubkeys: Arc::new(cfg.managers.into_iter().map(|k| k.into()).collect()),
        };
        let mut brain_admission_auth = state.clone();
        brain_admission_auth.default_engine = cfg.id_key.id();
        brain_admission_auth.ed25519_pubkeys = Arc::new(vec![cfg.id_key.pubkey().into()]);
        Ok(Self {
            state,
            brain_admission_auth,
            mcp: mcp_manager,
            mcp_events,
            chatgpt: cfg.chatgpt,
            bot,
            brain: brain_client,
            memory,
            browser_bridge,
            computer_bridge,
            voice_capabilities,
            auto_updater: cfg.auto_updater,
            runtime_models,
            config_write_lock,
            cli_workspaces,
            home_dir: cfg.home_dir,
        })
    }

    pub(crate) fn brain_admission_state(
        &self,
    ) -> (Arc<crate::runtime_admission::Admission>, AppState) {
        (self.bot.admission(), self.brain_admission_auth.clone())
    }

    pub(crate) fn plan_access_state(&self) -> PlanAccess {
        let mut auth = self.state.clone();
        let mut keys = auth.ed25519_pubkeys.as_ref().clone();
        keys.extend(self.brain_admission_auth.ed25519_pubkeys.iter().cloned());
        auth.ed25519_pubkeys = Arc::new(keys);
        PlanAccess {
            auth,
            owner: self.cli_workspaces.owner(),
            models: self.runtime_models.models.clone(),
        }
    }

    pub fn into_router(self, cancel_token: CancellationToken) -> Router<()> {
        let plan_access_state = self.plan_access_state();
        let memory_mcp_router = memory_mcp::router(
            self.memory.clone(),
            self.bot.admission(),
            cancel_token.clone(),
        );
        let memory_state = memory_api::MemoryApiState {
            app: self.state.clone(),
            owner: self.cli_workspaces.owner(),
            service: self.memory,
            bot: Some(self.bot.clone()),
        };
        let auto_update_route_state = AutoUpdateRouteState {
            app: self.state.clone(),
            auto_updater: self.auto_updater,
        };
        let daemon_control_route_state = DaemonControlRouteState {
            app: self.state.clone(),
            bot: self.bot.clone(),
            cancel_token,
            runtime_models: self.runtime_models.clone(),
            config_write_lock: self.config_write_lock.clone(),
            cli_workspaces: self.cli_workspaces.clone(),
        };
        let mcp_api_state = mcp::McpApiState {
            app: self.state.clone(),
            owner: self.cli_workspaces.owner(),
            admission: self.bot.admission(),
            manager: self.mcp.clone(),
            http: self.runtime_models.http_client.clone(),
            registry_url: mcp::MCP_REGISTRY_URL.to_string(),
            events: self.mcp_events.clone(),
        };
        let browser_ws_state = BrowserWebSocketState {
            bot: Some(self.bot.clone()),
            admission: self.bot.admission(),
            mcp: mcp_api_state.clone(),
            app_protocol: false,
            events: self.bot.events(),
            submissions: app_protocol::Submissions::new(&self.home_dir),
            memory: memory_state.clone(),
            auth_headers: HeaderMap::new(),
            credential_expires_at_ms: 0,
            app: self.state.clone(),
            brain: self.brain,
            bridge: self.browser_bridge,
            computer_bridge: self.computer_bridge,
            voice_capabilities: self.voice_capabilities,
            home_dir: self.home_dir.clone(),
            runtime_models: self.runtime_models.clone(),
            cli_workspaces: self.cli_workspaces.clone(),
        };
        let browser_ws_router = Router::new()
            .route("/ws/app/v1", routing::get(browser_ws::app_websocket))
            .route("/ws/engine/{*id}", routing::get(browser_websocket))
            .with_state(browser_ws_state);
        // The TUI's update notice; Anda Desktop runs `anda update` itself.
        let auto_update_router = Router::new()
            .route("/auto_update/check", routing::post(auto_update_check))
            .with_state(auto_update_route_state);
        let daemon_control_router = Router::new()
            .route("/daemon/status", routing::get(get_status))
            .route("/daemon/maintenance", routing::post(daemon_maintenance))
            .route(
                "/daemon/config",
                routing::get(get_daemon_config).put(update_daemon_config),
            )
            .route("/daemon/models/reload", routing::post(reload_daemon_models))
            .route(
                "/daemon/cli-workspace",
                routing::post(register_cli_workspace),
            )
            .route("/daemon/shutdown", routing::post(daemon_shutdown))
            .with_state(daemon_control_route_state);

        // Unauthenticated by necessity: a browser following the authorization
        // server's redirect carries no daemon credentials. See `mcp::oauth` for
        // what makes that safe.
        let mcp_oauth_router = Router::new()
            .route(mcp::CALLBACK_PATH, routing::get(mcp::mcp_oauth_callback))
            .with_state(self.mcp);
        let mcp_api_router = Router::new()
            .route("/daemon/mcp/v1", routing::post(mcp::mcp_route))
            .layer(axum::extract::DefaultBodyLimit::max(64 * 1024))
            .with_state(mcp_api_state);

        let chatgpt_router = self
            .chatgpt
            .map(|service| {
                crate::chatgpt::api::ChatGptApi {
                    service,
                    home: self.home_dir.clone(),
                    auth: self.state.clone(),
                    owner: self.cli_workspaces.owner(),
                    config_lock: self.config_write_lock.clone(),
                    runtime: Some(self.runtime_models.clone()),
                    setup_complete: CancellationToken::new(),
                }
                .router()
            })
            .unwrap_or_default();

        let app: Router<()> = Router::new()
            .route("/", routing::get(get_version))
            .route(
                "/engine/{*id}",
                routing::post(anda_engine)
                    .layer(axum::middleware::from_fn_with_state(
                        self.bot.admission(),
                        engine_admission,
                    ))
                    .layer(axum::middleware::from_fn_with_state(
                        plan_access_state,
                        plan_access,
                    )),
            )
            .with_state(self.state)
            .merge(browser_ws_router)
            .merge(
                memory_state
                    .into_router()
                    .layer(axum::middleware::from_fn_with_state(
                        self.bot.admission(),
                        admission_gate,
                    )),
            )
            .merge(auto_update_router)
            .merge(daemon_control_router)
            .merge(mcp_oauth_router)
            .merge(mcp_api_router)
            .merge(memory_mcp_router)
            .merge(chatgpt_router);
        app
    }
}

pub(crate) async fn admission_gate(
    State(admission): State<Arc<crate::runtime_admission::Admission>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let _permit = match admission.enter() {
        Ok(permit) => permit,
        Err(error) => return (StatusCode::SERVICE_UNAVAILABLE, error).into_response(),
    };
    next.run(request).await
}

/// Engine RPC follows the WebSocket policy: while maintenance is pending,
/// stop/cancel, approvals and chat reads stay available so admitted work can
/// finish. Only then is the body decoded.
pub(crate) async fn engine_admission(
    State(admission): State<Arc<crate::runtime_admission::Admission>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let (_permit, request) = match admission.enter() {
        Ok(permit) => (permit, request),
        Err(error) => {
            let (parts, body) = request.into_parts();
            // Requests that stay available are small; new work is refused anyway.
            match axum::body::to_bytes(body, 1024 * 1024).await {
                Ok(body) if admitted_while_paused(&parts.headers, &body) => (
                    admission.enter_existing(),
                    axum::extract::Request::from_parts(parts, body.into()),
                ),
                _ => return (StatusCode::SERVICE_UNAVAILABLE, error).into_response(),
            }
        }
    };
    next.run(request).await
}

fn admitted_while_paused(headers: &HeaderMap, body: &[u8]) -> bool {
    fn decode<T: serde::de::DeserializeOwned>(cbor: bool, bytes: &[u8]) -> Option<T> {
        if cbor {
            cbor2::from_slice(bytes).ok()
        } else {
            serde_json::from_slice(bytes).ok()
        }
    }
    let cbor = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("cbor"));
    let Some(request) = decode::<anda_core::http::RPCRequest>(cbor, body) else {
        return false;
    };
    match request.method.as_str() {
        // AndaBot::run itself admits only stop and cancel while paused.
        "agent_run" | "information" => true,
        "tool_call" => {
            decode::<(anda_core::ToolInput<serde_json::Value>,)>(cbor, request.params.as_slice())
                .is_some_and(|(input,)| {
                    crate::runtime_admission::MAINTENANCE_TOOLS.contains(&input.name.as_str())
                })
        }
        _ => false,
    }
}

pub(crate) async fn brain_admission(
    State((admission, service_auth)): State<(Arc<crate::runtime_admission::Admission>, AppState)>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    // Verification does not replace or rewrite the bearer. Brain still sees
    // the original caller; owner/browser requests never become Bot requests.
    let internal = verify_trusted_user(&service_auth, request.headers(), unix_ms())
        == Ok(service_auth.default_engine);
    let _permit = if internal {
        admission.enter_existing()
    } else {
        match admission.enter() {
            Ok(permit) => permit,
            Err(error) => return (StatusCode::SERVICE_UNAVAILABLE, error).into_response(),
        }
    };
    next.run(request).await
}

async fn auto_update_check(
    State(state): State<AutoUpdateRouteState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = verify_trusted_user(&state.app, &headers, unix_ms()) {
        return response.into_response();
    }
    AxumJson(state.auto_updater.check(false).await).into_response()
}

async fn daemon_shutdown(
    State(state): State<DaemonControlRouteState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = verify_owner(
        &state.app,
        &headers,
        state.cli_workspaces.owner(),
        DAEMON_OWNER_ONLY,
    ) {
        return response.into_response();
    }

    state.cancel_token.cancel();
    AxumJson(json!({ "status": "shutting_down" })).into_response()
}

#[derive(Deserialize)]
struct MaintenanceRequest {
    action: String,
    token: Option<String>,
}

async fn daemon_maintenance(
    State(state): State<DaemonControlRouteState>,
    headers: HeaderMap,
    AxumJson(request): AxumJson<MaintenanceRequest>,
) -> axum::response::Response {
    if let Err(response) = verify_owner(
        &state.app,
        &headers,
        state.cli_workspaces.owner(),
        "Only the local owner may coordinate updates",
    ) {
        return response.into_response();
    }
    let gate = state.bot.admission();
    let MaintenanceRequest { action, mut token } = request;
    let result = match action.as_str() {
        "begin" => gate.begin().map(|value| {
            token = Some(value);
        }),
        "renew" | "shutdown" => gate.renew(token.as_deref().unwrap_or_default()),
        "release" => gate.release(token.as_deref().unwrap_or_default()),
        _ => Err("Unknown maintenance operation"),
    };
    if let Err(error) = result {
        return (StatusCode::CONFLICT, error).into_response();
    }
    let ready = state.bot.update_ready().await;
    if action == "shutdown" {
        if !ready {
            return (StatusCode::CONFLICT, "Runtime still has active work").into_response();
        }
        state.cancel_token.cancel();
    }
    AxumJson(json!({ "token":token, "ready":ready, "admission":gate.status() })).into_response()
}

async fn register_cli_workspace(
    State(state): State<DaemonControlRouteState>,
    headers: HeaderMap,
    AxumJson(request): AxumJson<RegisterCliWorkspaceRequest>,
) -> impl IntoResponse {
    if let Err(response) = verify_owner(
        &state.app,
        &headers,
        state.cli_workspaces.owner(),
        "only the local owner can register a CLI workspace",
    ) {
        return response.into_response();
    }
    match state.cli_workspaces.register(&request.workspace).await {
        Ok(workspace) => AxumJson(json!({ "workspace": workspace })).into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn get_status(State(state): State<DaemonControlRouteState>) -> impl IntoResponse {
    match state.bot.status().await {
        Ok(status) => AxumJson(status).into_response(),
        Err(err) => {
            log::warn!("failed to get daemon status: {err}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to get status: {err}"),
            )
                .into_response()
        }
    }
}

async fn get_daemon_config(
    State(state): State<DaemonControlRouteState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = verify_owner(
        &state.app,
        &headers,
        state.cli_workspaces.owner(),
        CONFIG_OWNER_ONLY,
    ) {
        return response.into_response();
    }

    let content = match crate::util::text::read_text_file(&state.runtime_models.config_path).await {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            config::Config::default_template().to_string()
        }
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    };

    match daemon_config_response(&state.runtime_models.config_path, content) {
        Ok(mut response) => {
            response.models = Some(state.runtime_models.current());
            AxumJson(response).into_response()
        }
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn update_daemon_config(
    State(state): State<DaemonControlRouteState>,
    headers: HeaderMap,
    AxumJson(request): AxumJson<DaemonConfigUpdateRequest>,
) -> impl IntoResponse {
    if let Err(response) = verify_owner(
        &state.app,
        &headers,
        state.cli_workspaces.owner(),
        CONFIG_OWNER_ONLY,
    ) {
        return response.into_response();
    }

    let mut response = match daemon_config_response(
        &state.runtime_models.config_path,
        normalize_config_file_content(request.content),
    ) {
        Ok(response) => response,
        Err(err) => return (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    };

    if let Some(parent) = state.runtime_models.config_path.parent()
        && let Err(err) = tokio::fs::create_dir_all(parent).await
    {
        return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response();
    }

    let _write_guard = state.config_write_lock.lock().await;

    // One read serves the revision check and the backup decision.
    let current = match crate::util::text::read_text_file(&state.runtime_models.config_path).await {
        Ok(current) => Some(current),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    };
    if let Some(expected) = &request.expected_revision
        && expected
            != &daemon_config_revision(
                current
                    .as_deref()
                    .unwrap_or(config::Config::default_template()),
            )
    {
        return (
            StatusCode::CONFLICT,
            "Configuration changed since it was loaded. Reload before saving.",
        )
            .into_response();
    }
    if current
        .as_deref()
        .is_some_and(|current| current != response.content)
        && let Err(err) = backup_daemon_config(&state.runtime_models.config_path).await
    {
        return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response();
    }

    if let Err(err) = write_daemon_config_atomically(
        &state.runtime_models.config_path,
        response.content.as_bytes(),
    )
    .await
    {
        return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response();
    }

    match state.runtime_models.reload_from_config().await {
        Ok(models) => response.models = Some(models),
        Err(err) => {
            log::warn!("failed to reload daemon models after config update: {err}");
            response.models = Some(state.runtime_models.current());
            response.models_error = Some(err.to_string());
        }
    }

    AxumJson(response).into_response()
}

async fn reload_daemon_models(
    State(state): State<DaemonControlRouteState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = verify_owner(
        &state.app,
        &headers,
        state.cli_workspaces.owner(),
        CONFIG_OWNER_ONLY,
    ) {
        return response.into_response();
    }

    match state.runtime_models.reload_from_config().await {
        Ok(models) => AxumJson(models).into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

// Write via a temp file in the same directory plus fsync and rename, so a
// crash mid-write cannot leave a truncated config that blocks the next
// daemon start.
pub(crate) async fn write_daemon_config_atomically(
    path: &Path,
    content: &[u8],
) -> Result<(), BoxError> {
    crate::util::fs::write_file_atomically(path, content, true).await
}

fn daemon_config_response(
    path: &std::path::Path,
    content: String,
) -> Result<DaemonConfigResponse, BoxError> {
    let config = config::Config::from_contents(&content)?;
    let config = serde_json::to_value(config)?;
    Ok(DaemonConfigResponse {
        path: path.to_string_lossy().to_string(),
        revision: daemon_config_revision(&content),
        content,
        config,
        models: None,
        models_error: None,
    })
}

pub(crate) fn daemon_config_revision(content: &str) -> String {
    app_protocol::hash(content.as_bytes())
}

pub(crate) fn normalize_config_file_content(mut content: String) -> String {
    content = content.replace("\r\n", "\n").replace('\r', "\n");
    if !content.ends_with('\n') {
        content.push('\n');
    }
    content
}

// Backups beyond this count are pruned oldest-first after each new backup.
const MAX_CONFIG_BACKUPS: usize = 10;

async fn backup_daemon_config(path: &Path) -> Result<PathBuf, BoxError> {
    let backup_path = unique_daemon_config_backup_path(path).await?;
    tokio::fs::copy(path, &backup_path).await?;
    if let Err(err) = crate::util::fs::restrict_secret_file_permissions(&backup_path) {
        log::warn!(
            "failed to restrict permissions of {}: {err}",
            backup_path.display()
        );
    }
    prune_daemon_config_backups(path, MAX_CONFIG_BACKUPS).await;
    Ok(backup_path)
}

// Best effort: backup rotation must never fail a config update.
async fn prune_daemon_config_backups(path: &Path, keep: usize) {
    let Some(parent) = path.parent() else {
        return;
    };
    let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
        return;
    };

    let mut backups: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    let Ok(mut entries) = tokio::fs::read_dir(parent).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !(name.starts_with(&format!("{file_name}.")) && name.ends_with(".bak")) {
            continue;
        }
        let modified = entry
            .metadata()
            .await
            .ok()
            .and_then(|meta| meta.modified().ok())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        backups.push((modified, entry.path()));
    }

    if backups.len() <= keep {
        return;
    }
    // Newest first; everything past `keep` is removed.
    backups.sort_by_key(|backup| std::cmp::Reverse(backup.0));
    for (_, stale) in backups.into_iter().skip(keep) {
        if let Err(err) = tokio::fs::remove_file(&stale).await {
            log::warn!("failed to prune config backup {}: {err}", stale.display());
        }
    }
}

async fn unique_daemon_config_backup_path(path: &Path) -> Result<PathBuf, BoxError> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(config::CONFIG_FILE_NAME);
    let backup_path = path.with_file_name(format!("{file_name}.bak"));
    match tokio::fs::metadata(&backup_path).await {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(backup_path),
        Err(err) => return Err(err.into()),
        Ok(_) => {}
    }

    let stamp = unix_ms();
    for attempt in 1..=1000 {
        let backup_path = path.with_file_name(format!("{file_name}.{stamp}.{attempt}.bak"));
        match tokio::fs::metadata(&backup_path).await {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(backup_path),
            Err(err) => return Err(err.into()),
            Ok(_) => {}
        }
    }

    Err(format!("could not allocate backup path for {}", path.display()).into())
}

const DAEMON_OWNER_ONLY: &str = "Only the local owner may control the daemon";
const CONFIG_OWNER_ONLY: &str = "Only the local owner may manage daemon configuration";

/// Daemon lifecycle and machine-wide settings (configuration, models, updates,
/// shutdown) belong to the local owner, not to every trusted user sharing it.
fn verify_owner(
    app: &AppState,
    headers: &HeaderMap,
    owner: Principal,
    forbidden: &'static str,
) -> Result<(), (StatusCode, &'static str)> {
    if verify_trusted_user(app, headers, unix_ms())? == owner {
        Ok(())
    } else {
        Err((StatusCode::FORBIDDEN, forbidden))
    }
}

/// A trusted key signs the token, but the token's subject names the caller.
/// Daemon controls additionally require that caller to be a configured user.
fn verify_trusted_user(
    app: &AppState,
    headers: &HeaderMap,
    now_ms: u64,
) -> Result<Principal, (StatusCode, &'static str)> {
    let caller = app
        .verify_user(headers, now_ms)
        .ok()
        .filter(|caller| *caller != Principal::anonymous())
        .ok_or((StatusCode::UNAUTHORIZED, "invalid or expired credential"))?;
    if !app
        .ed25519_pubkeys
        .iter()
        .any(|key| crate::identity::pubkey_to_principal(key) == caller)
    {
        return Err((StatusCode::FORBIDDEN, "caller is not a trusted user"));
    }
    Ok(caller)
}

pub async fn get_version() -> impl IntoResponse {
    let info = json!({
        "name": config::APP_NAME,
        "version": config::APP_VERSION,
    });
    axum::Json(info)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anda_engine::model::ModelConfig;

    fn test_model_config(model: &str, labels: &[&str]) -> ModelConfig {
        ModelConfig {
            family: "openai".to_string(),
            model: model.to_string(),
            api_base: "http://127.0.0.1:1/v1".to_string(),
            api_key: "test-key".to_string(),
            labels: labels.iter().map(|label| label.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn normalize_config_file_content_uses_lf_and_final_newline() {
        assert_eq!(
            normalize_config_file_content("addr: 127.0.0.1:8042\r\nlog_level: warn".to_string()),
            "addr: 127.0.0.1:8042\nlog_level: warn\n"
        );
    }

    #[test]
    fn apply_models_update_switches_active_and_registers_new_labels() {
        let http_client = crate::util::http_client::new_reqwest_client();
        let target = Models::from_configs(
            &[test_model_config("old-model", &["old", "memory"])],
            http_client.clone(),
        );
        let next = Models::from_configs(&[test_model_config("new-model", &["fast"])], http_client);
        let active = next.get("new-model").unwrap();
        next.set_model(active);
        target.replace(&next);

        assert_eq!(target.get_model().unwrap().model_name(), "new-model");
        assert_eq!(target.get("fast").unwrap().model_name(), "new-model");
        assert_eq!(
            serde_json::to_value(daemon_models_response(&next)).unwrap(),
            json!({
                "active_model": "new-model",
                "model_names": ["new-model"]
            })
        );
    }

    #[test]
    fn brain_models_from_holds_only_the_brain_or_memory_model() {
        let http_client = crate::util::http_client::new_reqwest_client();
        let models = Models::from_configs(
            &[
                test_model_config("active-model", &[]),
                test_model_config("memory-model", &["memory"]),
            ],
            http_client,
        );
        let active = models.get("active-model").unwrap();
        models.set_model(active);

        let brain_models = brain_models_from(&models).unwrap();
        assert_eq!(
            brain_models.get_model().unwrap().model_name(),
            "memory-model"
        );
        assert!(brain_models.get("active-model").is_none());
        assert!(brain_models_from(&Models::default()).is_none());
    }

    #[tokio::test]
    async fn daemon_config_atomic_write_replaces_content_without_leftover_temp_files() {
        let home = tempfile::tempdir().unwrap();
        let config_path = home.path().join(config::CONFIG_FILE_NAME);

        write_daemon_config_atomically(&config_path, b"addr: 127.0.0.1:8042\n")
            .await
            .unwrap();
        write_daemon_config_atomically(&config_path, b"addr: 127.0.0.1:9000\n")
            .await
            .unwrap();

        assert_eq!(
            tokio::fs::read(&config_path).await.unwrap(),
            b"addr: 127.0.0.1:9000\n"
        );

        let mut entries = tokio::fs::read_dir(home.path()).await.unwrap();
        let mut names = Vec::new();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        assert_eq!(names, vec![config::CONFIG_FILE_NAME.to_string()]);
    }

    #[tokio::test]
    async fn daemon_config_backup_copies_existing_file() {
        let home = tempfile::tempdir().unwrap();
        let config_path = home.path().join(config::CONFIG_FILE_NAME);
        let existing = b"addr: 127.0.0.1:8042\n";
        tokio::fs::write(&config_path, existing).await.unwrap();

        let backup_path = backup_daemon_config(&config_path).await.unwrap();
        assert_eq!(tokio::fs::read(&backup_path).await.unwrap(), existing);

        let second_backup_path = backup_daemon_config(&config_path).await.unwrap();
        assert_ne!(backup_path, second_backup_path);
        assert_eq!(
            tokio::fs::read(&second_backup_path).await.unwrap(),
            existing
        );
    }

    const VALID_CONFIG_YAML: &str = r#"
model:
  active: gpt-test
  providers:
    - family: openai
      model: gpt-test
      api_base: http://127.0.0.1:1/v1
      api_key: test-key
      labels: ["memory"]
"#;

    fn runtime_models_at(config_path: PathBuf) -> RuntimeModels {
        let http_client = crate::util::http_client::new_reqwest_client();
        let models = Arc::new(Models::from_configs(
            &[test_model_config("gpt-test", &["memory"])],
            http_client.clone(),
        ));
        let active = models.get("gpt-test").unwrap();
        models.set_model(active);
        let brain_models = Arc::new(Models::from_configs(
            &[test_model_config("gpt-test", &["memory"])],
            http_client.clone(),
        ));
        RuntimeModels::new(models, brain_models, config_path, http_client)
    }

    #[test]
    fn runtime_models_reports_the_live_registry() {
        let http_client = crate::util::http_client::new_reqwest_client();
        let models = Arc::new(Models::from_configs(
            &[
                test_model_config("gpt-test", &["memory"]),
                test_model_config("gpt-fast", &["fast"]),
            ],
            http_client.clone(),
        ));
        models.set_model(models.get("gpt-test").unwrap());
        let runtime = RuntimeModels::new(
            models.clone(),
            Arc::new(Models::default()),
            PathBuf::from(config::CONFIG_FILE_NAME),
            http_client,
        );
        assert_eq!(runtime.current().active_model.as_deref(), Some("gpt-test"));

        // Selecting by label reports the model it resolved to, not the label.
        models.set_model(models.get("fast").unwrap());
        let current = runtime.current();
        assert_eq!(current.active_model.as_deref(), Some("gpt-fast"));
        assert_eq!(current.model_names, ["gpt-fast", "gpt-test"]);
    }

    #[tokio::test]
    async fn runtime_models_reload_from_config_success_and_failure() {
        let home = tempfile::tempdir().unwrap();
        let config_path = home.path().join(config::CONFIG_FILE_NAME);
        tokio::fs::write(&config_path, VALID_CONFIG_YAML)
            .await
            .unwrap();

        let runtime = runtime_models_at(config_path.clone());
        let reloaded = runtime.reload_from_config().await.unwrap();
        assert_eq!(reloaded.active_model.as_deref(), Some("gpt-test"));

        // The Brain's registry is rebuilt as at startup: only its own model.
        tokio::fs::write(
            &config_path,
            r#"
model:
  active: gpt-chat
  providers:
    - family: openai
      model: gpt-chat
      api_base: http://127.0.0.1:1/v1
      api_key: test-key
    - family: openai
      model: gpt-brain
      api_base: http://127.0.0.1:1/v1
      api_key: test-key
      labels: ["brain"]
"#,
        )
        .await
        .unwrap();
        let reloaded = runtime.reload_from_config().await.unwrap();
        assert_eq!(reloaded.active_model.as_deref(), Some("gpt-chat"));
        assert_eq!(
            runtime.brain_models.get_model().unwrap().model_name(),
            "gpt-brain"
        );
        assert!(runtime.brain_models.get("gpt-chat").is_none());

        // An empty model section yields setup issues, surfacing an error.
        tokio::fs::write(&config_path, "addr: 127.0.0.1:8042\n")
            .await
            .unwrap();
        assert!(runtime.reload_from_config().await.is_err());
    }

    #[test]
    fn model_setup_issues_filters_model_prefixed_issues() {
        let config = config::Config::from_contents("addr: 127.0.0.1:8042\n").unwrap();
        let issues = model_setup_issues(&config);
        assert!(issues.iter().all(|issue| issue.starts_with("model.")));
        assert!(!issues.is_empty());

        let ok = config::Config::from_contents(VALID_CONFIG_YAML).unwrap();
        assert!(model_setup_issues(&ok).is_empty());
    }

    #[test]
    fn daemon_config_response_parses_valid_and_rejects_invalid() {
        let response = daemon_config_response(
            std::path::Path::new("/tmp/config.yaml"),
            VALID_CONFIG_YAML.to_string(),
        )
        .unwrap();
        assert_eq!(response.path, "/tmp/config.yaml");
        assert!(response.config.is_object());

        assert!(
            daemon_config_response(std::path::Path::new("/tmp/x"), "\tnot: [valid".to_string())
                .is_err()
        );
    }

    #[tokio::test]
    async fn get_version_reports_app_metadata() {
        use axum::response::IntoResponse;
        let response = get_version().await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
    }

    use crate::auto_update::AutoUpdater;
    use crate::identity::{Ed25519Key, iana};
    use axum::extract::State;
    use ed25519_dalek::VerifyingKey;

    async fn route_test_db() -> Arc<AndaDB> {
        crate::test_support::memory_db("route").await
    }

    fn minimal_app(pubkeys: Vec<VerifyingKey>) -> AppState {
        AppState {
            engines: Arc::new(BTreeMap::new()),
            default_engine: Principal::management_canister(),
            start_time_ms: 0,
            extra_info: Arc::new(BTreeMap::new()),
            ed25519_pubkeys: Arc::new(pubkeys),
        }
    }

    fn authed_headers(key: &Ed25519Key) -> HeaderMap {
        let mut claims = crate::identity::expiring_claims(Duration::from_secs(60)).unwrap();
        claims.extra.insert(iana::CWTClaimScope, "*");
        let token = key.sign_cwt(claims).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        headers
    }

    #[tokio::test]
    async fn desktop_maintenance_preserves_internal_brain_identity() {
        let service = Ed25519Key::new([81; 32]);
        let owner = Ed25519Key::new([82; 32]);
        let mut auth = minimal_app(vec![service.pubkey().into()]);
        auth.default_engine = service.id();
        let gate = Arc::new(crate::runtime_admission::Admission::default());
        let _lease = gate.begin().unwrap();
        let mut claims =
            crate::identity::expiring_claims(Duration::from_secs(3650 * 24 * 60 * 60)).unwrap();
        claims.audience = Some("*".into());
        claims.extra.insert(iana::CWTClaimScope, "*");
        let token = format!("Bearer {}", service.sign_cwt(claims).unwrap());
        let expected = token.clone();
        let counter = gate.clone();
        let app = Router::new()
            .route(
                "/",
                routing::get(move |headers: HeaderMap| {
                    let expected = expected.clone();
                    let counter = counter.clone();
                    async move {
                        assert_eq!(
                            headers
                                .get(axum::http::header::AUTHORIZATION)
                                .unwrap()
                                .to_str()
                                .unwrap(),
                            expected
                        );
                        assert_eq!(counter.status().active, 1);
                        "original service caller"
                    }
                }),
            )
            .layer(axum::middleware::from_fn_with_state(
                (gate.clone(), auth),
                brain_admission,
            ));
        let url = crate::test_support::spawn_http_mock(app).await;
        let client = reqwest::Client::new();
        let rejected = client
            .get(&url)
            .headers(authed_headers(&owner))
            .send()
            .await
            .unwrap();
        assert_eq!(rejected.status().as_u16(), 503);
        let accepted = client
            .get(&url)
            .header(axum::http::header::AUTHORIZATION, token)
            .send()
            .await
            .unwrap();
        assert_eq!(accepted.status().as_u16(), 200);
        assert_eq!(accepted.text().await.unwrap(), "original service caller");
        assert_eq!(gate.status().active, 0);
    }

    #[tokio::test]
    async fn maintenance_keeps_engine_rpc_cancellation_approvals_and_reads() {
        let gate = Arc::new(crate::runtime_admission::Admission::default());
        let app = Router::new()
            .route("/", routing::post(|| async { "admitted" }))
            .layer(axum::middleware::from_fn_with_state(
                gate.clone(),
                engine_admission,
            ));
        let url = crate::test_support::spawn_http_mock(app).await;
        let rpc = |method: &str, params: Vec<u8>| {
            serde_json::to_vec(&anda_core::http::RPCRequest {
                method: method.to_string(),
                params: params.into(),
            })
            .unwrap()
        };
        let tool = |name: &str| {
            serde_json::to_vec(&(anda_core::ToolInput::new(name.to_string(), json!({})),)).unwrap()
        };
        let client = reqwest::Client::new();
        let post = |body: Vec<u8>| {
            client
                .post(&url)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(body)
                .send()
        };
        assert_eq!(
            post(rpc("tool_call", tool("skills_api")))
                .await
                .unwrap()
                .status()
                .as_u16(),
            200
        );
        let _lease = gate.begin().unwrap();
        for (body, status) in [
            // AndaBot::run decides: stop/cancel continue, new work is refused.
            (rpc("agent_run", b"[]".to_vec()), 200),
            (rpc("tool_call", tool("actions_api")), 200),
            (rpc("tool_call", tool("conversations_api")), 200),
            (rpc("tool_call", tool("skills_api")), 503),
            (b"not an rpc".to_vec(), 503),
        ] {
            assert_eq!(post(body).await.unwrap().status().as_u16(), status);
        }
        assert_eq!(gate.status().active, 0);
    }

    fn dead_proxy_http() -> reqwest::Client {
        reqwest::Client::builder()
            .proxy(reqwest::Proxy::all("http://127.0.0.1:1").unwrap())
            .build()
            .unwrap()
    }

    #[test]
    fn verify_trusted_user_rejects_anonymous() {
        let app = minimal_app(vec![]);
        let err = verify_trusted_user(&app, &HeaderMap::new(), unix_ms());
        assert_eq!(err.unwrap_err().0, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn daemon_auth_requires_a_bearer_naming_a_trusted_user() {
        use ed25519_dalek::Signer;
        let owner = Ed25519Key::new([61; 32]);
        let outsider = Ed25519Key::new([62; 32]);
        let app = minimal_app(vec![owner.pubkey().into()]);
        let status = |headers: &HeaderMap, now| {
            verify_trusted_user(&app, headers, now).map_err(|(status, _)| status)
        };

        let headers = authed_headers(&owner);
        assert_eq!(status(&headers, unix_ms()), Ok(owner.id()));
        assert_eq!(
            status(&headers, unix_ms() + 3_600_000),
            Err(StatusCode::UNAUTHORIZED)
        );
        assert_eq!(
            status(&authed_headers(&outsider), unix_ms()),
            Err(StatusCode::UNAUTHORIZED)
        );

        // Signed envelopes are no longer a credential, not even an ignored one.
        let mut mixed = headers.clone();
        mixed.insert("ic-auth-user", "someone".parse().unwrap());
        assert_eq!(status(&mixed, unix_ms()), Err(StatusCode::UNAUTHORIZED));

        // A trusted key can sign a token for any subject.
        let mut claims = crate::identity::expiring_claims(Duration::from_secs(60)).unwrap();
        claims.subject = Some(outsider.id().to_string());
        let claims = claims.to_vec().unwrap();
        let payload = cose2::tag::skip_tag(cose2::tag::CWT_PREFIX, &claims).to_vec();
        let mut token = cose2::Sign1Message::new(Some(payload));
        let signed = token
            .prepare_signature(Some(iana::AlgorithmEdDSA.into()), None, None)
            .unwrap();
        let key = ed25519_dalek::SigningKey::from_bytes(owner.as_bytes());
        token
            .set_signature(key.sign(&signed).to_bytes().to_vec())
            .unwrap();
        let token = ic_auth_types::ByteBufB64(token.to_vec().unwrap());
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        assert_eq!(app.verify_user(&headers, unix_ms()), Ok(outsider.id()));
        assert_eq!(status(&headers, unix_ms()), Err(StatusCode::FORBIDDEN));
    }

    #[tokio::test]
    async fn auto_update_check_requires_a_trusted_user() {
        let home = tempfile::tempdir().unwrap();
        let key = Ed25519Key::new([5u8; 32]);
        let app = minimal_app(vec![key.pubkey().into()]);
        let state = AutoUpdateRouteState {
            app,
            auto_updater: Arc::new(AutoUpdater::new(
                home.path().to_path_buf(),
                dead_proxy_http(),
            )),
        };

        // Without a token, the check route is unauthorized.
        let resp = auto_update_check(State(state.clone()), HeaderMap::new())
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // The check route runs a (failing, dead-proxy) check and still responds 200.
        let resp = auto_update_check(State(state), authed_headers(&key))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    async fn build_route_bot(db: Arc<AndaDB>, home: PathBuf) -> Arc<AndaBot> {
        let http = dead_proxy_http();
        let brain_client = crate::brain::Client::new(
            "http://127.0.0.1:1/v1/anda_bot".to_string(),
            Some("t".to_string()),
        )
        .with_http_client(http);
        let conversations_tool = Arc::new(
            ConversationsTool::connect(
                db.clone(),
                "bot".to_string(),
                home.to_string_lossy().to_string(),
            )
            .await
            .unwrap(),
        );
        let resource_store = Arc::new(ResourceStore::connect(db.clone()).await.unwrap());
        let skills = SkillLibrary::for_test(home.clone());
        let bridge = Arc::new(BrowserBridge::new());
        Arc::new(AndaBot::new(
            brain_client,
            Arc::new(anda_engine::model::Models::default()),
            home,
            conversations_tool,
            resource_store,
            vec![],
            vec![],
            skills,
            Arc::new(ChromeBrowserTool::tabs(bridge)),
            None,
            None,
            vec![],
        ))
    }

    #[tokio::test]
    async fn daemon_control_routes_serve_config_and_status() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join(config::CONFIG_FILE_NAME);
        tokio::fs::write(&config_path, VALID_CONFIG_YAML)
            .await
            .unwrap();
        let db = route_test_db().await;
        let key = Ed25519Key::new([6u8; 32]);
        let other_key = Ed25519Key::new([7u8; 32]);
        let app = minimal_app(vec![key.pubkey().into(), other_key.pubkey().into()]);
        let bot = build_route_bot(db, dir.path().to_path_buf()).await;
        let runtime_models = runtime_models_at(config_path.clone());
        let state = DaemonControlRouteState {
            app,
            bot,
            cancel_token: CancellationToken::new(),
            runtime_models,
            config_write_lock: Arc::new(Mutex::new(())),
            cli_workspaces: shell_runtime::CliWorkspaceGrants::new(key.id()),
        };

        // The CLI workspace route requires the owner's signed bearer token.
        let workspace = dir.path().join("project");
        tokio::fs::create_dir_all(&workspace).await.unwrap();
        let request = || {
            AxumJson(RegisterCliWorkspaceRequest {
                workspace: workspace.clone(),
            })
        };
        let resp = register_cli_workspace(State(state.clone()), HeaderMap::new(), request())
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let resp =
            register_cli_workspace(State(state.clone()), authed_headers(&other_key), request())
                .await
                .into_response();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let resp = register_cli_workspace(State(state.clone()), authed_headers(&key), request())
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::OK);
        let invalid = register_cli_workspace(
            State(state.clone()),
            authed_headers(&key),
            AxumJson(RegisterCliWorkspaceRequest {
                workspace: dir.path().join("missing"),
            }),
        )
        .await
        .into_response();
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

        // get_status hits the (dead-proxy) brain and surfaces an error.
        let resp = get_status(State(state.clone())).await.into_response();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

        // Reading the config requires auth and returns the parsed config.
        let resp = get_daemon_config(State(state.clone()), HeaderMap::new())
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let resp = get_daemon_config(State(state.clone()), authed_headers(&other_key))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let resp = update_daemon_config(
            State(state.clone()),
            authed_headers(&other_key),
            AxumJson(DaemonConfigUpdateRequest {
                content: VALID_CONFIG_YAML.to_string(),
                expected_revision: None,
            }),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let resp = get_daemon_config(State(state.clone()), authed_headers(&key))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::OK);

        // Updating the config writes it and reloads the models.
        let resp = update_daemon_config(
            State(state.clone()),
            authed_headers(&key),
            AxumJson(DaemonConfigUpdateRequest {
                content: VALID_CONFIG_YAML.to_string(),
                expected_revision: Some(daemon_config_revision(VALID_CONFIG_YAML)),
            }),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::OK);

        // A stale desktop/extension editor must not overwrite another client's edit.
        let original = tokio::fs::read_to_string(&config_path).await.unwrap();
        let resp = update_daemon_config(
            State(state.clone()),
            authed_headers(&key),
            AxumJson(DaemonConfigUpdateRequest {
                content: VALID_CONFIG_YAML.to_string(),
                expected_revision: Some("stale-revision".to_string()),
            }),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert_eq!(
            tokio::fs::read_to_string(&config_path).await.unwrap(),
            original
        );

        // Reloading models from the on-disk config succeeds for the owner only.
        let resp = reload_daemon_models(State(state.clone()), authed_headers(&other_key))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let resp = reload_daemon_models(State(state.clone()), authed_headers(&key))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::OK);

        // Shutdown cancels the token; another trusted user may not stop the daemon.
        let resp = daemon_shutdown(State(state.clone()), authed_headers(&other_key))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(!state.cancel_token.is_cancelled());
        let resp = daemon_shutdown(State(state.clone()), authed_headers(&key))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(state.cancel_token.is_cancelled());
    }
}
