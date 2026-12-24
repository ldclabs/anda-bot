//! Startup self-check: resume interrupted source-bound conversations after a
//! daemon restart, and repair the statuses and owners recorded for their
//! sources.

use anda_core::{BoxError, CompletionRequest};
use anda_engine::{
    context::AgentCtx,
    memory::{Conversation, ConversationStatus},
    unix_ms,
};
use ic_auth_types::Xid;
use std::collections::{HashMap, HashSet};

use super::{
    AndaBot, SessionSpec,
    instructions::available_tool_names,
    meta::{
        conversation_chat_history, request_meta_for_conversation, request_meta_from_conversation,
    },
    session::SessionRequestMeta,
};
use crate::engine::{
    conversation::{RequestState, SourceStateRepair},
    system::{system_runtime_prompt, system_user_message},
};

/// How long after its last update an interrupted conversation is still resumed.
const RESUME_WINDOW_MS: u64 = 3 * 24 * 3600 * 1000;

struct StartupConversation {
    source_key: String,
    conversation: Conversation,
}

impl AndaBot {
    pub(super) async fn startup_self_check(&self, ctx: AgentCtx) {
        let now_ms = unix_ms();
        for candidate in self.startup_source_candidates(now_ms).await {
            if !should_auto_resume_conversation(&candidate.conversation.status) {
                continue;
            }
            let conversation = candidate.conversation._id;
            // One unrecoverable conversation must not strand the others.
            let result = if candidate.conversation.updated_at + RESUME_WINDOW_MS > now_ms {
                let prompt = startup_recovery_prompt(&candidate.conversation);
                self.continue_startup_conversation(
                    ctx.with_caller(candidate.conversation.user),
                    candidate,
                    prompt,
                )
                .await
            } else {
                self.settle_interrupted_conversation(conversation, &candidate.source_key)
                    .await
            };
            if let Err(err) = result {
                log::error!(conversation; "startup self-check could not resume conversation: {err}");
            }
        }
    }

    async fn startup_source_candidates(&self, now_ms: u64) -> Vec<StartupConversation> {
        let source_conversations = self.inner.conversations.source_conversations();
        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        let mut repairs = HashMap::new();

        for (source_key, state) in source_conversations {
            if state.conv_id == 0 {
                continue;
            }
            // Sources that already record their owner, are not resumable, and
            // are older than the resume window need neither repair nor
            // resumption; skipping them avoids scanning up to 1024 DB records
            // on every daemon start.
            if state.user.is_some()
                && (state.fresh || !should_auto_resume_conversation(&state.status))
                && state.timestamp.saturating_add(RESUME_WINDOW_MS) <= now_ms
            {
                continue;
            }

            match self.latest_conversation_in_chain(state.conv_id, None).await {
                Ok(None) => {}
                Ok(Some(conversation)) => {
                    let fresh = state.fresh;
                    if state.status != conversation.status || state.user.is_none() {
                        repairs.insert(
                            source_key.clone(),
                            SourceStateRepair {
                                observed: state,
                                status: conversation.status.clone(),
                                user: conversation.user,
                            },
                        );
                    }
                    if !fresh && seen.insert(conversation._id) {
                        candidates.push(StartupConversation {
                            source_key,
                            conversation,
                        });
                    }
                }
                Err(err) => {
                    log::warn!(
                        source = source_key,
                        conversation = state.conv_id;
                        "startup self-check failed to load source conversation: {err}"
                    );
                }
            }
        }

        if let Err(err) = self.inner.conversations.repair_source_states(repairs).await {
            log::warn!("startup self-check could not repair source states: {err}");
        }

        candidates.sort_by(|left, right| {
            right
                .conversation
                .updated_at
                .cmp(&left.conversation.updated_at)
                .then_with(|| right.conversation._id.cmp(&left.conversation._id))
        });
        candidates
    }

    /// Ends the turn a restart cut off where nothing resumes it, so that no
    /// client shows it as running for good. The next message continues the
    /// conversation.
    async fn settle_interrupted_conversation(
        &self,
        id: u64,
        source_key: &str,
    ) -> Result<(), BoxError> {
        // The user may have continued it since the scan: read it again where
        // no session can start on it meanwhile.
        let _session_creation_guard = self.inner.session_creation_lock.lock().await;
        let mut conversation = self
            .inner
            .conversations
            .conversations
            .get_conversation(id)
            .await?;
        let live = self.find_joinable_session(
            &conversation.thread.unwrap_or_default(),
            source_key,
            &conversation.user.to_string(),
        );
        if live.is_some() || !should_auto_resume_conversation(&conversation.status) {
            return Ok(());
        }
        let now_ms = unix_ms();
        conversation.append_messages(vec![system_user_message(
            system_runtime_prompt(
                "task interrupted",
                "Anda restarted before the current task finished, so it stopped here. The conversation is idle and ready for the next message.",
            ),
            now_ms,
        )]);
        conversation.status = ConversationStatus::Idle;
        conversation.updated_at = now_ms;
        self.persist_conversation_state(&conversation).await
    }

    async fn continue_startup_conversation(
        &self,
        ctx: AgentCtx,
        candidate: StartupConversation,
        prompt: String,
    ) -> Result<(), BoxError> {
        let mut conversation = candidate.conversation;
        let parents = conversation
            .extra
            .as_ref()
            .and_then(|v| v.get("memory_source_parents"))
            .map(|value| serde_json::from_value::<Vec<String>>(value.clone()))
            .transpose()?
            .unwrap_or_default();
        if parents.len() > 15 {
            return Err("Memory source ancestry exceeds the supported nesting limit".into());
        }
        ctx.base
            .set_state(super::memory_policy::InheritedMemorySources(parents));
        ctx.base
            .set_state(super::memory_policy::MemoryPolicy::from_conversation(
                &conversation,
            )?);
        if let Some(thread) = &conversation.thread
            && self.get_session(thread).is_some()
        {
            return Ok(());
        }
        let chat_history = conversation_chat_history(&conversation);

        let now_ms = unix_ms();
        let mut meta = request_meta_from_conversation(&conversation, &candidate.source_key);
        meta = request_meta_for_conversation(&meta, conversation._id);
        let RequestState {
            workspace,
            source,
            source_key,
            ..
        } = self.inner.conversations.state_from_meta(&meta);
        if !self.inner.active_im_channels.contains(&source) {
            return self
                .settle_interrupted_conversation(conversation._id, &candidate.source_key)
                .await;
        }

        let agent_label = ctx.label.clone();
        let ctx = ctx.child(Self::NAME, &agent_label)?;
        ctx.base.set_state(SessionRequestMeta::new(meta.clone()));
        self.attach_tool_catalog(&ctx, &meta).await;
        #[cfg(feature = "code-mode")]
        let has_recovery = if let Some(mode) = &self.inner.code_mode {
            mode.prepare_recovery(&ctx.base, &meta, &conversation).await
        } else {
            false
        };
        #[cfg(not(feature = "code-mode"))]
        let has_recovery = false;
        if chat_history.is_empty() && !has_recovery {
            // A restart during attachment preparation can leave the source
            // bound to a Submitted conversation with no prompt to replay.
            return self
                .settle_interrupted_conversation(conversation._id, &candidate.source_key)
                .await;
        }
        self.ensure_plan_owner(&conversation.user, &meta)?;

        log::warn!(
            conversation = conversation._id,
            status = conversation.status.to_string(),
            source = source_key;
            "startup self-check continuing conversation from source"
        );
        let home_dir = self.inner.home_dir.to_string_lossy().to_string();
        let available_tools = available_tool_names(&ctx).await;
        let instructions = self
            .build_system_instructions_for_user(
                &ctx,
                &conversation.user,
                &home_dir,
                &workspace,
                &available_tools,
                true,
                now_ms,
            )
            .await?;
        let tools = self.initial_tools(&ctx.base, &meta, &available_tools, Vec::new(), now_ms);
        let initial_req = CompletionRequest {
            instructions,
            prompt,
            chat_history: chat_history.clone(),
            tools: Self::preload_definitions(&ctx, &tools).await,
            tool_choice_required: false,
            ..Default::default()
        };
        #[cfg(feature = "code-mode")]
        let initial_req = match &self.inner.code_mode {
            Some(mode) => mode.initial_interfaces(&ctx.base, initial_req),
            None => initial_req,
        };

        let session_request_meta = SessionRequestMeta::new(meta.clone());
        // A fresh id when the conversation has no thread: the zero default id
        // would collide across resumed conversations in the session map.
        let sess_id = match conversation.thread {
            Some(thread) => thread,
            None => Xid::new(),
        };

        // Same discipline as AndaBot::run(): the instruction build above spans
        // slow brain/DB calls, so a channel message may have created a session
        // for this conversation meanwhile. Re-check under the session creation
        // lock and hold it through insert_session, or two runners for the same
        // session id would race persist_conversation_state and the orphan's
        // detach_session would later evict the healthy runner.
        let caller = conversation.user.to_string();
        let _session_creation_guard = self.inner.session_creation_lock.lock().await;
        if self
            .find_joinable_session(&sess_id, &source_key, &caller)
            .is_some()
        {
            return Ok(());
        }

        conversation.thread = Some(sess_id);
        conversation.status = ConversationStatus::Working;
        conversation.updated_at = now_ms;
        self.persist_conversation_state(&conversation).await?;

        let (session, rx, action_rx) = self.create_session(
            &ctx,
            SessionSpec {
                sess_id,
                caller,
                workspace,
                source_key,
                conversation_id: conversation._id,
                request_meta: session_request_meta,
                meta: &meta,
                initial_goal: None,
                formation_topic: Some("startup_self_check"),
                active_at_ms: now_ms,
            },
        );

        self.spawn_session_runner(
            ctx,
            initial_req,
            vec![],
            chat_history,
            session,
            conversation,
            rx,
            action_rx,
            None,
            None,
        );
        Ok(())
    }
}

fn should_auto_resume_conversation(status: &ConversationStatus) -> bool {
    matches!(
        status,
        ConversationStatus::Submitted | ConversationStatus::Working
    )
}

fn startup_recovery_prompt(conversation: &Conversation) -> String {
    system_runtime_prompt(
        "startup recovery",
        format!(
            "Startup self-check found this conversation in {:?} state after the process restarted. Continue from the latest saved history. If the previous user request is still incomplete, resume it and send the next useful progress update. If it already appears complete, briefly explain that the session was recovered and ask for the next step. Avoid repeating old content unnecessarily.",
            conversation.status
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_status_policy_resumes_only_running_states() {
        assert!(should_auto_resume_conversation(
            &ConversationStatus::Submitted
        ));
        assert!(should_auto_resume_conversation(
            &ConversationStatus::Working
        ));
        assert!(!should_auto_resume_conversation(&ConversationStatus::Idle));
        assert!(!should_auto_resume_conversation(
            &ConversationStatus::Completed
        ));
        assert!(!should_auto_resume_conversation(
            &ConversationStatus::Cancelled
        ));
        assert!(!should_auto_resume_conversation(
            &ConversationStatus::Failed
        ));
    }
}
