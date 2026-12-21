//! Hands-free turns. The microphone is open only while listening or playing.
use super::*;
use std::collections::VecDeque;

const RATE: u32 = 16_000;
const FRAME: usize = 320; // 20 ms

pub(super) async fn listen(
    playback: impl Future<Output = Result<(), BoxError>>,
    cancel: &CancellationToken,
    mut filter: echo::Filter,
    live: Option<&transcription::LiveAsr>,
    turn: u64,
    limit_secs: u64,
) -> Result<Option<Recording>, BoxError> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let input = open_default_input_stream(tx)?;
    let mut upload = None;
    let mut sent = 0;
    let mut caption = String::new();
    tokio::pin!(playback);
    let mut playing = true;
    let mut detector = Detector::new(limit_secs);
    let channels = usize::from(input.channels);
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
            event = rx.recv() => event,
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
            if phase < input.sample_rate {
                continue;
            }
            while phase >= input.sample_rate {
                phase -= input.sample_rate;
                frame.push(accumulator / count as f32);
                if frame.len() == FRAME {
                    filter.clean(&mut frame);
                    let speech = detector.push(&frame, cancel);
                    if let Some(live) = live
                        && (detector.voiced >= 10 || speech.is_some())
                    {
                        let data = match &speech {
                            Some(samples) => samples.as_slice(),
                            None => {
                                let end = detector.samples.len()
                                    - detector.silent.saturating_sub(5) * FRAME;
                                &detector.samples.make_contiguous()[..end]
                            }
                        };
                        if sent == 0 {
                            upload = Some(live.start(None));
                        }
                        if let Some(stream) = upload.as_mut()
                            && data.len() > sent
                            && (speech.is_some() || data.len() - sent >= 5 * FRAME)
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
                                        break;
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    if let Some(speech) = speech {
                        break 'listen Ok(Some(speech));
                    }
                    frame.clear();
                }
            }
            accumulator = 0.0;
            count = 0;
        }
    };
    drop(input);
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

struct Detector {
    samples: VecDeque<f32>,
    limit: usize,
    noise: f32,
    loud: usize,
    voiced: usize,
    silent: usize,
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
        }
    }

    fn push(&mut self, frame: &[f32], playback: &CancellationToken) -> Option<Vec<f32>> {
        let rms = (frame.iter().map(|x| x * x).sum::<f32>() / FRAME as f32).sqrt();
        let speech = rms >= (self.noise * 3.0).max(0.012);
        self.samples.extend(frame);
        if self.voiced == 0 {
            // Keep 300 ms before the four frames that confirmed speech.
            if self.samples.len() > 19 * FRAME {
                self.samples.drain(..FRAME);
            }
            if !speech {
                self.loud = 0;
                self.noise += (rms - self.noise) * 0.04;
                return None;
            }
            self.loud += 1;
            if self.loud < 4 {
                return None;
            }
            self.voiced = self.loud;
            playback.cancel();
        } else if speech {
            self.voiced += 1;
            self.silent = 0;
        } else {
            self.silent += 1;
        }
        if self.silent < 25 && self.samples.len() < self.limit {
            return None;
        }
        let valid = self.voiced >= 10;
        self.samples
            .truncate(self.samples.len() - self.silent.saturating_sub(5) * FRAME);
        let samples = std::mem::take(&mut self.samples);
        self.loud = 0;
        self.silent = 0;
        self.voiced = 0;
        valid.then(|| samples.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speech_cancels_playback_and_ends_after_a_pause() {
        let cancel = CancellationToken::new();
        let mut detector = Detector::new(120);
        for _ in 0..200 {
            assert!(detector.push(&[0.001; FRAME], &cancel).is_none());
        }
        for n in 1..=12 {
            assert!(detector.push(&[0.1; FRAME], &cancel).is_none());
            assert_eq!(cancel.is_cancelled(), n >= 4);
        }
        for _ in 0..24 {
            assert!(detector.push(&[0.0; FRAME], &cancel).is_none());
        }
        let samples = detector.push(&[0.0; FRAME], &cancel).unwrap();
        assert_eq!(samples.len(), (15 + 12 + 5) * FRAME);
        assert_eq!(samples[15 * FRAME], 0.1);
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
