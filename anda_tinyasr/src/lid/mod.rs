//! Spoken language identification (`tinylid`): Whisper-tiny encoder (4 layers, `d = 384`, INT4) + attention pooling +
//! linear language head + incremental Silero VAD speech extraction.

use core::f64::consts::PI;
use std::sync::Arc;

use crate::kernels::{
    Linear, Packed, Quant, Weight, f16_to_f32, gelu_inplace, gemm, gemm_attn_qk, gemm_attn_wv,
    im2col_k3, layer_norm_inplace, ln, sanitize_pcm, softmax_inplace,
};
use crate::par;
use crate::pool::{clear, give};

/// Sample rate `predict` expects (16 kHz).
pub const SAMPLE_RATE: u32 = 16_000;
const N_FFT: usize = 400;
const HOP: usize = 160;
const N_BINS: usize = N_FFT / 2 + 1;
const MAX_SAMPLES: usize = 30 * SAMPLE_RATE as usize;
const MAX_POS: usize = MAX_SAMPLES / HOP / 2; // 1500 encoder frames (50 Hz)
/// Minimum zero-padded encoder context window used by `detect` / `detect_voiced` (6 s = 300 encoder frames) so
/// short 1–3 s utterances retain Whisper-tiny's zero-padded training distribution without 30 s `Exact` cost.
const MIN_DETECT_PADDED_SAMPLES: usize = 6 * SAMPLE_RATE as usize;

/// How the clip is fed to the encoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Only the real audio (rounded up to 20 ms).
    Fast,
    /// Zero-pad to 30 s exactly as in training.
    Exact,
}

struct Layer {
    ln1: (Vec<f32>, Vec<f32>),
    qkv: Linear, // fused [q * (1/sqrt(dh)); k; v] (3d x d)
    o: Linear,
    ln2: (Vec<f32>, Vec<f32>),
    fc1: Linear,
    fc2: Linear,
}

/// Loaded `tinylid` model. Immutable after construction, safe to share across threads.
pub struct Model {
    n_mels: usize,
    d: usize,
    heads: usize,
    langs: Vec<String>,
    sisters: Vec<Vec<usize>>,
    mel_filters: Packed,
    fft: Fft400,
    pos: Vec<f32>,
    conv1: Linear,
    conv2: Linear,
    layers: Vec<Layer>,
    ln_out: (Vec<f32>, Vec<f32>),
    pool: Vec<f32>,
    pool_b: Vec<f32>,
    norm: (Vec<f32>, Vec<f32>),
    head: Linear,
    exec: Option<Arc<par::Pool>>,
    vad: Option<crate::Vad>,
}

const VAD_ON: f32 = 0.5;
const VAD_OFF: f32 = 0.35;
const VAD_MIN_SPEECH: usize = SAMPLE_RATE as usize / 4; // 250 ms
const VAD_SHORT_FALLBACK: usize = 2 * crate::vad::CHUNK; // 64 ms fallback when no >=250 ms segment exists
const VAD_MIN_SILENCE: usize = SAMPLE_RATE as usize / 10; // 100 ms
const VAD_PAD: usize = SAMPLE_RATE as usize / 5; // 200 ms

/// Incremental Silero VAD speech segment collector for streaming progressive language identification.
///
/// Processes each arriving 512-sample chunk strictly once (never re-scanning old audio at 50 Hz during silence)
/// and produces the exact same padded voiced ranges as [`Model::speech_ranges`].
pub struct SpeechCollector {
    st: crate::VadState,
    rem: Vec<f32>,
    done: usize,
    start: Option<usize>,
    quiet: Option<usize>,
    ranges: Vec<(usize, usize)>,
    best_short: Option<(usize, usize)>,
}

impl Default for SpeechCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl SpeechCollector {
    pub fn new() -> Self {
        Self {
            st: crate::VadState::new(),
            rem: Vec::with_capacity(crate::vad::CHUNK),
            done: 0,
            start: None,
            quiet: None,
            ranges: Vec::new(),
            best_short: None,
        }
    }

    /// Feed newly arrived 16 kHz mono samples incrementally through `model`'s VAD.
    pub fn push(&mut self, model: &Model, pcm: &[f32]) {
        let Some(vad) = model.vad.as_ref() else {
            return;
        };
        let chunk = crate::vad::CHUNK;
        let mut src = pcm;
        if !self.rem.is_empty() {
            let need = chunk - self.rem.len();
            if src.len() < need {
                self.rem.extend_from_slice(src);
                return;
            }
            self.rem.extend_from_slice(&src[..need]);
            src = &src[need..];
            let p = vad.chunk(&mut self.st, &self.rem);
            self.rem.clear();
            self.step_prob(p, self.done);
            self.done += chunk;
        }
        for c in src.chunks_exact(chunk) {
            let p = vad.chunk(&mut self.st, c);
            self.step_prob(p, self.done);
            self.done += chunk;
        }
        let tail = src.chunks_exact(chunk).remainder();
        if !tail.is_empty() {
            self.rem.extend_from_slice(tail);
        }
    }

    fn step_prob(&mut self, p: f32, at: usize) {
        let chunk = crate::vad::CHUNK;
        match self.start {
            None if p > VAD_ON => {
                self.start = Some(at);
                self.quiet = None;
            }
            None => {}
            Some(_) if p > VAD_OFF => self.quiet = None,
            Some(s) => {
                let q = *self.quiet.get_or_insert(at);
                if at + chunk - q >= VAD_MIN_SILENCE {
                    let dur = q.saturating_sub(s);
                    if dur >= VAD_MIN_SPEECH {
                        self.ranges.push((s, q));
                    } else if dur >= VAD_SHORT_FALLBACK
                        && self.best_short.is_none_or(|(bs, bq)| dur > bq - bs)
                    {
                        self.best_short = Some((s, q));
                    }
                    self.start = None;
                    self.quiet = None;
                }
            }
        }
    }

    /// Padded, merged `(start, end)` sample ranges over `total_len` buffered samples so far.
    pub fn ranges(&self, total_len: usize) -> Vec<(usize, usize)> {
        let total = total_len.min(self.done + self.rem.len());
        let mut all = self.ranges.clone();
        let active = self.start.map(|s| (s, self.quiet.unwrap_or(self.done)));
        if let Some((s, e)) = active
            && e.saturating_sub(s) >= VAD_MIN_SPEECH
        {
            all.push((s, e));
        }
        if all.is_empty() {
            let mut best = self.best_short;
            if let Some((s, e)) = active {
                let dur = e.saturating_sub(s);
                if dur >= VAD_SHORT_FALLBACK && best.is_none_or(|(bs, be)| dur > be - bs) {
                    best = Some((s, e));
                }
            }
            if let Some(seg) = best {
                all.push(seg);
            }
        }
        let mut out: Vec<(usize, usize)> = Vec::with_capacity(all.len());
        for (s, e) in all {
            let (s, e) = (s.saturating_sub(VAD_PAD), (e + VAD_PAD).min(total));
            if e <= s {
                continue;
            }
            match out.last_mut() {
                Some(last) if s <= last.1 => last.1 = last.1.max(e),
                _ => out.push((s, e)),
            }
        }
        out
    }

    /// Total voiced samples (including 200 ms edge padding, matching `Model::speech`) available in `audio` (`O(ranges)`).
    pub fn voiced_samples(&self, total_len: usize) -> usize {
        self.ranges(total_len).into_iter().map(|(s, e)| e - s).sum()
    }

    /// Extract the concatenated voiced audio slices from `audio` without re-running VAD.
    pub fn extract(&self, audio: &[f32]) -> Vec<f32> {
        let ranges = self.ranges(audio.len());
        let mut out = Vec::with_capacity(ranges.iter().map(|(s, e)| e - s).sum());
        for (s, e) in ranges {
            out.extend_from_slice(&audio[s..e]);
        }
        out
    }
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], &'static str> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|&e| e <= self.buf.len())
            .ok_or("model file truncated")?;
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8, &'static str> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<usize, &'static str> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()) as usize)
    }

    fn f32s(&mut self, n: usize) -> Result<Vec<f32>, &'static str> {
        let v: Vec<f32> = self
            .take(n.checked_mul(4).ok_or("model file truncated")?)?
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&c| f32::from_le_bytes(c))
            .collect();
        if !v.iter().all(|x| x.is_finite()) {
            return Err("non-finite model weight");
        }
        Ok(v)
    }

    fn f16_scales(&mut self, n: usize) -> Result<Vec<f32>, &'static str> {
        let scales: Vec<f32> = self
            .take(n.checked_mul(2).ok_or("model file truncated")?)?
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| f16_to_f32(u16::from_le_bytes(c)))
            .collect();
        if !scales.iter().all(|x| x.is_finite()) {
            return Err("non-finite model scale");
        }
        Ok(scales)
    }

    fn mat(&mut self, rows: usize, cols: usize) -> Result<Vec<f32>, &'static str> {
        let kind = self.u8()?;
        if self.u32()? != rows || self.u32()? != cols {
            return Err("unexpected tensor shape");
        }
        let n = rows.checked_mul(cols).ok_or("unexpected tensor shape")?;
        let data = match kind {
            0 => self.f32s(n)?,
            1 => {
                let group = self.u32()?;
                if group == 0 || !n.is_multiple_of(group) || !n.is_multiple_of(2) {
                    return Err("bad quantization group");
                }
                let scales = self.f16_scales(n / group)?;
                let packed = self.take(n / 2)?;
                (0..n)
                    .map(|i| {
                        (((packed[i / 2] >> (4 * (i % 2))) & 15) as f32 - 8.0) * scales[i / group]
                    })
                    .collect()
            }
            _ => return Err("unknown tensor kind"),
        };
        Ok(data)
    }

    #[cold]
    fn weight(&mut self, rows: usize, cols: usize) -> Result<Weight, &'static str> {
        let kind = self.u8()?;
        if self.u32()? != rows || self.u32()? != cols {
            return Err("unexpected tensor shape");
        }
        let n = rows.checked_mul(cols).ok_or("unexpected tensor shape")?;
        match kind {
            0 => Ok(Weight::F32(Packed::from_rows(&self.f32s(n)?, rows, cols))),
            1 => {
                let group = self.u32()?;
                if group == 0 || !n.is_multiple_of(group) || !n.is_multiple_of(2) {
                    return Err("bad quantization group");
                }
                let scales = self.f16_scales(n / group)?;
                let packed = self.take(n / 2)?;
                if cols.is_multiple_of(group) && group.is_multiple_of(16) {
                    let gpr = cols / group;
                    let q = Quant::new(
                        rows,
                        cols,
                        group,
                        true,
                        |j, kk| {
                            let i = j * cols + kk;
                            let b = packed[i / 2];
                            (if i.is_multiple_of(2) { b & 15 } else { b >> 4 }) as i8 - 8
                        },
                        |j, c| scales[j * gpr + c],
                    );
                    Ok(Weight::Int(q))
                } else {
                    let data: Vec<f32> = (0..n)
                        .map(|i| {
                            (((packed[i / 2] >> (4 * (i % 2))) & 15) as f32 - 8.0)
                                * scales[i / group]
                        })
                        .collect();
                    Ok(Weight::F32(Packed::from_rows(&data, rows, cols)))
                }
            }
            _ => Err("unknown tensor kind"),
        }
    }

    fn linear(&mut self, rows: usize, cols: usize, bias: bool) -> Result<Linear, &'static str> {
        let w = self.weight(rows, cols)?;
        let b = if bias { Some(self.vec(rows)?) } else { None };
        Ok(Linear { w, b })
    }

    #[cold]
    fn linear_qkv(&mut self, d: usize, q_scale: f32) -> Result<Linear, &'static str> {
        type RawQkv<'b> = (u8, usize, Vec<f32>, &'b [u8], Vec<f32>);
        let read_raw = |r: &mut Self| -> Result<RawQkv<'a>, &'static str> {
            let kind = r.u8()?;
            if r.u32()? != d || r.u32()? != d {
                return Err("unexpected tensor shape");
            }
            let n = d.checked_mul(d).ok_or("unexpected tensor shape")?;
            match kind {
                0 => Ok((0, 0, Vec::new(), &[], r.f32s(n)?)),
                1 => {
                    let group = r.u32()?;
                    if group == 0 || !n.is_multiple_of(group) || !n.is_multiple_of(2) {
                        return Err("bad quantization group");
                    }
                    let scales = r.f16_scales(n / group)?;
                    let packed = r.take(n / 2)?;
                    Ok((1, group, scales, packed, Vec::new()))
                }
                _ => Err("unknown tensor kind"),
            }
        };
        let (k0, g0, mut s0, p0, mut f0) = read_raw(self)?;
        let q_b = self.vec(d)?;
        let (k1, g1, s1, p1, f1) = read_raw(self)?;
        let (k2, g2, s2, p2, f2) = read_raw(self)?;
        let v_b = self.vec(d)?;
        for v in &mut s0 {
            *v *= q_scale;
        }
        for v in &mut f0 {
            *v *= q_scale;
        }
        let mut bias = vec![0.0f32; 3 * d];
        for i in 0..d {
            bias[i] = q_b[i] * q_scale;
        }
        bias[2 * d..].copy_from_slice(&v_b);
        let w =
            if k0 == 1
                && k1 == 1
                && k2 == 1
                && g0 == g1
                && g0 == g2
                && d.is_multiple_of(g0)
                && g0.is_multiple_of(16)
            {
                let gpr = d / g0;
                let q = Quant::new(
                    3 * d,
                    d,
                    g0,
                    true,
                    |j, kk| {
                        let (pk, jj) = if j < d {
                            (p0, j)
                        } else if j < 2 * d {
                            (p1, j - d)
                        } else {
                            (p2, j - 2 * d)
                        };
                        let i = jj * d + kk;
                        let b = pk[i / 2];
                        (if i.is_multiple_of(2) { b & 15 } else { b >> 4 }) as i8 - 8
                    },
                    |j, c| {
                        if j < d {
                            s0[j * gpr + c]
                        } else if j < 2 * d {
                            s1[(j - d) * gpr + c]
                        } else {
                            s2[(j - 2 * d) * gpr + c]
                        }
                    },
                );
                Weight::Int(q)
            } else {
                let n = d * d;
                let mut data = Vec::with_capacity(3 * n);
                for (kind, g, sc, pk, fl) in [
                    (k0, g0, &s0, p0, &f0),
                    (k1, g1, &s1, p1, &f1),
                    (k2, g2, &s2, p2, &f2),
                ] {
                    if kind == 0 {
                        data.extend_from_slice(fl);
                    } else {
                        data.extend((0..n).map(|i| {
                            (((pk[i / 2] >> (4 * (i % 2))) & 15) as f32 - 8.0) * sc[i / g]
                        }));
                    }
                }
                Weight::F32(Packed::from_rows(&data, 3 * d, d))
            };
        Ok(Linear { w, b: Some(bias) })
    }

    fn vec(&mut self, n: usize) -> Result<Vec<f32>, &'static str> {
        self.mat(n, 1)
    }
}

impl Model {
    #[cold]
    pub fn from_file(path: impl AsRef<std::path::Path>) -> Result<Model, &'static str> {
        let buf = std::fs::read(path).map_err(|_| "tinylid file: cannot read")?;
        Self::from_bytes(&buf)
    }

    #[cold]
    pub fn from_bytes(buf: &[u8]) -> Result<Model, &'static str> {
        let mut r = Reader { buf, pos: 0 };
        if r.take(4)? != b"TLID" || r.u32()? != 1 {
            return Err("not a tinylid v1 model file");
        }
        let (n_mels, d, heads, n_layers, n_langs) =
            (r.u32()?, r.u32()?, r.u32()?, r.u32()?, r.u32()?);
        if heads == 0
            || !(2..=8192).contains(&d)
            || !d.is_multiple_of(heads)
            || !d.is_multiple_of(2)
            || n_layers > 64
            || !(1..=1024).contains(&n_mels)
            || n_langs == 0
            || n_langs > 4096
        {
            return Err("bad model header");
        }
        let ffn = (0..n_layers)
            .map(|_| r.u32())
            .collect::<Result<Vec<_>, _>>()?;
        if ffn.iter().any(|&f| f == 0 || f > 65536) {
            return Err("bad model header");
        }
        let mut langs = Vec::with_capacity(n_langs);
        let mut sister_names = Vec::with_capacity(n_langs);
        for _ in 0..n_langs {
            let len = r.u8()? as usize;
            let raw = String::from_utf8(r.take(len)?.to_vec()).map_err(|_| "bad language code")?;
            let (code, rest) = raw.split_once('\0').unwrap_or((&raw, ""));
            langs.push(String::from(renamed(code)));
            sister_names.push(
                rest.split(',')
                    .filter(|c| !c.is_empty())
                    .map(|c| String::from(renamed(c)))
                    .collect::<Vec<_>>(),
            );
        }
        let sisters = resolve_sisters(&langs, &sister_names);
        let mel_filters = Packed::from_rows(&r.f32s(n_mels * N_BINS)?, n_mels, N_BINS);
        let conv1 = r.linear(d, n_mels * 3, true)?;
        let conv2 = r.linear(d, d * 3, true)?;
        let q_scale = 1.0 / ((d / heads) as f32).sqrt();
        let mut layers = Vec::with_capacity(n_layers);
        for &f in &ffn {
            layers.push(Layer {
                ln1: (r.vec(d)?, r.vec(d)?),
                qkv: r.linear_qkv(d, q_scale)?,
                o: r.linear(d, d, true)?,
                ln2: (r.vec(d)?, r.vec(d)?),
                fc1: r.linear(f, d, true)?,
                fc2: r.linear(d, f, true)?,
            });
        }
        let ln_out = (r.vec(d)?, r.vec(d)?);
        let pool = r.mat(1, d)?;
        let pool_b = r.vec(1)?;
        let norm = (r.vec(d)?, r.vec(d)?);
        let head = r.linear(n_langs, d, true)?;
        if r.pos != buf.len() {
            return Err("trailing bytes in model file");
        }
        Ok(Model {
            n_mels,
            d,
            heads,
            langs,
            sisters,
            mel_filters,
            fft: Fft400::new(),
            pos: sinusoids(MAX_POS, d),
            conv1,
            conv2,
            layers,
            ln_out,
            pool,
            pool_b,
            norm,
            head,
            exec: None,
            vad: None,
        })
    }

    /// Bind Silero VAD (`silero_vad.onnx`, v5 or v6) for `speech` / `detect` / `SpeechCollector`.
    pub fn set_vad(&mut self, silero_onnx: &[u8]) -> Result<(), &'static str> {
        self.vad = Some(crate::Vad::from_onnx(silero_onnx)?);
        Ok(())
    }

    pub fn has_vad(&self) -> bool {
        self.vad.is_some()
    }

    /// Create an incremental [`SpeechCollector`] for streaming progressive language identification.
    pub fn speech_collector(&self) -> SpeechCollector {
        SpeechCollector::new()
    }

    /// Voiced speech sample ranges in mono 16 kHz audio (`None` if no VAD is bound).
    pub fn speech_ranges(&self, audio: &[f32]) -> Option<Vec<(usize, usize)>> {
        self.vad.as_ref()?;
        let mut collector = SpeechCollector::new();
        collector.push(self, audio);
        Some(collector.ranges(audio.len()))
    }

    /// Concatenate voiced speech segments in mono 16 kHz audio (`None` if no VAD is bound).
    pub fn speech(&self, audio: &[f32]) -> Option<Vec<f32>> {
        self.vad.as_ref()?;
        let mut collector = SpeechCollector::new();
        collector.push(self, audio);
        Some(collector.extract(audio))
    }

    /// Configure up to `threads` worker threads for `predict_parallel` / `detect` / `detect_voiced`.
    pub fn set_threads(&mut self, threads: usize) {
        self.exec = (threads > 1).then(|| Arc::new(par::Pool::new(threads)));
    }

    pub fn predict_parallel(&self, audio: &[f32], mode: Mode) -> Vec<f32> {
        par::enter(self.exec.as_ref(), || self.predict(audio, mode))
    }

    pub fn languages(&self) -> &[String] {
        &self.langs
    }

    /// Language probabilities for mono 16 kHz audio in `[-1, 1]`. Only the first 30 s are used.
    pub fn predict(&self, audio: &[f32], mode: Mode) -> Vec<f32> {
        self.predict_with_min_pad(audio, mode, 2 * HOP)
    }

    fn predict_with_min_pad(&self, audio: &[f32], mode: Mode, min_pad_samples: usize) -> Vec<f32> {
        let clean = sanitize_pcm(&audio[..audio.len().min(MAX_SAMPLES)]);
        let n = clean.len();
        let padded = match mode {
            Mode::Exact => MAX_SAMPLES,
            Mode::Fast => (n.div_ceil(2 * HOP).max(1) * 2 * HOP)
                .max(min_pad_samples.div_ceil(2 * HOP) * 2 * HOP)
                .min(MAX_SAMPLES),
        };
        let mut x = vec![0.0; padded];
        x[..n].copy_from_slice(&clean);
        let mel = self.log_mel(&x);
        let valid = (n / (2 * HOP)).clamp(1, padded / (2 * HOP));
        let probs = self.classify(&mel, padded / HOP, valid);
        give(mel);
        clear();
        probs
    }

    /// Detect spoken language among `candidates` from mono 16 kHz audio (extracting speech via VAD first if bound).
    pub fn detect(&self, audio: &[f32], candidates: &[&str]) -> Option<(String, f32)> {
        let speech = self.speech(audio);
        let x = speech.as_deref().unwrap_or(audio);
        self.detect_voiced(x, candidates)
    }

    /// Detect spoken language among `candidates` from pre-extracted voiced 16 kHz speech samples
    /// (avoids running Silero VAD a second time when incremental VAD has already extracted speech).
    pub fn detect_voiced(&self, voiced: &[f32], candidates: &[&str]) -> Option<(String, f32)> {
        if voiced.is_empty() {
            return None;
        }
        let probs = par::enter(self.exec.as_ref(), || {
            self.predict_with_min_pad(voiced, Mode::Fast, MIN_DETECT_PADDED_SAMPLES)
        });
        pick(&self.langs, &self.sisters, &probs, candidates)
    }

    fn log_mel(&self, audio: &[f32]) -> Vec<f32> {
        let frames = audio.len() / HOP;
        let last = audio.len() as isize - 1;
        let mut power = crate::pool::any(frames * N_BINS);
        par::chunks_mut(&mut power, 64 * N_BINS, frames * 8_000, |blk, out| {
            let t0 = blk * 64;
            let mut win = [0.0f32; N_FFT];
            for (j, prow) in out.as_chunks_mut::<N_BINS>().0.iter_mut().enumerate() {
                let t = t0 + j;
                let start = (t * HOP) as isize - (N_FFT / 2) as isize;
                if start >= 0 && (start as usize + N_FFT) <= audio.len() {
                    let s0 = start as usize;
                    win.copy_from_slice(&audio[s0..s0 + N_FFT]);
                } else {
                    for (k, v) in win.iter_mut().enumerate() {
                        let mut i = start + k as isize;
                        if i < 0 {
                            i = -i;
                        }
                        if i > last {
                            i = 2 * last - i;
                        }
                        *v = audio[i.clamp(0, last) as usize];
                    }
                }
                self.fft.power(&win, prow);
            }
        });
        let mut mel = gemm(&power, frames, &self.mel_filters, None);
        give(power);
        let mut max = f32::MIN;
        let log10_e = core::f32::consts::LOG10_E;
        for v in &mut mel {
            *v = ln(v.max(1e-10)) * log10_e;
            if *v > max {
                max = *v;
            }
        }
        for v in &mut mel {
            *v = (v.max(max - 8.0) + 4.0) / 4.0;
        }
        mel
    }

    fn classify(&self, mel: &[f32], frames: usize, valid: usize) -> Vec<f32> {
        let d = self.d;
        let col = im2col_k3(mel, frames, self.n_mels, frames, 1);
        let mut h = self.conv1.apply(&col, frames);
        give(col);
        gelu_inplace(&mut h);
        let t = frames / 2;
        let col = im2col_k3(&h, frames, d, t, 2);
        give(h);
        let mut x = self.conv2.apply(&col, t);
        give(col);
        gelu_inplace(&mut x);
        for (v, &p) in x.iter_mut().zip(&self.pos) {
            *v += p;
        }
        for (i, layer) in self.layers.iter().enumerate() {
            let rows = if i + 1 == self.layers.len() { valid } else { t };
            let next = self.layer(&x, t, rows, layer);
            give(x);
            x = next;
        }
        layer_norm_inplace(&mut x, d, &self.ln_out.0, &self.ln_out.1);

        let mut score: Vec<f32> = x
            .chunks_exact(d)
            .take(valid)
            .map(|r| dot(r, &self.pool) + self.pool_b[0])
            .collect();
        softmax_inplace(&mut score);
        let mut pooled = vec![0.0; d];
        for (r, &w) in x.chunks_exact(d).zip(&score) {
            for (p, &v) in pooled.iter_mut().zip(r) {
                *p += w * v;
            }
        }
        give(x);
        layer_norm_inplace(&mut pooled, d, &self.norm.0, &self.norm.1);
        let mut probs = self.head.apply(&pooled, 1);
        softmax_inplace(&mut probs);
        probs
    }

    fn layer(&self, x: &[f32], t: usize, rows: usize, l: &Layer) -> Vec<f32> {
        let (d, heads) = (self.d, self.heads);
        let dh = d / heads;
        let mut h = crate::pool::copy(x);
        layer_norm_inplace(&mut h, d, &l.ln1.0, &l.ln1.1);
        let qkv = l.qkv.apply(&h, t);
        give(h);

        let heads_out = par::map(heads, 2 * rows * t * dh * heads, |hd| {
            let col0 = hd * dh;
            let mut qh = crate::pool::any(rows * dh);
            for i in 0..rows {
                qh[i * dh..(i + 1) * dh]
                    .copy_from_slice(&qkv[i * 3 * d + col0..i * 3 * d + col0 + dh]);
            }
            let mut att = gemm_attn_qk(&qh, rows, &qkv, t, dh, 3 * d, d + col0);
            give(qh);
            for row in att.chunks_exact_mut(t) {
                softmax_inplace(row);
            }
            let out = gemm_attn_wv(&att, rows, t, &qkv, dh, 3 * d, 2 * d + col0);
            give(att);
            out
        });
        give(qkv);
        let mut ctx = crate::pool::any(rows * d);
        for (hd, out) in heads_out.iter().enumerate() {
            let cols = hd * dh..(hd + 1) * dh;
            for i in 0..rows {
                ctx[i * d..][cols.clone()].copy_from_slice(&out[i * dh..(i + 1) * dh]);
            }
        }
        for out in heads_out {
            give(out);
        }
        let mut x_out = crate::pool::copy(&x[..rows * d]);
        let o = l.o.apply(&ctx, rows);
        give(ctx);
        for (a, &b) in x_out.iter_mut().zip(&o) {
            *a += b;
        }
        give(o);

        let mut h = crate::pool::copy(&x_out);
        layer_norm_inplace(&mut h, d, &l.ln2.0, &l.ln2.1);
        let mut f = l.fc1.apply(&h, rows);
        give(h);
        gelu_inplace(&mut f);
        let o = l.fc2.apply(&f, rows);
        give(f);
        for (a, &b) in x_out.iter_mut().zip(&o) {
            *a += b;
        }
        give(o);
        x_out
    }
}

struct Fft400 {
    hann: [f32; N_FFT],
    tw16: [(f32, f32); 8],
    tw25: [(f32, f32); 25],
    tw400: [(f32, f32); N_FFT],
}

impl Fft400 {
    fn new() -> Self {
        let mut hann = [0.0f32; N_FFT];
        for (n, h) in hann.iter_mut().enumerate() {
            *h = (0.5 - 0.5 * (2.0 * PI * n as f64 / N_FFT as f64).cos()) as f32;
        }
        let mut tw16 = [(0.0f32, 0.0f32); 8];
        for (k, tw) in tw16.iter_mut().enumerate() {
            let a = -2.0 * PI * k as f64 / 16.0;
            *tw = (a.cos() as f32, a.sin() as f32);
        }
        let mut tw25 = [(0.0f32, 0.0f32); 25];
        for (k, tw) in tw25.iter_mut().enumerate() {
            let a = -2.0 * PI * k as f64 / 25.0;
            *tw = (a.cos() as f32, a.sin() as f32);
        }
        let mut tw400 = [(0.0f32, 0.0f32); N_FFT];
        for (k, tw) in tw400.iter_mut().enumerate() {
            let a = -2.0 * PI * k as f64 / N_FFT as f64;
            *tw = (a.cos() as f32, a.sin() as f32);
        }
        Self {
            hann,
            tw16,
            tw25,
            tw400,
        }
    }

    #[inline(always)]
    fn fft5(r: &mut [f32; 5], i: &mut [f32; 5]) {
        const C1: f32 = 0.309_017;
        const S1: f32 = 0.951_056_5;
        const C2: f32 = -0.809_017;
        const S2: f32 = 0.587_785_24;
        let (t1r, t1i) = (r[1] + r[4], i[1] + i[4]);
        let (t2r, t2i) = (r[2] + r[3], i[2] + i[3]);
        let (t3r, t3i) = (r[1] - r[4], i[1] - i[4]);
        let (t4r, t4i) = (r[2] - r[3], i[2] - i[3]);
        let (r0, i0) = (r[0], i[0]);
        r[0] = r0 + t1r + t2r;
        i[0] = i0 + t1i + t2i;
        let (m1r, m1i) = (r0 + C1 * t1r + C2 * t2r, i0 + C1 * t1i + C2 * t2i);
        let (m2r, m2i) = (r0 + C2 * t1r + C1 * t2r, i0 + C2 * t1i + C1 * t2i);
        let (s1r, s1i) = (S1 * t3i + S2 * t4i, -(S1 * t3r + S2 * t4r));
        let (s2r, s2i) = (S2 * t3i - S1 * t4i, -(S2 * t3r - S1 * t4r));
        r[1] = m1r + s1r;
        i[1] = m1i + s1i;
        r[4] = m1r - s1r;
        i[4] = m1i - s1i;
        r[2] = m2r + s2r;
        i[2] = m2i + s2i;
        r[3] = m2r - s2r;
        i[3] = m2i - s2i;
    }

    fn power(&self, x: &[f32; N_FFT], out: &mut [f32]) {
        const BITREV16: [usize; 16] = [0, 8, 4, 12, 2, 10, 6, 14, 1, 9, 5, 13, 3, 11, 7, 15];
        let mut gr = [[0.0f32; 25]; 16];
        let mut gi = [[0.0f32; 25]; 16];
        for n2 in 0..25 {
            let mut rr = [0.0f32; 16];
            let mut ii = [0.0f32; 16];
            for n1 in 0..16 {
                let idx = 25 * n1 + n2;
                rr[BITREV16[n1]] = x[idx] * self.hann[idx];
            }
            for s in (0..16).step_by(2) {
                let (a, b) = (rr[s], rr[s + 1]);
                rr[s] = a + b;
                rr[s + 1] = a - b;
            }
            let mut len = 4;
            while len <= 16 {
                let half = len / 2;
                let step = 16 / len;
                for s in (0..16).step_by(len) {
                    for k in 0..half {
                        let (c, d) = self.tw16[k * step];
                        let (a, b) = (s + k, s + k + half);
                        let (xr, xi) = (rr[b] * c - ii[b] * d, rr[b] * d + ii[b] * c);
                        rr[b] = rr[a] - xr;
                        ii[b] = ii[a] - xi;
                        rr[a] += xr;
                        ii[a] += xi;
                    }
                }
                len <<= 1;
            }
            for k1 in 0..16 {
                let (c, d) = self.tw400[(k1 * n2) % N_FFT];
                gr[k1][n2] = rr[k1] * c - ii[k1] * d;
                gi[k1][n2] = rr[k1] * d + ii[k1] * c;
            }
        }
        for k1 in 0..16 {
            let (ar, ai) = (&gr[k1], &gi[k1]);
            let mut tr = [[0.0f32; 5]; 5];
            let mut ti = [[0.0f32; 5]; 5];
            for m2 in 0..5 {
                let mut r = [ar[m2], ar[5 + m2], ar[10 + m2], ar[15 + m2], ar[20 + m2]];
                let mut i = [ai[m2], ai[5 + m2], ai[10 + m2], ai[15 + m2], ai[20 + m2]];
                Self::fft5(&mut r, &mut i);
                for q1 in 0..5 {
                    let (c, d) = self.tw25[(q1 * m2) % 25];
                    tr[q1][m2] = r[q1] * c - i[q1] * d;
                    ti[q1][m2] = r[q1] * d + i[q1] * c;
                }
            }
            for (q1, (tr_q1, ti_q1)) in tr.iter_mut().zip(ti.iter_mut()).enumerate() {
                Self::fft5(tr_q1, ti_q1);
                for q2 in 0..5 {
                    let k2 = 5 * q2 + q1;
                    let k = 16 * k2 + k1;
                    if k < N_BINS {
                        out[k] = tr_q1[q2] * tr_q1[q2] + ti_q1[q2] * ti_q1[q2];
                    }
                }
            }
        }
    }
}

fn sinusoids(len: usize, d: usize) -> Vec<f32> {
    let half = d / 2;
    let inc = (10000f64).ln() / (half - 1).max(1) as f64;
    let mut p = vec![0.0; len * d];
    for t in 0..len {
        for i in 0..half {
            let a = t as f64 * (-inc * i as f64).exp();
            p[t * d + i] = a.sin() as f32;
            p[t * d + half + i] = a.cos() as f32;
        }
    }
    p
}

const DEFAULT_GROUPS: &[&[&str]] = &[
    &["uk", "ru", "be"],
    &["id", "ms"],
    &["bs", "hr", "sr"],
    &["cs", "sk"],
    &["da", "no", "nb", "nn"],
    &["hi", "ur", "mr"],
    &["bg", "mk"],
    &["zh", "yue"],
    &["th", "lo"],
];

fn resolve_sisters(langs: &[String], names: &[Vec<String>]) -> Vec<Vec<usize>> {
    let index = |c: &str| langs.iter().position(|l| l.eq_ignore_ascii_case(c));
    if names.iter().any(|n| !n.is_empty()) {
        return names
            .iter()
            .enumerate()
            .map(|(i, n)| {
                n.iter()
                    .filter_map(|c| index(c))
                    .filter(|&j| j != i)
                    .collect()
            })
            .collect();
    }
    let mut out = vec![Vec::new(); langs.len()];
    for g in DEFAULT_GROUPS {
        let members: Vec<usize> = g.iter().filter_map(|c| index(c)).collect();
        for &i in &members {
            out[i].extend(members.iter().copied().filter(|&j| j != i));
        }
    }
    out
}

fn base(code: &str) -> &str {
    code.split(['-', '_']).next().unwrap_or(code)
}

fn renamed(code: &str) -> &str {
    match code {
        "ckb" => "ku-Sorani",
        "kmr" => "ku-Kurmanji",
        c => c,
    }
}

fn allows(allowed: &str, lang: &str) -> bool {
    allowed.eq_ignore_ascii_case(lang)
        || base(allowed).eq_ignore_ascii_case(lang)
        || (base(allowed).len() == allowed.len() && allowed.eq_ignore_ascii_case(base(lang)))
}

fn restrict_probs(
    langs: &[String],
    sisters: &[Vec<usize>],
    probs: &[f32],
    allowed: &[&str],
) -> Vec<f32> {
    let n = probs.len().min(langs.len());
    let ok: Vec<bool> = (0..n)
        .map(|i| allowed.iter().any(|a| allows(a, &langs[i])))
        .collect();
    if !ok.iter().any(|&b| b) {
        return probs.to_vec();
    }
    let other = langs.iter().position(|l| l == "other").filter(|&o| o < n);
    let nospeech = langs
        .iter()
        .position(|l| l == "nospeech")
        .filter(|&ns| ns < n);
    let mut out = vec![0.0f32; probs.len()];
    for i in 0..n {
        if ok[i] || Some(i) == other || Some(i) == nospeech {
            out[i] += probs[i];
            continue;
        }
        let best = sisters
            .get(i)
            .into_iter()
            .flatten()
            .copied()
            .filter(|&j| j < n && ok[j])
            .max_by(|&a, &b| probs[a].total_cmp(&probs[b]));
        if let Some(j) = best.or(other) {
            out[j] += probs[i];
        }
    }
    let sum: f32 = out.iter().sum();
    if sum > 0.0 {
        for v in &mut out {
            *v /= sum;
        }
    }
    out
}

fn pick(
    langs: &[String],
    sisters: &[Vec<usize>],
    probs: &[f32],
    candidates: &[&str],
) -> Option<(String, f32)> {
    let probs = restrict_probs(langs, sisters, probs, candidates);
    let listed = |l: &str| candidates.iter().copied().find(|c| allows(c, l));
    let best = (0..probs.len().min(langs.len()))
        .filter(|&i| {
            if candidates.is_empty() {
                langs[i] != "other" && langs[i] != "nospeech"
            } else {
                listed(&langs[i]).is_some()
            }
        })
        .max_by(|&a, &b| probs[a].total_cmp(&probs[b]))?;
    let lang = langs[best].as_str();
    let code = listed(lang)
        .filter(|c| c.len() >= lang.len())
        .unwrap_or(lang);
    Some((code.into(), probs[best]))
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    let k = a.len().min(b.len());
    let k8 = k / 8 * 8;
    let (x, y) = (&a[..k8], &b[..k8]);
    let mut acc = [0f32; 8];
    for c in 0..k8 / 8 {
        for l in 0..8 {
            acc[l] += x[c * 8 + l] * y[c * 8 + l];
        }
    }
    acc.iter().sum::<f32>() + (k8..k).map(|p| a[p] * b[p]).sum::<f32>()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn langs(c: &[&str]) -> Vec<String> {
        c.iter().map(|&s| String::from(s)).collect()
    }

    #[test]
    fn kurdish_codes() {
        assert_eq!(renamed("ckb"), "ku-Sorani");
        assert_eq!(renamed("kmr"), "ku-Kurmanji");
        let l = langs(&["ku-Sorani", "ku-Kurmanji", "uz", "other"]);
        let sisters = vec![Vec::new(); 4];
        let p = restrict_probs(&l, &sisters, &[0.3, 0.3, 0.2, 0.2], &["ku"]);
        assert!(p[0] > 0.29 && p[1] > 0.29 && p[2] == 0.0);
        let p = restrict_probs(
            &l,
            &sisters,
            &[0.3, 0.3, 0.2, 0.2],
            &["ku-Sorani", "uz-Cyrl"],
        );
        assert!(p[0] > 0.0 && p[1] == 0.0 && p[2] > 0.0);
    }

    #[test]
    fn pick_is_one_of_the_candidates() {
        let l = langs(&[
            "en",
            "ru",
            "uk",
            "uz",
            "sr",
            "ku-Sorani",
            "ku-Kurmanji",
            "other",
        ]);
        let s = resolve_sisters(&l, &vec![Vec::new(); 8]);
        let code = |p: [f32; 8], c: &[&str]| pick(&l, &s, &p, c).map(|(c, _)| c);
        let uk = [0.1, 0.2, 0.6, 0.0, 0.0, 0.0, 0.0, 0.1];
        assert_eq!(code(uk, &["en", "ru", "uk"]).as_deref(), Some("uk"));
        assert_eq!(code(uk, &["en", "ru"]).as_deref(), Some("ru"));
        assert_eq!(code(uk, &["en"]).as_deref(), Some("en"));
        assert_eq!(code(uk, &[]).as_deref(), Some("uk"));
        assert_eq!(code(uk, &["xx"]), None);
        let uz = [0.1, 0.0, 0.0, 0.9, 0.0, 0.0, 0.0, 0.0];
        assert_eq!(code(uz, &["en", "uz-Cyrl"]).as_deref(), Some("uz-Cyrl"));
        let ku = [0.0, 0.0, 0.0, 0.0, 0.0, 0.7, 0.3, 0.0];
        assert_eq!(code(ku, &["ku"]).as_deref(), Some("ku-Sorani"));
    }

    #[test]
    fn incremental_speech_collector_hysteresis_matches_batch() {
        let chunk = crate::vad::CHUNK;
        let mut a = SpeechCollector::new();
        let mut b = SpeechCollector::new();
        // Simulate 25 chunks: 2 quiet, 10 speech, 4 quiet (>100ms), 9 speech.
        let probs = [
            0.1, 0.2, 0.8, 0.9, 0.7, 0.6, 0.4, 0.8, 0.9, 0.7, 0.6, 0.7, 0.2, 0.1, 0.1, 0.1, 0.8,
            0.9, 0.8, 0.8, 0.7, 0.6, 0.7, 0.8, 0.9,
        ];
        for (i, &p) in probs.iter().enumerate() {
            a.step_prob(p, i * chunk);
            a.done += chunk;
            b.step_prob(p, i * chunk);
            b.done += chunk;
        }
        let total = probs.len() * chunk;
        assert_eq!(a.ranges(total), b.ranges(total));
        assert!(a.voiced_samples(total) >= 19 * chunk);
    }

    #[test]
    fn rejects_zero_dim_header() {
        let mut bad = b"TLID".to_vec();
        bad.extend_from_slice(&1u32.to_le_bytes()); // version
        bad.extend_from_slice(&80u32.to_le_bytes()); // n_mels
        bad.extend_from_slice(&0u32.to_le_bytes()); // d = 0 (invalid!)
        bad.extend_from_slice(&1u32.to_le_bytes()); // heads
        bad.extend_from_slice(&0u32.to_le_bytes()); // n_layers
        bad.extend_from_slice(&1u32.to_le_bytes()); // n_langs
        assert!(Model::from_bytes(&bad).is_err());
    }

    #[test]
    fn short_speech_fallback_and_nospeech_retention() {
        let chunk = crate::vad::CHUNK;

        // Short 128 ms command (4 voiced chunks < 250 ms) is rescued when no longer segment exists.
        let mut short_cmd = SpeechCollector::new();
        for (i, &p) in [0.1, 0.9, 0.9, 0.9, 0.9, 0.1, 0.1, 0.1, 0.1]
            .iter()
            .enumerate()
        {
            short_cmd.step_prob(p, i * chunk);
            short_cmd.done += chunk;
        }
        assert_eq!(short_cmd.ranges(9 * chunk).len(), 1);

        // Single 32 ms click (< 64 ms) is still dropped.
        let mut click = SpeechCollector::new();
        for (i, &p) in [0.1, 0.9, 0.1, 0.1, 0.1, 0.1].iter().enumerate() {
            click.step_prob(p, i * chunk);
            click.done += chunk;
        }
        assert!(click.ranges(6 * chunk).is_empty());

        // When a normal >=250 ms speech segment exists, earlier short clicks stay filtered out.
        let mut mixed = SpeechCollector::new();
        let probs = [
            0.1, 0.9, 0.9, 0.1, 0.1, 0.1, 0.1, // 64 ms click
            0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, // silence gap > 400 ms
            0.9, 0.9, 0.9, 0.9, 0.9, 0.9, 0.9, 0.9, 0.9, // 288 ms speech
            0.1, 0.1, 0.1, 0.1,
        ];
        for (i, &p) in probs.iter().enumerate() {
            mixed.step_prob(p, i * chunk);
            mixed.done += chunk;
        }
        let ranges = mixed.ranges(probs.len() * chunk);
        assert_eq!(ranges.len(), 1);
        assert!(ranges[0].0 >= 10 * chunk);

        // Without "other", "nospeech" mass is retained instead of inflating candidate confidence.
        let l = langs(&["en", "zh", "nospeech"]);
        let sisters = vec![Vec::new(); 3];
        let p = restrict_probs(&l, &sisters, &[0.06, 0.04, 0.90], &["en", "zh"]);
        assert!((p[0] - 0.06).abs() < 1e-5 && (p[2] - 0.90).abs() < 1e-5);
        let picked = pick(&l, &sisters, &[0.06, 0.04, 0.90], &["en", "zh"]).unwrap();
        assert_eq!(picked.0, "en");
        assert!(picked.1 < 0.10);
    }
}
