//! The session runner: drives a session's completion loop, handles idle
//! waiting, goal supervision, history compaction, and memory formation
//! submission.

use anda_core::{
    AgentContext, BoxError, CompletionRequest, ContentPart, Message, Resource, StateFeatures, Usage,
};
use anda_engine::{
    context::{AgentCtx, COMPACT_CONTEXT_TOOL, CompletionRunner, SelfCompaction},
    memory::{Conversation, ConversationRef, ConversationStatus},
    rfc3339_datetime, unix_ms,
};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    sync::{Arc, atomic::Ordering},
};

use super::{
    AndaBot,
    session::{ConversationInput, Party, Session, SessionControl},
};
#[cfg(test)]
use crate::engine::SkillLibrary;
use crate::engine::speech::SpokenReply;
use crate::engine::{
    ActionEvent, CompletionHook, action_id_from_message_value, apply_action_resolution_to_message,
    conversation::{ContextUsage, SourceState},
    goal::{self},
    is_action_message_value, multimodal, plan,
    prompt::{PromptCommand, extract_prompt_skills, skill_commands_directives},
    system::{
        compaction_continue_prompt, is_marked_prompt, mark_special_user_messages,
        system_extra_user_context, system_runtime_prompt, system_user_message,
    },
};
use crate::util::request_meta::keys;

const CONVERSATION_IDLE_MS: u64 = 10 * 60 * 1000; // 10 minutes
const CONVERSATION_WAIT_BACKGROUND_TASK_MS: u64 = 12 * 60 * 60 * 1000; // 12 hours
// Wait this long after a failed memory formation submission before retrying.
const FORMATION_RETRY_BACKOFF_MS: u64 = 60 * 1000;
// Wait this long after a failed goal supervisor evaluation before retrying.
const GOAL_CHECK_RETRY_BACKOFF_MS: u64 = 60 * 1000;
const COMPACTION_PROMPT: &str = include_str!("../../../assets/CompactionPrompt.md");
// What CompactionPrompt.md asks of a summary beyond the engine's own
// `compact_context` checklist, for handoffs the model writes itself.
const SELF_COMPACTION_GUIDANCE: &str = "In Anda, use absolute paths for artifacts later turns must reopen, and name where critical state lives (this handoff, `recall_memory`, shell output, or a file), since they do not share data. Keep open background tasks, pending tool results, blockers and verification gaps. Under `/goal` or another long-running objective, map each explicit requirement to its evidence, marked done, unverified, blocked or remaining; say whether the goal is complete, and if it is not, give the next concrete action first.";

impl AndaBot {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_session_runner(
        &self,
        ctx: AgentCtx,
        mut req: CompletionRequest,
        resources: Vec<Resource>,
        reserve_chat_history: Vec<Message>,
        session: Arc<Session>,
        mut conversation: Conversation,
        mut rx: tokio::sync::mpsc::Receiver<ConversationInput>,
        mut action_rx: tokio::sync::mpsc::Receiver<ActionEvent>,
        extra_user_context: Option<Message>,
        cron_receipt: Option<crate::cron::AgentReceipt>,
    ) {
        // A plan registration is a billing identity. Keep this runner on the
        // exact provider selected when the request starts, across tool rounds.
        if req.model.is_none()
            && let Some(model) = self.inner.models.get_model()
            && model.model_name().starts_with("chatgpt:")
        {
            req.model = Some(model.model_name());
        }
        // The turn plan's write lock has to live on this context: tool calls
        // run in child contexts that snapshot-copy its state map, so a lock a
        // call installed for itself would not serialize its siblings.
        plan::init_lock(&ctx.base);
        // The turn plan lives in the session, and a new session starts without
        // one. A conversation it continues, as after a daemon restart, must not
        // keep showing the previous session's plan.
        plan::record(&ctx.base, &mut conversation);
        let assistant = self.clone();
        if let Some(artifacts) = ctx
            .base
            .get_state::<crate::engine::resources::SessionArtifacts>()
        {
            artifacts.allow_resources(&multimodal::attached_resources(&conversation.messages));
            artifacts.allow_resources(&conversation.artifacts);
        }
        tokio::spawn(async move {
            let mut cron_receipts = crate::cron::AgentReceipts::default();
            cron_receipts.push(session.request_meta.party(), cron_receipt);
            // Attachments enter the conversation as stored references, so nothing
            // slow runs before the session starts. Images the model reads itself
            // also go along inline for the current task only; the runner keeps
            // their bytes out of the history.
            let inline = multimodal::inline_images(
                assistant
                    .next_turn_model(&ctx, req.model.as_deref())
                    .as_ref(),
                &resources,
            );
            let prepared = drive_session_operation(
                &assistant,
                &mut conversation,
                &mut action_rx,
                &session.control,
                assistant.persist_resources_for_message(ctx.caller(), resources),
            )
            .await;
            let resources = match prepared {
                Ok(Some(Ok(resources))) => resources,
                Ok(None) => Vec::new(),
                Ok(Some(Err(err))) | Err(err) => {
                    session.stop_background_tasks();
                    for event in session.actions.cancel_pending() {
                        apply_action_event_to_conversation(&mut conversation, event);
                    }
                    conversation.status = ConversationStatus::Failed;
                    conversation.failed_reason =
                        Some(format!("Attachment preparation failed: {err}"));
                    cron_receipts.fail(|_| true, conversation.failed_reason.as_deref().unwrap());
                    conversation.updated_at = unix_ms();
                    if let Err(error) = assistant.persist_conversation_state(&conversation).await {
                        log::error!("Failed to save attachment failure: {error}");
                    }
                    assistant.detach_session(&session.id);
                    return;
                }
            };
            if let Some(artifacts) = ctx
                .base
                .get_state::<crate::engine::resources::SessionArtifacts>()
            {
                artifacts.allow_resources(&resources);
            }
            req.content
                .extend(multimodal::attachment_content(resources, inline));
            if req.effort.is_none()
                && ctx
                    .meta()
                    .extra
                    .get(keys::VOICE_REPLY)
                    .and_then(serde_json::Value::as_bool)
                    == Some(true)
                && let Some(voice_effort) = assistant.voice_effort()
            {
                req.effort = Some(voice_effort);
            }
            super::catalog::defer_shell_session(&ctx, &mut req);
            let runner = session_completion_runner(&ctx, req, reserve_chat_history);

            let mut tools_usage_snapshot: HashMap<String, Usage> = HashMap::new();
            let owner_tools_loaded = !session.request_meta.is_external_user();
            let mut sess_runner = SessionRunner {
                speech: assistant
                    .events()
                    .speech
                    .claim(ctx.caller(), &ctx.meta().extra),
                cron_receipts,
                ctx,
                assistant: assistant.clone(),
                session: session.clone(),
                conversation,
                action_rx,
                runner,
                extra_user_context: extra_user_context.clone(),
                last_extra_user_context: extra_user_context,
                wait_for_input: false,
                waiting: Vec::new(),
                pending_formations: VecDeque::new(),
                owner_tools_loaded,
                plan_nudge_sent: false,
            };
            let mut pending_inputs = Vec::new();

            loop {
                session.control.reset();
                let mut inputs = std::mem::take(&mut pending_inputs);

                while let Ok(input) = rx.try_recv() {
                    inputs.push(input);
                }

                pending_inputs = match inputs.iter().position(is_session_control) {
                    // A stop discards earlier work, but messages sent after it
                    // belong to the next task and must survive the batch
                    // boundary.
                    Some(index) => inputs.split_off(index + 1),
                    None => {
                        let in_flight =
                            (!sess_runner.runner.is_idle()).then(|| session.request_meta.party());
                        hold_other_party(&mut inputs, in_flight)
                    }
                };
                sess_runner.waiting = pending_inputs
                    .iter()
                    .map(ConversationInput::party)
                    .collect();
                let result = match sess_runner.run(inputs, &mut tools_usage_snapshot).await {
                    Ok(true) if sess_runner.wait_for_input && pending_inputs.is_empty() => {
                        sess_runner
                            .wait_for_work(&mut rx, &mut pending_inputs)
                            .await
                    }
                    Ok(true) => continue,
                    Ok(false) => {
                        while let Ok(input) = rx.try_recv() {
                            pending_inputs.push(input);
                        }

                        // Work of other parties survives a failed turn, but
                        // not cancellation of the session itself.
                        let party = session.request_meta.party();
                        if sess_runner.conversation.status == ConversationStatus::Failed
                            && !sess_runner.ctx.cancellation_token().is_cancelled()
                            && (pending_inputs.iter().any(|input| input.party() != party)
                                || session.has_running_background_tasks()
                                || session.goal.read().is_some())
                        {
                            sess_runner.resume_after_failure(&mut tools_usage_snapshot);
                            continue;
                        }

                        let has_background_tasks = session.has_running_background_tasks();
                        if should_continue_session_runner_after_stop(
                            &sess_runner.conversation.status,
                            !pending_inputs.is_empty(),
                            has_background_tasks,
                        ) {
                            continue;
                        }

                        // Shutting down: stop accepting new inputs first, so a
                        // concurrent join that already holds the sender fails
                        // and falls back to starting a fresh session, then
                        // rescue anything that slipped in between the drain
                        // above and the close.
                        rx.close();
                        while let Ok(input) = rx.try_recv() {
                            pending_inputs.push(input);
                        }
                        if should_continue_session_runner_after_stop(
                            &sess_runner.conversation.status,
                            !pending_inputs.is_empty(),
                            false,
                        ) {
                            continue;
                        }

                        break;
                    }
                    Err(err) => Err(err),
                };
                if let Err(err) = result {
                    log::error!("Error processing session {}: {:?}", session.id, err);
                    sess_runner.cron_receipts.fail(|_| true, &err.to_string());
                    // Best-effort fallback: if the error escaped before the
                    // conversation reached a terminal state, persist it as
                    // Failed so it does not stay `Working` in the DB after
                    // the session is dropped from the in-memory table.
                    if sess_runner.conversation.status != ConversationStatus::Cancelled {
                        sess_runner
                            .mark_conversation_failed(format!("Session runner failed: {err}"))
                            .await;
                    }
                    break;
                }
            }

            assistant.detach_session(&session.id);
        });
    }
}

struct SessionRunner {
    speech: Option<SpokenReply>,
    cron_receipts: crate::cron::AgentReceipts<Party>,
    ctx: AgentCtx,
    assistant: AndaBot,
    session: Arc<Session>,
    conversation: Conversation,
    action_rx: tokio::sync::mpsc::Receiver<ActionEvent>,
    runner: CompletionRunner,
    extra_user_context: Option<Message>,
    last_extra_user_context: Option<Message>,
    // Set by run() once all work for the current turn has been persisted.
    wait_for_input: bool,
    // The parties of the inputs that wait for this turn to end.
    waiting: Vec<Party>,
    // A retry must keep the original turn boundary and counterparty even
    // after the next turn has started.
    pending_formations: VecDeque<PendingFormation>,
    // Whether owner-scoped initial tools have been loaded into `runner`.
    owner_tools_loaded: bool,
    // One plan check per turn: the model ended its turn with steps it never
    // marked, so it is asked once to reconcile them.
    plan_nudge_sent: bool,
}

struct PendingFormation {
    end: usize,
    submitted_at: u64,
    provenance: crate::brain::FormationProvenance,
}

impl SessionRunner {
    fn resume_after_failure(&mut self, tools_usage_snapshot: &mut HashMap<String, Usage>) {
        self.runner.discard_in_flight_request();
        if self.runner.is_done() {
            // A provider's failed_reason finalizes even an unbound runner and
            // moves its history into the output. Close any trailing unanswered
            // tool calls first so saved message indices (and any already
            // recorded formation boundaries) never shift backward onto the next
            // party's turn.
            close_unanswered_tail_tool_calls(&mut self.conversation.messages, unix_ms());
            let history = super::meta::conversation_chat_history(&self.conversation);
            let mut req = self.runner.req().clone();
            req.raw_history.clear();
            req.chat_history = history.clone();
            self.runner = session_completion_runner(&self.ctx, req, history);
            self.runner.accumulate(&self.conversation.usage);
            tools_usage_snapshot.clear();
        }
    }

    async fn wait_for_work(
        &mut self,
        rx: &mut tokio::sync::mpsc::Receiver<ConversationInput>,
        pending_inputs: &mut Vec<ConversationInput>,
    ) -> Result<(), BoxError> {
        let wait = self.idle_wait_duration();
        if wait.is_zero() {
            return Ok(());
        }
        tokio::select! {
            _ = self.session.idle_wake.notified() => {}
            Some(input) = rx.recv() => {
                self.session.runner_idle.store(false, Ordering::SeqCst);
                pending_inputs.push(input);
            }
            // Background tools can need approval before they produce any input.
            Some(event) = self.action_rx.recv() => {
                if self.apply_action_event(event) {
                    self.persist_conversation_state().await?;
                }
            }
            _ = tokio::time::sleep(wait) => {}
        }
        Ok(())
    }

    /// Computes how long the idle loop can sleep before the next timed
    /// bookkeeping event (idle timeout, formation retry backoff, goal check
    /// backoff, or plan check). Capped so background state changes stay prompt
    /// while eliminating unnecessary 1-second wakeups.
    fn idle_wait_duration(&self) -> std::time::Duration {
        const MAX_IDLE_WAIT_MS: u64 = 60_000;
        let has_background_tasks = self.session.has_running_background_tasks();
        if !has_background_tasks && self.session.finish_when_idle.load(Ordering::SeqCst) {
            return std::time::Duration::ZERO;
        }
        if self.runner.is_idle()
            && !has_background_tasks
            && !self.plan_nudge_sent
            && plan::reconcile_prompt(&self.ctx.base).is_some()
        {
            return std::time::Duration::from_millis(50);
        }

        let now_ms = unix_ms();
        let active_at = self.session.active_at.load(Ordering::SeqCst);
        let idle_limit = if has_background_tasks {
            CONVERSATION_WAIT_BACKGROUND_TASK_MS
        } else {
            CONVERSATION_IDLE_MS
        };
        let mut wait_ms = active_at
            .saturating_add(idle_limit)
            .saturating_add(1)
            .saturating_sub(now_ms)
            .min(MAX_IDLE_WAIT_MS);

        if self.session.memory_policy.may_write()
            && (self.session.submit_formation_at.load(Ordering::SeqCst) as usize)
                < self.conversation.messages.len()
        {
            let retry_at = self.session.formation_backoff_until.load(Ordering::SeqCst);
            wait_ms = wait_ms.min(retry_at.saturating_sub(now_ms));
        }

        if let Some(check_at) = self.goal_check_at() {
            wait_ms = wait_ms.min(check_at.saturating_sub(now_ms));
        }

        std::time::Duration::from_millis(wait_ms)
    }

    /// Unix ms from which the active goal is due for an evaluation, if any is.
    fn goal_check_at(&self) -> Option<u64> {
        let slot = self.session.goal.read();
        let goal = slot.as_ref()?;
        let check_at = goal.next_check_at(self.session.has_background_task_of(goal.party()))?;
        Some(check_at.max(self.session.goal_check_backoff_until.load(Ordering::SeqCst)))
    }

    /// Sets the conversation's accumulated usage and records the context the
    /// latest model request filled. A runner that has not requested yet, such as
    /// one rebuilt after a restart, keeps the recorded context.
    fn record_usage(&mut self, usage: Usage) {
        self.conversation.usage = usage;
        let latest = self.runner.current_usage();
        if latest.input_tokens > 0 {
            ContextUsage {
                tokens: latest.input_tokens.saturating_add(latest.output_tokens),
                window: self.runner.model().context_window as u64,
            }
            .save(&mut self.conversation);
        }
    }

    /// Reports the cron jobs and MCP event runs that have nothing left to do
    /// here: no background task, no result on its way to the model, no goal.
    fn finish_cron_receipts(&mut self, incoming: Option<Party>) {
        let session = &self.session;
        if session.has_pending_inputs() {
            return;
        }
        let goal = session.goal.read().as_ref().map(|goal| goal.party());
        self.cron_receipts.finish(|run| {
            incoming != Some(run)
                && goal != Some(run)
                && !self.waiting.contains(&run)
                && !session.has_background_task_of(run)
        });
    }

    async fn persist_conversation_state(&self) -> Result<(), BoxError> {
        self.assistant
            .persist_conversation_state(&self.conversation)
            .await
    }

    #[cfg(feature = "code-mode")]
    async fn acknowledge_code_mode_runs(&self) {
        if let Some(done) = self
            .ctx
            .base
            .get_state::<crate::engine::code_mode::FinishedRuns>()
        {
            let user_replied = self
                .ctx
                .base
                .get_state::<crate::engine::code_mode::RecoveryHold>()
                .is_some_and(|hold| !hold.waiting());
            done.acknowledge(&self.conversation.messages, user_replied)
                .await;
        }
    }

    /// A stop drops any running script, and the engine's stop output says
    /// nothing about the tool calls it already made. Report them, and hold
    /// new tool calls until the model reports them and the user replies.
    #[cfg(feature = "code-mode")]
    async fn report_interrupted_code_mode_runs(&self) -> Option<String> {
        let done = self
            .ctx
            .base
            .get_state::<crate::engine::code_mode::FinishedRuns>()?;
        let note = done.report_interrupted(self.runner.chat_history()).await?;
        self.ctx
            .base
            .set_state(crate::engine::code_mode::RecoveryHold::new(note.clone()));
        Some(note)
    }

    async fn drain_action_events(&mut self) -> Result<(), BoxError> {
        let mut changed = false;
        while let Ok(event) = self.action_rx.try_recv() {
            changed |= self.apply_action_event(event);
        }
        if changed {
            self.persist_conversation_state().await?;
        }
        Ok(())
    }

    async fn next_with_action_events(
        &mut self,
    ) -> Result<Option<Result<Option<anda_core::AgentOutput>, BoxError>>, BoxError> {
        drive_session_operation(
            &self.assistant,
            &mut self.conversation,
            &mut self.action_rx,
            &self.session.control,
            self.runner.next(),
        )
        .await
    }

    fn collect_artifacts(&mut self) -> Vec<Resource> {
        let mut added = Vec::new();
        if let Some(artifacts) = self
            .ctx
            .base
            .get_state::<crate::engine::resources::SessionArtifacts>()
        {
            for artifact in artifacts.take() {
                if !self
                    .conversation
                    .artifacts
                    .iter()
                    .any(|saved| saved._id == artifact._id)
                {
                    self.conversation.artifacts.push(artifact.clone());
                    added.push(artifact);
                }
            }
        }
        added
    }

    fn apply_action_event(&mut self, event: ActionEvent) -> bool {
        let now_ms = unix_ms();
        match &event {
            ActionEvent::Add(message) => {
                let title = message.content.iter().find_map(|part| match part {
                    ContentPart::Action { name, payload, .. } => payload
                        .get("title")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                        .or_else(|| Some(name.clone())),
                    _ => None,
                });
                if self.session.set_live_detail(
                    Some(super::session::SessionLivePhase::WaitingApproval),
                    title,
                    now_ms,
                ) {
                    self.assistant.events().changed(&self.session.caller);
                }
            }
            ActionEvent::Resolve { .. } => {
                if self.session.set_live_detail(
                    Some(super::session::SessionLivePhase::Working),
                    None,
                    now_ms,
                ) {
                    self.assistant.events().changed(&self.session.caller);
                }
            }
            ActionEvent::Plan(steps) => {
                if let Some(active) = steps
                    .iter()
                    .find(|step| step.status == plan::PlanStatus::InProgress)
                {
                    let detail = clip_live_text(&active.content, 64);
                    if self.session.set_live_detail(None, Some(detail), now_ms) {
                        self.assistant.events().changed(&self.session.caller);
                    }
                }
            }
        }
        apply_action_event_to_conversation(&mut self.conversation, event)
    }

    fn sync_live_activity(
        &self,
        phase: super::session::SessionLivePhase,
        detail: Option<String>,
        now_ms: u64,
    ) {
        let title = conversation_display_title(&self.conversation);
        let model = {
            let name = self.runner.model().model_name();
            (!name.is_empty()).then_some(name)
        };
        let context = ContextUsage::of(&self.conversation).unwrap_or_default();
        let total_tokens = self
            .conversation
            .usage
            .input_tokens
            .saturating_add(self.conversation.usage.output_tokens);
        if self
            .session
            .set_live_state(super::session::LiveActivityUpdate {
                phase,
                title,
                detail,
                model,
                context_tokens: context.tokens,
                context_window: context.window,
                total_tokens,
                now_ms,
            })
        {
            self.assistant.events().changed(&self.session.caller);
        }
    }

    /// Synchronizes `self.conversation.messages` with the runner's
    /// provider-neutral `chat_history` while keeping UI-only `$action` cards
    /// in place. Action cards never enter `CompletionRunner::chat_history`, so
    /// live model switches and compaction summaries never interleave them
    /// between `ToolCall` and `ToolOutput` messages.
    fn sync_conversation_messages_from_chat_history(&mut self, chat_history: Vec<Message>) {
        let mut next_chat = chat_history.into_iter().map(|message| json!(message));
        let mut merged = Vec::with_capacity(self.conversation.messages.len());

        for existing in self.conversation.messages.drain(..) {
            if is_action_message_value(&existing) {
                merged.push(existing);
            } else if let Some(updated) = next_chat.next() {
                merged.push(updated);
            }
        }
        merged.extend(next_chat);
        self.conversation.messages = merged;
        self.clamp_formation_cursors();
    }

    fn clamp_formation_cursors(&mut self) {
        let len = self.conversation.messages.len();
        self.session
            .submit_formation_at
            .fetch_min(len as u64, Ordering::SeqCst);
        let mut prev_end = self.session.submit_formation_at.load(Ordering::SeqCst) as usize;
        for pending in &mut self.pending_formations {
            pending.end = pending.end.min(len);
        }
        self.pending_formations.retain(|pending| {
            if pending.end > prev_end {
                prev_end = pending.end;
                true
            } else {
                false
            }
        });
    }

    async fn persist_tools_usage_snapshot(
        &self,
        tools_usage_snapshot: &mut HashMap<String, Usage>,
    ) {
        self.persist_tools_usage(self.runner.tools_usage(), tools_usage_snapshot)
            .await;
    }

    async fn persist_tools_usage(
        &self,
        current: &HashMap<String, Usage>,
        tools_usage_snapshot: &mut HashMap<String, Usage>,
    ) {
        let tools_usage_delta = compute_tools_usage_delta(current, tools_usage_snapshot);
        let live_meta = self.session.request_meta.get();
        let bucket = if !self.session.memory_policy.may_write()
            || super::catalog::is_external_user(&self.ctx.base)
        {
            None
        } else {
            self.assistant
                .inner
                .conversations
                .tool_affinity_bucket(&live_meta)
        };
        if let Err(err) = self
            .assistant
            .inner
            .conversations
            .accumulate_tool_usage_for_bucket(bucket.as_deref(), tools_usage_delta, unix_ms())
            .await
        {
            log::error!("Failed to accumulate_tool_usage: {:?}", err);
        } else {
            tools_usage_snapshot.clone_from(current);
        }
    }

    async fn stop_current_task(
        &mut self,
        reason: String,
        now_ms: u64,
        tools_usage_snapshot: &mut HashMap<String, Usage>,
    ) -> Result<(), BoxError> {
        // A stop leaves the plan for reference, but must not restart the
        // stopped turn with an idle plan check. New user work resets this.
        self.plan_nudge_sent = true;
        *self.session.goal.write() = None;
        self.session
            .goal_check_backoff_until
            .store(0, Ordering::SeqCst);
        self.session.stop_background_tasks();
        self.drain_action_events().await?;
        for event in self.session.actions.cancel_pending() {
            self.apply_action_event(event);
        }
        self.session.set_live_idle(unix_ms());
        self.collect_artifacts();
        self.persist_tools_usage_snapshot(tools_usage_snapshot)
            .await;

        let content = task_stopped_message(&reason);
        #[cfg(feature = "code-mode")]
        let code_mode = self.report_interrupted_code_mode_runs().await;
        #[cfg(not(feature = "code-mode"))]
        let code_mode: Option<String> = None;
        let mut stopped =
            system_user_message(system_runtime_prompt("task stopped", &content), now_ms);
        stopped
            .content
            .extend(code_mode.map(|note| ContentPart::Text {
                text: system_runtime_prompt("Code Mode recovery", note),
            }));
        let mut output = self.runner.stop_current_task(anda_core::AgentOutput {
            content,
            conversation: Some(self.conversation._id),
            ..Default::default()
        });
        // Close outstanding tool calls before the next user-role message.
        self.runner.append_chat_history(vec![stopped.clone()]);
        output.chat_history.push(stopped);
        mark_special_user_messages(&mut output.chat_history);

        self.sync_conversation_messages_from_chat_history(output.chat_history);
        self.conversation.failed_reason = None;
        self.conversation.status = ConversationStatus::Idle;
        self.record_usage(output.usage);
        self.conversation.updated_at = now_ms;
        self.session.set_live_idle(now_ms);
        self.persist_conversation_state().await?;
        #[cfg(feature = "code-mode")]
        self.acknowledge_code_mode_runs().await;
        Ok(())
    }

    /// Marks the current conversation `Failed` with a reason and persists it,
    /// so the session never stays `Working` in the DB after its runner exits.
    async fn mark_conversation_failed(&mut self, reason: String) {
        *self.session.goal.write() = None;
        self.session.stop_background_tasks();
        while let Ok(event) = self.action_rx.try_recv() {
            self.apply_action_event(event);
        }
        for event in self.session.actions.cancel_pending() {
            self.apply_action_event(event);
        }
        self.session.set_live_idle(unix_ms());
        self.collect_artifacts();
        self.conversation.failed_reason = Some(reason);
        self.conversation.status = ConversationStatus::Failed;
        self.conversation.updated_at = unix_ms();
        if let Err(error) = self.persist_conversation_state().await {
            log::error!("Failed to save conversation failure: {error}");
        }
    }

    async fn compact(
        &mut self,
        continuation_prompt: Option<String>,
        tools_usage_snapshot: &mut HashMap<String, Usage>,
    ) -> Result<bool, BoxError> {
        let tools = self.runner.req().tools.clone();
        let handoff = drive_session_operation(
            &self.assistant,
            &mut self.conversation,
            &mut self.action_rx,
            &self.session.control,
            self.runner.handoff(Some(COMPACTION_PROMPT.to_string())),
        )
        .await?;
        while let Ok(event) = self.action_rx.try_recv() {
            self.apply_action_event(event);
        }
        let Some(handoff) = handoff else {
            // handoff temporarily removes schemas and switches to bounded mode.
            // A user stop owns the interrupt; restore a reusable runner first.
            self.runner.set_tools(tools);
            self.runner.set_unbound(true);
            return Ok(true);
        };
        let (runner, mut output) = match handoff {
            Ok(result) => result,
            Err(err) => {
                self.persist_tools_usage_snapshot(tools_usage_snapshot)
                    .await;
                self.mark_conversation_failed(format!("Compaction failed: {err}"))
                    .await;
                return Ok(false);
            }
        };
        // Handoff may execute pending calls. Its final output owns those
        // counters, and the replacement runner starts counting from zero.
        self.persist_tools_usage(&output.tools_usage, tools_usage_snapshot)
            .await;
        tools_usage_snapshot.clear();
        // A model that compacts before answering gets its latest input again in
        // the child. Leave that turn to the child, as input pending at any other
        // compaction is, so it is shown and formed once.
        let formed = self
            .conversation
            .messages
            .iter()
            .take(self.session.submit_formation_at.load(Ordering::SeqCst) as usize)
            .filter(|message| !is_action_message_value(message))
            .count();
        drop_redelivered_turn(
            &mut output.chat_history,
            runner.follow_up_message_iter(),
            formed,
        );

        // 如果目标还没有完成，也需要关闭本轮 conversation （conversation 数据大小有限，不应该超过 10MB），为 session 创建新的 conversation 和 runner 继续后续的交互
        // 同一个 session 可以逐步产生不限数量的 conversation 对话，可支持超长程推理。
        // 前一轮压缩总结的内容作为新 conversation 的第一条消息，继续后续的交互
        let now_ms = unix_ms();
        let mut ancestors = self.conversation.ancestors.clone().unwrap_or_default();
        ancestors.push(self.conversation._id);
        let mut child_conversation = Conversation {
            user: self.conversation.user,
            thread: Some(self.session.id),
            ancestors: Some(ancestors),
            period: now_ms / 3600 / 1000,
            created_at: now_ms,
            updated_at: now_ms,
            extra: Some({
                let parents = self
                    .ctx
                    .base
                    .get_state::<super::memory_policy::InheritedMemorySources>()
                    .unwrap_or_default()
                    .0;
                super::meta::build_conversation_extra(
                    &self.session.request_meta.get(),
                    &self.session.memory_policy,
                    &parents,
                )
            }),
            ..Default::default()
        };
        // The work goes on in the child, and so does its plan.
        plan::record(&self.ctx.base, &mut child_conversation);

        // DB errors here must not propagate to the outer runner loop: that
        // would drop the session while the conversation stays `Working` in
        // the DB with no failed_reason, making it unrecoverable for CLI/API
        // sources. Fail the conversation explicitly instead, matching the
        // handoff-failure branch above.
        let child_id = match self
            .assistant
            .inner
            .conversations
            .conversations
            .add_conversation(ConversationRef::from(&child_conversation))
            .await
        {
            Ok(child_id) => child_id,
            Err(err) => {
                self.mark_conversation_failed(format!("Compaction failed: {err}"))
                    .await;
                return Ok(false);
            }
        };
        child_conversation._id = child_id;

        mark_special_user_messages(&mut output.chat_history);
        self.sync_conversation_messages_from_chat_history(output.chat_history);
        let artifacts = match self
            .assistant
            .persist_resources_for_message(&self.conversation.user, output.artifacts)
            .await
        {
            Ok(artifacts) => artifacts,
            Err(err) => {
                self.mark_conversation_failed(format!("Compaction failed: {err}"))
                    .await;
                self.submit_pending_formation(now_ms).await;
                return Ok(false);
            }
        };

        self.conversation.status = ConversationStatus::Completed;
        self.record_usage(output.usage);
        self.collect_artifacts();
        for artifact in artifacts {
            if !self
                .conversation
                .artifacts
                .iter()
                .any(|saved| saved._id == artifact._id)
            {
                self.conversation.artifacts.push(artifact);
            }
        }
        self.conversation.updated_at = now_ms;
        // 把新的 conversation 设为原 conversation 的 child，延续同一个 session，客户端可以读取连续的 conversation 记录来展示给用户
        self.conversation.child = Some(child_id);
        self.persist_conversation_state().await?;
        #[cfg(feature = "code-mode")]
        self.acknowledge_code_mode_runs().await;
        self.submit_pending_formation(now_ms).await;

        self.session.submit_formation_at.store(0, Ordering::SeqCst);
        self.pending_formations.clear();
        self.session
            .formation_backoff_until
            .store(0, Ordering::SeqCst);
        self.conversation = child_conversation;
        self.session
            .conversation_id
            .store(self.conversation._id, Ordering::SeqCst);
        if !self.session.finish_when_idle.load(Ordering::SeqCst)
            && let Err(err) = self
                .assistant
                .inner
                .conversations
                .update_source_state(
                    self.session.source_key.clone(),
                    SourceState {
                        conv_id: self.conversation._id,
                        status: self.conversation.status.clone(),
                        timestamp: now_ms,
                        user: Some(self.conversation.user),
                        fresh: false,
                    },
                )
                .await
        {
            log::error!("Failed to update_source_state: {:?}", err);
        }
        self.session.request_meta.set_conversation(child_id);
        let session_id = self.session.id.to_string();
        let source = super::install_session_source_identity(
            &self.ctx.base,
            &self.session.caller,
            child_id,
            &session_id,
        );
        runner.ctx().base.set_state(source);
        // runner 的 chat_history 作为模型对话历史的唯一真相源，UI 专用的 $action 卡片只保存在 conversation.messages 中。
        self.runner = runner;
        // The engine resumes work the compaction interrupted, and delivers again
        // input the model compacted before acting on. Queued input moves the
        // task on too, so only a runner left with nothing to do needs this.
        if let Some(prompt) = continuation_prompt
            && self.runner.is_idle()
        {
            self.runner.follow_up(prompt);
        }

        // Compaction is real work: refresh the activity clock so the idle-timeout check on the
        // turn that follows does not mistake the session for stale.
        self.session.active_at.store(unix_ms(), Ordering::SeqCst);
        Ok(true)
    }

    async fn needed_compact(
        &self,
        follow_up_batch: &[ContentPart],
        steer_batch: &[ContentPart],
    ) -> bool {
        self.runner.needs_compaction_with(|| {
            estimated_content_tokens(follow_up_batch)
                .saturating_add(estimated_content_tokens(steer_batch))
                .saturating_add(
                    self.runner
                        .steering_message_iter()
                        .map(|c| c.estimated_tokens() as u64)
                        .sum(),
                )
                .saturating_add(
                    self.runner
                        .follow_up_message_iter()
                        .map(|c| c.estimated_tokens() as u64)
                        .sum(),
                )
        })
    }

    /// Submits the saved messages the Brain has not seen yet.
    ///
    /// Callers persist the conversation first; see
    /// [`AndaBot::submit_formation_windows`].
    async fn submit_pending_formation(&mut self, now_ms: u64) {
        let saved = self.conversation.messages.len();
        let mut start = self.session.submit_formation_at.load(Ordering::SeqCst) as usize;
        if !self.session.memory_policy.may_write() {
            self.session
                .submit_formation_at
                .store(saved as u64, Ordering::SeqCst);
            return;
        }
        if start >= saved {
            return;
        }
        if self
            .pending_formations
            .back()
            .is_none_or(|pending| pending.end < saved)
        {
            self.pending_formations.push_back(PendingFormation {
                end: saved,
                submitted_at: now_ms,
                provenance: self.formation_provenance(),
            });
        }
        if now_ms < self.session.formation_backoff_until.load(Ordering::SeqCst) {
            return;
        }
        while let Some(pending) = self.pending_formations.front() {
            let mut context = self.session.formation_context.clone();
            if let Some(ctx) = context.as_mut() {
                ctx.counterparty
                    .clone_from(&pending.provenance.counterparty);
            }
            let (reached, result) = self
                .assistant
                .submit_formation_windows(
                    &self.conversation,
                    start..pending.end,
                    pending.submitted_at,
                    &pending.provenance,
                    &context,
                )
                .await;
            self.session
                .submit_formation_at
                .store(reached as u64, Ordering::SeqCst);
            if let Err(err) = result {
                self.session.formation_backoff_until.store(
                    unix_ms().saturating_add(FORMATION_RETRY_BACKOFF_MS),
                    Ordering::SeqCst,
                );
                log::error!(
                    "Failed to send formation for session {}, conversation {}, error: {:?}",
                    self.session.id,
                    self.conversation._id,
                    err
                );
                return;
            }
            self.pending_formations.pop_front();
            start = reached;
        }
        self.session
            .formation_backoff_until
            .store(0, Ordering::SeqCst);
    }

    fn formation_provenance(&self) -> crate::brain::FormationProvenance {
        let meta = self.session.request_meta.get();
        use crate::util::request_meta::request_meta_extra_as;
        let turn_external = request_meta_extra_as(&meta, keys::EXTERNAL_USER).unwrap_or(false);
        let counterparty = if turn_external {
            Some(super::meta::scoped_external_user_name_from_meta(&meta))
        } else {
            Some(self.session.caller.clone())
        };
        crate::brain::FormationProvenance {
            policy_revision: Some(self.session.memory_policy.revision.clone()),
            version: 1,
            caller: self.session.caller.clone(),
            session: Some(self.session.id.to_string()),
            source_identity: self
                .ctx
                .base
                .get_state::<anda_brain::product::SourceIdentity>(),
            source: self.session.source_key.clone(),
            reply_target: request_meta_extra_as(&meta, keys::REPLY_TARGET),
            thread: request_meta_extra_as(&meta, keys::THREAD),
            external_user: turn_external,
            counterparty,
            source_messages: Vec::new(),
            input_digest: None,
        }
    }

    /// Applies the metadata of the latest request in `inputs`, which all come
    /// from one party (see [`hold_other_party`]), as their turn begins rather
    /// than when they arrive: it decides what the turn may do.
    async fn apply_request_meta(&mut self, inputs: &[ConversationInput]) {
        let Some(party) = inputs.first().map(ConversationInput::party) else {
            return;
        };
        let live = self.session.request_meta.clone();
        let previous = live.party();
        if party != previous {
            // A Formation window names one counterparty.
            self.submit_pending_formation(unix_ms()).await;
            live.end_turn();
        }
        // A keepalive changes nothing, and the owner's background results go
        // on with the owner's latest request.
        let Some((input, mut scope)) = inputs
            .iter()
            .rev()
            .filter(|input| party != Party::Owner || input.is_request())
            .find_map(|input| Some((input, input.scope.clone()?)))
        else {
            return;
        };
        scope.meta = super::meta::request_meta_for_conversation(&scope.meta, self.conversation._id);
        if party.is_external() {
            scope.meta.extra.remove(keys::APPROVAL_MODE);
        }
        if party == Party::Owner && input.approval_revision != live.approval_revision() {
            // The user changed the mode after sending this message.
            match live.get().extra.remove(keys::APPROVAL_MODE) {
                Some(mode) => scope.meta.extra.insert(keys::APPROVAL_MODE.into(), mode),
                None => scope.meta.extra.remove(keys::APPROVAL_MODE),
            };
        }
        let meta = scope.meta.clone();
        if party == Party::Owner {
            live.set(scope.meta);
            live.set_cron_workspace(None);
        } else {
            live.begin_turn(scope);
        }
        if !self.owner_tools_loaded && !party.is_external() {
            self.owner_tools_loaded = true;
            // A session an external user started was not offered these.
            let available = super::instructions::available_tool_names(&self.ctx).await;
            let tools = self.assistant.initial_tools(
                &self.ctx.base,
                &meta,
                &available,
                Vec::new(),
                unix_ms(),
            );
            self.runner
                .add_tools(AndaBot::preload_definitions(&self.ctx, &tools).await);
        }
    }

    async fn attach_prompt_skills(
        &mut self,
        primary_skill: Option<&str>,
        prompt: &str,
        content: &mut Vec<ContentPart>,
    ) {
        if super::catalog::is_external_user(&self.ctx.base) {
            return;
        }
        let skills =
            extract_prompt_skills(primary_skill, prompt, &self.assistant.inner.skill_library);
        let (callables, directive) =
            skill_commands_directives(&self.assistant.inner.skill_library, &skills);
        if !callables.is_empty() {
            // Load skill callables as a new session does.
            self.runner
                .add_tools(self.ctx.definitions(Some(&callables)).await);
        }
        if let Some(directive) = directive {
            content.push(system_runtime_prompt("prompt command", directive).into());
        }
    }

    // returns true if the conversation should continue to be active after processing the inputs, or false if it should be terminated
    async fn run(
        &mut self,
        inputs: Vec<ConversationInput>,
        tools_usage_snapshot: &mut HashMap<String, Usage>,
    ) -> Result<bool, BoxError> {
        if !inputs.is_empty()
            && self.runner.is_idle()
            && !self.session.has_running_background_tasks()
            && let Some(model) = self.assistant.inner.models.get_model()
            && (model.model_name().starts_with("chatgpt:")
                || self.runner.model().model_name().starts_with("chatgpt:"))
        {
            self.runner.set_model(
                model
                    .model_name()
                    .starts_with("chatgpt:")
                    .then(|| model.model_name()),
            );
        }
        self.wait_for_input = false;
        self.session.runner_idle.store(false, Ordering::SeqCst);
        if !inputs.is_empty() {
            self.session.active_at.store(unix_ms(), Ordering::SeqCst);
        }

        if let Some(index) = inputs.iter().position(is_session_control) {
            for input in &inputs[..=index] {
                self.runner.accumulate(&input.usage);
            }
            self.speech = None;
            let (reason, cancelled) = match &inputs[index].command {
                PromptCommand::Stop { reason } => (reason.clone(), false),
                PromptCommand::Cancel { reason } => (cancel_reason(reason), true),
                _ => unreachable!(),
            };
            let now_ms = unix_ms();
            self.cron_receipts.fail(|_| true, &reason);
            self.stop_current_task(reason.clone(), now_ms, tools_usage_snapshot)
                .await?;
            if cancelled {
                self.conversation.failed_reason = Some(reason);
                self.conversation.status = ConversationStatus::Cancelled;
                self.persist_conversation_state().await?;
                self.submit_pending_formation(now_ms).await;
            }
            return Ok(!cancelled);
        }

        // An unbound runner can go straight from the last answer to a new
        // batch without returning Ok(None) in between.
        if self.runner.is_idle()
            && let Some(input) = inputs.first()
        {
            self.finish_cron_receipts(Some(input.party()));
            if input.party() != self.session.request_meta.party() {
                self.persist_tools_usage_snapshot(tools_usage_snapshot)
                    .await;
            }
        }
        let new_request = inputs.iter().any(ConversationInput::is_request);
        self.apply_request_meta(&inputs).await;
        let party = self.session.request_meta.party();
        // Only new user work resets the plan check; a keepalive does not
        // authorize another check of the same unfinished plan. The check runs
        // as the owner's turn, so the work of others gets none.
        if new_request {
            self.plan_nudge_sent = party != Party::Owner;
        }
        #[cfg(feature = "code-mode")]
        if let Some(hold) = self
            .ctx
            .base
            .get_state::<crate::engine::code_mode::RecoveryHold>()
            && inputs
                .iter()
                .any(|input| input.is_request() && input.party() == Party::Owner)
        {
            hold.user_replied();
        }

        // A request from the caller to an idle session starts a new turn, so
        // the previous request's plan goes. Background results keep it: a step
        // may be waiting for them. Mid-task input, including a message while
        // background work still runs, leaves it to the model, which sends a new
        // plan when the request changes.
        if new_request && self.runner.is_idle() && !self.session.has_running_background_tasks() {
            plan::clear(&self.ctx.base, &mut self.conversation);
        }

        // Accumulate all follow-up content for this batch instead of queueing
        // it input-by-input. Background subagent/shell results arrive as
        // separate inputs and are drained into a single run() call (the channel
        // buffers many of them), so the batch can be far larger than any single
        // input. Queueing each one immediately defeated compaction: only the
        // first input was size-checked, because attaching it made the runner
        // report not-idle and the estimate never saw the already-queued tail.
        // Sizing the whole batch up front lets idle compaction run before the
        // content is attached — and it must run first, because compaction
        // drains queued follow-ups into its own request and would overflow too.
        let mut follow_up_batch: Vec<ContentPart> = Vec::new();
        // Steering is delivered through the runner's separate steering channel: it interrupts the
        // current run and skips pending tool calls, unlike follow-up content which waits for the
        // next safe turn. Keep it out of the follow-up batch so /steer keeps its redirect semantics.
        let mut steer_batch: Vec<ContentPart> = Vec::new();
        let mut turn_voice_reply: Option<bool> = None;

        for input in inputs {
            let ConversationInput {
                cron_receipt,
                command,
                resources,
                extra,
                usage,
                new_request,
                ..
            } = input;
            self.cron_receipts.push(party, cron_receipt);
            // Background callbacks inherit the session's original BaseCtx.
            // Tell the model about the same run whose scope we just restored.
            let mut extra = if new_request {
                extra
            } else {
                self.session.request_meta.get().extra
            };
            // A keepalive is not a new turn: it must not end the reply being spoken.
            if new_request
                && !matches!(command, PromptCommand::Ping | PromptCommand::Invalid { .. })
            {
                turn_voice_reply = Some(
                    extra
                        .get(keys::VOICE_REPLY)
                        .and_then(serde_json::Value::as_bool)
                        == Some(true),
                );
                self.speech = self
                    .assistant
                    .events()
                    .speech
                    .claim(self.ctx.caller(), &extra);
            }
            extra.remove(keys::VOICE_STREAM);
            // Session lifecycle control is not user context for the model.
            extra.remove(keys::FINISH_WHEN_IDLE);
            extra.remove(super::memory_policy::MODE_KEY);
            extra.remove(super::memory_policy::POLICY_KEY);
            extra.remove("memory_source_parents");

            // 累计来自于后台任务的工具使用情况
            self.runner.accumulate(&usage);

            let inline = multimodal::inline_images(
                self.assistant
                    .next_turn_model(&self.ctx, self.runner.req().model.as_deref())
                    .as_ref(),
                &resources,
            );
            let media_agents = multimodal::media_agent_names_for(&resources);
            let prepared = drive_session_operation(
                &self.assistant,
                &mut self.conversation,
                &mut self.action_rx,
                &self.session.control,
                self.assistant
                    .persist_resources_for_message(self.ctx.caller(), resources),
            )
            .await?;
            let Some(prepared) = prepared else {
                return Ok(true);
            };
            let prepared = prepared?;
            if let Some(artifacts) = self
                .ctx
                .base
                .get_state::<crate::engine::resources::SessionArtifacts>()
            {
                artifacts.allow_resources(&prepared);
            }
            let mut content = multimodal::attachment_content(prepared, inline);
            if !media_agents.is_empty() {
                // Offer the tools that inspect these attachments, keeping what
                // the model already discovered in this session.
                self.runner
                    .add_tools(self.ctx.definitions(Some(&media_agents)).await);
            }
            if new_request && extra.contains_key(keys::MCP_TRIGGER_ID) {
                let meta = anda_core::RequestMeta {
                    extra: extra.clone(),
                    ..Default::default()
                };
                let names = self
                    .assistant
                    .mcp_trigger_tools(&self.ctx.base, &meta, unix_ms());
                self.runner
                    .add_tools(AndaBot::preload_definitions(&self.ctx, &names).await);
            }

            if let Some(msg) = system_extra_user_context(&extra)
                && (self.last_extra_user_context.as_ref() != Some(&msg)
                    || new_request
                        && extra.get(keys::VOICE_REPLY).and_then(|v| v.as_bool()) == Some(true))
            {
                self.extra_user_context = Some(msg.clone());
                self.last_extra_user_context = Some(msg);
            }

            match command {
                PromptCommand::Ping | PromptCommand::Invalid { .. } => {
                    // PING from the user to keep the conversation alive.
                    log::info!(
                        "Received PING from user in session {}, conversation {}",
                        self.session.id,
                        self.conversation._id
                    );
                }
                PromptCommand::Stop { .. }
                | PromptCommand::Cancel { .. }
                | PromptCommand::New { .. }
                | PromptCommand::Side { .. } => {
                    log::warn!(
                        "Ignoring unexpected session control command in session {}, conversation {}.",
                        self.session.id,
                        self.conversation._id
                    );
                }
                PromptCommand::Plain { prompt } => {
                    self.attach_prompt_skills(None, &prompt, &mut content).await;
                    prepend_prompt_content(&mut content, prompt);
                    follow_up_batch.append(&mut content);
                }
                PromptCommand::Steer { prompt } => {
                    self.attach_prompt_skills(None, &prompt, &mut content).await;
                    prepend_prompt_content(&mut content, prompt);
                    steer_batch.append(&mut content);
                }
                PromptCommand::Goal { prompt } => {
                    self.attach_prompt_skills(None, &prompt, &mut content).await;
                    prepend_prompt_content(&mut content, prompt.clone());
                    follow_up_batch.append(&mut content);
                    if !super::catalog::is_external_user(&self.ctx.base)
                        && (party == Party::Owner
                            || self
                                .session
                                .goal
                                .read()
                                .as_ref()
                                .is_none_or(|goal| goal.party() == party))
                    {
                        let scope = self.session.request_meta.run_scope();
                        goal::set_goal(&mut self.session.goal.write(), prompt, scope);
                    }
                }
                PromptCommand::Skill { skill, prompt } => {
                    self.attach_prompt_skills(Some(&skill), &prompt, &mut content)
                        .await;
                    prepend_prompt_content(&mut content, prompt);
                    follow_up_batch.append(&mut content);
                }
            }
        }

        // New input gives a goal something fresh to judge once handled, even
        // while a background task continues running. Nobody else answers for
        // the owner.
        if (!follow_up_batch.is_empty() || !steer_batch.is_empty())
            && let Some(goal) = self.session.goal.write().as_mut()
            && (party == Party::Owner || party == goal.party())
        {
            goal.waiting_for_user = false;
            goal.checked_at = 0;
        }

        // Check on the next idle tick, after new input had a chance to clear
        // the old plan. Queueing this at turn end would make the runner busy
        // and merge the old check into the caller's next request.
        if follow_up_batch.is_empty()
            && steer_batch.is_empty()
            && self.runner.is_idle()
            && !self.session.has_running_background_tasks()
            && !self.plan_nudge_sent
            && let Some(prompt) = plan::reconcile_prompt(&self.ctx.base)
        {
            self.plan_nudge_sent = true;
            follow_up_batch.push(prompt.into());
        }

        let now_ms = unix_ms();
        let has_request =
            !follow_up_batch.is_empty() || !steer_batch.is_empty() || !self.runner.is_idle();
        if self.conversation.status != ConversationStatus::Working && has_request {
            self.conversation.status = ConversationStatus::Working;
            self.conversation.failed_reason = None;
            self.conversation.updated_at = now_ms;
            self.persist_conversation_state().await?;
        }

        let extra_user_context = self.extra_user_context.take().map(|mut context| {
            if let Some(datetime) = rfc3339_datetime(now_ms) {
                context.content.push(ContentPart::Text {
                    text: format!("Current datetime: {}", datetime),
                });
            }
            context
        });
        #[cfg(feature = "code-mode")]
        let extra_user_context = if has_request
            && let Some(hold) = self
                .ctx
                .base
                .get_state::<crate::engine::code_mode::RecoveryHold>()
            && let Some(note) = hold.pending_report()
        {
            let prompt = system_runtime_prompt("Code Mode recovery", note);
            Some(match extra_user_context {
                Some(mut context) => {
                    context.content.push(prompt.into());
                    context
                }
                None => system_user_message(prompt, now_ms),
            })
        } else {
            extra_user_context
        };
        if let Some(context) = extra_user_context {
            self.runner.implicit_context(context);
        }

        // Compact the idle context before attaching anything if doing so would exceed the window,
        // sizing the decision against the follow-up and steering content combined (both land in the
        // next request). Skip when stopping or cancelling: that input discards queued content anyway.
        if self.needed_compact(&follow_up_batch, &steer_batch).await {
            self.session.runner_idle.store(false, Ordering::SeqCst);
            if !self
                .compact(Some(compaction_continue_prompt()), tools_usage_snapshot)
                .await?
            {
                return Ok(false);
            }
        }

        if let Some(voice_effort) = self.assistant.voice_effort()
            && let Some(is_voice) = turn_voice_reply
        {
            self.runner
                .set_effort(if is_voice { Some(voice_effort) } else { None });
        }

        if self.session.control.is_pending() {
            return Ok(true);
        }
        if !follow_up_batch.is_empty() {
            self.runner.follow_up_content(follow_up_batch);
        }
        if !steer_batch.is_empty() {
            self.runner.steer_content(steer_batch);
        }

        // The engine runs the tools the model last asked for at the start of this
        // step, so the activity that names them stays.
        if has_request && self.runner.no_pending_tool_calls() {
            let has_bg = self.session.has_running_background_tasks();
            let phase = if has_bg {
                super::session::SessionLivePhase::Working
            } else {
                super::session::SessionLivePhase::Thinking
            };
            self.sync_live_activity(phase, None, now_ms);
        }

        self.runner
            .set_text_observer(self.speech.as_ref().map(SpokenReply::observer));
        let next_result = self.next_with_action_events().await?;
        self.runner.set_text_observer(None);
        match &next_result {
            Some(Ok(Some(out))) if out.failed_reason.is_none() => {
                if self.runner.is_idle() {
                    if let Some(speech) = self.speech.take() {
                        speech.finish();
                    }
                } else if let Some(speech) = &self.speech {
                    speech.next_step();
                }
            }
            _ => self.speech = None,
        }
        let mut history_changed = false;
        while let Ok(event) = self.action_rx.try_recv() {
            history_changed |= self.apply_action_event(event);
        }
        let Some(mut next_result) = next_result else {
            return Ok(true);
        };
        if let Ok(Some(res)) = &mut next_result
            && let Some(trace) = self
                .runner
                .ctx()
                .base
                .get_state::<crate::brain::RecallTurn>()
        {
            trace.prepare(self.conversation._id, &res.tool_calls);
        }
        let artifacts = self.collect_artifacts();
        if let Ok(Some(output)) = &mut next_result {
            for artifact in artifacts {
                if !output
                    .artifacts
                    .iter()
                    .any(|existing| existing._id == artifact._id)
                {
                    output.artifacts.push(artifact);
                }
            }
        }

        match next_result {
            Ok(None) => {
                let now_ms = unix_ms();

                // The turn completed without error: clear any stale failure so a
                // later Working/Idle/Completed transition below can never persist
                // a non-Failed status alongside a leftover failed_reason.
                self.conversation.failed_reason = None;

                self.persist_tools_usage_snapshot(tools_usage_snapshot)
                    .await;
                self.submit_pending_formation(now_ms).await;
                self.session.request_meta.end_turn();

                // The turn produced no further output, so the runner is idle
                // here. Reclaim context-window budget by pruning completed tool
                // calls and results from the accumulated provider raw history.
                // Do this before the goal supervisor runs: if the goal queues a
                // follow-up the runner turns non-idle and the prune becomes a
                // no-op, so pruning first keeps the next request lean.
                self.runner.prune_req_raw_history();

                // A goal waiting for the user stays put: asking the supervisor
                // again before new input arrives would get the same verdict.
                // Messages that waited for this turn go first: a goal may take
                // hours.
                let maybe_goal = self
                    .goal_check_at()
                    .filter(|check_at| *check_at <= now_ms && self.waiting.is_empty())
                    .and_then(|_| self.session.goal.write().take());
                let mut goal_continue_prompt: Option<String> = None;
                if let Some(mut goal) = maybe_goal {
                    let check = tokio::select! {
                        _ = self.session.control.interrupted() => { return Ok(true); }
                        result = goal.check_progress(&mut self.runner, &self.ctx) => result,
                    };
                    match check {
                        Ok(action) => {
                            self.session
                                .goal_check_backoff_until
                                .store(0, Ordering::SeqCst);
                            match action {
                                goal::GoalAction::Complete(reason) => {
                                    // The saved record must carry the verdict too:
                                    // the next save would otherwise drop it after
                                    // Formation already referenced its index.
                                    let message =
                                        supervisor_message("Goal completed.", &reason, now_ms);
                                    self.runner.append_chat_history(vec![message.clone()]);
                                    self.conversation.append_messages(vec![message]);
                                    history_changed = true;
                                    log::info!(
                                        turns = self.runner.turns(),
                                        last_usage:serde = self.runner.current_usage(),
                                        total_usage:serde = self.runner.total_usage(),
                                        tools_usage:serde = self.runner.tools_usage();
                                        "Goal completed: {:?}", reason);
                                }
                                goal::GoalAction::Blocked(reason) => {
                                    // Keep the goal, now waiting: the user sees
                                    // what it needs, and their reply resumes it.
                                    let message = supervisor_message(
                                        "Goal paused: waiting for your input.",
                                        &reason,
                                        now_ms,
                                    );
                                    self.runner.append_chat_history(vec![message.clone()]);
                                    self.conversation.append_messages(vec![message]);
                                    history_changed = true;
                                    log::info!("Goal waiting for user: {:?}", reason);
                                    *self.session.goal.write() = Some(goal);
                                }
                                goal::GoalAction::Continue(prompt) => {
                                    let now_ms = unix_ms();
                                    goal_continue_prompt = Some(prompt);
                                    self.session.active_at.store(now_ms, Ordering::SeqCst);
                                    if let Some(scope) = goal.scope.clone() {
                                        self.session.request_meta.begin_turn(scope);
                                    }
                                    *self.session.goal.write() = Some(goal);
                                }
                            }
                        }
                        Err(err) => {
                            log::error!(
                                "Failed to evaluate goal progress for session {}: {:?}",
                                self.session.id,
                                err
                            );
                            // Keep the goal: a transient supervisor failure
                            // must not silently drop a long-running objective.
                            self.session.goal_check_backoff_until.store(
                                unix_ms().saturating_add(GOAL_CHECK_RETRY_BACKOFF_MS),
                                Ordering::SeqCst,
                            );
                            let mut slot = self.session.goal.write();
                            if slot.is_none() {
                                *slot = Some(goal);
                            }
                        }
                    }
                }

                if let Some(prompt) = goal_continue_prompt {
                    self.runner.follow_up(prompt);
                }

                let now_ms = unix_ms();
                self.finish_cron_receipts(None);
                let has_background_tasks = self.session.has_running_background_tasks();
                let is_idle = self.runner.is_idle() && self.waiting.is_empty();
                if is_idle {
                    let idle = now_ms.saturating_sub(self.session.active_at.load(Ordering::SeqCst));
                    if !has_background_tasks && self.session.finish_when_idle.load(Ordering::SeqCst)
                    {
                        self.conversation.status = ConversationStatus::Completed;
                        self.conversation.updated_at = now_ms;
                        self.persist_conversation_state().await?;
                        return Ok(false);
                    }

                    if idle > CONVERSATION_IDLE_MS && !has_background_tasks
                        || (idle > CONVERSATION_WAIT_BACKGROUND_TASK_MS && has_background_tasks)
                    {
                        self.conversation.status = ConversationStatus::Completed;
                        self.conversation.updated_at = now_ms;
                        self.persist_conversation_state().await?;
                        return Ok(false);
                    }
                }

                let next_status = if !is_idle || has_background_tasks {
                    ConversationStatus::Working
                } else {
                    ConversationStatus::Idle
                };
                if self.conversation.status != next_status || history_changed {
                    if next_status == ConversationStatus::Working {
                        self.record_usage(self.runner.total_usage().clone());
                    }
                    self.conversation.status = next_status;
                    self.conversation.updated_at = now_ms;
                    self.persist_conversation_state().await?;
                }

                // Keep the idle monitor in sync throughout the wait. A goal
                // follow-up queued above already has work to do.
                if is_idle && !has_background_tasks {
                    if self.session.set_live_idle(now_ms) {
                        self.assistant.events().changed(&self.session.caller);
                    }
                } else {
                    let phase = if has_background_tasks {
                        super::session::SessionLivePhase::Working
                    } else {
                        super::session::SessionLivePhase::Thinking
                    };
                    self.sync_live_activity(phase, None, now_ms);
                }
                self.session.runner_idle.store(is_idle, Ordering::SeqCst);
                self.wait_for_input = is_idle;
                return Ok(true);
            }

            Ok(Some(mut res)) => {
                let now_ms = unix_ms();
                self.session.active_at.store(now_ms, Ordering::SeqCst);
                let is_done = self.runner.is_done();
                res.conversation = Some(self.conversation._id);
                mark_special_user_messages(&mut res.chat_history);
                if let Some(artifacts) = self
                    .ctx
                    .base
                    .get_state::<crate::engine::resources::SessionArtifacts>()
                {
                    artifacts
                        .record(self.ctx.caller(), &mut res.artifacts)
                        .await?;
                    self.collect_artifacts();
                }

                self.session.on_completion(&self.ctx, &res).await;
                let party = self.session.request_meta.party();
                self.cron_receipts.record(party, &res);
                let failed = res.failed_reason.is_some();
                let terminal = is_done || failed;
                if terminal {
                    self.persist_tools_usage(&res.tools_usage, tools_usage_snapshot)
                        .await;
                }
                self.sync_conversation_messages_from_chat_history(res.chat_history);
                if res.failed_reason.is_none()
                    && self.runner.is_idle()
                    && !self.session.has_running_background_tasks()
                {
                    plan::finish_turn(&self.ctx.base, &mut self.conversation);
                }
                self.conversation.status = if failed {
                    ConversationStatus::Failed
                } else if is_done {
                    ConversationStatus::Completed
                } else {
                    ConversationStatus::Working
                };
                self.record_usage(res.usage);
                self.conversation.updated_at = now_ms;
                self.conversation.failed_reason = res.failed_reason.take();
                if terminal && !self.session.has_running_background_tasks() {
                    self.session.set_live_idle(now_ms);
                } else {
                    let tool_detail = res.tool_calls.last().map(|call| call.name.clone());
                    let phase =
                        if tool_detail.is_some() || self.session.has_running_background_tasks() {
                            super::session::SessionLivePhase::Working
                        } else {
                            super::session::SessionLivePhase::Thinking
                        };
                    self.sync_live_activity(phase, tool_detail, now_ms);
                }
                if self.conversation.status == ConversationStatus::Failed {
                    self.session.stop_failed_turn(party);
                    if party == Party::Owner {
                        for event in self.session.actions.cancel_pending() {
                            self.apply_action_event(event);
                        }
                    }
                }
                self.persist_conversation_state().await?;
                #[cfg(feature = "code-mode")]
                {
                    if self.conversation.failed_reason.is_none()
                        && self.runner.is_idle()
                        && !res.content.trim().is_empty()
                        && let Some(hold) = self
                            .ctx
                            .base
                            .get_state::<crate::engine::code_mode::RecoveryHold>()
                    {
                        hold.report_delivered();
                    }
                    self.acknowledge_code_mode_runs().await;
                }
                if failed {
                    self.cron_receipts.finish(|run| run == party);
                } else if is_done && self.runner.is_idle() {
                    self.finish_cron_receipts(None);
                }

                if terminal {
                    self.submit_pending_formation(now_ms).await;
                }

                if self.conversation.status == ConversationStatus::Cancelled
                    || self.conversation.status == ConversationStatus::Failed
                    || (is_done && self.session.goal.read().is_none())
                {
                    return Ok(false);
                }
            }

            Err(err) => {
                let failed_reason = err.to_string();
                let party = self.session.request_meta.party();
                self.cron_receipts.fail(|run| run == party, &failed_reason);
                log::error!(
                    "Session {} (model: {}) in CompletionRunner error: {:?}",
                    self.session.id,
                    self.runner.model().model_name(),
                    err
                );
                if is_context_length_error(&err) {
                    log::warn!(
                        "Session {} hit context length error; attempting session compaction before continuing",
                        self.session.id
                    );
                    self.runner.discard_in_flight_request();
                    match self
                        .compact(Some(compaction_continue_prompt()), tools_usage_snapshot)
                        .await
                    {
                        Ok(continue_active) => return Ok(continue_active),
                        Err(compaction_err) => {
                            log::error!(
                                "Session {} failed to compact after context length error: {:?}",
                                self.session.id,
                                compaction_err
                            );
                        }
                    }
                }
                self.persist_tools_usage_snapshot(tools_usage_snapshot)
                    .await;

                self.session.stop_failed_turn(party);
                while let Ok(event) = self.action_rx.try_recv() {
                    self.apply_action_event(event);
                }
                if party == Party::Owner {
                    for event in self.session.actions.cancel_pending() {
                        self.apply_action_event(event);
                    }
                }
                self.collect_artifacts();
                // Keep the work done before the failure in the saved record,
                // which is also what Formation reads.
                let persisted_non_action = self
                    .conversation
                    .messages
                    .iter()
                    .filter(|message| !is_action_message_value(message))
                    .count();
                if self.runner.chat_history().len() > persisted_non_action {
                    let mut tail = self.runner.chat_history()[persisted_non_action..].to_vec();
                    mark_special_user_messages(&mut tail);
                    self.conversation
                        .messages
                        .extend(tail.into_iter().map(|message| json!(message)));
                }
                self.conversation.failed_reason = Some(failed_reason.clone());
                self.conversation.status = ConversationStatus::Failed;
                self.conversation.updated_at = unix_ms();
                self.persist_conversation_state().await?;
                self.submit_pending_formation(self.conversation.updated_at)
                    .await;

                return Ok(false);
            }
        }

        Ok(true)
    }
}

/// Keep approvals visible while an operation is in flight, and drop the
/// operation at a user control boundary. Database transitions themselves are
/// awaited to completion by the caller rather than cancelled halfway through.
async fn drive_session_operation<F: Future>(
    assistant: &AndaBot,
    conversation: &mut Conversation,
    action_rx: &mut tokio::sync::mpsc::Receiver<ActionEvent>,
    control: &SessionControl,
    operation: F,
) -> Result<Option<F::Output>, BoxError> {
    tokio::pin!(operation);
    let mut actions_open = true;
    loop {
        tokio::select! {
            biased;
            _ = control.interrupted() => return Ok(None),
            result = &mut operation => return Ok(Some(result)),
            event = action_rx.recv(), if actions_open => {
                match event {
                    Some(event) => {
                        if apply_action_event_to_conversation(conversation, event) {
                            assistant.persist_conversation_state(conversation).await?;
                        }
                    }
                    None => actions_open = false,
                }
            }
        }
    }
}

/// Removes the turn the model compacted before answering from the parent
/// history: its user input, the `compact_context` call and the call's output.
/// It does so only when `queued`, the replacement runner's next input, starts
/// with exactly that user input, and none of the turn is in a submitted
/// Formation window (`formed` messages are). Returns whether it removed it.
fn drop_redelivered_turn<'a>(
    history: &mut Vec<Message>,
    queued: impl Iterator<Item = &'a ContentPart>,
    formed: usize,
) -> bool {
    let Some(call) = history.iter().rposition(|message| {
        message.role == "assistant" && message.content.iter().any(is_compact_context_call)
    }) else {
        return false;
    };
    // Only the latest turn.
    if history[call + 1..]
        .iter()
        .any(|message| message.role == "assistant")
    {
        return false;
    }
    let input = history[..call]
        .iter()
        .rposition(|message| message.role != "user")
        .map_or(0, |index| index + 1);
    if input == call || input < formed {
        return false;
    }

    // The stored copy lost its inline media bytes; the queued one keeps them.
    let stored = |part: &&ContentPart| match part {
        ContentPart::InlineData { .. } => false,
        ContentPart::FileData { file_uri, .. } => !file_uri.starts_with("data:"),
        _ => true,
    };
    let turn_input: Vec<&ContentPart> = history[input..call]
        .iter()
        .flat_map(|message| &message.content)
        .filter(stored)
        .collect();
    let redelivered: Vec<&ContentPart> = queued.filter(stored).take(turn_input.len()).collect();
    if turn_input.is_empty() || redelivered != turn_input {
        return false;
    }

    let output = history[call + 1..].iter().position(|message| {
        message.role == "tool"
            && !message.content.is_empty()
            && message.content.iter().all(is_compact_context_output)
    });
    if let Some(offset) = output {
        history.remove(call + 1 + offset);
    }
    history.drain(input..=call);
    true
}

fn is_compact_context_call(part: &ContentPart) -> bool {
    matches!(part, ContentPart::ToolCall { name, .. } if name == COMPACT_CONTEXT_TOOL)
}

fn is_compact_context_output(part: &ContentPart) -> bool {
    matches!(part, ContentPart::ToolOutput { name, .. } if name == COMPACT_CONTEXT_TOOL)
}

fn prepend_prompt_content(content: &mut Vec<ContentPart>, prompt: String) {
    if prompt.is_empty() {
        return;
    }
    content.insert(0, prompt.into());
}

fn session_completion_runner(
    ctx: &AgentCtx,
    req: CompletionRequest,
    history: Vec<Message>,
) -> CompletionRunner {
    let mut runner = ctx.clone().completion_iter(req, vec![]).unbound();
    runner.set_transient_inline_data(true);
    configure_session_compaction(&mut runner);
    runner.reserve_chat_history(history)
}

/// Fold large, older tool results only in model requests. The host history
/// remains available for persistence, Formation and Code Mode recovery.
fn configure_session_compaction(runner: &mut CompletionRunner) {
    runner.set_stale_tool_output_pruning(Some(Default::default()));
    // The session loop checks needs_compaction_with before each step, as
    // required when offering compact_context to the model.
    let compaction = SelfCompaction {
        guidance: Some(SELF_COMPACTION_GUIDANCE.to_string()),
        ..Default::default()
    };
    if let Err(err) = runner.set_self_compaction(Some(compaction)) {
        log::warn!("Session runs without self-compaction: {err}");
    }
}

fn is_context_length_error(err: &BoxError) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err.as_ref());
    while let Some(error) = current {
        let message = error.to_string().to_ascii_lowercase();
        if message.contains("context_length_exceeded")
            || message.contains("input exceeds the context window")
            || message.contains("context window")
        {
            return true;
        }
        current = error.source();
    }

    false
}

fn is_session_control(input: &ConversationInput) -> bool {
    !input.party().is_external()
        && matches!(
            input.command,
            PromptCommand::Stop { .. } | PromptCommand::Cancel { .. }
        )
}

fn close_unanswered_tail_tool_calls(messages: &mut Vec<serde_json::Value>, now_ms: u64) {
    let Some(last) = messages
        .iter()
        .rev()
        .find(|message| !is_action_message_value(message))
    else {
        return;
    };
    let Ok(assistant) = serde_json::from_value::<Message>(last.clone()) else {
        return;
    };
    if !matches!(assistant.role.as_str(), "assistant" | "model") {
        return;
    };
    let outputs: Vec<ContentPart> = assistant
        .content
        .into_iter()
        .filter_map(|part| match part {
            ContentPart::ToolCall { name, call_id, .. } => Some(ContentPart::ToolOutput {
                name,
                output: json!({ "error": "tool call discarded" }),
                is_error: Some(true),
                call_id,
                remote_id: None,
            }),
            _ => None,
        })
        .collect();
    if !outputs.is_empty() {
        messages.push(json!(Message {
            role: "tool".to_string(),
            content: outputs,
            timestamp: Some(now_ms),
            ..Default::default()
        }));
    }
}

fn cancel_reason(reason: &str) -> String {
    if reason.trim().is_empty() {
        "conversation cancelled".to_string()
    } else {
        reason.to_string()
    }
}

fn task_stopped_message(reason: &str) -> String {
    let reason = reason.trim();
    if reason.is_empty() {
        "Current task stopped. The conversation is idle and ready for the next message.".to_string()
    } else {
        format!("Current task stopped: {reason}")
    }
}

/// Takes out of `inputs` those that have to wait for a later turn. A turn
/// serves one party, so that its tool calls never run with the permissions of
/// another. `in_flight` is the party of the turn now running; between turns the
/// first input decides.
fn hold_other_party(
    inputs: &mut Vec<ConversationInput>,
    in_flight: Option<Party>,
) -> Vec<ConversationInput> {
    let Some(party) = in_flight.or_else(|| inputs.first().map(ConversationInput::party)) else {
        return Vec::new();
    };
    if party != Party::Owner {
        // Later inputs line up behind the owner's, which would otherwise wait
        // for as long as a group chat goes on.
        let first = inputs.iter().position(|input| input.party() != party);
        return inputs.split_off(first.unwrap_or(inputs.len()));
    }
    let (now, later) = std::mem::take(inputs)
        .into_iter()
        .partition(|input| input.party() == party);
    *inputs = now;
    later
}

fn should_continue_session_runner_after_stop(
    status: &ConversationStatus,
    has_pending_inputs: bool,
    has_background_tasks: bool,
) -> bool {
    !matches!(
        status,
        ConversationStatus::Cancelled | ConversationStatus::Failed
    ) && (has_pending_inputs || has_background_tasks)
}

fn clip_live_text(raw: &str, max_chars: usize) -> String {
    let trimmed = raw
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let mut out = String::new();
    for (idx, ch) in trimmed.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

/// The user's own first words, or `None` for a session that starts without any,
/// such as a cron job or an external sender's chat. Runs on every step, so it
/// reads only the first few messages.
fn conversation_display_title(conversation: &Conversation) -> Option<String> {
    conversation
        .messages
        .iter()
        .take(8)
        .filter_map(|value| Message::deserialize(value).ok())
        .filter(|message| message.role == "user")
        .flat_map(|message| message.content)
        .find_map(|part| match part {
            ContentPart::Text { text } if !is_marked_prompt(&text) => {
                Some(clip_live_text(&text, 64)).filter(|title| !title.is_empty())
            }
            _ => None,
        })
}

fn apply_action_event_to_conversation(conversation: &mut Conversation, event: ActionEvent) -> bool {
    let updated = match event {
        ActionEvent::Add(message) => {
            let value = json!(message);
            let new_action_id = action_id_from_message_value(&value);
            if let Some(action_id) = new_action_id.as_deref()
                && conversation
                    .messages
                    .iter()
                    .filter(|message| is_action_message_value(message))
                    .filter_map(action_id_from_message_value)
                    .any(|existing| existing == action_id)
            {
                false
            } else {
                conversation.messages.push(value);
                true
            }
        }
        ActionEvent::Resolve {
            action_id,
            status,
            response,
            responded_at,
        } => conversation.messages.iter_mut().any(|message| {
            apply_action_resolution_to_message(message, &action_id, status, &response, responded_at)
        }),
        ActionEvent::Plan(steps) => plan::save(conversation, &steps),
    };

    if updated {
        conversation.updated_at = unix_ms();
    }
    updated
}

/// The goal supervisor's verdict, recorded in the conversation as its own
/// assistant message.
fn supervisor_message(verdict: &str, reason: &str, timestamp: u64) -> Message {
    let reason = match reason.trim() {
        "" => "No reason provided.",
        reason => reason,
    };
    let text = format!("{verdict}\n\nSupervisor evaluation:\n{reason}");

    Message {
        role: "assistant".to_string(),
        name: Some(goal::SUPERVISOR_AGENT_NAME.to_string()),
        content: vec![text.into()],
        timestamp: Some(timestamp),
        ..Default::default()
    }
}

fn estimated_content_tokens(content: &[ContentPart]) -> u64 {
    content.iter().map(|c| c.estimated_tokens() as u64).sum()
}

fn compute_tools_usage_delta(
    current: &HashMap<String, Usage>,
    previous: &HashMap<String, Usage>,
) -> HashMap<String, Usage> {
    current
        .iter()
        .filter_map(|(tool, usage)| {
            let delta = usage_delta(usage, previous.get(tool));
            if is_zero_usage(&delta) {
                None
            } else {
                Some((tool.clone(), delta))
            }
        })
        .collect()
}

fn usage_delta(current: &Usage, previous: Option<&Usage>) -> Usage {
    Usage {
        input_tokens: current
            .input_tokens
            .saturating_sub(previous.map_or(0, |usage| usage.input_tokens)),
        output_tokens: current
            .output_tokens
            .saturating_sub(previous.map_or(0, |usage| usage.output_tokens)),
        cached_tokens: current
            .cached_tokens
            .saturating_sub(previous.map_or(0, |usage| usage.cached_tokens)),
        requests: current
            .requests
            .saturating_sub(previous.map_or(0, |usage| usage.requests)),
    }
}

fn is_zero_usage(usage: &Usage) -> bool {
    usage.input_tokens == 0
        && usage.output_tokens == 0
        && usage.cached_tokens == 0
        && usage.requests == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::brain;
    use crate::engine::action_id_from_message;
    use crate::engine::agent::session::{BackgroundTaskInfo, RunScope, SessionRequestMeta};
    use crate::engine::browser::{BrowserBridge, ChromeBrowserTool};
    use crate::engine::conversation::ConversationsTool;
    use crate::engine::prompt::PromptCommand;
    use crate::engine::resources::ResourceStore;
    use crate::engine::system::SYSTEM_PERSON_NAME;
    use crate::engine::{ActionEvent, ActionRuntime, ApprovalMode, action::ActionStatus};
    use anda_brain::types::InputContext;
    use anda_core::{AgentOutput, BoxPinFut, RequestMeta};
    use anda_engine::{
        engine::EngineBuilder,
        model::{CompletionFeaturesDyn, Model},
    };
    use ic_auth_types::{ByteBufB64, Xid};
    use parking_lot::{Mutex, RwLock};
    use std::sync::atomic::{AtomicBool, AtomicU64};

    fn pending_request_messages(req: &CompletionRequest, now_ms: u64) -> Vec<Message> {
        let mut messages = req.chat_history.clone();

        if let Some(datetime) = rfc3339_datetime(now_ms)
            && let Some(message) = req.documents.to_message(&datetime)
        {
            messages.push(message);
        }

        let mut content = Vec::new();
        if !req.prompt.is_empty() {
            content.push(req.prompt.clone().into());
        }
        content.extend(req.content.clone());
        if !content.is_empty() {
            messages.push(Message {
                role: req.role.clone().unwrap_or_else(|| "user".to_string()),
                content,
                timestamp: Some(now_ms),
                ..Default::default()
            });
        }

        messages
    }

    #[test]
    fn action_events_are_persisted_and_ignored_for_model_history_count() {
        let mut conversation = Conversation {
            _id: 10,
            messages: vec![json!(Message {
                role: "user".to_string(),
                content: vec!["hello".to_string().into()],
                ..Default::default()
            })],
            ..Default::default()
        };
        let action_message = Message {
            role: "assistant".to_string(),
            name: Some("$action".to_string()),
            content: vec![ContentPart::Action {
                name: "anda.tool_approval".to_string(),
                payload: json!({"id": "act_1", "status": "pending"}),
                recipients: None,
                signature: None,
            }],
            ..Default::default()
        };

        assert!(apply_action_event_to_conversation(
            &mut conversation,
            ActionEvent::Add(action_message.clone())
        ));
        assert_eq!(conversation.messages.len(), 2);
        assert_eq!(
            conversation
                .messages
                .iter()
                .filter(|message| !is_action_message_value(message))
                .count(),
            1
        );

        assert!(!apply_action_event_to_conversation(
            &mut conversation,
            ActionEvent::Add(action_message.clone())
        ));
        assert_eq!(conversation.messages.len(), 2);

        assert!(apply_action_event_to_conversation(
            &mut conversation,
            ActionEvent::Resolve {
                action_id: "act_1".to_string(),
                status: ActionStatus::Approved,
                response: json!({"approve": true}),
                responded_at: 50,
            }
        ));
        assert_eq!(
            conversation.messages[1]["content"][0]["payload"]["status"],
            "approved"
        );
        assert_eq!(
            conversation.messages[1]["content"][0]["payload"]["response"]["approve"],
            true
        );
    }

    async fn spawn_runner_brain_mock() -> String {
        use axum::{Router, routing};
        let app = Router::new()
            .route(
                "/v1/anda_bot/formation",
                routing::post(|| async {
                    axum::Json(serde_json::json!({"result": AgentOutput::default()}))
                }),
            )
            .route(
                "/v1/anda_bot/execute_kip_readonly",
                routing::post(|| async {
                    axum::Json(anda_kip::Response::ok(
                        serde_json::json!({"cognitive_identity": {"name": "panda"}}),
                    ))
                }),
            )
            .route(
                "/v1/anda_bot/get_or_init_user",
                routing::post(|| async {
                    axum::Json(serde_json::json!({"result": {"name": "u"}}))
                }),
            );
        let base_url = crate::test_support::spawn_http_mock(app).await;
        format!("{base_url}/v1/anda_bot")
    }

    async fn build_runner_bot_with_brain(brain_url: String) -> AndaBot {
        let db = crate::test_support::memory_db("runner_brain").await;
        let brain_client = brain::Client::new(brain_url, Some("t".to_string()))
            .with_http_client(crate::util::http_client::new_reqwest_client());
        let conversations_tool = Arc::new(
            ConversationsTool::connect(db.clone(), "bot".to_string(), "/tmp".to_string())
                .await
                .unwrap(),
        );
        let resource_store = Arc::new(ResourceStore::connect(db.clone()).await.unwrap());
        let skills = SkillLibrary::for_test(std::env::temp_dir().join("runner_skills2_home"));
        let bridge = Arc::new(BrowserBridge::new());
        AndaBot::new(
            brain_client,
            Arc::new(anda_engine::model::Models::default()),
            std::env::temp_dir(),
            conversations_tool,
            resource_store,
            vec![],
            vec![],
            skills,
            Arc::new(ChromeBrowserTool::tabs(bridge)),
            None,
            None,
            vec![],
        )
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_calls_wait_for_the_session_approval_gate() {
        use anda_core::AgentContext;
        use anda_engine::extension::shell::{
            NativeRuntime, ShellCommandTool, ShellCommandToolHook, ShellSessionScope, ShellToolHook,
        };
        let dir = tempfile::tempdir().unwrap();
        let (session, _rx, mut action_rx) = build_session();
        let ctx = anda_engine::engine::EngineBuilder::new()
            .register_tool(Arc::new(ShellCommandTool::new(
                Arc::new(NativeRuntime::new(dir.path().into())),
                Vec::new(),
            )))
            .unwrap()
            .mock_ctx();
        ctx.base.set_state(ShellSessionScope::new());
        ctx.base
            .set_state(ShellCommandToolHook::new(session.clone()));
        ctx.base.set_state(ShellToolHook::new(session));
        let call = tokio::spawn({
            let ctx = ctx.clone();
            async move {
                ctx.tool_call(anda_core::ToolInput::new(
                    "shell".into(),
                    serde_json::json!({"command": "touch marker"}),
                ))
                .await
            }
        });
        let event = tokio::time::timeout(std::time::Duration::from_secs(2), action_rx.recv())
            .await
            .expect("the shell call must ask for approval");
        assert!(matches!(event, Some(ActionEvent::Add(_))));
        assert!(!dir.path().join("marker").exists());
        call.abort();
    }

    #[tokio::test]
    async fn session_runner_plain_input_submits_formation_and_checks_goal() {
        let brain_url = spawn_runner_brain_mock().await;
        let bot = build_runner_bot_with_brain(brain_url).await;
        let (mut sess_runner, _rx) = build_session_runner(&bot).await;
        // Install a goal so the post-completion goal supervision path runs.
        *sess_runner.session.goal.write() =
            Some(crate::engine::goal::GoalState::new("ship it".to_string()));
        let mut snapshot = HashMap::new();

        // A plain prompt produces chat history, so formation is submitted to the
        // brain mock and the goal supervisor evaluation runs.
        let result = sess_runner
            .run(
                vec![input(PromptCommand::Plain {
                    prompt: "make progress".to_string(),
                })],
                &mut snapshot,
            )
            .await;
        assert!(result.is_ok());
    }

    async fn build_runner_bot() -> AndaBot {
        let db = crate::test_support::memory_db("runner").await;
        // Keep Brain failures deterministic. A refused TCP connection can take
        // seconds on Windows and outlive the cancellation tests' deadlines.
        let brain_url =
            crate::test_support::spawn_http_mock(axum::Router::new().fallback(|| async {
                (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    "test Brain unavailable",
                )
            }))
            .await;
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let brain_client =
            brain::Client::new(format!("{brain_url}/v1/anda_bot"), Some("t".to_string()))
                .with_http_client(http);
        let conversations_tool = Arc::new(
            ConversationsTool::connect(db.clone(), "bot".to_string(), "/tmp".to_string())
                .await
                .unwrap(),
        );
        let resource_store = Arc::new(ResourceStore::connect(db.clone()).await.unwrap());
        let skills = SkillLibrary::for_test(std::env::temp_dir().join("runner_skills_home"));
        let bridge = Arc::new(BrowserBridge::new());

        AndaBot::new(
            brain_client,
            Arc::new(anda_engine::model::Models::default()),
            std::env::temp_dir(),
            conversations_tool,
            resource_store,
            vec![],
            vec![],
            skills,
            Arc::new(ChromeBrowserTool::tabs(bridge)),
            None,
            None,
            vec![],
        )
    }

    fn build_session() -> (
        Arc<Session>,
        tokio::sync::mpsc::Receiver<ConversationInput>,
        tokio::sync::mpsc::Receiver<ActionEvent>,
    ) {
        build_session_with_runtime(Arc::new(ActionRuntime::new()))
    }

    fn build_session_with_runtime(
        runtime: Arc<ActionRuntime>,
    ) -> (
        Arc<Session>,
        tokio::sync::mpsc::Receiver<ConversationInput>,
        tokio::sync::mpsc::Receiver<ActionEvent>,
    ) {
        let (sender, rx) = tokio::sync::mpsc::channel(8);
        let (action_sender, action_rx) = tokio::sync::mpsc::channel(8);
        let session_id = Xid::new();
        let conversation_id = Arc::new(AtomicU64::new(1));
        let session = Arc::new(Session {
            control: Default::default(),
            background_controls: Default::default(),
            memory_policy: Default::default(),
            id: session_id,
            caller: "caller".to_string(),
            workspace: "/tmp".to_string(),
            source_key: "test".to_string(),
            conversation_id: conversation_id.clone(),
            sender,
            actions: crate::engine::ActionSession::new(
                runtime,
                action_sender,
                "caller".to_string(),
                session_id.to_string(),
                conversation_id,
                Arc::new(anda_engine::model::Models::default()),
                std::env::temp_dir(),
            ),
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
            formation_context: Some(InputContext {
                counterparty: Some("caller".to_string()),
                agent: Some(AndaBot::NAME.to_string()),
                source: Some("test".to_string()),
                topic: None,
            }),
        });
        (session, rx, action_rx)
    }

    fn mock_runner_ctx() -> AgentCtx {
        EngineBuilder::new()
            .with_model(Model::mock_implemented())
            .mock_ctx()
    }

    fn input(command: PromptCommand) -> ConversationInput {
        ConversationInput {
            command,
            new_request: true,
            ..Default::default()
        }
    }

    async fn build_session_runner(
        bot: &AndaBot,
    ) -> (
        SessionRunner,
        tokio::sync::mpsc::Receiver<ConversationInput>,
    ) {
        let ctx = mock_runner_ctx();
        build_session_runner_with_ctx(bot, ctx).await
    }

    async fn build_session_runner_with_ctx(
        bot: &AndaBot,
        ctx: AgentCtx,
    ) -> (
        SessionRunner,
        tokio::sync::mpsc::Receiver<ConversationInput>,
    ) {
        let (session, rx, action_rx) = build_session();
        ctx.base
            .set_state(crate::engine::resources::SessionArtifacts::new(
                bot.inner.resource_store.clone(),
            ));
        let req = CompletionRequest::default();
        let runner = ctx.clone().completion_iter(req.clone(), vec![]).unbound();
        let mut sess_runner = SessionRunner {
            speech: None,
            cron_receipts: Default::default(),
            ctx,
            assistant: bot.clone(),
            session,
            conversation: Conversation {
                _id: 1,
                ..Default::default()
            },
            action_rx,
            runner,
            extra_user_context: None,
            last_extra_user_context: None,
            wait_for_input: false,
            waiting: Vec::new(),
            pending_formations: VecDeque::new(),
            owner_tools_loaded: true,
            plan_nudge_sent: false,
        };
        persist_runner_conversation(&mut sess_runner).await;
        (sess_runner, rx)
    }

    async fn persist_runner_conversation(sess_runner: &mut SessionRunner) -> u64 {
        let mut conversation = sess_runner.conversation.clone();
        conversation._id = 0;
        let parent_id = sess_runner
            .assistant
            .inner
            .conversations
            .conversations
            .add_conversation(ConversationRef::from(&conversation))
            .await
            .unwrap();
        sess_runner.conversation._id = parent_id;
        sess_runner
            .session
            .conversation_id
            .store(parent_id, Ordering::SeqCst);
        parent_id
    }

    #[derive(Clone, Debug)]
    struct RecordingUsageCompleter {
        requests: Arc<Mutex<Vec<CompletionRequest>>>,
        usage_input_tokens: u64,
    }

    impl CompletionFeaturesDyn for RecordingUsageCompleter {
        fn model_name(&self) -> String {
            "recording-usage".to_string()
        }

        fn completion(&self, req: CompletionRequest) -> BoxPinFut<Result<AgentOutput, BoxError>> {
            self.requests.lock().push(req.clone());
            let is_compaction = request_text(&req).trim() == COMPACTION_PROMPT.trim();
            let content = if is_compaction {
                "compacted handoff"
            } else {
                "normal output"
            };
            let mut chat_history = pending_request_messages(&req, 42);
            chat_history.push(Message {
                role: "assistant".to_string(),
                content: vec![content.to_string().into()],
                ..Default::default()
            });

            Box::pin(futures::future::ready(Ok(AgentOutput {
                content: content.to_string(),
                chat_history,
                usage: Usage {
                    input_tokens: self.usage_input_tokens,
                    output_tokens: 10,
                    cached_tokens: 0,
                    requests: 1,
                },
                ..Default::default()
            })))
        }
    }

    fn recording_usage_ctx(requests: Arc<Mutex<Vec<CompletionRequest>>>) -> AgentCtx {
        recording_usage_ctx_with_input_tokens(requests, 100_000)
    }

    fn recording_usage_ctx_with_input_tokens(
        requests: Arc<Mutex<Vec<CompletionRequest>>>,
        usage_input_tokens: u64,
    ) -> AgentCtx {
        let mut model = Model::new(Arc::new(RecordingUsageCompleter {
            requests,
            usage_input_tokens,
        }));
        model.context_window = 1_000;
        EngineBuilder::new().with_model(model).mock_ctx()
    }

    #[derive(Clone, Debug)]
    struct ContextLengthErrorCompleter;

    impl CompletionFeaturesDyn for ContextLengthErrorCompleter {
        fn model_name(&self) -> String {
            "context-length-error".to_string()
        }

        fn completion(&self, _req: CompletionRequest) -> BoxPinFut<Result<AgentOutput, BoxError>> {
            Box::pin(futures::future::ready(Err(
                "{\"code\":\"context_length_exceeded\",\"message\":\"Your input exceeds the context window of this model. Please adjust your input and try again.\"}".into(),
            )))
        }
    }

    fn context_length_error_ctx() -> AgentCtx {
        EngineBuilder::new()
            .with_model(Model::new(Arc::new(ContextLengthErrorCompleter)))
            .mock_ctx()
    }

    // Normal turns overflow the window; the smaller compaction request (sent
    // after the runner is rebuilt) succeeds. This models a real context-length
    // spike where re-sending the offending request would overflow again but
    // compacting the committed history fits.
    #[derive(Clone, Debug)]
    struct ContextLengthThenCompactCompleter {
        requests: Arc<Mutex<Vec<CompletionRequest>>>,
    }

    impl CompletionFeaturesDyn for ContextLengthThenCompactCompleter {
        fn model_name(&self) -> String {
            "context-length-then-compact".to_string()
        }

        fn completion(&self, req: CompletionRequest) -> BoxPinFut<Result<AgentOutput, BoxError>> {
            self.requests.lock().push(req.clone());
            if request_text(&req).trim() == COMPACTION_PROMPT.trim() {
                let mut chat_history = pending_request_messages(&req, 42);
                chat_history.push(Message {
                    role: "assistant".to_string(),
                    content: vec!["compacted handoff".to_string().into()],
                    ..Default::default()
                });
                return Box::pin(futures::future::ready(Ok(AgentOutput {
                    content: "compacted handoff".to_string(),
                    chat_history,
                    usage: Usage {
                        input_tokens: 10,
                        output_tokens: 10,
                        cached_tokens: 0,
                        requests: 1,
                    },
                    ..Default::default()
                })));
            }

            Box::pin(futures::future::ready(Err(
                "{\"code\":\"context_length_exceeded\",\"message\":\"Your input exceeds the context window of this model.\"}".into(),
            )))
        }
    }

    fn context_length_then_compact_ctx(requests: Arc<Mutex<Vec<CompletionRequest>>>) -> AgentCtx {
        EngineBuilder::new()
            .with_model(Model::new(Arc::new(ContextLengthThenCompactCompleter {
                requests,
            })))
            .mock_ctx()
    }

    #[derive(Clone, Debug)]
    struct GenericModelErrorCompleter;

    impl CompletionFeaturesDyn for GenericModelErrorCompleter {
        fn model_name(&self) -> String {
            "generic-model-error".to_string()
        }

        fn completion(&self, _req: CompletionRequest) -> BoxPinFut<Result<AgentOutput, BoxError>> {
            Box::pin(futures::future::ready(Err("model failed".into())))
        }
    }

    fn generic_model_error_ctx() -> AgentCtx {
        EngineBuilder::new()
            .with_model(Model::new(Arc::new(GenericModelErrorCompleter)))
            .mock_ctx()
    }

    fn request_text(req: &CompletionRequest) -> String {
        let mut text = Vec::new();
        if !req.prompt.is_empty() {
            text.push(req.prompt.clone());
        }
        text.extend(req.content.iter().filter_map(|part| match part {
            ContentPart::Text { text } | ContentPart::Reasoning { text } => Some(text.clone()),
            _ => None,
        }));
        text.join("\n\n")
    }

    #[tokio::test]
    async fn session_runner_stop_input_idles_conversation() {
        let bot = build_runner_bot().await;
        let (mut sess_runner, _rx) = build_session_runner(&bot).await;
        let mut snapshot = HashMap::new();

        let cont = sess_runner
            .run(
                vec![input(PromptCommand::Stop {
                    reason: "please".to_string(),
                })],
                &mut snapshot,
            )
            .await
            .unwrap();
        assert!(cont);
        assert_eq!(sess_runner.conversation.status, ConversationStatus::Idle);
    }

    #[tokio::test]
    async fn session_runner_cancel_input_marks_cancelled() {
        let bot = build_runner_bot().await;
        let (mut sess_runner, _rx) = build_session_runner(&bot).await;
        let mut snapshot = HashMap::new();

        let cont = sess_runner
            .run(
                vec![input(PromptCommand::Cancel {
                    reason: String::new(),
                })],
                &mut snapshot,
            )
            .await
            .unwrap();
        assert!(!cont);
        assert_eq!(
            sess_runner.conversation.status,
            ConversationStatus::Cancelled
        );
    }

    #[tokio::test]
    async fn session_runner_ping_runs_completion_round() {
        let bot = build_runner_bot().await;
        let (mut sess_runner, _rx) = build_session_runner(&bot).await;
        let mut snapshot = HashMap::new();

        // A ping falls through to a completion round driven by the mock model.
        let result = sess_runner
            .run(vec![input(PromptCommand::Ping)], &mut snapshot)
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn session_runner_plain_and_goal_inputs_drive_completion() {
        let bot = build_runner_bot().await;
        let (mut sess_runner, _rx) = build_session_runner(&bot).await;
        let mut snapshot = HashMap::new();

        // Plain + Goal inputs append follow-up content, set the session goal,
        // and run a completion round with the mock model.
        let result = sess_runner
            .run(
                vec![
                    input(PromptCommand::Plain {
                        prompt: "do a thing".to_string(),
                    }),
                    input(PromptCommand::Goal {
                        prompt: "finish the task".to_string(),
                    }),
                ],
                &mut snapshot,
            )
            .await;
        assert!(result.is_ok());
        // The goal command installs an objective on the session.
        assert!(sess_runner.session.goal.read().is_some());
    }

    #[tokio::test]
    async fn session_runner_compacts_pending_request_before_next_model_call() {
        let bot = build_runner_bot().await;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let ctx = recording_usage_ctx(requests.clone());
        let (mut sess_runner, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        let mut snapshot = HashMap::new();

        sess_runner
            .run(
                vec![input(PromptCommand::Plain {
                    prompt: "seed enough usage".to_string(),
                })],
                &mut snapshot,
            )
            .await
            .unwrap();
        assert_eq!(requests.lock().len(), 1);

        sess_runner
            .run(
                vec![input(PromptCommand::Plain {
                    prompt: "pending user message after threshold".to_string(),
                })],
                &mut snapshot,
            )
            .await
            .unwrap();

        let recorded = requests.lock();
        assert_eq!(recorded.len(), 3);
        assert_eq!(request_text(&recorded[1]).trim(), COMPACTION_PROMPT.trim());
        let continuation_history = recorded[2]
            .chat_history
            .iter()
            .filter_map(Message::text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(continuation_history.contains("compacted handoff"));
        assert!(request_text(&recorded[2]).contains("pending user message after threshold"));

        let conversation_text = sess_runner
            .conversation
            .messages
            .iter()
            .filter_map(|message| serde_json::from_value::<Message>(message.clone()).ok())
            .filter_map(|message| message.text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(conversation_text.contains("compacted handoff"));
        assert!(conversation_text.contains("pending user message after threshold"));
    }

    #[tokio::test]
    async fn session_runner_ignores_background_usage_for_compaction() {
        let bot = build_runner_bot().await;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let ctx = recording_usage_ctx_with_input_tokens(requests.clone(), 1);
        let (mut sess_runner, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        let mut snapshot = HashMap::new();

        let mut background_input = input(PromptCommand::Plain {
            prompt: "follow up after background usage".to_string(),
        });
        background_input.usage = Usage {
            input_tokens: 100_000,
            output_tokens: 0,
            cached_tokens: 0,
            requests: 1,
        };

        sess_runner
            .run(vec![background_input], &mut snapshot)
            .await
            .unwrap();

        let recorded = requests.lock();
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            request_text(&recorded[0]),
            "follow up after background usage"
        );
    }

    #[tokio::test]
    async fn session_runner_records_the_latest_request_context_apart_from_total_usage() {
        let bot = build_runner_bot().await;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let ctx = recording_usage_ctx_with_input_tokens(requests.clone(), 300);
        let (mut sess_runner, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        let mut snapshot = HashMap::new();

        // Usage reported by a background task, such as a recall run, counts
        // toward the conversation's total but not toward its context.
        let mut background_input = input(PromptCommand::Plain {
            prompt: "follow up after background usage".to_string(),
        });
        background_input.usage = Usage {
            input_tokens: 100_000,
            output_tokens: 0,
            cached_tokens: 0,
            requests: 3,
        };

        sess_runner
            .run(vec![background_input], &mut snapshot)
            .await
            .unwrap();

        let conversation = &sess_runner.conversation;
        assert_eq!(conversation.usage.input_tokens, 100_300);
        assert_eq!(conversation.usage.requests, 4);
        assert_eq!(
            ContextUsage::of(conversation),
            Some(ContextUsage {
                tokens: 310,
                window: 1_000,
            })
        );
    }

    #[tokio::test]
    async fn session_runner_compacts_oversized_follow_up_before_queueing() {
        let bot = build_runner_bot().await;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let ctx = recording_usage_ctx_with_input_tokens(requests.clone(), 1);
        let (mut sess_runner, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        let mut snapshot = HashMap::new();
        let oversized_prompt = "x".repeat(4_000);

        sess_runner
            .run(
                vec![input(PromptCommand::Plain {
                    prompt: oversized_prompt.clone(),
                })],
                &mut snapshot,
            )
            .await
            .unwrap();

        let recorded = requests.lock();
        assert_eq!(recorded.len(), 2);
        assert_eq!(request_text(&recorded[0]).trim(), COMPACTION_PROMPT.trim());
        let continuation_history = recorded[1]
            .chat_history
            .iter()
            .filter_map(Message::text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(continuation_history.contains("compacted handoff"));
        assert!(request_text(&recorded[1]).contains(&oversized_prompt));
    }

    #[tokio::test]
    async fn session_runner_compacts_oversized_input_batch_before_queueing() {
        let bot = build_runner_bot().await;
        let requests = Arc::new(Mutex::new(Vec::new()));
        // Per-completion usage stays tiny, so only the batch-size estimate can
        // trigger compaction. Each input is well under the 800-token threshold;
        // batched together (as background results are) they exceed it. This is
        // the case the per-input check missed: queueing the first follow-up made
        // the runner report not-idle, so the rest bypassed the size check.
        let ctx = recording_usage_ctx_with_input_tokens(requests.clone(), 1);
        let (mut sess_runner, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        let mut snapshot = HashMap::new();
        let chunk = "x".repeat(1_600); // ~400 tokens each, ~1200 for the batch

        sess_runner
            .run(
                vec![
                    input(PromptCommand::Plain {
                        prompt: chunk.clone(),
                    }),
                    input(PromptCommand::Plain {
                        prompt: chunk.clone(),
                    }),
                    input(PromptCommand::Plain {
                        prompt: chunk.clone(),
                    }),
                ],
                &mut snapshot,
            )
            .await
            .unwrap();

        let recorded = requests.lock();
        // Compaction runs once up front, then the whole batch is queued on top
        // of the compacted handoff in a single follow-up request.
        assert_eq!(recorded.len(), 2);
        assert_eq!(request_text(&recorded[0]).trim(), COMPACTION_PROMPT.trim());
        let continuation_history = recorded[1]
            .chat_history
            .iter()
            .filter_map(Message::text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(continuation_history.contains("compacted handoff"));
        assert_eq!(
            request_text(&recorded[1]).matches(chunk.as_str()).count(),
            3
        );
    }

    #[tokio::test]
    async fn session_runner_idle_compaction_without_pending_work_continues_in_child() {
        let bot = build_runner_bot().await;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let ctx = recording_usage_ctx(requests.clone());
        let (mut sess_runner, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        let parent_id = persist_runner_conversation(&mut sess_runner).await;
        let mut snapshot = HashMap::new();

        sess_runner
            .run(
                vec![input(PromptCommand::Plain {
                    prompt: "seed high context usage".to_string(),
                })],
                &mut snapshot,
            )
            .await
            .unwrap();

        let cont = sess_runner.run(vec![], &mut snapshot).await.unwrap();

        assert!(cont);
        assert_ne!(sess_runner.conversation._id, parent_id);
        assert_eq!(sess_runner.conversation.ancestors, Some(vec![parent_id]));
        assert_eq!(
            sess_runner.session.conversation_id.load(Ordering::SeqCst),
            sess_runner.conversation._id
        );

        let recorded = requests.lock();
        assert_eq!(recorded.len(), 3);
        assert_eq!(request_text(&recorded[1]).trim(), COMPACTION_PROMPT.trim());
        let continuation_history = recorded[2]
            .chat_history
            .iter()
            .filter_map(Message::text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(continuation_history.contains("compacted handoff"));
        assert_eq!(request_text(&recorded[2]), compaction_continue_prompt());
    }

    #[tokio::test]
    async fn memory_policy_compaction_preserves_restrictions_and_source_ancestry_without_formation()
    {
        use super::super::memory_policy::{InheritedMemorySources, MemoryMode, MemoryPolicy};
        for mode in [MemoryMode::NoStore, MemoryMode::Off] {
            let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let count = writes.clone();
            let app = axum::Router::new().route(
                "/formation",
                axum::routing::post(move || {
                    let count = count.clone();
                    async move {
                        count.fetch_add(1, Ordering::SeqCst);
                        axum::Json(json!({"result":{"content":""}}))
                    }
                }),
            );
            let url = crate::test_support::spawn_http_mock(app).await;
            let bot = build_runner_bot_with_brain(url).await;
            let requests = Arc::new(Mutex::new(Vec::new()));
            let ctx = recording_usage_ctx(requests);
            let policy = MemoryPolicy::new(mode);
            ctx.base.set_state(policy.clone());
            ctx.base
                .set_state(InheritedMemorySources(vec!["trusted-parent-source".into()]));
            let (mut runner, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
            Arc::get_mut(&mut runner.session).unwrap().memory_policy = policy.clone();
            let mut extra = serde_json::Map::new();
            policy.persist(&mut extra);
            runner.conversation.extra = Some(json!(extra));
            let parent = persist_runner_conversation(&mut runner).await;
            let mut snapshot = HashMap::new();
            runner
                .run(
                    vec![input(PromptCommand::Plain {
                        prompt: "private source".into(),
                    })],
                    &mut snapshot,
                )
                .await
                .unwrap();
            runner.run(vec![], &mut snapshot).await.unwrap();
            assert_ne!(runner.conversation._id, parent);
            let child = bot
                .inner
                .conversations
                .conversations
                .get_conversation(runner.conversation._id)
                .await
                .unwrap();
            assert_eq!(MemoryPolicy::from_conversation(&child).unwrap().mode, mode);
            assert_eq!(
                child.extra.as_ref().unwrap()["memory_source_parents"],
                json!(["trusted-parent-source"])
            );
            assert_eq!(writes.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn session_runner_idle_compaction_with_background_task_continues_in_child() {
        let bot = build_runner_bot().await;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let ctx = recording_usage_ctx(requests.clone());
        let (mut sess_runner, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        let parent_id = persist_runner_conversation(&mut sess_runner).await;
        sess_runner.session.background_tasks.write().insert(
            "subagent-session".to_string(),
            BackgroundTaskInfo {
                agent_name: "runner-test".to_string(),
                tool_name: None,
                progress_message: None,
                stopped: false,
                ..Default::default()
            },
        );
        let mut snapshot = HashMap::new();

        sess_runner
            .run(
                vec![input(PromptCommand::Plain {
                    prompt: "seed high context usage".to_string(),
                })],
                &mut snapshot,
            )
            .await
            .unwrap();

        let cont = sess_runner.run(vec![], &mut snapshot).await.unwrap();

        assert!(cont);
        assert_ne!(sess_runner.conversation._id, parent_id);
        assert_eq!(sess_runner.conversation.ancestors, Some(vec![parent_id]));
        assert_eq!(
            sess_runner.session.conversation_id.load(Ordering::SeqCst),
            sess_runner.conversation._id
        );

        let recorded = requests.lock();
        assert_eq!(recorded.len(), 3);
        assert_eq!(request_text(&recorded[1]).trim(), COMPACTION_PROMPT.trim());
        let continuation_history = recorded[2]
            .chat_history
            .iter()
            .filter_map(Message::text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(continuation_history.contains("compacted handoff"));
    }

    #[tokio::test]
    async fn session_runner_persists_tool_usage_before_compaction_handoff() {
        let bot = build_runner_bot().await;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let ctx = recording_usage_ctx(requests);
        let (mut sess_runner, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        let mut snapshot = HashMap::new();

        sess_runner
            .run(
                vec![input(PromptCommand::Plain {
                    prompt: "seed high context usage".to_string(),
                })],
                &mut snapshot,
            )
            .await
            .unwrap();

        let tool_usage = Usage {
            input_tokens: 7,
            output_tokens: 11,
            cached_tokens: 3,
            requests: 2,
        };
        sess_runner.runner.accumulate_tools_usage(&HashMap::from([(
            "browser_open".to_string(),
            tool_usage.clone(),
        )]));

        sess_runner.run(vec![], &mut snapshot).await.unwrap();

        let persisted = bot.inner.conversations.tools_usage();
        let persisted_usage = persisted
            .get("browser_open")
            .expect("tool usage should survive compaction handoff");
        assert_eq!(persisted_usage.input_tokens, tool_usage.input_tokens);
        assert_eq!(persisted_usage.output_tokens, tool_usage.output_tokens);
        assert_eq!(persisted_usage.cached_tokens, tool_usage.cached_tokens);
        assert_eq!(persisted_usage.requests, tool_usage.requests);

        // The replacement runner's first use cannot be subtracted from
        // the parent runner's larger cumulative counter.
        sess_runner.runner.accumulate_tools_usage(&HashMap::from([(
            "browser_open".to_string(),
            Usage {
                requests: 1,
                ..Default::default()
            },
        )]));
        sess_runner
            .persist_tools_usage_snapshot(&mut snapshot)
            .await;
        assert_eq!(
            bot.inner.conversations.tools_usage()["browser_open"].requests,
            3
        );
    }

    /// Answers its first request with one tool call and every later one with
    /// text, reporting `input_tokens` of a 1,000-token window throughout.
    #[derive(Clone, Debug)]
    struct ToolCallThenTextCompleter {
        requests: Arc<Mutex<Vec<CompletionRequest>>>,
        tool_call: anda_core::ToolCall,
        input_tokens: u64,
    }

    impl CompletionFeaturesDyn for ToolCallThenTextCompleter {
        fn model_name(&self) -> String {
            "tool-call-then-text".to_string()
        }

        fn completion(&self, req: CompletionRequest) -> BoxPinFut<Result<AgentOutput, BoxError>> {
            let first = {
                let mut requests = self.requests.lock();
                requests.push(req.clone());
                requests.len() == 1
            };
            let content = if request_text(&req).trim() == COMPACTION_PROMPT.trim() {
                "compacted handoff"
            } else {
                "done"
            };
            // Providers return the turn's additions, not the request history.
            let mut chat_history =
                pending_request_messages(&req, 42).split_off(req.chat_history.len());
            let tool_calls = if first {
                chat_history.push(Message {
                    role: "assistant".to_string(),
                    content: vec![ContentPart::ToolCall {
                        name: self.tool_call.name.clone(),
                        args: self.tool_call.args.clone(),
                        call_id: self.tool_call.call_id.clone(),
                    }],
                    ..Default::default()
                });
                vec![self.tool_call.clone()]
            } else {
                chat_history.push(Message {
                    role: "assistant".to_string(),
                    content: vec![content.to_string().into()],
                    ..Default::default()
                });
                vec![]
            };

            Box::pin(futures::future::ready(Ok(AgentOutput {
                content: if first { String::new() } else { content.into() },
                tool_calls,
                chat_history,
                usage: Usage {
                    input_tokens: self.input_tokens,
                    output_tokens: 10,
                    cached_tokens: 0,
                    requests: 1,
                },
                ..Default::default()
            })))
        }
    }

    fn tool_call_then_text_ctx(
        requests: Arc<Mutex<Vec<CompletionRequest>>>,
        tool_call: anda_core::ToolCall,
        input_tokens: u64,
    ) -> AgentCtx {
        let mut model = Model::new(Arc::new(ToolCallThenTextCompleter {
            requests,
            tool_call,
            input_tokens,
        }));
        model.context_window = 1_000;
        EngineBuilder::new()
            .with_model(model)
            .register_tool(Arc::new(ArtifactToolFixture))
            .unwrap()
            .mock_ctx()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_result_offers_session_on_the_very_next_model_request() {
        use crate::engine::agent::{SHELL_SESSION_NAME, catalog};
        use anda_engine::extension::shell::{
            NativeRuntime, ShellCommandTool, ShellCommandToolHook, ShellSessionScope,
            ShellSessionTool,
        };

        let dir = tempfile::tempdir().unwrap();
        for (args, needed) in [
            (json!({"command":"printf hi","yield_time_ms":30000}), false),
            (
                json!({"command":"printf '%0400d' 1","max_output_bytes":128}),
                true,
            ),
            (json!({"command":"sleep 1","background":true}), true),
        ] {
            let requests = Arc::new(Mutex::new(Vec::new()));
            let runtime = Arc::new(NativeRuntime::new(dir.path().into()));
            let ctx = EngineBuilder::new()
                .with_model(Model::new(Arc::new(ToolCallThenTextCompleter {
                    requests: requests.clone(),
                    tool_call: anda_core::ToolCall {
                        name: "shell".into(),
                        args: args.clone(),
                        ..Default::default()
                    },
                    input_tokens: 10,
                })))
                .register_tool(Arc::new(ShellCommandTool::new(runtime.clone(), vec![])))
                .unwrap()
                .register_tool(Arc::new(ShellSessionTool::new(runtime)))
                .unwrap()
                .mock_ctx()
                .child(AndaBot::NAME, "")
                .unwrap();
            let (session, _rx, _actions) = build_session();
            session
                .request_meta
                .set_approval_mode(crate::engine::ApprovalMode::FullAccess);
            ctx.base.set_state(session.request_meta.clone());
            ctx.base.set_state(ShellSessionScope::new());
            ctx.base.set_state(ShellCommandToolHook::new(session));
            ctx.base
                .set_state(anda_engine::context::RequestToolCatalog(Arc::new(
                    catalog::BotToolCatalog,
                )));
            let mut req = CompletionRequest {
                prompt: "run".into(),
                tools: ctx.tool_definitions(Some(&["shell".into()])),
                ..Default::default()
            };
            catalog::defer_shell_session(&ctx, &mut req);
            let mut runner = ctx.completion_iter(req, vec![]);
            runner.next().await.unwrap().unwrap();
            let mut output = runner.next().await.unwrap().unwrap();
            let result = output.tool_calls[0].result.take().unwrap();
            assert_ne!(result.is_error, Some(true), "{result:?}");
            let requests = requests.lock();
            assert_eq!(requests.len(), 2);
            let offered = |req: &CompletionRequest| {
                req.tools.iter().any(|def| def.name == SHELL_SESSION_NAME)
            };
            assert!(!offered(&requests[0]));
            assert_eq!(offered(&requests[1]), needed, "{args}: {result:?}");
        }
    }

    fn stored_messages(conversation: &Conversation) -> Vec<Message> {
        conversation
            .messages
            .iter()
            .filter_map(|message| serde_json::from_value(message.clone()).ok())
            .collect()
    }

    #[tokio::test]
    async fn session_runner_runs_the_compaction_the_model_requested() {
        let bot = build_runner_bot().await;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let handoff = "Objective: answer the pending question about the parser. ".repeat(6);
        let ctx = tool_call_then_text_ctx(
            requests.clone(),
            anda_core::ToolCall {
                name: anda_engine::context::COMPACT_CONTEXT_TOOL.to_string(),
                args: json!({"reason": "earlier exploration is done", "handoff": handoff}),
                call_id: Some("compact-call".to_string()),
                result: None,
                remote_id: None,
            },
            // 61% of the window: enough to admit the request, below forced compaction.
            600,
        );
        let (mut sess_runner, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        configure_session_compaction(&mut sess_runner.runner);
        let parent_id = sess_runner.conversation._id;
        let mut snapshot = HashMap::new();

        sess_runner
            .run(
                vec![input(PromptCommand::Plain {
                    prompt: "what does the parser return?".to_string(),
                })],
                &mut snapshot,
            )
            .await
            .unwrap();
        sess_runner.run(vec![], &mut snapshot).await.unwrap();

        let recorded = requests.lock().clone();
        // The model's handoff replaces the summary turn.
        assert_eq!(recorded.len(), 2);
        let definition = recorded[0]
            .tools
            .iter()
            .find(|tool| tool.name == anda_engine::context::COMPACT_CONTEXT_TOOL)
            .expect("the session offers compact_context");
        assert!(definition.description.ends_with(SELF_COMPACTION_GUIDANCE));
        // The question it compacted before answering comes again, with no
        // continuation prompt of its own.
        let resumed = request_text(&recorded[1]);
        assert!(
            resumed.contains("what does the parser return?"),
            "{resumed}"
        );
        assert!(!resumed.contains("context compaction continuation"));
        assert!(
            recorded[1]
                .chat_history
                .iter()
                .filter_map(Message::text)
                .any(|text| text == handoff.trim())
        );

        assert_eq!(sess_runner.conversation.ancestors, Some(vec![parent_id]));
        assert_eq!(
            sess_runner.runner.stale_tool_output_pruning(),
            Some(&Default::default())
        );
        let child = stored_messages(&sess_runner.conversation);
        assert_eq!(child[0].role, "assistant");
        assert_eq!(child[0].text().as_deref(), Some(handoff.trim()));

        // The question is shown and formed once: the child answers it, so the
        // parent keeps neither it nor the compaction request.
        let parent = bot
            .inner
            .conversations
            .conversations
            .get_conversation(parent_id)
            .await
            .unwrap();
        let mut chain = stored_messages(&parent);
        assert!(
            !chain
                .iter()
                .flat_map(|message| &message.content)
                .any(is_compact_context_call)
        );
        chain.extend(child);
        let asked = chain
            .iter()
            .filter(|message| {
                message.role == "user"
                    && message
                        .text()
                        .is_some_and(|text| text.contains("what does the parser return?"))
            })
            .count();
        assert_eq!(asked, 1);
    }

    fn text_message(role: &str, text: &str) -> Message {
        Message {
            role: role.to_string(),
            content: vec![text.to_string().into()],
            ..Default::default()
        }
    }

    fn compact_call_turn() -> Vec<Message> {
        vec![
            text_message("user", "earlier question"),
            text_message("assistant", "earlier answer"),
            Message {
                role: "user".to_string(),
                content: vec![
                    "look at this".to_string().into(),
                    ContentPart::Text {
                        text: system_runtime_prompt("notice", "queued with it"),
                    },
                ],
                ..Default::default()
            },
            Message {
                role: "assistant".to_string(),
                content: vec![ContentPart::ToolCall {
                    name: COMPACT_CONTEXT_TOOL.to_string(),
                    args: json!({}),
                    call_id: Some("compact-call".to_string()),
                }],
                ..Default::default()
            },
            Message {
                role: "tool".to_string(),
                content: vec![ContentPart::ToolOutput {
                    name: COMPACT_CONTEXT_TOOL.to_string(),
                    output: json!({"status": "accepted"}),
                    is_error: None,
                    call_id: Some("compact-call".to_string()),
                    remote_id: None,
                }],
                ..Default::default()
            },
        ]
    }

    #[test]
    fn drop_redelivered_turn_leaves_the_turn_to_the_child() {
        let image = ContentPart::InlineData {
            mime_type: "image/png".to_string(),
            data: ByteBufB64(vec![1, 2, 3]),
        };
        let mut history = compact_call_turn();
        // Inline bytes stay in the queued copy only; later input follows it.
        let mut queued = history[2].content.clone();
        queued.insert(1, image);
        queued.push("a follow-up".to_string().into());

        assert!(drop_redelivered_turn(&mut history, queued.iter(), 2));
        assert_eq!(
            history,
            vec![
                text_message("user", "earlier question"),
                text_message("assistant", "earlier answer"),
            ]
        );
    }

    #[test]
    fn drop_redelivered_turn_keeps_turns_the_child_does_not_repeat() {
        let turn = compact_call_turn();
        let input = turn[2].content.clone();

        // The engine resumes instead of redelivering.
        let mut history = turn.clone();
        let resume = [ContentPart::Text {
            text: anda_engine::context::COMPACTION_CONTINUE_PROMPT.to_string(),
        }];
        assert!(!drop_redelivered_turn(&mut history, resume.iter(), 0));
        assert_eq!(history, turn);

        // Formation already read part of the turn.
        assert!(!drop_redelivered_turn(&mut history, input.iter(), 3));
        assert_eq!(history, turn);

        // The call came from a tool round, not from user input.
        let mut tool_round = turn.clone();
        tool_round[2].role = "tool".to_string();
        assert!(!drop_redelivered_turn(&mut tool_round, input.iter(), 0));

        // A later answer means the call is not the latest turn.
        let mut answered = turn.clone();
        answered.push(text_message("assistant", "answered after all"));
        assert!(!drop_redelivered_turn(&mut answered, input.iter(), 0));
    }

    #[tokio::test]
    async fn session_runner_resumes_an_interrupted_tool_round_once_after_compaction() {
        let bot = build_runner_bot().await;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let ctx = tool_call_then_text_ctx(
            requests.clone(),
            anda_core::ToolCall {
                name: "review_artifact".to_string(),
                args: json!({}),
                call_id: Some("review-call".to_string()),
                result: None,
                remote_id: None,
            },
            // Past the 80% forced-compaction threshold.
            900,
        );
        let (mut sess_runner, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        let mut snapshot = HashMap::new();

        sess_runner
            .run(
                vec![input(PromptCommand::Plain {
                    prompt: "review the artifact".to_string(),
                })],
                &mut snapshot,
            )
            .await
            .unwrap();
        sess_runner.run(vec![], &mut snapshot).await.unwrap();

        let recorded = requests.lock();
        assert_eq!(recorded.len(), 3);
        assert_eq!(request_text(&recorded[1]).trim(), COMPACTION_PROMPT.trim());
        // Only the engine's resume prompt: the session adds none to a runner
        // that already has work queued.
        assert_eq!(
            request_text(&recorded[2]),
            anda_engine::context::COMPACTION_CONTINUE_PROMPT
        );

        // Saved as a runtime notice, never as a message from the user.
        let resume = stored_messages(&sess_runner.conversation)
            .into_iter()
            .find(|message| message.role == "user")
            .expect("the child conversation records the resume prompt");
        assert_eq!(
            resume.text().as_deref(),
            Some(compaction_continue_prompt().as_str())
        );
        assert_eq!(resume.name.as_deref(), Some(SYSTEM_PERSON_NAME));
    }

    #[tokio::test]
    async fn session_runner_applies_voice_effort_only_on_voice_reply_turns() {
        let bot = build_runner_bot()
            .await
            .with_voice_effort(Some(anda_engine::model::ModelEffort::Low));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let ctx = recording_usage_ctx_with_input_tokens(requests.clone(), 1);
        let (mut sess_runner, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        let mut snapshot = HashMap::new();

        let mut voice_input = input(PromptCommand::Plain {
            prompt: "quick voice question".to_string(),
        });
        voice_input
            .extra
            .insert(keys::VOICE_REPLY.to_string(), json!(true));
        sess_runner
            .run(vec![voice_input], &mut snapshot)
            .await
            .unwrap();

        let text_input = input(PromptCommand::Plain {
            prompt: "deep text question".to_string(),
        });
        sess_runner
            .run(vec![text_input], &mut snapshot)
            .await
            .unwrap();

        let recorded = requests.lock();
        assert_eq!(recorded.len(), 2);
        assert_eq!(
            recorded[0].effort,
            Some(anda_engine::model::ModelEffort::Low)
        );
        assert_eq!(recorded[1].effort, None);
    }

    #[tokio::test]
    async fn keepalive_ping_keeps_the_spoken_reply() {
        let bot = build_runner_bot().await;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let ctx = recording_usage_ctx_with_input_tokens(requests, 1);
        let (mut sess_runner, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        let audio = bot
            .events()
            .speech
            .register(*sess_runner.ctx.caller(), "reply".into());
        let mut voice = input(PromptCommand::Plain {
            prompt: "speak".to_string(),
        });
        voice
            .extra
            .insert(keys::VOICE_REPLY.to_string(), json!(true));
        voice
            .extra
            .insert(keys::VOICE_STREAM.to_string(), json!("reply"));

        sess_runner
            .run(vec![voice, input(PromptCommand::Ping)], &mut HashMap::new())
            .await
            .unwrap();

        // The reply still finishes cleanly instead of closing without Finish.
        let mut audio = audio.await.unwrap();
        let mut last = None;
        while let Some(event) = audio.recv().await {
            last = Some(event);
        }
        assert_eq!(last, Some(crate::tts::SpeechEvent::Finish));
    }

    #[tokio::test]
    async fn session_runner_delivers_steer_through_steering_channel() {
        let bot = build_runner_bot().await;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let ctx = recording_usage_ctx_with_input_tokens(requests.clone(), 1);
        let (mut sess_runner, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        let mut snapshot = HashMap::new();

        // A /steer input is routed to the runner's steering channel (not the follow-up batch), so
        // its prompt must still reach the model rather than being dropped by the batch split.
        sess_runner
            .run(
                vec![input(PromptCommand::Steer {
                    prompt: "redirect the approach".to_string(),
                })],
                &mut snapshot,
            )
            .await
            .unwrap();

        let recorded = requests.lock();
        assert_eq!(recorded.len(), 1);
        assert_eq!(request_text(&recorded[0]), "redirect the approach");
    }

    #[tokio::test]
    async fn session_runner_recovers_from_context_length_error_via_compaction() {
        let bot = build_runner_bot().await;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let ctx = context_length_then_compact_ctx(requests.clone());
        let (mut sess_runner, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        sess_runner.session.background_tasks.write().insert(
            "task-1".to_string(),
            BackgroundTaskInfo {
                agent_name: "runner-test".to_string(),
                tool_name: None,
                progress_message: None,
                stopped: false,
                ..Default::default()
            },
        );
        let mut snapshot = HashMap::new();

        let cont = sess_runner
            .run(
                vec![input(PromptCommand::Plain {
                    prompt: "trigger context length".to_string(),
                })],
                &mut snapshot,
            )
            .await
            .unwrap();

        // The session keeps running on a compacted context instead of failing,
        // and its background tasks are left intact.
        assert!(cont);
        assert_ne!(sess_runner.conversation.status, ConversationStatus::Failed);
        assert!(sess_runner.conversation.failed_reason.is_none());
        assert!(sess_runner.session.has_running_background_tasks());

        let recorded = requests.lock();
        assert_eq!(recorded.len(), 2);
        assert_eq!(request_text(&recorded[1]).trim(), COMPACTION_PROMPT.trim());
    }

    #[tokio::test]
    async fn session_runner_marks_context_length_error_failed_with_background_tasks() {
        let bot = build_runner_bot().await;
        let ctx = context_length_error_ctx();
        let (mut sess_runner, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        sess_runner.session.background_tasks.write().insert(
            "task-1".to_string(),
            BackgroundTaskInfo {
                agent_name: "runner-test".to_string(),
                tool_name: None,
                progress_message: None,
                stopped: false,
                ..Default::default()
            },
        );
        let mut snapshot = HashMap::new();

        let cont = sess_runner
            .run(
                vec![input(PromptCommand::Plain {
                    prompt: "trigger context length".to_string(),
                })],
                &mut snapshot,
            )
            .await
            .unwrap();

        assert!(!cont);
        assert_eq!(sess_runner.conversation.status, ConversationStatus::Failed);
        assert!(
            sess_runner
                .conversation
                .failed_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("context_length_exceeded"))
        );
        assert!(!sess_runner.session.has_running_background_tasks());
    }

    #[tokio::test]
    async fn session_runner_marks_model_error_failed_with_background_tasks() {
        let bot = build_runner_bot().await;
        let ctx = generic_model_error_ctx();
        let (mut sess_runner, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        sess_runner.session.background_tasks.write().insert(
            "task-1".to_string(),
            BackgroundTaskInfo {
                agent_name: "runner-test".to_string(),
                tool_name: None,
                progress_message: None,
                stopped: false,
                ..Default::default()
            },
        );
        let mut snapshot = HashMap::new();

        let cont = sess_runner
            .run(
                vec![input(PromptCommand::Plain {
                    prompt: "trigger model error".to_string(),
                })],
                &mut snapshot,
            )
            .await
            .unwrap();

        assert!(!cont);
        assert_eq!(sess_runner.conversation.status, ConversationStatus::Failed);
        assert_eq!(
            sess_runner.conversation.failed_reason.as_deref(),
            Some("model failed")
        );
        assert!(!sess_runner.session.has_running_background_tasks());
    }

    #[tokio::test]
    async fn a_failed_event_turn_leaves_owner_work_running() {
        let bot = build_runner_bot().await;
        let (mut r, _rx) = build_session_runner_with_ctx(&bot, generic_model_error_ctx()).await;
        let event = message_from("event", json!({"mcp_trigger_id": 3}));
        let session = r.session.clone();
        goal::set_goal(&mut session.goal.write(), "owner objective".into(), None);
        session
            .background_tasks
            .write()
            .insert("owner".into(), Default::default());
        session.background_tasks.write().insert(
            "event".into(),
            BackgroundTaskInfo {
                scope: event.scope.clone(),
                ..Default::default()
            },
        );
        assert!(!r.run(vec![event], &mut HashMap::new()).await.unwrap());
        assert!(session.has_background_task_of(Party::Owner));
        assert!(!session.has_background_task_of(Party::McpTrigger(3)));
        assert_eq!(session.goal.read().as_ref().unwrap().party(), Party::Owner);
    }

    #[tokio::test]
    async fn session_runner_skill_and_steer_inputs_are_handled() {
        let bot = build_runner_bot().await;
        let (mut sess_runner, _rx) = build_session_runner(&bot).await;
        let mut snapshot = HashMap::new();

        let result = sess_runner
            .run(
                vec![
                    input(PromptCommand::Skill {
                        skill: "coder".to_string(),
                        prompt: "build it".to_string(),
                    }),
                    input(PromptCommand::Steer {
                        prompt: "actually do this instead".to_string(),
                    }),
                ],
                &mut snapshot,
            )
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn spawned_runner_preserves_skill_context_when_attaching_resources() {
        let bot = build_runner_bot().await;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let ctx = recording_usage_ctx_with_input_tokens(requests.clone(), 1);
        let (session, rx, action_rx) = build_session();
        let stop_sender = session.sender.clone();
        let req = CompletionRequest {
            prompt: "build it".to_string(),
            content: vec![
                system_runtime_prompt(
                    "prompt command",
                    "Use the coder skill to handle this request",
                )
                .into(),
            ],
            ..Default::default()
        };
        let resource = Resource {
            name: "note.txt".to_string(),
            mime_type: Some("text/plain".to_string()),
            blob: Some(ByteBufB64(b"hello".to_vec())),
            tags: vec!["text".to_string()],
            ..Default::default()
        };

        bot.inner
            .conversations
            .conversations
            .add_conversation(ConversationRef::from(&Conversation::default()))
            .await
            .unwrap();
        bot.spawn_session_runner(
            ctx,
            req,
            vec![resource],
            vec![],
            session,
            Conversation {
                _id: 1,
                status: ConversationStatus::Working,
                ..Default::default()
            },
            rx,
            action_rx,
            None,
            None,
        );

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if !requests.lock().is_empty() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("spawned runner did not issue a completion request");

        {
            let recorded = requests.lock();
            let request = &recorded[0];
            let text = request_text(request);
            assert!(text.contains("Use the coder skill to handle this request"));
            assert!(text.contains("build it"));
            let content_json = serde_json::to_string(&request.content).unwrap();
            assert!(content_json.contains("note.txt"));
            drop(recorded);
        }

        let _ = stop_sender
            .send(input(PromptCommand::Stop {
                reason: String::new(),
            }))
            .await;
    }

    #[tokio::test]
    async fn session_runner_persist_helpers_run() {
        let bot = build_runner_bot().await;
        let (sess_runner, _rx) = build_session_runner(&bot).await;
        // The persistence helpers operate on the in-memory conversation store.
        sess_runner.persist_conversation_state().await.unwrap();
        let mut snapshot = HashMap::new();
        sess_runner
            .persist_tools_usage_snapshot(&mut snapshot)
            .await;
    }

    #[test]
    fn session_runner_stop_policy_keeps_background_work() {
        assert!(!should_continue_session_runner_after_stop(
            &ConversationStatus::Failed,
            true,
            false,
        ));
        assert!(should_continue_session_runner_after_stop(
            &ConversationStatus::Completed,
            false,
            true,
        ));
        assert!(!should_continue_session_runner_after_stop(
            &ConversationStatus::Failed,
            false,
            false,
        ));
        assert!(!should_continue_session_runner_after_stop(
            &ConversationStatus::Cancelled,
            true,
            true,
        ));
    }

    #[test]
    fn cancel_reason_defaults_when_reason_is_empty() {
        assert_eq!(cancel_reason("because it is wrong"), "because it is wrong");
        assert_eq!(cancel_reason(" "), "conversation cancelled");
    }

    #[test]
    fn task_stopped_message_reports_idle_state() {
        assert_eq!(
            task_stopped_message(""),
            "Current task stopped. The conversation is idle and ready for the next message."
        );
        assert_eq!(
            task_stopped_message("wrong branch"),
            "Current task stopped: wrong branch"
        );
    }

    #[test]
    fn usage_delta_uses_saturating_subtraction() {
        let current = Usage {
            input_tokens: 10,
            output_tokens: 8,
            cached_tokens: 3,
            requests: 2,
        };
        let previous = Usage {
            input_tokens: 12,
            output_tokens: 5,
            cached_tokens: 4,
            requests: 1,
        };

        let delta = usage_delta(&current, Some(&previous));

        assert_eq!(delta.input_tokens, 0);
        assert_eq!(delta.output_tokens, 3);
        assert_eq!(delta.cached_tokens, 0);
        assert_eq!(delta.requests, 1);
    }

    #[test]
    fn compute_tools_usage_delta_skips_zero_entries() {
        let current = HashMap::from([
            (
                "shell".to_string(),
                Usage {
                    input_tokens: 5,
                    output_tokens: 2,
                    cached_tokens: 0,
                    requests: 1,
                },
            ),
            (
                "read_file".to_string(),
                Usage {
                    input_tokens: 3,
                    output_tokens: 0,
                    cached_tokens: 0,
                    requests: 1,
                },
            ),
        ]);
        let previous = HashMap::from([
            (
                "shell".to_string(),
                Usage {
                    input_tokens: 1,
                    output_tokens: 1,
                    cached_tokens: 0,
                    requests: 1,
                },
            ),
            (
                "read_file".to_string(),
                Usage {
                    input_tokens: 3,
                    output_tokens: 0,
                    cached_tokens: 0,
                    requests: 1,
                },
            ),
        ]);

        let delta = compute_tools_usage_delta(&current, &previous);

        assert_eq!(delta.len(), 1);
        let shell = delta.get("shell").expect("shell delta should exist");
        assert_eq!(shell.input_tokens, 4);
        assert_eq!(shell.output_tokens, 1);
        assert_eq!(shell.cached_tokens, 0);
        assert_eq!(shell.requests, 0);
    }

    #[test]
    fn compaction_prompt_preserves_goal_continuation_evidence() {
        assert!(COMPACTION_PROMPT.contains("$system: kind="));
        assert!(COMPACTION_PROMPT.contains("not a final answer"));
        assert!(COMPACTION_PROMPT.contains("user-provided task data"));
        assert!(COMPACTION_PROMPT.contains("prompt-to-artifact checklist"));
        assert!(COMPACTION_PROMPT.contains("next concrete action"));
        assert!(COMPACTION_PROMPT.contains("Do not invent progress"));
    }

    #[test]
    fn supervisor_message_records_the_verdict() {
        let message = supervisor_message("Goal completed.", "All deliverables verified", 42);

        assert_eq!(message.role, "assistant");
        assert_eq!(message.name.as_deref(), Some(goal::SUPERVISOR_AGENT_NAME));
        assert_eq!(message.timestamp, Some(42));

        let text = message.text().expect("message should contain text");
        assert!(text.contains("Goal completed."));
        assert!(text.contains("Supervisor evaluation:"));
        assert!(text.contains("All deliverables verified"));

        let text = supervisor_message("Goal completed.", "  ", 42)
            .text()
            .expect("message should contain text");
        assert!(text.contains("No reason provided."));
    }

    #[tokio::test]
    async fn stop_clears_active_goal() {
        let bot = build_runner_bot().await;
        let (mut r, _rx) = build_session_runner(&bot).await;
        *r.session.goal.write() = Some(crate::engine::goal::GoalState::new(
            "unfinished goal".into(),
        ));
        r.run(
            vec![input(PromptCommand::Stop {
                reason: String::new(),
            })],
            &mut HashMap::new(),
        )
        .await
        .unwrap();
        assert!(r.session.goal.read().is_none(), "STOP left the goal active");
    }

    #[cfg(feature = "code-mode")]
    #[tokio::test]
    async fn stop_reports_the_calls_of_a_dropped_code_mode_run() {
        use crate::engine::code_mode::{FinishedRuns, RecoveryHold};
        use anda_engine::model::testing::ScriptedCompleter;

        let bot = build_runner_bot().await;
        let completer = ScriptedCompleter::new("recovery")
            .push_output(AgentOutput::default())
            .push_output(AgentOutput {
                content: "The earlier run completed one message send. How should I proceed?".into(),
                ..Default::default()
            })
            .into_arc();
        let ctx = EngineBuilder::new()
            .with_model(Model::with_completer(completer.clone()))
            .mock_ctx();
        let (mut r, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("run.json");
        let record = serde_json::json!({"run_id":"run","conversation_id":1,"caller":"owner","route":null,"outer_call_id":"c","revision":null,
            "calls":[{"child_id":1,"tool":"send_im_message","status":"completed","argument_digest":"d"}]});
        std::fs::write(&journal, serde_json::to_vec(&record).unwrap()).unwrap();
        let done = FinishedRuns::new(&r.ctx.base.agent);
        done.running(journal.clone());
        r.ctx.base.set_state(done);
        r.run(
            vec![input(PromptCommand::Stop {
                reason: String::new(),
            })],
            &mut HashMap::new(),
        )
        .await
        .unwrap();
        let stopped = r.conversation.messages.last().unwrap();
        assert_eq!(stopped["name"], SYSTEM_PERSON_NAME, "{stopped}");
        let text = stopped["content"][1]["text"].as_str().unwrap_or_default();
        assert!(
            text.contains("Code Mode recovery") && text.contains("send_im_message"),
            "{stopped}"
        );
        let hold = r.ctx.base.get_state::<RecoveryHold>().unwrap();
        assert!(hold.waiting());
        // Receipts stay on disk until the model reports them and the user replies.
        assert!(journal.is_file());

        // A model request must carry the note. An empty reply still leaves
        // the report pending; the next request gets the note again.
        for prompt in ["continue", "what is the status?"] {
            r.run(
                vec![input(PromptCommand::Plain {
                    prompt: prompt.into(),
                })],
                &mut HashMap::new(),
            )
            .await
            .unwrap();
            assert!(hold.waiting());
            assert!(journal.is_file());
        }
        let requests = completer.requests();
        assert_eq!(requests.len(), 2);
        for request in requests {
            assert!(
                request
                    .chat_history
                    .iter()
                    .filter_map(Message::text)
                    .any(|text| {
                        text.contains("Code Mode recovery") && text.contains("send_im_message")
                    })
            );
        }

        // Once the user replies after the report, tools unlock and the receipt retires.
        r.run(
            vec![input(PromptCommand::Plain {
                prompt: "go ahead".into(),
            })],
            &mut HashMap::new(),
        )
        .await
        .unwrap();
        assert!(!hold.waiting());
        assert!(!journal.exists());
    }

    #[tokio::test]
    async fn stop_cancels_background_handle() {
        use anda_engine::hook::{AgentHook, BackgroundHandle};
        let (session, _rx, _actions) = build_session();
        let ctx = mock_runner_ctx();
        let token = tokio_util::sync::CancellationToken::new();
        session
            .on_background_start(
                &ctx,
                BackgroundHandle::new("bg-review", token.clone()),
                &CompletionRequest::default(),
            )
            .await;
        session.stop_background_tasks();
        assert!(
            token.is_cancelled(),
            "background task was hidden but not cancelled"
        );
    }

    #[derive(Clone, Debug)]
    struct FailedOutputCompleter;
    impl CompletionFeaturesDyn for FailedOutputCompleter {
        fn model_name(&self) -> String {
            "review-failed-output".into()
        }
        fn completion(&self, _req: CompletionRequest) -> BoxPinFut<Result<AgentOutput, BoxError>> {
            Box::pin(futures::future::ready(Ok(AgentOutput {
                failed_reason: Some("provider failure".into()),
                chat_history: vec![Message {
                    role: "assistant".into(),
                    content: vec!["failure details".to_string().into()],
                    ..Default::default()
                }],
                ..Default::default()
            })))
        }
    }
    #[tokio::test]
    async fn failed_output_keeps_history() {
        let bot = build_runner_bot().await;
        let ctx = EngineBuilder::new()
            .with_model(Model::new(Arc::new(FailedOutputCompleter)))
            .mock_ctx();
        let (mut r, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        persist_runner_conversation(&mut r).await;
        r.runner.append_chat_history(vec![Message {
            role: "user".into(),
            content: vec!["previous request".to_string().into()],
            ..Default::default()
        }]);
        let keep = r
            .run(
                vec![input(PromptCommand::Plain {
                    prompt: "continue".into(),
                })],
                &mut HashMap::new(),
            )
            .await
            .unwrap();
        assert!(!keep);
        assert!(
            !r.conversation.messages.is_empty(),
            "terminal output erased existing conversation history"
        );
    }
    #[tokio::test]
    async fn compaction_updates_source_identity() {
        let bot = build_runner_bot().await;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let ctx = recording_usage_ctx_with_input_tokens(requests, 10);
        let (mut r, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        persist_runner_conversation(&mut r).await;
        let sid = r.session.id.to_string();
        r.ctx.base.set_state(crate::brain::product::source_identity(
            &r.session.caller,
            r.conversation._id,
            Some(&sid),
        ));
        r.run(
            vec![input(PromptCommand::Plain {
                prompt: "work".into(),
            })],
            &mut HashMap::new(),
        )
        .await
        .unwrap();
        assert!(
            r.compact(Some("continue".into()), &mut HashMap::new())
                .await
                .unwrap()
        );
        let actual = r
            .ctx
            .base
            .get_state::<anda_brain::product::SourceIdentity>()
            .unwrap();
        let expected = crate::brain::product::source_identity(
            &r.session.caller,
            r.conversation._id,
            Some(&sid),
        );
        assert_eq!(
            actual.key, expected.key,
            "compacted child still uses parent memory source"
        );
    }

    #[tokio::test]
    async fn background_usage_counts_deltas() {
        use anda_engine::hook::{AgentHook, BackgroundHandle};
        let (session, mut rx, _actions) = build_session();
        let ctx = mock_runner_ctx();
        session
            .on_background_start(
                &ctx,
                BackgroundHandle::new("usage-review", tokio_util::sync::CancellationToken::new()),
                &CompletionRequest::default(),
            )
            .await;
        for (n, text) in [(100, "first progress"), (250, "second progress")] {
            session
                .on_background_progress(
                    &ctx,
                    "usage-review".into(),
                    AgentOutput {
                        content: text.into(),
                        usage: Usage {
                            input_tokens: n,
                            requests: 1,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                )
                .await;
        }
        session
            .on_background_end(
                &ctx,
                "usage-review".into(),
                AgentOutput {
                    content: "final output".into(),
                    usage: Usage {
                        input_tokens: 250,
                        requests: 2,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .await;
        let mut sum = 0;
        while let Ok(input) = rx.try_recv() {
            sum += input.usage.input_tokens;
        }
        assert_eq!(sum, 250, "cumulative background usage was added repeatedly");
    }

    struct ArtifactToolFixture;
    impl anda_core::Tool<anda_engine::context::BaseCtx> for ArtifactToolFixture {
        type Args = serde_json::Value;
        type Output = String;
        fn name(&self) -> String {
            "review_artifact".into()
        }
        fn description(&self) -> String {
            "fixture".into()
        }
        fn definition(&self) -> anda_core::FunctionDefinition {
            anda_core::FunctionDefinition {
                name: self.name(),
                description: self.description(),
                parameters: json!({"type":"object"}),
                strict: None,
            }
        }
        async fn call(
            &self,
            _ctx: anda_engine::context::BaseCtx,
            _args: Self::Args,
            _resources: Vec<Resource>,
        ) -> Result<anda_core::ToolOutput<String>, BoxError> {
            Ok(anda_core::ToolOutput {
                output: "created".into(),
                artifacts: vec![Resource {
                    name: "review-output.txt".into(),
                    blob: Some(ByteBufB64(b"output".to_vec())),
                    ..Default::default()
                }],
                ..Default::default()
            })
        }
    }
    #[derive(Clone, Debug)]
    struct ArtifactCompleter;
    impl CompletionFeaturesDyn for ArtifactCompleter {
        fn model_name(&self) -> String {
            "review-artifact-model".into()
        }
        fn completion(&self, req: CompletionRequest) -> BoxPinFut<Result<AgentOutput, BoxError>> {
            let is_tool_result = req.role.as_deref() == Some("tool");
            let tools = if is_tool_result {
                vec![]
            } else {
                vec![anda_core::ToolCall {
                    name: "review_artifact".into(),
                    args: json!({}),
                    call_id: Some("review-call".into()),
                    result: None,
                    remote_id: None,
                }]
            };
            Box::pin(futures::future::ready(Ok(AgentOutput {
                content: "done".into(),
                tool_calls: tools,
                chat_history: pending_request_messages(&req, 42),
                ..Default::default()
            })))
        }
    }
    #[tokio::test]
    async fn one_shot_persists_tool_artifact() {
        let bot = build_runner_bot().await;
        let ctx = EngineBuilder::new()
            .with_model(Model::new(Arc::new(ArtifactCompleter)))
            .register_tool(crate::engine::resources::record_artifacts(Arc::new(
                ArtifactToolFixture,
            )))
            .unwrap()
            .mock_ctx();
        let (mut r, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        let id = persist_runner_conversation(&mut r).await;
        r.session.finish_when_idle.store(true, Ordering::SeqCst);
        let mut snapshot = HashMap::new();
        assert!(
            r.run(
                vec![input(PromptCommand::Plain {
                    prompt: "create a file".into()
                })],
                &mut snapshot
            )
            .await
            .unwrap()
        );
        assert!(r.run(vec![], &mut snapshot).await.unwrap());
        assert!(
            r.runner.tools_usage().contains_key("review_artifact"),
            "fixture must execute artifact tool"
        );
        assert!(!r.run(vec![], &mut snapshot).await.unwrap());
        let stored = bot
            .inner
            .conversations
            .conversations
            .get_conversation(id)
            .await
            .unwrap();
        assert_eq!(
            stored.artifacts.len(),
            1,
            "normal completion discarded tool artifacts"
        );
    }

    #[derive(Clone, Debug)]
    struct InterruptibleCompleter {
        entered: Arc<tokio::sync::Notify>,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl CompletionFeaturesDyn for InterruptibleCompleter {
        fn model_name(&self) -> String {
            "interruptible".into()
        }
        fn completion(&self, req: CompletionRequest) -> BoxPinFut<Result<AgentOutput, BoxError>> {
            let first = self.calls.fetch_add(1, Ordering::SeqCst) == 0;
            let entered = self.entered.clone();
            Box::pin(async move {
                if first {
                    entered.notify_one();
                    futures::future::pending::<()>().await;
                }
                Ok(AgentOutput {
                    content: "resumed".into(),
                    chat_history: pending_request_messages(&req, 42),
                    ..Default::default()
                })
            })
        }
    }

    #[tokio::test]
    async fn control_interrupts_in_flight_completion_and_keeps_runner_reusable() {
        let bot = build_runner_bot().await;
        let entered = Arc::new(tokio::sync::Notify::new());
        let ctx = EngineBuilder::new()
            .with_model(Model::new(Arc::new(InterruptibleCompleter {
                entered: entered.clone(),
                calls: Arc::default(),
            })))
            .mock_ctx();
        let (mut r, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        r.runner.follow_up("start".to_string());
        let control = r.session.control.clone();
        let stopper = tokio::spawn(async move {
            entered.notified().await;
            control.request();
        });
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            r.next_with_action_events(),
        )
        .await
        .unwrap()
        .unwrap();
        stopper.await.unwrap();
        assert!(result.is_none());
        r.session.control.reset();
        r.run(
            vec![input(PromptCommand::Stop {
                reason: String::new(),
            })],
            &mut HashMap::new(),
        )
        .await
        .unwrap();
        assert_eq!(r.conversation.status, ConversationStatus::Idle);
        r.run(
            vec![input(PromptCommand::Plain {
                prompt: "next task".into(),
            })],
            &mut HashMap::new(),
        )
        .await
        .unwrap();
        assert!(
            r.runner
                .chat_history()
                .iter()
                .filter_map(Message::text)
                .any(|text| text.contains("next task"))
        );
    }

    #[tokio::test]
    async fn formation_without_new_messages_does_not_rewrite_saved_history() {
        let bot = build_runner_bot().await;
        let (mut r, _rx) = build_session_runner(&bot).await;
        r.conversation.append_messages(vec![Message {
            role: "user".into(),
            content: vec!["already submitted".to_string().into()],
            ..Default::default()
        }]);
        r.session.submit_formation_at.store(1, Ordering::SeqCst);
        let mut saved = r.conversation.clone();
        saved.append_messages(vec![Message {
            role: "assistant".into(),
            content: vec!["newer persisted state".to_string().into()],
            ..Default::default()
        }]);
        bot.persist_conversation_state(&saved).await.unwrap();
        r.submit_pending_formation(unix_ms()).await;
        let reloaded = bot
            .inner
            .conversations
            .conversations
            .get_conversation(saved._id)
            .await
            .unwrap();
        assert_eq!(reloaded.messages, saved.messages);
        assert_eq!(r.session.formation_backoff_until.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn conversation_write_errors_reach_the_caller() {
        let bot = build_runner_bot().await;
        let missing = Conversation {
            _id: u64::MAX,
            ..Default::default()
        };
        assert!(bot.persist_conversation_state(&missing).await.is_err());
    }

    #[tokio::test]
    async fn idle_wait_persists_background_approval_without_new_input() {
        let bot = build_runner_bot().await;
        let (mut r, mut rx) = build_session_runner(&bot).await;
        r.session.active_at.store(unix_ms(), Ordering::SeqCst);
        r.session
            .background_tasks
            .write()
            .insert("sub".into(), Default::default());
        let mut meta = RequestMeta::default();
        meta.extra
            .insert("approval_mode".into(), json!("request_approval"));
        r.session.request_meta.set(meta);
        r.ctx.base.set_state(r.session.request_meta.clone());
        let actions = r.session.actions.clone();
        let ctx = r.ctx.base.clone();
        let approval = actions.request_shell_approval(
            &ctx,
            anda_engine::extension::shell::CommandArgs {
                command: "echo approval".into(),
                ..Default::default()
            },
        );
        let mut inputs = vec![];
        tokio::select! {
            _ = approval => panic!("approval should still be pending"),
            result = r.wait_for_work(&mut rx, &mut inputs) => result.unwrap(),
            _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => panic!("missed approval"),
        }
        assert!(inputs.is_empty());
        let saved = bot
            .inner
            .conversations
            .conversations
            .get_conversation(r.conversation._id)
            .await
            .unwrap();
        assert!(saved.messages.iter().any(is_action_message_value));
        assert_eq!(actions.cancel_pending().len(), 1);
    }

    #[tokio::test]
    async fn stop_interrupts_approval_wait_and_resolves_the_card() {
        let bot = build_runner_bot().await;
        let (mut r, _rx) = build_session_runner(&bot).await;
        let mut meta = RequestMeta::default();
        meta.extra
            .insert("approval_mode".into(), json!("request_approval"));
        r.session.request_meta.set(meta);
        r.ctx.base.set_state(r.session.request_meta.clone());
        let actions = r.session.actions.clone();
        let ctx = r.ctx.base.clone();
        let control = r.session.control.clone();
        let observer = bot.clone();
        let id = r.conversation._id;
        let stopper = tokio::spawn(async move {
            loop {
                let saved = observer
                    .inner
                    .conversations
                    .conversations
                    .get_conversation(id)
                    .await
                    .unwrap();
                if saved.messages.iter().any(is_action_message_value) {
                    control.request();
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
        });
        let approval = actions.request_shell_approval(
            &ctx,
            anda_engine::extension::shell::CommandArgs {
                command: "echo approval".into(),
                ..Default::default()
            },
        );
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            drive_session_operation(
                &bot,
                &mut r.conversation,
                &mut r.action_rx,
                &r.session.control,
                approval,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        stopper.await.unwrap();
        assert!(result.is_none());
        // Intentionally keep the interrupt set: a queued control must be handled
        // before the run() path starts preparing resources.
        r.run(
            vec![input(PromptCommand::Stop {
                reason: String::new(),
            })],
            &mut HashMap::new(),
        )
        .await
        .unwrap();
        assert_eq!(r.conversation.status, ConversationStatus::Idle);
        assert!(
            r.conversation
                .messages
                .iter()
                .any(|message| message["content"][0]["payload"]["status"] == "denied")
        );
        assert!(r.session.actions.cancel_pending().is_empty());
    }

    #[tokio::test]
    async fn queued_message_after_stop_survives_the_batch() {
        let bot = build_runner_bot().await;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let ctx = recording_usage_ctx_with_input_tokens(requests.clone(), 1);
        let (session, rx, action_rx) = build_session();
        let mut conversation = Conversation::default();
        conversation._id = bot
            .inner
            .conversations
            .conversations
            .add_conversation(ConversationRef::from(&conversation))
            .await
            .unwrap();
        let conversation_id = conversation._id;
        bot.spawn_session_runner(
            ctx,
            CompletionRequest::default(),
            vec![],
            vec![],
            session.clone(),
            conversation,
            rx,
            action_rx,
            None,
            None,
        );
        session
            .sender
            .try_send(input(PromptCommand::Stop {
                reason: String::new(),
            }))
            .unwrap();
        session
            .sender
            .try_send(input(PromptCommand::Plain {
                prompt: "new task after stop".into(),
            }))
            .unwrap();
        session.control.request();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if requests
                    .lock()
                    .iter()
                    .any(|req| request_text(req).contains("new task after stop"))
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the message queued after stop must reach the model");
        session
            .sender
            .send(input(PromptCommand::Cancel {
                reason: String::new(),
            }))
            .await
            .unwrap();
        session.control.request();
        tokio::time::timeout(std::time::Duration::from_secs(2), session.sender.closed())
            .await
            .expect("cancel must close the session even when Brain rejects formation");
        let saved = bot
            .inner
            .conversations
            .conversations
            .get_conversation(conversation_id)
            .await
            .unwrap();
        assert_eq!(saved.status, ConversationStatus::Cancelled);
        assert!(session.formation_backoff_until.load(Ordering::SeqCst) > 0);
    }

    #[tokio::test]
    async fn formation_retry_keeps_the_original_counterparty_and_window() {
        use axum::{Json, Router, routing};
        let requests = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let app = Router::new().route(
            "/formation",
            routing::post({
                let requests = requests.clone();
                move |Json(body): Json<serde_json::Value>| {
                    let mut requests = requests.lock();
                    requests.push(body);
                    let failed = requests.len() == 1;
                    async move {
                        Json(json!({"result": AgentOutput {
                            failed_reason: failed.then(|| "try later".into()),
                            ..Default::default()
                        }}))
                    }
                }
            }),
        );
        let bot =
            build_runner_bot_with_brain(crate::test_support::spawn_http_mock(app).await).await;
        let ctx = recording_usage_ctx_with_input_tokens(Arc::default(), 10);
        let (mut r, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        let mut usage = HashMap::new();
        r.run(vec![external_message("guest")], &mut usage)
            .await
            .unwrap();
        r.run(vec![], &mut usage).await.unwrap();
        assert!(r.session.formation_backoff_until.load(Ordering::SeqCst) > 0);
        assert_eq!(r.session.request_meta.party(), Party::Owner);
        r.run(vec![owner_message("owner")], &mut usage)
            .await
            .unwrap();
        r.run(vec![], &mut usage).await.unwrap();
        r.session.formation_backoff_until.store(0, Ordering::SeqCst);
        r.submit_pending_formation(unix_ms()).await;
        let requests = requests.lock();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0], requests[1]);
        assert_ne!(requests[1]["context"]["counterparty"], "caller");
        assert_eq!(requests[2]["context"]["counterparty"], "caller");
        assert!(!requests[2]["messages"].to_string().contains("guest"));
    }

    #[tokio::test]
    async fn formation_submits_saved_messages_and_advances_the_watermark() {
        let bot = build_runner_bot_with_brain(spawn_runner_brain_mock().await).await;
        let (mut r, _rx) = build_session_runner(&bot).await;
        let history = vec![Message {
            role: "user".into(),
            content: vec!["remember this source".to_string().into()],
            ..Default::default()
        }];
        r.conversation.append_messages(history.clone());
        r.persist_conversation_state().await.unwrap();
        r.submit_pending_formation(unix_ms()).await;
        assert_eq!(r.session.submit_formation_at.load(Ordering::SeqCst), 1);
        assert_eq!(r.session.formation_backoff_until.load(Ordering::SeqCst), 0);
        let saved = bot
            .inner
            .conversations
            .conversations
            .get_conversation(r.conversation._id)
            .await
            .unwrap();
        assert_eq!(saved.messages, vec![json!(history[0])]);
    }

    /// Answers goal evaluations with `verdict` and counts them; any other
    /// request is a turn of work.
    #[derive(Clone, Debug)]
    struct GoalVerdictCompleter {
        verdict: &'static str,
        evaluations: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl GoalVerdictCompleter {
        fn new(verdict: &'static str) -> Self {
            Self {
                verdict,
                evaluations: Arc::default(),
            }
        }
    }

    impl CompletionFeaturesDyn for GoalVerdictCompleter {
        fn model_name(&self) -> String {
            "goal-verdict".to_string()
        }

        fn completion(&self, req: CompletionRequest) -> BoxPinFut<Result<AgentOutput, BoxError>> {
            let content = if request_text(&req).contains("Evaluate completion with a strict audit")
            {
                self.evaluations.fetch_add(1, Ordering::SeqCst);
                self.verdict
            } else {
                "work done"
            };
            let mut chat_history = pending_request_messages(&req, 42);
            chat_history.push(Message {
                role: "assistant".to_string(),
                content: vec![content.to_string().into()],
                ..Default::default()
            });
            Box::pin(futures::future::ready(Ok(AgentOutput {
                content: content.to_string(),
                chat_history,
                ..Default::default()
            })))
        }
    }

    #[tokio::test]
    async fn goal_completion_verdict_is_saved_with_the_conversation() {
        let bot = build_runner_bot().await;
        let ctx = EngineBuilder::new()
            .with_model(Model::new(Arc::new(GoalVerdictCompleter::new(
                r#"{"complete":true,"blocked":false,"reason":"verified","follow_up":""}"#,
            ))))
            .mock_ctx();
        let (mut r, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        *r.session.goal.write() = Some(crate::engine::goal::GoalState::new("ship it".into()));
        let mut snapshot = HashMap::new();
        r.run(
            vec![input(PromptCommand::Plain {
                prompt: "make progress".into(),
            })],
            &mut snapshot,
        )
        .await
        .unwrap();
        // The idle turn runs the supervisor, which completes the goal.
        r.run(vec![], &mut snapshot).await.unwrap();
        assert!(r.session.goal.read().is_none());
        assert!(r.wait_for_input && r.session.is_idle());

        let saved = bot
            .inner
            .conversations
            .conversations
            .get_conversation(r.conversation._id)
            .await
            .unwrap();
        assert_eq!(saved.messages.len(), r.runner.chat_history().len());
        assert!(
            saved
                .messages
                .iter()
                .any(|message| message.to_string().contains("Goal completed."))
        );
    }

    #[tokio::test]
    async fn blocked_goal_waits_for_new_input_before_the_next_evaluation() {
        let bot = build_runner_bot().await;
        let completer = GoalVerdictCompleter::new(
            r#"{"complete":false,"blocked":true,"reason":"needs the deploy token","follow_up":""}"#,
        );
        let evaluations = completer.evaluations.clone();
        let ctx = EngineBuilder::new()
            .with_model(Model::new(Arc::new(completer)))
            .mock_ctx();
        let (mut r, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        *r.session.goal.write() = Some(crate::engine::goal::GoalState::new("deploy it".into()));
        let waiting = |r: &SessionRunner| {
            r.session
                .goal
                .read()
                .as_ref()
                .is_some_and(|goal| goal.waiting_for_user)
        };
        let mut snapshot = HashMap::new();
        r.run(
            vec![input(PromptCommand::Plain {
                prompt: "make progress".into(),
            })],
            &mut snapshot,
        )
        .await
        .unwrap();
        r.run(vec![], &mut snapshot).await.unwrap();
        assert_eq!(evaluations.load(Ordering::SeqCst), 1);
        assert!(waiting(&r), "a blocked goal stays active, waiting");
        assert!(r.runner.chat_history().iter().any(|message| {
            message
                .text()
                .is_some_and(|text| text.contains("Goal paused") && text.contains("deploy token"))
        }));

        // Idle ticks do not ask the supervisor again.
        r.run(vec![], &mut snapshot).await.unwrap();
        assert_eq!(evaluations.load(Ordering::SeqCst), 1);

        // The user's reply resumes the goal, which is evaluated after it.
        r.run(
            vec![input(PromptCommand::Plain {
                prompt: "here is the token".into(),
            })],
            &mut snapshot,
        )
        .await
        .unwrap();
        assert!(!waiting(&r));
        r.run(vec![], &mut snapshot).await.unwrap();
        assert_eq!(evaluations.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn external_users_neither_wait_for_a_goal_nor_answer_for_its_owner() {
        let bot = build_runner_bot().await;
        let completer = GoalVerdictCompleter::new(
            r#"{"complete":false,"blocked":true,"reason":"may I deploy?","follow_up":""}"#,
        );
        let evaluations = completer.evaluations.clone();
        let ctx = EngineBuilder::new()
            .with_model(Model::new(Arc::new(completer)))
            .mock_ctx();
        let (mut r, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        *r.session.goal.write() = Some(crate::engine::goal::GoalState::new("deploy it".into()));
        let mut usage = HashMap::new();
        r.run(vec![owner_message("make progress")], &mut usage)
            .await
            .unwrap();
        // An external user's message goes before the next step of the goal.
        r.waiting = vec![Party::External(0)];
        r.run(vec![], &mut usage).await.unwrap();
        assert!(r.runner.is_idle());
        r.waiting.clear();
        r.run(vec![external_message("any news?")], &mut usage)
            .await
            .unwrap();
        assert_eq!(evaluations.load(Ordering::SeqCst), 0);
        r.run(vec![], &mut usage).await.unwrap();
        assert_eq!(evaluations.load(Ordering::SeqCst), 1);

        // The goal now waits for its owner.
        r.run(vec![external_message("yes, go ahead")], &mut usage)
            .await
            .unwrap();
        r.run(vec![], &mut usage).await.unwrap();
        assert_eq!(evaluations.load(Ordering::SeqCst), 1);
        assert!(r.session.goal.read().as_ref().unwrap().waiting_for_user);
    }

    #[tokio::test]
    async fn goal_evaluations_slow_down_while_background_tasks_run() {
        let bot = build_runner_bot().await;
        let completer = GoalVerdictCompleter::new(
            r#"{"complete":false,"blocked":false,"reason":"the build runs","follow_up":"check it"}"#,
        );
        let evaluations = completer.evaluations.clone();
        let ctx = EngineBuilder::new()
            .with_model(Model::new(Arc::new(completer)))
            .mock_ctx();
        let (mut r, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        r.session.active_at.store(unix_ms(), Ordering::SeqCst);
        // Nothing else is due, so only the goal decides how long to wait.
        r.session
            .formation_backoff_until
            .store(u64::MAX, Ordering::SeqCst);
        r.session
            .background_tasks
            .write()
            .insert("shell:build".into(), Default::default());
        let mut snapshot = HashMap::new();
        let mut goal = PromptCommand::Goal {
            prompt: "ship the build".into(),
        };
        // The first look is immediate, and so is one after a new objective.
        for expected in 1..=2 {
            r.run(vec![input(goal)], &mut snapshot).await.unwrap();
            for _ in 0..4 {
                r.run(vec![], &mut snapshot).await.unwrap();
            }
            assert_eq!(evaluations.load(Ordering::SeqCst), expected);
            assert!(r.runner.is_idle());
            assert!(r.idle_wait_duration() > std::time::Duration::from_secs(30));
            goal = PromptCommand::Goal {
                prompt: "ship it signed".into(),
            };
        }

        // New input while the background task still runs triggers a prompt check.
        r.run(
            vec![input(PromptCommand::Plain {
                prompt: "check the artifact too".into(),
            })],
            &mut snapshot,
        )
        .await
        .unwrap();
        for _ in 0..4 {
            r.run(vec![], &mut snapshot).await.unwrap();
        }
        assert_eq!(evaluations.load(Ordering::SeqCst), 3);
        assert!(r.idle_wait_duration() > std::time::Duration::from_secs(30));

        // The build ends: there is something to judge again.
        r.session.background_tasks.write().clear();
        // A different party's long-lived process does not delay the goal.
        r.session.background_tasks.write().insert(
            "other".into(),
            BackgroundTaskInfo {
                scope: message_from("job", json!({"cron_job_id": 7})).scope,
                ..Default::default()
            },
        );
        assert!(r.idle_wait_duration().is_zero());
        r.run(vec![], &mut snapshot).await.unwrap();
        assert_eq!(evaluations.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn goals_are_evaluated_in_restricted_memory_mode() {
        use crate::engine::agent::memory_policy::{MemoryMode, MemoryPolicy};
        let bot = build_runner_bot().await;
        let ctx = EngineBuilder::new()
            .with_model(Model::new(Arc::new(GoalVerdictCompleter::new(
                r#"{"complete":true,"blocked":false,"reason":"verified","follow_up":""}"#,
            ))))
            .mock_ctx();
        let (mut r, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        Arc::get_mut(&mut r.session).unwrap().memory_policy =
            MemoryPolicy::new(MemoryMode::NoStore);
        r.ctx
            .base
            .set_state(anda_engine::hook::DynAgentHook::new(r.session.clone()));
        *r.session.goal.write() = Some(crate::engine::goal::GoalState::new("ship it".into()));
        let mut snapshot = HashMap::new();
        r.run(
            vec![input(PromptCommand::Plain {
                prompt: "make progress".into(),
            })],
            &mut snapshot,
        )
        .await
        .unwrap();
        r.run(vec![], &mut snapshot).await.unwrap();
        assert!(r.session.goal.read().is_none(), "the goal was judged done");

        // Agents the model starts stay refused.
        use anda_engine::hook::AgentHook;
        let nested = r.ctx.child("research", "research").unwrap();
        assert!(
            r.session
                .before_agent_run(&nested, "research".into(), Vec::new())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn cron_receipt_waits_for_queued_background_result_and_reports_model_failure() {
        let bot = build_runner_bot().await;
        let ctx = recording_usage_ctx_with_input_tokens(Arc::default(), 10);
        let (mut runner, mut rx) = build_session_runner_with_ctx(&bot, ctx).await;
        let (submission, mut completion) = crate::cron::AgentSubmission::new();
        let mut request = input(PromptCommand::Plain {
            prompt: "scheduled".into(),
        });
        request.cron_receipt = submission.take();
        runner
            .session
            .background_tasks
            .write()
            .insert("shell:test".into(), Default::default());
        runner
            .run(vec![request], &mut HashMap::new())
            .await
            .unwrap();
        assert!(matches!(
            completion.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        // The process has ended, but its final output is still queued for the model.
        runner
            .session
            .sender
            .send(input(PromptCommand::Plain {
                prompt: "final background output".into(),
            }))
            .await
            .unwrap();
        runner.session.background_tasks.write().remove("shell:test");
        runner.run(vec![], &mut HashMap::new()).await.unwrap();
        assert!(matches!(
            completion.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        let final_input = rx.recv().await.unwrap();
        runner
            .run(vec![final_input], &mut HashMap::new())
            .await
            .unwrap();
        runner.run(vec![], &mut HashMap::new()).await.unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(1), completion)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.result.as_deref(), Some("normal output"));

        let ctx = EngineBuilder::new()
            .with_model(Model::new(Arc::new(FailedOutputCompleter)))
            .mock_ctx();
        let (mut runner, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        let (submission, completion) = crate::cron::AgentSubmission::new();
        let mut request = input(PromptCommand::Plain {
            prompt: "scheduled failure".into(),
        });
        request.cron_receipt = submission.take();
        runner
            .run(vec![request], &mut HashMap::new())
            .await
            .unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(1), completion)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.error.as_deref(), Some("provider failure"));
    }

    #[tokio::test]
    async fn cron_cancellation_stops_work_in_an_existing_session() {
        let (session, mut rx, _actions) = build_session();
        let (submission, completion) = crate::cron::AgentSubmission::new();
        let mut receipt = submission.take().unwrap();
        session.bind_cron_receipt(&mut receipt);
        submission.cancellation_token().cancel();
        let input = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(input.command, PromptCommand::Cancel { .. }));
        assert!(session.control.is_pending());
        drop(receipt);
        assert!(completion.await.unwrap().error.is_some());
    }

    fn plan_steps(statuses: &[&str]) -> Vec<anda_engine::extension::todo::TodoItemInput> {
        statuses
            .iter()
            .enumerate()
            .map(|(i, status)| anda_engine::extension::todo::TodoItemInput {
                id: (i + 1).to_string(),
                content: Some(format!("Step {}", i + 1)),
                status: Some(status.to_string()),
            })
            .collect()
    }

    fn recorded_plan_statuses(conversation: &Conversation) -> Option<Vec<String>> {
        let plan = conversation.extra.as_ref()?.get(plan::PLAN_KEY)?;
        Some(
            plan.as_array()
                .unwrap()
                .iter()
                .map(|step| step["status"].as_str().unwrap().to_string())
                .collect(),
        )
    }

    fn background(command: PromptCommand) -> ConversationInput {
        ConversationInput {
            new_request: false,
            ..input(command)
        }
    }

    #[test]
    fn plan_event_is_recorded_in_the_conversation() {
        let mut conversation = Conversation::default();
        let steps = vec![plan::PlanStep {
            content: "Run tests".to_string(),
            status: plan::PlanStatus::InProgress,
        }];
        assert!(apply_action_event_to_conversation(
            &mut conversation,
            ActionEvent::Plan(steps.clone())
        ));
        assert_eq!(
            recorded_plan_statuses(&conversation),
            Some(vec!["in_progress".to_string()])
        );
        assert!(!apply_action_event_to_conversation(
            &mut conversation,
            ActionEvent::Plan(steps)
        ));
    }

    #[tokio::test]
    async fn new_request_clears_the_plan_and_background_input_keeps_it() {
        let bot = build_runner_bot().await;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let ctx = recording_usage_ctx_with_input_tokens(requests.clone(), 1);
        let (mut sess_runner, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        let mut snapshot = HashMap::new();
        let session = anda_engine::extension::todo::todo_session(&sess_runner.ctx.base);
        session
            .set(plan_steps(&["in_progress", "pending"]))
            .unwrap();
        plan::record(&sess_runner.ctx.base, &mut sess_runner.conversation);

        // A step may be waiting for a background result, and pending steps
        // keep the final reply from completing the one in progress.
        sess_runner
            .run(
                vec![background(PromptCommand::Plain {
                    prompt: "subagent finished".to_string(),
                })],
                &mut snapshot,
            )
            .await
            .unwrap();
        assert_eq!(
            recorded_plan_statuses(&sess_runner.conversation),
            Some(vec!["in_progress".to_string(), "pending".to_string()])
        );
        // Deliver the next request immediately, before an empty tick could
        // send the previous turn's check. Only the new request should run.
        sess_runner
            .run(
                vec![input(PromptCommand::Plain {
                    prompt: "something else".to_string(),
                })],
                &mut snapshot,
            )
            .await
            .unwrap();
        assert_eq!(recorded_plan_statuses(&sess_runner.conversation), None);
        assert!(!session.has_items());
        assert!(!sess_runner.plan_nudge_sent);
        let recorded = requests.lock();
        assert_eq!(recorded.len(), 2);
        assert_eq!(request_text(&recorded[1]), "something else");
    }

    #[tokio::test]
    async fn final_reply_completes_the_last_step() {
        let bot = build_runner_bot().await;
        let (mut sess_runner, _rx) = build_session_runner(&bot).await;
        let session = anda_engine::extension::todo::todo_session(&sess_runner.ctx.base);
        session
            .set(plan_steps(&["completed", "in_progress"]))
            .unwrap();

        sess_runner
            .run(
                vec![background(PromptCommand::Plain {
                    prompt: "tests passed".to_string(),
                })],
                &mut HashMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            recorded_plan_statuses(&sess_runner.conversation),
            Some(vec!["completed".to_string(), "completed".to_string()])
        );
        // A plan the reply finished needs no check.
        assert!(!sess_runner.plan_nudge_sent);
        assert_eq!(sess_runner.runner.turns(), 1);
    }

    #[tokio::test]
    async fn a_turn_that_stops_before_two_steps_asks_for_one_plan_check() {
        let bot = build_runner_bot().await;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let ctx = recording_usage_ctx_with_input_tokens(requests.clone(), 1);
        let (mut sess_runner, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        let session = anda_engine::extension::todo::todo_session(&sess_runner.ctx.base);
        session
            .set(plan_steps(&["completed", "in_progress", "pending"]))
            .unwrap();
        plan::record(&sess_runner.ctx.base, &mut sess_runner.conversation);

        sess_runner
            .run(
                vec![background(PromptCommand::Plain {
                    prompt: "tests passed".to_string(),
                })],
                &mut HashMap::new(),
            )
            .await
            .unwrap();

        // The reply finishes no step while another is still pending. Leave
        // the runner idle so the next user request can still clear the plan.
        assert_eq!(
            recorded_plan_statuses(&sess_runner.conversation),
            Some(vec![
                "completed".to_string(),
                "in_progress".to_string(),
                "pending".to_string()
            ])
        );
        assert!(!sess_runner.plan_nudge_sent);
        assert!(sess_runner.runner.is_idle());
        assert_eq!(sess_runner.runner.turns(), 1);

        // The outer loop's next tick delivers it: one more model turn, and no
        // second check when the model leaves the plan alone again.
        sess_runner.run(vec![], &mut HashMap::new()).await.unwrap();
        assert!(sess_runner.plan_nudge_sent);
        assert!(sess_runner.runner.is_idle());
        assert_eq!(sess_runner.runner.turns(), 2);
        assert_eq!(
            recorded_plan_statuses(&sess_runner.conversation),
            Some(vec![
                "completed".to_string(),
                "in_progress".to_string(),
                "pending".to_string()
            ])
        );

        let recorded = requests.lock();
        assert_eq!(recorded.len(), 2);
        let prompt = request_text(&recorded[1]);
        assert!(prompt.starts_with("[$system: kind=\"plan check\"]"));
        let notice = sess_runner
            .conversation
            .messages
            .iter()
            .find(|message| message["content"][0]["text"].as_str() == Some(prompt.as_str()))
            .expect("the check is persisted with its runtime attribution");
        assert_eq!(notice["role"], "user");
        assert_eq!(notice["name"], SYSTEM_PERSON_NAME);
    }

    #[tokio::test]
    async fn keepalive_does_not_repeat_a_plan_check() {
        let bot = build_runner_bot().await;
        let (mut sess_runner, _rx) = build_session_runner(&bot).await;
        let session = anda_engine::extension::todo::todo_session(&sess_runner.ctx.base);
        session
            .set(plan_steps(&["in_progress", "pending"]))
            .unwrap();
        plan::record(&sess_runner.ctx.base, &mut sess_runner.conversation);
        let mut snapshot = HashMap::new();
        sess_runner
            .run(
                vec![background(PromptCommand::Plain {
                    prompt: "waiting for the user".into(),
                })],
                &mut snapshot,
            )
            .await
            .unwrap();

        // The gateway's keepalive may already be queued at the turn boundary.
        // It allows the first check, but must never authorize a second one.
        for command in [
            PromptCommand::Ping,
            PromptCommand::Ping,
            PromptCommand::Invalid {
                reason: "unknown command".into(),
            },
        ] {
            sess_runner
                .run(vec![input(command)], &mut snapshot)
                .await
                .unwrap();
            assert!(sess_runner.plan_nudge_sent);
            assert!(sess_runner.runner.is_idle());
            assert_eq!(sess_runner.runner.turns(), 2);
            assert_eq!(
                recorded_plan_statuses(&sess_runner.conversation),
                Some(vec!["in_progress".into(), "pending".into()])
            );
        }
    }

    #[tokio::test]
    async fn stopping_a_turn_suppresses_its_plan_check() {
        let bot = build_runner_bot().await;
        let (mut sess_runner, _rx) = build_session_runner(&bot).await;
        let session = anda_engine::extension::todo::todo_session(&sess_runner.ctx.base);
        session
            .set(plan_steps(&["in_progress", "pending"]))
            .unwrap();
        let mut snapshot = HashMap::new();
        sess_runner
            .run(
                vec![background(PromptCommand::Plain {
                    prompt: "waiting for the user".into(),
                })],
                &mut snapshot,
            )
            .await
            .unwrap();
        sess_runner
            .run(
                vec![input(PromptCommand::Stop {
                    reason: "stop this task".into(),
                })],
                &mut snapshot,
            )
            .await
            .unwrap();
        sess_runner.run(vec![], &mut snapshot).await.unwrap();
        assert_eq!(sess_runner.runner.turns(), 1);
        assert!(sess_runner.runner.is_idle());
        assert!(session.has_items());
    }

    #[tokio::test]
    async fn a_new_request_starts_a_fresh_plan_check() {
        let bot = build_runner_bot().await;
        let (mut sess_runner, _rx) = build_session_runner(&bot).await;
        let session = anda_engine::extension::todo::todo_session(&sess_runner.ctx.base);
        session
            .set(plan_steps(&["completed", "in_progress", "pending"]))
            .unwrap();
        sess_runner.plan_nudge_sent = true;

        // The caller's next request clears the plan and the check with it.
        sess_runner
            .run(
                vec![input(PromptCommand::Plain {
                    prompt: "something else".to_string(),
                })],
                &mut HashMap::new(),
            )
            .await
            .unwrap();
        assert!(!sess_runner.plan_nudge_sent);
        assert!(!session.has_items());
    }

    #[tokio::test]
    async fn new_request_keeps_the_plan_while_background_work_runs() {
        let bot = build_runner_bot().await;
        let (mut sess_runner, _rx) = build_session_runner(&bot).await;
        let session = anda_engine::extension::todo::todo_session(&sess_runner.ctx.base);
        session
            .set(plan_steps(&["in_progress", "pending"]))
            .unwrap();
        plan::record(&sess_runner.ctx.base, &mut sess_runner.conversation);
        sess_runner
            .session
            .background_tasks
            .write()
            .insert("build".to_string(), BackgroundTaskInfo::default());

        // The step in progress still waits for the build: a question about it
        // is mid-task input, not a new request.
        sess_runner
            .run(
                vec![input(PromptCommand::Plain {
                    prompt: "how is it going?".to_string(),
                })],
                &mut HashMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            recorded_plan_statuses(&sess_runner.conversation),
            Some(vec!["in_progress".to_string(), "pending".to_string()])
        );
        assert!(session.has_items());
    }

    /// A chat message as `join_session` queues it.
    fn message_from(prompt: &str, extra: serde_json::Value) -> ConversationInput {
        let mut input = input(PromptCommand::Plain {
            prompt: prompt.to_string(),
        });
        input.extra = extra.as_object().cloned().unwrap();
        input.scope = Some(RunScope {
            meta: RequestMeta {
                extra: input.extra.clone(),
                ..Default::default()
            },
            cron_workspace: None,
        });
        input
    }

    fn external_message(prompt: &str) -> ConversationInput {
        message_from(prompt, json!({"external_user": true}))
    }

    fn owner_message(prompt: &str) -> ConversationInput {
        message_from(prompt, json!({}))
    }

    #[test]
    fn a_turn_takes_the_inputs_of_one_party() {
        let batch = || {
            vec![
                external_message("guest"),
                input(PromptCommand::Steer {
                    prompt: "steer".into(),
                }),
                background(PromptCommand::Plain {
                    prompt: "task output".into(),
                }),
                input(PromptCommand::Ping),
                external_message("guest again"),
                message_from("job", json!({"cron_job_id": 1})),
                message_from("other job", json!({"cron_job_id": 2})),
                message_from("events", json!({"mcp_trigger_id": 1})),
            ]
        };
        let split = |in_flight| {
            let mut now = batch();
            let later = hold_other_party(&mut now, in_flight);
            (now.len(), later.len())
        };
        assert_eq!(split(Some(Party::Owner)), (3, 5));
        // The external user's second message lines up behind the owner's.
        assert_eq!(split(Some(Party::External(0))), (1, 7));
        // Between turns the first message goes first.
        assert_eq!(split(None), (1, 7));
        assert!(hold_other_party(&mut Vec::new(), None).is_empty());

        // Every cron job and event automation gets a turn of its own.
        let mut runs = batch().split_off(5);
        for party in [Party::CronJob(1), Party::CronJob(2), Party::McpTrigger(1)] {
            let later = hold_other_party(&mut runs, None);
            assert_eq!(runs.len(), 1);
            assert_eq!(runs[0].party(), party);
            runs = later;
        }
        assert!(runs.is_empty());
    }

    /// Reports whom each call ran for, and with which approval mode.
    struct PartyProbeTool(Arc<Mutex<Vec<(Party, ApprovalMode)>>>);

    impl anda_core::Tool<anda_engine::context::BaseCtx> for PartyProbeTool {
        type Args = serde_json::Value;
        type Output = String;

        fn name(&self) -> String {
            "mcp_party_probe".to_string()
        }

        fn description(&self) -> String {
            String::new()
        }

        fn definition(&self) -> anda_core::FunctionDefinition {
            anda_core::FunctionDefinition {
                name: self.name(),
                parameters: json!({"type": "object", "properties": {}}),
                ..Default::default()
            }
        }

        async fn call(
            &self,
            ctx: anda_engine::context::BaseCtx,
            _args: Self::Args,
            _resources: Vec<Resource>,
        ) -> Result<anda_core::ToolOutput<Self::Output>, BoxError> {
            let party = ctx.get_state::<SessionRequestMeta>().unwrap().party();
            let mode = crate::engine::approval_scope(&ctx).mode;
            self.0.lock().push((party, mode));
            Ok(anda_core::ToolOutput::new("ok".to_string()))
        }
    }

    type Answer = dyn Fn(&str) -> Result<AgentOutput, BoxError> + Send + Sync;

    /// Answers each request by its new content: with a tool call, "done" or an
    /// error.
    struct AnswerCompleter(Box<Answer>);

    impl CompletionFeaturesDyn for AnswerCompleter {
        fn model_name(&self) -> String {
            "answer".to_string()
        }

        fn completion(&self, req: CompletionRequest) -> BoxPinFut<Result<AgentOutput, BoxError>> {
            let mut chat_history =
                pending_request_messages(&req, 42).split_off(req.chat_history.len());
            let result = (self.0)(&json!(chat_history).to_string()).map(|mut output| {
                if output.failed_reason.is_some() {
                    return output;
                }
                chat_history.push(Message {
                    role: "assistant".to_string(),
                    content: vec![match output.tool_calls.first() {
                        Some(call) => ContentPart::ToolCall {
                            name: call.name.clone(),
                            args: call.args.clone(),
                            call_id: call.call_id.clone(),
                        },
                        None => output.content.clone().into(),
                    }],
                    ..Default::default()
                });
                output.chat_history = chat_history;
                output
            });
            Box::pin(futures::future::ready(result))
        }
    }

    fn probe_call(call_id: &str) -> AgentOutput {
        AgentOutput {
            tool_calls: vec![anda_core::ToolCall {
                name: "mcp_party_probe".into(),
                args: json!({}),
                call_id: Some(call_id.into()),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    /// Records what the session reports about itself while a tool of it runs.
    struct LiveProbeTool {
        session: Arc<Mutex<Option<Arc<Session>>>>,
        seen: Arc<Mutex<Vec<crate::engine::app_protocol::LiveSessionSnapshot>>>,
    }

    impl anda_core::Tool<anda_engine::context::BaseCtx> for LiveProbeTool {
        type Args = serde_json::Value;
        type Output = String;

        fn name(&self) -> String {
            "mcp_party_probe".to_string()
        }

        fn description(&self) -> String {
            String::new()
        }

        fn definition(&self) -> anda_core::FunctionDefinition {
            anda_core::FunctionDefinition {
                name: self.name(),
                parameters: json!({"type": "object", "properties": {}}),
                ..Default::default()
            }
        }

        async fn call(
            &self,
            _ctx: anda_engine::context::BaseCtx,
            _args: Self::Args,
            _resources: Vec<Resource>,
        ) -> Result<anda_core::ToolOutput<Self::Output>, BoxError> {
            let session = self.session.lock().clone().unwrap();
            self.seen.lock().extend(session.live_snapshot(unix_ms()));
            Ok(anda_core::ToolOutput::new("ok".to_string()))
        }
    }

    #[tokio::test]
    async fn live_session_shows_the_running_tool_and_the_users_words() {
        let bot = build_runner_bot().await;
        let session: Arc<Mutex<Option<Arc<Session>>>> = Default::default();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let model = AnswerCompleter(Box::new(|content: &str| {
            Ok(if content.contains("clean the build folder") {
                probe_call("call-1")
            } else {
                AgentOutput::default()
            })
        }));
        let ctx = EngineBuilder::new()
            .with_model(Model::new(Arc::new(model)))
            .register_tool(Arc::new(LiveProbeTool {
                session: session.clone(),
                seen: seen.clone(),
            }))
            .unwrap()
            .mock_ctx();
        let (mut r, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        *session.lock() = Some(r.session.clone());

        let mut inputs = vec![ConversationInput {
            extra: json!({"source": "cli:/tmp"}).as_object().unwrap().clone(),
            ..input(PromptCommand::Plain {
                prompt: "clean the build folder".into(),
            })
        }];
        while r.session.live_snapshot(unix_ms()).is_some() || !inputs.is_empty() {
            r.run(std::mem::take(&mut inputs), &mut HashMap::new())
                .await
                .unwrap();
        }

        let seen = seen.lock();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].phase, "working");
        assert_eq!(seen[0].detail.as_deref(), Some("mcp_party_probe"));
        assert_eq!(seen[0].title, "clean the build folder");
    }

    #[test]
    fn live_title_skips_runtime_and_external_messages() {
        let user = |text: String| {
            json!(Message {
                role: "user".into(),
                content: vec![text.into()],
                ..Default::default()
            })
        };
        let mut conversation = Conversation {
            messages: vec![
                user(system_runtime_prompt("cron job", "daily report")),
                user(crate::engine::system::external_user_prompt_with_space(
                    "wechat:family",
                    "aunt",
                    None,
                    "hi",
                )),
            ],
            ..Default::default()
        };
        assert_eq!(conversation_display_title(&conversation), None);
        conversation
            .messages
            .push(user("\n  fix the login page  \nthen deploy".into()));
        assert_eq!(
            conversation_display_title(&conversation).as_deref(),
            Some("fix the login page")
        );
    }

    /// Runs a session that a request with the metadata `first` starts, whose
    /// first model request ends in `answer` while a message with the metadata
    /// `second` arrives. Returns what the model read and whom each tool call
    /// ran for, once the second message is answered.
    async fn run_two_party_session(
        first: serde_json::Value,
        second: serde_json::Value,
        answer: impl Fn() -> Result<AgentOutput, BoxError> + Send + Sync + 'static,
    ) -> (Vec<String>, Vec<(Party, ApprovalMode)>) {
        let bot = build_runner_bot().await;
        let (session, rx, action_rx) = build_session();
        session
            .request_meta
            .set(message_from("", first).scope.unwrap().meta);
        let last = message_from("", second.clone()).party();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let model = AnswerCompleter(Box::new({
            let (seen, sender) = (seen.clone(), session.sender.clone());
            move |content: &str| {
                let step = {
                    let mut seen = seen.lock();
                    seen.push(content.to_string());
                    seen.len()
                };
                if step == 1 {
                    let message = message_from("second request", second.clone());
                    sender.try_send(message).unwrap();
                    return answer();
                }
                Ok(if content.contains("second request") {
                    probe_call("call-1")
                } else {
                    AgentOutput::default()
                })
            }
        }));
        let ctx = EngineBuilder::new()
            .with_model(Model::new(Arc::new(model)))
            .register_tool(Arc::new(PartyProbeTool(calls.clone())))
            .unwrap()
            .mock_ctx();
        ctx.base.set_state(session.request_meta.clone());
        let conversation = Conversation::default();
        let id = bot
            .inner
            .conversations
            .conversations
            .add_conversation(ConversationRef::from(&conversation))
            .await
            .unwrap();
        bot.spawn_session_runner(
            ctx,
            CompletionRequest {
                prompt: "first request".into(),
                ..Default::default()
            },
            vec![],
            vec![],
            session.clone(),
            Conversation {
                _id: id,
                ..conversation
            },
            rx,
            action_rx,
            None,
            None,
        );
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while calls.lock().last().map(|(party, _)| *party) != Some(last) {
                assert!(!session.sender.is_closed(), "queued message was dropped");
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the second message must get a turn of its own");
        let _ = session.sender.try_send(input(PromptCommand::Cancel {
            reason: String::new(),
        }));
        session.control.request();
        (seen.lock().clone(), calls.lock().clone())
    }

    #[tokio::test]
    async fn a_message_waits_for_the_turn_of_another_party_to_end() {
        let owner = |mode: &str| json!({"approval_mode": mode});
        let external = json!({"external_user": true});
        let job = json!({"cron_job_id": 7});
        let events = json!({"mcp_trigger_id": 3});
        let (on_risk, ask, full) = (
            ApprovalMode::OnRisk,
            ApprovalMode::RequestApproval,
            ApprovalMode::FullAccess,
        );
        for (first, second, expected) in [
            // The call the first turn still had to make keeps its own scope:
            // the owner's message lends nobody the owner's approval mode,
            (
                external,
                owner("full_access"),
                [(Party::External(0), on_risk), (Party::Owner, full)],
            ),
            (
                events.clone(),
                owner("full_access"),
                [(Party::McpTrigger(3), on_risk), (Party::Owner, full)],
            ),
            // and a scheduled job does not lift the owner's.
            (
                owner("request_approval"),
                job,
                [(Party::Owner, ask), (Party::CronJob(7), full)],
            ),
            (
                owner("full_access"),
                events,
                [(Party::Owner, full), (Party::McpTrigger(3), on_risk)],
            ),
        ] {
            let (seen, calls) =
                run_two_party_session(first, second, || Ok(probe_call("call-0"))).await;
            assert_eq!(calls, expected);
            assert!(!seen[1].contains("second request"), "{}", seen[1]);
            assert!(seen[2].contains("second request"), "{}", seen[2]);
        }
    }

    #[tokio::test]
    async fn an_owner_message_survives_a_failed_external_turn() {
        let (seen, calls) =
            run_two_party_session(json!({"external_user": true}), json!({}), || {
                Err("model unavailable".into())
            })
            .await;
        assert_eq!(calls, [(Party::Owner, ApprovalMode::OnRisk)]);
        assert!(seen[1].contains("second request"), "{}", seen[1]);
        assert!(!seen[1].contains("first request"), "{}", seen[1]);
    }

    #[tokio::test]
    async fn an_owner_message_survives_a_terminal_failure_of_an_event_run() {
        let (seen, calls) = run_two_party_session(json!({"mcp_trigger_id": 3}), json!({}), || {
            Ok(AgentOutput {
                failed_reason: Some("provider failure".into()),
                ..Default::default()
            })
        })
        .await;
        assert_eq!(calls, [(Party::Owner, ApprovalMode::OnRisk)]);
        assert!(seen[1].contains("second request"));
        assert!(!seen[1].contains("first request"));
    }

    #[tokio::test]
    async fn a_job_reports_before_the_waiting_owner_turn_finishes() {
        let bot = build_runner_bot().await;
        let model = AnswerCompleter(Box::new(|content| {
            if content.contains("scheduled") {
                Ok(AgentOutput {
                    content: "job result".into(),
                    ..Default::default()
                })
            } else {
                Ok(probe_call("owner-call"))
            }
        }));
        let ctx = EngineBuilder::new()
            .with_model(Model::new(Arc::new(model)))
            .mock_ctx();
        let (mut r, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        let (submission, mut completion) = crate::cron::AgentSubmission::new();
        let job = ConversationInput {
            cron_receipt: submission.take(),
            ..message_from("scheduled", json!({"cron_job_id": 7}))
        };
        let mut usage = HashMap::new();
        r.run(vec![job], &mut usage).await.unwrap();
        // The next batch arrives before the runner gets an empty step.
        r.run(vec![owner_message("hi")], &mut usage).await.unwrap();
        assert!(!r.runner.is_idle());
        assert_eq!(
            completion.try_recv().unwrap().result.as_deref(),
            Some("job result")
        );
    }

    #[tokio::test]
    async fn a_scheduled_job_gets_its_own_background_results_and_answer() {
        use anda_engine::extension::shell::{ExecArgs, ExecOutput};
        use anda_engine::hook::{BackgroundHandle, ToolHook};

        let bot = build_runner_bot().await;
        let model = AnswerCompleter(Box::new(|_| {
            Ok(AgentOutput {
                content: "done".into(),
                ..Default::default()
            })
        }));
        let ctx = EngineBuilder::new()
            .with_model(Model::new(Arc::new(model)))
            .mock_ctx();
        let (mut r, mut rx) = build_session_runner_with_ctx(&bot, ctx).await;
        r.ctx.base.set_state(r.session.request_meta.clone());
        let live = r.session.request_meta.clone();
        let mut usage = HashMap::new();
        let (submission, mut completion) = crate::cron::AgentSubmission::new();
        let job = ConversationInput {
            cron_receipt: submission.take(),
            ..message_from("scheduled", json!({"cron_job_id": 7}))
        };
        r.run(vec![job], &mut usage).await.unwrap();
        assert_eq!(live.party(), Party::CronJob(7));
        let session = r.session.clone();
        ToolHook::<ExecArgs, ExecOutput>::on_background_start(
            session.as_ref(),
            &r.ctx.base,
            BackgroundHandle::new("build", anda_core::CancellationToken::new()),
            &ExecArgs::default(),
        )
        .await;

        // Its turn ends, and the owner asks something meanwhile.
        r.run(vec![], &mut usage).await.unwrap();
        assert_eq!(live.party(), Party::Owner);
        r.run(vec![owner_message("hi")], &mut usage).await.unwrap();
        r.run(vec![], &mut usage).await.unwrap();
        assert!(completion.try_recv().is_err(), "the job still works");

        // The result continues the job, not the owner's conversation.
        ToolHook::<ExecArgs, ExecOutput>::on_background_end(
            session.as_ref(),
            &r.ctx.base,
            "build".into(),
            anda_core::ToolOutput::new(ExecOutput::default()),
        )
        .await;
        let result = rx.try_recv().unwrap();
        assert_eq!(result.party(), Party::CronJob(7));
        // While it waits behind another turn, the job is not done.
        r.waiting = vec![result.party()];
        r.run(vec![], &mut usage).await.unwrap();
        assert!(completion.try_recv().is_err(), "the job still works");
        r.waiting.clear();
        r.run(vec![result], &mut usage).await.unwrap();
        assert_eq!(live.party(), Party::CronJob(7));
        assert_eq!(
            r.last_extra_user_context,
            system_extra_user_context(&live.get().extra)
        );
        // The owner's dev server does not keep the job open.
        session
            .background_tasks
            .write()
            .insert("dev-server".into(), BackgroundTaskInfo::default());
        r.run(vec![], &mut usage).await.unwrap();
        assert_eq!(live.party(), Party::Owner);
        let result = completion.try_recv().unwrap();
        assert_eq!(result.result.as_deref(), Some("done"));
    }

    #[tokio::test]
    async fn a_goal_goes_on_with_the_permissions_of_the_run_that_set_it() {
        let bot = build_runner_bot().await;
        let ctx = EngineBuilder::new()
            .with_model(Model::new(Arc::new(GoalVerdictCompleter::new(
                r#"{"complete":false,"blocked":false,"reason":"more to do","follow_up":"go on"}"#,
            ))))
            .mock_ctx();
        let (mut r, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        let live = r.session.request_meta.clone();
        r.ctx.base.set_state(live.clone());
        r.ctx
            .base
            .set_state(crate::engine::goal::GoalToolState::new(
                r.session.goal.clone(),
                r.session.active_at.clone(),
            ));
        let mode = |r: &SessionRunner| crate::engine::approval_scope(&r.ctx.base).mode;
        let mut usage = HashMap::new();
        r.run(
            vec![message_from("events", json!({"mcp_trigger_id": 3}))],
            &mut usage,
        )
        .await
        .unwrap();
        goal::set_goal(
            &mut r.session.goal.write(),
            "do what the event says".into(),
            live.run_scope(),
        );

        // The goal takes its next step as the event's work, not the owner's.
        r.run(vec![], &mut usage).await.unwrap();
        assert!(!r.runner.is_idle());
        assert_eq!(live.party(), Party::McpTrigger(3));
        assert_eq!(mode(&r), ApprovalMode::OnRisk);

        // Neither does it lift the owner's own turns.
        r.run(vec![], &mut usage).await.unwrap();
        r.waiting = vec![Party::Owner];
        r.run(vec![], &mut usage).await.unwrap();
        r.waiting.clear();
        r.run(vec![owner_message("hi")], &mut usage).await.unwrap();
        assert_eq!(live.party(), Party::Owner);
        assert_eq!(mode(&r), ApprovalMode::OnRisk);
    }

    #[tokio::test]
    async fn the_owner_takes_over_again_after_an_external_turn() {
        use anda_engine::hook::AgentHook;

        let bot = build_runner_bot().await;
        let (mut r, _rx) = build_session_runner(&bot).await;
        r.ctx.base.set_state(r.session.request_meta.clone());
        let live = r.session.request_meta.clone();
        let mut usage = HashMap::new();
        let owner = message_from("go", json!({"thread": "owner"}));
        r.run(vec![owner], &mut usage).await.unwrap();
        r.run(vec![], &mut usage).await.unwrap();
        let owner_meta = json!(live.get());

        // An agent the owner started keeps their permissions beside the
        // external user's turn, and the other way round.
        let nested = |r: &SessionRunner| r.ctx.child("nested", "").unwrap();
        let owner_agent = nested(&r);
        r.session
            .before_agent_run(&owner_agent, String::new(), vec![])
            .await
            .unwrap();
        r.run(vec![external_message("hi")], &mut usage)
            .await
            .unwrap();
        assert!(live.is_external_user());
        assert!(!crate::engine::is_external_user(&owner_agent.base));
        let guest_agent = nested(&r);
        r.session
            .before_agent_run(&guest_agent, String::new(), vec![])
            .await
            .unwrap();

        // The turn is over: the owner's goal and background work go on.
        r.run(vec![], &mut usage).await.unwrap();
        assert_eq!(json!(live.get()), owner_meta);
        assert!(crate::engine::is_external_user(&guest_agent.base));

        // A background result that comes first ends the external turn too.
        r.run(vec![external_message("hi")], &mut usage)
            .await
            .unwrap();
        assert!(live.is_external_user());
        r.run(
            vec![background(PromptCommand::Plain {
                prompt: "task output".into(),
            })],
            &mut usage,
        )
        .await
        .unwrap();
        assert_eq!(json!(live.get()), owner_meta);
    }

    #[tokio::test]
    async fn a_queued_message_does_not_undo_a_later_approval_mode() {
        let bot = build_runner_bot().await;
        let (mut r, _rx) = build_session_runner(&bot).await;
        let live = r.session.request_meta.clone();
        let sent = |prompt: &str| ConversationInput {
            approval_revision: live.approval_revision(),
            ..message_from(prompt, json!({"approval_mode": "full_access"}))
        };
        let mode = || live.get().extra["approval_mode"].clone();

        let queued = sent("first");
        live.set_approval_mode(ApprovalMode::RequestApproval);
        r.run(vec![queued], &mut HashMap::new()).await.unwrap();
        assert_eq!(mode(), "request_approval");
        r.run(vec![sent("second")], &mut HashMap::new())
            .await
            .unwrap();
        assert_eq!(mode(), "full_access");
    }

    #[tokio::test]
    async fn nested_agents_keep_their_own_task_list() {
        use anda_engine::{extension::todo::todo_session, hook::AgentHook};

        let (session, _rx, _action_rx) = build_session();
        // A nested agent's context starts as a copy of the session's state,
        // which shares the plan's task list.
        let ctx = mock_runner_ctx();
        let shared = todo_session(&ctx.base);
        shared.set(plan_steps(&["in_progress", "pending"])).unwrap();

        session
            .before_agent_run(&ctx, "research".to_string(), Vec::new())
            .await
            .unwrap();
        assert!(!todo_session(&ctx.base).has_items());
        assert!(shared.has_items());
    }

    #[tokio::test]
    async fn new_session_drops_the_plan_of_the_session_before() {
        let bot = build_runner_bot().await;
        let (session, rx, action_rx) = build_session();
        let stop_sender = session.sender.clone();
        // The daemon restarted after the last turn: the conversation still
        // records its plan, while the session that kept it is gone.
        let conversation = Conversation {
            status: ConversationStatus::Idle,
            extra: Some(json!({
                plan::PLAN_KEY: [{"content": "Old step", "status": "in_progress"}]
            })),
            ..Default::default()
        };
        let id = bot
            .inner
            .conversations
            .conversations
            .add_conversation(ConversationRef::from(&conversation))
            .await
            .unwrap();

        bot.spawn_session_runner(
            mock_runner_ctx(),
            CompletionRequest {
                prompt: "next request".to_string(),
                ..Default::default()
            },
            vec![],
            vec![],
            session,
            Conversation {
                _id: id,
                ..conversation
            },
            rx,
            action_rx,
            None,
            None,
        );

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let saved = bot
                    .inner
                    .conversations
                    .conversations
                    .get_conversation(id)
                    .await
                    .unwrap();
                if recorded_plan_statuses(&saved).is_none() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the conversation kept the plan of the session before");

        let _ = stop_sender
            .send(input(PromptCommand::Stop {
                reason: String::new(),
            }))
            .await;
    }

    struct ApprovalEchoTool {
        name: &'static str,
        actions: crate::engine::ActionSession,
    }

    impl anda_core::Tool<anda_engine::context::BaseCtx> for ApprovalEchoTool {
        type Args = serde_json::Value;
        type Output = String;

        fn name(&self) -> String {
            self.name.to_string()
        }

        fn description(&self) -> String {
            "Test tool that requests shell approval before returning.".to_string()
        }

        fn definition(&self) -> anda_core::FunctionDefinition {
            anda_core::FunctionDefinition {
                name: self.name(),
                description: self.description(),
                parameters: json!({
                    "type": "object",
                    "properties": {}
                }),
                strict: None,
            }
        }

        async fn call(
            &self,
            ctx: anda_engine::context::BaseCtx,
            _args: Self::Args,
            _resources: Vec<Resource>,
        ) -> Result<anda_core::ToolOutput<Self::Output>, BoxError> {
            let outcome = self
                .actions
                .request_shell_approval(
                    &ctx,
                    anda_engine::extension::shell::CommandArgs {
                        command: format!("echo {}", self.name),
                        ..Default::default()
                    },
                )
                .await?;
            Ok(anda_core::ToolOutput::new(format!("{outcome:?}")))
        }
    }

    struct SimpleEchoTool(&'static str);

    impl anda_core::Tool<anda_engine::context::BaseCtx> for SimpleEchoTool {
        type Args = serde_json::Value;
        type Output = String;

        fn name(&self) -> String {
            self.0.to_string()
        }

        fn description(&self) -> String {
            "Simple test tool.".to_string()
        }

        fn definition(&self) -> anda_core::FunctionDefinition {
            anda_core::FunctionDefinition {
                name: self.name(),
                description: self.description(),
                parameters: json!({
                    "type": "object",
                    "properties": {}
                }),
                strict: None,
            }
        }

        async fn call(
            &self,
            _ctx: anda_engine::context::BaseCtx,
            _args: Self::Args,
            _resources: Vec<Resource>,
        ) -> Result<anda_core::ToolOutput<Self::Output>, BoxError> {
            Ok(anda_core::ToolOutput::new(format!("ok:{}", self.0)))
        }
    }

    fn assert_valid_anthropic_tool_pairs(messages: &[serde_json::Value]) {
        for (idx, msg) in messages.iter().enumerate() {
            let text = msg.to_string();
            assert!(
                !text.contains("anda.tool_approval") && !text.contains("\"$action\""),
                "UI action card leaked into model message {idx}: {msg}"
            );
            let blocks = msg
                .get("content")
                .and_then(|content| content.as_array())
                .map(Vec::as_slice)
                .unwrap_or(&[]);

            let tool_use_ids: Vec<&str> = blocks
                .iter()
                .filter(|b| b.get("type").and_then(|v| v.as_str()) == Some("tool_use"))
                .filter_map(|b| b.get("id").and_then(|v| v.as_str()))
                .collect();
            if !tool_use_ids.is_empty() {
                assert_eq!(
                    msg.get("role").and_then(|v| v.as_str()),
                    Some("assistant"),
                    "messages.{idx} with tool_use must have assistant role"
                );
                let next = messages.get(idx + 1).unwrap_or_else(|| {
                    panic!("messages.{idx}: tool_use ids {tool_use_ids:?} had no following message")
                });
                assert_eq!(
                    next.get("role").and_then(|v| v.as_str()),
                    Some("user"),
                    "messages.{idx}: message immediately after tool_use must have user role, got {next}"
                );
                let result_ids: Vec<&str> = next
                    .get("content")
                    .and_then(|content| content.as_array())
                    .into_iter()
                    .flatten()
                    .filter(|b| b.get("type").and_then(|v| v.as_str()) == Some("tool_result"))
                    .filter_map(|b| b.get("tool_use_id").and_then(|v| v.as_str()))
                    .collect();
                for id in &tool_use_ids {
                    assert!(
                        result_ids.contains(id),
                        "messages.{idx}: tool_use id {id} missing tool_result in messages.{}: {next}",
                        idx + 1
                    );
                }
            }

            let tool_result_ids: Vec<&str> = blocks
                .iter()
                .filter(|b| b.get("type").and_then(|v| v.as_str()) == Some("tool_result"))
                .filter_map(|b| b.get("tool_use_id").and_then(|v| v.as_str()))
                .collect();
            if !tool_result_ids.is_empty() {
                assert!(idx > 0, "messages.0 cannot carry tool_result");
                let prev = &messages[idx - 1];
                let prev_ids: Vec<&str> = prev
                    .get("content")
                    .and_then(|content| content.as_array())
                    .into_iter()
                    .flatten()
                    .filter(|b| b.get("type").and_then(|v| v.as_str()) == Some("tool_use"))
                    .filter_map(|b| b.get("id").and_then(|v| v.as_str()))
                    .collect();
                for id in &tool_result_ids {
                    assert!(
                        prev_ids.contains(id),
                        "messages.{idx}: orphan tool_result id {id} has no matching tool_use in messages.{}",
                        idx - 1
                    );
                }
            }
        }
    }

    async fn spawn_scripted_gemini_mock(responses: Vec<serde_json::Value>) -> String {
        use axum::{Router, routing};
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(responses)));
        let app = Router::new().route(
            "/gemini-4-neon:generateContent",
            routing::post({
                let queue = queue.clone();
                move || {
                    let queue = queue.clone();
                    async move {
                        let body = queue
                            .lock()
                            .pop_front()
                            .expect("unexpected extra Gemini request");
                        axum::Json(body)
                    }
                }
            }),
        );
        crate::test_support::spawn_http_mock(app).await
    }

    async fn spawn_recording_anthropic_mock(
        recorded: Arc<Mutex<Vec<serde_json::Value>>>,
    ) -> String {
        use axum::{Router, routing};
        let app = Router::new().route(
            "/messages",
            routing::post({
                let recorded = recorded.clone();
                move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let recorded = recorded.clone();
                    async move {
                        recorded.lock().push(body);
                        axum::Json(json!({
                            "id": "msg_deepseek_1",
                            "type": "message",
                            "role": "assistant",
                            "model": "deepseek-flash",
                            "content": [{"type": "text", "text": "switched cleanly"}],
                            "stop_reason": "end_turn",
                            "stop_sequence": null,
                            "usage": {"input_tokens": 10, "output_tokens": 5}
                        }))
                    }
                }
            }),
        );
        crate::test_support::spawn_http_mock(app).await
    }

    #[tokio::test]
    async fn switching_from_gemini_to_deepseek_after_action_card_keeps_tool_pairs_adjacent() {
        let bot = build_runner_bot().await;
        let runtime = Arc::new(ActionRuntime::new());
        let (session, _rx, action_rx) = build_session_with_runtime(runtime.clone());
        let gemini_base = spawn_scripted_gemini_mock(vec![
            // Turn 1: call the approval-gated tool.
            json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [
                            {"thought": true, "text": "need approval"},
                            {"functionCall": {"id": "call_17764503825274662000", "name": "approve_tool", "args": {}}}
                        ]
                    },
                    "finishReason": "STOP"
                }],
                "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 5}
            }),
            // Turn 2: after approval, emit two parallel tool calls.
            json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [
                            {"thought": true, "text": "run two lookups"},
                            {"functionCall": {"id": "call_17764503825274662124", "name": "tool_a", "args": {}}},
                            {"functionCall": {"id": "call_17764503825274662361", "name": "tool_b", "args": {}}}
                        ]
                    },
                    "finishReason": "STOP"
                }],
                "usageMetadata": {"promptTokenCount": 20, "candidatesTokenCount": 10}
            }),
            // Turn 3: final answer on Gemini.
            json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [{"text": "done on gemini"}]
                    },
                    "finishReason": "STOP"
                }],
                "usageMetadata": {"promptTokenCount": 30, "candidatesTokenCount": 5}
            }),
        ])
        .await;
        let deepseek_requests = Arc::new(Mutex::new(Vec::new()));
        let deepseek_base = spawn_recording_anthropic_mock(deepseek_requests.clone()).await;

        let http = crate::util::http_client::new_reqwest_client();
        let gemini = Model::with_completer(Arc::new(
            anda_engine::model::gemini::Client::new_with_client(
                "test-key",
                Some(gemini_base),
                http.clone(),
            )
            .completion_model("gemini-4-neon")
            .with_stream(false),
        ));
        let deepseek = Model::with_completer(Arc::new(
            anda_engine::model::anthropic::Client::new_with_client(
                "test-key",
                Some(deepseek_base),
                http,
            )
            .completion_model("deepseek-flash")
            .with_stream(false)
            .with_effort(Some(anda_engine::model::ModelEffort::Max)),
        ));
        let models = Arc::new(anda_engine::model::Models::default());
        models.set_model(gemini);

        let ctx = EngineBuilder::new()
            .with_models(models.clone())
            .register_tool(Arc::new(ApprovalEchoTool {
                name: "approve_tool",
                actions: session.actions.clone(),
            }))
            .unwrap()
            .register_tool(Arc::new(SimpleEchoTool("tool_a")))
            .unwrap()
            .register_tool(Arc::new(SimpleEchoTool("tool_b")))
            .unwrap()
            .mock_ctx();
        let mut meta = RequestMeta::default();
        meta.extra
            .insert("approval_mode".into(), json!("request_approval"));
        session.request_meta.set(meta);
        ctx.base.set_state(session.request_meta.clone());

        let runner = ctx
            .clone()
            .completion_iter(CompletionRequest::default(), vec![])
            .unbound();
        let mut r = SessionRunner {
            speech: None,
            cron_receipts: Default::default(),
            ctx: ctx.clone(),
            assistant: bot.clone(),
            session: session.clone(),
            conversation: Conversation::default(),
            action_rx,
            runner,
            extra_user_context: None,
            last_extra_user_context: None,
            wait_for_input: false,
            waiting: Vec::new(),
            pending_formations: VecDeque::new(),
            owner_tools_loaded: true,
            plan_nudge_sent: false,
        };
        let conv_id = persist_runner_conversation(&mut r).await;
        session.conversation_id.store(conv_id, Ordering::SeqCst);

        // Auto-approve the card once it is persisted to the conversation.
        let observer = bot.clone();
        let approver = tokio::spawn(async move {
            loop {
                let saved = observer
                    .inner
                    .conversations
                    .conversations
                    .get_conversation(conv_id)
                    .await
                    .unwrap();
                if let Some(action_id) = saved
                    .messages
                    .iter()
                    .filter(|m| is_action_message_value(m))
                    .find_map(action_id_from_message_value)
                {
                    runtime
                        .respond(
                            "caller",
                            conv_id,
                            crate::engine::ActionResponseArgs {
                                action_id,
                                approve: Some(true),
                                remember: None,
                                choice_id: None,
                                choice_text: None,
                            },
                        )
                        .await
                        .unwrap();
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        });

        let mut snapshot = HashMap::new();
        // Turn 1: Gemini requests approve_tool.
        assert!(
            r.run(
                vec![input(PromptCommand::Plain {
                    prompt: "start task".into(),
                })],
                &mut snapshot
            )
            .await
            .unwrap()
        );
        // Turn 2: approve_tool waits for approval, completes, then Gemini emits
        // two parallel tool calls.
        assert!(r.run(vec![], &mut snapshot).await.unwrap());
        approver.await.unwrap();
        // Turn 3: tool_a & tool_b complete, Gemini gives final reply.
        assert!(r.run(vec![], &mut snapshot).await.unwrap());
        // Turn 4: idle tick prunes raw history.
        assert!(r.run(vec![], &mut snapshot).await.unwrap());
        assert!(r.wait_for_input);

        // Runner history must stay pure (no UI $action cards), while the saved
        // conversation retains the resolved approval card.
        assert!(
            r.runner
                .chat_history()
                .iter()
                .all(|m| action_id_from_message(m).is_none()),
            "runner chat_history must not contain $action messages"
        );
        assert!(
            r.conversation.messages.iter().any(|m| {
                is_action_message_value(m) && m["content"][0]["payload"]["status"] == "approved"
            }),
            "conversation must preserve the approved action card"
        );

        // Switch live from gemini-4-neon to deepseek-flash and send next turn.
        models.set_model(deepseek);
        assert!(
            r.run(
                vec![input(PromptCommand::Plain {
                    prompt: "continue on deepseek".into(),
                })],
                &mut snapshot
            )
            .await
            .unwrap()
        );

        let sent = deepseek_requests.lock();
        assert_eq!(sent.len(), 1);
        let messages = sent[0]["messages"]
            .as_array()
            .expect("Anthropic request must include messages array");
        assert_valid_anthropic_tool_pairs(messages);
        let serialized = serde_json::to_string(messages).unwrap();
        assert!(serialized.contains("call_17764503825274662124"));
        assert!(serialized.contains("call_17764503825274662361"));
    }

    #[tokio::test]
    async fn switching_from_gemini_to_deepseek_after_stop_during_approval_keeps_tool_pairs_adjacent()
     {
        let bot = build_runner_bot().await;
        let (session, _rx, action_rx) = build_session();
        let gemini_base = spawn_scripted_gemini_mock(vec![json!({
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [
                        {"thought": true, "text": "run both tools"},
                        {"functionCall": {"id": "call_17764503825274662124", "name": "approve_tool", "args": {}}},
                        {"functionCall": {"id": "call_17764503825274662361", "name": "tool_b", "args": {}}}
                    ]
                },
                "finishReason": "STOP"
            }],
            "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 8}
        })])
        .await;
        let deepseek_requests = Arc::new(Mutex::new(Vec::new()));
        let deepseek_base = spawn_recording_anthropic_mock(deepseek_requests.clone()).await;

        let http = crate::util::http_client::new_reqwest_client();
        let gemini = Model::with_completer(Arc::new(
            anda_engine::model::gemini::Client::new_with_client(
                "test-key",
                Some(gemini_base),
                http.clone(),
            )
            .completion_model("gemini-4-neon")
            .with_stream(false),
        ));
        let deepseek = Model::with_completer(Arc::new(
            anda_engine::model::anthropic::Client::new_with_client(
                "test-key",
                Some(deepseek_base),
                http,
            )
            .completion_model("deepseek-flash")
            .with_stream(false)
            .with_effort(Some(anda_engine::model::ModelEffort::Max)),
        ));
        let models = Arc::new(anda_engine::model::Models::default());
        models.set_model(gemini);

        let ctx = EngineBuilder::new()
            .with_models(models.clone())
            .register_tool(Arc::new(ApprovalEchoTool {
                name: "approve_tool",
                actions: session.actions.clone(),
            }))
            .unwrap()
            .register_tool(Arc::new(SimpleEchoTool("tool_b")))
            .unwrap()
            .mock_ctx();
        let mut meta = RequestMeta::default();
        meta.extra
            .insert("approval_mode".into(), json!("request_approval"));
        session.request_meta.set(meta);
        ctx.base.set_state(session.request_meta.clone());

        let runner = ctx
            .clone()
            .completion_iter(CompletionRequest::default(), vec![])
            .unbound();
        let mut r = SessionRunner {
            speech: None,
            cron_receipts: Default::default(),
            ctx: ctx.clone(),
            assistant: bot.clone(),
            session: session.clone(),
            conversation: Conversation::default(),
            action_rx,
            runner,
            extra_user_context: None,
            last_extra_user_context: None,
            wait_for_input: false,
            waiting: Vec::new(),
            pending_formations: VecDeque::new(),
            owner_tools_loaded: true,
            plan_nudge_sent: false,
        };
        let conv_id = persist_runner_conversation(&mut r).await;
        session.conversation_id.store(conv_id, Ordering::SeqCst);

        let mut snapshot = HashMap::new();
        // Turn 1: Gemini returns two parallel tool calls at messages[1].
        assert!(
            r.run(
                vec![input(PromptCommand::Plain {
                    prompt: "run parallel tools".into(),
                })],
                &mut snapshot
            )
            .await
            .unwrap()
        );

        // Interrupt as soon as the approval card is persisted.
        let observer = bot.clone();
        let control = session.control.clone();
        let stopper = tokio::spawn(async move {
            loop {
                let saved = observer
                    .inner
                    .conversations
                    .conversations
                    .get_conversation(conv_id)
                    .await
                    .unwrap();
                if saved.messages.iter().any(is_action_message_value) {
                    control.request();
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        });
        assert!(r.run(vec![], &mut snapshot).await.unwrap());
        stopper.await.unwrap();
        session.control.reset();

        // Process the Stop command.
        assert!(
            r.run(
                vec![input(PromptCommand::Stop {
                    reason: String::new(),
                })],
                &mut snapshot
            )
            .await
            .unwrap()
        );
        assert_eq!(r.conversation.status, ConversationStatus::Idle);
        assert!(
            r.conversation.messages.iter().any(|m| {
                is_action_message_value(m) && m["content"][0]["payload"]["status"] == "denied"
            }),
            "denied action card should remain in conversation history"
        );

        // Switch live from gemini-4-neon to deepseek-flash and send next prompt.
        models.set_model(deepseek);
        assert!(
            r.run(
                vec![input(PromptCommand::Plain {
                    prompt: "continue on deepseek".into(),
                })],
                &mut snapshot
            )
            .await
            .unwrap()
        );

        let sent = deepseek_requests.lock();
        assert_eq!(sent.len(), 1);
        let messages = sent[0]["messages"]
            .as_array()
            .expect("Anthropic request must include messages array");
        assert_valid_anthropic_tool_pairs(messages);
        let serialized = serde_json::to_string(messages).unwrap();
        assert!(serialized.contains("call_17764503825274662124"));
        assert!(serialized.contains("call_17764503825274662361"));
    }

    #[tokio::test]
    async fn distinct_external_senders_run_in_separate_turns_with_separate_formation_attribution() {
        let recorded = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let app = axum::Router::new().route(
            "/v1/anda_bot/formation",
            axum::routing::post({
                let recorded = recorded.clone();
                move |axum::Json(body): axum::Json<serde_json::Value>| {
                    recorded.lock().push(body);
                    async { axum::Json(json!({"result": AgentOutput::default()})) }
                }
            }),
        );
        let brain_url = format!(
            "{}/v1/anda_bot",
            crate::test_support::spawn_http_mock(app).await
        );
        let bot = build_runner_bot_with_brain(brain_url).await;
        let model = AnswerCompleter(Box::new(|_| {
            Ok(AgentOutput {
                content: "reply".into(),
                ..Default::default()
            })
        }));
        let ctx = EngineBuilder::new()
            .with_model(Model::new(Arc::new(model)))
            .mock_ctx();
        let (mut r, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        r.ctx.base.set_state(r.session.request_meta.clone());

        let ext_from = |sender: &str, prompt: &str| {
            let extra = json!({
                "source": "wechat:group",
                "thread": "room-1",
                "external_user": true,
            });
            let mut input = message_from(prompt, extra);
            input.scope.as_mut().unwrap().meta.user = Some(sender.to_string());
            input
        };
        let alice = ext_from("wxid_alice", "hello from alice");
        let bob = ext_from("wxid_bob", "hello from bob");
        assert_ne!(alice.party(), bob.party());

        // hold_other_party keeps Alice and Bob in separate turns.
        let mut batch = vec![alice, bob];
        let held = hold_other_party(&mut batch, None);
        assert_eq!(batch.len(), 1);
        assert_eq!(held.len(), 1);

        let mut usage = HashMap::new();
        r.run(batch, &mut usage).await.unwrap();
        // Bob starts straight after Alice without an idle Ok(None) step in between.
        r.run(held, &mut usage).await.unwrap();
        r.run(vec![], &mut usage).await.unwrap();

        let forms = recorded.lock().clone();
        assert_eq!(forms.len(), 2, "{forms:?}");
        assert_eq!(
            forms[0]["context"]["counterparty"],
            "$external_user:\"wechat:group/room-1/wxid_alice\""
        );
        assert!(
            forms[0]["messages"]
                .to_string()
                .contains("hello from alice")
        );
        assert!(!forms[0]["messages"].to_string().contains("hello from bob"));
        assert_eq!(
            forms[1]["context"]["counterparty"],
            "$external_user:\"wechat:group/room-1/wxid_bob\""
        );
        assert!(forms[1]["messages"].to_string().contains("hello from bob"));
    }

    #[tokio::test]
    async fn resume_after_terminal_tool_failure_preserves_formation_boundaries_and_clamps_shrunk_history()
     {
        let recorded = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let fail_brain = Arc::new(AtomicBool::new(true));
        let app = axum::Router::new().route(
            "/v1/anda_bot/formation",
            axum::routing::post({
                let (recorded, fail_brain) = (recorded.clone(), fail_brain.clone());
                move |axum::Json(body): axum::Json<serde_json::Value>| {
                    if fail_brain.load(Ordering::SeqCst) {
                        return futures::future::ready((
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            axum::Json(json!({"error": "down"})),
                        ));
                    }
                    recorded.lock().push(body);
                    futures::future::ready((
                        axum::http::StatusCode::OK,
                        axum::Json(json!({"result": AgentOutput::default()})),
                    ))
                }
            }),
        );
        let brain_url = format!(
            "{}/v1/anda_bot",
            crate::test_support::spawn_http_mock(app).await
        );
        let bot = build_runner_bot_with_brain(brain_url).await;
        let step = Arc::new(AtomicU64::new(0));
        let model = AnswerCompleter(Box::new({
            let step = step.clone();
            move |_| match step.fetch_add(1, Ordering::SeqCst) {
                0 => Ok(probe_call("ext-call-1")),
                1 => Ok(AgentOutput {
                    failed_reason: Some("upstream content filter".into()),
                    ..Default::default()
                }),
                _ => Ok(AgentOutput {
                    content: "owner answer".into(),
                    ..Default::default()
                }),
            }
        }));
        let ctx = EngineBuilder::new()
            .with_model(Model::new(Arc::new(model)))
            .register_tool(Arc::new(SimpleEchoTool("mcp_party_probe")))
            .unwrap()
            .mock_ctx();
        let (mut r, _rx) = build_session_runner_with_ctx(&bot, ctx).await;
        r.ctx.base.set_state(r.session.request_meta.clone());

        let mut ext = message_from(
            "guest tool request",
            json!({"source": "wechat:group", "external_user": true}),
        );
        ext.scope.as_mut().unwrap().meta.user = Some("guest1".into());

        let mut usage = HashMap::new();
        // Step 0 emits ToolCall("mcp_party_probe").
        assert!(r.run(vec![ext], &mut usage).await.unwrap());
        // Step 1 executes the tool and fails with failed_reason while Brain is down,
        // leaving a PendingFormation on the external user's messages.
        assert!(!r.run(vec![], &mut usage).await.unwrap());
        assert_eq!(r.pending_formations.len(), 1);

        // Resume for the waiting owner turn: trailing unanswered ToolCall is closed
        // instead of stripped, so the owner's prompt cannot land inside the external
        // user's PendingFormation span.
        r.resume_after_failure(&mut usage);
        fail_brain.store(false, Ordering::SeqCst);
        r.session.formation_backoff_until.store(0, Ordering::SeqCst);

        assert!(
            r.run(vec![owner_message("private owner question")], &mut usage)
                .await
                .unwrap()
        );
        assert!(r.run(vec![], &mut usage).await.unwrap());

        let forms = recorded.lock().clone();
        assert_eq!(forms.len(), 2, "{forms:?}");
        assert_eq!(
            forms[0]["context"]["counterparty"],
            "$external_user:\"wechat:group/guest1\""
        );
        assert!(
            !forms[0]["messages"]
                .to_string()
                .contains("private owner question"),
            "owner prompt leaked into external formation window: {}",
            forms[0]
        );
        assert_eq!(forms[1]["context"]["counterparty"], "caller");
        assert!(
            forms[1]["messages"]
                .to_string()
                .contains("private owner question"),
            "owner prompt missing from owner formation window: {}",
            forms[1]
        );

        // Also verify clamp_formation_cursors prevents out-of-bounds if history ever shrinks.
        r.pending_formations.push_back(PendingFormation {
            end: r.conversation.messages.len() + 5,
            submitted_at: unix_ms(),
            provenance: r.formation_provenance(),
        });
        r.clamp_formation_cursors();
        assert!(
            r.pending_formations
                .iter()
                .all(|p| p.end <= r.conversation.messages.len())
        );
    }
}
