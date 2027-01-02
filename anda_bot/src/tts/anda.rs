use anda_core::BoxError;
use std::{
    path::Path,
    sync::{Arc, OnceLock},
};
use tokio::sync::mpsc;

use super::{SpeechEvent, TtsProvider, play_live_pipelined};
use crate::config;

/// Built-in offline single-speaker bilingual (Mandarin + English) neural TTS
/// powered by `anda_tts` (24 kHz mono RIFF WAV for artifacts, 24 kHz 16-bit LE
/// PCM frames for live speech playback).
pub struct AndaTtsProvider {
    engine_cfg: ::anda_tts::TtsConfig,
    synth_opts: ::anda_tts::SynthesizeOptions,
    engine: Arc<OnceLock<Result<::anda_tts::TtsEngine, String>>>,
}

impl AndaTtsProvider {
    pub fn new(config: &config::AndaTtsConfig) -> Result<Self, BoxError> {
        let voice = config.voice.trim();
        if voice.is_empty() {
            return Err("anda_tts: `voice` must not be empty".into());
        }
        if !config.speed.is_finite() || !(0.5..=2.0).contains(&config.speed) {
            return Err("anda_tts: `speed` must be between 0.5 and 2.0".into());
        }
        if !config.volume.is_finite() || !(0.1..=2.0).contains(&config.volume) {
            return Err("anda_tts: `volume` must be between 0.1 and 2.0".into());
        }
        if !config.pitch_semitones.is_finite() || !(-12.0..=12.0).contains(&config.pitch_semitones)
        {
            return Err("anda_tts: `pitch_semitones` must be between -12.0 and 12.0".into());
        }

        let synth_opts = ::anda_tts::SynthesizeOptions {
            voice: Some(voice.to_string()),
            speed: config.speed as f32,
            gain: config.volume as f32,
            pitch_semitones: config.pitch_semitones as f32,
            sanitize_markdown: config.filter_markdown,
            ..Default::default()
        };

        let engine_cfg = ::anda_tts::TtsConfig {
            trunk_model_path: config.trunk_model_path.clone(),
            film_adapter_paths: config.film_adapter_paths.clone(),
            yomi_model_path: config.yomi_model_path.clone(),
            enable_yomi: config.enable_yomi,
            use_bundled_fallback: true,
            default_voice: voice.to_string(),
            default_options: synth_opts.clone(),
        };

        let has_custom_files = config.trunk_model_path.is_some()
            || !config.film_adapter_paths.is_empty()
            || config.yomi_model_path.is_some()
            || config.user_dict_zh_path.is_some()
            || config.user_dict_en_path.is_some();

        let engine = Arc::new(OnceLock::new());
        if has_custom_files {
            let built = Self::build_engine_with_dicts(
                &engine_cfg,
                voice,
                config.user_dict_zh_path.as_deref(),
                config.user_dict_en_path.as_deref(),
            )?;
            let _ = engine.set(Ok(built));
        } else if !::anda_tts::BUNDLED_VOICE_NAMES.contains(&voice) {
            return Err(format!(
                "anda_tts: unknown bundled voice '{voice}' (available: {})",
                ::anda_tts::BUNDLED_VOICE_NAMES.join(", ")
            )
            .into());
        }

        Ok(Self {
            engine_cfg,
            synth_opts,
            engine,
        })
    }

    fn build_engine_with_dicts(
        engine_cfg: &::anda_tts::TtsConfig,
        voice: &str,
        user_dict_zh_path: Option<&Path>,
        user_dict_en_path: Option<&Path>,
    ) -> Result<::anda_tts::TtsEngine, BoxError> {
        let engine =
            ::anda_tts::TtsEngine::new(engine_cfg.clone()).map_err(|e| format!("anda_tts: {e}"))?;
        let voices = engine.voices();
        if !voices.is_empty() && !voices.iter().any(|v| v.name == voice) {
            let available: Vec<&str> = voices.iter().map(|v| v.name.as_str()).collect();
            return Err(format!(
                "anda_tts: unknown voice '{voice}' (available: {})",
                available.join(", ")
            )
            .into());
        }
        if let Some(path) = user_dict_zh_path {
            let tsv = std::fs::read_to_string(path).map_err(|e| {
                format!(
                    "anda_tts: failed to read `user_dict_zh_path` {}: {e}",
                    path.display()
                )
            })?;
            engine.set_user_dict_zh(&tsv).map_err(|e| {
                format!(
                    "anda_tts: invalid `user_dict_zh_path` {}: {e}",
                    path.display()
                )
            })?;
        }
        if let Some(path) = user_dict_en_path {
            let tsv = std::fs::read_to_string(path).map_err(|e| {
                format!(
                    "anda_tts: failed to read `user_dict_en_path` {}: {e}",
                    path.display()
                )
            })?;
            engine.set_user_dict_en(&tsv).map_err(|e| {
                format!(
                    "anda_tts: invalid `user_dict_en_path` {}: {e}",
                    path.display()
                )
            })?;
        }
        Ok(engine)
    }

    fn init_engine(
        slot: &OnceLock<Result<::anda_tts::TtsEngine, String>>,
        engine_cfg: &::anda_tts::TtsConfig,
    ) -> Result<::anda_tts::TtsEngine, BoxError> {
        match slot.get_or_init(|| {
            ::anda_tts::TtsEngine::new(engine_cfg.clone()).map_err(|e| format!("anda_tts: {e}"))
        }) {
            Ok(engine) => Ok(engine.clone()),
            Err(msg) => Err(msg.clone().into()),
        }
    }

    /// Prewarms frontends (`jieba`, CMUdict, and `mili-yomi-zh`) on a blocking
    /// pool thread while the foreground LLM request is generating its first tokens.
    fn warm(&self) {
        if self.engine.get().is_some() {
            return;
        }
        let slot = self.engine.clone();
        let cfg = self.engine_cfg.clone();
        drop(tokio::task::spawn_blocking(move || {
            let _ = Self::init_engine(&slot, &cfg);
        }));
    }
}

#[async_trait::async_trait]
impl TtsProvider for AndaTtsProvider {
    fn audio_format(&self) -> &'static str {
        "wav"
    }

    fn pcm_rate(&self) -> Option<u32> {
        Some(::anda_tts::SAMPLE_RATE)
    }

    async fn synthesize(&self, text: &str) -> Result<Vec<u8>, BoxError> {
        let slot = self.engine.clone();
        let cfg = self.engine_cfg.clone();
        let opts = self.synth_opts.clone();
        let input = text.to_owned();
        tokio::task::spawn_blocking(move || -> Result<Vec<u8>, BoxError> {
            let engine = Self::init_engine(&slot, &cfg)?;
            engine
                .synthesize_wav_with_options(&input, &opts)
                .map_err(|err| format!("anda_tts synthesis failed: {err}").into())
        })
        .await
        .map_err(|err| format!("anda_tts worker failed: {err}"))?
    }

    async fn play(&self, text: &str, audio: mpsc::Sender<Vec<u8>>) -> Result<(), BoxError> {
        if audio.is_closed() {
            return Err("Playback stopped".into());
        }
        let slot = self.engine.clone();
        let cfg = self.engine_cfg.clone();
        let opts = self.synth_opts.clone();
        let input = text.to_owned();
        tokio::task::spawn_blocking(move || -> Result<(), BoxError> {
            let engine = Self::init_engine(&slot, &cfg)?;
            if audio.is_closed() {
                return Err("Playback stopped".into());
            }
            match engine.stream_pcm_frames(&input, &opts, |frame| {
                audio
                    .blocking_send(frame)
                    .map_err(|_| ::anda_tts::TtsError::Cancelled)
            }) {
                Ok(_) => Ok(()),
                // Punctuation-only or symbol-only clauses in a segmented live
                // reply contain no phonemes; finish cleanly so neighboring
                // clauses continue uninterrupted.
                Err(::anda_tts::TtsError::EmptyInput) => Ok(()),
                Err(::anda_tts::TtsError::Cancelled) => Err("Playback stopped".into()),
                Err(err) => Err(format!("anda_tts playback failed: {err}").into()),
            }
        })
        .await
        .map_err(|err| format!("anda_tts worker failed: {err}"))?
    }

    async fn play_live(
        &self,
        text: mpsc::Receiver<SpeechEvent>,
        audio: mpsc::Sender<Vec<u8>>,
        limit: usize,
    ) -> Result<(), BoxError> {
        self.warm();
        play_live_pipelined(self, text, audio, limit).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn config_error(mutate: impl FnOnce(&mut config::AndaTtsConfig)) -> String {
        let mut cfg = config::AndaTtsConfig::default();
        mutate(&mut cfg);
        AndaTtsProvider::new(&cfg)
            .map(|_| ())
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn new_validates_bundled_voices_numeric_ranges_and_custom_paths() {
        for voice in ["suqing", "linxi", "luchuan", " suqing "] {
            let provider = AndaTtsProvider::new(&config::AndaTtsConfig {
                voice: voice.into(),
                ..Default::default()
            })
            .unwrap();
            assert_eq!(provider.audio_format(), "wav");
            assert_eq!(provider.pcm_rate(), Some(24_000));
            assert!(provider.supports_live());
            // Bundled default remains lazy at construction time.
            assert!(provider.engine.get().is_none());
        }

        assert!(config_error(|c| c.voice = " ".into()).contains("`voice` must not be empty"));
        assert!(config_error(|c| c.voice = "unknown".into()).contains("unknown bundled voice"));
        assert!(config_error(|c| c.speed = 0.4).contains("`speed`"));
        assert!(config_error(|c| c.speed = 2.5).contains("`speed`"));
        assert!(config_error(|c| c.volume = 0.0).contains("`volume`"));
        assert!(config_error(|c| c.volume = 2.5).contains("`volume`"));
        assert!(config_error(|c| c.pitch_semitones = -15.0).contains("`pitch_semitones`"));
        assert!(
            config_error(|c| c.user_dict_zh_path = Some(PathBuf::from("/nonexistent/dict.tsv")))
                .contains("user_dict_zh_path")
        );
    }

    #[tokio::test]
    async fn synthesize_produces_valid_24khz_bilingual_wav_and_rejects_empty_phonemes() {
        let provider = AndaTtsProvider::new(&config::AndaTtsConfig::default()).unwrap();

        let wav = provider
            .synthesize("你好，Anda v0.1 is ready!")
            .await
            .unwrap();
        assert!(
            wav.len() > 44 + 4800,
            "unexpectedly short wav: {}",
            wav.len()
        );
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        let sample_rate = u32::from_le_bytes(wav[24..28].try_into().unwrap());
        let channels = u16::from_le_bytes(wav[22..24].try_into().unwrap());
        let bits = u16::from_le_bytes(wav[34..36].try_into().unwrap());
        assert_eq!(sample_rate, 24_000);
        assert_eq!(channels, 1);
        assert_eq!(bits, 16);

        let err = provider.synthesize("……").await.unwrap_err().to_string();
        assert!(err.contains("anda_tts synthesis failed"), "got: {err}");
    }

    #[tokio::test]
    async fn play_streams_pcm_frames_under_backpressure_and_stops_on_cancel() {
        let provider = Arc::new(AndaTtsProvider::new(&config::AndaTtsConfig::default()).unwrap());

        // Bounded channel capacity = 2 exercises blocking_send backpressure on current_thread tokio::test.
        let (tx, mut rx) = mpsc::channel(2);
        let p = provider.clone();
        let play_task =
            tokio::spawn(async move { p.play("你好，欢迎使用本地语音。", tx).await });

        let first = rx.recv().await.expect("expected first PCM frame");
        // First frame at 24 kHz = 60 ms * 24000 * 2 = 2880 bytes.
        assert_eq!(first.len(), 2880);
        let mut total_bytes = first.len();
        while let Some(frame) = rx.recv().await {
            assert_eq!(frame.len() % 2, 0);
            assert!(frame.len() <= 5760);
            total_bytes += frame.len();
        }
        play_task.await.unwrap().unwrap();
        assert!(total_bytes > 2880);

        // Dropping the receiver after the first frame cancels synthesis cleanly.
        let (tx, mut rx) = mpsc::channel(1);
        let p = provider.clone();
        let cancel_task = tokio::spawn(async move {
            p.play("第一句很长的内容。第二句在取消之后不应该继续阻塞播放。", tx)
                .await
        });
        let _ = rx.recv().await.unwrap();
        drop(rx);
        let err = cancel_task.await.unwrap().unwrap_err().to_string();
        assert_eq!(err, "Playback stopped");
    }

    #[tokio::test]
    async fn play_live_ignores_punctuation_only_tail_clauses() {
        let provider = AndaTtsProvider::new(&config::AndaTtsConfig::default()).unwrap();
        let (text_tx, text_rx) = mpsc::channel(8);
        let (audio_tx, mut audio_rx) = mpsc::channel(16);

        let live_task =
            tokio::spawn(async move { provider.play_live(text_rx, audio_tx, 1000).await });
        text_tx.send(SpeechEvent::Start).await.unwrap();
        text_tx
            .send(SpeechEvent::Text("好的。".into()))
            .await
            .unwrap();
        text_tx.send(SpeechEvent::StepEnd).await.unwrap();
        text_tx.send(SpeechEvent::Text("……".into())).await.unwrap();
        text_tx.send(SpeechEvent::Finish).await.unwrap();

        let mut frames = 0usize;
        while let Some(frame) = audio_rx.recv().await {
            assert_eq!(frame.len() % 2, 0);
            frames += 1;
        }
        assert!(frames > 0);
        live_task.await.unwrap().unwrap();
    }
}
