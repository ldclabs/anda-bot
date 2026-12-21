//! Hands-free turns. Keeps one microphone stream open across turns to avoid
//! per-turn CoreAudio/WASAPI device open latency and audio profile glitches.
//! Uses embedded TEN VAD (`wasmi`) with graceful adaptive-energy fallback,
//! two-stage barge-in (soft ducking before hard cancellation), and ASR-assisted
//! dynamic semantic endpointing.
use super::*;
use std::collections::VecDeque;

const RATE: u32 = 16_000;
const FRAME: usize = 320; // 20 ms
/// TEN VAD speech-onset probability threshold (hysteresis high).
const TEN_VAD_ONSET_THRESHOLD: f32 = 0.50;
/// TEN VAD speech-continuation probability threshold (hysteresis low).
const TEN_VAD_KEEP_THRESHOLD: f32 = 0.35;
/// Floor RMS to avoid triggering neural VAD on near-digital silence / DC buzz.
const TEN_VAD_MIN_RMS: f32 = 0.0025;
/// Consecutive speech frames before soft-ducking playback and pre-opening ASR (40 ms).
const DUCK_ONSET_FRAMES: usize = 2;
/// Consecutive/sustained speech frames before hard-cancelling playback (160 ms).
const HARD_CANCEL_FRAMES: usize = 8;
/// Minimum speech frames required to accept an utterance (200 ms).
const MIN_VALID_VOICED_FRAMES: usize = 10;

pub(super) struct PersistentMic {
    _input: AudioInput,
    rx: mpsc::UnboundedReceiver<AudioInputEvent>,
    sample_rate: u32,
    channels: usize,
}

impl PersistentMic {
    pub(super) fn open() -> Result<Self, BoxError> {
        let (tx, rx) = mpsc::unbounded_channel();
        let input = open_default_input_stream(tx)?;
        let sample_rate = input.sample_rate;
        let channels = usize::from(input.channels);
        Ok(Self {
            _input: input,
            rx,
            sample_rate,
            channels,
        })
    }

    fn drain_stale(&mut self) {
        while self.rx.try_recv().is_ok() {}
    }
}

pub(super) struct PlaybackControl<'a> {
    pub cancel: &'a CancellationToken,
    pub gain: pcm::PlaybackGain,
}

pub(super) async fn listen(
    mic: &mut PersistentMic,
    playback: impl Future<Output = Result<(), BoxError>>,
    control: PlaybackControl<'_>,
    mut filter: echo::Filter,
    live: Option<&transcription::LiveAsr>,
    turn: u64,
    limit_secs: u64,
) -> Result<Option<Recording>, BoxError> {
    let PlaybackControl { cancel, gain } = control;
    mic.drain_stale();
    if let Some(live) = live {
        live.warm();
    }
    let mut ten_vad = match vad::TenVad::new(vad::TEN_VAD_HOP_SAMPLES, TEN_VAD_ONSET_THRESHOLD) {
        Ok(engine) => {
            log::debug!("TEN VAD initialized (version {})", engine.version());
            Some(engine)
        }
        Err(err) => {
            log::warn!("TEN VAD unavailable, falling back to energy gate: {err}");
            None
        }
    };
    let mut upload: Option<transcription::Utterance> = None;
    let mut partial_rx: Option<tokio::sync::watch::Receiver<String>> = None;
    let mut sent = 0;
    let mut caption = String::new();
    tokio::pin!(playback);
    let mut playing = true;
    let mut detector = Detector::new(limit_secs);
    let channels = mic.channels;
    let sample_rate = mic.sample_rate;
    let mut accumulator = 0.0;
    let mut count = 0;
    let mut phase = 0;
    let mut frame = Vec::with_capacity(FRAME);
    eprintln!("Listening (turn {turn}). Speak to interrupt playback.");
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let result: Result<_, BoxError> = 'listen: loop {
        let event = tokio::select! {
            _ = &mut ctrl_c => break Ok(None),
            result = &mut playback, if playing => {
                playing = false;
                if let Err(err) = result {
                    eprintln!("Voice playback failed: {err}");
                }
                continue;
            }
            changed = async {
                match partial_rx.as_mut() {
                    Some(rx) => rx.changed().await,
                    None => std::future::pending().await,
                }
            } => {
                if changed.is_ok()
                    && let Some(rx) = partial_rx.as_mut()
                {
                    let text = rx.borrow_and_update().clone();
                    if text != caption {
                        caption = text.chars().filter(|c| !c.is_control()).collect();
                        eprint!("\r\x1b[2K{caption}");
                        // Confirmed ASR words escalate ducked playback to hard cancel immediately.
                        if !caption.trim().is_empty() && detector.voiced >= 4 && !cancel.is_cancelled() {
                            cancel.cancel();
                        }
                    }
                } else {
                    partial_rx = None;
                }
                continue;
            }
            event = mic.rx.recv() => event,
        };
        let samples = match event {
            Some(AudioInputEvent::Samples(samples)) => samples,
            Some(AudioInputEvent::StreamError(err)) => break Err(err.into()),
            None => break Err("Voice input closed".into()),
        };
        // Downmix and average samples across rate boundaries. Keep fractional
        // phase across callbacks (notably for 44.1 kHz input).
        for source in samples.chunks_exact(channels) {
            accumulator += source.iter().sum::<f32>() / channels as f32;
            count += 1;
            phase += RATE;
            if phase < sample_rate {
                continue;
            }
            while phase >= sample_rate {
                phase -= sample_rate;
                frame.push(accumulator / count as f32);
                if frame.len() == FRAME {
                    filter.clean(&mut frame);
                    let vad_prob = ten_vad
                        .as_mut()
                        .and_then(|engine| engine.process_frame_f32(&frame).ok());
                    let step =
                        detector.push_with_context(&frame, vad_prob, &caption, cancel, &gain);
                    if let Some(live) = live {
                        // Start the ASR socket early at 40 ms (`loud >= 2`) so
                        // any handshake overlaps speech confirmation; drop it
                        // cleanly if the sound was only a brief noise.
                        if upload.is_none()
                            && sent == 0
                            && (detector.loud >= DUCK_ONSET_FRAMES
                                || detector.voiced >= MIN_VALID_VOICED_FRAMES)
                        {
                            let stream = live.start(None);
                            partial_rx = Some(stream.subscribe_partial());
                            upload = Some(stream);
                        } else if upload.is_some()
                            && sent == 0
                            && step.is_none()
                            && detector.voiced == 0
                            && detector.loud == 0
                        {
                            upload = None;
                            partial_rx = None;
                            if !caption.is_empty() {
                                caption.clear();
                                eprint!("\r\x1b[2K");
                            }
                        }
                        if detector.voiced >= MIN_VALID_VOICED_FRAMES || step.is_some() {
                            let data = match &step {
                                Some(samples) => samples.as_slice(),
                                None => {
                                    let end = detector.samples.len()
                                        - detector.silent.saturating_sub(5) * FRAME;
                                    &detector.samples.make_contiguous()[..end]
                                }
                            };
                            if sent == 0 && upload.is_none() {
                                let stream = live.start(None);
                                partial_rx = Some(stream.subscribe_partial());
                                upload = Some(stream);
                            }
                            if let Some(stream) = upload.as_mut()
                                && data.len() > sent
                                && (step.is_some() || data.len() - sent >= 5 * FRAME)
                            {
                                let slice = &data[sent..];
                                sent = data.len();
                                for chunk in slice.chunks(RATE as usize) {
                                    let bytes = chunk
                                        .iter()
                                        .flat_map(|v| ((*v * 32768.) as i16).to_le_bytes())
                                        .collect();
                                    match stream.append(bytes) {
                                        Ok(text) if text != caption => {
                                            caption =
                                                text.chars().filter(|c| !c.is_control()).collect();
                                            eprint!("\r\x1b[2K{caption}");
                                        }
                                        Err(_) => {
                                            upload = None;
                                            partial_rx = None;
                                            break;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                    if let Some(speech) = step {
                        break 'listen Ok(Some(speech));
                    }
                    frame.clear();
                }
            }
            accumulator = 0.0;
            count = 0;
        }
    };
    if playing {
        cancel.cancel();
        let _ = playback.await;
    }
    if !caption.is_empty() {
        eprint!("\r\x1b[2K");
    }
    let Some(speech) = result? else {
        return Ok(None);
    };
    if let Some(upload) = upload {
        tokio::select! {
            _ = &mut ctrl_c => return Ok(None),
            result = upload.commit() => if let Ok(text) = result {
                return Ok(Some(Recording::Text(text)));
            }
        }
    }
    Ok(Some(Recording::Wav(Box::new(audio_resource_from_bytes(
        encode_wav_from_f32(&speech, RATE, 1),
        format!("anda_voice_{}.wav", Xid::new()),
        None,
    )))))
}

/// Computes trailing silence frames (20 ms each) dynamically from live ASR text
/// so complete sentences commit quickly (~300 ms) while trailing hesitations or
/// open clauses get patient breathing room (~900 ms).
pub(super) fn endpoint_silence_frames(caption: &str) -> usize {
    let trimmed = caption.trim();
    if trimmed.is_empty() {
        return 25; // 500 ms neutral fallback when no live transcript yet
    }
    if trimmed.ends_with("...") || trimmed.ends_with('…') {
        return 45; // 900 ms hesitation ellipsis
    }
    let Some(last) = trimmed.chars().last() else {
        return 25;
    };
    if matches!(last, '。' | '！' | '？' | '.' | '!' | '?') {
        return 15; // 300 ms crisp turn end
    }
    if matches!(
        last,
        '，' | '、' | ',' | ';' | '；' | ':' | '：' | '—' | '-'
    ) {
        return 45; // 900 ms mid-sentence pause
    }
    const ZH_HESITATIONS: &[&str] = &[
        "嗯", "啊", "呃", "那个", "就是", "然后", "但是", "不过", "因为", "所以", "或者", "如果",
        "而且", "那么", "比如",
    ];
    if ZH_HESITATIONS
        .iter()
        .any(|suffix| trimmed.ends_with(suffix))
    {
        return 45;
    }
    if let Some(word) = trimmed.split_whitespace().last() {
        let lower = word
            .trim_matches(|c: char| !c.is_alphabetic())
            .to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "um" | "uh"
                | "er"
                | "ah"
                | "and"
                | "but"
                | "so"
                | "or"
                | "because"
                | "if"
                | "that"
                | "well"
                | "like"
                | "then"
        ) {
            return 45;
        }
    }
    26 // 520 ms neutral interim speech
}

struct Detector {
    samples: VecDeque<f32>,
    limit: usize,
    noise: f32,
    loud: usize,
    voiced: usize,
    silent: usize,
    ducked: bool,
}

impl Detector {
    fn new(seconds: u64) -> Self {
        Self {
            samples: VecDeque::new(),
            limit: seconds as usize * RATE as usize,
            noise: 0.003,
            loud: 0,
            voiced: 0,
            silent: 0,
            ducked: false,
        }
    }

    #[cfg(test)]
    fn push(&mut self, frame: &[f32], playback: &CancellationToken) -> Option<Vec<f32>> {
        let gain = pcm::PlaybackGain::new();
        self.push_with_context(frame, None, "", playback, &gain)
    }

    fn push_with_context(
        &mut self,
        frame: &[f32],
        vad_prob: Option<f32>,
        caption: &str,
        playback: &CancellationToken,
        gain: &pcm::PlaybackGain,
    ) -> Option<Vec<f32>> {
        let rms = (frame.iter().map(|x| x * x).sum::<f32>() / FRAME as f32).sqrt();
        let speech = match vad_prob {
            Some(prob) => {
                let threshold = if self.voiced > 0 {
                    TEN_VAD_KEEP_THRESHOLD
                } else {
                    TEN_VAD_ONSET_THRESHOLD
                };
                prob >= threshold && rms >= TEN_VAD_MIN_RMS
            }
            None => rms >= (self.noise * 3.0).max(0.012),
        };
        self.samples.extend(frame);
        if self.voiced == 0 {
            // Keep 300 ms before the four frames that confirmed speech.
            if self.samples.len() > 19 * FRAME {
                self.samples.drain(..FRAME);
            }
            if !speech {
                self.loud = 0;
                self.noise += (rms - self.noise) * 0.04;
                if self.ducked {
                    self.ducked = false;
                    gain.unduck();
                }
                return None;
            }
            self.loud += 1;
            if self.loud >= DUCK_ONSET_FRAMES && !self.ducked {
                self.ducked = true;
                gain.duck();
            }
            if self.loud < 4 {
                return None;
            }
            self.voiced = self.loud;
        } else if speech {
            self.voiced += 1;
            self.silent = 0;
        } else {
            self.silent += 1;
        }

        // Stage 2 barge-in: hard-cancel playback once sustained speech (160 ms)
        // or a non-empty interim ASR caption confirms genuine user speech.
        if (self.voiced >= HARD_CANCEL_FRAMES || (self.voiced >= 4 && !caption.trim().is_empty()))
            && !playback.is_cancelled()
        {
            playback.cancel();
        }

        let silence_target = endpoint_silence_frames(caption);
        if self.silent < silence_target && self.samples.len() < self.limit {
            return None;
        }
        let valid = self.voiced >= MIN_VALID_VOICED_FRAMES;
        self.samples
            .truncate(self.samples.len() - self.silent.saturating_sub(5) * FRAME);
        let samples = std::mem::take(&mut self.samples);
        self.loud = 0;
        self.silent = 0;
        self.voiced = 0;
        if !valid && self.ducked {
            self.ducked = false;
            gain.unduck();
        } else if valid {
            self.ducked = false;
        }
        valid.then(|| samples.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speech_ducks_then_cancels_playback_and_ends_after_a_pause() {
        let cancel = CancellationToken::new();
        let gain = pcm::PlaybackGain::new();
        let mut detector = Detector::new(120);
        for _ in 0..200 {
            assert!(
                detector
                    .push_with_context(&[0.001; FRAME], None, "", &cancel, &gain)
                    .is_none()
            );
        }
        assert_eq!(gain.target(), 1.0);
        for n in 1..=12 {
            assert!(
                detector
                    .push_with_context(&[0.1; FRAME], None, "", &cancel, &gain)
                    .is_none()
            );
            assert_eq!(gain.target() < 1.0, n >= 2);
            assert_eq!(cancel.is_cancelled(), n >= HARD_CANCEL_FRAMES);
        }
        for _ in 0..24 {
            assert!(
                detector
                    .push_with_context(&[0.0; FRAME], None, "", &cancel, &gain)
                    .is_none()
            );
        }
        let samples = detector
            .push_with_context(&[0.0; FRAME], None, "", &cancel, &gain)
            .unwrap();
        assert_eq!(samples.len(), (15 + 12 + 5) * FRAME);
        assert_eq!(samples[15 * FRAME], 0.1);
    }

    #[test]
    fn brief_cough_ducks_and_unducks_without_cancelling_playback() {
        let cancel = CancellationToken::new();
        let gain = pcm::PlaybackGain::new();
        let mut detector = Detector::new(120);
        // 3 frames (60 ms) of transient sound triggers soft ducking, not hard cancel.
        for _ in 0..3 {
            assert!(
                detector
                    .push_with_context(&[0.1; FRAME], Some(0.8), "", &cancel, &gain)
                    .is_none()
            );
        }
        assert!(gain.target() < 0.5);
        assert!(!cancel.is_cancelled());
        // Silence immediately restores full volume.
        assert!(
            detector
                .push_with_context(&[0.001; FRAME], Some(0.05), "", &cancel, &gain)
                .is_none()
        );
        assert_eq!(gain.target(), 1.0);
        assert!(!cancel.is_cancelled());
    }

    #[test]
    fn semantic_endpointing_adapts_silence_budget_to_caption() {
        assert_eq!(endpoint_silence_frames(""), 25);
        assert_eq!(endpoint_silence_frames("帮我查一下今天的天气。"), 15);
        assert_eq!(endpoint_silence_frames("Stop!"), 15);
        assert_eq!(endpoint_silence_frames("帮我查一下，"), 45);
        assert_eq!(endpoint_silence_frames("我想说那个"), 45);
        assert_eq!(endpoint_silence_frames("I think um"), 45);
        assert_eq!(endpoint_silence_frames("Wait..."), 45);
        assert_eq!(endpoint_silence_frames("今天天气怎么样"), 26);

        // Verify a complete sentence ends in 15 frames (300 ms) instead of 25 (500 ms).
        let cancel = CancellationToken::new();
        let gain = pcm::PlaybackGain::new();
        let mut detector = Detector::new(120);
        for _ in 0..10 {
            assert!(
                detector
                    .push_with_context(&[0.05; FRAME], Some(0.9), "好的。", &cancel, &gain)
                    .is_none()
            );
        }
        for _ in 0..14 {
            assert!(
                detector
                    .push_with_context(&[0.001; FRAME], Some(0.1), "好的。", &cancel, &gain)
                    .is_none()
            );
        }
        assert!(
            detector
                .push_with_context(&[0.001; FRAME], Some(0.1), "好的。", &cancel, &gain)
                .is_some()
        );
    }

    #[test]
    fn ignores_short_noises_and_caps_unbroken_speech() {
        let cancel = CancellationToken::new();
        let mut detector = Detector::new(1);
        for level in [0.1; 6].into_iter().chain([0.0; 30]) {
            assert!(detector.push(&[level; FRAME], &cancel).is_none());
        }
        let samples = (0..50)
            .find_map(|_| detector.push(&[0.1; FRAME], &cancel))
            .unwrap();
        assert_eq!(samples.len(), RATE as usize);
    }
}
