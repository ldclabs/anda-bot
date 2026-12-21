//! One output stream per reply, including all prefetched segments. The
//! device callback never waits for the network and fills underruns with silence.
use super::*;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};

const DUCKED_GAIN: f32 = 0.15;
const DUCK_ATTACK_SECS: f32 = 0.030;
const DUCK_RELEASE_SECS: f32 = 0.080;

/// Lock-free gain target shared between the microphone detector and the audio
/// output callback for smooth two-stage barge-in ducking.
#[derive(Clone)]
pub(super) struct PlaybackGain {
    target: Arc<AtomicU32>,
}

impl PlaybackGain {
    pub(super) fn new() -> Self {
        Self {
            target: Arc::new(AtomicU32::new(1.0f32.to_bits())),
        }
    }

    pub(super) fn duck(&self) {
        self.target.store(DUCKED_GAIN.to_bits(), Ordering::Relaxed);
    }

    pub(super) fn unduck(&self) {
        self.target.store(1.0f32.to_bits(), Ordering::Relaxed);
    }

    pub(super) fn target(&self) -> f32 {
        f32::from_bits(self.target.load(Ordering::Relaxed)).clamp(0.0, 1.0)
    }
}

pub(super) struct Output {
    stream: cpal::Stream,
    tx: mpsc::Sender<Vec<u8>>,
    events: mpsc::UnboundedReceiver<Result<Duration, cpal::Error>>,
}

impl Output {
    pub(super) fn open(
        rate: u32,
        reference: Option<echo::Reference>,
        gain: Option<PlaybackGain>,
    ) -> Result<Self, BoxError> {
        let device = cpal::default_host()
            .default_output_device()
            .ok_or("No default audio output")?;
        let config = device.default_output_config()?;
        let format = config.sample_format();
        let config = config.into();
        match format {
            cpal::SampleFormat::F32 => Self::build::<f32>(device, config, rate, reference, gain),
            cpal::SampleFormat::I16 => Self::build::<i16>(device, config, rate, reference, gain),
            cpal::SampleFormat::U16 => Self::build::<u16>(device, config, rate, reference, gain),
            cpal::SampleFormat::I32 => Self::build::<i32>(device, config, rate, reference, gain),
            _ => Err(format!("Unsupported PCM output format: {format:?}").into()),
        }
    }

    fn build<T: cpal::SizedSample + cpal::FromSample<f32> + Copy>(
        device: cpal::Device,
        config: cpal::StreamConfig,
        rate: u32,
        mut reference: Option<echo::Reference>,
        gain: Option<PlaybackGain>,
    ) -> Result<Self, BoxError> {
        let channels = usize::from(config.channels);
        let device_rate = config.sample_rate;
        let (tx, rx) = mpsc::channel(12);
        let mut samples = Samples::new(rx, rate, device_rate);
        let (done, events) = mpsc::unbounded_channel();
        let errors = done.clone();
        let mut finished = false;
        let mut current_gain = gain.as_ref().map_or(1.0, PlaybackGain::target);
        let attack_step = 1.0 / (device_rate as f32 * DUCK_ATTACK_SECS).max(1.0);
        let release_step = 1.0 / (device_rate as f32 * DUCK_RELEASE_SECS).max(1.0);
        let stream = device.build_output_stream(
            config,
            move |output: &mut [T], info: &cpal::OutputCallbackInfo| {
                let target_gain = gain.as_ref().map_or(1.0, PlaybackGain::target);
                for frame in output.chunks_exact_mut(channels) {
                    current_gain = slew_gain(current_gain, target_gain, attack_step, release_step);
                    let value = samples.next() * current_gain;
                    if let Some(reference) = &mut reference {
                        reference.push(value, device_rate);
                    }
                    frame.fill(T::from_sample(value));
                }
                if !finished && samples.ended {
                    finished = true;
                    let stamp = info.timestamp();
                    let buffer = Duration::from_secs_f64(
                        (output.len() / channels) as f64 / device_rate as f64,
                    );
                    let _ = done.send(Ok(stamp.playback.duration_since(stamp.callback) + buffer));
                }
            },
            move |err| {
                let _ = errors.send(Err(err));
            },
            None,
        )?;
        stream.play()?;
        Ok(Self { stream, tx, events })
    }

    pub(super) async fn play(
        self,
        tts: &tts::TtsManager,
        chunks: &[String],
        cancel: &CancellationToken,
    ) -> Result<(), BoxError> {
        let tx = self.sender();
        // Run chunk `i+1` concurrently while chunk `i` streams to the device so
        // short opening phrases transition seamlessly without an HTTP gap.
        let produce = async move {
            type PlayFuture<'a> =
                std::pin::Pin<Box<dyn Future<Output = Result<(), BoxError>> + Send + 'a>>;
            struct PrefetchedChunk<'a> {
                fut: PlayFuture<'a>,
                rx: mpsc::Receiver<Vec<u8>>,
                done: bool,
                err: Option<BoxError>,
            }

            let mut iter = chunks.iter();
            let Some(first) = iter.next() else {
                return Ok::<_, BoxError>(());
            };
            let (first_tx, first_rx) = mpsc::channel(8);
            let mut active_fut: PlayFuture<'_> = Box::pin(tts.play(first, first_tx));
            let mut active_rx = first_rx;
            let mut active_done = false;
            let mut next: Option<PrefetchedChunk<'_>> = None;

            loop {
                if next.is_none()
                    && let Some(chunk) = iter.next()
                {
                    let (ntx, nrx) = mpsc::channel(16);
                    next = Some(PrefetchedChunk {
                        fut: Box::pin(tts.play(chunk, ntx)),
                        rx: nrx,
                        done: false,
                        err: None,
                    });
                }

                let next_pollable = next.as_ref().is_some_and(|slot| !slot.done);
                tokio::select! {
                    res = &mut active_fut, if !active_done => {
                        active_done = true;
                        res?;
                    }
                    frame = active_rx.recv() => match frame {
                        Some(bytes) => {
                            tx.send(bytes).await.map_err(|_| "Playback stopped")?;
                        }
                        None => {
                            if !active_done {
                                active_fut.await?;
                            }
                            match next.take() {
                                Some(slot) => {
                                    if let Some(err) = slot.err {
                                        return Err(err);
                                    }
                                    active_fut = slot.fut;
                                    active_rx = slot.rx;
                                    active_done = slot.done;
                                }
                                None => return Ok(()),
                            }
                        }
                    },
                    res = async { next.as_mut().unwrap().fut.as_mut().await }, if next_pollable => {
                        let slot = next.as_mut().unwrap();
                        slot.done = true;
                        if let Err(err) = res {
                            slot.err = Some(err);
                        }
                    }
                }
            }
        };
        self.play_stream(produce, cancel).await
    }

    pub(super) fn sender(&self) -> mpsc::Sender<Vec<u8>> {
        self.tx.clone()
    }

    pub(super) async fn play_stream(
        self,
        produce: impl Future<Output = Result<(), BoxError>>,
        cancel: &CancellationToken,
    ) -> Result<(), BoxError> {
        let Self {
            stream: _stream,
            tx,
            mut events,
        } = self;
        drop(tx);
        let drain = async {
            let latency = events.recv().await.ok_or("Voice output closed")??;
            tokio::time::sleep(latency).await;
            Ok::<_, BoxError>(())
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Ok(()),
            result = async { tokio::try_join!(produce, drain) } => result.map(|_| ()),
        }
    }
}

fn slew_gain(current: f32, target: f32, attack_step: f32, release_step: f32) -> f32 {
    if current > target {
        (current - attack_step).max(target)
    } else if current < target {
        (current + release_step).min(target)
    } else {
        target
    }
}

struct Samples {
    rx: mpsc::Receiver<Vec<u8>>,
    bytes: Vec<u8>,
    position: usize,
    source_rate: u32,
    rate: u32,
    phase: u32,
    ended: bool,
}

impl Samples {
    fn new(rx: mpsc::Receiver<Vec<u8>>, source_rate: u32, rate: u32) -> Self {
        Self {
            rx,
            bytes: vec![],
            position: 0,
            source_rate,
            rate,
            phase: 0,
            ended: false,
        }
    }

    fn next(&mut self) -> f32 {
        if self.ended {
            return 0.0;
        }
        while self.position >= self.bytes.len() {
            match self.rx.try_recv() {
                Ok(bytes) => {
                    self.position -= self.bytes.len();
                    self.bytes = bytes;
                }
                Err(mpsc::error::TryRecvError::Empty) => return 0.0,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    self.ended = true;
                    return 0.0;
                }
            }
        }
        let decode =
            |pos| i16::from_le_bytes([self.bytes[pos], self.bytes[pos + 1]]) as f32 / 32768.0;
        let a = decode(self.position);
        let b = if self.position + 3 < self.bytes.len() {
            decode(self.position + 2)
        } else {
            a
        };
        let value = a + (b - a) * self.phase as f32 / self.rate as f32;
        self.phase += self.source_rate;
        self.position += 2 * (self.phase / self.rate) as usize;
        self.phase %= self.rate;
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_clock_across_underruns_and_segment_boundaries() {
        let (tx, rx) = mpsc::channel(2);
        let mut samples = Samples::new(rx, 24_000, 48_000);
        assert_eq!(samples.next(), 0.0);
        assert!(!samples.ended);
        tx.try_send(vec![0, 0, 0, 64]).unwrap();
        tx.try_send(vec![0, 128]).unwrap();
        drop(tx);
        let values: Vec<_> = (0..7).map(|_| samples.next()).collect();
        assert_eq!(values, [0.0, 0.25, 0.5, 0.5, -1.0, -1.0, 0.0]);
        assert!(samples.ended);
    }

    #[test]
    fn playback_gain_ducks_and_releases_smoothly() {
        let gain = PlaybackGain::new();
        assert_eq!(gain.target(), 1.0);
        gain.duck();
        assert!((gain.target() - DUCKED_GAIN).abs() < 1e-6);
        let mut cur = 1.0;
        for _ in 0..500 {
            cur = slew_gain(cur, gain.target(), 1.0 / 480.0, 1.0 / 1280.0);
        }
        assert!((cur - DUCKED_GAIN).abs() < 1e-5);
        gain.unduck();
        for _ in 0..1300 {
            cur = slew_gain(cur, gain.target(), 1.0 / 480.0, 1.0 / 1280.0);
        }
        assert!((cur - 1.0).abs() < 1e-5);
    }
}
