//! Residual echo suppression for native PCM playback. The output callback
//! taps samples actually rendered, including underruns, without waiting on
//! input or network I/O. Only a correlated component is removed from input.
use tokio::sync::mpsc;
const FRAME: usize = 320;
const HISTORY: usize = 15;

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
        if self.age > HISTORY
            || self.history.is_empty()
            || input.iter().map(|x| x * x).sum::<f32>() < 0.008f32.powi(2) * FRAME as f32
        {
            return;
        }
        // Search a 300 ms delay window cheaply, then verify on the full frame.
        let mut best = 0.;
        let mut reference = None;
        for window in self.history.windows(FRAME) {
            let (mut dot, mut power) = (0., 1e-6);
            for i in (0..FRAME).step_by(8) {
                dot += window[i] * input[i];
                power += window[i] * window[i];
            }
            if dot * dot / power > best {
                best = dot * dot / power;
                reference = Some(window);
            }
        }
        let Some(reference) = reference else { return };
        let (mut dot, mut power, mut mic) = (0., 1e-6, 0.);
        for (x, y) in input.iter().zip(reference) {
            dot += x * y;
            power += y * y;
            mic += x * x;
        }
        if dot * dot >= 0.6 * mic * power {
            let gain = (dot / power).clamp(-2., 2.);
            for (x, y) in input.iter_mut().zip(reference) {
                *x -= gain * y;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn delayed_echo_is_removed_but_local_speech_survives() {
        let (mut reference, mut filter) = super::channel();
        let audio: Vec<_> = (0..960)
            .map(|i| ((i * i) as f32 * 0.17).sin() * 0.5)
            .collect();
        for &x in &audio {
            reference.push(x, 16_000);
        }
        let mut echo: Vec<_> = audio[107..427].iter().map(|x| x * 0.4).collect();
        filter.clean(&mut echo);
        assert!(echo.iter().all(|x| x.abs() < 0.001));
        let mut mixed: Vec<_> = audio[107..427].iter().map(|x| x * 0.4 + 0.04).collect();
        filter.clean(&mut mixed);
        assert!(mixed.iter().sum::<f32>() / 320. > 0.03);
    }
}
