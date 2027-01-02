#[cfg(test)]
use anda_core::Json;
use anda_core::{BoxError, ByteBufB64, Resource, Tool, ToolEffect, ToolGroupInfo, ToolOutput};
use anda_engine::context::BaseCtx;
use ic_auth_types::Xid;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use tokio::sync::mpsc;

use crate::config;

mod anda;
mod deepseek;
mod edge;
mod google;
mod openai;
mod stepfun;

use anda::AndaTtsProvider;
use deepseek::DeepSeekTtsProvider;
use edge::EdgeTtsProvider;
use google::GoogleTtsProvider;
use openai::OpenAiTtsProvider;
use stepfun::StepFunTtsProvider;

/// Maximum text length before synthesis is rejected (default: 4096 chars).
const DEFAULT_MAX_TEXT_LENGTH: usize = 4096;

/// Maximum characters per synthesized phrase in the generic live TTS pipeline.
const LIVE_MAX_CHUNK_CHARS: usize = 120;

/// Timeout for one synthesis: an HTTP request or an `edge-tts` run.
const TTS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Incremental speech control events produced from a foreground LLM stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpeechEvent {
    /// A model completion attempt has started; streaming providers can warm
    /// their upstream socket while the first tokens arrive.
    Start,
    /// A sanitized clause/phrase ready for synthesis.
    Text(String),
    /// A step boundary (such as a tool invocation): flush and close the current
    /// upstream synthesis stream so long tool runs do not idle-drop it, then
    /// resume cleanly on the next step.
    StepEnd,
    /// Final end of the spoken reply.
    Finish,
}

/// First PCM frame duration (60 ms) for faster time-to-first-audio, followed
/// by 120 ms steady frames to keep RPC overhead low.
pub(crate) fn pcm_frame_bytes(rate: u32, first: bool) -> usize {
    let ms = if first { 60 } else { 120 };
    (((rate as usize) * 2 * ms) / 1000).max(2) & !1
}

/// Validates the response `Content-Type` before streaming raw PCM frames so a
/// JSON/text error payload from an upstream proxy is never played as noise.
pub(crate) fn ensure_pcm_content_type(
    response: &reqwest::Response,
    service: &str,
    require_audio_pcm: bool,
) -> Result<(), BoxError> {
    let mime = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if require_audio_pcm {
        if mime != "audio/pcm" {
            return Err(format!("{service} expected audio/pcm").into());
        }
    } else if mime.starts_with("text/") || mime == "application/json" {
        return Err(format!("{service} returned unexpected content-type '{mime}'").into());
    }
    Ok(())
}

/// Reblock a streaming HTTP PCM response (mono 16-bit LE) into aligned frames
/// and push them as soon as they arrive.
pub(crate) async fn stream_pcm_response(
    mut response: reqwest::Response,
    rate: u32,
    audio: mpsc::Sender<Vec<u8>>,
    service: &str,
) -> Result<(), BoxError> {
    let first_bytes = pcm_frame_bytes(rate, true);
    let steady_bytes = pcm_frame_bytes(rate, false);
    let mut target = first_bytes;
    let mut frame = Vec::with_capacity(steady_bytes);
    let mut sent = false;

    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("Failed to read {service} PCM stream: {:?}", e.without_url()))?
    {
        let mut data = chunk.as_ref();
        while !data.is_empty() {
            let n = data.len().min(target - frame.len());
            frame.extend_from_slice(&data[..n]);
            data = &data[n..];
            if frame.len() == target {
                audio.send(frame).await.map_err(|_| "Playback stopped")?;
                sent = true;
                target = steady_bytes;
                frame = Vec::with_capacity(steady_bytes);
            }
        }
    }
    if (!sent && frame.is_empty()) || !frame.len().is_multiple_of(2) {
        return Err(format!("{service} returned empty or truncated PCM audio").into());
    }
    if !frame.is_empty() {
        audio.send(frame).await.map_err(|_| "Playback stopped")?;
    }
    Ok(())
}

/// Sends an outbound TTS HTTP request with [`TTS_TIMEOUT`] and status validation.
pub(crate) async fn send_tts_request(
    req: reqwest::RequestBuilder,
    service: &str,
) -> Result<reqwest::Response, BoxError> {
    let resp = req
        .timeout(TTS_TIMEOUT)
        .send()
        .await
        .map_err(|err| format!("Failed to send {service} request: {:?}", err.without_url()))?;
    crate::util::http_client::check_http_response(resp, service).await
}

/// Reads the full audio body from a validated TTS HTTP response.
pub(crate) async fn read_tts_bytes(
    req: reqwest::RequestBuilder,
    service: &str,
) -> Result<Vec<u8>, BoxError> {
    let resp = send_tts_request(req, service).await?;
    let bytes = resp.bytes().await.map_err(|err| {
        format!(
            "Failed to read {service} response body: {:?}",
            err.without_url()
        )
    })?;
    Ok(Vec::from(bytes))
}

/// Validates and streams raw PCM frames from a TTS HTTP response.
pub(crate) async fn play_tts_pcm(
    req: reqwest::RequestBuilder,
    rate: u32,
    require_audio_pcm: bool,
    audio: mpsc::Sender<Vec<u8>>,
    service: &str,
) -> Result<(), BoxError> {
    let resp = send_tts_request(req, service).await?;
    ensure_pcm_content_type(&resp, service, require_audio_pcm)?;
    stream_pcm_response(resp, rate, audio, service).await
}

// ── TtsProvider trait ────────────────────────────────────────────

/// Trait for pluggable TTS backends.
#[async_trait::async_trait]
pub trait TtsProvider: Send + Sync {
    /// Canonical lowercase audio format returned by this provider.
    fn audio_format(&self) -> &'static str {
        "mp3"
    }

    /// Synthesize `text`, returning raw audio bytes.
    async fn synthesize(&self, text: &str) -> Result<Vec<u8>, BoxError>;

    /// Live playback can consume mono signed 16-bit little-endian PCM.
    /// Providers without a PCM stream deliver one encoded file per segment.
    fn pcm_rate(&self) -> Option<u32> {
        None
    }

    /// Every configured provider can stream incremental spoken replies either
    /// natively (e.g. WebSocket) or via the default sentence-pipelined `play_live`.
    fn supports_live(&self) -> bool {
        true
    }

    /// Consume incremental `SpeechEvent`s and stream audio frames/segments.
    /// The default implementation segments clauses progressively and runs a
    /// 2-in-flight ordered synthesis pipeline so non-WebSocket providers begin
    /// speaking on the first phrase while the LLM is still generating.
    async fn play_live(
        &self,
        text: mpsc::Receiver<SpeechEvent>,
        audio: mpsc::Sender<Vec<u8>>,
        limit: usize,
    ) -> Result<(), BoxError> {
        play_live_pipelined(self, text, audio, limit).await
    }

    async fn play(&self, text: &str, audio: mpsc::Sender<Vec<u8>>) -> Result<(), BoxError> {
        let bytes = self.synthesize(text).await?;
        if bytes.is_empty() {
            return Err("TTS provider returned empty audio".into());
        }
        audio.send(bytes).await.map_err(|_| "Playback stopped")?;
        Ok(())
    }
}

struct LiveChunker {
    buf: String,
    emitted_chunks: usize,
    total_chars: usize,
    max_total_chars: usize,
    max_chunk_chars: usize,
}

impl LiveChunker {
    fn new(max_total_chars: usize) -> Self {
        Self {
            buf: String::new(),
            emitted_chunks: 0,
            total_chars: 0,
            max_total_chars,
            max_chunk_chars: LIVE_MAX_CHUNK_CHARS.min(max_total_chars.max(1)),
        }
    }

    fn push(&mut self, delta: &str) -> Result<Vec<String>, BoxError> {
        self.total_chars += delta.chars().count();
        if self.total_chars > self.max_total_chars {
            return Err("Live reply exceeds speech limit".into());
        }
        self.buf.push_str(delta);
        Ok(self.drain_ready(false))
    }

    fn flush(&mut self) -> Vec<String> {
        self.drain_ready(true)
    }

    fn drain_ready(&mut self, force: bool) -> Vec<String> {
        let mut out = Vec::new();
        loop {
            let trimmed_start = self.buf.trim_start();
            if trimmed_start.len() != self.buf.len() {
                self.buf = trimmed_start.to_owned();
            }
            if self.buf.is_empty() {
                break;
            }
            let chars: Vec<(usize, char)> = self.buf.char_indices().collect();
            let len = chars.len();
            let (limit, sentence_min, soft_min) = match self.emitted_chunks {
                0 => (30.min(self.max_chunk_chars), 8, 12),
                1 => (60.min(self.max_chunk_chars), 20, 36),
                _ => (self.max_chunk_chars, 40, 80),
            };
            let scan_end = len.min(limit);
            let mut sentence_cut = None;
            let mut soft_cut = None;
            let mut space_cut = None;
            for i in 0..scan_end {
                let (_, ch) = chars[i];
                let next = chars.get(i + 1).map(|(_, c)| *c);
                if ch.is_whitespace() {
                    space_cut = Some(i + 1);
                }
                if matches!(ch, '.' | ',') && next.is_some_and(|c| c.is_ascii_alphanumeric()) {
                    continue;
                }
                let count = i + 1;
                if matches!(ch, '。' | '！' | '？' | '.' | '!' | '?' | '\n') {
                    if count >= sentence_min {
                        sentence_cut = Some(count);
                        break;
                    }
                    soft_cut = Some(count);
                } else if matches!(ch, '，' | '、' | ',' | '；' | ';' | '：' | ':') {
                    soft_cut = Some(count);
                }
            }

            let cut_chars = if let Some(c) = sentence_cut {
                Some(c)
            } else if let Some(c) = soft_cut.filter(|&c| c >= soft_min) {
                Some(c)
            } else if len >= limit {
                if let Some(c) = soft_cut.filter(|&c| c >= sentence_min.min(8)) {
                    Some(c)
                } else if let Some(c) = space_cut {
                    Some(c)
                } else {
                    Some(limit)
                }
            } else if force {
                Some(len)
            } else {
                None
            };

            let Some(cut_chars) = cut_chars else {
                break;
            };
            let byte_end = if cut_chars < len {
                chars[cut_chars].0
            } else {
                self.buf.len()
            };
            let chunk = self.buf[..byte_end].trim().to_owned();
            self.buf.drain(..byte_end);
            if !chunk.is_empty() {
                self.emitted_chunks += 1;
                out.push(chunk);
            }
        }
        out
    }
}

type PlayFuture<'a> = Pin<Box<dyn Future<Output = Result<(), BoxError>> + Send + 'a>>;

struct InFlightChunk<'a> {
    fut: Option<PlayFuture<'a>>,
    rx: mpsc::Receiver<Vec<u8>>,
    err: Option<BoxError>,
}

impl<'a> InFlightChunk<'a> {
    fn start<P: TtsProvider + ?Sized>(provider: &'a P, text: String, capacity: usize) -> Self {
        let (tx, rx) = mpsc::channel(capacity);
        let fut = Box::pin(async move { provider.play(&text, tx).await });
        Self {
            fut: Some(fut),
            rx,
            err: None,
        }
    }
}

async fn play_live_pipelined<P: TtsProvider + ?Sized>(
    provider: &P,
    mut text: mpsc::Receiver<SpeechEvent>,
    audio: mpsc::Sender<Vec<u8>>,
    limit: usize,
) -> Result<(), BoxError> {
    let mut chunker = LiveChunker::new(limit);
    let mut queue: VecDeque<String> = VecDeque::new();
    let mut active_fut: Option<PlayFuture<'_>> = None;
    let mut active_rx: Option<mpsc::Receiver<Vec<u8>>> = None;
    let mut active_err: Option<BoxError> = None;
    let mut next: Option<InFlightChunk<'_>> = None;
    let mut pending_frame: Option<Vec<u8>> = None;
    let mut input_done = false;
    let mut emitted_any = false;

    loop {
        if active_rx.is_none() {
            if let Some(prefetched) = next.take() {
                active_fut = prefetched.fut;
                active_rx = Some(prefetched.rx);
                active_err = prefetched.err;
            } else if let Some(chunk) = queue.pop_front() {
                let slot = InFlightChunk::start(provider, chunk, 8);
                active_fut = slot.fut;
                active_rx = Some(slot.rx);
                active_err = slot.err;
            }
        }
        if next.is_none()
            && active_rx.is_some()
            && let Some(chunk) = queue.pop_front()
        {
            next = Some(InFlightChunk::start(provider, chunk, 16));
        }

        if input_done
            && queue.is_empty()
            && active_rx.is_none()
            && next.is_none()
            && pending_frame.is_none()
        {
            return if emitted_any {
                Ok(())
            } else {
                Err("No incremental reply".into())
            };
        }

        let active_has_fut = active_fut.is_some();
        let next_has_fut = next.as_ref().is_some_and(|slot| slot.fut.is_some());
        let can_recv_frame = pending_frame.is_none() && active_rx.is_some();

        tokio::select! {
            permit = audio.reserve(), if pending_frame.is_some() => {
                let permit = permit.map_err(|_| "Playback stopped")?;
                if let Some(frame) = pending_frame.take() {
                    permit.send(frame);
                    emitted_any = true;
                }
            }
            ev = text.recv(), if !input_done && queue.len() < 4 => {
                match ev {
                    Some(SpeechEvent::Start) => {}
                    Some(SpeechEvent::Text(delta)) => {
                        for chunk in chunker.push(&delta)? {
                            queue.push_back(chunk);
                        }
                    }
                    Some(SpeechEvent::StepEnd) => {
                        for chunk in chunker.flush() {
                            queue.push_back(chunk);
                        }
                    }
                    Some(SpeechEvent::Finish) => {
                        for chunk in chunker.flush() {
                            queue.push_back(chunk);
                        }
                        input_done = true;
                    }
                    None => return Err("Live reply cancelled".into()),
                }
            }
            res = async { active_fut.as_mut().unwrap().await }, if active_has_fut => {
                active_fut = None;
                if let Err(err) = res {
                    active_err = Some(err);
                }
            }
            frame = async { active_rx.as_mut().unwrap().recv().await }, if can_recv_frame => {
                match frame {
                    Some(bytes) => pending_frame = Some(bytes),
                    None => {
                        active_rx = None;
                        if let Some(fut) = active_fut.take()
                            && let Err(err) = fut.await
                        {
                            active_err = Some(err);
                        }
                        if let Some(err) = active_err.take() {
                            return Err(err);
                        }
                    }
                }
            }
            res = async { next.as_mut().unwrap().fut.as_mut().unwrap().await }, if next_has_fut => {
                let slot = next.as_mut().unwrap();
                slot.fut = None;
                if let Err(err) = res {
                    slot.err = Some(err);
                }
            }
        }
    }
}

// ── TtsManager ───────────────────────────────────────────────────

/// Central manager for multi-provider TTS synthesis.
pub struct TtsManager {
    providers: HashMap<String, Box<dyn TtsProvider>>,
    /// Always a key of `providers`.
    default_provider: String,
    max_text_length: usize,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct TtsArgs {
    pub text: String,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub artifact_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TtsOutput {
    pub provider: String,
    pub artifact: String,
    pub mime_type: String,
    pub format: String,
    pub size: u64,
}

impl TtsManager {
    pub const NAME: &'static str = "synthesize_speech";

    /// Build a `TtsManager` from config; `None` when TTS is disabled.
    ///
    /// An invalid default provider fails with its own error; other invalid
    /// providers are skipped with a warning.
    pub fn new(
        config: &config::TtsConfig,
        http: reqwest::Client,
    ) -> Result<Option<Self>, BoxError> {
        if !config.enabled {
            return Ok(None);
        }

        let default_format = parse_audio_format(&config.default_format)?;
        let default_provider = config.default_provider.clone();
        let mut providers = HashMap::new();
        let default_anda_tts = config::AndaTtsConfig::default();
        let anda_cfg = config.anda_tts.as_ref().unwrap_or(&default_anda_tts);
        register(
            &mut providers,
            &default_provider,
            "anda_tts",
            AndaTtsProvider::new(anda_cfg),
        )?;
        if let Some(cfg) = &config.openai {
            let provider = OpenAiTtsProvider::new(cfg, http.clone());
            register(&mut providers, &default_provider, "openai", provider)?;
        }
        if let Some(cfg) = &config.google {
            let provider = GoogleTtsProvider::new(cfg, http.clone());
            register(&mut providers, &default_provider, "google", provider)?;
        }
        if let Some(cfg) = &config.edge {
            let provider = EdgeTtsProvider::new(cfg);
            register(&mut providers, &default_provider, "edge", provider)?;
        }
        if let Some(cfg) = &config.deepseek {
            let provider = DeepSeekTtsProvider::new(cfg, http.clone());
            register(&mut providers, &default_provider, "deepseek", provider)?;
        }
        if let Some(cfg) = &config.stepfun {
            let provider = StepFunTtsProvider::new(cfg, default_format, http);
            register(&mut providers, &default_provider, "stepfun", provider)?;
        }

        let manager = Self {
            providers,
            default_provider,
            max_text_length: if config.max_text_length == 0 {
                DEFAULT_MAX_TEXT_LENGTH
            } else {
                config.max_text_length
            },
        };
        if !manager.providers.contains_key(&manager.default_provider) {
            return Err(format!(
                "Default TTS provider '{}' is not configured (available: {})",
                manager.default_provider,
                manager.available_providers().join(", ")
            )
            .into());
        }
        Ok(Some(manager))
    }

    /// Synthesize text using the default provider.
    #[cfg(test)]
    pub async fn synthesize(&self, text: &str) -> Result<Vec<u8>, BoxError> {
        let (audio, _) = self.synthesize_with(&self.default_provider, text).await?;
        Ok(audio)
    }

    /// Synthesize text using `provider`, returning the audio and its format.
    async fn synthesize_with(
        &self,
        provider: &str,
        text: &str,
    ) -> Result<(Vec<u8>, &'static str), BoxError> {
        let tts = self.providers.get(provider).ok_or_else(|| {
            format!(
                "TTS provider '{provider}' not configured (available: {})",
                self.available_providers().join(", ")
            )
        })?;
        self.validate_text(text)?;
        let audio = tts.synthesize(text).await?;
        if audio.is_empty() {
            return Err(format!("TTS provider '{provider}' returned empty audio").into());
        }
        Ok((audio, tts.audio_format()))
    }

    fn validate_text(&self, text: &str) -> Result<(), BoxError> {
        if text.trim().is_empty() {
            return Err("TTS text must not be empty".into());
        }
        let char_count = text.chars().count();
        if char_count > self.max_text_length {
            return Err(format!(
                "TTS text too long ({char_count} chars, max {})",
                self.max_text_length
            )
            .into());
        }

        Ok(())
    }

    pub fn max_text_length(&self) -> usize {
        self.max_text_length
    }

    pub fn pcm_rate(&self) -> Option<u32> {
        self.providers[&self.default_provider].pcm_rate()
    }

    pub fn supports_live(&self) -> bool {
        self.providers[&self.default_provider].supports_live()
    }

    pub(crate) async fn play_live(
        &self,
        text: mpsc::Receiver<SpeechEvent>,
        audio: mpsc::Sender<Vec<u8>>,
    ) -> Result<(), BoxError> {
        self.providers[&self.default_provider]
            .play_live(text, audio, self.max_text_length)
            .await
    }

    /// Ephemeral playback never creates a stored artifact. Dropping this
    /// future on interruption also drops the upstream request.
    pub async fn play(&self, text: &str, audio: mpsc::Sender<Vec<u8>>) -> Result<(), BoxError> {
        self.validate_text(text)?;
        self.providers[&self.default_provider]
            .play(text, audio)
            .await
    }

    /// List names of all initialized providers.
    pub fn available_providers(&self) -> Vec<String> {
        let mut names: Vec<_> = self.providers.keys().cloned().collect();
        names.sort();
        names
    }

    /// Audio format of the default provider.
    pub fn audio_format(&self) -> &'static str {
        self.providers[&self.default_provider].audio_format()
    }

    pub fn supported_audio_formats(&self) -> Vec<String> {
        vec![self.audio_format().to_string()]
    }

    /// Wraps audio from [`Self::synthesize`] as an artifact.
    #[cfg(test)]
    pub fn audio_artifact(&self, bytes: Vec<u8>, name: Option<String>) -> Resource {
        audio_artifact_with_format(bytes, name, self.audio_format())
    }
}

fn register<P: TtsProvider + 'static>(
    providers: &mut HashMap<String, Box<dyn TtsProvider>>,
    default_provider: &str,
    name: &str,
    provider: Result<P, BoxError>,
) -> Result<(), BoxError> {
    match provider {
        Ok(provider) => {
            providers.insert(name.to_string(), Box::new(provider));
        }
        Err(err) if name == default_provider => {
            return Err(format!("Default TTS provider '{name}' is invalid: {err}").into());
        }
        Err(err) => log::warn!("Skipping {name} TTS provider: {err}"),
    }
    Ok(())
}

fn audio_artifact_with_format(bytes: Vec<u8>, name: Option<String>, format: &str) -> Resource {
    let name = normalize_artifact_name(name, format);
    let size = bytes.len() as u64;
    Resource {
        tags: vec!["audio".to_string(), format.to_string()],
        name,
        description: Some("Synthesized speech from anda_bot".to_string()),
        mime_type: Some(mime_for_audio_format(format).to_string()),
        blob: Some(ByteBufB64(bytes)),
        size: Some(size),
        ..Default::default()
    }
}

impl Tool<BaseCtx> for TtsManager {
    type Args = TtsArgs;
    type Output = TtsOutput;

    crate::tool_meta!(
        |this| Self::NAME,
        format!(
            "Convert text into speech audio. Returns the synthesized audio as an artifact resource that callers can play or attach. Available providers: {} (default: {}). Text is limited to {} characters and some providers accept less, so split long text across calls.",
            this.available_providers().join(", "),
            this.default_provider,
            this.max_text_length
        ),
        {
            use crate::util::json_schema::{opt_str, str_prop};
            crate::strict_schema! {
                "text": str_prop("Text to synthesize into speech."),
                "provider": opt_str("Optional TTS provider name. Omit to use the configured default provider."),
                "artifact_name": opt_str("Optional output artifact file name. Its extension is replaced with the actual audio format."),
            }
        },
        ToolEffect::ReadOnly,
        group = ToolGroupInfo {
            id: "voice".to_string(),
            title: "Voice & Audio".to_string(),
            description: "Synthesize speech audio and transcribe speech attachments.".to_string(),
            instructions: Some(
                "Use `synthesize_speech` to produce audio artifacts from text, and `transcribe_audio` to convert speech audio attachments into text.".to_string(),
            ),
        }
    );

    async fn call(
        &self,
        _ctx: BaseCtx,
        args: Self::Args,
        _resources: Vec<Resource>,
    ) -> Result<ToolOutput<Self::Output>, BoxError> {
        let provider = config::normalize_optional(&args.provider)
            .unwrap_or_else(|| self.default_provider.clone());
        let (bytes, format) = self.synthesize_with(&provider, &args.text).await?;
        let artifact = audio_artifact_with_format(bytes, args.artifact_name, format);
        let output = TtsOutput {
            provider,
            artifact: artifact.name.clone(),
            mime_type: mime_for_audio_format(format).to_string(),
            format: format.to_string(),
            size: artifact.size.unwrap_or_default(),
        };
        let mut result = ToolOutput::new(output);
        result.artifacts.push(artifact);
        Ok(result)
    }
}

/// Parses `tts.default_format`. Raw PCM has no header, so no Anda client can
/// play it; WAV carries the same samples.
fn parse_audio_format(format: &str) -> Result<&'static str, BoxError> {
    match format.trim().to_ascii_lowercase().as_str() {
        "mp3" => Ok("mp3"),
        "wav" => Ok("wav"),
        "opus" => Ok("opus"),
        "flac" => Ok("flac"),
        "pcm" => Err("TTS audio format 'pcm' cannot be played; use 'wav' instead".into()),
        "ogg" => Err("TTS audio format 'ogg' is not supported; use 'opus' instead".into()),
        _ => Err(format!("Unsupported TTS audio format '{format}'").into()),
    }
}

fn mime_for_audio_format(format: &str) -> &'static str {
    match format {
        "wav" => "audio/wav",
        "opus" => "audio/opus",
        "flac" => "audio/flac",
        _ => "audio/mpeg",
    }
}

fn normalize_artifact_name(name: Option<String>, format: &str) -> String {
    let Some(name) = name.and_then(|value| config::normalize_string(&value)) else {
        return format!("anda_bot_tts_{}.{}", Xid::new(), format);
    };
    let mut path = std::path::PathBuf::from(name);
    path.set_extension(format);
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::http_client::new_reqwest_client;
    use crate::util::json_schema::assert_openai_strict_parameters;
    use anda_engine::engine::EngineBuilder;

    struct StaticTtsProvider {
        format: &'static str,
        audio: Vec<u8>,
    }

    #[async_trait::async_trait]
    impl TtsProvider for StaticTtsProvider {
        fn audio_format(&self) -> &'static str {
            self.format
        }

        async fn synthesize(&self, _text: &str) -> Result<Vec<u8>, BoxError> {
            Ok(self.audio.clone())
        }
    }

    fn manager_with_provider(name: &str, format: &'static str) -> TtsManager {
        let mut providers: HashMap<String, Box<dyn TtsProvider>> = HashMap::new();
        providers.insert(
            name.to_string(),
            Box::new(StaticTtsProvider {
                format,
                audio: vec![1, 2, 3],
            }),
        );
        TtsManager {
            providers,
            default_provider: name.to_string(),
            max_text_length: DEFAULT_MAX_TEXT_LENGTH,
        }
    }

    fn edge_config() -> config::TtsConfig {
        config::TtsConfig {
            enabled: true,
            default_provider: "edge".to_string(),
            edge: Some(config::EdgeTtsConfig::default()),
            ..Default::default()
        }
    }

    fn new_manager_error(config: config::TtsConfig) -> String {
        TtsManager::new(&config, new_reqwest_client())
            .map(|_| ())
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn tts_tool_schema_is_openai_strict() {
        let manager = manager_with_provider("edge", "mp3");
        let definition = manager.definition();

        assert_eq!(manager.effect(&Json::Null), ToolEffect::ReadOnly);
        assert_eq!(definition.strict, Some(true));
        assert_openai_strict_parameters(&definition.parameters);
        assert!(
            definition
                .description
                .contains("Available providers: edge (default: edge)")
        );
        assert!(definition.description.contains("4096 characters"));
    }

    #[test]
    fn audio_artifact_uses_default_provider_actual_format() {
        let manager = manager_with_provider("stepfun", "wav");
        assert_eq!(manager.audio_format(), "wav");
        assert_eq!(manager.supported_audio_formats(), vec!["wav"]);

        let artifact = manager.audio_artifact(vec![1, 2, 3], Some("voice".to_string()));

        assert_eq!(artifact.name, "voice.wav");
        assert_eq!(artifact.tags, vec!["audio", "wav"]);
        assert_eq!(artifact.mime_type.as_deref(), Some("audio/wav"));
        assert_eq!(artifact.size, Some(3));
    }

    #[test]
    fn default_config_enables_builtin_anda_tts_wav_and_live_pcm() {
        let manager = TtsManager::new(&config::TtsConfig::default(), new_reqwest_client())
            .unwrap()
            .unwrap();

        assert_eq!(manager.available_providers(), vec!["anda_tts"]);
        assert_eq!(manager.audio_format(), "wav");
        assert_eq!(manager.supported_audio_formats(), vec!["wav"]);
        assert_eq!(manager.pcm_rate(), Some(24_000));
        assert!(manager.supports_live());
    }

    #[test]
    fn manager_disabled_config_builds_nothing() {
        let disabled = config::TtsConfig {
            enabled: false,
            ..Default::default()
        };
        let manager = TtsManager::new(&disabled, new_reqwest_client());
        assert!(manager.unwrap().is_none());

        // Disabled sections are not validated.
        let config = config::TtsConfig {
            enabled: false,
            default_format: "typo".into(),
            ..Default::default()
        };
        assert!(
            TtsManager::new(&config, new_reqwest_client())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn manager_zero_max_text_length_falls_back_to_default() {
        let config = config::TtsConfig {
            max_text_length: 0,
            ..edge_config()
        };
        let manager = TtsManager::new(&config, new_reqwest_client())
            .unwrap()
            .unwrap();

        assert_eq!(manager.max_text_length, DEFAULT_MAX_TEXT_LENGTH);
    }

    #[test]
    fn manager_registers_valid_providers_and_skips_invalid_ones() {
        let config = config::TtsConfig {
            // Empty API keys: these providers are skipped with a warning.
            openai: Some(config::OpenAiTtsConfig::default()),
            google: Some(config::GoogleTtsConfig::default()),
            stepfun: Some(config::StepFunTtsConfig {
                api_key: "sk-test".to_string(),
                ..Default::default()
            }),
            ..edge_config()
        };

        let manager = TtsManager::new(&config, new_reqwest_client())
            .unwrap()
            .unwrap();

        assert_eq!(
            manager.available_providers(),
            vec!["anda_tts", "edge", "stepfun"]
        );
        assert_eq!(manager.audio_format(), "mp3");
    }

    #[test]
    fn manager_reports_why_the_default_provider_is_unavailable() {
        let err = new_manager_error(config::TtsConfig {
            default_provider: "anda_tts".to_string(),
            anda_tts: Some(config::AndaTtsConfig {
                voice: "missing-voice".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        });
        assert!(
            err.contains("Default TTS provider 'anda_tts' is invalid: anda_tts: unknown bundled voice 'missing-voice'"),
            "got: {err}"
        );

        let err = new_manager_error(config::TtsConfig {
            default_provider: "openai".to_string(),
            openai: Some(config::OpenAiTtsConfig::default()),
            ..edge_config()
        });
        assert!(
            err.contains(
                "Default TTS provider 'openai' is invalid: OpenAI TTS API key must not be empty"
            ),
            "got: {err}"
        );

        let err = new_manager_error(config::TtsConfig {
            default_provider: "stepfun".to_string(),
            stepfun: Some(config::StepFunTtsConfig::default()),
            ..edge_config()
        });
        assert!(err.contains("Missing StepFun TTS API key"), "got: {err}");

        let err = new_manager_error(config::TtsConfig {
            default_provider: "google".to_string(),
            ..edge_config()
        });
        assert!(
            err.contains(
                "Default TTS provider 'google' is not configured (available: anda_tts, edge)"
            ),
            "got: {err}"
        );
    }

    #[test]
    fn enabled_manager_rejects_unplayable_or_unknown_output_formats() {
        for (format, message) in [
            ("pcm", "use 'wav'"),
            ("ogg", "use 'opus'"),
            ("typo", "Unsupported TTS audio format 'typo'"),
        ] {
            let err = new_manager_error(config::TtsConfig {
                default_format: format.into(),
                ..edge_config()
            });
            assert!(err.contains(message), "{format}: {err}");
        }
    }

    #[tokio::test]
    async fn synthesize_validates_text_provider_and_audio() {
        let mut manager = manager_with_provider("edge", "mp3");

        assert_eq!(manager.synthesize("hello").await.unwrap(), vec![1, 2, 3]);

        for text in ["", " \n\t"] {
            let err = manager.synthesize(text).await.unwrap_err();
            assert!(err.to_string().contains("must not be empty"));
        }

        let err = manager
            .synthesize_with("missing", "hello")
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("TTS provider 'missing' not configured (available: edge)")
        );

        manager.max_text_length = 3;
        let err = manager.synthesize("hello").await.unwrap_err();
        assert!(
            err.to_string()
                .contains("TTS text too long (5 chars, max 3)")
        );

        manager.providers.insert(
            "edge".into(),
            Box::new(StaticTtsProvider {
                format: "mp3",
                audio: Vec::new(),
            }),
        );
        let err = manager.synthesize("hi").await.unwrap_err();
        assert!(
            err.to_string()
                .contains("TTS provider 'edge' returned empty audio")
        );
    }

    #[test]
    fn parse_audio_format_accepts_playable_formats() {
        for format in ["mp3", "wav", "opus", "flac"] {
            assert_eq!(parse_audio_format(format).unwrap(), format);
        }
        assert_eq!(parse_audio_format(" WAV ").unwrap(), "wav");

        assert_eq!(mime_for_audio_format("mp3"), "audio/mpeg");
        assert_eq!(mime_for_audio_format("wav"), "audio/wav");
        assert_eq!(mime_for_audio_format("opus"), "audio/opus");
        assert_eq!(mime_for_audio_format("flac"), "audio/flac");
    }

    #[test]
    fn normalize_artifact_name_uses_actual_format() {
        assert_eq!(
            normalize_artifact_name(Some("voice".to_string()), "mp3"),
            "voice.mp3"
        );
        assert_eq!(
            normalize_artifact_name(Some("voice.ogg".to_string()), "mp3"),
            "voice.mp3"
        );

        let fallback = normalize_artifact_name(None, "wav");
        assert!(fallback.starts_with("anda_bot_tts_"));
        assert!(fallback.ends_with(".wav"));

        let blank = normalize_artifact_name(Some("  ".to_string()), "wav");
        assert!(blank.starts_with("anda_bot_tts_"));
    }

    #[tokio::test]
    async fn tts_tool_call_returns_artifact_in_the_requested_providers_format() {
        let mut manager = manager_with_provider("edge", "mp3");
        manager.providers.insert(
            "stepfun".into(),
            Box::new(StaticTtsProvider {
                format: "wav",
                audio: vec![4, 5],
            }),
        );
        let ctx = EngineBuilder::new().mock_ctx().base;

        let result = manager
            .call(
                ctx.clone(),
                TtsArgs {
                    text: "hello".to_string(),
                    provider: None,
                    artifact_name: Some("greeting.wav".to_string()),
                },
                Vec::new(),
            )
            .await
            .unwrap();
        assert_eq!(result.output.provider, "edge");
        assert_eq!(result.output.artifact, "greeting.mp3");
        assert_eq!(result.output.mime_type, "audio/mpeg");
        assert_eq!(result.output.format, "mp3");
        assert_eq!(result.output.size, 3);
        assert_eq!(result.artifacts.len(), 1);
        assert_eq!(result.artifacts[0].name, "greeting.mp3");
        assert_eq!(result.artifacts[0].tags, vec!["audio", "mp3"]);

        let result = manager
            .call(
                ctx.clone(),
                TtsArgs {
                    text: "hello".to_string(),
                    provider: Some(" stepfun ".to_string()),
                    artifact_name: Some("greeting".to_string()),
                },
                Vec::new(),
            )
            .await
            .unwrap();
        assert_eq!(result.output.provider, "stepfun");
        assert_eq!(result.output.artifact, "greeting.wav");
        assert_eq!(result.output.mime_type, "audio/wav");
        assert_eq!(result.output.format, "wav");
        assert_eq!(result.output.size, 2);

        let err = manager
            .call(
                ctx,
                TtsArgs {
                    text: "hello".to_string(),
                    provider: Some("missing".to_string()),
                    artifact_name: None,
                },
                Vec::new(),
            )
            .await
            .map(|_| ())
            .unwrap_err();
        assert!(err.to_string().contains("TTS provider 'missing'"));
    }

    #[tokio::test]
    async fn generic_play_live_streams_phrases_with_concurrent_prefetch_in_order() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::sync::Notify;

        struct PrefetchTestProvider {
            started: Arc<AtomicUsize>,
            release_first: Arc<Notify>,
            second_started: Arc<Notify>,
        }

        #[async_trait::async_trait]
        impl TtsProvider for PrefetchTestProvider {
            async fn synthesize(&self, text: &str) -> Result<Vec<u8>, BoxError> {
                Ok(text.as_bytes().to_vec())
            }

            async fn play(&self, text: &str, audio: mpsc::Sender<Vec<u8>>) -> Result<(), BoxError> {
                self.started.fetch_add(1, Ordering::SeqCst);
                if text.starts_with("你好") {
                    audio
                        .send(format!("start:{text}").into_bytes())
                        .await
                        .unwrap();
                    self.release_first.notified().await;
                    audio
                        .send(format!("end:{text}").into_bytes())
                        .await
                        .unwrap();
                } else {
                    self.second_started.notify_one();
                    audio
                        .send(format!("next:{text}").into_bytes())
                        .await
                        .unwrap();
                }
                Ok(())
            }
        }

        let started = Arc::new(AtomicUsize::new(0));
        let release_first = Arc::new(Notify::new());
        let second_started = Arc::new(Notify::new());
        let provider = PrefetchTestProvider {
            started: started.clone(),
            release_first: release_first.clone(),
            second_started: second_started.clone(),
        };

        let (text_tx, text_rx) = mpsc::channel(16);
        let (audio_tx, mut audio_rx) = mpsc::channel(8);

        let task = tokio::spawn(async move { provider.play_live(text_rx, audio_tx, 1000).await });

        text_tx.send(SpeechEvent::Start).await.unwrap();
        text_tx
            .send(SpeechEvent::Text("你好，今天天气很不错。".into()))
            .await
            .unwrap();
        text_tx
            .send(SpeechEvent::Text("第二段内容已经开始并行合成了。".into()))
            .await
            .unwrap();
        text_tx.send(SpeechEvent::Finish).await.unwrap();

        // First chunk starts streaming immediately while second chunk prefetches concurrently.
        let first = String::from_utf8(audio_rx.recv().await.unwrap()).unwrap();
        assert_eq!(first, "start:你好，今天天气很不错。");
        tokio::time::timeout(std::time::Duration::from_secs(2), second_started.notified())
            .await
            .expect("second chunk should prefetch while first chunk is active");
        assert_eq!(started.load(Ordering::SeqCst), 2);

        release_first.notify_one();
        let first_end = String::from_utf8(audio_rx.recv().await.unwrap()).unwrap();
        assert_eq!(first_end, "end:你好，今天天气很不错。");
        let second = String::from_utf8(audio_rx.recv().await.unwrap()).unwrap();
        assert_eq!(second, "next:第二段内容已经开始并行合成了。");
        assert!(audio_rx.recv().await.is_none());
        task.await.unwrap().unwrap();
    }
}
