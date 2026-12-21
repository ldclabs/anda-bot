//! Residual echo suppression for native PCM playback. The output callback
//! taps samples actually rendered, including underruns and ducking gain, without
//! waiting on input or network I/O. A lag-aligned multi-tap NLMS filter removes
//! direct and early-reflection speaker leakage while double-talk protection
//! keeps local barge-in speech intact.
use tokio::sync::mpsc;

const FRAME: usize = 320;
const HISTORY: usize = 16;
const TAPS: usize = 32;
const PRE_TAPS: usize = 8;
const NLMS_STEP: f32 = 0.35;
const NLMS_REG: f32 = 1e-3;

#[derive(Clone)]
pub(super) struct Reference {
    tx: mpsc::Sender<[f32; FRAME]>,
    frame: [f32; FRAME],
    index: usize,
    phase: u32,
}

pub(super) struct Filter {
    rx: mpsc::Receiver<[f32; FRAME]>,
    history: Vec<f32>,
    age: usize,
    weights: [f32; TAPS],
    /// Acoustic delay measured backwards from the end of `history`
    /// (`history.len() - FRAME - lag`), invariant across ring fill-up and drain.
    last_delay: Option<usize>,
    converged: bool,
}

pub(super) fn channel() -> (Reference, Filter) {
    let (tx, rx) = mpsc::channel(HISTORY);
    (
        Reference {
            tx,
            frame: [0.; FRAME],
            index: 0,
            phase: 0,
        },
        Filter {
            rx,
            history: Vec::with_capacity(FRAME * HISTORY),
            age: 0,
            weights: [0.; TAPS],
            last_delay: None,
            converged: false,
        },
    )
}

impl Reference {
    pub fn push(&mut self, value: f32, device_rate: u32) {
        self.phase += 16_000;
        while self.phase >= device_rate {
            self.phase -= device_rate;
            self.frame[self.index] = value;
            self.index += 1;
            if self.index == FRAME {
                let _ = self.tx.try_send(self.frame);
                self.index = 0;
            }
        }
    }
}

impl Filter {
    pub fn clean(&mut self, input: &mut [f32]) {
        self.age += 1;
        while let Ok(frame) = self.rx.try_recv() {
            self.age = 0;
            if self.history.len() >= FRAME * HISTORY {
                self.history.drain(..FRAME);
            }
            self.history.extend_from_slice(&frame);
        }
        if self.age > HISTORY || self.history.len() < FRAME {
            self.reset_filter();
            return;
        }
        let mic_energy: f32 = input.iter().map(|x| x * x).sum();
        if mic_energy < 0.008f32.powi(2) * FRAME as f32 {
            return;
        }
        let max_lag = self.history.len() - FRAME;

        // Search the ~320 ms delay window cheaply for the strongest alignment.
        let mut best_score = 0.0f32;
        let mut best_lag = None;
        for lag in 0..=max_lag {
            let window = &self.history[lag..lag + FRAME];
            let (mut dot, mut power) = (0.0f32, 1e-6f32);
            for i in (0..FRAME).step_by(8) {
                dot += window[i] * input[i];
                power += window[i] * window[i];
            }
            let score = dot * dot / power;
            if score > best_score {
                best_score = score;
                best_lag = Some(lag);
            }
        }
        let Some(mut lag) = best_lag else { return };

        // Verify correlation at full resolution at the candidate lag.
        let (dot, ref_power) = full_correlation(input, &self.history[lag..lag + FRAME]);
        let corr_ratio = dot * dot / (mic_energy * ref_power);

        // If our converged filter already tracks a nearby delay and double-talk is
        // happening (lowering raw frame correlation), stay locked to that delay
        // rather than jumping onto a random noise peak.
        let echo_dominated = corr_ratio >= 0.45;
        let prev_lag = self.last_delay.and_then(|delay| max_lag.checked_sub(delay));
        if let Some(prev) = prev_lag {
            let drift = lag.abs_diff(prev);
            if !echo_dominated && self.converged {
                lag = prev;
            } else if drift <= PRE_TAPS {
                // Keep small sub-filter shifts inside the FIR tap window without
                // resetting converged weights.
                lag = prev;
            } else if echo_dominated {
                self.reset_filter();
                self.last_delay = Some(max_lag - lag);
            } else {
                return;
            }
        } else if echo_dominated {
            self.last_delay = Some(max_lag - lag);
        } else {
            return;
        }

        // Fast first-frame scalar seed when starting cold on a pure-echo frame
        // so the very first echo frame is cancelled immediately instead of
        // waiting several frames for NLMS warm-up.
        if !self.converged && echo_dominated {
            let gain = (dot / ref_power).clamp(-2.0, 2.0);
            self.weights[PRE_TAPS] = gain;
            self.converged = true;
        }

        // Double-talk check: adapt only when reference explains a meaningful
        // share of mic energy (no loud uncorrelated near-end speech).
        let ref_energy_at_lag: f32 = self.history[lag..lag + FRAME]
            .iter()
            .map(|y| y * y)
            .sum::<f32>()
            .max(1e-6);
        let adapt = echo_dominated && mic_energy <= ref_energy_at_lag * 6.0;

        let mut cleaned = [0.0f32; FRAME];
        let mut err_energy = 0.0f32;
        let mut weights = self.weights;
        for i in 0..FRAME {
            let center = lag + i + PRE_TAPS;
            let mut pred = 0.0f32;
            let mut tap_power = NLMS_REG;
            for (k, &w) in weights.iter().enumerate() {
                let idx = center.checked_sub(k);
                let r = idx
                    .and_then(|j| self.history.get(j).copied())
                    .unwrap_or(0.0);
                pred += w * r;
                tap_power += r * r;
            }
            let err = input[i] - pred;
            cleaned[i] = err;
            err_energy += err * err;
            if adapt {
                let mu = NLMS_STEP / tap_power;
                for (k, w) in weights.iter_mut().enumerate() {
                    let idx = center.checked_sub(k);
                    let r = idx
                        .and_then(|j| self.history.get(j).copied())
                        .unwrap_or(0.0);
                    *w = (*w + mu * err * r).clamp(-2.0, 2.0);
                }
            }
        }

        // Never let a diverging filter make the mic signal louder than input.
        if err_energy < mic_energy {
            input.copy_from_slice(&cleaned);
            if adapt {
                self.weights = weights;
            }
        } else if !adapt {
            // Double-talk with misaligned stale taps: reset so we re-lock cleanly.
            self.reset_filter();
        }
    }

    fn reset_filter(&mut self) {
        self.weights = [0.0; TAPS];
        self.last_delay = None;
        self.converged = false;
    }
}

fn full_correlation(input: &[f32], reference: &[f32]) -> (f32, f32) {
    let (mut dot, mut power) = (0.0f32, 1e-6f32);
    for (x, y) in input.iter().zip(reference) {
        dot += x * y;
        power += y * y;
    }
    (dot, power)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_echo_is_removed_but_local_speech_survives() {
        let (mut reference, mut filter) = channel();
        let audio: Vec<_> = (0..960)
            .map(|i| ((i * i) as f32 * 0.17).sin() * 0.5)
            .collect();
        for &x in &audio {
            reference.push(x, 16_000);
        }
        let mut echo: Vec<_> = audio[107..427].iter().map(|x| x * 0.4).collect();
        filter.clean(&mut echo);
        assert!(echo.iter().all(|x| x.abs() < 0.01));
        let mut mixed: Vec<_> = audio[107..427].iter().map(|x| x * 0.4 + 0.04).collect();
        filter.clean(&mut mixed);
        assert!(mixed.iter().sum::<f32>() / 320. > 0.03);
    }

    #[test]
    fn multi_tap_reverberant_echo_converges_and_preserves_double_talk() {
        let (mut reference, mut filter) = channel();
        let total = FRAME * 10;
        let audio: Vec<f32> = (0..total)
            .map(|i| {
                let x = i as f32;
                (x * 0.11).sin() * 0.35 + ((x * x) * 0.031).cos() * 0.25
            })
            .collect();
        let delay = 80usize;
        let reverb = |n: usize| -> f32 {
            let tap = |off: usize| -> f32 {
                n.checked_sub(delay + off)
                    .and_then(|j| audio.get(j).copied())
                    .unwrap_or(0.0)
            };
            0.45 * tap(0) - 0.22 * tap(3) + 0.14 * tap(7) - 0.08 * tap(12)
        };

        let mut last_in_energy = 0.0f32;
        let mut last_out_energy = 0.0f32;
        for frame_idx in 0..8 {
            let start = frame_idx * FRAME;
            for &s in &audio[start..start + FRAME] {
                reference.push(s, 16_000);
            }
            if frame_idx < 1 {
                continue;
            }
            let mut mic: Vec<f32> = (start..start + FRAME).map(reverb).collect();
            last_in_energy = mic.iter().map(|x| x * x).sum();
            filter.clean(&mut mic);
            last_out_energy = mic.iter().map(|x| x * x).sum();
        }
        assert!(
            last_out_energy < last_in_energy * 0.05,
            "expected >13 dB multi-tap echo cancellation, in={last_in_energy}, out={last_out_energy}"
        );

        // Now inject local double-talk over the same reverberant echo.
        let start = 8 * FRAME;
        for &s in &audio[start..start + FRAME] {
            reference.push(s, 16_000);
        }
        let near_end: Vec<f32> = (0..FRAME).map(|i| (i as f32 * 0.09).sin() * 0.25).collect();
        let mut mixed: Vec<f32> = (0..FRAME)
            .map(|i| reverb(start + i) + near_end[i])
            .collect();
        filter.clean(&mut mixed);
        // Cleaned signal should correlate strongly with the near-end speech.
        let (dot, near_pow) = full_correlation(&mixed, &near_end);
        let out_pow: f32 = mixed.iter().map(|x| x * x).sum::<f32>().max(1e-6);
        let similarity = dot * dot / (near_pow * out_pow);
        assert!(
            similarity > 0.85,
            "expected local double-talk preservation > 0.85, got {similarity}"
        );
    }
}
