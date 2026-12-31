//! Active session state shared between the agent entry points, the session
//! runner, and background task hooks.

use anda_brain::types::InputContext;
use anda_core::{
    AgentOutput, BoxError, CompletionRequest, RequestMeta, Resource, StateFeatures, ToolOutput,
    Usage,
};
use anda_engine::{
    context::{AgentCtx, BaseCtx},
    extension::{
        shell::{CommandArgs, CommandOutput, CommandState, ExecArgs, ExecOutput, ShellTool},
        todo::TodoSession,
    },
    hook::{AgentHook, BackgroundHandle, BackgroundTaskControls, ToolHook},
};
use async_trait::async_trait;
use futures::future::join_all;
use ic_auth_types::Xid;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use crate::engine::{
    ActionSession, CompletionHook, goal, prompt::PromptCommand, system::system_runtime_prompt,
};
use crate::util::request_meta::{keys, request_meta_extra_as};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionLivePhase {
    #[default]
    Idle,
    Thinking,
    Working,
    WaitingApproval,
}

impl SessionLivePhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Thinking => "thinking",
            Self::Working => "working",
            Self::WaitingApproval => "waiting_approval",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct LiveActivityUpdate {
    pub phase: SessionLivePhase,
    pub title: Option<String>,
    pub detail: Option<String>,
    pub model: Option<String>,
    pub context_tokens: u64,
    pub context_window: u64,
    pub total_tokens: u64,
    pub now_ms: u64,
}

#[derive(Debug, Clone, Default)]
pub(super) struct SessionLiveActivity {
    pub phase: SessionLivePhase,
    pub title: Option<String>,
    pub detail: Option<String>,
    pub model: Option<String>,
    pub started_at_ms: u64,
    pub updated_at_ms: u64,
    pub context_tokens: u64,
    pub context_window: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SessionSummary {
    pub id: String,
    pub caller: String,
    pub workspace: String,
    pub source: String,
    pub conversation_id: u64,
    pub active_at: u64,
    pub idle_ms: u64,
    pub has_goal: bool,
    pub background_task_count: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SessionFormationContext {
    pub counterparty: Option<String>,
    pub agent: Option<String>,
    pub source: Option<String>,
    pub topic: Option<String>,
}

impl From<&InputContext> for SessionFormationContext {
    fn from(context: &InputContext) -> Self {
        Self {
            counterparty: context.counterparty.clone(),
            agent: context.agent.clone(),
            source: context.source.clone(),
            topic: context.topic.clone(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SessionState {
    #[serde(default)]
    pub memory_policy: super::memory_policy::MemoryPolicy,
    pub summary: SessionSummary,
    pub formation_context: Option<SessionFormationContext>,
    pub goal: Option<goal::GoalState>,
    pub background_tasks: HashMap<String, BackgroundTaskInfo>,
    pub submit_formation_at: u64,
}

pub(super) struct Session {
    pub(super) control: SessionControl,
    pub(super) background_controls: BackgroundTaskControls,
    pub(super) memory_policy: super::memory_policy::MemoryPolicy,
    pub(super) id: Xid,
    pub(super) caller: String,
    pub(super) workspace: String,
    pub(super) source_key: String,
    pub(super) conversation_id: Arc<AtomicU64>,
    pub(super) sender: tokio::sync::mpsc::Sender<ConversationInput>,
    pub(super) actions: ActionSession,
    // task_id -> BackgroundTaskInfo
    pub(super) background_tasks: Arc<RwLock<HashMap<String, BackgroundTaskInfo>>>,
    pub(super) background_progress_outputs: Arc<RwLock<HashMap<String, String>>>,
    pub(super) goal: Arc<RwLock<Option<goal::GoalState>>>,
    pub(super) request_meta: SessionRequestMeta,
    pub(super) completion_hooks: Arc<Vec<Arc<dyn CompletionHook>>>,
    pub(super) submit_formation_at: AtomicU64,
    // Unix ms before which formation submissions are skipped (set on failure).
    pub(super) formation_backoff_until: AtomicU64,
    // Unix ms before which goal supervisor checks are skipped (set on failure).
    pub(super) goal_check_backoff_until: AtomicU64,
    pub(super) active_at: Arc<AtomicU64>,
    pub(super) finish_when_idle: AtomicBool,
    pub(super) idle_wake: tokio::sync::Notify,
    // Mirrors CompletionRunner::is_idle of this session's runner; the runner
    // is owned by the session task, so the idle monitor reads this flag.
    pub(super) runner_idle: AtomicBool,
    pub(super) live_activity: Arc<RwLock<SessionLiveActivity>>,
    pub(super) formation_context: Option<InputContext>,
}

#[derive(Clone, Default)]
pub(super) struct SessionControl {
    pending: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
}

impl SessionControl {
    pub(super) fn request(&self) {
        self.pending.store(true, Ordering::SeqCst);
        self.notify.notify_one();
    }

    pub(super) fn is_pending(&self) -> bool {
        self.pending.load(Ordering::SeqCst)
    }

    pub(super) fn reset(&self) {
        self.pending.store(false, Ordering::SeqCst);
    }

    pub(super) async fn interrupted(&self) {
        loop {
            let notified = self.notify.notified();
            if self.pending.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }
}

/// Whom a turn works for, and so whose permissions it has.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Party {
    #[default]
    Owner,
    /// One external IM sender (`0` when unattributed).
    External(u64),
    /// The runs of one cron job.
    CronJob(u64),
    /// The runs of one MCP event automation.
    McpTrigger(u64),
}

impl Party {
    pub(crate) fn is_external(self) -> bool {
        matches!(self, Self::External(_))
    }

    fn of(meta: &RequestMeta) -> Self {
        if request_meta_extra_as::<bool>(meta, keys::EXTERNAL_USER).unwrap_or(false) {
            Self::External(external_party_id(meta))
        } else if let Some(id) = request_meta_extra_as(meta, keys::MCP_TRIGGER_ID) {
            Self::McpTrigger(id)
        } else if let Some(id) = request_meta_extra_as(meta, keys::CRON_JOB_ID) {
            Self::CronJob(id)
        } else {
            Self::Owner
        }
    }
}

fn external_party_id(meta: &RequestMeta) -> u64 {
    let has_sender = meta
        .user
        .as_deref()
        .is_some_and(|user| !user.trim().is_empty());
    let has_route = [keys::SOURCE, keys::REPLY_TARGET, keys::THREAD]
        .into_iter()
        .any(|key| {
            request_meta_extra_as::<String>(meta, key).is_some_and(|value| !value.trim().is_empty())
        });
    if !has_sender && !has_route {
        return 0;
    }
    use sha2::{Digest, Sha256};
    let scoped = super::meta::scoped_external_user_name_from_meta(meta);
    let digest = Sha256::digest(scoped.as_bytes());
    let id = u64::from_le_bytes(digest[..8].try_into().expect("8-byte slice"));
    if id == 0 { 1 } else { id }
}

fn strip_non_owner_scope(meta: &RequestMeta) -> RequestMeta {
    let mut base = meta.clone();
    if Party::of(meta).is_external() {
        base.user = None;
    }
    for key in [
        keys::EXTERNAL_USER,
        keys::APPROVAL_MODE,
        keys::CRON_JOB_ID,
        keys::CRON_RUN_ID,
        keys::CRON_JOB_NAME,
        keys::CRON_JOB_KIND,
        keys::MCP_TRIGGER_ID,
        keys::MCP_TRIGGER_RUN_ID,
        keys::MCP_TRIGGER_NAME,
        keys::MCP_TRIGGER_SERVER_ID,
    ] {
        base.extra.remove(key);
    }
    base
}

/// The request metadata a turn runs with.
#[derive(Clone, Debug, Default)]
pub(crate) struct RunScope {
    pub(super) meta: RequestMeta,
    pub(super) cron_workspace: Option<crate::cron::CronWorkspaceGrant>,
}

/// The party of work that recorded its scope. Work without one is the owner's.
pub(crate) fn scope_party(scope: Option<&RunScope>) -> Party {
    scope.map_or(Party::Owner, |scope| Party::of(&scope.meta))
}

/// Metadata of the request a session is serving, shared with its tool calls
/// and nested agents.
#[derive(Clone)]
pub struct SessionRequestMeta {
    base: Arc<RwLock<RunScope>>,
    /// The scope of an external IM user, a cron job or an MCP event automation
    /// while its turn runs. The owner's stays in `base` and applies again when
    /// that turn ends.
    turn: Arc<RwLock<Option<RunScope>>>,
    /// Counts the changes made through [`Self::set_approval_mode`], and wakes
    /// waiting approvals whenever the mode changes.
    approval_changes: tokio::sync::watch::Sender<u64>,
}

impl SessionRequestMeta {
    pub fn new(meta: RequestMeta) -> Self {
        if Party::of(&meta) == Party::Owner {
            Self::with_scope(RunScope {
                meta,
                cron_workspace: None,
            })
        } else {
            let base = RunScope {
                meta: strip_non_owner_scope(&meta),
                cron_workspace: None,
            };
            Self {
                base: Arc::new(RwLock::new(base)),
                turn: Arc::new(RwLock::new(Some(RunScope {
                    meta,
                    cron_workspace: None,
                }))),
                approval_changes: tokio::sync::watch::channel(0).0,
            }
        }
    }

    fn with_scope(scope: RunScope) -> Self {
        Self {
            base: Arc::new(RwLock::new(scope)),
            turn: Default::default(),
            approval_changes: tokio::sync::watch::channel(0).0,
        }
    }

    fn scope(&self) -> RunScope {
        if let Some(turn) = self.turn.read().as_ref() {
            return turn.clone();
        }
        self.base.read().clone()
    }

    pub fn get(&self) -> RequestMeta {
        self.scope().meta
    }

    pub(crate) fn party(&self) -> Party {
        scope_party(Some(&self.scope()))
    }

    pub(super) fn is_external_user(&self) -> bool {
        self.party().is_external()
    }

    /// What work started now has to run with when it goes on in a later turn,
    /// or `None` for the owner's, which follows the owner's latest request.
    pub(crate) fn run_scope(&self) -> Option<RunScope> {
        Some(self.scope()).filter(|scope| scope_party(Some(scope)) != Party::Owner)
    }

    pub(super) fn begin_turn(&self, scope: RunScope) {
        *self.turn.write() = Some(scope);
    }

    pub(super) fn end_turn(&self) {
        *self.turn.write() = None;
    }

    /// The handle for a nested agent started now. The agent keeps the
    /// permissions of the turn that started it, which it can outlive.
    fn for_nested_agent(&self) -> Self {
        match self.run_scope() {
            Some(scope) => Self::with_scope(scope),
            None => Self {
                turn: Default::default(),
                ..self.clone()
            },
        }
    }

    pub(crate) fn set_approval_mode(&self, mode: crate::engine::action::ApprovalMode) {
        let value: Value = mode.as_str().into();
        let previous = self
            .base
            .write()
            .meta
            .extra
            .insert(keys::APPROVAL_MODE.into(), value.clone());
        self.approval_changes.send_if_modified(|revision| {
            *revision += 1;
            previous.as_ref() != Some(&value)
        });
    }

    pub(super) fn approval_revision(&self) -> u64 {
        *self.approval_changes.borrow()
    }

    pub(crate) fn approval_mode_updates(&self) -> tokio::sync::watch::Receiver<u64> {
        self.approval_changes.subscribe()
    }

    pub(super) fn set_conversation(&self, conversation: u64) {
        let mut turn = self.turn.write();
        for scope in std::iter::once(&mut *self.base.write()).chain(turn.as_mut()) {
            scope
                .meta
                .extra
                .insert(keys::CONVERSATION.into(), conversation.into());
        }
    }

    pub(crate) fn cron_workspace(&self) -> Option<crate::cron::CronWorkspaceGrant> {
        self.scope().cron_workspace
    }

    pub(crate) fn set_cron_workspace(&self, grant: Option<crate::cron::CronWorkspaceGrant>) {
        if let Some(turn) = self.turn.write().as_mut() {
            turn.cron_workspace = grant;
        } else {
            self.base.write().cron_workspace = grant;
        }
    }

    pub(super) fn set(&self, meta: RequestMeta) {
        if Party::of(&meta) != Party::Owner {
            let mut base = strip_non_owner_scope(&meta);
            if let Some(mode) = self
                .base
                .read()
                .meta
                .extra
                .get(keys::APPROVAL_MODE)
                .cloned()
            {
                base.extra.insert(keys::APPROVAL_MODE.into(), mode);
            }
            self.base.write().meta = base;
            *self.turn.write() = Some(RunScope {
                meta,
                cron_workspace: None,
            });
            return;
        }
        *self.turn.write() = None;
        let changed = {
            let current = &mut self.base.write().meta;
            let key = keys::APPROVAL_MODE;
            let changed = current.extra.get(key) != meta.extra.get(key);
            *current = meta;
            changed
        };
        if changed {
            self.approval_changes.send_modify(|_| ());
        }
    }
}

fn subagent_background_output_key(session_id: &str) -> String {
    format!("subagent:{session_id}")
}

fn shell_background_output_key(task_id: &str) -> String {
    format!("shell:{task_id}")
}

fn subagent_final_output_prompt(
    session_id: &str,
    output: &AgentOutput,
    last_progress_content: Option<&str>,
) -> String {
    let message = if !output.content.is_empty() {
        if last_progress_content == Some(output.content.as_str()) {
            format!(
                "Subagent session {session_id} completed; final output is unchanged from the latest intermediate output."
            )
        } else {
            format!(
                "Subagent session {session_id} final output:\n\n{}",
                output.content
            )
        }
    } else if let Some(failed_reason) = output.failed_reason.as_ref() {
        format!(
            "Subagent session {session_id} failed with reason: {:?}",
            failed_reason
        )
    } else {
        format!("Subagent session {session_id} completed")
    };

    system_runtime_prompt("subagent final output", message)
}

fn background_shell_output_json(output: &ExecOutput) -> String {
    serde_json::to_string(output).unwrap_or_default()
}

fn background_shell_end_prompt(
    task_id: &str,
    output_json: &str,
    last_progress_output: Option<&str>,
) -> String {
    let message = if last_progress_output == Some(output_json) {
        format!(
            "Background task {task_id} completed; final output is unchanged from the latest intermediate output."
        )
    } else {
        format!("Background task {task_id} completed:\n\n{output_json}")
    };

    system_runtime_prompt("background shell", message)
}

fn run_scope(ctx: &BaseCtx) -> Option<RunScope> {
    ctx.get_state::<SessionRequestMeta>()?.run_scope()
}

impl Session {
    pub(super) fn bind_cron_receipt(&self, receipt: &mut crate::cron::AgentReceipt) {
        let sender = self.sender.clone();
        let control = self.control.clone();
        receipt.on_cancel(async move {
            control.request();
            let _ = sender
                .send(ConversationInput {
                    command: PromptCommand::Cancel {
                        reason: "Cron scheduler stopped".into(),
                    },
                    ..Default::default()
                })
                .await;
        });
    }

    async fn record_agent_artifacts(ctx: &AgentCtx, output: &mut AgentOutput) {
        if let Some(artifacts) = ctx
            .base
            .get_state::<crate::engine::resources::SessionArtifacts>()
            && let Err(error) = artifacts.record(ctx.caller(), &mut output.artifacts).await
        {
            output
                .content
                .push_str(&format!("\nFailed to save background artifacts: {error}"));
        }
    }
    // A live session is idle when its completion runner has no pending work
    // and no background tasks are running.
    pub(super) fn is_idle(&self) -> bool {
        self.runner_idle.load(Ordering::SeqCst)
            && !self.has_pending_inputs()
            && !self.has_running_background_tasks()
    }

    pub(super) fn has_running_background_tasks(&self) -> bool {
        self.background_tasks
            .read()
            .values()
            .any(|task| !task.stopped)
    }

    /// Whether background work that `party` started is still running.
    pub(super) fn has_background_task_of(&self, party: Party) -> bool {
        self.background_tasks
            .read()
            .values()
            .any(|task| !task.stopped && scope_party(task.scope.as_ref()) == party)
    }

    /// The scope a background task was started with. Its results go on with it.
    fn background_scope(&self, task_id: &str) -> Option<RunScope> {
        self.background_tasks.read().get(task_id)?.scope.clone()
    }

    // Final background output must be consumed before scheduled work is complete.
    pub(super) fn has_pending_inputs(&self) -> bool {
        self.sender.capacity() != self.sender.max_capacity()
    }

    fn running_background_task_count(&self) -> usize {
        self.background_tasks
            .read()
            .values()
            .filter(|task| !task.stopped)
            .count()
    }

    fn is_background_task_stopped(&self, task_id: &str) -> bool {
        self.background_tasks
            .read()
            .get(task_id)
            .is_some_and(|task| task.stopped)
    }

    pub(super) fn stop_background_tasks(&self) {
        self.stop_background_tasks_for(None);
    }

    /// A model failure ends only the failing party's work. Explicit session
    /// stops still cancel everything.
    pub(super) fn stop_failed_turn(&self, party: Party) {
        self.goal.write().take_if(|goal| goal.party() == party);
        self.stop_background_tasks_for(Some(party));
    }

    fn stop_background_tasks_for(&self, party: Option<Party>) {
        let mut progress_outputs = self.background_progress_outputs.write();
        for (task_id, task) in self.background_tasks.write().iter_mut() {
            if party.is_some_and(|party| scope_party(task.scope.as_ref()) != party) {
                continue;
            }
            task.stopped = true;
            progress_outputs.remove(&subagent_background_output_key(task_id));
            progress_outputs.remove(&shell_background_output_key(task_id));
            if let Some(handle) = self.background_controls.get(task_id) {
                handle.stop();
            }
        }
    }

    /// Keeps the artifacts of a subagent session's cumulative list that were
    /// not forwarded yet, and marks the whole list as forwarded.
    fn unreported_agent_artifacts(
        &self,
        session_id: &str,
        artifacts: Vec<Resource>,
    ) -> Vec<Resource> {
        let mut tasks = self.background_tasks.write();
        let Some(task) = tasks.get_mut(session_id) else {
            return artifacts;
        };
        let total = artifacts.len();
        let fresh = artifacts
            .into_iter()
            .skip(task.reported_artifacts)
            .collect();
        task.reported_artifacts = task.reported_artifacts.max(total);
        fresh
    }

    fn set_turn_result_delivered(&self, session_id: &str, delivered: bool) {
        if let Some(task) = self.background_tasks.write().get_mut(session_id) {
            task.turn_result_delivered = delivered;
        }
    }

    fn background_agent_usage(&self, task_id: &str, current: &Usage, ended: bool) -> Option<Usage> {
        let mut tasks = self.background_tasks.write();
        let task = tasks.get_mut(task_id)?;
        if task.stopped {
            if ended {
                tasks.remove(task_id);
            }
            return None;
        }
        let previous = &mut task.reported_usage;
        let delta = Usage {
            input_tokens: current.input_tokens.saturating_sub(previous.input_tokens),
            output_tokens: current.output_tokens.saturating_sub(previous.output_tokens),
            cached_tokens: current.cached_tokens.saturating_sub(previous.cached_tokens),
            requests: current.requests.saturating_sub(previous.requests),
        };
        previous.accumulate(&delta);
        Some(delta)
    }

    pub(super) fn set_live_state(&self, update: LiveActivityUpdate) -> bool {
        let mut live = self.live_activity.write();
        let changed = live.phase != update.phase
            || live.detail != update.detail
            || live.model != update.model;
        if update.phase == SessionLivePhase::Idle {
            live.phase = SessionLivePhase::Idle;
            live.detail = None;
            live.started_at_ms = 0;
        } else {
            if live.started_at_ms == 0 {
                live.started_at_ms = update.now_ms;
            }
            live.phase = update.phase;
            if update.detail.is_some() {
                live.detail = update.detail;
            } else if update.phase == SessionLivePhase::Thinking {
                live.detail = None;
            }
        }
        if update.title.is_some() {
            live.title = update.title;
        }
        if update.model.is_some() {
            live.model = update.model;
        }
        if update.context_tokens > 0 || update.context_window > 0 {
            live.context_tokens = update.context_tokens;
            live.context_window = update.context_window;
        }
        if update.total_tokens > 0 {
            live.total_tokens = update.total_tokens;
        }
        live.updated_at_ms = update.now_ms;
        changed
    }

    pub(super) fn set_live_idle(&self, now_ms: u64) -> bool {
        let mut live = self.live_activity.write();
        let changed = live.phase != SessionLivePhase::Idle;
        live.phase = SessionLivePhase::Idle;
        live.detail = None;
        live.started_at_ms = 0;
        live.updated_at_ms = now_ms;
        changed
    }

    pub(super) fn set_live_detail(
        &self,
        phase: Option<SessionLivePhase>,
        detail: Option<String>,
        now_ms: u64,
    ) -> bool {
        let mut live = self.live_activity.write();
        let next_phase = phase.unwrap_or(live.phase);
        let changed = live.phase != next_phase || live.detail != detail;
        if next_phase != SessionLivePhase::Idle && live.started_at_ms == 0 {
            live.started_at_ms = now_ms;
        }
        live.phase = next_phase;
        live.detail = detail;
        live.updated_at_ms = now_ms;
        changed
    }

    pub(super) fn live_snapshot(
        &self,
        now_ms: u64,
    ) -> Option<crate::engine::app_protocol::LiveSessionSnapshot> {
        let bg_count = self.running_background_task_count() as u64;
        let is_idle = self.is_idle();
        let pending_actions = self.actions.pending_snapshots();
        let live = self.live_activity.read().clone();
        let effective_phase = if !pending_actions.is_empty() {
            SessionLivePhase::WaitingApproval
        } else if live.phase != SessionLivePhase::Idle {
            live.phase
        } else if !is_idle {
            if bg_count > 0 {
                SessionLivePhase::Working
            } else {
                SessionLivePhase::Thinking
            }
        } else {
            return None;
        };
        let active_at = self
            .active_at
            .load(Ordering::SeqCst)
            .max(live.updated_at_ms);
        let started_at = if live.started_at_ms > 0 {
            live.started_at_ms
        } else if active_at > 0 {
            active_at
        } else {
            now_ms
        };
        let fallback_detail = if let Some(first_action) = pending_actions.first() {
            Some(first_action.title.clone())
        } else if live.detail.is_some() {
            live.detail
        } else if bg_count > 0 {
            self.background_tasks
                .read()
                .values()
                .find(|task| !task.stopped)
                .map(|task| {
                    task.tool_name
                        .clone()
                        .unwrap_or_else(|| task.agent_name.clone())
                })
        } else {
            None
        };
        let title = live
            .title
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| self.source_key.clone());
        Some(crate::engine::app_protocol::LiveSessionSnapshot {
            session_id: self.id.to_string(),
            source: self.source_key.clone(),
            conversation_id: self.conversation_id.load(Ordering::SeqCst),
            title,
            phase: effective_phase.as_str().to_string(),
            detail: fallback_detail,
            model: live.model,
            started_at_ms: started_at,
            active_at_ms: active_at,
            context_tokens: live.context_tokens,
            context_window: live.context_window,
            total_tokens: live.total_tokens,
            has_goal: self.goal.read().is_some(),
            background_task_count: bg_count,
            pending_actions,
        })
    }

    pub(super) fn summary(&self, now_ms: u64) -> SessionSummary {
        let active_at = self.active_at.load(Ordering::SeqCst);
        SessionSummary {
            id: self.id.to_string(),
            caller: self.caller.clone(),
            workspace: self.workspace.clone(),
            source: self.source_key.clone(),
            conversation_id: self.conversation_id.load(Ordering::SeqCst),
            active_at,
            idle_ms: now_ms.saturating_sub(active_at),
            has_goal: self.goal.read().is_some(),
            background_task_count: self.running_background_task_count() as u64,
        }
    }

    pub(super) fn state(&self, now_ms: u64) -> SessionState {
        SessionState {
            memory_policy: self.memory_policy.clone(),
            summary: self.summary(now_ms),
            formation_context: self
                .formation_context
                .as_ref()
                .map(SessionFormationContext::from),
            goal: self.goal.read().clone(),
            background_tasks: self.background_tasks.read().clone(),
            submit_formation_at: self.submit_formation_at.load(Ordering::SeqCst),
        }
    }
}

#[async_trait]
impl CompletionHook for Session {
    async fn on_completion(&self, _ctx: &AgentCtx, _output: &AgentOutput) {
        join_all(
            self.completion_hooks
                .iter()
                .map(|hook| hook.on_completion(_ctx, _output)),
        )
        .await;
    }
}

#[async_trait]
impl AgentHook for Session {
    async fn after_agent_run(
        &self,
        ctx: &AgentCtx,
        mut output: AgentOutput,
    ) -> Result<AgentOutput, BoxError> {
        if let Some(artifacts) = ctx
            .base
            .get_state::<crate::engine::resources::SessionArtifacts>()
        {
            artifacts
                .record(ctx.caller(), &mut output.artifacts)
                .await?;
        }
        Ok(output)
    }
    async fn before_agent_run(
        &self,
        ctx: &AgentCtx,
        prompt: String,
        resources: Vec<Resource>,
    ) -> Result<(String, Vec<Resource>), BoxError> {
        // The goal supervisor only judges this conversation and has no tools.
        if !self.memory_policy.may_write() && !goal::is_supervisor_run(ctx) {
            return Err("Nested agents are unavailable in restricted memory mode.".into());
        }
        // A nested agent keeps its own task list. The session's holds the plan
        // the user follows, which the agent's compaction would otherwise hand
        // back to it as its own tasks.
        ctx.base.set_state(TodoSession::new());
        if let Some(meta) = ctx.base.get_state::<SessionRequestMeta>() {
            ctx.base.set_state(meta.for_nested_agent());
        }
        Ok((prompt, resources))
    }
    async fn on_background_start(
        &self,
        ctx: &AgentCtx,
        handle: BackgroundHandle,
        _req: &CompletionRequest,
    ) {
        let session_id = handle.task_id();
        self.background_tasks.write().insert(
            session_id.to_string(),
            BackgroundTaskInfo {
                agent_name: ctx.base.agent.clone(),
                scope: run_scope(&ctx.base),
                tool_name: None,
                progress_message: None,
                stopped: false,
                ..Default::default()
            },
        );
        self.background_progress_outputs
            .write()
            .remove(&subagent_background_output_key(session_id));
        self.background_controls.register(handle);
    }

    async fn on_background_progress(
        &self,
        ctx: &AgentCtx,
        session_id: String,
        mut output: AgentOutput,
    ) {
        if self.is_background_task_stopped(&session_id) {
            return;
        }
        // A new step belongs to an open turn; an interrupted one carries the
        // session's cumulative artifacts.
        self.set_turn_result_delivered(&session_id, false);
        output.artifacts =
            self.unreported_agent_artifacts(&session_id, std::mem::take(&mut output.artifacts));
        Self::record_agent_artifacts(ctx, &mut output).await;
        let prompt = if !output.content.is_empty() {
            self.background_progress_outputs.write().insert(
                subagent_background_output_key(&session_id),
                output.content.clone(),
            );
            system_runtime_prompt(
                "subagent progress",
                format!(
                    "Subagent session {session_id} intermediate output:\n\n{}",
                    output.content
                ),
            )
        } else if let Some(failed_reason) = output.failed_reason {
            system_runtime_prompt(
                "subagent progress",
                format!(
                    "Subagent session {session_id} failed with reason: {:?}",
                    failed_reason
                ),
            )
        } else {
            return;
        };
        let Some(usage) = self.background_agent_usage(&session_id, &output.usage, false) else {
            return;
        };
        self.sender
            .send(ConversationInput {
                scope: self.background_scope(&session_id),
                command: PromptCommand::Plain { prompt },
                resources: output.artifacts,
                usage,
                ..Default::default()
            })
            .await
            .ok();
    }

    /// A completed work turn: its result was the latest progress output, so
    /// this only tells the main agent the session is idle and forwards the
    /// artifacts the turn produced.
    async fn on_background_turn_end(
        &self,
        ctx: &AgentCtx,
        session_id: String,
        _turn: u64,
        mut output: AgentOutput,
    ) {
        if self.is_background_task_stopped(&session_id) {
            return;
        }
        output.artifacts =
            self.unreported_agent_artifacts(&session_id, std::mem::take(&mut output.artifacts));
        let Some(usage) = self.background_agent_usage(&session_id, &output.usage, false) else {
            return;
        };
        self.set_turn_result_delivered(&session_id, true);
        Self::record_agent_artifacts(ctx, &mut output).await;
        self.sender
            .send(ConversationInput {
                scope: self.background_scope(&session_id),
                command: PromptCommand::Plain {
                    prompt: system_runtime_prompt(
                        "subagent turn completed",
                        format!(
                            "Subagent session {session_id} completed its turn: its latest intermediate output is the turn result, and the session is idle for follow-up work."
                        ),
                    ),
                },
                resources: output.artifacts,
                usage,
                ..Default::default()
            })
            .await
            .ok();
    }

    async fn on_background_end(&self, ctx: &AgentCtx, session_id: String, mut output: AgentOutput) {
        self.background_controls.finish(&session_id);
        output.artifacts =
            self.unreported_agent_artifacts(&session_id, std::mem::take(&mut output.artifacts));
        let turn_result_delivered = self
            .background_tasks
            .read()
            .get(&session_id)
            .is_some_and(|task| task.turn_result_delivered);
        let usage = self.background_agent_usage(&session_id, &output.usage, true);
        let last_progress_content = self
            .background_progress_outputs
            .write()
            .remove(&subagent_background_output_key(&session_id));
        let Some(usage) = usage else {
            return;
        };
        // Closing an idle session whose completed turn was already reported
        // brings nothing new.
        if turn_result_delivered
            && output.failed_reason.is_none()
            && output.artifacts.is_empty()
            && usage.input_tokens == 0
            && usage.output_tokens == 0
            && usage.requests == 0
        {
            self.background_tasks.write().remove(&session_id);
            // No final input will wake the runner to finish the conversation.
            self.idle_wake.notify_one();
            return;
        }
        Self::record_agent_artifacts(ctx, &mut output).await;

        let prompt =
            subagent_final_output_prompt(&session_id, &output, last_progress_content.as_deref());
        self.sender
            .send(ConversationInput {
                scope: self.background_scope(&session_id),
                command: PromptCommand::Plain { prompt },
                resources: output.artifacts,
                usage,
                ..Default::default()
            })
            .await
            .ok();
        self.background_tasks.write().remove(&session_id);
    }
}

/// The approval gate for `shell`: it sees every argument, including `cwd`.
#[async_trait]
impl ToolHook<CommandArgs, CommandOutput> for Session {
    async fn before_tool_call(
        &self,
        ctx: &BaseCtx,
        args: CommandArgs,
    ) -> Result<CommandArgs, BoxError> {
        self.actions.request_shell_approval(ctx, args).await
    }

    async fn after_tool_call(
        &self,
        ctx: &BaseCtx,
        output: ToolOutput<CommandOutput>,
    ) -> Result<ToolOutput<CommandOutput>, BoxError> {
        if output.output.state == CommandState::Running || output.output.omitted_bytes > 0 {
            super::catalog::activate_shell_session(ctx);
        }
        Ok(output)
    }
}

/// The engine reports shell commands still running after the foreground wait
/// through the legacy hook's background events.
#[async_trait]
impl ToolHook<ExecArgs, ExecOutput> for Session {
    async fn on_background_start(&self, ctx: &BaseCtx, handle: BackgroundHandle, _args: &ExecArgs) {
        let task_id = handle.task_id();
        self.background_tasks.write().insert(
            task_id.to_string(),
            BackgroundTaskInfo {
                agent_name: ctx.agent.clone(),
                scope: run_scope(ctx),
                tool_name: Some(ShellTool::NAME.to_string()),
                progress_message: None,
                stopped: false,
                ..Default::default()
            },
        );
        self.background_progress_outputs
            .write()
            .remove(&shell_background_output_key(task_id));
        self.background_controls.register(handle);
    }

    async fn on_background_progress(
        &self,
        _ctx: &BaseCtx,
        task_id: String,
        output: ToolOutput<ExecOutput>,
    ) {
        if self.is_background_task_stopped(&task_id) {
            return;
        }

        let output_json = background_shell_output_json(&output.output);
        self.background_progress_outputs
            .write()
            .insert(shell_background_output_key(&task_id), output_json.clone());
        self.sender
            .send(ConversationInput {
                scope: self.background_scope(&task_id),
                command: PromptCommand::Plain {
                    prompt: system_runtime_prompt(
                        "background shell",
                        format!(
                            "Background task {task_id} intermediate output:\n\n{}",
                            output_json
                        ),
                    ),
                },
                usage: output.usage,
                resources: output.artifacts,
                ..Default::default()
            })
            .await
            .ok();
    }

    async fn on_background_end(
        &self,
        _ctx: &BaseCtx,
        task_id: String,
        output: ToolOutput<ExecOutput>,
    ) {
        self.background_controls.finish(&task_id);
        let stopped = self
            .background_tasks
            .read()
            .get(&task_id)
            .is_some_and(|task| task.stopped);
        let output_json = background_shell_output_json(&output.output);
        let last_progress_output = self
            .background_progress_outputs
            .write()
            .remove(&shell_background_output_key(&task_id));
        if stopped {
            self.background_tasks.write().remove(&task_id);
            return;
        }

        let prompt =
            background_shell_end_prompt(&task_id, &output_json, last_progress_output.as_deref());
        self.sender
            .send(ConversationInput {
                scope: self.background_scope(&task_id),
                command: PromptCommand::Plain { prompt },
                usage: output.usage,
                resources: output.artifacts,
                ..Default::default()
            })
            .await
            .ok();
        self.background_tasks.write().remove(&task_id);
    }
}

#[derive(Debug, Default, Deserialize, Serialize, Clone)]
pub struct BackgroundTaskInfo {
    pub agent_name: String,
    pub tool_name: Option<String>,
    pub progress_message: Option<String>,
    #[serde(default)]
    pub stopped: bool,
    #[serde(default)]
    pub reported_usage: Usage,
    /// How many artifacts of a subagent session were already forwarded: its
    /// idle snapshots and closing output repeat every artifact it produced.
    #[serde(skip)]
    pub reported_artifacts: usize,
    /// Whether the subagent session's current turn was reported as completed.
    #[serde(skip)]
    pub turn_result_delivered: bool,
    /// [`SessionRequestMeta::run_scope`] when the task started.
    #[serde(skip)]
    pub(super) scope: Option<RunScope>,
}

#[derive(Default)]
pub(super) struct ConversationInput {
    pub(super) cron_receipt: Option<crate::cron::AgentReceipt>,
    /// What a request came with, or what a background task was started with.
    pub(super) scope: Option<RunScope>,
    /// [`SessionRequestMeta::approval_revision`] when the request was sent.
    pub(super) approval_revision: u64,
    pub(super) command: PromptCommand,
    pub(super) resources: Vec<Resource>,
    pub(super) extra: Map<String, Value>,
    pub(super) usage: Usage,
    /// A request from the caller, as opposed to a background result.
    pub(super) new_request: bool,
}

impl ConversationInput {
    /// Whether this is new work from the caller. A keepalive is not.
    pub(super) fn is_request(&self) -> bool {
        self.new_request
            && !matches!(
                self.command,
                PromptCommand::Ping | PromptCommand::Invalid { .. }
            )
    }

    pub(crate) fn party(&self) -> Party {
        scope_party(self.scope.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{ActionEvent, ActionRuntime};

    fn test_action_session(
        caller: &str,
        session_id: &Xid,
        conversation_id: Arc<AtomicU64>,
    ) -> ActionSession {
        let (action_sender, _action_rx) = tokio::sync::mpsc::channel::<ActionEvent>(1);
        ActionSession::new(
            Arc::new(ActionRuntime::new()),
            action_sender,
            caller.to_string(),
            session_id.to_string(),
            conversation_id,
            Arc::new(anda_engine::model::Models::default()),
            std::env::temp_dir(),
        )
    }

    #[test]
    fn session_is_idle_requires_idle_runner_and_no_background_tasks() {
        let (sender, _rx) = tokio::sync::mpsc::channel(1);
        let session_id = Xid::new();
        let conversation_id = Arc::new(AtomicU64::new(1));
        let session = Session {
            control: Default::default(),
            background_controls: Default::default(),
            memory_policy: Default::default(),
            id: session_id,
            caller: "caller".to_string(),
            workspace: "/tmp".to_string(),
            source_key: "test".to_string(),
            conversation_id: conversation_id.clone(),
            sender,
            actions: test_action_session("caller", &session_id, conversation_id),
            background_tasks: Arc::new(RwLock::new(HashMap::new())),
            background_progress_outputs: Arc::new(RwLock::new(HashMap::new())),
            goal: Arc::new(RwLock::new(None)),
            request_meta: SessionRequestMeta::new(RequestMeta::default()),
            completion_hooks: Arc::new(Vec::new()),
            submit_formation_at: AtomicU64::new(0),
            formation_backoff_until: AtomicU64::new(0),
            goal_check_backoff_until: AtomicU64::new(0),
            active_at: Arc::new(AtomicU64::new(0)),
            finish_when_idle: AtomicBool::new(false),
            idle_wake: tokio::sync::Notify::new(),
            runner_idle: AtomicBool::new(false),
            live_activity: Default::default(),
            formation_context: None,
        };

        // A fresh session is busy: its runner is about to process a prompt.
        assert!(!session.is_idle());

        session.runner_idle.store(true, Ordering::SeqCst);
        assert!(session.is_idle());

        session
            .background_tasks
            .write()
            .insert("task-1".to_string(), BackgroundTaskInfo::default());
        assert!(!session.is_idle());

        session.background_progress_outputs.write().insert(
            shell_background_output_key("task-1"),
            "old output".to_string(),
        );
        session.stop_background_tasks();

        assert!(session.is_idle());
        assert_eq!(session.summary(0).background_task_count, 0);
        assert!(
            !session
                .background_progress_outputs
                .read()
                .contains_key(&shell_background_output_key("task-1"))
        );
    }

    #[test]
    fn subagent_final_output_prompt_omits_duplicate_progress_content() {
        let output = AgentOutput {
            content: "same final body".to_string(),
            ..Default::default()
        };

        let prompt = subagent_final_output_prompt("session-1", &output, Some("same final body"));

        assert!(prompt.contains("Subagent session session-1 completed"));
        assert!(prompt.contains("unchanged from the latest intermediate output"));
        assert!(!prompt.contains("same final body"));
    }

    #[test]
    fn subagent_final_output_prompt_keeps_new_final_content() {
        let output = AgentOutput {
            content: "new final body".to_string(),
            ..Default::default()
        };

        let prompt = subagent_final_output_prompt("session-1", &output, Some("old body"));

        assert!(prompt.contains("Subagent session session-1 final output"));
        assert!(prompt.contains("new final body"));
    }

    #[test]
    fn background_shell_end_prompt_omits_duplicate_progress_output() {
        let output_json = r#"{"stdout":"same final body"}"#;

        let prompt = background_shell_end_prompt("task-1", output_json, Some(output_json));

        assert!(prompt.contains("Background task task-1 completed"));
        assert!(prompt.contains("unchanged from the latest intermediate output"));
        assert!(!prompt.contains("same final body"));
    }

    #[test]
    fn background_shell_end_prompt_keeps_new_final_output() {
        let output_json = r#"{"stdout":"new final body"}"#;

        let prompt = background_shell_end_prompt("task-1", output_json, Some(r#"{"stdout":""}"#));

        assert!(prompt.contains("Background task task-1 completed"));
        assert!(prompt.contains("new final body"));
    }

    fn test_session() -> (Session, tokio::sync::mpsc::Receiver<ConversationInput>) {
        let (sender, rx) = tokio::sync::mpsc::channel(8);
        let session_id = Xid::new();
        let conversation_id = Arc::new(AtomicU64::new(3));
        let session = Session {
            control: Default::default(),
            background_controls: Default::default(),
            memory_policy: Default::default(),
            id: session_id,
            caller: "caller".to_string(),
            workspace: "/tmp".to_string(),
            source_key: "test".to_string(),
            conversation_id: conversation_id.clone(),
            sender,
            actions: test_action_session("caller", &session_id, conversation_id),
            background_tasks: Arc::new(RwLock::new(HashMap::new())),
            background_progress_outputs: Arc::new(RwLock::new(HashMap::new())),
            goal: Arc::new(RwLock::new(None)),
            request_meta: SessionRequestMeta::new(RequestMeta::default()),
            completion_hooks: Arc::new(Vec::new()),
            submit_formation_at: AtomicU64::new(42),
            formation_backoff_until: AtomicU64::new(0),
            goal_check_backoff_until: AtomicU64::new(0),
            active_at: Arc::new(AtomicU64::new(10)),
            finish_when_idle: AtomicBool::new(false),
            idle_wake: tokio::sync::Notify::new(),
            runner_idle: AtomicBool::new(true),
            live_activity: Default::default(),
            formation_context: Some(InputContext {
                counterparty: Some("user".to_string()),
                agent: Some("anda_bot".to_string()),
                source: Some("cli".to_string()),
                topic: None,
            }),
        };
        (session, rx)
    }

    #[test]
    fn session_live_snapshot_tracks_phases_and_clears_on_idle() {
        let (session, _rx) = test_session();
        // Idle session with no live activity is omitted from the Dynamic Island feed.
        assert!(session.live_snapshot(1_000).is_none());

        assert!(session.set_live_state(LiveActivityUpdate {
            phase: SessionLivePhase::Thinking,
            title: Some("Render a voice waveform".to_string()),
            detail: None,
            model: Some("chatgpt:acct:gpt-5.2".to_string()),
            context_tokens: 42_000,
            context_window: 100_000,
            total_tokens: 18_400,
            now_ms: 1_000,
        }));
        let snap = session.live_snapshot(2_000).expect("thinking snapshot");
        assert_eq!(snap.phase, "thinking");
        assert_eq!(snap.title, "Render a voice waveform");
        assert_eq!(snap.started_at_ms, 1_000);
        assert_eq!(snap.context_tokens, 42_000);
        assert_eq!(snap.context_window, 100_000);
        assert_eq!(snap.total_tokens, 18_400);

        // Moving to Working preserves started_at_ms and sets tool detail.
        assert!(session.set_live_state(LiveActivityUpdate {
            phase: SessionLivePhase::Working,
            title: None,
            detail: Some("shell".to_string()),
            model: None,
            context_tokens: 0,
            context_window: 0,
            total_tokens: 21_500,
            now_ms: 5_000,
        }));
        let working = session.live_snapshot(6_000).expect("working snapshot");
        assert_eq!(working.phase, "working");
        assert_eq!(working.detail.as_deref(), Some("shell"));
        assert_eq!(working.started_at_ms, 1_000);
        assert_eq!(working.model.as_deref(), Some("chatgpt:acct:gpt-5.2"));
        assert_eq!(working.total_tokens, 21_500);

        // Waiting approval overrides phase + detail cleanly.
        assert!(session.set_live_detail(
            Some(SessionLivePhase::WaitingApproval),
            Some("Run cargo test".to_string()),
            7_000,
        ));
        let waiting = session.live_snapshot(7_500).expect("approval snapshot");
        assert_eq!(waiting.phase, "waiting_approval");
        assert_eq!(waiting.detail.as_deref(), Some("Run cargo test"));

        // Returning to idle clears live_activity and removes the session from active feed.
        assert!(session.set_live_idle(9_000));
        assert!(session.live_snapshot(9_500).is_none());
    }

    #[test]
    fn session_formation_context_converts_from_input_context() {
        let context = InputContext {
            counterparty: Some("alice".to_string()),
            agent: Some("anda_bot".to_string()),
            source: Some("cli".to_string()),
            topic: Some("topic".to_string()),
        };
        let converted = SessionFormationContext::from(&context);
        assert_eq!(converted.counterparty.as_deref(), Some("alice"));
        assert_eq!(converted.topic.as_deref(), Some("topic"));
    }

    #[test]
    fn session_request_meta_set_replaces_value() {
        let meta = SessionRequestMeta::new(RequestMeta::default());
        let updated = RequestMeta {
            user: Some("bob".to_string()),
            ..Default::default()
        };
        meta.set(updated);
        assert_eq!(meta.get().user.as_deref(), Some("bob"));
    }

    #[test]
    fn session_state_includes_summary_and_formation_context() {
        let (session, _rx) = test_session();
        let state = session.state(100);
        assert_eq!(state.summary.conversation_id, 3);
        assert_eq!(state.summary.idle_ms, 90);
        assert_eq!(state.submit_formation_at, 42);
        assert_eq!(
            state.formation_context.unwrap().counterparty.as_deref(),
            Some("user")
        );
    }

    #[test]
    fn subagent_final_output_prompt_reports_failure_and_completion() {
        let failed = AgentOutput {
            failed_reason: Some("boom".to_string()),
            ..Default::default()
        };
        let prompt = subagent_final_output_prompt("s1", &failed, None);
        assert!(prompt.contains("failed with reason"));

        let empty = AgentOutput::default();
        let prompt = subagent_final_output_prompt("s1", &empty, None);
        assert!(prompt.contains("Subagent session s1 completed"));
    }

    #[test]
    fn background_shell_output_json_serializes_output() {
        let output = ExecOutput {
            stdout: Some("hi".to_string()),
            ..Default::default()
        };
        assert!(background_shell_output_json(&output).contains("hi"));
    }

    #[tokio::test]
    async fn completion_hook_fans_out_to_inner_hooks() {
        let (session, _rx) = test_session();
        let ctx = anda_engine::engine::EngineBuilder::new().mock_ctx();
        // No inner hooks: the call completes without panicking.
        session.on_completion(&ctx, &AgentOutput::default()).await;
    }

    #[tokio::test]
    async fn agent_hook_background_lifecycle_emits_prompts() {
        let (session, mut rx) = test_session();
        let ctx = anda_engine::engine::EngineBuilder::new().mock_ctx();

        AgentHook::on_background_start(
            &session,
            &ctx,
            BackgroundHandle::new("sub-1", anda_core::CancellationToken::new()),
            &CompletionRequest::default(),
        )
        .await;
        assert!(session.background_tasks.read().contains_key("sub-1"));

        // Progress with content sends an intermediate prompt.
        AgentHook::on_background_progress(
            &session,
            &ctx,
            "sub-1".to_string(),
            AgentOutput {
                content: "progress body".to_string(),
                ..Default::default()
            },
        )
        .await;
        let msg = rx.try_recv().expect("progress prompt should be queued");
        match msg.command {
            PromptCommand::Plain { prompt } => assert!(prompt.contains("progress body")),
            other => panic!("unexpected command: {other:?}"),
        }

        // End sends a final prompt and removes the task.
        AgentHook::on_background_end(
            &session,
            &ctx,
            "sub-1".to_string(),
            AgentOutput {
                content: "final body".to_string(),
                ..Default::default()
            },
        )
        .await;
        assert!(!session.background_tasks.read().contains_key("sub-1"));
        let msg = rx.try_recv().expect("final prompt should be queued");
        match msg.command {
            PromptCommand::Plain { prompt } => assert!(prompt.contains("final body")),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[tokio::test]
    async fn agent_hook_turn_end_reports_idle_and_forwards_only_new_artifacts() {
        let (session, mut rx) = test_session();
        let ctx = anda_engine::engine::EngineBuilder::new().mock_ctx();
        let artifact = |name: &str| Resource {
            name: name.to_string(),
            ..Default::default()
        };
        let turn_end = |turn: u64, artifacts: Vec<Resource>| {
            AgentHook::on_background_turn_end(
                &session,
                &ctx,
                "sub-1".to_string(),
                turn,
                AgentOutput {
                    artifacts,
                    ..Default::default()
                },
            )
        };
        AgentHook::on_background_start(
            &session,
            &ctx,
            BackgroundHandle::new("sub-1", anda_core::CancellationToken::new()),
            &CompletionRequest::default(),
        )
        .await;

        turn_end(1, vec![artifact("a")]).await;
        let msg = rx.try_recv().expect("turn completion should be queued");
        match &msg.command {
            PromptCommand::Plain { prompt } => {
                assert!(prompt.contains("completed its turn"), "{prompt}");
                assert!(prompt.contains("idle for follow-up work"), "{prompt}");
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert_eq!(msg.resources.len(), 1);

        // Idle snapshots are cumulative: only the second turn's artifact is new.
        turn_end(2, vec![artifact("a"), artifact("b")]).await;
        let msg = rx.try_recv().expect("turn completion should be queued");
        assert_eq!(
            msg.resources
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>(),
            vec!["b"]
        );

        // Closing the idle session repeats what was already reported.
        AgentHook::on_background_end(
            &session,
            &ctx,
            "sub-1".to_string(),
            AgentOutput {
                content: "turn two result".to_string(),
                artifacts: vec![artifact("a"), artifact("b")],
                ..Default::default()
            },
        )
        .await;
        assert!(rx.try_recv().is_err());
        assert!(!session.background_tasks.read().contains_key("sub-1"));
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            session.idle_wake.notified(),
        )
        .await
        .expect("closing an idle subagent must wake the session runner");
    }

    #[tokio::test]
    async fn agent_hook_progress_skips_stopped_tasks() {
        let (session, mut rx) = test_session();
        let ctx = anda_engine::engine::EngineBuilder::new().mock_ctx();
        session.background_tasks.write().insert(
            "sub-2".to_string(),
            BackgroundTaskInfo {
                stopped: true,
                ..Default::default()
            },
        );
        AgentHook::on_background_progress(
            &session,
            &ctx,
            "sub-2".to_string(),
            AgentOutput {
                content: "ignored".to_string(),
                ..Default::default()
            },
        )
        .await;
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn tool_hook_shell_lifecycle_emits_prompts() {
        let (session, mut rx) = test_session();
        let ctx = anda_engine::engine::EngineBuilder::new().mock_ctx().base;

        ToolHook::on_background_start(
            &session,
            &ctx,
            BackgroundHandle::new("task-1", anda_core::CancellationToken::new()),
            &ExecArgs::default(),
        )
        .await;
        assert!(session.background_tasks.read().contains_key("task-1"));

        let output = ToolOutput::new(ExecOutput {
            stdout: Some("shell progress".to_string()),
            ..Default::default()
        });
        ToolHook::on_background_progress(&session, &ctx, "task-1".to_string(), output).await;
        let msg = rx.try_recv().expect("shell progress should be queued");
        match msg.command {
            PromptCommand::Plain { prompt } => assert!(prompt.contains("shell progress")),
            other => panic!("unexpected command: {other:?}"),
        }

        let end = ToolOutput::new(ExecOutput {
            stdout: Some("shell final".to_string()),
            ..Default::default()
        });
        ToolHook::on_background_end(&session, &ctx, "task-1".to_string(), end).await;
        assert!(!session.background_tasks.read().contains_key("task-1"));
        let msg = rx.try_recv().expect("shell final should be queued");
        match msg.command {
            PromptCommand::Plain { prompt } => assert!(prompt.contains("shell final")),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn non_owner_opening_meta_lives_in_turn_and_restores_owner_base_on_end_turn() {
        use anda_core::Principal;
        use serde_json::json;

        let mut cron_meta = RequestMeta::default();
        cron_meta
            .extra
            .insert(keys::SOURCE.into(), json!("wechat:team"));
        cron_meta.extra.insert(keys::CRON_JOB_ID.into(), json!(7));
        let state = SessionRequestMeta::new(cron_meta);
        state.set_cron_workspace(Some(crate::cron::CronWorkspaceGrant {
            caller: Principal::management_canister(),
            path: std::env::temp_dir(),
        }));
        assert_eq!(state.party(), Party::CronJob(7));
        assert!(state.cron_workspace().is_some());

        // Ending the opening cron turn leaves a clean Owner base without cron elevation.
        state.end_turn();
        assert_eq!(state.party(), Party::Owner);
        assert!(state.cron_workspace().is_none());
        assert!(!state.get().extra.contains_key(keys::CRON_JOB_ID));
        assert_eq!(
            state.get().extra.get(keys::SOURCE),
            Some(&json!("wechat:team"))
        );

        // Distinct external senders in the same group chat map to distinct External parties.
        let ext = |sender: &str| {
            let mut m = RequestMeta {
                user: Some(sender.to_string()),
                ..Default::default()
            };
            m.extra.insert(keys::SOURCE.into(), json!("wechat:team"));
            m.extra.insert(keys::THREAD.into(), json!("room-1"));
            m.extra.insert(keys::EXTERNAL_USER.into(), json!(true));
            m
        };
        let alice = SessionRequestMeta::new(ext("alice"));
        let bob = SessionRequestMeta::new(ext("bob"));
        assert!(alice.is_external_user());
        assert_ne!(alice.party(), bob.party());
        alice.end_turn();
        assert_eq!(alice.party(), Party::Owner);
        assert_eq!(alice.get().user, None);
    }
}
