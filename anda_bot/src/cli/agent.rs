use anda_core::{AgentInput, AgentOutput, BoxError, Message, RequestMeta, Usage};
use anda_engine::memory::{Conversation, ConversationStatus};
use clap::{ArgGroup, Args, Subcommand};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use crate::{
    gateway,
    gateway::{MAX_CONVERSATION_CHAIN, is_terminal_conversation_status},
    util::{request_meta::keys, text::read_text_file},
};

const DEFAULT_POLL_INTERVAL_MS: u64 = 1000;

#[derive(Subcommand)]
pub enum AgentCommand {
    /// Run an agent once and wait until the response is complete.
    Run(AgentRunCommand),
}

#[derive(Args)]
#[command(group(ArgGroup::new("prompt_source").required(true).args(["prompt", "prompt_file"])))]
pub struct AgentRunCommand {
    /// Brain memory policy for a new conversation (not incognito; requires a new conversation or `/new`).
    #[arg(long, value_enum)]
    memory_mode: Option<crate::engine::MemoryMode>,
    /// Agent name. Empty value uses the default agent.
    #[arg(long, default_value = "")]
    name: String,

    /// User prompt sent to the agent.
    #[arg(long)]
    prompt: Option<String>,

    /// File containing the prompt.
    #[arg(long)]
    prompt_file: Option<PathBuf>,

    /// Workspace for this request; registers it for native shell commands.
    #[arg(long)]
    workspace: Option<PathBuf>,

    /// Stable session id. Stored as request metadata thread.
    #[arg(long)]
    session_id: Option<String>,

    /// Optional request metadata as a JSON object.
    #[arg(long)]
    meta: Option<String>,

    /// Optional path for the complete AgentOutput JSON.
    #[arg(long)]
    output_json: Option<PathBuf>,

    /// Maximum seconds for submission and completion. 0 disables the overall timeout.
    #[arg(long, default_value_t = 0)]
    wait_timeout_secs: u64,

    /// Poll interval in milliseconds while waiting for completion (minimum 500).
    #[arg(long, default_value_t = DEFAULT_POLL_INTERVAL_MS)]
    poll_interval_ms: u64,
}

pub async fn run(client: &gateway::Client, cmd: AgentCommand) -> Result<(), BoxError> {
    match cmd {
        AgentCommand::Run(cmd) => run_once(client, cmd).await,
    }
}

async fn run_once(client: &gateway::Client, cmd: AgentRunCommand) -> Result<(), BoxError> {
    let prompt = read_prompt(cmd.prompt.as_deref(), cmd.prompt_file.as_ref()).await?;
    let workspace = cmd
        .workspace
        .as_deref()
        .map(std::path::absolute)
        .transpose()?;

    let mut meta = parse_meta(cmd.meta)?;
    if let Some(mode) = cmd.memory_mode {
        if !cmd.name.is_empty() && cmd.name != crate::engine::AndaBot::NAME {
            return Err("--memory-mode is supported only by the Anda Bot agent".into());
        }
        meta.extra
            .insert("memory_mode".into(), serde_json::to_value(mode)?);
    }
    apply_agent_meta_defaults(&mut meta, workspace.as_deref(), cmd.session_id.as_deref());

    let mut input = AgentInput::new(cmd.name, prompt);
    input.meta = Some(meta);

    let output = run_agent_to_completion(
        client,
        &input,
        wait_timeout(cmd.wait_timeout_secs),
        Duration::from_millis(cmd.poll_interval_ms.max(500)),
    )
    .await?;

    let json = serde_json::to_string_pretty(&output)?;
    if let Some(path) = cmd.output_json.as_ref() {
        write_text(path, &json).await?;
    }

    println!("\n{json}");

    if let Some(reason) = output.failed_reason.as_deref()
        && !reason.trim().is_empty()
    {
        return Err(format!("agent failed: {reason}").into());
    }

    Ok(())
}

async fn read_prompt(
    prompt: Option<&str>,
    prompt_file: Option<&PathBuf>,
) -> Result<String, BoxError> {
    match (prompt, prompt_file) {
        (Some(_), Some(_)) => Err("--prompt and --prompt-file cannot be used together".into()),
        (Some(prompt), None) => Ok(prompt.to_string()),
        (None, Some(path)) => Ok(read_text_file(path).await?),
        (None, None) => Err("--prompt or --prompt-file is required".into()),
    }
}

fn wait_timeout(secs: u64) -> Option<Duration> {
    (secs > 0).then(|| Duration::from_secs(secs))
}

fn parse_meta(meta: Option<String>) -> Result<RequestMeta, BoxError> {
    match meta {
        Some(meta) => {
            Ok(serde_json::from_str(&meta).map_err(|e| format!("invalid --meta JSON: {e}"))?)
        }
        None => Ok(RequestMeta::default()),
    }
}

fn apply_agent_meta_defaults(
    meta: &mut RequestMeta,
    workspace: Option<&Path>,
    session_id: Option<&str>,
) {
    // `agent run` is a one-shot command. The daemon otherwise keeps its
    // unbound runner idle for later interactive turns, so polling would never
    // observe a terminal conversation state after the model stops.
    meta.extra
        .insert(keys::FINISH_WHEN_IDLE.to_string(), true.into());

    if let Some(workspace) = workspace {
        meta.extra
            .entry(keys::WORKSPACE.to_string())
            .or_insert_with(|| json!(workspace.to_string_lossy().to_string()));
    }
    // Match the conversation router's default source using the effective
    // workspace, including an explicit --meta override. Shell authorization
    // reads request metadata directly rather than the router's derived state.
    if let Some(workspace) = meta.get_extra_as::<String>(keys::WORKSPACE) {
        meta.extra
            .entry(keys::SOURCE.to_string())
            .or_insert_with(|| json!(format!("cli:{workspace}")));
    }

    if let Some(session_id) = session_id.filter(|session_id| !session_id.trim().is_empty()) {
        meta.extra
            .entry(keys::THREAD.to_string())
            .or_insert_with(|| json!(session_id));
    }
}

async fn run_agent_to_completion(
    client: &gateway::Client,
    input: &AgentInput,
    timeout: Option<Duration>,
    poll_interval: Duration,
) -> Result<AgentOutput, BoxError> {
    let operation = async {
        let initial = client.agent_run_in_cli_workspace(input).await?;
        wait_for_agent_output(client, initial, poll_interval).await
    };
    match timeout {
        Some(timeout) => tokio::time::timeout(timeout, operation)
            .await
            .map_err(|_| format!("agent did not complete within {timeout:?}; the daemon may still be running the task"))?,
        None => operation.await,
    }
}

async fn wait_for_agent_output(
    client: &gateway::Client,
    initial: AgentOutput,
    poll_interval: Duration,
) -> Result<AgentOutput, BoxError> {
    let Some(root_id) = initial.conversation else {
        return Ok(initial);
    };

    let mut conversations = Vec::new();
    let mut current_id = root_id;
    let mut messages_offset = 0;
    let mut artifacts_offset = 0;

    loop {
        let delta = client
            .get_conversation_delta(current_id, messages_offset, artifacts_offset)
            .await?;
        messages_offset += delta.messages.len();
        artifacts_offset += delta.artifacts.len();
        if delta.child.is_none() && !is_terminal_conversation_status(&delta.status) {
            tokio::time::sleep(poll_interval).await;
            continue;
        }

        // Final snapshots preserve in-place history edits (for example approval
        // actions) that append-only deltas cannot describe.
        let conversation = client.get_conversation(current_id).await?;
        upsert_conversation(&mut conversations, conversation)?;

        let last = conversations
            .last()
            .expect("conversation list is populated after upsert");

        if let Some(child_id) = last.child {
            // The chain holds every conversation followed so far, the current
            // one included, so this is the only cycle check needed.
            if conversations.iter().any(|conv| conv._id == child_id) {
                return Err(
                    format!("conversation child chain contains a cycle at {child_id}").into(),
                );
            }
            current_id = child_id;
            messages_offset = 0;
            artifacts_offset = 0;
            continue;
        }

        if is_terminal_conversation_status(&last.status) {
            return Ok(output_from_conversation_chain(initial, conversations));
        }

        tokio::time::sleep(poll_interval).await;
    }
}

fn upsert_conversation(
    conversations: &mut Vec<Conversation>,
    conversation: Conversation,
) -> Result<(), BoxError> {
    if let Some(last) = conversations.last_mut()
        && last._id == conversation._id
    {
        *last = conversation;
        return Ok(());
    }

    if conversations.len() >= MAX_CONVERSATION_CHAIN {
        return Err(
            format!("conversation child chain is longer than {MAX_CONVERSATION_CHAIN}").into(),
        );
    }
    conversations.push(conversation);
    Ok(())
}

fn output_from_conversation_chain(
    mut output: AgentOutput,
    conversations: Vec<Conversation>,
) -> AgentOutput {
    let Some(last) = conversations.last() else {
        return output;
    };
    output.conversation = Some(last._id);
    output.failed_reason = last.failed_reason.clone().or_else(|| match last.status {
        ConversationStatus::Cancelled => Some("conversation cancelled".to_string()),
        ConversationStatus::Failed => Some("conversation failed".to_string()),
        _ => None,
    });

    let mut usage = Usage::default();
    let mut chat_history = Vec::new();
    let mut artifacts = Vec::new();
    for conversation in conversations {
        usage.accumulate(&conversation.usage);
        artifacts.extend(conversation.artifacts);
        chat_history.extend(
            conversation
                .messages
                .into_iter()
                .filter_map(|message| serde_json::from_value::<Message>(message).ok()),
        );
    }

    output.content = latest_assistant_text(&chat_history).unwrap_or_default();
    output.thoughts = latest_assistant_thoughts(&chat_history);
    output.usage = usage;
    output.chat_history = chat_history;
    output.artifacts = artifacts;
    output
}

fn latest_assistant_text(messages: &[Message]) -> Option<String> {
    messages
        .iter()
        .rev()
        .filter(|message| message.role == "assistant")
        .filter_map(Message::text)
        .find(|text| !text.trim().is_empty())
}

fn latest_assistant_thoughts(messages: &[Message]) -> Option<String> {
    messages
        .iter()
        .rev()
        .filter(|message| message.role == "assistant")
        .filter_map(Message::thoughts)
        .find(|text| !text.trim().is_empty())
}

async fn write_text(path: &Path, text: &str) -> Result<(), BoxError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(path, text).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::tool_response::ToolResponse;
    use anda_core::{ContentPart, ToolInput};

    #[test]
    fn agent_meta_defaults_preserve_explicit_values_and_enable_one_shot() {
        let mut meta: RequestMeta = serde_json::from_value(json!({
            "source": "custom",
            "workspace": "/tmp/custom",
            "finish_when_idle": false,
        }))
        .unwrap();

        apply_agent_meta_defaults(&mut meta, Some(Path::new("/tmp/project")), Some("s1"));

        assert_eq!(meta.user.as_deref(), None);
        assert_eq!(
            meta.get_extra_as::<String>("source"),
            Some("custom".to_string())
        );
        assert_eq!(
            meta.get_extra_as::<String>("workspace"),
            Some("/tmp/custom".to_string())
        );
        assert_eq!(
            meta.get_extra_as::<String>("thread"),
            Some("s1".to_string())
        );
        assert_eq!(meta.get_extra_as::<bool>("finish_when_idle"), Some(true));
    }

    #[test]
    fn agent_meta_defaults_bind_source_to_the_effective_workspace() {
        for (explicit, expected) in [(None, "/tmp/project"), (Some("/tmp/custom"), "/tmp/custom")] {
            let mut meta = RequestMeta::default();
            if let Some(workspace) = explicit {
                meta.extra.insert(keys::WORKSPACE.into(), json!(workspace));
            }
            apply_agent_meta_defaults(&mut meta, Some(Path::new("/tmp/project")), None);
            assert_eq!(
                meta.get_extra_as::<String>(keys::WORKSPACE).as_deref(),
                Some(expected)
            );
            assert_eq!(
                meta.get_extra_as::<String>(keys::SOURCE),
                Some(format!("cli:{expected}"))
            );
        }

        let mut meta = RequestMeta::default();
        apply_agent_meta_defaults(&mut meta, None, None);
        assert!(!meta.extra.contains_key(keys::SOURCE));
        assert!(!meta.extra.contains_key(keys::WORKSPACE));
    }

    #[test]
    fn upsert_conversation_updates_tail_without_growing_chain() {
        let mut conversations = Vec::new();

        upsert_conversation(
            &mut conversations,
            Conversation {
                _id: 1,
                status: ConversationStatus::Working,
                ..Default::default()
            },
        )
        .unwrap();
        upsert_conversation(
            &mut conversations,
            Conversation {
                _id: 1,
                status: ConversationStatus::Completed,
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].status, ConversationStatus::Completed);
    }

    #[test]
    fn conversation_chain_output_uses_final_assistant_message_and_usage() {
        let root = Conversation {
            _id: 1,
            messages: vec![json!(Message {
                role: "assistant".to_string(),
                content: vec![ContentPart::Text {
                    text: "intermediate".to_string(),
                }],
                ..Default::default()
            })],
            usage: Usage {
                input_tokens: 10,
                output_tokens: 5,
                cached_tokens: 2,
                requests: 1,
            },
            child: Some(2),
            ..Default::default()
        };
        let child = Conversation {
            _id: 2,
            messages: vec![json!(Message {
                role: "assistant".to_string(),
                content: vec![ContentPart::Text {
                    text: "done".to_string(),
                }],
                ..Default::default()
            })],
            usage: Usage {
                input_tokens: 3,
                output_tokens: 4,
                cached_tokens: 1,
                requests: 1,
            },
            status: ConversationStatus::Completed,
            ..Default::default()
        };

        let output = output_from_conversation_chain(AgentOutput::default(), vec![root, child]);

        assert_eq!(output.content, "done");
        assert_eq!(output.conversation, Some(2));
        assert_eq!(output.usage.input_tokens, 13);
        assert_eq!(output.usage.output_tokens, 9);
        assert_eq!(output.usage.cached_tokens, 3);
        assert_eq!(output.usage.requests, 2);
        assert_eq!(output.chat_history.len(), 2);
    }

    use anda_core::ByteBufB64;
    use axum::{Router, extract::State, routing};
    use std::{collections::HashMap, sync::Arc};

    struct AgentGateway {
        conversations: HashMap<u64, Conversation>,
        grants: crate::engine::CliWorkspaceGrants,
    }

    async fn agent_gateway_handler(
        State(state): State<Arc<AgentGateway>>,
        axum::Json(request): axum::Json<anda_core::http::RPCRequest>,
    ) -> axum::Json<serde_json::Value> {
        let rpc: anda_core::http::RPCResponse = if request.method == "agent_run" {
            let (input,): (AgentInput,) = serde_json::from_slice(&request.params).unwrap();
            if let Some(meta) = input.meta
                && let Some(workspace) = meta.get_extra_as::<PathBuf>(keys::WORKSPACE)
            {
                // Exercise the same authorization used by shell: registration
                // must already exist and source must identify this directory.
                assert_eq!(
                    state
                        .grants
                        .authorize_workspace(&anda_core::Principal::management_canister(), &meta)
                        .await
                        .unwrap(),
                    Some(workspace.canonicalize().unwrap())
                );
            }
            let output = AgentOutput {
                conversation: Some(1),
                ..Default::default()
            };
            Ok(ByteBufB64(serde_json::to_vec(&output).unwrap()))
        } else {
            let (input,): (ToolInput<serde_json::Value>,) =
                serde_json::from_slice(&request.params).unwrap();
            let id = input.args["_id"].as_u64().unwrap_or_default();
            let conversation = state.conversations.get(&id).expect("known conversation");
            let result = if input.args["type"] == "GetConversationDelta" {
                serde_json::to_value(conversation.clone().into_delta(
                    input.args["messages_offset"].as_u64().unwrap() as usize,
                    input.args["artifacts_offset"].as_u64().unwrap() as usize,
                ))
                .unwrap()
            } else {
                serde_json::to_value(conversation).unwrap()
            };
            let response = ToolResponse::Ok {
                result,
                next_cursor: None,
            };
            let output: anda_core::ToolOutput<ToolResponse> = anda_core::ToolOutput::new(response);
            Ok(ByteBufB64(serde_json::to_vec(&output).unwrap()))
        };
        axum::Json(serde_json::to_value(&rpc).unwrap())
    }

    async fn spawn_agent_gateway(conversations: HashMap<u64, Conversation>) -> gateway::Client {
        let app = Router::new()
            .route("/engine/default", routing::post(agent_gateway_handler))
            .route(
                "/daemon/cli-workspace",
                routing::post(
                    |State(state): State<Arc<AgentGateway>>,
                     axum::Json(request): axum::Json<serde_json::Value>| async move {
                        let workspace: PathBuf =
                            serde_json::from_value(request["workspace"].clone()).unwrap();
                        state
                            .grants
                            .register(&workspace)
                            .await
                            .map(|workspace| axum::Json(json!({ "workspace": workspace })))
                            .map_err(|err| (axum::http::StatusCode::BAD_REQUEST, err.to_string()))
                    },
                ),
            )
            .with_state(Arc::new(AgentGateway {
                conversations,
                grants: crate::engine::CliWorkspaceGrants::new(
                    anda_core::Principal::management_canister(),
                ),
            }));
        let base_url = crate::test_support::spawn_http_mock(app).await;
        gateway::Client::new(base_url, "token".to_string())
    }

    fn finished_conversation(id: u64, status: ConversationStatus) -> Conversation {
        Conversation {
            _id: id,
            status,
            messages: vec![
                serde_json::to_value(Message {
                    role: "assistant".to_string(),
                    content: vec![ContentPart::Text {
                        text: format!("final answer {id}"),
                    }],
                    ..Default::default()
                })
                .unwrap(),
            ],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn run_once_waits_for_completion_and_writes_output() {
        let client = spawn_agent_gateway(HashMap::from([(
            1,
            finished_conversation(1, ConversationStatus::Completed),
        )]))
        .await;

        let dir = tempfile::tempdir().unwrap();
        let output_path = dir.path().join("nested").join("output.json");
        run_once(
            &client,
            AgentRunCommand {
                memory_mode: None,
                name: String::new(),
                prompt: Some("do the thing".to_string()),
                prompt_file: None,
                workspace: Some(dir.path().to_path_buf()),
                session_id: Some("session-1".to_string()),
                meta: Some(r#"{"user":"alice"}"#.to_string()),
                output_json: Some(output_path.clone()),
                wait_timeout_secs: 5,
                poll_interval_ms: 1,
            },
        )
        .await
        .unwrap();

        let written = std::fs::read_to_string(output_path).unwrap();
        assert!(written.contains("final answer 1"));
    }

    #[tokio::test]
    async fn run_once_passes_memory_mode_without_prepending_new() {
        let captured = Arc::new(std::sync::Mutex::new(None::<AgentInput>));
        let captured_for_route = captured.clone();
        let app = Router::new().route(
            "/engine/default",
            routing::post(
                move |axum::Json(request): axum::Json<anda_core::http::RPCRequest>| {
                    let captured = captured_for_route.clone();
                    async move {
                        let payload = if request.method == "agent_run" {
                            let (input,): (AgentInput,) =
                                serde_json::from_slice(&request.params).unwrap();
                            *captured.lock().unwrap() = Some(input);
                            serde_json::to_vec(&AgentOutput {
                                conversation: Some(1),
                                ..Default::default()
                            })
                            .unwrap()
                        } else {
                            let conversation =
                                finished_conversation(1, ConversationStatus::Completed);
                            let (input,): (ToolInput<serde_json::Value>,) =
                                serde_json::from_slice(&request.params).unwrap();
                            let result = if input.args["type"] == "GetConversationDelta" {
                                serde_json::to_value(conversation.into_delta(0, 0)).unwrap()
                            } else {
                                serde_json::to_value(conversation).unwrap()
                            };
                            serde_json::to_vec(&anda_core::ToolOutput::new(ToolResponse::Ok {
                                result,
                                next_cursor: None,
                            }))
                            .unwrap()
                        };
                        let rpc: anda_core::http::RPCResponse = Ok(ByteBufB64(payload));
                        axum::Json(serde_json::to_value(rpc).unwrap())
                    }
                },
            ),
        );
        let client = gateway::Client::new(
            crate::test_support::spawn_http_mock(app).await,
            String::new(),
        );

        run_once(
            &client,
            AgentRunCommand {
                memory_mode: Some(crate::engine::MemoryMode::Off),
                name: String::new(),
                prompt: Some("keep it plain".to_string()),
                prompt_file: None,
                workspace: None,
                session_id: Some("fresh-session".to_string()),
                meta: None,
                output_json: None,
                wait_timeout_secs: 5,
                poll_interval_ms: 1,
            },
        )
        .await
        .unwrap();

        let input = captured.lock().unwrap().take().unwrap();
        assert_eq!(input.prompt, "keep it plain");
        assert_eq!(
            input.meta.unwrap().extra.get("memory_mode"),
            Some(&json!("off"))
        );
    }

    #[tokio::test]
    async fn run_once_rejects_an_unresolvable_workspace_before_submission() {
        let client = spawn_agent_gateway(HashMap::new()).await;
        let dir = tempfile::tempdir().unwrap();
        let mut meta = RequestMeta::default();
        apply_agent_meta_defaults(&mut meta, Some(&dir.path().join("missing")), None);
        let mut input = AgentInput::new(String::new(), "hello".into());
        input.meta = Some(meta);

        let err = run_agent_to_completion(
            &client,
            &input,
            Some(Duration::from_secs(5)),
            Duration::from_millis(1),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("cannot resolve workspace"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn run_once_propagates_agent_failure() {
        let client = spawn_agent_gateway(HashMap::from([(
            1,
            finished_conversation(1, ConversationStatus::Failed),
        )]))
        .await;

        let err = run_once(
            &client,
            AgentRunCommand {
                memory_mode: None,
                name: String::new(),
                prompt: Some("do the thing".to_string()),
                prompt_file: None,
                workspace: None,
                session_id: None,
                meta: None,
                output_json: None,
                wait_timeout_secs: 5,
                poll_interval_ms: 1,
            },
        )
        .await
        .map(|_| ())
        .unwrap_err();
        assert!(err.to_string().contains("agent failed"));
    }

    #[tokio::test]
    async fn completion_deadline_covers_submission_fetches_and_poll_sleep() {
        for slow_phase in [
            "agent_run",
            "GetConversationDelta",
            "GetConversation",
            "sleep",
        ] {
            let reached = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let observed = reached.clone();
            let app = Router::new().route(
                "/engine/default",
                routing::post(
                    move |axum::Json(request): axum::Json<anda_core::http::RPCRequest>| {
                        let reached = observed.clone();
                        async move {
                            let phase = if request.method == "agent_run" {
                                "agent_run".to_string()
                            } else {
                                let (input,): (ToolInput<serde_json::Value>,) =
                                    serde_json::from_slice(&request.params).unwrap();
                                input.args["type"].as_str().unwrap().to_string()
                            };
                            if phase == slow_phase {
                                reached.store(true, std::sync::atomic::Ordering::SeqCst);
                                tokio::time::sleep(Duration::from_secs(2)).await;
                            }
                            let payload = if phase == "agent_run" {
                                serde_json::to_vec(&AgentOutput {
                                    conversation: Some(1),
                                    ..Default::default()
                                })
                                .unwrap()
                            } else {
                                let mut conversation =
                                    finished_conversation(1, ConversationStatus::Completed);
                                if slow_phase == "sleep" {
                                    reached.store(true, std::sync::atomic::Ordering::SeqCst);
                                    conversation.status = ConversationStatus::Working;
                                }
                                let result = if phase == "GetConversationDelta" {
                                    serde_json::to_value(conversation.into_delta(0, 0)).unwrap()
                                } else {
                                    serde_json::to_value(conversation).unwrap()
                                };
                                serde_json::to_vec(&anda_core::ToolOutput::new(ToolResponse::Ok {
                                    result,
                                    next_cursor: None,
                                }))
                                .unwrap()
                            };
                            let rpc: anda_core::http::RPCResponse = Ok(ByteBufB64(payload));
                            axum::Json(serde_json::to_value(rpc).unwrap())
                        }
                    },
                ),
            );
            let client = gateway::Client::new(
                crate::test_support::spawn_http_mock(app).await,
                "token".into(),
            );
            let started = std::time::Instant::now();
            let err = run_agent_to_completion(
                &client,
                &AgentInput::new(String::new(), "test".into()),
                Some(Duration::from_millis(250)),
                Duration::from_secs(2),
            )
            .await
            .unwrap_err();
            assert!(
                err.to_string().contains("did not complete"),
                "{slow_phase}: {err}"
            );
            assert!(
                reached.load(std::sync::atomic::Ordering::SeqCst),
                "{slow_phase}"
            );
            assert!(started.elapsed() < Duration::from_secs(1), "{slow_phase}");
        }
    }

    #[tokio::test]
    async fn polling_uses_offsets_and_fetches_final_snapshots_across_compaction() {
        let calls = Arc::new(parking_lot::Mutex::new(Vec::<(String, u64, usize)>::new()));
        let observed = calls.clone();
        let app = Router::new().route(
            "/engine/default",
            routing::post(
                move |axum::Json(request): axum::Json<anda_core::http::RPCRequest>| {
                    let calls = observed.clone();
                    async move {
                        let (input,): (ToolInput<serde_json::Value>,) =
                            serde_json::from_slice(&request.params).unwrap();
                        let kind = input.args["type"].as_str().unwrap();
                        let id = input.args["_id"].as_u64().unwrap();
                        let offset =
                            input.args["messages_offset"].as_u64().unwrap_or_default() as usize;
                        let first_poll = calls.lock().is_empty();
                        calls.lock().push((kind.to_string(), id, offset));
                        let mut conversation =
                            finished_conversation(id, ConversationStatus::Completed);
                        if id == 1 {
                            conversation.child = Some(2);
                            // The final snapshot updates a message at an existing index.
                            conversation.messages[0]["content"][0]["text"] =
                                "corrected history".into();
                        }
                        let result = if kind == "GetConversationDelta" {
                            if first_poll {
                                conversation.status = ConversationStatus::Working;
                                conversation.child = None;
                                conversation.messages[0]["content"][0]["text"] =
                                    "old history".into();
                            }
                            serde_json::to_value(conversation.into_delta(offset, 0)).unwrap()
                        } else {
                            serde_json::to_value(conversation).unwrap()
                        };
                        let output = anda_core::ToolOutput::new(ToolResponse::Ok {
                            result,
                            next_cursor: None,
                        });
                        let rpc: anda_core::http::RPCResponse =
                            Ok(ByteBufB64(serde_json::to_vec(&output).unwrap()));
                        axum::Json(serde_json::to_value(rpc).unwrap())
                    }
                },
            ),
        );
        let client = gateway::Client::new(
            crate::test_support::spawn_http_mock(app).await,
            "token".into(),
        );
        let output = wait_for_agent_output(
            &client,
            AgentOutput {
                conversation: Some(1),
                ..Default::default()
            },
            Duration::from_millis(1),
        )
        .await
        .unwrap();
        assert_eq!(output.content, "final answer 2");
        assert_eq!(
            output.chat_history[0].text().as_deref(),
            Some("corrected history")
        );
        assert_eq!(
            *calls.lock(),
            vec![
                ("GetConversationDelta".into(), 1, 0),
                ("GetConversationDelta".into(), 1, 1),
                ("GetConversation".into(), 1, 0),
                ("GetConversationDelta".into(), 2, 0),
                ("GetConversation".into(), 2, 0),
            ]
        );
    }

    #[tokio::test]
    async fn wait_for_agent_output_times_out_and_detects_cycles() {
        // No conversation id: the initial output is returned untouched.
        let client = spawn_agent_gateway(HashMap::new()).await;
        let initial = AgentOutput {
            content: "direct".to_string(),
            ..Default::default()
        };
        let output = wait_for_agent_output(&client, initial, Duration::from_millis(1))
            .await
            .unwrap();
        assert_eq!(output.content, "direct");

        // A conversation stuck in Working trips the timeout.
        let client = spawn_agent_gateway(HashMap::from([(
            1,
            finished_conversation(1, ConversationStatus::Working),
        )]))
        .await;
        let err = run_agent_to_completion(
            &client,
            &AgentInput::new(String::new(), "test".into()),
            Some(Duration::from_millis(20)),
            Duration::from_millis(1),
        )
        .await
        .map(|_| ())
        .unwrap_err();
        assert!(err.to_string().contains("did not complete"));

        // A self-referencing child chain is detected as a cycle.
        let mut looping = finished_conversation(1, ConversationStatus::Working);
        looping.child = Some(1);
        let client = spawn_agent_gateway(HashMap::from([(1, looping)])).await;
        let initial = AgentOutput {
            conversation: Some(1),
            ..Default::default()
        };
        let err = wait_for_agent_output(&client, initial, Duration::from_millis(1))
            .await
            .map(|_| ())
            .unwrap_err();
        assert!(err.to_string().contains("cycle"));
    }

    #[tokio::test]
    async fn read_prompt_validates_sources() {
        let dir = tempfile::tempdir().unwrap();
        let prompt_path = dir.path().join("prompt.txt");
        tokio::fs::write(&prompt_path, "from file").await.unwrap();

        assert_eq!(read_prompt(Some("inline"), None).await.unwrap(), "inline");
        assert_eq!(
            read_prompt(None, Some(&prompt_path)).await.unwrap(),
            "from file"
        );
        assert!(
            read_prompt(Some("inline"), Some(&prompt_path))
                .await
                .is_err()
        );
        assert!(read_prompt(None, None).await.is_err());
    }

    #[test]
    fn meta_and_workspace_helpers_validate_input() {
        assert!(parse_meta(None).unwrap().extra.is_empty());
        assert_eq!(
            parse_meta(Some(r#"{"user":"alice"}"#.to_string()))
                .unwrap()
                .user
                .as_deref(),
            Some("alice")
        );
        assert!(parse_meta(Some("not json".to_string())).is_err());

        assert_eq!(wait_timeout(0), None);
        assert_eq!(wait_timeout(5), Some(Duration::from_secs(5)));
    }
}
