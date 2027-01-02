//! Built-in on-device multilingual speech recognition powered by `anda_tinyasr`,
//! serving both batch `TranscriptionProvider` (`transcribe_audio`) and low-latency
//! streaming `LiveAsr` (`voice/asr_*`) over one shared model cache.

use anda_core::BoxError;
use async_trait::async_trait;
use parking_lot::Mutex as SyncMutex;
use std::{path::Path, sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, watch},
    time::timeout,
};
use tokio_util::task::AbortOnDropHandle;

use super::{
    TranscriptionProvider,
    audio_decode::{
        FFMPEG_AUDIO_FORMATS, NATIVE_AUDIO_FORMATS, TARGET_SAMPLE_RATE, decode_audio_to_16k_mono,
        has_ffmpeg, s16le_bytes_to_f32,
    },
    http_url,
    live::Utterance,
    model_manager::{Manifest, ModelStore, ModelStoreConfig},
};
use crate::{config, runtime_admission::Permit, util::locale};

/// Maximum samples retained per live utterance for progressive `tinylid`
/// spoken-language verification and replay on switch (25 seconds at 16 kHz = ~1.6 MiB).
const MAX_LIVE_LID_BUFFER_SAMPLES: usize = 25 * TARGET_SAMPLE_RATE as usize;

/// Progressive voiced-speech checkpoints (seconds) and minimum `tinylid`
/// probabilities required to switch away from the current session language,
/// matching upstream `INTEGRATION.md` production thresholds.
const LIVE_LID_CHECKPOINTS: &[(f32, f32)] = &[
    (1.0, 0.85),
    (2.0, 0.75),
    (5.0, 0.60),
    (10.0, 0.60),
    (20.0, 0.60),
];

/// Minimum probability for `tinylid` to override the fallback language at
/// end-of-utterance / batch completion.
const FINAL_LID_MIN_PROB: f32 = 0.40;

/// Probability threshold above which a detected language is remembered as the
/// starting fallback for subsequent dictations.
const STICKY_LID_MIN_PROB: f32 = 0.75;

#[derive(Debug, Clone)]
enum LanguageMode {
    Fixed(String),
    Auto(Vec<String>),
}

/// Shared runtime backing both [`TinyAsrProvider`] and local [`super::LiveAsr`].
pub(crate) struct TinyAsrRuntime {
    store: Arc<ModelStore>,
    language_mode: LanguageMode,
    hotwords: Vec<String>,
    initial_prompt: Option<String>,
    beam_size: usize,
    max_audio_bytes: usize,
    live_enabled: bool,
    last_confident_lang: SyncMutex<Option<String>>,
}

impl TinyAsrRuntime {
    pub fn new(
        cfg: &config::TinyAsrSttConfig,
        initial_prompt: Option<&str>,
        home_dir: Option<&Path>,
        http: reqwest::Client,
    ) -> Result<Self, BoxError> {
        if !(1..=16).contains(&cfg.beam_size) {
            return Err("`transcription.tinyasr.beam_size` must be between 1 and 16".into());
        }
        if cfg.threads > 32 {
            return Err("`transcription.tinyasr.threads` must be at most 32".into());
        }
        if !(1..=16).contains(&cfg.max_loaded_models) {
            return Err(
                "`transcription.tinyasr.max_loaded_models` must be between 1 and 16".into(),
            );
        }
        if cfg.max_audio_bytes == 0 {
            return Err("`transcription.tinyasr.max_audio_bytes` must be greater than zero".into());
        }

        let base_url = if cfg.auto_download {
            http_url(&cfg.base_url, "tinyasr.base_url")?
        } else {
            let trimmed = cfg.base_url.trim();
            if trimmed.is_empty() {
                config::DEFAULT_TINYASR_BASE_URL.to_string()
            } else {
                trimmed.to_string()
            }
        };

        let manifest = Manifest::embedded();
        let raw_lang = cfg.language.trim();
        if raw_lang.is_empty() {
            return Err("`transcription.tinyasr.language` must not be empty".into());
        }

        let locale_tags = home_dir
            .map(locale::preferred_locale_tags)
            .unwrap_or_default();

        let language_mode = if raw_lang.eq_ignore_ascii_case("auto") {
            let candidates = manifest.resolve_candidates(&cfg.candidate_languages, &locale_tags)?;
            if candidates.len() == 1 {
                LanguageMode::Fixed(candidates.into_iter().next().unwrap())
            } else {
                LanguageMode::Auto(candidates)
            }
        } else {
            let entry = manifest.resolve_language(raw_lang).ok_or_else(|| {
                format!("`transcription.tinyasr.language` '{raw_lang}' is not supported by TinyASR")
            })?;
            LanguageMode::Fixed(entry.canonical_code.clone())
        };

        let model_dir = cfg
            .model_dir
            .clone()
            .or_else(|| home_dir.map(|home| home.join("models").join("tinyasr")))
            .or_else(|| {
                std::env::home_dir().map(|home| home.join(".anda").join("models").join("tinyasr"))
            })
            .unwrap_or_else(|| std::env::temp_dir().join("anda-tinyasr-models"));

        let threads = resolve_worker_threads(cfg.threads);
        let store = Arc::new(ModelStore::new(
            ModelStoreConfig {
                model_dir,
                base_url,
                auto_download: cfg.auto_download,
                paragraphing: cfg.paragraphing,
                threads,
                max_loaded_models: cfg.max_loaded_models,
                http,
            },
            manifest,
        ));

        Ok(Self {
            store,
            language_mode,
            hotwords: config::normalize_list(&cfg.hotwords),
            initial_prompt: initial_prompt.and_then(config::normalize_string),
            beam_size: cfg.beam_size,
            max_audio_bytes: cfg.max_audio_bytes,
            live_enabled: cfg.live,
            last_confident_lang: SyncMutex::new(None),
        })
    }

    pub fn live_enabled(&self) -> bool {
        self.live_enabled
    }

    /// Pre-download and load the primary speech model pack (plus `tinylid` in
    /// `auto` mode) in the background when a client calls `voice/asr_warm`.
    pub fn warm(self: &Arc<Self>) {
        let this = self.clone();
        tokio::spawn(async move {
            let initial = this.initial_language();
            if let Err(err) = this.store.ensure_speech_models(&initial).await {
                log::warn!("TinyASR warm failed for '{initial}': {err}");
                return;
            }
            if let LanguageMode::Auto(ref candidates) = this.language_mode {
                if let Err(err) = this.store.ensure_lid().await {
                    log::warn!("TinyASR tinylid warm failed: {err}");
                }
                // Pre-stage the secondary candidate file on disk so mid-utterance
                // language switches do not wait on network download.
                if let Some(second) = candidates.iter().find(|c| c.as_str() != initial)
                    && let Some(entry) = this.store.manifest().resolve_language(second).cloned()
                {
                    let _ = this.store.ensure_file(&entry, false).await;
                }
            }
        });
    }

    fn initial_language(&self) -> String {
        match &self.language_mode {
            LanguageMode::Fixed(lang) => lang.clone(),
            LanguageMode::Auto(candidates) => {
                if let Some(ref sticky) = *self.last_confident_lang.lock()
                    && candidates.contains(sticky)
                {
                    return sticky.clone();
                }
                candidates[0].clone()
            }
        }
    }

    fn remember_confident_language(&self, lang: &str, prob: f32) {
        if prob >= STICKY_LID_MIN_PROB {
            *self.last_confident_lang.lock() = Some(lang.to_owned());
        }
    }

    pub async fn transcribe_audio_bytes(
        &self,
        audio: Vec<u8>,
        file_name: &str,
    ) -> Result<String, BoxError> {
        let samples = decode_audio_to_16k_mono(audio, file_name, self.max_audio_bytes).await?;
        self.transcribe_samples(samples).await
    }

    pub async fn transcribe_samples(&self, samples: Vec<f32>) -> Result<String, BoxError> {
        if samples.is_empty() {
            return Ok(String::new());
        }

        let target_lang = match &self.language_mode {
            LanguageMode::Fixed(lang) => lang.clone(),
            LanguageMode::Auto(candidates) => {
                let fallback = self.initial_language();
                let lid = self.store.ensure_lid().await?;
                let cands = candidates.clone();
                let (samples_back, detected) = tokio::task::spawn_blocking(move || {
                    let refs: Vec<&str> = cands.iter().map(String::as_str).collect();
                    let detected = lid.detect(&samples, &refs);
                    (samples, detected)
                })
                .await
                .map_err(|e| format!("TinyASR language detection worker failed: {e}"))?;

                match detected {
                    Some((lang, prob)) => {
                        self.remember_confident_language(&lang, prob);
                        let chosen = if prob >= FINAL_LID_MIN_PROB {
                            lang
                        } else {
                            fallback
                        };
                        return self.run_batch_transcription(samples_back, &chosen).await;
                    }
                    None => {
                        // `lid` always binds Silero VAD; `None` with valid candidates
                        // means Silero VAD detected zero voiced speech segments.
                        return Ok(String::new());
                    }
                }
            }
        };

        self.run_batch_transcription(samples, &target_lang).await
    }

    async fn run_batch_transcription(
        &self,
        samples: Vec<f32>,
        canonical_lang: &str,
    ) -> Result<String, BoxError> {
        let models = self.store.ensure_speech_models(canonical_lang).await?;
        let lang = canonical_lang.to_owned();
        let beam = self.beam_size;
        let prompt = self.initial_prompt.clone();
        let hotwords = self.hotwords.clone();

        tokio::task::spawn_blocking(move || -> Result<String, BoxError> {
            let mut tr = anda_tinyasr::Transcription::new(&models, &lang, beam)
                .map_err(|e| format!("TinyASR transcription setup failed: {e}"))?;
            apply_file_biasing(&mut tr, prompt.as_deref(), &hotwords);
            tr.push(&samples);
            tr.finish();

            let mut all_words = Vec::new();
            for piece in tr {
                all_words.extend(piece);
            }
            Ok(format_words(&all_words).trim().to_owned())
        })
        .await
        .map_err(|e| format!("TinyASR transcription worker failed: {e}"))?
    }

    /// Start a local streaming live ASR utterance (`voice/asr_open`).
    pub fn start_utterance(self: &Arc<Self>, permit: Option<Permit>) -> Utterance {
        let (audio_tx, audio_rx) = mpsc::channel(24);
        let (partial_tx, partial_rx) = watch::channel(String::new());
        let runtime = self.clone();

        let result = AbortOnDropHandle::new(tokio::spawn(async move {
            let _permit = permit;
            timeout(
                Duration::from_secs(140),
                runtime.run_live_utterance(audio_rx, partial_tx),
            )
            .await
            .map_err(|_| -> BoxError { "Live transcription timed out".into() })?
        }));

        Utterance::from_channels(audio_tx, partial_rx, result)
    }

    async fn run_live_utterance(
        self: Arc<Self>,
        audio_rx: mpsc::Receiver<Vec<u8>>,
        partial_tx: watch::Sender<String>,
    ) -> Result<String, BoxError> {
        let initial_lang = self.initial_language();
        let initial_models = self.store.ensure_speech_models(&initial_lang).await?;
        let auto_lid = match &self.language_mode {
            LanguageMode::Auto(candidates) if candidates.len() > 1 => {
                Some((self.store.ensure_lid().await?, candidates.clone()))
            }
            _ => None,
        };

        let handle = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || -> Result<String, BoxError> {
            self.live_session_loop(
                handle,
                initial_lang,
                initial_models,
                auto_lid,
                audio_rx,
                partial_tx,
            )
        })
        .await
        .map_err(|e| format!("TinyASR live worker failed: {e}"))?
    }

    fn live_session_loop(
        &self,
        handle: tokio::runtime::Handle,
        mut current_lang: String,
        mut current_models: Arc<anda_tinyasr::Models>,
        auto_lid: Option<(Arc<anda_tinyasr::lid::Model>, Vec<String>)>,
        mut audio_rx: mpsc::Receiver<Vec<u8>>,
        partial_tx: watch::Sender<String>,
    ) -> Result<String, BoxError> {
        let build_options = || anda_tinyasr::Options {
            beam: self.beam_size,
            ..Default::default()
        };

        let mut committed: Vec<anda_tinyasr::Word> = Vec::new();
        let mut partial_words: Vec<anda_tinyasr::Word> = Vec::new();
        let mut last_caption = String::new();
        let mut lid_buffer: Vec<f32> = Vec::new();
        let mut lid_speech = auto_lid.as_ref().map(|(lid, _)| lid.speech_collector());
        let mut next_lid_idx: usize = 0;
        let mut confident_lock = auto_lid.is_none();

        // Keep `Session<'_>` inside a scoped helper or rebuild cleanly on switch.
        // Because `Session<'m>` borrows `&'m Models`, we drive chunks inside a
        // loop that restarts cleanly only when `tinylid` switches `current_models`.
        loop {
            let switched_to = {
                let mut session =
                    anda_tinyasr::Session::new(&current_models, &current_lang, build_options())
                        .map_err(|e| format!("TinyASR live session setup failed: {e}"))?;
                apply_session_biasing(&mut session, self.initial_prompt.as_deref(), &self.hotwords);

                if !lid_buffer.is_empty() {
                    committed.clear();
                    partial_words.clear();
                    apply_session_events(
                        session.push(&lid_buffer),
                        &mut committed,
                        &mut partial_words,
                    );
                    emit_caption_if_changed(
                        &committed,
                        &partial_words,
                        &mut last_caption,
                        &partial_tx,
                    );
                }

                let mut switch_target: Option<(String, Arc<anda_tinyasr::Models>)> = None;

                while let Some(pcm_bytes) = audio_rx.blocking_recv() {
                    let samples = s16le_bytes_to_f32(&pcm_bytes)?;
                    if samples.is_empty() {
                        continue;
                    }

                    if let (Some((lid, _)), Some(collector)) = (&auto_lid, &mut lid_speech)
                        && lid_buffer.len() < MAX_LIVE_LID_BUFFER_SAMPLES
                    {
                        let remaining = MAX_LIVE_LID_BUFFER_SAMPLES - lid_buffer.len();
                        let added = &samples[..samples.len().min(remaining)];
                        lid_buffer.extend_from_slice(added);
                        collector.push(lid, added);
                    }

                    apply_session_events(
                        session.push(&samples),
                        &mut committed,
                        &mut partial_words,
                    );

                    // Progressive `tinylid` verification at 1 s, 2 s, 5 s, 10 s, 20 s of voiced speech.
                    if let (Some((lid, candidates)), Some(collector)) = (&auto_lid, &lid_speech)
                        && next_lid_idx < LIVE_LID_CHECKPOINTS.len()
                    {
                        let (target_secs, min_prob) = LIVE_LID_CHECKPOINTS[next_lid_idx];
                        let min_raw_samples = (target_secs * TARGET_SAMPLE_RATE as f32) as usize;
                        if lid_buffer.len() >= min_raw_samples {
                            let voiced_len = collector.voiced_samples(lid_buffer.len());
                            let voiced_secs = voiced_len as f32 / TARGET_SAMPLE_RATE as f32;
                            if voiced_secs >= target_secs {
                                while next_lid_idx < LIVE_LID_CHECKPOINTS.len()
                                    && voiced_secs >= LIVE_LID_CHECKPOINTS[next_lid_idx].0
                                {
                                    next_lid_idx += 1;
                                }
                                let voiced = collector.extract(&lid_buffer);
                                let refs: Vec<&str> =
                                    candidates.iter().map(String::as_str).collect();
                                if let Some((detected, prob)) = lid.detect_voiced(&voiced, &refs) {
                                    self.remember_confident_language(&detected, prob);
                                    if prob >= min_prob {
                                        confident_lock = true;
                                        if detected != current_lang
                                            && let Ok(new_models) = handle.block_on(
                                                self.store.ensure_speech_models(&detected),
                                            )
                                        {
                                            switch_target = Some((detected, new_models));
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }

                    emit_caption_if_changed(
                        &committed,
                        &partial_words,
                        &mut last_caption,
                        &partial_tx,
                    );
                }

                // End-of-utterance fallback check for short clips (<1 s) that finished before
                // reaching a progressive checkpoint.
                if switch_target.is_none()
                    && !confident_lock
                    && !lid_buffer.is_empty()
                    && let (Some((lid, candidates)), Some(collector)) = (&auto_lid, &lid_speech)
                {
                    let voiced = if lid.has_vad() {
                        collector.extract(&lid_buffer)
                    } else {
                        lid_buffer.clone()
                    };
                    let refs: Vec<&str> = candidates.iter().map(String::as_str).collect();
                    if let Some((detected, prob)) = lid.detect_voiced(&voiced, &refs) {
                        self.remember_confident_language(&detected, prob);
                        if prob >= FINAL_LID_MIN_PROB
                            && detected != current_lang
                            && let Ok(new_models) =
                                handle.block_on(self.store.ensure_speech_models(&detected))
                        {
                            confident_lock = true;
                            switch_target = Some((detected, new_models));
                        }
                    }
                }

                if let Some(target) = switch_target {
                    target
                } else {
                    apply_session_events(session.finish(), &mut committed, &mut partial_words);
                    partial_words.clear();
                    return Ok(format_words(&committed).trim().to_owned());
                }
            };

            current_lang = switched_to.0;
            current_models = switched_to.1;
        }
    }
}

/// `TranscriptionProvider` adapter exposing [`TinyAsrRuntime`] to `TranscriptionManager`.
pub struct TinyAsrProvider {
    runtime: Arc<TinyAsrRuntime>,
}

impl TinyAsrProvider {
    pub(crate) fn new(runtime: Arc<TinyAsrRuntime>) -> Self {
        Self { runtime }
    }
}

#[async_trait]
impl TranscriptionProvider for TinyAsrProvider {
    fn supported_audio_formats(&self) -> &'static [&'static str] {
        if has_ffmpeg() {
            FFMPEG_AUDIO_FORMATS
        } else {
            NATIVE_AUDIO_FORMATS
        }
    }

    async fn transcribe(&self, audio: Vec<u8>, file_name: &str) -> Result<String, BoxError> {
        self.runtime.transcribe_audio_bytes(audio, file_name).await
    }
}

fn resolve_worker_threads(configured: usize) -> usize {
    if configured > 0 {
        return configured.min(16);
    }
    // Mixing fast and efficiency cores beyond 4 threads slows barrier-synchronized
    // Zipformer passes; half the logical CPUs clamped to 1..=4 is optimal across desktop SoCs.
    let logical = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2);
    (logical / 2).clamp(1, 4)
}

fn apply_file_biasing(
    tr: &mut anda_tinyasr::Transcription<'_>,
    initial_prompt: Option<&str>,
    hotwords: &[String],
) {
    let refs: Vec<&str> = hotwords.iter().map(String::as_str).collect();
    let prompt_src = initial_prompt
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| (p, 1.5));
    match (refs.is_empty(), prompt_src) {
        (false, Some(src)) => {
            tr.set_context_with_phrases(&refs, &[src], anda_tinyasr::DEFAULT_CONTEXT_SCORE);
        }
        (false, None) => {
            tr.set_context_phrases(&refs, anda_tinyasr::DEFAULT_CONTEXT_SCORE);
        }
        (true, Some(src)) => {
            tr.set_context(&[src], anda_tinyasr::DEFAULT_CONTEXT_SCORE);
        }
        (true, None) => {}
    }
}

fn apply_session_biasing(
    session: &mut anda_tinyasr::Session<'_>,
    initial_prompt: Option<&str>,
    hotwords: &[String],
) {
    let refs: Vec<&str> = hotwords.iter().map(String::as_str).collect();
    let prompt_src = initial_prompt
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| (p, 1.5));
    match (refs.is_empty(), prompt_src) {
        (false, Some(src)) => {
            session.set_context_with_phrases(&refs, &[src], anda_tinyasr::DEFAULT_CONTEXT_SCORE);
        }
        (false, None) => {
            session.set_context_phrases(&refs, anda_tinyasr::DEFAULT_CONTEXT_SCORE);
        }
        (true, Some(src)) => {
            session.set_context(&[src], anda_tinyasr::DEFAULT_CONTEXT_SCORE);
        }
        (true, None) => {}
    }
}

fn apply_session_events(
    events: Vec<anda_tinyasr::Event>,
    committed: &mut Vec<anda_tinyasr::Word>,
    partial: &mut Vec<anda_tinyasr::Word>,
) {
    for ev in events {
        match ev {
            anda_tinyasr::Event::Commit(words) => {
                committed.extend(words);
                partial.clear();
            }
            anda_tinyasr::Event::Replace(words) => {
                *committed = words;
                partial.clear();
            }
            anda_tinyasr::Event::Partial { mut open, tail } => {
                open.extend(tail);
                *partial = open;
            }
            anda_tinyasr::Event::Eou { .. } => {}
        }
    }
}

fn emit_caption_if_changed(
    committed: &[anda_tinyasr::Word],
    partial: &[anda_tinyasr::Word],
    last_caption: &mut String,
    partial_tx: &watch::Sender<String>,
) {
    let text = format_words_iter(committed.iter().chain(partial.iter()));
    if text != *last_caption {
        *last_caption = text.clone();
        partial_tx.send_replace(text);
    }
}

/// Join `anda_tinyasr::Word` units into display text while respecting both
/// `Word::join` and unspaced CJK / fullwidth punctuation typography across
/// multi-sentence commit boundaries.
pub(crate) fn format_words(words: &[anda_tinyasr::Word]) -> String {
    format_words_iter(words.iter())
}

fn format_words_iter<'a>(words: impl IntoIterator<Item = &'a anda_tinyasr::Word>) -> String {
    let mut out = String::new();
    for w in words {
        if w.text.is_empty() {
            continue;
        }
        if matches!(w.text.as_str(), "\n" | "\n\n") {
            while out.ends_with(' ') {
                out.pop();
            }
            out.push_str(&w.text);
            continue;
        }
        if !w.join
            && let Some(prev) = out.chars().next_back()
            && !matches!(prev, ' ' | '\n')
        {
            let next = w.text.chars().next().unwrap_or(' ');
            if !(is_cjk_or_fullwidth(prev) && is_cjk_or_fullwidth(next)) {
                out.push(' ');
            }
        }
        out.push_str(&w.text);
    }
    out
}

/// Characters belonging to unspaced CJK scripts or fullwidth CJK punctuation,
/// where inserting an ASCII space between adjacent CJK units or after `。`/`，`
/// across sentence commits would produce unnatural spacing.
fn is_cjk_or_fullwidth(ch: char) -> bool {
    matches!(
        ch as u32,
        0x2E80..=0x303F // CJK Radicals, Symbols and Punctuation (。、《》「」)
            | 0x3040..=0x30FF // Hiragana & Katakana
            | 0x31F0..=0x31FF // Katakana Phonetic Extensions
            | 0x3400..=0x4DBF // CJK Unified Ideographs Extension A
            | 0x4E00..=0x9FFF // CJK Unified Ideographs
            | 0xF900..=0xFAFF // CJK Compatibility Ideographs
            | 0xFE30..=0xFE4F // CJK Compatibility Forms
            | 0xFF01..=0xFF60 // Fullwidth ASCII & CJK Punctuation (，！？：；（）)
            | 0x20000..=0x2FA1F // CJK Extensions B..F
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::http_client::new_reqwest_client;

    fn word(text: &str, join: bool) -> anda_tinyasr::Word {
        anda_tinyasr::Word {
            text: text.into(),
            start: 0.0,
            end: 0.1,
            join,
        }
    }

    #[test]
    fn runtime_validates_config_bounds_and_unsupported_languages() {
        let check_err = |mutate: fn(&mut config::TinyAsrSttConfig)| -> String {
            let mut cfg = config::TinyAsrSttConfig::default();
            mutate(&mut cfg);
            TinyAsrRuntime::new(&cfg, None, None, new_reqwest_client())
                .map(|_| ())
                .unwrap_err()
                .to_string()
        };

        assert!(check_err(|c| c.beam_size = 0).contains("beam_size"));
        assert!(check_err(|c| c.beam_size = 32).contains("beam_size"));
        assert!(check_err(|c| c.threads = 64).contains("threads"));
        assert!(check_err(|c| c.max_loaded_models = 0).contains("max_loaded_models"));
        assert!(check_err(|c| c.max_audio_bytes = 0).contains("max_audio_bytes"));
        assert!(check_err(|c| c.language = " ".into()).contains("language"));
        assert!(check_err(|c| c.language = "klingon".into()).contains("not supported"));
        assert!(
            check_err(|c| c.candidate_languages = vec!["unknown".into()])
                .contains("candidate_languages")
        );
        assert!(check_err(|c| c.base_url = "ftp://invalid".into()).contains("http or https"));

        // Valid configuration remains lazy at construction (no files created or downloaded).
        let dir = tempfile::tempdir().unwrap();
        let model_dir = dir.path().join("models");
        let cfg = config::TinyAsrSttConfig {
            language: "zh".into(),
            model_dir: Some(model_dir.clone()),
            ..Default::default()
        };
        let rt = TinyAsrRuntime::new(&cfg, Some("Anda Bot"), None, new_reqwest_client()).unwrap();
        assert!(rt.live_enabled());
        assert_eq!(rt.initial_language(), "zh-Hans");
        assert!(!model_dir.exists());
    }

    #[test]
    fn format_words_preserves_english_spacing_cjk_joins_and_paragraphs() {
        let en = vec![
            word("Hello,", false),
            word("world!", false),
            word("\n\n", true),
            word("Next", true),
            word("paragraph...", false),
        ];
        assert_eq!(format_words(&en), "Hello, world!\n\nNext paragraph...");

        // Multi-sentence Chinese commit + mixed English identifier (`GitHub`).
        let zh = vec![
            word("你", false),
            word("好。", true),
            word("请", false),
            word("打", true),
            word("开", true),
            word("GitHub", false),
            word("网", false),
            word("页", true),
        ];
        assert_eq!(format_words(&zh), "你好。请打开 GitHub 网页");
    }

    #[test]
    fn session_event_reducer_tracks_commits_partials_and_tinypar_replacements() {
        let mut committed = Vec::new();
        let mut partial = Vec::new();

        apply_session_events(
            vec![anda_tinyasr::Event::Partial {
                open: vec![word("你好", false)],
                tail: vec![word("...", true)],
            }],
            &mut committed,
            &mut partial,
        );
        assert_eq!(
            format_words_iter(committed.iter().chain(partial.iter())),
            "你好..."
        );

        apply_session_events(
            vec![
                anda_tinyasr::Event::Commit(vec![word("你好。", false)]),
                anda_tinyasr::Event::Partial {
                    open: vec![word("世界", false)],
                    tail: Vec::new(),
                },
            ],
            &mut committed,
            &mut partial,
        );
        assert_eq!(
            format_words_iter(committed.iter().chain(partial.iter())),
            "你好。世界"
        );

        apply_session_events(
            vec![anda_tinyasr::Event::Replace(vec![
                word("你好。", false),
                word("\n\n", true),
                word("世界。", true),
            ])],
            &mut committed,
            &mut partial,
        );
        assert!(partial.is_empty());
        assert_eq!(format_words(&committed), "你好。\n\n世界。");
    }
}
