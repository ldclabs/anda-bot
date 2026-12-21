//! CLI voice input/output helpers.
//!
//! `anda voice` records a bounded microphone turn, sends its transcript to the
//! agent and speaks the reply. Continuous mode listens for the next utterance
//! during playback, without interrupting the agent task.

mod continuous;
mod echo;
mod live;
mod pcm;
mod vad;

use anda_core::{AgentInput, BoxError, ByteBufB64, Message, RequestMeta, Resource, ToolInput};
use anda_engine::memory::ConversationStatus;
use ic_auth_types::Xid;
use serde::Deserialize;
use std::{
    future::Future,
    io::{self, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::OnceLock,
    time::Duration,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    config, gateway,
    gateway::is_terminal_conversation_status,
    transcription, tts, util,
    util::{request_meta::keys, tool_response::ToolResponse},
};

const VOICE_POLL_INTERVAL: Duration = Duration::from_millis(1500);
const VOICE_STATUS_INTERVAL: Duration = Duration::from_millis(120);
const VOICE_TTS_CHUNK_CHARS: usize = 120;

pub use super::voice_args::VoiceCommand;

struct VoiceRuntime {
    transcription: transcription::TranscriptionManager,
    tts: Option<tts::TtsManager>,
}

#[derive(Debug, Default)]
struct VoiceConversationCursor {
    conversation_id: Option<u64>,
    seen_messages: usize,
    seen_artifacts: usize,
}

pub async fn run_voice_loop(
    client: &gateway::Client,
    cfg: &config::Config,
    cmd: VoiceCommand,
) -> Result<(), BoxError> {
    let runtime = build_voice_runtime(cfg, !cmd.no_playback)?;
    let mut base_meta = parse_request_meta(cmd.meta)?.unwrap_or_default();
    add_cli_voice_context(&mut base_meta);
    if runtime.tts.is_some() {
        base_meta
            .extra
            .insert(keys::VOICE_REPLY.to_string(), true.into());
    }
    let mut cursor = initialize_voice_cursor(client, &base_meta).await?;
    // Share the TUI's authenticated listener and keep timed polls as a fallback.
    let mut changes = gateway::ChatSession::new(client.clone());
    changes.ensure_state_invalidation();
    let wake = changes.state_notify();
    let mut session = VoiceSession {
        client,
        runtime: &runtime,
        cursor: &mut cursor,
        wake: &wake,
        live: live::LiveClient::default(),
    };
    let mut mic = if cmd.continuous {
        Some(continuous::PersistentMic::open()?)
    } else {
        None
    };
    let mut previous = None;
    let agent_active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    eprintln!("Starting voice conversation. Press Ctrl-C to stop.");
    for turn in 1u64.. {
        let mut steer_active = false;
        let recording = if let Some(mic) = mic.as_mut() {
            let cancel = CancellationToken::new();
            let gain = pcm::PlaybackGain::new();
            let (reference, filter) = echo::channel();
            let playback = session.respond(
                previous.take(),
                turn - 1,
                &cancel,
                Some(reference),
                Some(gain.clone()),
                Some(agent_active.clone()),
            );
            let Some(recording) = continuous::listen(
                mic,
                playback,
                continuous::PlaybackControl {
                    cancel: &cancel,
                    gain,
                },
                filter,
                runtime.transcription.live.as_ref(),
                turn,
                cmd.record_secs.min(120),
            )
            .await?
            else {
                break;
            };
            steer_active = agent_active.swap(false, std::sync::atomic::Ordering::SeqCst);
            recording
        } else {
            eprintln!("Listening for {}s (turn {turn})...", cmd.record_secs);
            tokio::select! {
                result = record_microphone_audio(Duration::from_secs(cmd.record_secs)) => Recording::Wav(Box::new(result?)),
                _ = tokio::signal::ctrl_c() => break,
            }
        };
        match wait_with_voice_status(
            "Submitting voice turn",
            session.submit(&cmd.name, &base_meta, recording, steer_active),
        )
        .await
        {
            Ok(None) => break,
            Ok(Some(reply)) if cmd.continuous => {
                agent_active.store(true, std::sync::atomic::Ordering::SeqCst);
                previous = reply;
            }
            Ok(Some(reply)) => {
                let cancel = CancellationToken::new();
                let operation = session.respond(reply, turn, &cancel, None, None, None);
                tokio::pin!(operation);
                tokio::select! {
                    result = &mut operation => if let Err(err) = result { eprintln!("Voice reply failed: {err}"); },
                    _ = tokio::signal::ctrl_c() => {
                        cancel.cancel();
                        let _ = operation.await;
                        break;
                    }
                }
            }
            Err(err) => eprintln!("Voice turn failed: {err}"),
        }
    }
    eprintln!("Voice conversation stopped.");
    Ok(())
}

enum Recording {
    Wav(Box<Resource>),
    Text(String),
}

struct Reply {
    conversation: u64,
    stream: Option<live::Stream>,
}

struct VoiceSession<'a> {
    client: &'a gateway::Client,
    runtime: &'a VoiceRuntime,
    cursor: &'a mut VoiceConversationCursor,
    wake: &'a tokio::sync::Notify,
    live: live::LiveClient,
}

impl VoiceSession<'_> {
    async fn submit(
        &mut self,
        name: &str,
        base: &RequestMeta,
        recording: Recording,
        steer_active: bool,
    ) -> Result<Option<Reply>, BoxError> {
        let prompt = match recording {
            Recording::Text(text) => text,
            Recording::Wav(audio) => {
                transcribe_voice_resource(&self.runtime.transcription, *audio).await?
            }
        };
        let prompt = prompt.trim();
        if prompt.is_empty() {
            eprintln!("No speech was transcribed for this turn.");
            return Ok(None);
        }
        println!("You: {prompt}");
        let wire_prompt = if steer_active && !prompt.starts_with('/') {
            format!("/steer {prompt}")
        } else {
            prompt.to_owned()
        };
        let want_live = self
            .runtime
            .tts
            .as_ref()
            .is_some_and(|tts| tts.supports_live() && tts.pcm_rate().is_some());
        let (sync_res, stream) = tokio::join!(sync_voice_cursor(self.client, self.cursor), async {
            if want_live {
                tokio::time::timeout(Duration::from_secs(2), self.live.open(self.client))
                    .await
                    .ok()
                    .and_then(Result::ok)
            } else {
                None
            }
        });
        sync_res?;
        let mut meta = base.clone();
        meta.extra.insert(
            keys::CONVERSATION.to_string(),
            self.cursor.conversation_id.unwrap_or_default().into(),
        );
        if let Some(stream) = &stream {
            meta.extra
                .insert(keys::VOICE_STREAM.into(), stream.id.clone().into());
        }
        let mut input = AgentInput::new(name.to_owned(), wire_prompt);
        input.meta = Some(meta);
        let output = self.client.agent_run_in_cli_workspace(&input).await?;
        if let Some(reason) = output.failed_reason {
            return Err(format!("Agent failed: {reason}").into());
        }
        let conversation = output
            .conversation
            .ok_or("agent response did not include a conversation id")?;
        reset_voice_cursor_if_needed(self.cursor, conversation);
        Ok(Some(Reply {
            conversation,
            stream,
        }))
    }

    async fn respond(
        &mut self,
        reply: Option<Reply>,
        turn: u64,
        cancel: &CancellationToken,
        reference: Option<echo::Reference>,
        gain: Option<pcm::PlaybackGain>,
        agent_active: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<(), BoxError> {
        let Some(reply) = reply else {
            if let Some(flag) = &agent_active {
                flag.store(false, std::sync::atomic::Ordering::SeqCst);
            }
            return Ok(());
        };
        let live = async {
            match reply.stream {
                Some(stream) => stream.play(cancel, reference.clone(), gain.clone()).await,
                None => false,
            }
        };
        let response = async {
            let res =
                poll_voice_response(self.client, self.cursor, reply.conversation, self.wake).await;
            if let Some(flag) = &agent_active {
                flag.store(false, std::sync::atomic::Ordering::SeqCst);
            }
            res
        };
        let (response, heard) = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            result = async { tokio::join!(response, live) } => result,
        };
        let response = response?;
        if response.trim().is_empty() {
            eprintln!("No assistant response was found for this turn.");
            return Ok(());
        }
        println!("Anda: {response}");
        if !heard && let Some(tts) = &self.runtime.tts {
            play_voice_response_inner(tts, &response, turn, cancel, reference, gain).await?;
        }
        Ok(())
    }
}

fn build_voice_runtime(cfg: &config::Config, playback: bool) -> Result<VoiceRuntime, BoxError> {
    let http_client =
        util::http_client::build_http_client(cfg.https_proxy.clone(), |client| client)?;
    let transcription =
        transcription::TranscriptionManager::new(&cfg.transcription, http_client.clone())?
            .ok_or("anda voice requires transcription.enabled and a configured STT provider")?;

    let tts = if playback {
        let tts = tts::TtsManager::new(&cfg.tts, http_client)?.ok_or(
            "anda voice playback requires tts.enabled and a configured TTS provider; use --no-playback to disable speech output",
        )?;
        // Check before the first turn: otherwise a missing player surfaces
        // only after recording, transcription and paid speech synthesis.
        if tts.pcm_rate().is_none() && audio_players().is_empty() {
            return Err("anda voice playback requires `ffplay`, `afplay`, or `play` on PATH; use --no-playback to disable speech output".into());
        }
        Some(tts)
    } else {
        None
    };

    Ok(VoiceRuntime { transcription, tts })
}

async fn play_voice_response_inner(
    tts: &tts::TtsManager,
    text: &str,
    turn: u64,
    cancel: &CancellationToken,
    reference: Option<echo::Reference>,
    gain: Option<pcm::PlaybackGain>,
) -> Result<(), BoxError> {
    let speech_text = prepare_voice_tts_text(text);
    let chunks = split_voice_tts_text(
        &speech_text,
        VOICE_TTS_CHUNK_CHARS.min(tts.max_text_length()),
    );
    let Some(first_chunk) = chunks.first() else {
        return Err("assistant response did not contain speakable text".into());
    };

    if let Some(rate) = tts.pcm_rate() {
        match pcm::Output::open(rate, reference, gain) {
            Ok(output) => return output.play(tts, &chunks, cancel).await,
            Err(err) if !audio_players().is_empty() => {
                eprintln!("PCM output unavailable ({err}), using the file player.");
            }
            Err(err) => return Err(err),
        }
    }
    let total = chunks.len();
    eprintln!("Synthesizing speech in {total} segment(s)...");
    let Some(mut current_artifact) =
        synthesize_voice_artifact(tts, first_chunk, turn, 0, total, cancel).await?
    else {
        return Ok(());
    };

    for (index, next_chunk) in chunks.iter().enumerate().skip(1) {
        eprintln!(
            "Playing speech segment {}/{}; preparing {}/{}...",
            index,
            total,
            index + 1,
            total
        );
        let playback = play_audio_artifact(&current_artifact, cancel);
        let synthesis = synthesize_voice_artifact(tts, next_chunk, turn, index, total, cancel);
        let (playback_result, synthesis_result) = tokio::join!(playback, synthesis);
        playback_result?;
        let Some(next_artifact) = synthesis_result? else {
            return Ok(());
        };
        current_artifact = next_artifact;
    }

    eprintln!("Playing speech segment {total}/{total}...");
    play_audio_artifact(&current_artifact, cancel).await
}

async fn synthesize_voice_artifact(
    tts: &tts::TtsManager,
    chunk: &str,
    turn: u64,
    index: usize,
    total: usize,
    cancel: &CancellationToken,
) -> Result<Option<Resource>, BoxError> {
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(None),
        result = tts.synthesize(chunk) => result,
    };
    let audio = result.inspect_err(|_| cancel.cancel())?;
    let name = if total == 1 {
        format!("anda_voice_turn_{turn}")
    } else {
        format!("anda_voice_turn_{turn}_part_{}", index + 1)
    };
    Ok(Some(tts.audio_artifact(audio, Some(name))))
}

fn prepare_voice_tts_text(text: &str) -> String {
    // Compatible models may embed reasoning directly in a text block.
    // Never read an unterminated thought aloud on the file fallback path.
    let lower = text.to_ascii_lowercase();
    let mut visible = String::new();
    let mut offset = 0;
    while let Some(start) = lower[offset..].find("<think") {
        visible.push_str(&text[offset..offset + start]);
        offset += start;
        let Some(end) = lower[offset..]
            .find("</think")
            .and_then(|end| lower[offset + end..].find('>').map(|n| end + n + 1))
        else {
            offset = text.len();
            break;
        };
        offset += end;
    }
    visible.push_str(&text[offset..]);
    visible
        .lines()
        .filter_map(|line| {
            let line = strip_markdown_line_prefix(line);
            let mut normalized = String::with_capacity(line.len());
            let mut previous_was_space = false;
            for ch in line.chars().filter_map(normalize_voice_tts_char) {
                if ch.is_whitespace() {
                    if !previous_was_space {
                        normalized.push(' ');
                    }
                    previous_was_space = true;
                } else {
                    normalized.push(ch);
                    previous_was_space = false;
                }
            }

            let normalized = normalized.trim();
            (!normalized.is_empty()).then(|| normalized.to_string())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn strip_markdown_line_prefix(line: &str) -> &str {
    let mut trimmed = line.trim_start();
    while let Some(rest) = trimmed.strip_prefix('>') {
        trimmed = rest.trim_start();
    }
    while let Some(rest) = trimmed.strip_prefix('#') {
        trimmed = rest.trim_start();
    }
    if let Some(rest) = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))
    {
        return rest.trim_start();
    }

    let Some((index, marker)) = trimmed
        .char_indices()
        .find(|(_, ch)| matches!(ch, '.' | '、' | ')'))
    else {
        return trimmed;
    };
    let (prefix, suffix) = trimmed.split_at(index);
    let rest = &suffix[marker.len_utf8()..];
    if !prefix.is_empty()
        && prefix.chars().all(|ch| ch.is_ascii_digit())
        && (marker == '、' || rest.starts_with(char::is_whitespace))
    {
        rest.trim_start()
    } else {
        trimmed
    }
}

fn normalize_voice_tts_char(ch: char) -> Option<char> {
    if is_emoji_or_format_control(ch) {
        return None;
    }

    match ch {
        '`' | '*' | '_' | '#' => None,
        '\r' | '\u{00a0}' => Some(' '),
        '—' | '–' => Some('，'),
        _ => Some(ch),
    }
}

fn is_emoji_or_format_control(ch: char) -> bool {
    matches!(
        ch as u32,
        0x200D | 0xFE0E | 0xFE0F
            | 0x2600..=0x27BF
            | 0x1F000..=0x1FAFF
            | 0xE0020..=0xE007F
    )
}

fn split_voice_tts_text(text: &str, max_chars: usize) -> Vec<String> {
    if max_chars == 0 {
        return Vec::new();
    }
    let chars: Vec<char> = text.trim().chars().collect();
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        let limit = max_chars.min(match chunks.len() {
            0 => 30,
            1 => 60,
            _ => 120,
        });
        let min = limit
            .div_ceil(2)
            .min(if chunks.is_empty() { 12 } else { 60 });
        let end = chars.len().min(start + limit);
        let mut soft = start;
        let mut space = start;
        let mut cut = end;
        let mut sentence = false;
        for i in start..end {
            let c = chars[i];
            if c.is_whitespace() {
                space = i + 1;
            }
            if matches!(c, '.' | ',') && chars.get(i + 1).is_some_and(|c| c.is_ascii_alphanumeric())
            {
                continue;
            }
            if is_tts_sentence_boundary(c) {
                if i + 1 - start >= min {
                    cut = i + 1;
                    sentence = true;
                    break;
                }
                soft = i + 1;
            } else if matches!(c, '，' | '、' | ',' | '；' | ';' | '：' | ':') {
                soft = i + 1;
            }
        }
        if !sentence && end < chars.len() {
            if soft - start >= min.min(8) {
                cut = soft;
            } else if space > start {
                cut = space;
            } else {
                let word = |c: char| c.is_ascii_alphanumeric() || c == '.';
                while cut < chars.len()
                    && cut - start < max_chars
                    && word(chars[cut - 1])
                    && word(chars[cut])
                {
                    cut += 1;
                }
            }
        }
        let chunk = chars[start..cut].iter().collect::<String>();
        if !chunk.trim().is_empty() {
            chunks.push(chunk.trim().to_string());
        }
        start = cut;
        while start < chars.len() && chars[start].is_whitespace() {
            start += 1;
        }
    }
    chunks
}

fn is_tts_sentence_boundary(ch: char) -> bool {
    matches!(ch, '。' | '！' | '？' | '.' | '!' | '?' | '\n')
}

async fn wait_with_voice_status<T>(
    message: &str,
    operation: impl Future<Output = Result<T, BoxError>>,
) -> Result<Option<T>, BoxError> {
    // One listener for the whole wait: a Ctrl-C between two ticks would be
    // lost if each loop iteration created its own.
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(operation, ctrl_c);
    let mut spinner = VoiceStatusSpinner::new(message);
    let mut interval = tokio::time::interval(VOICE_STATUS_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            result = &mut operation => {
                spinner.finish();
                return result.map(Some);
            }
            _ = &mut ctrl_c => {
                spinner.finish();
                return Ok(None);
            }
            _ = interval.tick() => spinner.tick(),
        }
    }
}

struct VoiceStatusSpinner<'a> {
    message: &'a str,
    frame: usize,
}

impl<'a> VoiceStatusSpinner<'a> {
    const FRAMES: [&'static str; 4] = ["|", "/", "-", "\\"];

    fn new(message: &'a str) -> Self {
        Self { message, frame: 0 }
    }

    fn tick(&mut self) {
        let frame = Self::FRAMES[self.frame % Self::FRAMES.len()];
        eprint!("\r\x1b[2K{}... {}", self.message, frame);
        let _ = io::stderr().flush();
        self.frame += 1;
    }

    fn finish(&mut self) {
        eprint!("\r\x1b[2K");
        let _ = io::stderr().flush();
    }
}

async fn transcribe_voice_resource(
    transcription: &transcription::TranscriptionManager,
    resource: Resource,
) -> Result<String, BoxError> {
    let file_name = transcription::audio_resource_file_name(&resource, "voice");
    let audio = resource
        .blob
        .ok_or("voice recording missing inline audio data")?;
    transcription.transcribe(audio.0, &file_name).await
}

async fn initialize_voice_cursor(
    client: &gateway::Client,
    meta: &RequestMeta,
) -> Result<VoiceConversationCursor, BoxError> {
    let mut conversation_id = meta
        .get_extra_as::<u64>(keys::CONVERSATION)
        .unwrap_or_default();
    if conversation_id == 0 {
        // Voice uses a stable source just like the TUI. Seed offsets before
        // sending so an existing idle session cannot replay its old answer.
        let mut input = ToolInput::new(
            crate::engine::ConversationsTool::NAME.to_string(),
            crate::engine::ConversationsToolArgs::GetSourceState {},
        );
        input.meta = Some(meta.clone());
        let output = client.tool_call::<_, ToolResponse>(&input).await?;
        let state: crate::engine::SourceState = gateway::tool_result(output.output)
            .map_err(|err| format!("voice source state unavailable: {err}"))?;
        conversation_id = if state.fresh { 0 } else { state.conv_id };
    }
    if conversation_id == 0 {
        return Ok(VoiceConversationCursor::default());
    }

    let mut visited = Vec::new();
    loop {
        if visited.contains(&conversation_id) || visited.len() >= gateway::MAX_CONVERSATION_CHAIN {
            return Err("voice conversation child chain contains a cycle or is too long".into());
        }
        visited.push(conversation_id);
        let conversation = client.get_conversation(conversation_id).await?;
        if let Some(child) = conversation.child {
            conversation_id = child;
            continue;
        }
        return Ok(VoiceConversationCursor {
            conversation_id: Some(conversation._id),
            seen_messages: conversation.messages.len(),
            seen_artifacts: conversation.artifacts.len(),
        });
    }
}

async fn poll_voice_response(
    client: &gateway::Client,
    cursor: &mut VoiceConversationCursor,
    conversation_id: u64,
    wake: &tokio::sync::Notify,
) -> Result<String, BoxError> {
    let mut conversation_id = conversation_id;
    reset_voice_cursor_if_needed(cursor, conversation_id);
    // Same guard as the chat view's poll loop: following `child` skips the
    // poll sleep, so a malformed chain (cycle, or absurd length) would spin
    // into an unbounded sequence of HTTP requests.
    let mut visited: Vec<u64> = vec![conversation_id];
    let mut response_text = String::new();
    let mut received_messages = false;

    loop {
        let delta = client
            .get_conversation_delta(conversation_id, cursor.seen_messages, cursor.seen_artifacts)
            .await?;

        received_messages |= !delta.messages.is_empty();
        let text = assistant_text_from_messages(&delta.messages);
        if !text.trim().is_empty() {
            response_text = text;
        }
        cursor.seen_messages += delta.messages.len();
        cursor.seen_artifacts += delta.artifacts.len();

        if matches!(
            delta.status,
            ConversationStatus::Failed | ConversationStatus::Cancelled
        ) {
            let reason = delta.failed_reason.as_deref().unwrap_or_else(|| {
                if delta.status == ConversationStatus::Cancelled {
                    "conversation cancelled"
                } else {
                    "conversation failed"
                }
            });
            return Err(format!("voice conversation turn failed: {reason}").into());
        }

        if let Some(child_id) = delta.child {
            if visited.contains(&child_id) {
                return Err(
                    format!("conversation child chain contains a cycle at {child_id}").into(),
                );
            }
            if visited.len() >= gateway::MAX_CONVERSATION_CHAIN {
                return Err(format!(
                    "conversation child chain is longer than {}",
                    gateway::MAX_CONVERSATION_CHAIN
                )
                .into());
            }
            visited.push(child_id);
            conversation_id = child_id;
            reset_voice_cursor_if_needed(cursor, conversation_id);
            received_messages = false;
            continue;
        }

        if is_terminal_conversation_status(&delta.status)
            || received_messages && delta.status == ConversationStatus::Idle
        {
            if let Some(reason) = delta.failed_reason.as_deref() {
                return Err(format!("voice conversation turn failed: {reason}").into());
            }
            return Ok(response_text);
        }

        tokio::select! {
            _ = wake.notified() => {}
            _ = tokio::time::sleep(VOICE_POLL_INTERVAL) => {}
        }
    }
}

fn reset_voice_cursor_if_needed(cursor: &mut VoiceConversationCursor, conversation_id: u64) {
    if cursor.conversation_id != Some(conversation_id) {
        cursor.conversation_id = Some(conversation_id);
        cursor.seen_messages = 0;
        cursor.seen_artifacts = 0;
    }
}

/// Advance offsets to the current conversation tip before submitting a new
/// turn so an interrupted turn's reply cannot be replayed on the next poll.
async fn sync_voice_cursor(
    client: &gateway::Client,
    cursor: &mut VoiceConversationCursor,
) -> Result<(), BoxError> {
    let Some(mut conversation_id) = cursor.conversation_id else {
        return Ok(());
    };
    let mut visited = Vec::new();
    loop {
        if visited.contains(&conversation_id) || visited.len() >= gateway::MAX_CONVERSATION_CHAIN {
            return Err("voice conversation child chain contains a cycle or is too long".into());
        }
        visited.push(conversation_id);
        let delta = client
            .get_conversation_delta(conversation_id, cursor.seen_messages, cursor.seen_artifacts)
            .await?;
        cursor.seen_messages += delta.messages.len();
        cursor.seen_artifacts += delta.artifacts.len();
        if let Some(child_id) = delta.child {
            conversation_id = child_id;
            reset_voice_cursor_if_needed(cursor, conversation_id);
            continue;
        }
        return Ok(());
    }
}

fn assistant_text_from_messages(messages: &[serde_json::Value]) -> String {
    messages
        .iter()
        .filter_map(|raw| Message::deserialize(raw).ok())
        .filter(|message| message.role == "assistant")
        .filter(|message| message.tool_calls().is_empty())
        .filter_map(|message| message.text())
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn parse_request_meta(meta: Option<String>) -> Result<Option<RequestMeta>, BoxError> {
    match meta {
        Some(meta) => Ok(Some(
            serde_json::from_str(&meta).map_err(|e| format!("invalid --meta JSON: {e}"))?,
        )),
        None => Ok(None),
    }
}

fn add_cli_voice_context(meta: &mut RequestMeta) {
    let workspace = std::env::current_dir()
        .map(|path| path.to_string_lossy().to_string())
        .ok();

    let source = workspace
        .as_ref()
        .map(|dir| format!("cli:voice:{dir}"))
        .unwrap_or_else(|| "cli:voice".to_string());
    meta.extra
        .entry(keys::SOURCE.to_string())
        .or_insert(source.into());
    if let Some(workspace) = workspace {
        meta.extra
            .entry(keys::WORKSPACE.to_string())
            .or_insert(workspace.into());
    }
}

/// Records microphone audio for a fixed duration and returns it as a WAV resource.
async fn record_microphone_audio(duration: Duration) -> Result<Resource, BoxError> {
    let (audio_tx, mut audio_rx) = mpsc::unbounded_channel::<AudioInputEvent>();
    let input = open_default_input_stream(audio_tx)?;

    log::debug!(
        name = "channel";
        "voice channel recording on '{}' ({} Hz, {} channel(s), {:?}) for {:?}",
        input.device_name,
        input.sample_rate,
        input.channels,
        input.sample_format,
        duration,
    );

    let stream = input.stream;
    let deadline = tokio::time::Instant::now() + duration;
    let expected_samples =
        (duration.as_secs_f64() * f64::from(input.sample_rate) * f64::from(input.channels)).ceil()
            as usize;
    let mut samples = Vec::with_capacity(expected_samples);

    loop {
        let event = tokio::select! {
            _ = tokio::time::sleep_until(deadline) => break,
            event = audio_rx.recv() => event,
        };

        let Some(event) = event else {
            return Err("voice audio stream ended unexpectedly".into());
        };

        match event {
            AudioInputEvent::Samples(chunk) => samples.extend_from_slice(&chunk),
            AudioInputEvent::StreamError(error) => {
                return Err(format!("voice audio stream error: {error}").into());
            }
        }
    }

    if samples.is_empty() {
        return Err("no audio samples captured from default input device".into());
    }

    drop(stream);
    let name = format!("anda_bot_voice_{}.wav", Xid::new());
    let wav_bytes = encode_wav_from_f32(&samples, input.sample_rate, input.channels);
    Ok(audio_resource_from_bytes(
        wav_bytes,
        name,
        Some("Voice input captured by anda CLI".to_string()),
    ))
}

/// Plays one speech artifact; an error cancels the turn's other speech work.
async fn play_audio_artifact(
    artifact: &Resource,
    cancel: &CancellationToken,
) -> Result<(), BoxError> {
    if cancel.is_cancelled() {
        return Ok(());
    }
    let Some(blob) = artifact
        .blob
        .as_ref()
        .filter(|_| transcription::is_audio_resource(artifact))
    else {
        eprintln!(
            "No playable audio artifact was returned. Check tts.enabled and provider config."
        );
        return Ok(());
    };
    let result = async {
        let path = write_temp_audio_artifact(artifact, &blob.0).await?;
        let played = play_audio_file(&path, cancel).await;
        let _ = tokio::fs::remove_file(path).await;
        played
    }
    .await;
    result.inspect_err(|_| cancel.cancel())
}

struct AudioInput {
    stream: cpal::Stream,
    sample_rate: u32,
    channels: u16,
    sample_format: cpal::SampleFormat,
    device_name: String,
}

enum AudioInputEvent {
    Samples(Vec<f32>),
    StreamError(String),
}

fn open_default_input_stream(
    audio_tx: mpsc::UnboundedSender<AudioInputEvent>,
) -> Result<AudioInput, BoxError> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .ok_or("no default audio input device available")?;
    let device_name = device
        .description()
        .map(|description| description.name().to_string())
        .unwrap_or_else(|_| "default input".to_string());
    let supported = device.default_input_config()?;
    let sample_rate = supported.sample_rate();
    let channels = supported.channels();
    let sample_format = supported.sample_format();
    let stream_config: cpal::StreamConfig = supported.into();
    let stream = build_input_stream_for_format(&device, &stream_config, sample_format, audio_tx)?;

    stream.play()?;

    Ok(AudioInput {
        stream,
        sample_rate,
        channels,
        sample_format,
        device_name,
    })
}

fn build_input_stream_for_format(
    device: &cpal::Device,
    stream_config: &cpal::StreamConfig,
    sample_format: cpal::SampleFormat,
    audio_tx: mpsc::UnboundedSender<AudioInputEvent>,
) -> Result<cpal::Stream, BoxError> {
    match sample_format {
        cpal::SampleFormat::I8 => build_typed_input_stream::<i8>(device, stream_config, audio_tx),
        cpal::SampleFormat::I16 => build_typed_input_stream::<i16>(device, stream_config, audio_tx),
        cpal::SampleFormat::I24 => {
            build_typed_input_stream::<cpal::I24>(device, stream_config, audio_tx)
        }
        cpal::SampleFormat::I32 => build_typed_input_stream::<i32>(device, stream_config, audio_tx),
        cpal::SampleFormat::I64 => build_typed_input_stream::<i64>(device, stream_config, audio_tx),
        cpal::SampleFormat::U8 => build_typed_input_stream::<u8>(device, stream_config, audio_tx),
        cpal::SampleFormat::U16 => build_typed_input_stream::<u16>(device, stream_config, audio_tx),
        cpal::SampleFormat::U24 => {
            build_typed_input_stream::<cpal::U24>(device, stream_config, audio_tx)
        }
        cpal::SampleFormat::U32 => build_typed_input_stream::<u32>(device, stream_config, audio_tx),
        cpal::SampleFormat::U64 => build_typed_input_stream::<u64>(device, stream_config, audio_tx),
        cpal::SampleFormat::F32 => build_typed_input_stream::<f32>(device, stream_config, audio_tx),
        cpal::SampleFormat::F64 => build_typed_input_stream::<f64>(device, stream_config, audio_tx),
        cpal::SampleFormat::DsdU8 | cpal::SampleFormat::DsdU16 | cpal::SampleFormat::DsdU32 => {
            Err(format!("unsupported DSD input sample format: {sample_format:?}").into())
        }
        _ => Err(format!("unsupported input sample format: {sample_format:?}").into()),
    }
}

fn build_typed_input_stream<T>(
    device: &cpal::Device,
    stream_config: &cpal::StreamConfig,
    audio_tx: mpsc::UnboundedSender<AudioInputEvent>,
) -> Result<cpal::Stream, BoxError>
where
    T: cpal::Sample + cpal::SizedSample + Copy + Send + 'static,
    f32: cpal::FromSample<T>,
{
    use cpal::traits::DeviceTrait;

    let data_tx = audio_tx.clone();
    let err_tx = audio_tx;
    let stream = device.build_input_stream(
        *stream_config,
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            if data.is_empty() {
                return;
            }

            let samples = data
                .iter()
                .copied()
                .map(|sample| sample.to_sample::<f32>())
                .collect();
            let _ = data_tx.send(AudioInputEvent::Samples(samples));
        },
        move |err| {
            log::warn!(name = "channel"; "voice audio stream error: {err}");
            let _ = err_tx.send(AudioInputEvent::StreamError(err.to_string()));
        },
        None,
    )?;

    Ok(stream)
}

/// Encode raw f32 PCM samples as a minimal 16-bit PCM WAV buffer.
fn encode_wav_from_f32(samples: &[f32], sample_rate: u32, channels: u16) -> Vec<u8> {
    let bits_per_sample: u16 = 16;
    let byte_rate = u32::from(channels) * sample_rate * u32::from(bits_per_sample) / 8;
    let block_align = channels * bits_per_sample / 8;
    let data_len = (samples.len() * 2) as u32;
    let file_len = 36 + data_len;

    let mut buf = Vec::with_capacity(file_len as usize + 8);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&file_len.to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&channels.to_le_bytes());
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    buf.extend_from_slice(&block_align.to_le_bytes());
    buf.extend_from_slice(&bits_per_sample.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_len.to_le_bytes());

    for &sample in samples {
        let sample = sample.clamp(-1.0, 1.0);
        let pcm16 = if sample < 0.0 {
            (sample * 32768.0) as i16
        } else {
            (sample * 32767.0) as i16
        };
        buf.extend_from_slice(&pcm16.to_le_bytes());
    }

    buf
}

fn audio_resource_from_bytes(
    bytes: Vec<u8>,
    name: String,
    description: Option<String>,
) -> Resource {
    let extension = name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_else(|| "wav".to_string());
    let mime_type = audio_mime_for_extension(&extension).unwrap_or("audio/wav");
    let size = bytes.len() as u64;

    Resource {
        tags: vec!["audio".to_string(), extension],
        name,
        description,
        mime_type: Some(mime_type.to_string()),
        blob: Some(ByteBufB64(bytes)),
        size: Some(size),
        ..Default::default()
    }
}

async fn write_temp_audio_artifact(resource: &Resource, bytes: &[u8]) -> Result<PathBuf, BoxError> {
    let extension = resource
        .name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .or_else(|| {
            resource
                .mime_type
                .as_deref()
                .and_then(audio_extension_for_mime)
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| "mp3".to_string());
    let path = std::env::temp_dir().join(format!("anda_bot_play_{}.{}", Xid::new(), extension));
    tokio::fs::write(&path, bytes).await?;
    Ok(path)
}

/// Audio players found on PATH, in preference order (looked up once).
fn audio_players() -> &'static [&'static str] {
    static PLAYERS: OnceLock<Vec<&'static str>> = OnceLock::new();
    PLAYERS.get_or_init(|| {
        ["ffplay", "afplay", "play"]
            .into_iter()
            .filter(|player| {
                (*player != "afplay" || cfg!(target_os = "macos")) && command_available(player)
            })
            .collect()
    })
}

async fn play_audio_file(path: &Path, cancel: &CancellationToken) -> Result<(), BoxError> {
    let mut errors = Vec::new();
    for &player in audio_players() {
        if cancel.is_cancelled() {
            return Ok(());
        }
        let mut command = tokio::process::Command::new(player);
        match player {
            "ffplay" => {
                command.args(["-nodisp", "-autoexit", "-loglevel", "quiet"]);
            }
            "play" => {
                command.arg("-q");
            }
            _ => {}
        }
        command.arg(path);
        match run_process(command, player, cancel).await {
            Ok(()) => return Ok(()),
            Err(err) => errors.push(err.to_string()),
        }
    }
    if errors.is_empty() {
        Err("audio playback requires `ffplay`, `afplay`, or `play` on PATH".into())
    } else {
        Err(format!("audio playback failed: {}", errors.join("; ")).into())
    }
}

async fn run_process(
    mut command: tokio::process::Command,
    label: &str,
    cancel: &CancellationToken,
) -> Result<(), BoxError> {
    let mut child = command.kill_on_drop(true).stdin(Stdio::null()).spawn()?;
    let status = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            child.kill().await?;
            return Ok(());
        }
        status = child.wait() => status?,
    };
    if status.success() {
        Ok(())
    } else {
        Err(format!("{label} failed ({status})").into())
    }
}

fn command_available(command: &str) -> bool {
    let checker = if cfg!(target_os = "windows") {
        "where"
    } else {
        "which"
    };
    std::process::Command::new(checker)
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn audio_mime_for_extension(extension: &str) -> Option<&'static str> {
    match extension {
        "flac" => Some("audio/flac"),
        "mp3" | "mpeg" | "mpga" => Some("audio/mpeg"),
        "mp4" | "m4a" => Some("audio/mp4"),
        "oga" | "ogg" => Some("audio/ogg"),
        "opus" => Some("audio/opus"),
        "pcm" => Some("audio/pcm"),
        "wav" => Some("audio/wav"),
        "webm" => Some("audio/webm"),
        _ => None,
    }
}

fn audio_extension_for_mime(mime_type: &str) -> Option<&'static str> {
    match mime_type.to_ascii_lowercase().as_str() {
        "audio/flac" => Some("flac"),
        "audio/mp4" | "audio/x-m4a" => Some("m4a"),
        "audio/mpeg" | "audio/mp3" => Some("mp3"),
        "audio/ogg" | "audio/oga" => Some("ogg"),
        "audio/opus" => Some("opus"),
        "audio/wav" | "audio/x-wav" => Some("wav"),
        "audio/webm" => Some("webm"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_header_is_valid() {
        let samples = vec![0.0f32; 100];
        let wav = encode_wav_from_f32(&samples, 16000, 1);

        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(u16::from_le_bytes(wav[20..22].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16000);
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 200);
    }

    #[test]
    fn wav_encodes_clipped_samples() {
        let samples = vec![-2.0f32, 2.0, 0.0];
        let wav = encode_wav_from_f32(&samples, 16000, 1);

        let first = i16::from_le_bytes(wav[44..46].try_into().unwrap());
        let second = i16::from_le_bytes(wav[46..48].try_into().unwrap());
        let third = i16::from_le_bytes(wav[48..50].try_into().unwrap());

        assert_eq!(first, -32768);
        assert_eq!(second, 32767);
        assert_eq!(third, 0);
    }

    #[test]
    fn voice_resource_has_audio_metadata() {
        let resource = audio_resource_from_bytes(vec![1, 2, 3], "sample.wav".to_string(), None);

        assert_eq!(resource.name, "sample.wav");
        assert_eq!(resource.tags, vec!["audio", "wav"]);
        assert_eq!(resource.mime_type.as_deref(), Some("audio/wav"));
        assert_eq!(resource.size, Some(3));
    }

    #[test]
    fn assistant_text_from_messages_uses_assistant_delta_only() {
        let messages = vec![
            serde_json::json!({
                "role": "user",
                "content": [{"type": "Text", "text": "hello"}],
            }),
            serde_json::json!({
                "role": "assistant",
                "content": [{"type": "Text", "text": "hi there"}],
            }),
        ];

        assert_eq!(assistant_text_from_messages(&messages), "hi there");
    }

    #[test]
    fn prepare_voice_tts_text_removes_markdown_and_emoji() {
        assert_eq!(
            prepare_voice_tts_text("<THINK>private</think>Yes.<thinking>hidden"),
            "Yes."
        );
        let text = "## 回应 ✨\n- 确实，被中断了 😅\n1. 我们继续测试。";

        assert_eq!(
            prepare_voice_tts_text(text),
            "回应\n确实，被中断了\n我们继续测试。"
        );
    }

    #[test]
    fn split_voice_tts_text_keeps_chunks_under_limit() {
        let chunks = split_voice_tts_text("第一句。第二句很长。第三句。", 8);

        assert!(chunks.iter().all(|chunk| chunk.chars().count() <= 8));
        assert_eq!(chunks, vec!["第一句。", "第二句很长。", "第三句。"]);
    }

    #[test]
    fn voice_keeps_decimals_intact_at_the_first_boundary() {
        let text = "The measurement today was 123.45 millimeters and is stable.";
        let chunks = split_voice_tts_text(text, VOICE_TTS_CHUNK_CHARS);
        assert_eq!(chunks.join(" "), text);
        assert!(chunks.iter().any(|part| part.contains("123.45")));
    }

    #[test]
    fn split_voice_tts_text_groups_short_lines() {
        let chunks = split_voice_tts_text("一。\n二。\n三。\n四。\n五。", VOICE_TTS_CHUNK_CHARS);

        assert_eq!(chunks.join(""), "一。\n二。\n三。\n四。五。");
    }

    #[test]
    fn voice_first_phrase_is_short_and_later_chunks_grow() {
        let line =
            "这是一行足够长的语音合成分段测试内容，用来触发两行一段的策略，并保持单行不超过限制。";
        let chunks =
            split_voice_tts_text(&format!("{line}\n{line}\n{line}"), VOICE_TTS_CHUNK_CHARS);

        assert!(chunks[0].chars().count() <= 30);
        assert!(chunks[0].ends_with('，'));
        assert_eq!(chunks.join("").replace('\n', ""), line.repeat(3));
    }

    #[test]
    fn prepare_voice_tts_text_strips_markdown_and_emoji() {
        let input = "# Heading\n> quote\n- bullet item\n1. numbered\n`code` **bold** 🎉\n\n   spaced   out   ";
        let out = prepare_voice_tts_text(input);
        assert!(out.contains("Heading"));
        assert!(out.contains("quote"));
        assert!(out.contains("bullet item"));
        assert!(out.contains("numbered"));
        assert!(!out.contains('#'));
        assert!(!out.contains('`'));
        assert!(!out.contains('*'));
        assert!(!out.contains('🎉'));
        assert!(out.contains("spaced out"));
    }

    #[test]
    fn strip_markdown_line_prefix_handles_list_and_numbered_markers() {
        assert_eq!(strip_markdown_line_prefix("  > # quoted"), "quoted");
        assert_eq!(strip_markdown_line_prefix("- item"), "item");
        assert_eq!(strip_markdown_line_prefix("* item"), "item");
        assert_eq!(strip_markdown_line_prefix("12. step"), "step");
        assert_eq!(strip_markdown_line_prefix("3、列表"), "列表");
        // Non-numeric prefix before a separator is left intact.
        assert_eq!(strip_markdown_line_prefix("一、列表"), "一、列表");
        assert_eq!(strip_markdown_line_prefix("v1.0 release"), "v1.0 release");
        for text in ["3.14 is pi", "2026.09.23", "1.2.3", "12)items"] {
            assert_eq!(prepare_voice_tts_text(text), text);
        }
        assert_eq!(strip_markdown_line_prefix("12) step"), "step");
    }

    #[test]
    fn normalize_voice_tts_char_rewrites_punctuation() {
        assert_eq!(normalize_voice_tts_char('`'), None);
        assert_eq!(normalize_voice_tts_char('#'), None);
        assert_eq!(normalize_voice_tts_char('\u{00a0}'), Some(' '));
        assert_eq!(normalize_voice_tts_char('—'), Some('，'));
        assert_eq!(normalize_voice_tts_char('a'), Some('a'));
        assert!(normalize_voice_tts_char('🎉').is_none());
    }

    #[test]
    fn emoji_and_sentence_boundary_predicates() {
        assert!(is_emoji_or_format_control('🎉'));
        assert!(is_emoji_or_format_control('\u{200D}'));
        assert!(!is_emoji_or_format_control('a'));

        assert!(is_tts_sentence_boundary('。'));
        assert!(is_tts_sentence_boundary('?'));
        assert!(!is_tts_sentence_boundary('x'));
    }

    #[test]
    fn voice_breaks_on_sentences_and_hard_limit() {
        let line = "First sentence. Second sentence! Third?";
        let chunks = split_voice_tts_text(line, 16);
        assert!(chunks.iter().all(|chunk| chunk.chars().count() <= 16));
        assert!(!chunks.is_empty());

        // A single oversized token is hard-split.
        let hard = split_voice_tts_text(&"x".repeat(50), 10);
        assert!(hard.iter().all(|chunk| chunk.chars().count() <= 10));
    }

    #[test]
    fn split_voice_tts_text_returns_empty_for_zero_max() {
        assert!(split_voice_tts_text("anything", 0).is_empty());
    }

    #[test]
    fn reset_voice_cursor_clears_counters_on_new_conversation() {
        let mut cursor = VoiceConversationCursor {
            conversation_id: Some(1),
            seen_messages: 5,
            seen_artifacts: 2,
        };
        reset_voice_cursor_if_needed(&mut cursor, 1);
        assert_eq!(cursor.seen_messages, 5);

        reset_voice_cursor_if_needed(&mut cursor, 2);
        assert_eq!(cursor.conversation_id, Some(2));
        assert_eq!(cursor.seen_messages, 0);
        assert_eq!(cursor.seen_artifacts, 0);
    }

    #[test]
    fn assistant_text_from_messages_joins_assistant_replies() {
        let messages = vec![
            serde_json::json!({"role": "user", "content": [{"type": "Text", "text": "hi"}]}),
            serde_json::json!({"role": "assistant", "content": [{"type": "Text", "text": "hello"}]}),
            serde_json::json!({"role": "assistant", "content": [{"type": "Text", "text": "again"}]}),
        ];
        let text = assistant_text_from_messages(&messages);
        assert_eq!(text, "hello\n\nagain");
    }

    #[test]
    fn parse_request_meta_handles_valid_invalid_and_none() {
        assert!(parse_request_meta(None).unwrap().is_none());
        assert!(
            parse_request_meta(Some("{\"user\":\"alice\"}".to_string()))
                .unwrap()
                .is_some()
        );
        assert!(parse_request_meta(Some("not json".to_string())).is_err());
    }

    #[test]
    fn add_cli_voice_context_sets_source_and_workspace() {
        let mut meta = RequestMeta::default();
        add_cli_voice_context(&mut meta);
        assert!(meta.extra.contains_key("source"));

        // Existing source is preserved.
        let mut preset = RequestMeta::default();
        preset.extra.insert("source".to_string(), "preset".into());
        add_cli_voice_context(&mut preset);
        assert_eq!(
            preset.extra.get("source").and_then(|v| v.as_str()),
            Some("preset")
        );
    }

    #[test]
    fn voice_status_spinner_ticks_and_finishes() {
        let mut spinner = VoiceStatusSpinner::new("working");
        spinner.tick();
        spinner.tick();
        spinner.finish();
        // Finishing twice is safe.
        spinner.finish();
    }

    use anda_core::ByteBufB64;
    use anda_engine::memory::ConversationDelta;
    use axum::{Router, extract::State, routing};
    use std::{collections::HashMap, sync::Arc};

    async fn voice_gateway_handler(
        State(state): State<Arc<HashMap<u64, ConversationDelta>>>,
        axum::Json(request): axum::Json<anda_core::http::RPCRequest>,
    ) -> axum::Json<serde_json::Value> {
        let (input,): (anda_core::ToolInput<serde_json::Value>,) =
            serde_json::from_slice(&request.params).unwrap();
        let id = input.args["_id"].as_u64().unwrap_or_default();
        let delta = state.get(&id).expect("known conversation");
        let response = crate::util::tool_response::ToolResponse::Ok {
            result: serde_json::to_value(delta).unwrap(),
            next_cursor: None,
        };
        let output: anda_core::ToolOutput<crate::util::tool_response::ToolResponse> =
            anda_core::ToolOutput::new(response);
        let rpc: anda_core::http::RPCResponse =
            Ok(ByteBufB64(serde_json::to_vec(&output).unwrap()));
        axum::Json(serde_json::to_value(&rpc).unwrap())
    }

    async fn spawn_voice_gateway(deltas: HashMap<u64, ConversationDelta>) -> gateway::Client {
        let app = Router::new()
            .route("/engine/default", routing::post(voice_gateway_handler))
            .with_state(Arc::new(deltas));
        let base_url = crate::test_support::spawn_http_mock(app).await;
        gateway::Client::new(base_url, "token".to_string())
    }

    fn working_delta(id: u64, child: Option<u64>) -> ConversationDelta {
        ConversationDelta {
            _id: id,
            messages: Vec::new(),
            artifacts: Vec::new(),
            status: ConversationStatus::Working,
            usage: Default::default(),
            failed_reason: None,
            updated_at: 0,
            child,
        }
    }

    fn assistant_message(text: &str) -> serde_json::Value {
        serde_json::json!({"role":"assistant", "content":[{"type":"Text", "text":text}]})
    }

    #[tokio::test]
    async fn voice_waits_past_stale_idle_and_intermediate_text_until_turn_is_idle() {
        let mut stale = working_delta(1, None);
        stale.status = ConversationStatus::Idle;
        let mut intermediate = working_delta(1, None);
        intermediate.messages = vec![assistant_message("Checking the files...")];
        let mut final_answer = working_delta(1, None);
        final_answer.messages = vec![assistant_message("The answer is 42.")];
        let mut idle = working_delta(1, None);
        idle.status = ConversationStatus::Idle;
        let script = Arc::new(parking_lot::Mutex::new(std::collections::VecDeque::from([
            (5, stale),
            (5, intermediate),
            (6, final_answer),
            (7, idle),
        ])));
        let observed = script.clone();
        // A notification racing the HTTP read must wake the next wait. Four
        // timer-only reads would take 4.5 seconds.
        let wake = Arc::new(tokio::sync::Notify::new());
        let changed = wake.clone();
        let app = Router::new().route(
            "/engine/default",
            routing::post(
                move |axum::Json(request): axum::Json<anda_core::http::RPCRequest>| {
                    let script = observed.clone();
                    changed.notify_one();
                    async move {
                        let (input,): (ToolInput<serde_json::Value>,) =
                            serde_json::from_slice(&request.params).unwrap();
                        let (offset, delta) = script.lock().pop_front().expect("expected poll");
                        assert_eq!(input.args["messages_offset"], offset);
                        let output = anda_core::ToolOutput::new(ToolResponse::Ok {
                            result: serde_json::to_value(delta).unwrap(),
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
        let mut cursor = VoiceConversationCursor {
            conversation_id: Some(1),
            seen_messages: 5,
            seen_artifacts: 0,
        };
        let answer = tokio::time::timeout(
            Duration::from_secs(3),
            poll_voice_response(&client, &mut cursor, 1, &wake),
        )
        .await
        .expect("state push did not wake voice polling")
        .unwrap();
        assert_eq!(answer, "The answer is 42.");
        assert!(script.lock().is_empty());
        assert_eq!(cursor.seen_messages, 7);
    }

    #[tokio::test]
    async fn voice_follows_child_before_returning_text_and_surfaces_failure() {
        let mut parent = working_delta(1, Some(2));
        parent.status = ConversationStatus::Completed;
        parent.messages = vec![assistant_message("Before compaction")];
        let mut child = working_delta(2, None);
        child.status = ConversationStatus::Idle;
        child.messages = vec![assistant_message("Final answer")];
        let client = spawn_voice_gateway(HashMap::from([(1, parent), (2, child)])).await;
        let mut cursor = VoiceConversationCursor::default();
        assert_eq!(
            poll_voice_response(&client, &mut cursor, 1, &tokio::sync::Notify::new())
                .await
                .unwrap(),
            "Final answer"
        );
        assert_eq!(cursor.conversation_id, Some(2));

        for status in [ConversationStatus::Failed, ConversationStatus::Cancelled] {
            let mut delta = working_delta(3, None);
            delta.status = status;
            delta.messages = vec![assistant_message("Partial output")];
            let client = spawn_voice_gateway(HashMap::from([(3, delta)])).await;
            assert!(
                poll_voice_response(
                    &client,
                    &mut VoiceConversationCursor::default(),
                    3,
                    &tokio::sync::Notify::new()
                )
                .await
                .is_err()
            );
        }
    }

    #[tokio::test]
    async fn voice_initializes_offsets_from_source_and_latest_child() {
        let app = Router::new().route(
            "/engine/default",
            routing::post(
                |axum::Json(request): axum::Json<anda_core::http::RPCRequest>| async move {
                    let (input,): (ToolInput<serde_json::Value>,) =
                        serde_json::from_slice(&request.params).unwrap();
                    let result = match input.args["type"].as_str().unwrap() {
                        "GetSourceState" => {
                            assert_eq!(
                                input
                                    .meta
                                    .unwrap()
                                    .get_extra_as::<String>("source")
                                    .as_deref(),
                                Some("cli:voice:test")
                            );
                            serde_json::json!({"c":1})
                        }
                        "GetConversation" => {
                            let id = input.args["_id"].as_u64().unwrap();
                            serde_json::to_value(anda_engine::memory::Conversation {
                                _id: id,
                                child: (id == 1).then_some(2),
                                messages: vec![assistant_message("Old answer")],
                                ..Default::default()
                            })
                            .unwrap()
                        }
                        _ => panic!("unexpected request"),
                    };
                    let output = anda_core::ToolOutput::new(ToolResponse::Ok {
                        result,
                        next_cursor: None,
                    });
                    let rpc: anda_core::http::RPCResponse =
                        Ok(ByteBufB64(serde_json::to_vec(&output).unwrap()));
                    axum::Json(serde_json::to_value(rpc).unwrap())
                },
            ),
        );
        let client = gateway::Client::new(
            crate::test_support::spawn_http_mock(app).await,
            "token".into(),
        );
        let meta = serde_json::from_value(serde_json::json!({"source":"cli:voice:test"})).unwrap();
        let cursor = initialize_voice_cursor(&client, &meta).await.unwrap();
        assert_eq!(cursor.conversation_id, Some(2));
        assert_eq!(cursor.seen_messages, 1);
    }

    #[tokio::test]
    async fn sync_voice_cursor_skips_interrupted_reply_and_follows_child() {
        let mut parent = working_delta(1, Some(2));
        parent.status = ConversationStatus::Completed;
        parent.messages = vec![assistant_message("Interrupted answer")];
        let mut child = working_delta(2, None);
        child.status = ConversationStatus::Idle;
        child.messages = vec![assistant_message("Child old answer")];
        let client = spawn_voice_gateway(HashMap::from([(1, parent), (2, child)])).await;
        let mut cursor = VoiceConversationCursor {
            conversation_id: Some(1),
            seen_messages: 0,
            seen_artifacts: 0,
        };
        sync_voice_cursor(&client, &mut cursor).await.unwrap();
        assert_eq!(cursor.conversation_id, Some(2));
        assert_eq!(cursor.seen_messages, 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn playback_cancellation_reaps_the_child() {
        let temp = tempfile::tempdir().unwrap();
        let pid_path = temp.path().join("player.pid");
        let mut command = tokio::process::Command::new("/bin/sh");
        command
            .args(["-c", "echo $$ > \"$1\"; exec sleep 30", "player"])
            .arg(&pid_path);
        let cancel = CancellationToken::new();
        let operation = run_process(command, "test player", &cancel);
        let stop = async {
            let pid: i32 = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Ok(text) = tokio::fs::read_to_string(&pid_path).await
                        && let Ok(pid) = text.trim().parse()
                    {
                        break pid;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            cancel.cancel();
            pid
        };
        let (result, pid) = tokio::time::timeout(Duration::from_secs(6), async {
            tokio::join!(operation, stop)
        })
        .await
        .unwrap();
        result.unwrap();
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1, "player must be reaped");
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }

    #[tokio::test]
    async fn synthesis_cancellation_interrupts_first_and_prefetched_segments() {
        let started = Arc::new(tokio::sync::Notify::new());
        let observed = started.clone();
        let app = Router::new().route(
            "/speech",
            routing::post(move || {
                let started = observed.clone();
                async move {
                    started.notify_one();
                    std::future::pending::<&'static str>().await
                }
            }),
        );
        let url = crate::test_support::spawn_http_mock(app).await;
        let tts = tts::TtsManager::new(
            &config::TtsConfig {
                enabled: true,
                default_provider: "stepfun".into(),
                stepfun: Some(config::StepFunTtsConfig {
                    api_key: "test".into(),
                    api_url: format!("{url}/speech"),
                    ..Default::default()
                }),
                ..Default::default()
            },
            crate::util::http_client::new_reqwest_client(),
        )
        .unwrap()
        .unwrap();
        for index in [0, 1] {
            let cancel = CancellationToken::new();
            let stop = async {
                started.notified().await;
                cancel.cancel();
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(
                    synthesize_voice_artifact(&tts, "hello", 1, index, 2, &cancel),
                    stop
                )
            })
            .await
            .unwrap();
            assert!(result.unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn poll_voice_response_stops_on_child_chain_cycle() {
        // Following `child` skips the poll sleep, so without the guard a
        // cyclic chain would spin this loop on HTTP requests forever.
        let client = spawn_voice_gateway(HashMap::from([
            (1, working_delta(1, Some(2))),
            (2, working_delta(2, Some(1))),
        ]))
        .await;
        let mut cursor = VoiceConversationCursor::default();

        let err = poll_voice_response(&client, &mut cursor, 1, &tokio::sync::Notify::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("cycle"), "{err}");
    }
}
