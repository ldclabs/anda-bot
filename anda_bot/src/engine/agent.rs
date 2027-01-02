use crate::util::tool_response::ToolResponse as Response;
use anda_brain::types::{FormationInputRef, InputContext};
use anda_core::{
    Agent, AgentContext, AgentOutput, BoxError, CompletionRequest, ContentPart, Document,
    Documents, FunctionDefinition, Message, Principal, RequestMeta, Resource, StateFeatures, Tool,
    ToolOutput, Usage,
};
use anda_db_utils::UniqueVec;
use anda_engine::{
    ANONYMOUS,
    context::{
        AgentCtx, BaseCtx, TOOLS_CALL_NAME, TOOLS_GROUPS_NAME, TOOLS_SEARCH_NAME, TOOLS_SELECT_NAME,
    },
    extension::{
        fs::{ApplyPatchTool, EditFileTool, WriteFileTool},
        output::ReadOutputTool,
        shell::{ShellCommandToolHook, ShellSessionScope, ShellTool, ShellToolHook},
        skill::{SkillsListTool, SkillsReadHook, SkillsReadTool},
    },
    hook::DynAgentHook,
    memory::{Conversation, ConversationRef, ConversationStatus},
    model::{Model, Models},
    subagent::SubAgentManager,
    unix_ms,
};
use futures::future::join_all;
use ic_auth_types::Xid;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

pub(crate) mod catalog;
mod formation;
mod instructions;
pub(crate) mod memory_policy;
mod meta;
mod project_instructions;
mod runner;
#[cfg(feature = "mib")]
mod runner_managed;
mod session;
mod startup;

pub(crate) use catalog::is_external_user;
pub(crate) use session::{Party, RunScope, scope_party};
pub use session::{SessionRequestMeta, SessionState, SessionSummary};

use instructions::available_tool_names;
use meta::{
    build_conversation_extra, conversation_chat_history, is_terminal_conversation_status,
    request_meta_for_conversation, scoped_external_user_name_from_meta,
    should_continue_conversation,
};
use session::{ConversationInput, Session};

use super::{
    ActionEvent, ActionRuntime, ActionSession, AskUserChoiceTool, CompletionHook,
    CreateEventTriggerTool, ListMcpEventsTool, ManageEventTriggerTool, ManageMcpServerTool,
    McpResourcesTool, McpServerTool,
    browser::ChromeBrowserTool,
    conversation::{AgentCaller, ConversationsTool, RequestState, SourceState},
    goal::{self, GoalTool, GoalToolState},
    idle::{IDLE_CHECK_INTERVAL, IDLE_HOOK_THRESHOLD_MS, IdleHook, IdleTracker},
    multimodal,
    plan::{self, UpdatePlanTool},
    prompt::{PromptCommand, extract_prompt_skills, skill_commands_directives},
    resources::ResourceStore,
    side,
    skill_library::{SkillLibrary, SkillUsageHook},
    system::{SYSTEM_PERSON_NAME, system_extra_user_context, system_runtime_prompt},
};
use crate::{
    brain, channel, cron,
    transcription::TranscriptionManager,
    tts::TtsManager,
    util::request_meta::{keys, request_meta_extra_as},
};

#[derive(Clone)]
pub struct AndaBot {
    inner: Arc<AndaBotInner>,
}

struct AndaBotInner {
    #[cfg(feature = "code-mode")]
    code_mode: Option<super::code_mode::CodeMode>,
    admission: Arc<crate::runtime_admission::Admission>,
    memory_access: Option<Arc<brain::MemoryAccess>>,
    mcp_manager: Option<super::mcp::McpManager>,
    plan_owner: Option<Principal>,
    brain: brain::Client,
    models: Arc<Models>,
    actions: Arc<ActionRuntime>,
    conversations: Arc<ConversationsTool>,
    resource_store: Arc<ResourceStore>,
    tool_dependencies: Vec<String>,
    sessions: ActiveSessions,
    completion_hooks: Arc<Vec<Arc<dyn CompletionHook>>>,
    idle_hooks: Vec<Arc<dyn IdleHook>>,
    home_dir: PathBuf,
    skill_library: Arc<SkillLibrary>,
    browser_manager: Arc<ChromeBrowserTool>,
    transcription_manager: Option<Arc<TranscriptionManager>>,
    voice_effort: Option<anda_engine::model::ModelEffort>,
    active_im_channels: HashSet<String>,
    session_creation_lock: tokio::sync::Mutex<()>,
    backfill_lock: tokio::sync::Mutex<()>,
}

type ActiveSessions = RwLock<HashMap<Xid, Arc<Session>>>;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AndaBotStatus {
    pub conversations: u64,
    pub memory_nodes: u64,
    pub memory_links: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type")]
pub enum AndaBotToolArgs {
    /// List currently active in-memory sessions.
    ListSessions {},
    /// Get one currently active in-memory session by session id.
    GetSession { session_id: String },
    /// List all available skills.
    ListSkills {},
}

fn anda_bot_tool_parameters() -> Value {
    use crate::util::json_schema::{enum_prop, opt_str, strict_object};
    strict_object([
        (
            "type",
            enum_prop(
                &["ListSessions", "GetSession", "ListSkills"],
                "The API operation to perform. Use ListSessions to list active sessions, GetSession to inspect one session, or ListSkills to list available skills.",
            ),
        ),
        (
            "session_id",
            opt_str("The active session id to inspect. Required for GetSession."),
        ),
    ])
}

/// Name of `anda_engine`'s `ShellSessionTool`, which has no `NAME` constant.
pub(crate) const SHELL_SESSION_NAME: &str = "shell_session";

pub(super) fn base_tool_dependencies() -> Vec<String> {
    let mut tools = vec![
        brain::Client::NAME.to_string(),
        GoalTool::NAME.to_string(),
        TOOLS_SEARCH_NAME.to_string(),
        TOOLS_SELECT_NAME.to_string(),
        TOOLS_CALL_NAME.to_string(),
        TOOLS_GROUPS_NAME.to_string(),
        ShellTool::NAME.to_string(),
        SHELL_SESSION_NAME.to_string(),
        AskUserChoiceTool::NAME.to_string(),
        UpdatePlanTool::NAME.to_string(),
        EditFileTool::NAME.to_string(),
        WriteFileTool::NAME.to_string(),
        ApplyPatchTool::NAME.to_string(),
        McpServerTool::NAME.to_string(),
        ManageMcpServerTool::NAME.to_string(),
        McpResourcesTool::NAME.to_string(),
        ListMcpEventsTool::NAME.to_string(),
        CreateEventTriggerTool::NAME.to_string(),
        ManageEventTriggerTool::NAME.to_string(),
        SubAgentManager::NAME.to_string(),
        SkillsListTool::NAME.to_string(),
        SkillsReadTool::NAME.to_string(),
        ReadOutputTool::NAME.to_string(),
        cron::CreateCronTool::NAME.to_string(),
        cron::UpdateCronJobTool::NAME.to_string(),
        cron::ManageCronJobTool::NAME.to_string(),
        cron::ListCronJobsTool::NAME.to_string(),
        cron::ListCronRunsTool::NAME.to_string(),
    ];
    tools.extend(super::project_fs::READ_ONLY_TOOLS.map(String::from));
    tools.extend(ChromeBrowserTool::NAMES.map(String::from));
    tools.extend(multimodal::media_agent_names());
    tools
}

fn base_tools() -> Vec<String> {
    vec![
        TOOLS_CALL_NAME.to_string(),
        TOOLS_SEARCH_NAME.to_string(),
        TOOLS_SELECT_NAME.to_string(),
        TOOLS_GROUPS_NAME.to_string(),
        ShellTool::NAME.to_string(),
        brain::Client::NAME.to_string(),
        AskUserChoiceTool::NAME.to_string(),
        SubAgentManager::NAME.to_string(),
        SkillsReadTool::NAME.to_string(),
        ReadOutputTool::NAME.to_string(),
    ]
}

/// Everything that varies between the entry points that open a live session
/// (a user request in [`AndaBot::run`], startup recovery). The shared wiring
/// — channels, [`ActionSession`], hook installation, registration — lives in
/// [`AndaBot::create_session`].
struct SessionSpec<'a> {
    sess_id: Xid,
    caller: String,
    workspace: String,
    source_key: String,
    conversation_id: u64,
    request_meta: SessionRequestMeta,
    /// Live request metadata; decides whether the formation counterparty is
    /// the caller or a scoped external-user name.
    meta: &'a RequestMeta,
    initial_goal: Option<String>,
    formation_topic: Option<&'static str>,
    active_at_ms: u64,
}

impl AndaBot {
    pub const NAME: &'static str = "anda_bot";
    /// The bot's session API, registered as a tool beside the `NAME` agent.
    pub const TOOL_NAME: &'static str = "anda_bot_api";

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        brain: brain::Client,
        models: Arc<Models>,
        home_dir: PathBuf,
        conversations: Arc<ConversationsTool>,
        resource_store: Arc<ResourceStore>,
        completion_hooks: Vec<Arc<dyn CompletionHook>>,
        idle_hooks: Vec<Arc<dyn IdleHook>>,
        skill_library: Arc<SkillLibrary>,
        browser_manager: Arc<ChromeBrowserTool>,
        tts_manager: Option<Arc<TtsManager>>,
        transcription_manager: Option<Arc<TranscriptionManager>>,
        active_im_channels: Vec<String>,
    ) -> Self {
        let mut tool_dependencies = base_tool_dependencies();
        if tts_manager.is_some() {
            tool_dependencies.push(TtsManager::NAME.to_string());
        }
        if transcription_manager.is_some() {
            tool_dependencies.push(TranscriptionManager::NAME.to_string());
        }
        if !active_im_channels.is_empty() {
            tool_dependencies.push(channel::SendImMessageTool::NAME.to_string());
            tool_dependencies.push(channel::ListImChannelsTool::NAME.to_string());
        }
        let actions = Arc::new(ActionRuntime::new());

        Self {
            inner: Arc::new(AndaBotInner {
                #[cfg(feature = "code-mode")]
                code_mode: None,
                admission: Arc::new(crate::runtime_admission::Admission::default()),
                memory_access: None,
                mcp_manager: None,
                plan_owner: None,
                brain,
                models,
                actions,
                home_dir,
                conversations,
                resource_store,
                tool_dependencies,
                sessions: RwLock::new(HashMap::new()),
                completion_hooks: Arc::new(completion_hooks),
                idle_hooks,
                skill_library,
                browser_manager,
                transcription_manager,
                voice_effort: None,
                active_im_channels: active_im_channels.into_iter().collect(),
                session_creation_lock: tokio::sync::Mutex::new(()),
                backfill_lock: tokio::sync::Mutex::new(()),
            }),
        }
    }

    fn ensure_plan_owner(&self, caller: &Principal, meta: &RequestMeta) -> Result<(), BoxError> {
        if super::uses_chatgpt_plan(&self.inner.models)
            && (request_meta_extra_as::<bool>(meta, keys::EXTERNAL_USER).unwrap_or(false)
                || self.inner.plan_owner.is_some_and(|owner| &owner != caller))
        {
            return Err("ChatGPT plan providers are owner-only. Use API-key providers for external or shared users.".into());
        }
        Ok(())
    }

    pub(crate) fn with_plan_owner(mut self, owner: Principal) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("configure plan owner before sharing")
            .plan_owner = Some(owner);
        self
    }

    pub(crate) fn with_voice_effort(
        mut self,
        effort: Option<anda_engine::model::ModelEffort>,
    ) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("configure voice effort before sharing")
            .voice_effort = effort;
        self
    }

    pub(super) fn voice_effort(&self) -> Option<anda_engine::model::ModelEffort> {
        self.inner.voice_effort
    }

    #[cfg(feature = "code-mode")]
    pub(crate) fn with_code_mode(mut self, mode: Option<super::code_mode::CodeMode>) -> Self {
        let inner = Arc::get_mut(&mut self.inner).expect("bot setup precedes sharing");
        if mode.is_some() {
            inner.tool_dependencies.extend(
                [
                    super::code_mode::EXEC,
                    super::code_mode::REGISTER,
                    super::code_mode::LIST,
                ]
                .map(str::to_owned),
            );
        }
        inner.code_mode = mode;
        self
    }

    pub(crate) fn with_memory_access(mut self, access: Arc<brain::MemoryAccess>) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("configure memory access before sharing the Bot")
            .memory_access = Some(access);
        self
    }

    pub(crate) fn with_mcp_manager(mut self, mcp: super::mcp::McpManager) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("configure MCP manager before sharing the Bot")
            .mcp_manager = Some(mcp);
        self
    }

    pub(crate) fn with_admission(
        mut self,
        admission: Arc<crate::runtime_admission::Admission>,
    ) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("configure admission before sharing")
            .admission = admission;
        self
    }
    pub(crate) fn admission(&self) -> Arc<crate::runtime_admission::Admission> {
        self.inner.admission.clone()
    }
    pub(crate) async fn update_ready(&self) -> bool {
        if self.inner.admission.status().active != 0 || self.has_busy_sessions() {
            return false;
        }
        let Ok(brain) = self.inner.brain.brain_status().await else {
            return false;
        };
        !brain.formation_processing
            && !brain.maintenance_processing
            && self.inner.admission.status().active == 0
            && !self.has_busy_sessions()
    }

    pub async fn status(&self) -> Result<AndaBotStatus, BoxError> {
        let conversations = self.inner.conversations.conversations_len() as u64;
        let bs = self.inner.brain.brain_status().await?;
        Ok(AndaBotStatus {
            conversations,
            memory_nodes: bs.concepts as u64,
            memory_links: bs.propositions as u64,
        })
    }

    pub(crate) fn action_runtime(&self) -> Arc<ActionRuntime> {
        self.inner.actions.clone()
    }

    pub(super) fn events(&self) -> Arc<super::app_protocol::AppEvents> {
        self.inner.conversations.events.clone()
    }

    /// Builds a [`Session`], installs its context hooks (goal state, live
    /// request meta, actions, agent/shell hooks), and registers it. Returns
    /// the receivers the session runner consumes; spawn the runner only after
    /// this call so every hook is in place when the first turn executes.
    fn create_session(
        &self,
        ctx: &AgentCtx,
        spec: SessionSpec<'_>,
    ) -> (
        Arc<Session>,
        tokio::sync::mpsc::Receiver<ConversationInput>,
        tokio::sync::mpsc::Receiver<ActionEvent>,
    ) {
        let (sender, rx) = tokio::sync::mpsc::channel::<ConversationInput>(42);
        let (action_sender, action_rx) = tokio::sync::mpsc::channel::<ActionEvent>(42);
        let external_user =
            request_meta_extra_as::<bool>(spec.meta, keys::EXTERNAL_USER).unwrap_or(false);
        let formation_counterparty = if external_user {
            scoped_external_user_name_from_meta(spec.meta)
        } else {
            spec.caller.clone()
        };

        let conversation_id = Arc::new(AtomicU64::new(spec.conversation_id));
        let session_id = spec.sess_id.to_string();
        install_session_source_identity(&ctx.base, &spec.caller, spec.conversation_id, &session_id);
        spec.request_meta
            .set_cron_workspace(ctx.base.get_state::<cron::CronWorkspaceGrant>());
        let session = Arc::new(Session {
            control: Default::default(),
            background_controls: Default::default(),
            memory_policy: memory_policy::MemoryPolicy::current(&ctx.base),
            id: spec.sess_id,
            caller: spec.caller.clone(),
            workspace: spec.workspace,
            source_key: spec.source_key.clone(),
            conversation_id: conversation_id.clone(),
            sender,
            actions: ActionSession::new(
                self.inner.actions.clone(),
                action_sender,
                spec.caller,
                session_id,
                conversation_id,
                self.inner.models.clone(),
                self.inner.home_dir.clone(),
            ),
            background_tasks: Arc::new(RwLock::new(HashMap::new())),
            background_progress_outputs: Arc::new(RwLock::new(HashMap::new())),
            goal: {
                let mut slot = None;
                if let Some(objective) = spec.initial_goal {
                    goal::set_goal(&mut slot, objective, spec.request_meta.run_scope());
                }
                Arc::new(RwLock::new(slot))
            },
            request_meta: spec.request_meta.clone(),
            completion_hooks: self.inner.completion_hooks.clone(),
            submit_formation_at: AtomicU64::new(0),
            formation_backoff_until: AtomicU64::new(0),
            goal_check_backoff_until: AtomicU64::new(0),
            active_at: Arc::new(AtomicU64::new(spec.active_at_ms)),
            finish_when_idle: AtomicBool::new(
                request_meta_extra_as::<bool>(spec.meta, keys::FINISH_WHEN_IDLE).unwrap_or(false),
            ),
            idle_wake: tokio::sync::Notify::new(),
            runner_idle: AtomicBool::new(false),
            live_activity: Default::default(),
            formation_context: Some(InputContext {
                counterparty: Some(formation_counterparty),
                agent: Some(AndaBot::NAME.to_string()),
                source: Some(spec.source_key),
                topic: spec.formation_topic.map(str::to_string),
            }),
        });

        ctx.base.set_state(brain::RecallTurn::default());
        ctx.base
            .set_state(brain::RecallAccessGate(Arc::new(brain::bot_recall_gate)));
        #[cfg(feature = "code-mode")]
        if self.inner.code_mode.is_some()
            && ctx
                .base
                .get_state::<super::code_mode::FinishedRuns>()
                .is_none()
        {
            ctx.base
                .set_state(super::code_mode::FinishedRuns::new(&ctx.base.agent));
        }
        ctx.base.set_state(super::resources::SessionArtifacts::new(
            self.inner.resource_store.clone(),
        ));
        ctx.base.set_state(GoalToolState::new(
            session.goal.clone(),
            session.active_at.clone(),
        ));
        ctx.base.set_state(spec.request_meta);
        ctx.base.set_state(session.actions.clone());
        ctx.base.set_state(DynAgentHook::new(session.clone()));
        // One process-session capability per conversation; nested agents inherit it.
        ctx.base.set_state(ShellSessionScope::new());
        ctx.base
            .set_state(ShellCommandToolHook::new(session.clone()));
        ctx.base.set_state(ShellToolHook::new(session.clone()));
        // Inline skills are only read, never called; book those reads so the
        // Dashboard can tell a used skill from an unused one.
        ctx.base
            .set_state(SkillsReadHook::new(Arc::new(SkillUsageHook)));
        self.insert_session(session.clone());

        (session, rx, action_rx)
    }

    fn insert_session(&self, task: Arc<Session>) {
        let mut sessions = self.inner.sessions.write();
        sessions.retain(|_, session| !session.sender.is_closed());
        sessions.insert(task.id, task);
    }

    /// Runs `f` over live sessions under a shared read lock. Dead sessions
    /// are pruned on writes (`insert_session`, `detach_session`), keeping
    /// read paths free of write-lock contention.
    fn with_live_sessions<R>(&self, f: impl FnOnce(&HashMap<Xid, Arc<Session>>) -> R) -> R {
        let sessions = self.inner.sessions.read();
        f(&sessions)
    }

    fn get_session(&self, key: &Xid) -> Option<Arc<Session>> {
        self.with_live_sessions(|sessions| {
            sessions
                .get(key)
                .filter(|session| !session.sender.is_closed())
                .cloned()
        })
    }

    /// A client control, never a model tool: update only this caller's live
    /// session, without queueing a prompt or replacing its routing metadata.
    pub(crate) async fn set_approval_mode(
        &self,
        caller: Principal,
        source: &str,
        conversation: u64,
        mode: super::action::ApprovalMode,
    ) -> Result<bool, BoxError> {
        if source.trim().is_empty() || source.contains(":reply_target:") {
            return Err("Approval mode can only be changed for a local chat".into());
        }
        let thread = if conversation > 0 {
            let saved = self
                .latest_conversation_in_chain(conversation, Some(caller))
                .await?
                .ok_or("Conversation does not belong to this caller")?;
            Some(saved.thread.ok_or("Conversation has no session")?)
        } else {
            None
        };
        let caller_id = caller.to_string();
        let session = self.with_live_sessions(|sessions| {
            sessions
                .values()
                .find(|session| {
                    !session.sender.is_closed()
                        && session.caller == caller_id
                        && session.source_key == source
                        && thread.is_none_or(|id| id == session.id)
                })
                .cloned()
        });
        let Some(session) = session else {
            return Ok(false);
        };
        session.request_meta.set_approval_mode(mode);
        session.actions.recheck_approvals(mode).await;
        Ok(true)
    }

    /// The live session `caller` can join: the one with id `key`, otherwise
    /// the caller's session for `source_key`. A session is only joinable by
    /// the caller that owns it: several managers without an explicit
    /// source/workspace share the same fallback source_key, and joining
    /// another caller's session would leak its chat history and reroute its
    /// replies.
    fn find_joinable_session(
        &self,
        key: &Xid,
        source_key: &str,
        caller: &str,
    ) -> Option<Arc<Session>> {
        self.with_live_sessions(|sessions| {
            sessions
                .get(key)
                .filter(|session| !session.sender.is_closed() && session.caller == caller)
                .or_else(|| {
                    sessions.values().find(|session| {
                        !session.sender.is_closed()
                            && session.caller == caller
                            && session.source_key == source_key
                    })
                })
                .cloned()
        })
    }

    fn detach_session(&self, key: &Xid) -> Option<Arc<Session>> {
        self.inner.sessions.write().remove(key)
    }

    // A live session can itself be idle: its completion runner has no
    // pending work and no background tasks are running. The bot is busy only
    // while some session has work in flight.
    pub(crate) fn has_busy_sessions(&self) -> bool {
        self.with_live_sessions(|sessions| {
            sessions
                .values()
                .any(|session| !session.sender.is_closed() && !session.is_idle())
        })
    }

    // Samples the sessions and invokes the idle hooks once the bot has been
    // fully idle for the threshold: every live session is idle, so no
    // foreground turns and no background tasks are running.
    fn spawn_idle_monitor(&self) {
        if self.inner.idle_hooks.is_empty() {
            return;
        }

        let inner = Arc::downgrade(&self.inner);
        tokio::spawn(async move {
            let mut tracker = IdleTracker::new(IDLE_HOOK_THRESHOLD_MS);
            loop {
                tokio::time::sleep(IDLE_CHECK_INTERVAL).await;
                let Some(inner) = inner.upgrade() else {
                    break;
                };
                let this = AndaBot { inner };
                if tracker.observe(this.has_busy_sessions(), unix_ms()) {
                    for hook in this.inner.idle_hooks.iter() {
                        let Ok(_permit) = this.inner.admission.enter() else {
                            break;
                        };
                        hook.on_idle().await;
                    }
                }
            }
        });
    }

    fn active_sessions(&self) -> Vec<Arc<Session>> {
        // Snapshot `active_at` once per session up front. It is a shared atomic that running
        // session tasks update concurrently; reading it inside the comparator would let the
        // observed order change mid-sort, which makes the comparison a non-total order and
        // panics with "comparison function does not correctly implement a total order".
        let mut active = self.with_live_sessions(|sessions| {
            sessions
                .values()
                .filter(|session| !session.sender.is_closed())
                .map(|session| (session.active_at.load(Ordering::SeqCst), session.clone()))
                .collect::<Vec<_>>()
        });

        active.sort_by(|(a_active_at, a), (b_active_at, b)| {
            b_active_at.cmp(a_active_at).then_with(|| a.id.cmp(&b.id))
        });
        active.into_iter().map(|(_, session)| session).collect()
    }

    fn session_summaries(&self, now_ms: u64) -> Vec<SessionSummary> {
        self.active_sessions()
            .into_iter()
            .map(|session| session.summary(now_ms))
            .collect()
    }

    /// The caller's sessions that are running or awaiting approval, oldest first:
    /// the order of last activity would swap two running sessions at every step.
    pub(crate) fn live_sessions_for_caller(
        &self,
        caller: &Principal,
    ) -> Vec<super::app_protocol::LiveSessionSnapshot> {
        let caller_id = caller.to_string();
        let now_ms = unix_ms();
        let mut live: Vec<_> = self
            .active_sessions()
            .into_iter()
            .filter(|session| session.caller == caller_id)
            .filter_map(|session| session.live_snapshot(now_ms))
            .collect();
        live.sort_by(|a, b| {
            (a.started_at_ms, &a.session_id).cmp(&(b.started_at_ms, &b.session_id))
        });
        live
    }

    /// Stops one live session owned by `caller`, mirroring `/stop` without needing
    /// to open its chat tab first.
    pub(crate) async fn stop_live_session(&self, caller: Principal, session_id: &str) -> bool {
        let caller_id = caller.to_string();
        let session = self.with_live_sessions(|sessions| {
            sessions
                .values()
                .find(|session| {
                    !session.sender.is_closed()
                        && session.caller == caller_id
                        && session.id.to_string() == session_id
                })
                .cloned()
        });
        let Some(session) = session else {
            return false;
        };
        let input = ConversationInput {
            command: PromptCommand::Stop {
                reason: "Stopped from Anda Dynamic Island".to_string(),
            },
            ..Default::default()
        };
        if session.sender.send(input).await.is_err() {
            self.detach_session(&session.id);
            return false;
        }
        session.control.request();
        true
    }

    fn session_state_by_id(&self, session_id: &str, now_ms: u64) -> Option<SessionState> {
        let session = self.with_live_sessions(|sessions| {
            sessions
                .values()
                .find(|session| !session.sender.is_closed() && session.id.to_string() == session_id)
                .cloned()
        });
        session.map(|session| session.state(now_ms))
    }

    async fn persist_conversation_state(
        &self,
        conversation: &Conversation,
    ) -> Result<(), BoxError> {
        self.inner
            .conversations
            .conversations
            .update_conversation(conversation._id, conversation.to_changes()?)
            .await?;
        if let Err(err) = self
            .inner
            .conversations
            .sync_source_status(conversation)
            .await
        {
            log::error!(conversation = conversation._id; "Failed to sync source status: {err:?}");
        }
        self.inner
            .conversations
            .events
            .changed(&conversation.user.to_string());
        Ok(())
    }

    async fn persist_resources_for_message(
        &self,
        user: &Principal,
        resources: Vec<Resource>,
    ) -> Result<Vec<Resource>, BoxError> {
        self.inner
            .resource_store
            .persist_resources(user, resources)
            .await
    }

    /// The model a session's next turn runs on, resolved as the completion
    /// runner does: the pinned request model, otherwise the context's label.
    fn next_turn_model(&self, ctx: &AgentCtx, pinned: Option<&str>) -> Option<Model> {
        self.inner.models.resolve(pinned.unwrap_or(&ctx.label))
    }

    async fn complete_conversation_if_unfinished(
        &self,
        conversation: &mut Conversation,
        now_ms: u64,
    ) -> Result<(), BoxError> {
        if is_terminal_conversation_status(&conversation.status) {
            return Ok(());
        }

        conversation.status = ConversationStatus::Completed;
        conversation.updated_at = now_ms;
        self.persist_conversation_state(conversation).await
    }

    async fn submit_formation(
        &self,
        submission: brain::FormationSubmission,
        messages: &[Message],
        context: &Option<InputContext>,
        timestamp: &Option<String>,
    ) -> Result<brain::FormationSubmission, BoxError> {
        self.inner
            .brain
            .submit_formation_window(
                submission,
                FormationInputRef {
                    messages,
                    context,
                    timestamp,
                },
            )
            .await
    }

    async fn run_side_command(
        &self,
        ctx: &AgentCtx,
        instructions: String,
        prompt: String,
        resources: Vec<Resource>,
        conversation: Option<u64>,
    ) -> Result<AgentOutput, BoxError> {
        let subagent = side::side_agent(instructions);
        // A side request is one-shot and never joins the conversation history,
        // so its attachments go to the model as they are.
        let mut output = subagent
            .run(
                ctx.child(&subagent.name, super::ACTIVE_MODEL_LABEL)?,
                prompt,
                resources,
            )
            .await?;

        output.conversation = conversation;
        self.dispatch_direct_output(ctx, &output).await;
        Ok(output)
    }

    async fn dispatch_direct_output(&self, ctx: &AgentCtx, output: &AgentOutput) {
        if output.conversation.is_none() || output.content.is_empty() {
            return;
        }

        join_all(
            self.inner
                .completion_hooks
                .iter()
                .map(|hook| hook.on_completion(ctx, output)),
        )
        .await;
    }

    /// The newest conversation in the child chain that starts at `conv_id`.
    /// With `user`, the chain ends before the first conversation the user
    /// does not own, so `None` means `conv_id` itself is someone else's.
    async fn latest_conversation_in_chain(
        &self,
        conv_id: u64,
        user: Option<Principal>,
    ) -> Result<Option<Conversation>, BoxError> {
        let mut seen = HashSet::new();
        let mut next_id = Some(conv_id);
        let mut latest = None;

        while let Some(id) = next_id {
            if !seen.insert(id) {
                log::warn!(conversation = id; "conversation child chain contains a cycle");
                break;
            }
            if seen.len() > 256 {
                log::warn!(conversation = conv_id; "conversation child chain is too long");
                break;
            }

            let conversation = self
                .inner
                .conversations
                .conversations
                .get_conversation(id)
                .await?;
            if let Some(u) = &user
                && &conversation.user != u
            {
                break;
            }
            next_id = conversation.child;
            latest = Some(conversation);
        }

        Ok(latest)
    }

    /// The admission permit a request holds while it runs. Cron runs and
    /// calls from inside a session were admitted by their caller, and
    /// `/stop` and `/cancel` get through while new work is refused.
    fn admit(
        &self,
        ctx: &AgentCtx,
        command: &PromptCommand,
    ) -> Result<Option<crate::runtime_admission::Permit>, BoxError> {
        if ctx
            .base
            .get_state::<crate::runtime_admission::AdmittedCron>()
            .is_some()
            || ctx.base.get_state::<SessionRequestMeta>().is_some()
        {
            return Ok(None);
        }
        let permit = if matches!(
            command,
            PromptCommand::Stop { .. } | PromptCommand::Cancel { .. }
        ) {
            self.inner.admission.enter_existing()
        } else {
            self.inner.admission.enter()?
        };
        Ok(Some(permit))
    }

    /// Hands `input` to a live session of the caller, or returns it when the
    /// session's runner has already shut down.
    async fn join_session(
        &self,
        ctx: &AgentCtx,
        session: &Session,
        mut input: ConversationInput,
    ) -> Result<AgentOutput, Box<ConversationInput>> {
        if request_meta_extra_as::<bool>(ctx.meta(), keys::FINISH_WHEN_IDLE).unwrap_or(false) {
            // The input below wakes the runner once the request is queued.
            session.finish_when_idle.store(true, Ordering::SeqCst);
        }
        let conversation_id = session.conversation_id.load(Ordering::SeqCst);
        input.scope = Some(RunScope {
            meta: request_meta_for_conversation(ctx.meta(), conversation_id),
            cron_workspace: ctx.base.get_state::<cron::CronWorkspaceGrant>(),
        });
        input.approval_revision = session.request_meta.approval_revision();
        let control = !input.party().is_external()
            && matches!(
                input.command,
                PromptCommand::Stop { .. } | PromptCommand::Cancel { .. }
            );
        // A user writing in chat answers any choice card the agent is
        // waiting on; scheduled, event-triggered, and external-user prompts
        // are not the owner's answer.
        let answers_choices = matches!(
            input.command,
            PromptCommand::Plain { .. } | PromptCommand::Steer { .. }
        ) && input.party() == Party::Owner;
        if let Some(receipt) = &mut input.cron_receipt {
            session.bind_cron_receipt(receipt);
        }
        session.runner_idle.store(false, Ordering::SeqCst);
        if let Err(err) = session.sender.send(input).await {
            log::warn!("Failed to enqueue prompt for processing conversation {conversation_id}");
            self.detach_session(&session.id);
            return Err(Box::new(err.0));
        }
        if control {
            session.control.request();
        }
        if answers_choices {
            session.actions.answer_choices_in_chat().await;
        }
        Ok(AgentOutput {
            conversation: (conversation_id > 0).then_some(conversation_id),
            session: Some(session.id.to_string()),
            ..Default::default()
        })
    }

    /// The caller's latest conversations as context for a conversation that
    /// starts fresh, bounded by both message count and serialized size.
    async fn history_conversations_message(
        &self,
        caller: &Principal,
        current: Option<&Conversation>,
        now_ms: u64,
    ) -> Result<Option<Message>, BoxError> {
        let (mut conversations, _) = self
            .inner
            .conversations
            .conversations
            .list_conversations_by_user(caller, None, Some(2))
            .await?;
        if let Some(conv) = current
            && !conversations.iter().any(|c| c._id == conv._id)
        {
            conversations.push(conv.clone());
        }
        let mut conversations = self
            .inner
            .conversations
            .filter_memory_sources(conversations)
            .await?;
        if conversations.is_empty() {
            return Ok(None);
        }

        // Spend the shared budget on the conversation being continued first,
        // then on the newest other conversations.
        conversations.sort_by_key(|conv| {
            std::cmp::Reverse((
                current.is_some_and(|current| current._id == conv._id),
                conv.updated_at,
                conv._id,
            ))
        });
        let documents = history_documents(conversations);
        if documents.is_empty() {
            return Ok(None);
        }
        Ok(Some(Message {
            role: "user".into(),
            content: vec![documents.to_string().into()],
            name: Some(SYSTEM_PERSON_NAME.into()),
            timestamp: Some(now_ms),
            ..Default::default()
        }))
    }

    /// The tools a session's first request loads, kept in a deterministic
    /// prefix-first order for KV prompt cache stability:
    /// 1. Fixed `base_tools()`,
    /// 2. `code_exec` when Code Mode is active,
    /// 3. Read-only file tools for trusted (non-external) requests,
    /// 4. `update_plan` where a client shows the plan,
    /// 5. browser tools while the caller has a connected browser,
    /// 6. up to three preferred tools, or six eligible tools for MCP events,
    /// 7. request-specific `extra` tools for `/goal`, `/skill`, and attachments.
    fn initial_tools(
        &self,
        ctx: &BaseCtx,
        meta: &RequestMeta,
        available_tools: &[String],
        mut extra: Vec<String>,
        now_ms: u64,
    ) -> UniqueVec<String> {
        let mut tools = UniqueVec::from(base_tools());
        let external_user = catalog::is_external_user(ctx)
            || request_meta_extra_as::<bool>(meta, keys::EXTERNAL_USER).unwrap_or(false);
        #[cfg(feature = "code-mode")]
        if !external_user
            && self.inner.code_mode.is_some()
            && available_tools.iter().any(|s| s == super::code_mode::EXEC)
        {
            tools.push(super::code_mode::EXEC.into());
        }
        if !external_user {
            for name in super::project_fs::READ_ONLY_TOOLS {
                if available_tools.iter().any(|s| s == name) {
                    tools.push(name.to_string());
                }
            }
            if plan::shown_for(meta) {
                tools.push(UpdatePlanTool::NAME.to_string());
            }
            if self.inner.browser_manager.is_available(*ctx.caller(), meta) {
                tools.extend(ChromeBrowserTool::NAMES.map(String::from));
            }
        }
        if request_meta_extra_as::<u64>(meta, keys::MCP_TRIGGER_ID).is_some() {
            // The event's entire automatic selection must pass the same gate.
            // Ordinary Top-3 would add unreviewed or approval-only routes back.
            tools.extend(self.mcp_trigger_tools(ctx, meta, now_ms));
        } else if !external_user && memory_policy::MemoryPolicy::current(ctx).may_write() {
            tools.extend(self.preferred_tools(meta, available_tools, &tools, &extra, now_ms));
        }
        extra.sort();
        tools.extend(extra);
        tools
    }

    fn preferred_tools(
        &self,
        meta: &RequestMeta,
        available_tools: &[String],
        tools: &[String],
        extra: &[String],
        now_ms: u64,
    ) -> Vec<String> {
        // Condition- or event-gated tools are loaded only when their trigger
        // applies (visible plan, connected browser, media attachment,
        // background shell, or trusted caller) and must not sneak back in via
        // Top-3 affinity.
        let mut excluded = tools.to_vec();
        excluded.extend(extra.iter().cloned());
        excluded.push(UpdatePlanTool::NAME.to_string());
        excluded.push(SHELL_SESSION_NAME.to_string());
        excluded.extend(super::project_fs::READ_ONLY_TOOLS.map(String::from));
        excluded.extend(ChromeBrowserTool::NAMES.map(String::from));
        excluded.extend(multimodal::media_agent_names());
        #[cfg(feature = "code-mode")]
        excluded.extend(
            available_tools
                .iter()
                .filter(|s| {
                    matches!(
                        s.as_str(),
                        super::code_mode::REGISTER | super::code_mode::LIST
                    ) || s.starts_with("script__")
                })
                .cloned(),
        );
        self.inner
            .conversations
            .select_top_tools(meta, available_tools, &excluded, 3, now_ms)
    }

    fn mcp_trigger_tools(&self, ctx: &BaseCtx, meta: &RequestMeta, now_ms: u64) -> Vec<String> {
        let (Some(mcp), Some(server_id)) = (
            &self.inner.mcp_manager,
            request_meta_extra_as::<String>(meta, keys::MCP_TRIGGER_SERVER_ID),
        ) else {
            return Vec::new();
        };
        let scope = super::approval_scope(ctx);
        let preferred =
            if !scope.external_user && memory_policy::MemoryPolicy::current(ctx).may_write() {
                self.inner.conversations.ranked_tools(meta, now_ms)
            } else {
                Vec::new()
            };
        mcp.unattended_server_tools(&server_id, scope.mode, scope.external_user, &preferred)
    }

    /// Engine resolves static tools, providers and agents in separate batches.
    /// Restore the planned prefix after resolution. Bound automatic MCP schemas
    /// by serialized size as well as count, leaving larger tools discoverable.
    async fn preload_definitions(ctx: &AgentCtx, names: &[String]) -> Vec<FunctionDefinition> {
        let mut defs = ctx.definitions(Some(names)).await;
        defs.sort_by_cached_key(|def| {
            names
                .iter()
                .position(|name| name.eq_ignore_ascii_case(&def.name))
        });
        let mut remaining = super::mcp::PRELOAD_BYTES;
        defs.retain(|def| {
            !def.name.starts_with("mcp_") || super::mcp::fits_preload_budget(&mut remaining, def)
        });
        defs
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn build_initial_completion_request(
        &self,
        ctx: &AgentCtx,
        meta: &RequestMeta,
        instructions: String,
        prompt: String,
        content: Vec<ContentPart>,
        chat_history: Vec<Message>,
        available_tools: &[String],
        extra_tools: Vec<String>,
        now_ms: u64,
    ) -> CompletionRequest {
        let tools = self.initial_tools(&ctx.base, meta, available_tools, extra_tools, now_ms);
        let req = CompletionRequest {
            instructions,
            prompt,
            content,
            chat_history,
            tools: Self::preload_definitions(ctx, &tools).await,
            tool_choice_required: false,
            ..Default::default()
        };
        #[cfg(feature = "code-mode")]
        let req = match &self.inner.code_mode {
            Some(mode) => mode.initial_interfaces(&ctx.base, req),
            None => req,
        };
        req
    }

    /// Installs the request's [`anda_engine::context::RequestToolCatalog`],
    /// delegating to Code Mode when enabled and falling back to
    /// [`catalog::BotToolCatalog`] otherwise so `MemoryPolicy`, client-API
    /// hiding, and external-user filtering always apply.
    pub(super) async fn attach_tool_catalog(&self, ctx: &AgentCtx, _meta: &RequestMeta) {
        #[cfg(feature = "code-mode")]
        if let Some(mode) = &self.inner.code_mode {
            mode.attach(ctx, _meta).await;
            return;
        }
        ctx.base
            .set_state(anda_engine::context::RequestToolCatalog(Arc::new(
                catalog::BotToolCatalog,
            )));
    }

    /// Points `source_key` at a conversation; a failed save is logged and the
    /// request goes on.
    async fn record_source_conversation(&self, source_key: &str, state: SourceState) {
        if let Err(err) = self
            .inner
            .conversations
            .update_source_state(source_key.to_string(), state)
            .await
        {
            log::error!("Failed to update_source_state: {err:?}");
        }
    }
}

impl Tool<BaseCtx> for AndaBot {
    type Args = AndaBotToolArgs;
    type Output = Response;

    fn name(&self) -> String {
        Self::TOOL_NAME.to_string()
    }

    fn description(&self) -> String {
        "Client API for inspecting currently active AndaBot sessions, including goals and background tasks."
            .to_string()
    }

    fn definition(&self) -> FunctionDefinition {
        FunctionDefinition {
            name: Tool::name(self),
            description: Tool::description(self),
            parameters: anda_bot_tool_parameters(),
            strict: Some(true),
        }
    }

    async fn call(
        &self,
        _ctx: BaseCtx,
        args: Self::Args,
        _resources: Vec<Resource>,
    ) -> Result<ToolOutput<Self::Output>, BoxError> {
        let now_ms = unix_ms();
        let result = match args {
            AndaBotToolArgs::ListSessions {} => json!(self.session_summaries(now_ms)),
            AndaBotToolArgs::GetSession { session_id } => {
                let Some(state) = self.session_state_by_id(&session_id, now_ms) else {
                    return Err(format!("session not found: {session_id}").into());
                };
                json!(state)
            }
            AndaBotToolArgs::ListSkills {} => {
                json!(self.inner.skill_library.prompt_skills())
            }
        };

        Ok(ToolOutput::new(Response::Ok {
            result,
            next_cursor: None,
        }))
    }
}

/// Implementation of the [`Agent`] trait for AndaBot.
impl Agent<AgentCtx> for AndaBot {
    /// Returns the agent's name identifier
    fn name(&self) -> String {
        Self::NAME.to_string()
    }

    /// Returns a description of the agent's purpose and capabilities.
    fn description(&self) -> String {
        "anda_bot".to_string()
    }

    /// Returns a list of tool names that this agent depends on
    fn tool_dependencies(&self) -> Vec<String> {
        self.inner.tool_dependencies.clone()
    }

    fn supported_resource_tags(&self) -> Vec<String> {
        let mut tags = vec!["text".to_string(), "md".to_string()];
        tags.extend(multimodal::supported_media_resource_tags());
        if self.inner.transcription_manager.is_some() {
            tags.extend(crate::transcription::supported_audio_resource_tags());
        }
        tags
    }

    async fn init(&self, ctx: AgentCtx) -> Result<(), BoxError> {
        self.spawn_idle_monitor();

        let this = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            this.startup_self_check(ctx).await;
        });
        Ok(())
    }

    async fn run(
        &self,
        ctx: AgentCtx,
        prompt: String,
        resources: Vec<Resource>,
    ) -> Result<AgentOutput, BoxError> {
        let caller = ctx.caller();
        if caller == &ANONYMOUS {
            return Err("anonymous caller not allowed".into());
        }

        self.ensure_plan_owner(caller, ctx.meta())?;

        let has_resources = !resources.is_empty();
        let command = match PromptCommand::from(prompt) {
            PromptCommand::Ping if has_resources => PromptCommand::Plain {
                prompt: String::new(),
            },
            PromptCommand::New { prompt: None } if has_resources => PromptCommand::New {
                prompt: Some(String::new()),
            },
            command => command,
        };
        if let PromptCommand::Invalid { reason } = &command {
            return Err(reason.clone().into());
        }
        if request_meta_extra_as::<bool>(ctx.meta(), keys::EXTERNAL_USER).unwrap_or(false) {
            match &command {
                PromptCommand::Goal { .. } => {
                    return Err("External users cannot activate goal mode".into());
                }
                PromptCommand::Stop { .. }
                | PromptCommand::Cancel { .. }
                | PromptCommand::New { .. }
                | PromptCommand::Steer { .. }
                | PromptCommand::Side { .. } => {
                    return Err("External users cannot control active sessions".into());
                }
                _ => {}
            }
        }
        let _permit = self.admit(&ctx, &command)?;

        let now_ms = unix_ms();
        let requested = requested_memory_mode(&ctx)?;
        let explicit_conversation =
            request_meta_extra_as::<u64>(ctx.meta(), keys::CONVERSATION).unwrap_or(0);
        let RequestState {
            workspace,
            source_key,
            source_state,
            conversation: requested_conversation,
            ..
        } = self.inner.conversations.state_from_meta(ctx.meta());
        let is_new = matches!(command, PromptCommand::New { .. });
        let is_control = matches!(
            command,
            PromptCommand::Stop { .. } | PromptCommand::Cancel { .. } | PromptCommand::Ping
        );
        // After a bare `/new`, the source stays fresh until the next message
        // starts a standalone conversation (unless the caller explicitly
        // targets a conversation ID or sends a session control command).
        let starts_fresh_from_source =
            !is_new && !is_control && source_state.fresh && explicit_conversation == 0;
        let starts_fresh = is_new || starts_fresh_from_source;
        // One chain walk serves the memory policy, a side command and the
        // session lookup. Only `/new` (or a source detached by bare `/new`) may
        // start over when the saved chain cannot be read. A source shared with
        // another caller may point at their conversation, which this caller
        // starts over from.
        let mut current_conversation = if requested_conversation > 0 {
            match self
                .latest_conversation_in_chain(requested_conversation, Some(*caller))
                .await
            {
                Ok(conversation) => conversation,
                Err(err) if !starts_fresh => return Err(err),
                Err(_) => None,
            }
        } else {
            None
        };
        let (policy, inherited_sources) = install_memory_policy(
            &ctx,
            &command,
            requested,
            current_conversation.as_ref().filter(|_| !starts_fresh),
        )?;
        let home_dir = self.inner.home_dir.to_string_lossy().to_string();

        ctx.base.set_state(AgentCaller);

        if let PromptCommand::Side { prompt } = &command {
            // A side request names only its own read-only tools and leaves the
            // memory briefing for the session it does not join, while still
            // enforcing `MemoryPolicy` and external-user catalog visibility.
            ctx.base
                .set_state(anda_engine::context::RequestToolCatalog(Arc::new(
                    catalog::BotToolCatalog,
                )));
            let side_tools: Vec<String> = side::side_tool_names()
                .into_iter()
                .filter(|name| catalog::is_model_tool_visible(&ctx.base, name))
                .collect();
            let instructions = self
                .build_system_instructions(&ctx, &home_dir, &workspace, &side_tools, false, now_ms)
                .await?;
            let side_conversation_id = if starts_fresh {
                None
            } else {
                current_conversation.as_ref().map(|conv| conv._id)
            };
            return crate::util::boxed(self.run_side_command(
                &ctx,
                instructions,
                prompt.clone(),
                resources,
                side_conversation_id,
            ))
            .await;
        }

        let mut ancestors = current_conversation.as_ref().map(recent_ancestors);

        let mut input = ConversationInput {
            cron_receipt: ctx
                .base
                .get_state::<cron::AgentSubmission>()
                .and_then(|submission| submission.take()),
            command,
            resources,
            extra: ctx.meta().extra.clone(),
            usage: Usage::default(),
            new_request: true,
            ..Default::default()
        };
        let current_conversation_id = if starts_fresh_from_source {
            None
        } else {
            current_conversation.as_ref().map(|conv| conv._id)
        };
        if let Some(id) = current_conversation_id {
            input
                .extra
                .insert(keys::CONVERSATION.to_string(), id.into());
        }

        let caller_id = caller.to_string();
        let mut sess_id = if starts_fresh_from_source {
            Xid::new()
        } else {
            current_conversation
                .as_ref()
                .and_then(|conv| conv.thread)
                .unwrap_or_else(Xid::new)
        };
        let mut detached_existing_session = false;
        let mut detached_conversation_id = current_conversation_id.unwrap_or_default();

        // The brain lookups behind build_system_instructions (primer + user
        // profile) are network calls and can be slow, so they must not run
        // while holding the session creation lock: that would block message
        // delivery to every already-running session. Check for a joinable
        // session under the lock, release it to build instructions, then
        // re-check before creating the session so concurrent requests for the
        // same source cannot create duplicate sessions.
        let mut instructions: Option<String> = None;
        let mut available_tools = Vec::new();
        let session_creation_guard = loop {
            let guard = self.inner.session_creation_lock.lock().await;
            if let Some(session) = self.find_joinable_session(&sess_id, &source_key, &caller_id) {
                if !is_new {
                    if requested.is_some_and(|mode| mode != session.memory_policy.mode) {
                        return Err("Change memory mode in a new conversation with /new".into());
                    }
                    // Release the lock first: enqueueing can wait on a full
                    // channel and must not stall unrelated requests.
                    drop(guard);
                    match self.join_session(&ctx, &session, input).await {
                        Ok(output) => return Ok(output),
                        Err(rejected) => input = *rejected,
                    }
                    continue;
                }

                detached_conversation_id = session.conversation_id.load(Ordering::SeqCst);
                if let Some(session) = self.detach_session(&session.id) {
                    session.finish_when_idle.store(true, Ordering::SeqCst);
                    session.idle_wake.notify_one();
                    detached_existing_session = true;
                }
                if Some(detached_conversation_id) != current_conversation_id {
                    // Fetch the latest ancestors in the detached session for
                    // the /new command. The chain walk is a sequence of DB
                    // reads, so release the creation lock first: holding it
                    // here would stall every unrelated session creation.
                    drop(guard);
                    if let Ok(Some(conv)) = self
                        .latest_conversation_in_chain(detached_conversation_id, Some(*caller))
                        .await
                    {
                        ancestors = Some(recent_ancestors(&conv));
                    }
                    continue;
                }
            }

            // A keepalive has no session to keep alive here. Reject it before
            // the Brain lookups behind the system prompt.
            if matches!(input.command, PromptCommand::Ping) {
                return Err("prompt cannot be empty".into());
            }
            if instructions.is_none() {
                drop(guard);
                self.attach_tool_catalog(&ctx, ctx.meta()).await;
                #[cfg(feature = "code-mode")]
                if let Some(mode) = &self.inner.code_mode
                    && !starts_fresh
                    && let Some(conv) = current_conversation.as_ref()
                {
                    mode.prepare_recovery(&ctx.base, ctx.meta(), conv).await;
                }
                available_tools = available_tool_names(&ctx).await;
                instructions = Some(
                    self.build_system_instructions(
                        &ctx,
                        &home_dir,
                        &workspace,
                        &available_tools,
                        true,
                        now_ms,
                    )
                    .await?,
                );
                continue;
            }

            break guard;
        };

        // If the conversation session is not active, start a new session and process the prompt
        let ConversationInput {
            mut cron_receipt,
            command,
            resources,
            mut extra,
            ..
        } = input;
        // Session lifecycle control is not user context for the model.
        extra.remove(keys::FINISH_WHEN_IDLE);
        extra.remove(keys::VOICE_STREAM);
        let instructions =
            instructions.expect("system instructions are built before session creation");

        let mut initial_goal = None;
        let mut session_tools = Vec::new();
        let mut content: Vec<ContentPart> = Vec::new();
        let mut force_standalone_conversation = starts_fresh_from_source;
        if starts_fresh_from_source {
            current_conversation = None;
        }
        let external_user = catalog::is_external_user(&ctx.base);
        let mut primary_skill: Option<String> = None;
        let prompt = match command {
            PromptCommand::Plain { prompt } | PromptCommand::Steer { prompt } => prompt,
            PromptCommand::Goal { prompt } => {
                if external_user {
                    return Err("External users cannot activate goal mode".into());
                }
                initial_goal = Some(prompt.clone());
                session_tools.push(GoalTool::NAME.to_string());
                prompt
            }
            PromptCommand::Ping => return Err("prompt cannot be empty".into()),
            PromptCommand::Stop { .. } => {
                return Err("/stop requires an active conversation".into());
            }
            PromptCommand::Cancel { .. } => {
                return Err("/cancel requires an active conversation".into());
            }
            PromptCommand::Skill { skill, prompt } => {
                primary_skill = Some(skill);
                prompt
            }
            PromptCommand::Invalid { reason } => return Err(reason.into()),
            PromptCommand::Side { .. } => unreachable!(),
            PromptCommand::New { prompt } => {
                if !detached_existing_session
                    && let Some(conversation) = current_conversation.as_mut()
                {
                    self.complete_conversation_if_unfinished(conversation, now_ms)
                        .await?;
                }

                let Some(prompt) = prompt else {
                    if detached_conversation_id > 0 {
                        let status = if detached_existing_session {
                            ConversationStatus::Cancelled
                        } else if let Some(conv) = current_conversation.as_ref()
                            && conv._id == detached_conversation_id
                        {
                            conv.status.clone()
                        } else {
                            source_state.status.clone()
                        };
                        self.record_source_conversation(
                            &source_key,
                            SourceState {
                                conv_id: detached_conversation_id,
                                status,
                                timestamp: now_ms,
                                user: Some(*caller),
                                fresh: true,
                            },
                        )
                        .await;
                    }

                    return Ok(AgentOutput {
                        conversation: (detached_conversation_id > 0)
                            .then_some(detached_conversation_id),
                        ..Default::default()
                    });
                };

                force_standalone_conversation = true;
                current_conversation = None;
                sess_id = Xid::new();
                prompt
            }
        };

        if !external_user {
            let skills =
                extract_prompt_skills(primary_skill.as_deref(), &prompt, &self.inner.skill_library);
            let (callables, directive) =
                skill_commands_directives(&self.inner.skill_library, &skills);
            session_tools.extend(callables);
            if let Some(directive) = directive {
                content.push(system_runtime_prompt("prompt command", directive).into());
            }
        }

        let should_continue = !force_standalone_conversation
            && current_conversation
                .as_ref()
                .is_some_and(|conv| should_continue_conversation(&conv.status));

        let mut chat_history: Vec<Message> = Vec::new();
        let mut reserve_chat_history: Vec<Message> = Vec::new();
        let conversation = if should_continue && let Some(conv) = current_conversation {
            // 如果 conversation 已经存在，允许 prompt 为空（会进入等待模式）
            reserve_chat_history = conversation_chat_history(&conv);
            chat_history = reserve_chat_history.clone();
            conv
        } else {
            if prompt.trim().is_empty() && !has_resources {
                return Err("prompt cannot be empty".into());
            }

            if !force_standalone_conversation
                && !external_user
                && policy.may_read()
                && let Some(message) = self
                    .history_conversations_message(caller, current_conversation.as_ref(), now_ms)
                    .await?
            {
                chat_history.push(message);
            }

            let mut conv = Conversation {
                user: *caller,
                thread: Some(sess_id),
                messages: vec![],
                ancestors,
                resources: vec![],
                period: now_ms / 3600 / 1000,
                created_at: now_ms,
                updated_at: now_ms,
                extra: Some(build_conversation_extra(
                    ctx.meta(),
                    &policy,
                    &inherited_sources,
                )),
                ..Default::default()
            };

            let conv_id = self
                .inner
                .conversations
                .conversations
                .add_conversation(ConversationRef::from(&conv))
                .await?;

            if !force_standalone_conversation
                && let Some(mut conversation) = current_conversation
                && conversation.child.is_none()
            {
                conversation.child = Some(conv_id);
                conversation.updated_at = now_ms;
                // The chain goes on in the child. Clients show a failure only
                // for a Failed status, and failed_reason is set only with it.
                if conversation.status == ConversationStatus::Failed {
                    conversation.status = ConversationStatus::Completed;
                    conversation.failed_reason = None;
                }
                self.persist_conversation_state(&conversation).await?;
            }

            conv._id = conv_id;
            conv
        };

        if source_state.conv_id != conversation._id || source_state.fresh {
            self.record_source_conversation(
                &source_key,
                SourceState {
                    conv_id: conversation._id,
                    status: conversation.status.clone(),
                    timestamp: now_ms,
                    user: Some(conversation.user),
                    fresh: false,
                },
            )
            .await;
        }

        let conversation_id = conversation._id;
        let (session, rx, action_rx) = self.create_session(
            &ctx,
            SessionSpec {
                sess_id,
                caller: caller_id,
                workspace,
                source_key,
                conversation_id,
                request_meta: SessionRequestMeta::new(request_meta_for_conversation(
                    ctx.meta(),
                    conversation_id,
                )),
                meta: ctx.meta(),
                initial_goal,
                formation_topic: None,
                active_at_ms: unix_ms(),
            },
        );
        // The session is registered: a concurrent request for it now joins
        // and queues its input until the runner starts.
        drop(session_creation_guard);

        if let Some(receipt) = &mut cron_receipt {
            session.bind_cron_receipt(receipt);
        }

        // Attachments reach the model as references, so load the tools that
        // can inspect them instead of making the model discover them first.
        session_tools.extend(multimodal::media_agent_names_for(&resources));
        let req = self
            .build_initial_completion_request(
                &ctx,
                ctx.meta(),
                instructions,
                prompt,
                content,
                chat_history,
                &available_tools,
                session_tools,
                now_ms,
            )
            .await;

        self.spawn_session_runner(
            ctx,
            req,
            resources,
            reserve_chat_history,
            session,
            conversation,
            rx,
            action_rx,
            system_extra_user_context(&extra),
            cron_receipt,
        );
        Ok(AgentOutput {
            conversation: Some(conversation_id),
            ..Default::default()
        })
    }
}

pub(super) fn install_session_source_identity(
    ctx: &BaseCtx,
    caller: &str,
    conversation_id: u64,
    session_id: &str,
) -> anda_brain::product::SourceIdentity {
    let mut source = brain::product::source_identity(caller, conversation_id, Some(session_id));
    source.parents.extend(
        ctx.get_state::<memory_policy::InheritedMemorySources>()
            .unwrap_or_default()
            .0,
    );
    source.parents.sort();
    source.parents.dedup();
    ctx.set_state(source.clone());
    source
}

/// The memory mode a request asks for. The persisted policy is host-owned and
/// never accepted from request metadata.
fn requested_memory_mode(ctx: &AgentCtx) -> Result<Option<memory_policy::MemoryMode>, BoxError> {
    use memory_policy::{MODE_KEY, MemoryPolicy, POLICY_KEY};
    let extra = &ctx.meta().extra;
    if (extra.contains_key(POLICY_KEY) || extra.contains_key("memory_source_parents"))
        && ctx.base.get_state::<MemoryPolicy>().is_none()
    {
        return Err(
            "memory_policy is host-owned; select memory_mode for a new conversation".into(),
        );
    }
    let requested = extra
        .get(MODE_KEY)
        .map(|value| serde_json::from_value(value.clone()))
        .transpose()?;
    if requested.is_some()
        && request_meta_extra_as::<bool>(ctx.meta(), keys::EXTERNAL_USER).unwrap_or(false)
    {
        return Err("External channel senders cannot select owner memory policies".into());
    }
    Ok(requested)
}

/// Resolves the memory policy and source ancestry of the conversation a
/// request continues (`None` for `/new` or a fresh source), and installs both
/// on the context for tools and nested agents.
fn install_memory_policy(
    ctx: &AgentCtx,
    command: &PromptCommand,
    requested: Option<memory_policy::MemoryMode>,
    continued: Option<&Conversation>,
) -> Result<(memory_policy::MemoryPolicy, Vec<String>), BoxError> {
    use memory_policy::{InheritedMemorySources, MemoryMode, MemoryPolicy};
    let inherited = ctx.base.get_state::<MemoryPolicy>();
    let mut sources = ctx
        .base
        .get_state::<anda_brain::product::SourceIdentity>()
        .map(|source| {
            let mut keys = source.parents;
            keys.push(source.key);
            keys
        })
        .unwrap_or_default();
    let policy = match continued {
        Some(conversation) => {
            let policy = MemoryPolicy::from_conversation(conversation)?;
            if let Some(parents) = conversation
                .extra
                .as_ref()
                .and_then(|v| v.get("memory_source_parents"))
            {
                sources.extend(serde_json::from_value::<Vec<String>>(parents.clone())?);
            }
            if requested.is_some_and(|mode| mode != policy.mode) {
                return Err("Change memory mode in a new conversation with /new".into());
            }
            policy
        }
        None => MemoryPolicy::new(
            requested
                .unwrap_or_else(|| inherited.as_ref().map_or(MemoryMode::Standard, |p| p.mode)),
        ),
    };
    if inherited.as_ref().is_some_and(|p| policy.mode < p.mode) {
        return Err("A child conversation cannot relax its parent's memory policy".into());
    }
    if inherited
        .as_ref()
        .is_some_and(|parent| parent.mode != policy.mode)
    {
        return Err("Nested calls cannot change their inherited memory mode".into());
    }
    if !policy.may_write() && matches!(command, PromptCommand::Side { .. }) {
        return Err("Side tasks are unavailable in restricted memory mode".into());
    }
    ctx.base.set_state(policy.clone());
    sources.sort();
    sources.dedup();
    if sources.len() > 15 {
        return Err("Memory source ancestry exceeds the supported nesting limit".into());
    }
    ctx.base.set_state(InheritedMemorySources(sources.clone()));
    Ok((policy, sources))
}

/// The latest ten conversation ids of a chain, ending with `conversation`.
fn recent_ancestors(conversation: &Conversation) -> Vec<u64> {
    let mut ids = conversation.ancestors.clone().unwrap_or_default();
    ids.push(conversation._id);
    if ids.len() > 10 {
        ids.drain(0..ids.len() - 10);
    }
    ids
}

/// How many text messages of each past conversation a fresh conversation
/// sees as history.
const HISTORY_TEXT_MESSAGES: usize = 20;
// These are background excerpts, not the active conversation. A count alone
// lets a few long pasted texts consume the context on the very first turn.
const HISTORY_MESSAGE_BYTES: usize = 4 * 1024;
const HISTORY_CONTEXT_BYTES: usize = 32 * 1024;

/// Bound the final encoded prompt, including JSON escaping and metadata.
/// `conversations` is ordered by priority; retain the newest messages in each.
fn history_documents(conversations: Vec<Conversation>) -> Documents {
    let mut documents = Documents::new("user_history_conversations".into(), Vec::new());
    for conversation in conversations {
        let mut document = Document::from(recent_text_messages(conversation));
        document
            .metadata
            .insert("history_excerpt".into(), json!(true));
        loop {
            if document.content.as_array().is_none_or(Vec::is_empty) {
                break;
            }
            documents.append(document);
            if documents.to_string().len() <= HISTORY_CONTEXT_BYTES {
                break;
            }
            document = documents.pop().unwrap();
            document.content.as_array_mut().unwrap().remove(0);
        }
    }
    documents
}

/// `conversation` cut to its last [`HISTORY_TEXT_MESSAGES`] messages that
/// carry text, with only their text: its saved history can be as long as the
/// model's context window, and tool traffic and reasoning add no context.
fn recent_text_messages(mut conversation: Conversation) -> Conversation {
    let mut recent = Vec::new();
    for value in conversation.messages.iter().rev() {
        if recent.len() == HISTORY_TEXT_MESSAGES {
            break;
        }
        let Ok(mut message) = serde_json::from_value::<Message>(value.clone()) else {
            continue;
        };
        // Runtime notices and injected history must not be imported as user
        // turns when an old conversation becomes background context again.
        if !matches!(message.role.as_str(), "user" | "assistant")
            || message.name.as_deref() == Some(SYSTEM_PERSON_NAME)
        {
            continue;
        }
        let mut remaining = HISTORY_MESSAGE_BYTES;
        let mut truncated = false;
        message.content.retain_mut(|part| {
            let ContentPart::Text { text } = part else {
                return false;
            };
            truncated |= anda_engine::truncate_utf8_to_max_bytes(text, remaining).is_some();
            remaining = remaining.saturating_sub(text.len());
            !text.is_empty()
        });
        if truncated {
            message.content.push(
                "[History excerpt truncated; retrieve the original conversation for full details.]"
                    .to_string()
                    .into(),
            );
        }
        if !message.content.is_empty()
            && let Ok(value) = serde_json::to_value(message)
        {
            recent.push(value);
        }
    }
    recent.reverse();
    conversation.messages = recent;
    conversation
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::json_schema::assert_openai_strict_parameters;
    use anda_core::Usage;
    use anda_engine::extension::fs::{ReadFileTool, SearchContentTool, SearchFileTool};
    use std::collections::HashMap;

    #[test]
    fn anda_bot_api_schema_is_openai_strict() {
        assert_openai_strict_parameters(&anda_bot_tool_parameters());
    }

    #[test]
    fn anda_bot_tool_args_parse_tagged_variants() {
        let args: AndaBotToolArgs = serde_json::from_value(serde_json::json!({
            "type": "ListSessions",
            "session_id": null,
        }))
        .expect("list sessions variant should parse");

        assert_eq!(args, AndaBotToolArgs::ListSessions {});

        let args: AndaBotToolArgs = serde_json::from_value(serde_json::json!({
            "type": "ListSkills",
        }))
        .expect("list skills variant should parse");

        assert_eq!(args, AndaBotToolArgs::ListSkills {});

        let args: AndaBotToolArgs = serde_json::from_value(serde_json::json!({
            "type": "GetSession",
            "session_id": "session-1",
        }))
        .expect("get session variant should parse");

        assert_eq!(
            args,
            AndaBotToolArgs::GetSession {
                session_id: "session-1".to_string(),
            }
        );
    }

    #[test]
    fn anda_bot_tool_args_reject_missing_session_id() {
        let err = serde_json::from_value::<AndaBotToolArgs>(serde_json::json!({
            "type": "GetSession",
        }))
        .expect_err("get session requires session_id");

        assert!(err.to_string().contains("session_id"));
    }

    #[test]
    fn base_agent_tools_include_some_tools() {
        assert!(base_tools().contains(&TOOLS_CALL_NAME.to_string()));
        assert!(base_tool_dependencies().contains(&TOOLS_CALL_NAME.to_string()));
        assert!(base_tools().contains(&TOOLS_SEARCH_NAME.to_string()));
        assert!(base_tool_dependencies().contains(&TOOLS_SEARCH_NAME.to_string()));
        assert!(base_tool_dependencies().contains(&GoalTool::NAME.to_string()));
        assert!(!base_tools().contains(&GoalTool::NAME.to_string()));
        assert!(base_tool_dependencies().contains(&McpServerTool::NAME.to_string()));
        assert!(!base_tools().contains(&McpServerTool::NAME.to_string()));
        assert!(base_tool_dependencies().contains(&ManageMcpServerTool::NAME.to_string()));
        assert!(!base_tools().contains(&ManageMcpServerTool::NAME.to_string()));
    }

    #[tokio::test]
    async fn initial_tools_preloads_readonly_fs_for_trusted_callers_only() {
        let dir = tempfile::tempdir().unwrap();
        let bot = build_test_bot_with_channels(dir.path().to_path_buf(), Vec::new()).await;
        let ctx = anda_engine::engine::EngineBuilder::new().mock_ctx();
        let available = vec![
            ReadFileTool::NAME.to_string(),
            SearchFileTool::NAME.to_string(),
            SearchContentTool::NAME.to_string(),
            EditFileTool::NAME.to_string(),
        ];

        let trusted = bot.initial_tools(
            &ctx.base,
            &RequestMeta::default(),
            &available,
            Vec::new(),
            unix_ms(),
        );
        assert!(trusted.contains(ReadFileTool::NAME));
        assert!(trusted.contains(SearchFileTool::NAME));
        assert!(trusted.contains(SearchContentTool::NAME));
        assert!(!trusted.contains(EditFileTool::NAME));

        // Even with heavy owner usage, external users must never inherit
        // read-only file tools or owner tools via Top-3 affinity.
        let now_ms = unix_ms();
        let owner_bucket = bot
            .inner
            .conversations
            .tool_affinity_bucket(&RequestMeta::default())
            .unwrap();
        bot.inner
            .conversations
            .accumulate_tool_usage_for_bucket(
                Some(&owner_bucket),
                HashMap::from([
                    (
                        ReadFileTool::NAME.to_string(),
                        Usage {
                            requests: 50,
                            ..Default::default()
                        },
                    ),
                    (
                        EditFileTool::NAME.to_string(),
                        Usage {
                            requests: 40,
                            ..Default::default()
                        },
                    ),
                ]),
                now_ms,
            )
            .await
            .unwrap();
        let owner_tools = bot.initial_tools(
            &ctx.base,
            &RequestMeta::default(),
            &available,
            Vec::new(),
            now_ms,
        );
        assert!(owner_tools.contains(EditFileTool::NAME));
        let mut external = RequestMeta::default();
        external
            .extra
            .insert(keys::EXTERNAL_USER.to_string(), json!(true));
        let external_tools =
            bot.initial_tools(&ctx.base, &external, &available, Vec::new(), now_ms);
        assert!(!external_tools.contains(ReadFileTool::NAME));
        assert!(!external_tools.contains(SearchFileTool::NAME));
        assert!(!external_tools.contains(SearchContentTool::NAME));
        assert!(!external_tools.contains(EditFileTool::NAME));
    }

    #[tokio::test]
    async fn initial_tools_excludes_event_and_condition_gated_tools_from_top_affinity() {
        let dir = tempfile::tempdir().unwrap();
        let bot = build_test_bot_with_channels(dir.path().to_path_buf(), Vec::new()).await;
        let ctx = anda_engine::engine::EngineBuilder::new().mock_ctx();
        let now_ms = unix_ms();
        let meta = RequestMeta::default();
        let bucket = bot.inner.conversations.tool_affinity_bucket(&meta).unwrap();
        bot.inner
            .conversations
            .accumulate_tool_usage_for_bucket(
                Some(&bucket),
                HashMap::from([
                    (
                        SHELL_SESSION_NAME.to_string(),
                        Usage {
                            requests: 10,
                            ..Default::default()
                        },
                    ),
                    (
                        ChromeBrowserTool::PAGE_NAME.to_string(),
                        Usage {
                            requests: 10,
                            ..Default::default()
                        },
                    ),
                    (
                        multimodal::IMAGE_UNDERSTANDING_AGENT_NAME.to_string(),
                        Usage {
                            requests: 10,
                            ..Default::default()
                        },
                    ),
                    (
                        EditFileTool::NAME.to_string(),
                        Usage {
                            requests: 1,
                            ..Default::default()
                        },
                    ),
                ]),
                now_ms,
            )
            .await
            .unwrap();

        let available = vec![
            SHELL_SESSION_NAME.to_string(),
            ChromeBrowserTool::PAGE_NAME.to_string(),
            multimodal::IMAGE_UNDERSTANDING_AGENT_NAME.to_string(),
            EditFileTool::NAME.to_string(),
        ];
        let tools = bot.initial_tools(&ctx.base, &meta, &available, Vec::new(), now_ms);
        assert!(tools.contains(EditFileTool::NAME));
        assert!(!tools.contains(SHELL_SESSION_NAME));
        assert!(!tools.contains(ChromeBrowserTool::PAGE_NAME));
        assert!(!tools.contains(multimodal::IMAGE_UNDERSTANDING_AGENT_NAME));
        for mode in [
            memory_policy::MemoryMode::NoStore,
            memory_policy::MemoryMode::Off,
        ] {
            ctx.base.set_state(memory_policy::MemoryPolicy::new(mode));
            let restricted = bot.initial_tools(&ctx.base, &meta, &available, Vec::new(), now_ms);
            assert!(!restricted.contains(EditFileTool::NAME));
        }
    }

    #[tokio::test]
    async fn update_plan_is_not_a_most_used_tool_where_no_client_shows_it() {
        let dir = tempfile::tempdir().unwrap();
        let bot = build_test_bot_with_channels(dir.path().to_path_buf(), Vec::new()).await;
        let ctx = anda_engine::engine::EngineBuilder::new().mock_ctx();
        let available = vec![UpdatePlanTool::NAME.to_string()];
        let mut im = RequestMeta::default();
        im.extra
            .insert(keys::REPLY_TARGET.to_string(), json!("chat-1"));
        let now_ms = unix_ms();
        // Multi-step work makes update_plan the most used tool in this bucket.
        let bucket = bot.inner.conversations.tool_affinity_bucket(&im).unwrap();
        bot.inner
            .conversations
            .accumulate_tool_usage_for_bucket(
                Some(&bucket),
                HashMap::from([(
                    UpdatePlanTool::NAME.to_string(),
                    Usage {
                        requests: 99,
                        ..Default::default()
                    },
                )]),
                now_ms,
            )
            .await
            .unwrap();

        let tools = bot.initial_tools(&ctx.base, &im, &available, Vec::new(), now_ms);
        assert!(!tools.contains(UpdatePlanTool::NAME));
        let tools = bot.initial_tools(
            &ctx.base,
            &RequestMeta::default(),
            &available,
            Vec::new(),
            now_ms,
        );
        assert!(tools.contains(UpdatePlanTool::NAME));
    }

    #[tokio::test]
    async fn core_model_tools_declare_expected_tool_groups() {
        let dir = tempfile::tempdir().unwrap();
        let bot = build_test_bot_with_channels(dir.path().to_path_buf(), Vec::new()).await;

        assert_eq!(
            bot.inner.brain.group().map(|g| g.id),
            Some("memory".to_string())
        );
        assert_eq!(
            bot.inner.browser_manager.group().map(|g| g.id),
            Some("browser".to_string())
        );
        assert_eq!(
            bot.inner.conversations.group().map(|g| g.id),
            Some("workspace_data".to_string())
        );
        assert_eq!(
            bot.inner.resource_store.group().map(|g| g.id),
            Some("workspace_data".to_string())
        );
        assert_eq!(
            bot.inner.skill_library.group().map(|g| g.id),
            Some("skill_management".to_string())
        );
    }

    use crate::engine::ACTIVE_MODEL_LABEL;
    use crate::engine::browser::BrowserBridge;
    use crate::engine::multimodal::MediaUnderstandingAgent;
    use crate::engine::resources::ResourceStore;
    use crate::util::http_client::new_reqwest_client;
    use anda_core::{AgentInput, RequestMeta};
    use anda_engine::{
        engine::{AgentInfo, Engine, EngineRef},
        management::{BaseManagement, Visibility},
        model::Model,
    };
    use anda_kip::Response as KipResp;
    use axum::{Router, routing};
    use std::collections::BTreeSet;

    struct FakeShellTool;

    impl Tool<BaseCtx> for FakeShellTool {
        type Args = Value;
        type Output = Value;

        fn name(&self) -> String {
            ShellTool::NAME.to_string()
        }

        fn description(&self) -> String {
            "fake shell".to_string()
        }

        fn definition(&self) -> FunctionDefinition {
            FunctionDefinition {
                name: self.name(),
                description: self.description(),
                parameters: json!({"type": "object"}),
                strict: Some(false),
            }
        }

        async fn call(
            &self,
            _ctx: BaseCtx,
            _args: Self::Args,
            _resources: Vec<Resource>,
        ) -> Result<ToolOutput<Self::Output>, BoxError> {
            Ok(ToolOutput::new(json!({"ok": true})))
        }
    }

    async fn build_test_db() -> Arc<anda_db::database::AndaDB> {
        crate::test_support::memory_db("anda_bot_run").await
    }

    async fn spawn_brain_mock() -> String {
        let app = Router::new()
            .route(
                "/v1/anda_bot/execute_kip_readonly",
                routing::post(|| async {
                    axum::Json(
                        serde_json::to_value(KipResp::ok(json!({"identity": "panda"}))).unwrap(),
                    )
                }),
            )
            .route(
                "/v1/anda_bot/get_or_init_user",
                routing::post(|| async { axum::Json(json!({"result": {"name": "tester"}})) }),
            )
            .route(
                "/v1/anda_bot/formation",
                routing::post(|| async { axum::Json(json!({"result": AgentOutput::default()})) }),
            )
            .route(
                "/v1/anda_bot/formation_status",
                routing::get(|| async {
                    axum::Json(json!({
                        "result": {
                            "id": "anda_bot",
                            "concepts": 3,
                            "propositions": 5,
                            "conversations": 2,
                            "formation_processing": false,
                            "maintenance_processing": false,
                            "formation_processed_id": 0,
                            "maintenance_processed_id": 0,
                            "maintenance_at": {"daydream": 0, "full": 0, "quick": 0, "start_at": 0}
                        }
                    }))
                }),
            );
        let base_url = crate::test_support::spawn_http_mock(app).await;
        format!("{base_url}/v1/anda_bot")
    }

    async fn build_bot_engine(home: PathBuf) -> (Arc<Engine>, Arc<AndaBot>) {
        build_bot_engine_with_brain(home, spawn_brain_mock().await).await
    }

    async fn build_bot_engine_with_brain(
        home: PathBuf,
        brain_url: String,
    ) -> (Arc<Engine>, Arc<AndaBot>) {
        build_bot_engine_with_model(home, brain_url, Model::mock_implemented()).await
    }

    async fn build_bot_engine_with_model(
        home: PathBuf,
        brain_url: String,
        model: Model,
    ) -> (Arc<Engine>, Arc<AndaBot>) {
        let db = build_test_db().await;
        let brain_client = brain::Client::new(brain_url, Some("token".to_string()))
            .with_http_client(new_reqwest_client());

        let resource_store = Arc::new(ResourceStore::connect(db.clone()).await.unwrap());
        let conversations_tool = Arc::new(
            ConversationsTool::connect(
                db.clone(),
                "bot".to_string(),
                home.to_string_lossy().to_string(),
            )
            .await
            .unwrap(),
        );
        let bridge = Arc::new(BrowserBridge::new());
        let skills = SkillLibrary::for_test(home.clone());
        let mcp_manager = super::super::mcp::McpManager::for_test(&home).await;
        let mcp_provider = mcp_manager.provider().clone();
        let add_mcp_server = Arc::new(McpServerTool::new(mcp_manager.clone()));
        let manage_mcp_server = Arc::new(ManageMcpServerTool::new(mcp_manager.clone()));
        let mcp_resources = Arc::new(McpResourcesTool::new(mcp_manager.clone()));
        let mcp_events = super::super::mcp::McpEventRuntime::for_test(mcp_manager.clone()).await;
        let cron_runtime = Arc::new(
            crate::cron::CronRuntime::connect(Arc::new(EngineRef::new()), db.clone())
                .await
                .unwrap(),
        );

        let bot = Arc::new(
            AndaBot::new(
                brain_client.clone(),
                Arc::new(Models::default()),
                home.clone(),
                conversations_tool.clone(),
                resource_store.clone(),
                vec![],
                vec![],
                skills.clone(),
                Arc::new(ChromeBrowserTool::tabs(bridge.clone())),
                None,
                None,
                vec![],
            )
            .with_mcp_manager(mcp_manager),
        );

        let image = Arc::new(MediaUnderstandingAgent::image(vec![]));
        let audio = Arc::new(MediaUnderstandingAgent::audio(vec![]));
        let video = Arc::new(MediaUnderstandingAgent::video(vec![]));
        let other = Arc::new(MediaUnderstandingAgent::other(vec![]));

        let engine = Engine::builder()
            .with_info(AgentInfo {
                handle: "anda".to_string(),
                name: "Anda".to_string(),
                description: "test".to_string(),
                endpoint: "https://example.com/engine".to_string(),
                ..Default::default()
            })
            .with_management(Arc::new(BaseManagement {
                controller: Principal::management_canister(),
                managers: BTreeSet::new(),
                visibility: Visibility::Public,
            }))
            .with_model(model)
            .register_tool(Arc::new(brain_client.clone()))
            .unwrap()
            .register_tool(Arc::new(FakeShellTool))
            .unwrap()
            .register_tool(Arc::new(
                anda_engine::extension::shell::ShellSessionTool::new(Arc::new(
                    anda_engine::extension::shell::NativeRuntime::new(home.clone()),
                )),
            ))
            .unwrap()
            .register_tool(Arc::new(crate::engine::ActionsTool::new(
                bot.action_runtime(),
            )))
            .unwrap()
            .register_tool(Arc::new(AskUserChoiceTool))
            .unwrap()
            .register_tool(Arc::new(GoalTool::new()))
            .unwrap()
            .register_tool(Arc::new(UpdatePlanTool))
            .unwrap()
            .register_tool(Arc::new(ReadFileTool::with_workspaces(vec![])))
            .unwrap()
            .register_tool(Arc::new(SearchFileTool::with_workspaces(vec![])))
            .unwrap()
            .register_tool(Arc::new(SearchContentTool::with_workspaces(vec![])))
            .unwrap()
            .register_tool(Arc::new(EditFileTool::with_workspaces(vec![])))
            .unwrap()
            .register_tool(Arc::new(WriteFileTool::with_workspaces(vec![])))
            .unwrap()
            .register_tool(Arc::new(ApplyPatchTool::with_workspaces(vec![])))
            .unwrap()
            .register_tool(Arc::new(cron::CreateCronTool::new(
                cron_runtime.store.clone(),
            )))
            .unwrap()
            .register_tool(Arc::new(cron::ListCronJobsTool::new(
                cron_runtime.store.clone(),
            )))
            .unwrap()
            .register_tool(Arc::new(cron::UpdateCronJobTool::new(
                cron_runtime.store.clone(),
            )))
            .unwrap()
            .register_tool(Arc::new(cron::ManageCronJobTool::new(
                cron_runtime.store.clone(),
            )))
            .unwrap()
            .register_tool(Arc::new(cron::ListCronRunsTool::new(
                cron_runtime.store.clone(),
            )))
            .unwrap()
            .register_tool(Arc::new(ChromeBrowserTool::tabs(bridge.clone())))
            .unwrap()
            .register_tool(Arc::new(ChromeBrowserTool::page(bridge.clone())))
            .unwrap()
            .register_tool(Arc::new(ChromeBrowserTool::input(bridge.clone())))
            .unwrap()
            .register_tool(Arc::new(ChromeBrowserTool::script(bridge.clone())))
            .unwrap()
            .register_tool(Arc::new(ReadOutputTool::new()))
            .unwrap()
            .register_tool(Arc::new(SkillsListTool::new(skills.skill_manager())))
            .unwrap()
            .register_tool(Arc::new(SkillsReadTool::new(skills.skill_manager())))
            .unwrap()
            .register_tool(skills.clone())
            .unwrap()
            .register_tool(add_mcp_server)
            .unwrap()
            .register_tool(manage_mcp_server)
            .unwrap()
            .register_tool(mcp_resources)
            .unwrap()
            .register_tool(Arc::new(ListMcpEventsTool::new(mcp_events.clone())))
            .unwrap()
            .register_tool(Arc::new(CreateEventTriggerTool::new(mcp_events.clone())))
            .unwrap()
            .register_tool(Arc::new(ManageEventTriggerTool::new(mcp_events)))
            .unwrap()
            .register_tool(resource_store.clone())
            .unwrap()
            .register_tool(conversations_tool.clone())
            .unwrap()
            .register_tool(bot.clone())
            .unwrap()
            .register_tool_provider(mcp_provider)
            .unwrap()
            .register_agent(image, Some("image".to_string()))
            .unwrap()
            .register_agent(audio, Some("audio".to_string()))
            .unwrap()
            .register_agent(video, Some("video".to_string()))
            .unwrap()
            .register_agent(other, Some("other".to_string()))
            .unwrap()
            .register_agent(bot.clone(), Some(ACTIVE_MODEL_LABEL.to_string()))
            .unwrap()
            .export_tools(vec![
                ConversationsTool::NAME.to_string(),
                crate::engine::ActionsTool::NAME.to_string(),
                ResourceStore::NAME.to_string(),
                Tool::name(bot.as_ref()),
            ])
            .build(AndaBot::NAME.to_string())
            .await
            .unwrap();

        (Arc::new(engine), bot)
    }

    fn test_caller() -> Principal {
        Principal::from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9])
    }

    async fn assert_conversation_reaches_status(
        bot: &AndaBot,
        conversation_id: u64,
        expected: ConversationStatus,
    ) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let conversation = bot
                .inner
                .conversations
                .conversations
                .get_conversation(conversation_id)
                .await
                .unwrap();
            if conversation.status == expected {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "conversation did not reach {expected:?}; current status is {:?}",
                conversation.status
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn a_session_starts_without_what_brain_cannot_read_now() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, bot) =
            build_bot_engine_with_brain(dir.path().into(), "http://127.0.0.1:1/v1/anda_bot".into())
                .await;
        let ctx = engine
            .ctx_with(
                test_caller(),
                AndaBot::NAME,
                AndaBot::NAME,
                RequestMeta::default(),
            )
            .unwrap();
        let instructions = bot
            .build_system_instructions(&ctx, "/home", "/workspace", &[], false, 1)
            .await
            .unwrap();
        assert_eq!(
            instructions
                .matches("Memory could not be read when this session started.")
                .count(),
            2,
            "{instructions}"
        );
    }

    #[tokio::test]
    async fn memory_policy_full_runs_never_submit_restricted_sources_and_restore_without_profile_initialization()
     {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for mode in [
            memory_policy::MemoryMode::Off,
            memory_policy::MemoryMode::NoStore,
        ] {
            let reads = Arc::new(AtomicUsize::new(0));
            let writes = Arc::new(AtomicUsize::new(0));
            let r = reads.clone();
            let w = writes.clone();
            let f = writes.clone();
            let app = Router::new()
                .route(
                    "/execute_kip_readonly",
                    routing::post(move || {
                        let r = r.clone();
                        async move {
                            r.fetch_add(1, Ordering::SeqCst);
                            axum::Json(serde_json::to_value(KipResp::ok(json!([]))).unwrap())
                        }
                    }),
                )
                .route(
                    "/get_or_init_user",
                    routing::post(move || {
                        let w = w.clone();
                        async move {
                            w.fetch_add(1, Ordering::SeqCst);
                            axum::Json(json!({"result":{}}))
                        }
                    }),
                )
                .route(
                    "/formation",
                    routing::post(move || {
                        let f = f.clone();
                        async move {
                            f.fetch_add(1, Ordering::SeqCst);
                            axum::Json(json!({"result":{"content":""}}))
                        }
                    }),
                );
            let url = crate::test_support::spawn_http_mock(app).await;
            let dir = tempfile::tempdir().unwrap();
            let (engine, bot) = build_bot_engine_with_brain(dir.path().into(), url).await;
            let mut input = AgentInput::new(AndaBot::NAME.into(), "/new private source".into());
            input.meta = Some(RequestMeta {
                extra: serde_json::Map::from_iter([
                    ("memory_mode".into(), json!(mode)),
                    (keys::FINISH_WHEN_IDLE.into(), true.into()),
                ]),
                ..Default::default()
            });
            let output = engine.agent_run(test_caller(), input).await.unwrap();
            let id = output.conversation.unwrap();
            assert_conversation_reaches_status(&bot, id, ConversationStatus::Completed).await;
            let conversation = bot
                .inner
                .conversations
                .conversations
                .get_conversation(id)
                .await
                .unwrap();
            assert_eq!(
                memory_policy::MemoryPolicy::from_conversation(&conversation)
                    .unwrap()
                    .mode,
                mode
            );
            let ctx = engine
                .ctx_with(test_caller(), AndaBot::NAME, "", RequestMeta::default())
                .unwrap();
            ctx.base
                .set_state(memory_policy::MemoryPolicy::from_conversation(&conversation).unwrap());
            bot.build_system_instructions(
                &ctx,
                "fixture-home",
                "fixture-workspace",
                &[],
                true,
                unix_ms(),
            )
            .await
            .unwrap();
            assert_eq!(
                writes.load(Ordering::SeqCst),
                0,
                "restricted mode must never initialize or submit memory"
            );
            if mode == memory_policy::MemoryMode::Off {
                assert_eq!(reads.load(Ordering::SeqCst), 0)
            } else {
                assert!(reads.load(Ordering::SeqCst) >= 2)
            }
            let mut forged = AgentInput::new(AndaBot::NAME.into(), "hello".into());
            forged.meta = Some(RequestMeta {
                extra: serde_json::Map::from_iter([(
                    "memory_source_parents".into(),
                    json!(["forged"]),
                )]),
                ..Default::default()
            });
            assert!(engine.agent_run(test_caller(), forged).await.is_err());
        }
    }

    #[tokio::test]
    async fn anda_bot_run_creates_conversation_via_full_engine() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, _bot) = build_bot_engine(dir.path().to_path_buf()).await;
        // A non-anonymous caller drives the full AndaBot::run path: building
        // system instructions (brain mock), conversation creation (in-memory
        // DB), and spawning the session runner. The detached runner uses the
        // deterministic mock model.
        let input = AgentInput::new(AndaBot::NAME.to_string(), "hello there".to_string());
        let output = engine.agent_run(test_caller(), input).await.unwrap();
        assert!(output.conversation.is_some() || output.session.is_some());
    }

    #[tokio::test]
    async fn chatgpt_plan_rejects_external_channel_input_before_inference() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, bot) = build_bot_engine(dir.path().to_path_buf()).await;
        let model = anda_engine::model::openai::Client::new("unused-test-key", None)
            .completion_model_v2("chatgpt:test:model");
        bot.inner.models.set_model(Model::new(Arc::new(model)));
        let mut input = AgentInput::new(AndaBot::NAME.to_string(), "external message".into());
        let mut meta = RequestMeta::default();
        meta.extra
            .insert(keys::EXTERNAL_USER.to_string(), true.into());
        input.meta = Some(meta);
        let error = engine.agent_run(test_caller(), input).await.unwrap_err();
        assert!(error.to_string().contains("owner-only"));
        assert_eq!(bot.inner.conversations.conversations_len(), 0);
    }

    #[tokio::test]
    async fn one_shot_request_completes_after_model_becomes_idle() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, bot) = build_bot_engine(dir.path().to_path_buf()).await;
        let mut input = AgentInput::new(AndaBot::NAME.to_string(), "hello there".to_string());
        let mut meta = RequestMeta::default();
        meta.extra
            .insert(keys::FINISH_WHEN_IDLE.to_string(), true.into());
        input.meta = Some(meta);

        let output = engine.agent_run(test_caller(), input).await.unwrap();
        let conversation_id = output.conversation.expect("conversation id");
        assert_conversation_reaches_status(
            bot.as_ref(),
            conversation_id,
            ConversationStatus::Completed,
        )
        .await;
    }

    #[tokio::test]
    async fn one_shot_request_finishes_a_joined_idle_session() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, bot) = build_bot_engine(dir.path().to_path_buf()).await;
        let source = "cli:one-shot-join";
        let mut first = AgentInput::new(AndaBot::NAME.to_string(), "first turn".to_string());
        let mut first_meta = RequestMeta::default();
        first_meta
            .extra
            .insert(keys::SOURCE.to_string(), source.into());
        first.meta = Some(first_meta);

        let first_output = engine.agent_run(test_caller(), first).await.unwrap();
        let conversation_id = first_output.conversation.expect("conversation id");
        assert_conversation_reaches_status(bot.as_ref(), conversation_id, ConversationStatus::Idle)
            .await;

        let mut second = AgentInput::new(AndaBot::NAME.to_string(), "second turn".to_string());
        let mut second_meta = RequestMeta::default();
        second_meta
            .extra
            .insert(keys::SOURCE.to_string(), source.into());
        second_meta
            .extra
            .insert(keys::FINISH_WHEN_IDLE.to_string(), true.into());
        second.meta = Some(second_meta);

        let second_output = engine.agent_run(test_caller(), second).await.unwrap();
        assert_eq!(second_output.conversation, Some(conversation_id));
        assert_conversation_reaches_status(
            bot.as_ref(),
            conversation_id,
            ConversationStatus::Completed,
        )
        .await;
    }

    #[tokio::test]
    async fn anda_bot_run_rejects_anonymous_caller() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, _bot) = build_bot_engine(dir.path().to_path_buf()).await;
        let input = AgentInput::new(AndaBot::NAME.to_string(), "hi".to_string());
        let err = engine
            .agent_run(ANONYMOUS, input)
            .await
            .map(|_| ())
            .unwrap_err();
        assert!(err.to_string().contains("anonymous"));
    }

    #[tokio::test]
    async fn anda_bot_run_handles_command_variants() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, _bot) = build_bot_engine(dir.path().to_path_buf()).await;
        let caller = test_caller();

        // Each prompt exercises a different command branch of AndaBot::run.
        for prompt in [
            "/goal finish the report",
            "/side quick aside",
            "plain message",
        ] {
            let mut input = AgentInput::new(AndaBot::NAME.to_string(), prompt.to_string());
            // Distinct source keys avoid joining the same in-memory session.
            let mut meta = RequestMeta::default();
            meta.extra
                .insert("source".to_string(), json!(format!("cli:{prompt}")));
            input.meta = Some(meta);
            let result = engine.agent_run(caller, input).await;
            assert!(result.is_ok(), "command {prompt} failed: {result:?}");
        }
    }

    #[tokio::test]
    async fn anda_bot_run_rejects_control_commands_without_active_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, _bot) = build_bot_engine(dir.path().to_path_buf()).await;
        let caller = test_caller();

        for prompt in ["/stop", "/cancel"] {
            let mut input = AgentInput::new(AndaBot::NAME.to_string(), prompt.to_string());
            let mut meta = RequestMeta::default();
            meta.extra
                .insert("source".to_string(), json!(format!("cli:ctrl:{prompt}")));
            input.meta = Some(meta);
            let err = engine
                .agent_run(caller, input)
                .await
                .map(|_| ())
                .unwrap_err();
            assert!(err.to_string().contains("requires an active conversation"));
        }
    }

    #[tokio::test]
    async fn anda_bot_status_and_api_tool_report_state() {
        let dir = tempfile::tempdir().unwrap();
        let (_engine, bot) = build_bot_engine(dir.path().to_path_buf()).await;

        // status() queries the brain mock for memory counts.
        let status = bot.status().await.unwrap();
        assert_eq!(status.memory_nodes, 3);
        assert_eq!(status.memory_links, 5);

        // The anda_bot_api tool surfaces sessions and skills.
        let ctx = anda_engine::engine::EngineBuilder::new().mock_ctx().base;
        let sessions = Tool::call(
            bot.as_ref(),
            ctx.clone(),
            AndaBotToolArgs::ListSessions {},
            vec![],
        )
        .await
        .unwrap();
        assert!(matches!(sessions.output, Response::Ok { .. }));

        let skills = Tool::call(
            bot.as_ref(),
            ctx.clone(),
            AndaBotToolArgs::ListSkills {},
            vec![],
        )
        .await
        .unwrap();
        assert!(matches!(skills.output, Response::Ok { .. }));

        // A missing session id is reported as an error.
        let missing = Tool::call(
            bot.as_ref(),
            ctx,
            AndaBotToolArgs::GetSession {
                session_id: "nope".to_string(),
            },
            vec![],
        )
        .await;
        assert!(missing.is_err());
    }

    fn input_for_source(prompt: &str, source: &str) -> AgentInput {
        let mut input = AgentInput::new(AndaBot::NAME.to_string(), prompt.to_string());
        let mut meta = RequestMeta::default();
        meta.extra.insert("source".to_string(), json!(source));
        input.meta = Some(meta);
        input
    }

    #[tokio::test]
    async fn anda_bot_run_joins_session_and_handles_new_command() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, _bot) = build_bot_engine(dir.path().to_path_buf()).await;
        let caller = test_caller();

        // First message creates a session for this source.
        let first = engine
            .agent_run(caller, input_for_source("first message", "cli:join"))
            .await
            .unwrap();
        assert!(first.conversation.is_some());

        // Give the detached session runner a moment to process a round so the
        // runner loop, formation submission, and persistence paths execute.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        // A follow-up to the same source joins the existing session or starts a
        // fresh one; either way the run path succeeds.
        let second = engine
            .agent_run(caller, input_for_source("follow up", "cli:join"))
            .await;
        assert!(second.is_ok());

        // A /new command starts a standalone conversation.
        let new_conv = engine
            .agent_run(caller, input_for_source("/new fresh start", "cli:join"))
            .await;
        assert!(new_conv.is_ok());
    }

    #[tokio::test]
    async fn bare_new_marks_source_fresh_and_next_plain_message_applies_memory_mode() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, bot) = build_bot_engine(dir.path().to_path_buf()).await;
        let caller = test_caller();
        let source = "browser:bare-new-memory";

        // 1. Fresh source accepts `memory_mode` without requiring `/new`.
        let mut fresh_off = input_for_source("initial private prompt", "browser:fresh-off");
        fresh_off
            .meta
            .as_mut()
            .unwrap()
            .extra
            .insert("memory_mode".into(), json!("off"));
        let fresh_out = engine.agent_run(caller, fresh_off).await.unwrap();
        let fresh_conv = bot
            .inner
            .conversations
            .conversations
            .get_conversation(fresh_out.conversation.unwrap())
            .await
            .unwrap();
        assert_eq!(
            memory_policy::MemoryPolicy::from_conversation(&fresh_conv)
                .unwrap()
                .mode,
            memory_policy::MemoryMode::Off
        );

        // 2. Existing standard conversation rejects a mode change without `/new`.
        let first = engine
            .agent_run(caller, input_for_source("first standard message", source))
            .await
            .unwrap();
        let first_id = first.conversation.unwrap();
        assert_conversation_reaches_status(&bot, first_id, ConversationStatus::Idle).await;

        let mut mismatch = input_for_source("try switching in place", source);
        mismatch
            .meta
            .as_mut()
            .unwrap()
            .extra
            .insert("memory_mode".into(), json!("off"));
        let err = engine.agent_run(caller, mismatch).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("Change memory mode in a new conversation with /new"),
            "{err}"
        );

        // 3. Explicit bare `/new` detaches the session and marks the source fresh.
        let detached = engine
            .agent_run(caller, input_for_source("/new", source))
            .await
            .unwrap();
        assert_eq!(detached.conversation, Some(first_id));
        let state = bot.inner.conversations.get_source_state(source).unwrap();
        assert!(state.fresh);
        assert_eq!(state.conv_id, first_id);

        // 4. The next plain message (no `/new` prefix) starts a standalone conversation
        //    with the requested memory mode and clears `fresh`.
        let mut next = input_for_source("private after bare new", source);
        next.meta
            .as_mut()
            .unwrap()
            .extra
            .insert("memory_mode".into(), json!("off"));
        let second = engine.agent_run(caller, next).await.unwrap();
        let second_id = second.conversation.unwrap();
        assert_ne!(second_id, first_id);

        let first_after = bot
            .inner
            .conversations
            .conversations
            .get_conversation(first_id)
            .await
            .unwrap();
        assert_eq!(first_after.child, None);

        let second_conv = bot
            .inner
            .conversations
            .conversations
            .get_conversation(second_id)
            .await
            .unwrap();
        assert_eq!(
            memory_policy::MemoryPolicy::from_conversation(&second_conv)
                .unwrap()
                .mode,
            memory_policy::MemoryMode::Off
        );
        assert!(
            second_conv
                .ancestors
                .as_deref()
                .unwrap_or_default()
                .contains(&first_id)
        );
        let state_after = bot.inner.conversations.get_source_state(source).unwrap();
        assert!(!state_after.fresh);
        assert_eq!(state_after.conv_id, second_id);
    }

    #[tokio::test]
    async fn callers_sharing_a_source_keep_their_own_conversations() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, bot) = build_bot_engine(dir.path().to_path_buf()).await;
        let owner = test_caller();
        let other = Principal::from_slice(&[9, 8, 7, 6, 5, 4, 3, 2, 1]);

        let first = engine
            .agent_run(owner, input_for_source("hello", "cli:shared"))
            .await
            .unwrap();
        // The source now points at the owner's conversation; the other caller
        // starts its own instead of failing on a conversation it cannot read.
        let second = engine
            .agent_run(other, input_for_source("hello", "cli:shared"))
            .await
            .unwrap();
        assert_ne!(second.conversation, first.conversation);
        let conversation = bot
            .inner
            .conversations
            .conversations
            .get_conversation(second.conversation.unwrap())
            .await
            .unwrap();
        assert_eq!(conversation.user, other);

        // The owner goes on in its live session although the source moved on.
        let again = engine
            .agent_run(owner, input_for_source("again", "cli:shared"))
            .await
            .unwrap();
        assert_eq!(again.conversation, first.conversation);
        assert!(again.session.is_some());
    }

    #[tokio::test]
    async fn a_failed_conversation_continued_in_a_child_drops_its_reason() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, bot) = build_bot_engine(dir.path().to_path_buf()).await;
        let caller = test_caller();
        let now_ms = unix_ms();
        let failed = Conversation {
            user: caller,
            status: ConversationStatus::Failed,
            failed_reason: Some("model error".to_string()),
            period: now_ms / 3600 / 1000,
            created_at: now_ms,
            updated_at: now_ms,
            ..Default::default()
        };
        let failed_id = bot
            .inner
            .conversations
            .conversations
            .add_conversation(ConversationRef::from(&failed))
            .await
            .unwrap();

        let mut input = input_for_source("try again", "cli:failed");
        input
            .meta
            .as_mut()
            .unwrap()
            .extra
            .insert(keys::CONVERSATION.to_string(), json!(failed_id));
        let output = engine.agent_run(caller, input).await.unwrap();
        let child_id = output.conversation.unwrap();
        assert_ne!(child_id, failed_id);

        let conversations = &bot.inner.conversations.conversations;
        let parent = conversations.get_conversation(failed_id).await.unwrap();
        assert_eq!(parent.child, Some(child_id));
        assert_eq!(parent.status, ConversationStatus::Completed);
        assert_eq!(parent.failed_reason, None);
        // The child's saved request metadata does not name its parent.
        let child = conversations.get_conversation(child_id).await.unwrap();
        let extra = child.extra.unwrap();
        assert_eq!(extra.get("source"), Some(&json!("cli:failed")));
        assert!(extra.get(keys::CONVERSATION).is_none());
        assert_eq!(child.ancestors, Some(vec![failed_id]));
    }

    #[test]
    fn history_keeps_the_recent_text_of_a_past_conversation() {
        let text = |role: &str, text: String| {
            json!(Message {
                role: role.to_string(),
                content: vec![ContentPart::Text { text }],
                ..Default::default()
            })
        };
        let mut messages = (0..30)
            .map(|i| text("user", format!("question {i}")))
            .collect::<Vec<_>>();
        messages.push(json!(Message {
            role: "assistant".to_string(),
            content: vec![
                ContentPart::Reasoning {
                    text: "thinking".to_string()
                },
                ContentPart::Text {
                    text: "answer".to_string()
                },
                ContentPart::ToolCall {
                    name: "shell".to_string(),
                    args: json!({}),
                    call_id: Some("call-1".to_string()),
                },
            ],
            ..Default::default()
        }));
        messages.push(json!(Message {
            role: "tool".to_string(),
            content: vec![ContentPart::ToolOutput {
                name: "shell".to_string(),
                output: json!({"ok": true}),
                is_error: None,
                call_id: Some("call-1".to_string()),
                remote_id: None,
            }],
            ..Default::default()
        }));

        let conversation = recent_text_messages(Conversation {
            messages,
            ..Default::default()
        });

        let kept = conversation
            .messages
            .into_iter()
            .map(|value| serde_json::from_value::<Message>(value).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(kept.len(), HISTORY_TEXT_MESSAGES);
        assert_eq!(kept[0].text().as_deref(), Some("question 11"));
        let last = kept.last().unwrap();
        assert_eq!(last.role, "assistant");
        assert_eq!(
            last.content,
            vec![ContentPart::Text {
                text: "answer".to_string()
            }]
        );
    }

    #[test]
    fn history_excerpts_bound_multipart_unicode_text_and_skip_runtime_messages() {
        let conversation = recent_text_messages(Conversation {
            messages: vec![
                json!(Message {
                    role: "user".into(),
                    content: vec!["recent question".to_string().into()],
                    ..Default::default()
                }),
                json!(Message {
                    role: "assistant".into(),
                    content: vec!["你好🦀".repeat(2_000).into(), "oversized second part".repeat(1_000).into()],
                    ..Default::default()
                }),
                json!(Message {
                    role: "user".into(),
                    name: Some(SYSTEM_PERSON_NAME.into()),
                    content: vec!["<user_history_conversations>old injected context</user_history_conversations>".to_string().into()],
                    ..Default::default()
                }),
                json!(Message { role: "tool".into(), content: vec!["large tool text".repeat(10_000).into()], ..Default::default() }),
                json!({"malformed": true}),
            ],
            ..Default::default()
        });
        assert_eq!(conversation.messages.len(), 2);
        let message: Message = serde_json::from_value(conversation.messages[1].clone()).unwrap();
        let ContentPart::Text { text } = &message.content[0] else {
            panic!("missing text");
        };
        assert!(text.len() <= HISTORY_MESSAGE_BYTES);
        assert!("你好🦀".repeat(2_000).starts_with(text));
        assert!(
            message
                .text()
                .unwrap()
                .contains("History excerpt truncated")
        );
        assert!(!message.text().unwrap().contains("oversized second part"));
    }

    #[test]
    fn history_context_bounds_serialized_size_and_retains_latest_messages() {
        let conversations = (1..=3)
            .map(|id| Conversation {
                _id: id,
                messages: (0..30)
                    .map(|index| {
                        json!(Message {
                            role: "user".into(),
                            // JSON escaping costs substantially more than the source text.
                            content: vec![
                                format!(
                                    "conversation {id} message {index}: {}",
                                    "\n\"\0中".repeat(10_000)
                                )
                                .into()
                            ],
                            ..Default::default()
                        })
                    })
                    .collect(),
                ..Default::default()
            })
            .collect();
        let documents = history_documents(conversations);
        let rendered = documents.to_string();
        assert!(rendered.len() <= HISTORY_CONTEXT_BYTES);
        assert!(!documents.is_empty());
        assert_eq!(documents[0].metadata["_id"], json!(1));
        assert_eq!(documents[0].metadata["history_excerpt"], json!(true));
        let messages = documents[0].content.as_array().unwrap();
        assert!(messages.len() < HISTORY_TEXT_MESSAGES);
        assert!(
            messages
                .last()
                .unwrap()
                .to_string()
                .contains("conversation 1 message 29:")
        );
        assert!(!rendered.contains("conversation 1 message 0:"));
        assert!(rendered.contains("History excerpt truncated"));
        // The documents remain valid JSON; no serialized record is cut in half.
        for line in rendered.lines().skip(1).take(documents.len()) {
            serde_json::from_str::<Document>(line).unwrap();
        }
    }

    #[tokio::test]
    async fn anda_bot_run_accepts_resources_and_skill_command() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, _bot) = build_bot_engine(dir.path().to_path_buf()).await;
        let caller = test_caller();

        // A message carrying a text resource exercises the media/resource path.
        let mut with_resource = input_for_source("look at this", "cli:res");
        with_resource.resources = vec![Resource {
            name: "note.txt".to_string(),
            mime_type: Some("text/plain".to_string()),
            blob: Some(ic_auth_types::ByteBufB64(b"hello".to_vec())),
            tags: vec!["text".to_string()],
            ..Default::default()
        }];
        assert!(engine.agent_run(caller, with_resource).await.is_ok());

        // A /skill command augments instructions and tools.
        let skill = engine
            .agent_run(
                caller,
                input_for_source("/skill coder build it", "cli:skill"),
            )
            .await;
        assert!(skill.is_ok());

        // Let the detached runners settle.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }

    fn mock_agent_ctx() -> AgentCtx {
        anda_engine::engine::EngineBuilder::new()
            .with_model(Model::mock_implemented())
            .mock_ctx()
    }

    async fn build_test_bot_with_channels(home: PathBuf, channels: Vec<String>) -> Arc<AndaBot> {
        let db = build_test_db().await;
        let brain_url = spawn_brain_mock().await;
        let brain_client = brain::Client::new(brain_url, Some("token".to_string()))
            .with_http_client(new_reqwest_client());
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
        let bridge = Arc::new(BrowserBridge::new());
        let skills = SkillLibrary::for_test(home.clone());
        Arc::new(AndaBot::new(
            brain_client,
            Arc::new(Models::default()),
            home,
            conversations_tool,
            resource_store,
            vec![],
            vec![],
            skills,
            Arc::new(ChromeBrowserTool::tabs(bridge)),
            None,
            None,
            channels,
        ))
    }

    #[tokio::test]
    async fn startup_self_check_resumes_active_im_conversation() {
        let dir = tempfile::tempdir().unwrap();
        // The bot treats "telegram" as an active IM channel, so a resumable
        // telegram conversation reaches the deep continue path (instructions +
        // session runner spawn) instead of bailing at the channel check.
        let bot =
            build_test_bot_with_channels(dir.path().to_path_buf(), vec!["telegram".to_string()])
                .await;
        let now_ms = unix_ms();
        let caller = test_caller();

        let conv = Conversation {
            user: caller,
            messages: vec![json!(Message {
                role: "user".to_string(),
                content: vec![anda_core::ContentPart::Text {
                    text: "resume me".to_string()
                }],
                timestamp: Some(now_ms),
                ..Default::default()
            })],
            status: ConversationStatus::Working,
            period: now_ms / 3600 / 1000,
            created_at: now_ms,
            updated_at: now_ms,
            extra: Some(json!({"workspace": dir.path().to_string_lossy(), "source": "telegram"})),
            ..Default::default()
        };
        let conv_id = bot
            .inner
            .conversations
            .conversations
            .add_conversation(ConversationRef::from(&conv))
            .await
            .unwrap();
        bot.inner
            .conversations
            .update_source_state(
                "telegram:reply_target:chat-9".to_string(),
                SourceState {
                    conv_id,
                    status: ConversationStatus::Working,
                    timestamp: now_ms,
                    user: None,
                    fresh: false,
                },
            )
            .await
            .unwrap();

        bot.startup_self_check(mock_agent_ctx()).await;
        // Let the spawned session runner settle.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }

    #[tokio::test]
    async fn startup_settles_an_active_channel_interrupted_before_its_first_message() {
        let dir = tempfile::tempdir().unwrap();
        let bot = build_test_bot_with_channels(dir.path().into(), vec!["telegram".into()]).await;
        let source = "telegram:reply_target:chat-1";
        let now = unix_ms() - 1000;
        let conversation = Conversation {
            user: test_caller(),
            created_at: now,
            updated_at: now,
            status: ConversationStatus::Submitted,
            ..Default::default()
        };
        let store = &bot.inner.conversations;
        let id = store
            .conversations
            .add_conversation(ConversationRef::from(&conversation))
            .await
            .unwrap();
        store
            .update_source_state(
                source.into(),
                SourceState {
                    conv_id: id,
                    status: ConversationStatus::Submitted,
                    timestamp: now,
                    user: Some(conversation.user),
                    fresh: false,
                },
            )
            .await
            .unwrap();

        bot.startup_self_check(mock_agent_ctx()).await;
        let settled = store.conversations.get_conversation(id).await.unwrap();
        assert_eq!(settled.status, ConversationStatus::Idle);
        assert_eq!(
            store.source_conversations()[source].status,
            ConversationStatus::Idle
        );
        assert_eq!(settled.messages.len(), 1);
        assert!(settled.updated_at > now);
        assert_eq!(settled.messages[0]["timestamp"], settled.updated_at);
    }

    #[tokio::test]
    async fn startup_self_check_is_noop_with_empty_db() {
        let dir = tempfile::tempdir().unwrap();
        let (_engine, bot) = build_bot_engine(dir.path().to_path_buf()).await;
        // No source-bound conversations to resume: returns Ok after scanning.
        bot.startup_self_check(mock_agent_ctx()).await;
    }

    #[tokio::test]
    async fn startup_self_check_scans_resumable_source_conversations() {
        let dir = tempfile::tempdir().unwrap();
        let (_engine, bot) = build_bot_engine(dir.path().to_path_buf()).await;
        let caller = test_caller();
        let now_ms = unix_ms();

        // Seed a recent, resumable conversation with saved history and a source
        // mapping so the startup scan finds it. The bot has no active IM
        // channels, so the turn is ended instead of resumed.
        let conv = Conversation {
            user: caller,
            messages: vec![json!(Message {
                role: "user".to_string(),
                content: vec![anda_core::ContentPart::Text {
                    text: "earlier request".to_string()
                }],
                timestamp: Some(now_ms),
                ..Default::default()
            })],
            status: ConversationStatus::Working,
            period: now_ms / 3600 / 1000,
            created_at: now_ms,
            updated_at: now_ms,
            ..Default::default()
        };
        let conv_id = bot
            .inner
            .conversations
            .conversations
            .add_conversation(ConversationRef::from(&conv))
            .await
            .unwrap();
        bot.inner
            .conversations
            .update_source_state(
                "telegram:reply_target:chat-1".to_string(),
                SourceState {
                    conv_id,
                    status: ConversationStatus::Working,
                    timestamp: now_ms,
                    user: None,
                    fresh: false,
                },
            )
            .await
            .unwrap();

        bot.startup_self_check(mock_agent_ctx()).await;

        // Nothing resumes this source, so it must not look busy for good.
        let settled = bot
            .inner
            .conversations
            .conversations
            .get_conversation(conv_id)
            .await
            .unwrap();
        assert_eq!(settled.status, ConversationStatus::Idle);
        assert_eq!(settled.messages.len(), 2);
        assert!(settled.messages[1].to_string().contains("task interrupted"));
        let source = "telegram:reply_target:chat-1";
        assert_eq!(
            bot.inner.conversations.source_conversations()[source].status,
            ConversationStatus::Idle
        );
    }

    #[tokio::test]
    async fn startup_self_check_repairs_stale_source_states() {
        let dir = tempfile::tempdir().unwrap();
        let (_engine, bot) = build_bot_engine(dir.path().to_path_buf()).await;
        let conv = Conversation {
            user: test_caller(),
            status: ConversationStatus::Idle,
            ..Default::default()
        };
        let conv_id = bot
            .inner
            .conversations
            .conversations
            .add_conversation(ConversationRef::from(&conv))
            .await
            .unwrap();
        // Earlier releases recorded a source's status only when binding it.
        let source = "cli:/tmp/finished".to_string();
        bot.inner
            .conversations
            .update_source_state(
                source.clone(),
                SourceState {
                    conv_id,
                    status: ConversationStatus::Submitted,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        bot.startup_self_check(mock_agent_ctx()).await;
        let state = bot.inner.conversations.get_source_state(&source).unwrap();
        assert_eq!(state.status, ConversationStatus::Idle);
        // They did not record its owner either; the scan does.
        assert_eq!(state.user, Some(test_caller()));

        let mut conv = bot
            .inner
            .conversations
            .conversations
            .get_conversation(conv_id)
            .await
            .unwrap();
        conv.status = ConversationStatus::Working;
        bot.persist_conversation_state(&conv).await.unwrap();
        let state = bot.inner.conversations.get_source_state(&source).unwrap();
        assert_eq!(state.status, ConversationStatus::Working);
    }

    #[tokio::test]
    async fn approval_mode_control_updates_only_the_callers_current_session() {
        use super::super::action::ApprovalMode;
        let dir = tempfile::tempdir().unwrap();
        let (engine, bot) = build_bot_engine(dir.path().to_path_buf()).await;
        let caller = test_caller();
        let source = "desktop:approval-mode";
        let output = engine
            .agent_run(caller, input_for_source("first", source))
            .await
            .unwrap();
        let conversation = output.conversation.unwrap();
        let session = bot
            .active_sessions()
            .into_iter()
            .find(|session| session.source_key == source)
            .unwrap();
        let before = session.request_meta.get();
        assert!(
            bot.set_approval_mode(caller, source, conversation, ApprovalMode::FullAccess)
                .await
                .unwrap()
        );
        let mut expected = before;
        expected
            .extra
            .insert(keys::APPROVAL_MODE.into(), json!("full_access"));
        assert_eq!(
            serde_json::to_value(session.request_meta.get()).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
        assert!(
            !bot.set_approval_mode(
                caller,
                "desktop:other",
                conversation,
                ApprovalMode::RequestApproval
            )
            .await
            .unwrap()
        );
        assert!(
            bot.set_approval_mode(
                Principal::self_authenticating(b"other caller"),
                source,
                conversation,
                ApprovalMode::RequestApproval
            )
            .await
            .is_err()
        );
        assert!(
            bot.set_approval_mode(
                caller,
                "wechat:reply_target:someone",
                0,
                ApprovalMode::FullAccess
            )
            .await
            .is_err()
        );
        assert!(
            !bot.set_approval_mode(caller, "desktop:empty", 0, ApprovalMode::FullAccess)
                .await
                .unwrap()
        );
        let fresh = engine
            .agent_run(caller, input_for_source("/new fresh", source))
            .await
            .unwrap();
        assert_ne!(fresh.conversation, Some(conversation));
        assert!(
            !bot.set_approval_mode(caller, source, conversation, ApprovalMode::FullAccess)
                .await
                .unwrap()
        );
        assert!(
            bot.set_approval_mode(
                caller,
                source,
                fresh.conversation.unwrap(),
                ApprovalMode::RequestApproval
            )
            .await
            .unwrap()
        );
    }

    #[tokio::test]
    async fn live_sessions_keep_their_order_and_stay_with_their_caller() {
        use session::{LiveActivityUpdate, SessionLivePhase};
        let dir = tempfile::tempdir().unwrap();
        let (engine, bot) = build_bot_engine(dir.path().to_path_buf()).await;
        let caller = test_caller();
        let find = |source: &str| {
            bot.active_sessions()
                .into_iter()
                .find(|session| session.source_key == source)
                .unwrap()
        };
        for (source, started_at) in [("desktop:first", 1_000), ("desktop:second", 2_000)] {
            engine
                .agent_run(caller, input_for_source("hi", source))
                .await
                .unwrap();
            let session = find(source);
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while !session.is_idle() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            session.set_live_state(LiveActivityUpdate {
                phase: SessionLivePhase::Working,
                now_ms: started_at,
                ..Default::default()
            });
        }

        // Each step of a session makes it the latest one.
        let now_ms = unix_ms();
        for (latest, active_at) in [("desktop:second", now_ms), ("desktop:first", now_ms + 1)] {
            find(latest).active_at.store(active_at, Ordering::SeqCst);
            let order: Vec<_> = bot
                .live_sessions_for_caller(&caller)
                .into_iter()
                .map(|session| session.source)
                .collect();
            assert_eq!(order, ["desktop:first", "desktop:second"]);
        }

        let other = Principal::self_authenticating(b"other caller");
        let id = find("desktop:first").id.to_string();
        assert!(bot.live_sessions_for_caller(&other).is_empty());
        assert!(!bot.stop_live_session(other, &id).await);
        assert!(bot.stop_live_session(caller, &id).await);
    }

    #[tokio::test]
    async fn a_message_sent_after_an_approval_mode_change_brings_its_own_mode() {
        use super::super::action::ApprovalMode;
        let dir = tempfile::tempdir().unwrap();
        let (engine, bot) = build_bot_engine(dir.path().to_path_buf()).await;
        let caller = test_caller();
        let source = "desktop:later-message";
        let conversation = engine
            .agent_run(caller, input_for_source("first", source))
            .await
            .unwrap()
            .conversation
            .unwrap();
        let session = bot
            .active_sessions()
            .into_iter()
            .find(|session| session.source_key == source)
            .unwrap();
        assert!(
            bot.set_approval_mode(caller, source, conversation, ApprovalMode::RequestApproval)
                .await
                .unwrap()
        );
        let mut next = input_for_source("next", source);
        let full_access = json!("full_access");
        let extra = &mut next.meta.as_mut().unwrap().extra;
        extra.insert(keys::APPROVAL_MODE.into(), full_access.clone());
        engine.agent_run(caller, next).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while session.request_meta.get().extra.get(keys::APPROVAL_MODE) != Some(&full_access) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the message's own approval mode applies");
    }

    #[tokio::test]
    async fn anda_bot_run_stops_and_cancels_active_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, _bot) = build_bot_engine(dir.path().to_path_buf()).await;
        let caller = test_caller();

        // Establish an active session, then stop it; the stop is routed into the
        // running session and processed by the session runner.
        engine
            .agent_run(caller, input_for_source("start work", "cli:stop"))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let stopped = engine
            .agent_run(caller, input_for_source("/stop done", "cli:stop"))
            .await;
        assert!(stopped.is_ok());

        engine
            .agent_run(caller, input_for_source("start again", "cli:cancel"))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let cancelled = engine
            .agent_run(caller, input_for_source("/cancel abort", "cli:cancel"))
            .await;
        assert!(cancelled.is_ok());

        // External users in a shared thread cannot /stop, /cancel, /new, or /steer the owner's session.
        engine
            .agent_run(
                caller,
                input_for_source("owner active work", "wechat:shared"),
            )
            .await
            .unwrap();
        for cmd in ["/stop", "/cancel", "/new", "/steer redirect", "/side peek"] {
            let mut ext_input = input_for_source(cmd, "wechat:shared");
            ext_input
                .meta
                .as_mut()
                .unwrap()
                .extra
                .insert(keys::EXTERNAL_USER.to_string(), json!(true));
            let err = engine.agent_run(caller, ext_input).await.unwrap_err();
            assert!(
                err.to_string()
                    .contains("External users cannot control active sessions"),
                "unexpected error for {cmd}: {err}"
            );
        }

        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }

    #[tokio::test]
    async fn desktop_maintenance_rejects_new_work_but_allows_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, bot) = build_bot_engine(dir.path().to_path_buf()).await;
        let caller = test_caller();
        engine
            .agent_run(caller, input_for_source("start", "cli:maintenance-control"))
            .await
            .unwrap();
        let _lease = bot.admission().begin().unwrap();
        let rejected = engine
            .agent_run(
                caller,
                input_for_source("new work", "cli:maintenance-control"),
            )
            .await
            .unwrap_err();
        assert!(rejected.to_string().contains("preparing an update"));
        engine
            .agent_run(
                caller,
                input_for_source("/cancel", "cli:maintenance-control"),
            )
            .await
            .unwrap();
    }

    struct CronTestCompleter;
    impl anda_engine::model::CompletionFeaturesDyn for CronTestCompleter {
        fn model_name(&self) -> String {
            "cron-output".into()
        }
        fn completion(
            &self,
            _: CompletionRequest,
        ) -> anda_core::BoxPinFut<Result<AgentOutput, BoxError>> {
            Box::pin(async {
                Ok(AgentOutput {
                    content: "scheduled work finished".into(),
                    ..Default::default()
                })
            })
        }
    }

    #[tokio::test]
    async fn cron_receipt_reports_actual_output_for_new_and_joined_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, bot) = build_bot_engine_with_model(
            dir.path().into(),
            spawn_brain_mock().await,
            Model::new(Arc::new(CronTestCompleter)),
        )
        .await;
        let mut conversation = None;
        for prompt in ["scheduled first turn", "scheduled second turn"] {
            let mut meta = RequestMeta::default();
            meta.extra
                .insert(keys::SOURCE.into(), "cron-receipt-test".into());
            meta.extra.insert(keys::CRON_JOB_ID.into(), 1.into());
            if let Some(id) = conversation {
                meta.extra.insert(keys::CONVERSATION.into(), json!(id));
            }
            let ctx = engine
                .ctx_with(test_caller(), AndaBot::NAME, "", meta)
                .unwrap();
            let (submission, receiver) = crate::cron::AgentSubmission::new();
            ctx.base.set_state(submission.clone());
            let ack = ctx
                .agent_run(AgentInput::new(AndaBot::NAME.into(), prompt.into()))
                .await
                .unwrap();
            assert!(submission.was_claimed());
            assert!(ack.content.is_empty());
            let result = tokio::time::timeout(std::time::Duration::from_secs(3), receiver)
                .await
                .unwrap()
                .unwrap();
            assert!(result.error.is_none(), "{:?}", result.error);
            assert!(
                result
                    .result
                    .as_deref()
                    .is_some_and(|text| !text.is_empty())
            );
            assert_eq!(result.conversation_id, ack.conversation);
            conversation = result.conversation_id;
            assert_conversation_reaches_status(
                &bot,
                conversation.unwrap(),
                ConversationStatus::Idle,
            )
            .await;
        }
    }

    #[derive(Clone)]
    struct RecordingCompleter(Arc<parking_lot::Mutex<Vec<CompletionRequest>>>);

    impl anda_engine::model::CompletionFeaturesDyn for RecordingCompleter {
        fn model_name(&self) -> String {
            "recording".into()
        }
        fn completion(
            &self,
            req: CompletionRequest,
        ) -> anda_core::BoxPinFut<Result<AgentOutput, BoxError>> {
            self.0.lock().push(req.clone());
            // Echo the sent content into the history, as real adapters do.
            let mut content = req.content;
            if !req.prompt.is_empty() {
                content.insert(0, req.prompt.into());
            }
            let chat_history = vec![
                Message {
                    role: req.role.unwrap_or_else(|| "user".into()),
                    content,
                    ..Default::default()
                },
                Message {
                    role: "assistant".into(),
                    content: vec!["done".to_string().into()],
                    ..Default::default()
                },
            ];
            Box::pin(async {
                Ok(AgentOutput {
                    content: "done".into(),
                    chat_history,
                    ..Default::default()
                })
            })
        }
    }

    async fn first_request_after(
        requests: &parking_lot::Mutex<Vec<CompletionRequest>>,
        seen: usize,
    ) -> CompletionRequest {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if let Some(req) = requests.lock().get(seen).cloned() {
                    break req;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the session never sent the expected request")
    }

    fn png_attachment(bytes: &[u8]) -> Resource {
        let mut blob = vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n'];
        blob.extend_from_slice(bytes);
        Resource {
            name: "photo.png".to_string(),
            mime_type: Some("image/png".to_string()),
            blob: Some(ic_auth_types::ByteBufB64(blob)),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn mcp_events_prefer_used_eligible_tools_on_new_and_joined_requests() {
        use crate::engine::mcp::test_server;
        let dir = tempfile::tempdir().unwrap();
        let mut catalog: Vec<_> = ["a", "b", "c", "d", "e", "f", "z"]
            .map(test_server::read_only_tool)
            .into();
        let mut large = test_server::read_only_tool("a_large");
        large["inputSchema"]["properties"] =
            json!({"input":{"type":"string","description":"x".repeat(17 * 1024)}});
        catalog.push(large);
        let mut write = test_server::read_only_tool("write");
        write["annotations"]["readOnlyHint"] = false.into();
        catalog.push(write);
        let url = test_server::serve(Arc::new(RwLock::new(catalog))).await;
        tokio::fs::write(
            crate::config::McpSettings::file_path(dir.path()),
            json!({"mcpServers":{"mock":{"url":url,"startup":"eager"}}}).to_string(),
        )
        .await
        .unwrap();
        let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let (engine, bot) = build_bot_engine_with_model(
            dir.path().into(),
            spawn_brain_mock().await,
            Model::new(Arc::new(RecordingCompleter(requests.clone()))),
        )
        .await;
        let mut event = input_for_source("process events", "cli:events");
        let meta = event.meta.as_mut().unwrap();
        meta.extra.insert(keys::MCP_TRIGGER_ID.into(), 1.into());
        meta.extra
            .insert(keys::MCP_TRIGGER_SERVER_ID.into(), "mock".into());
        let bucket = bot.inner.conversations.tool_affinity_bucket(meta).unwrap();
        bot.inner
            .conversations
            .accumulate_tool_usage_for_bucket(
                Some(&bucket),
                ["mcp_mock_z", "mcp_mock_write"]
                    .map(|name| {
                        (
                            name.to_string(),
                            Usage {
                                requests: 1,
                                ..Default::default()
                            },
                        )
                    })
                    .into(),
                unix_ms(),
            )
            .await
            .unwrap();
        for (i, source) in ["cli:events", "cli:joined"].into_iter().enumerate() {
            if i == 1 {
                let start = engine
                    .agent_run(test_caller(), input_for_source("hello", source))
                    .await
                    .unwrap();
                assert_conversation_reaches_status(
                    &bot,
                    start.conversation.unwrap(),
                    ConversationStatus::Idle,
                )
                .await;
                event
                    .meta
                    .as_mut()
                    .unwrap()
                    .extra
                    .insert(keys::SOURCE.into(), source.into());
            }
            let seen = requests.lock().len();
            engine
                .agent_run(test_caller(), event.clone())
                .await
                .unwrap();
            let req = first_request_after(&requests, seen).await;
            let names: Vec<_> = req
                .tools
                .iter()
                .map(|def| def.name.as_str())
                .filter(|name| name.starts_with("mcp_mock_"))
                .collect();
            assert_eq!(names.len(), 6, "{names:?}");
            assert!(names.contains(&"mcp_mock_z"));
            assert!(!names.contains(&"mcp_mock_write"));
            assert!(!names.contains(&"mcp_mock_a_large"));
            assert!(req.instructions.contains("mcp_mock_a_large"));
        }
    }

    #[tokio::test]
    async fn image_reaches_a_vision_model_inline_but_not_the_saved_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let model = Model::new(Arc::new(RecordingCompleter(requests.clone())))
            .with_labels(vec!["image".to_string()]);
        let (engine, bot) =
            build_bot_engine_with_model(dir.path().into(), spawn_brain_mock().await, model.clone())
                .await;
        // Production shares one registry between the engine and the bot.
        bot.inner.models.set_model(model);

        let attachment = png_attachment(b"vision pixels");
        let encoded = attachment.blob.as_ref().unwrap().to_base64();
        let mut input = input_for_source("what is in this picture?", "cli:vision");
        input.resources = vec![attachment];
        let ack = engine.agent_run(test_caller(), input).await.unwrap();

        let req = first_request_after(&requests, 0).await;
        let reference = req.content[0]
            .clone()
            .any_into::<Resource>("Resource")
            .expect("the reference comes first");
        assert_eq!(reference.name, "photo.png");
        assert!(reference.blob.is_none());
        assert!(matches!(
            &req.content[1],
            ContentPart::InlineData { mime_type, .. } if mime_type == "image/png"
        ));

        let conversation_id = ack.conversation.unwrap();
        assert_conversation_reaches_status(&bot, conversation_id, ConversationStatus::Idle).await;
        let conversation = bot
            .inner
            .conversations
            .conversations
            .get_conversation(conversation_id)
            .await
            .unwrap();
        let saved = serde_json::to_string(&conversation.messages).unwrap();
        assert!(saved.contains("photo.png"), "{saved}");
        assert!(!saved.contains(&encoded), "{saved}");
        assert!(!saved.contains("InlineData"), "{saved}");
    }

    #[tokio::test]
    async fn attachment_mid_session_loads_its_inspection_tool() {
        let dir = tempfile::tempdir().unwrap();
        let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let (engine, bot) = build_bot_engine_with_model(
            dir.path().into(),
            spawn_brain_mock().await,
            Model::new(Arc::new(RecordingCompleter(requests.clone()))),
        )
        .await;

        let ack = engine
            .agent_run(test_caller(), input_for_source("hello", "cli:mid-session"))
            .await
            .unwrap();
        let first = first_request_after(&requests, 0).await;
        let offers_image_tool = |req: &CompletionRequest| {
            req.tools
                .iter()
                .any(|tool| tool.name == multimodal::IMAGE_UNDERSTANDING_AGENT_NAME)
        };
        assert!(!offers_image_tool(&first));
        assert_conversation_reaches_status(
            &bot,
            ack.conversation.unwrap(),
            ConversationStatus::Idle,
        )
        .await;

        let mut input = input_for_source("and this one?", "cli:mid-session");
        input.resources = vec![png_attachment(b"later pixels")];
        engine.agent_run(test_caller(), input).await.unwrap();

        let second = first_request_after(&requests, 1).await;
        assert!(offers_image_tool(&second));
        // A model without the `image` label gets the reference only.
        assert!(
            !second
                .content
                .iter()
                .any(|part| matches!(part, ContentPart::InlineData { .. }))
        );
    }

    #[tokio::test]
    async fn new_session_sends_attachment_references_and_loads_their_tools() {
        let dir = tempfile::tempdir().unwrap();
        let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let (engine, _bot) = build_bot_engine_with_model(
            dir.path().into(),
            spawn_brain_mock().await,
            Model::new(Arc::new(RecordingCompleter(requests.clone()))),
        )
        .await;

        let png = vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n'];
        let mut input = input_for_source("what is in this picture?", "cli:attachment");
        input.resources = vec![Resource {
            name: "photo.png".to_string(),
            mime_type: Some("image/png".to_string()),
            blob: Some(ic_auth_types::ByteBufB64(png)),
            ..Default::default()
        }];
        engine.agent_run(test_caller(), input).await.unwrap();

        let req = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if let Some(req) = requests.lock().first().cloned() {
                    break req;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the session never sent its first request");

        let names: Vec<_> = req.tools.iter().map(|tool| tool.name.clone()).collect();
        assert!(names.starts_with(&base_tools()), "{names:?}");
        assert!(names.contains(&multimodal::IMAGE_UNDERSTANDING_AGENT_NAME.to_owned()));
        assert!(!names.iter().any(|name| name == SHELL_SESSION_NAME));
        let references = req
            .content
            .iter()
            .cloned()
            .filter_map(|part| part.any_into::<Resource>("Resource").ok())
            .collect::<Vec<_>>();
        assert_eq!(references.len(), 1);
        assert!(references[0]._id > 0);
        assert_eq!(references[0].name, "photo.png");
        assert!(references[0].blob.is_none());
        assert!(
            !req.content
                .iter()
                .any(|part| matches!(part, ContentPart::InlineData { .. }))
        );
    }
}
