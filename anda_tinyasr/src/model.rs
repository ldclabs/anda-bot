//! Zipformer2 / Zapformer encoder dispatch, `.tzf` model loader, stateless + hybrid LSTM RNN-T / TDT decoder,
//! end-of-turn head, and live `Stream`.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use crate::context::ContextGraph;
use crate::fbank::{BINS, Fbank};
use crate::kernels::{
    Linear, Packed, Quant, QuantF, Weight, dec_conv_g4, exp, f16_to_f32, gelu_inplace,
    gemm_attn_qk, gemm_attn_wv, log_sum_exp, sanitize_pcm, sigmoid, softmax_inplace, sum_diff_sq,
    swoosh_inplace, tanh, taps, transpose_2d, vector,
};
use crate::pool::{copy, give, zeros};

// ---------------------------------------------------------------------------------------------- weights

const MAX_CFG_ENTRIES: usize = 1024;
const MAX_TEXT_ENTRIES: usize = 2048;
const MAX_TENSORS: usize = 4096;
const MAX_TENSOR_DIMS: usize = 8;
const MAX_TENSOR_BYTES: usize = 256 << 20;
const MAX_PIECES: usize = 262_144;
const MAX_SYMBOLS: usize = 3;

enum Source<'a> {
    Bytes(&'a [u8]),
    File(std::fs::File),
}

impl<'a> Source<'a> {
    fn read_slice(&mut self, off: u64, len: usize) -> R<Cow<'a, [u8]>> {
        match self {
            Source::Bytes(b) => {
                let s = usize::try_from(off).map_err(|_| TRUNCATED)?;
                let e = s.checked_add(len).ok_or(TRUNCATED)?;
                Ok(Cow::Borrowed(b.get(s..e).ok_or(TRUNCATED)?))
            }
            Source::File(f) => {
                use std::io::{Read, Seek, SeekFrom};
                f.seek(SeekFrom::Start(off)).map_err(|_| TRUNCATED)?;
                let mut buf = vec![0u8; len];
                f.read_exact(&mut buf).map_err(|_| TRUNCATED)?;
                Ok(Cow::Owned(buf))
            }
        }
    }
}

enum TensorMeta {
    F32 {
        off: u64,
        len: usize,
    },
    Int {
        bits: u8,
        group: usize,
        row: usize,
        raw_off: u64,
        raw_len: usize,
        scale_off: u64,
        scale_len: usize,
        st: u8,
    },
}

pub struct Tensors<'a> {
    pub(crate) cfg: BTreeMap<String, i32>,
    pub(crate) text: BTreeMap<String, String>,
    t: BTreeMap<String, (Vec<usize>, TensorMeta)>,
    src: Source<'a>,
    pub pieces: Vec<String>,
}

/// A tensor as stored: `f32` values, or integer codes with one scale per `group` weights of a row.
pub(crate) enum Data<'a> {
    F32(Vec<f32>),
    Int(Ints<'a>),
}

/// Integer codes kept in file representation until packed for SIMD execution.
pub(crate) struct Ints<'a> {
    pub(crate) bits: u8,
    pub(crate) group: usize,
    pub(crate) row: usize,
    scale: Vec<f32>,
    raw: Cow<'a, [u8]>,
}

impl Ints<'_> {
    #[inline(always)]
    pub(crate) fn code(&self, r: usize, c: usize) -> i8 {
        let i = r * self.row + c;
        if self.bits == 8 {
            self.raw[i] as i8
        } else {
            let b = self.raw[i / 2];
            (if i.is_multiple_of(2) { b & 15 } else { b >> 4 }) as i8 - 8
        }
    }

    #[inline(always)]
    pub(crate) fn scale(&self, r: usize, c: usize) -> f32 {
        self.scale[r * (self.row / self.group) + c / self.group]
    }

    #[inline(always)]
    fn value(&self, r: usize, c: usize) -> f32 {
        self.code(r, c) as f32 * self.scale(r, c)
    }

    pub(crate) fn per_row(&self, k: usize) -> bool {
        self.bits == 8 && self.row == k && self.group == k
    }
}

impl Data<'_> {
    pub(crate) fn f32(self, dims: &[usize]) -> Vec<f32> {
        match self {
            Data::F32(v) => v,
            Data::Int(q) => {
                let n = dims[0];
                let k: usize = dims[1..].iter().product();
                let mut out = Vec::with_capacity(n * k);
                for r in 0..n {
                    for c in 0..k {
                        out.push(q.value(r, c));
                    }
                }
                out
            }
        }
    }
}

pub(crate) type R<T> = Result<T, &'static str>;

const TRUNCATED: &str = "model file: truncated";
const BAD: &str = "model file: corrupted tensor header";
const MISSING: &str = "model file: a tensor is missing (corrupted or wrong version?)";
pub(crate) const SHAPE: &str =
    "model file: a tensor has an unexpected shape (corrupted or wrong version?)";
const SETTING: &str =
    "model file: a setting is missing or out of range (corrupted or wrong version?)";

enum Cursor<'a> {
    Bytes(&'a [u8], usize),
    File(std::io::BufReader<std::fs::File>, u64, u64),
}

impl<'a> Cursor<'a> {
    fn pos(&self) -> u64 {
        match self {
            Cursor::Bytes(_, p) => *p as u64,
            Cursor::File(_, p, _) => *p,
        }
    }

    fn remaining(&self) -> u64 {
        match self {
            Cursor::Bytes(b, p) => b.len().saturating_sub(*p) as u64,
            Cursor::File(_, p, len) => len.saturating_sub(*p),
        }
    }

    fn read_exact(&mut self, dst: &mut [u8]) -> R<()> {
        match self {
            Cursor::Bytes(b, p) => {
                let end = p.checked_add(dst.len()).ok_or(TRUNCATED)?;
                dst.copy_from_slice(b.get(*p..end).ok_or(TRUNCATED)?);
                *p = end;
                Ok(())
            }
            Cursor::File(r, p, len) => {
                use std::io::Read;
                let end = p.checked_add(dst.len() as u64).ok_or(TRUNCATED)?;
                if end > *len {
                    return Err(TRUNCATED);
                }
                r.read_exact(dst).map_err(|_| TRUNCATED)?;
                *p = end;
                Ok(())
            }
        }
    }

    fn skip(&mut self, n: usize) -> R<u64> {
        let start = self.pos();
        match self {
            Cursor::Bytes(b, p) => {
                let end = p.checked_add(n).ok_or(TRUNCATED)?;
                if end > b.len() {
                    return Err(TRUNCATED);
                }
                *p = end;
            }
            Cursor::File(r, p, len) => {
                let n64 = u64::try_from(n).map_err(|_| TRUNCATED)?;
                let end = p.checked_add(n64).ok_or(TRUNCATED)?;
                if end > *len {
                    return Err(TRUNCATED);
                }
                let rel = i64::try_from(n64).map_err(|_| TRUNCATED)?;
                r.seek_relative(rel).map_err(|_| TRUNCATED)?;
                *p = end;
            }
        }
        Ok(start)
    }

    fn align4(&mut self) -> R<()> {
        let pad = ((4 - (self.pos() % 4)) % 4) as usize;
        if pad != 0 {
            let _ = self.skip(pad)?;
        }
        Ok(())
    }

    fn u8(&mut self) -> R<u8> {
        let mut b = [0u8; 1];
        self.read_exact(&mut b)?;
        Ok(b[0])
    }

    fn u16(&mut self) -> R<usize> {
        let mut b = [0u8; 2];
        self.read_exact(&mut b)?;
        Ok(u16::from_le_bytes(b) as usize)
    }

    fn u32(&mut self) -> R<usize> {
        let mut b = [0u8; 4];
        self.read_exact(&mut b)?;
        Ok(u32::from_le_bytes(b) as usize)
    }

    fn i32(&mut self) -> R<i32> {
        let mut b = [0u8; 4];
        self.read_exact(&mut b)?;
        Ok(i32::from_le_bytes(b))
    }

    fn str(&mut self) -> R<String> {
        let n = self.u16()?;
        if (n as u64) > self.remaining() {
            return Err(TRUNCATED);
        }
        let mut buf = vec![0u8; n];
        self.read_exact(&mut buf)?;
        String::from_utf8(buf).map_err(|_| "model file: bad utf-8")
    }

    fn into_source(self) -> Source<'a> {
        match self {
            Cursor::Bytes(b, _) => Source::Bytes(b),
            Cursor::File(r, _, _) => Source::File(r.into_inner()),
        }
    }
}

impl<'a> Tensors<'a> {
    /// Parse a `.tzf` model buffer (`TZF3..=TZF7`), validating all entry counts and tensor byte spans against the
    /// remaining file size before allocating.
    #[cold]
    pub fn parse(b: &'a [u8]) -> R<Tensors<'a>> {
        Self::parse_cursor(Cursor::Bytes(b, 0))
    }

    #[cold]
    pub fn parse_file(file: std::fs::File) -> R<Tensors<'static>> {
        let len = file
            .metadata()
            .map_err(|_| "model file: cannot stat")?
            .len();
        Tensors::parse_cursor(Cursor::File(
            std::io::BufReader::with_capacity(64 * 1024, file),
            0,
            len,
        ))
    }

    #[cold]
    fn parse_cursor(mut r: Cursor<'a>) -> R<Tensors<'a>> {
        let mut magic = [0u8; 4];
        r.read_exact(&mut magic)?;
        match &magic {
            b"TZF3" | b"TZF4" | b"TZF5" | b"TZF6" | b"TZF7" => {}
            _ => return Err("not a supported tinyasr model file (expected TZF3..TZF7)"),
        }

        let n_cfg = r.u32()?;
        if n_cfg > MAX_CFG_ENTRIES || (n_cfg as u64) * 6 > r.remaining() {
            return Err(BAD);
        }
        let mut cfg = BTreeMap::new();
        for _ in 0..n_cfg {
            let k = r.str()?;
            let v = r.i32()?;
            cfg.insert(k, v);
        }

        let n_text = r.u32()?;
        if n_text > MAX_TEXT_ENTRIES || (n_text as u64) * 4 > r.remaining() {
            return Err(BAD);
        }
        let mut text = BTreeMap::new();
        for _ in 0..n_text {
            let k = r.str()?;
            text.insert(k, r.str()?);
        }

        let n_tensors = r.u32()?;
        if n_tensors > MAX_TENSORS || (n_tensors as u64) * 4 > r.remaining() {
            return Err(BAD);
        }
        let mut t = BTreeMap::new();
        for _ in 0..n_tensors {
            let k = r.str()?;
            let kind = r.u8()?;
            let integer = match kind {
                0 => false,
                1 => true,
                _ => return Err(BAD),
            };
            let nd = r.u8()? as usize;
            if nd > MAX_TENSOR_DIMS {
                return Err(BAD);
            }
            if (nd as u64) * 4 > r.remaining() {
                return Err(TRUNCATED);
            }
            let mut dims = Vec::with_capacity(nd);
            for _ in 0..nd {
                dims.push(r.u32()?);
            }
            let n = dims
                .iter()
                .try_fold(1usize, |a, &d| a.checked_mul(d))
                .ok_or(BAD)?;
            if !integer {
                r.align4()?;
                let len = n.checked_mul(4).ok_or(BAD)?;
                if len > MAX_TENSOR_BYTES {
                    return Err(BAD);
                }
                let off = r.skip(len)?;
                t.insert(k, (dims, TensorMeta::F32 { off, len }));
                continue;
            }
            let (bits, group, st) = (r.u8()?, r.u32()?, r.u8()?);
            if dims.is_empty() || n == 0 || group == 0 {
                return Err(BAD);
            }
            r.align4()?;
            let rows = dims[0];
            if rows == 0 {
                return Err(BAD);
            }
            let row = (n / rows).div_ceil(group).checked_mul(group).ok_or(BAD)?;
            let total = rows.checked_mul(row).ok_or(BAD)?;
            let raw_len = match bits {
                8 => total,
                4 => total.div_ceil(2),
                _ => return Err("model file: unsupported integer width"),
            };
            if raw_len > MAX_TENSOR_BYTES {
                return Err(BAD);
            }
            let raw_off = r.skip(raw_len)?;
            r.align4()?;
            let ns = total / group;
            let scale_elem = match st {
                0 => 4,
                1 => 2,
                _ => return Err(BAD),
            };
            let scale_len = ns.checked_mul(scale_elem).ok_or(BAD)?;
            if scale_len > MAX_TENSOR_BYTES {
                return Err(BAD);
            }
            let scale_off = r.skip(scale_len)?;
            t.insert(
                k,
                (
                    dims,
                    TensorMeta::Int {
                        bits,
                        group,
                        row,
                        raw_off,
                        raw_len,
                        scale_off,
                        scale_len,
                        st,
                    },
                ),
            );
        }

        let n_pieces = r.u32()?;
        if n_pieces > MAX_PIECES || (n_pieces as u64) * 2 > r.remaining() {
            return Err(BAD);
        }
        let mut pieces = Vec::with_capacity(n_pieces);
        for _ in 0..n_pieces {
            pieces.push(r.str()?);
        }
        Ok(Tensors {
            cfg,
            text,
            t,
            src: r.into_source(),
            pieces,
        })
    }

    pub(crate) fn c(&self, k: &str, lo: usize, hi: usize) -> R<usize> {
        let v = *self.cfg.get(k).ok_or(SETTING)?;
        usize::try_from(v)
            .ok()
            .filter(|v| (lo..=hi).contains(v))
            .ok_or(SETTING)
    }

    fn get(&mut self, k: &str) -> R<(Vec<usize>, Vec<f32>)> {
        let (d, v) = self.take(k)?;
        let v = v.f32(&d);
        Ok((d, v))
    }

    pub(crate) fn vec(&mut self, k: &str, n: usize) -> R<Vec<f32>> {
        let v = self.get(k)?.1;
        if v.len() == n { Ok(v) } else { Err(SHAPE) }
    }

    fn vec_in(&mut self, k: &str, lo: usize, hi: usize) -> R<Vec<f32>> {
        let v = self.get(k)?.1;
        if (lo..=hi).contains(&v.len()) {
            Ok(v)
        } else {
            Err(SHAPE)
        }
    }

    pub(crate) fn scalar(&mut self, k: &str) -> R<f32> {
        Ok(self.vec(k, 1)?[0])
    }

    pub(crate) fn take(&mut self, k: &str) -> R<(Vec<usize>, Data<'a>)> {
        let (dims, meta) = self.t.remove(k).ok_or(MISSING)?;
        let data = match meta {
            TensorMeta::F32 { off, len } => {
                if !len.is_multiple_of(4) {
                    return Err(BAD);
                }
                let raw = self.src.read_slice(off, len)?;
                let v: Vec<f32> = raw
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&c| f32::from_le_bytes(c))
                    .collect();
                if !v.iter().all(|x| x.is_finite()) {
                    return Err(BAD);
                }
                Data::F32(v)
            }
            TensorMeta::Int {
                bits,
                group,
                row,
                raw_off,
                raw_len,
                scale_off,
                scale_len,
                st,
            } => {
                let raw = self.src.read_slice(raw_off, raw_len)?;
                let sraw = self.src.read_slice(scale_off, scale_len)?;
                let scale: Vec<f32> = if st == 1 {
                    sraw.as_chunks::<2>()
                        .0
                        .iter()
                        .map(|&c| f16_to_f32(u16::from_le_bytes(c)))
                        .collect()
                } else {
                    sraw.as_chunks::<4>()
                        .0
                        .iter()
                        .map(|&c| f32::from_le_bytes(c))
                        .collect()
                };
                if !scale.iter().all(|x| x.is_finite()) {
                    return Err(BAD);
                }
                Data::Int(Ints {
                    bits,
                    group,
                    row,
                    scale,
                    raw,
                })
            }
        };
        Ok((dims, data))
    }

    pub(crate) fn has(&self, k: &str) -> bool {
        self.t.contains_key(k)
    }

    pub(crate) fn linear(&mut self, k: &str, bias: bool, n: Option<usize>, kk: usize) -> R<Linear> {
        let b = bias.then(|| format!("{k}.bias"));
        self.linear_named(&format!("{k}.weight"), b.as_deref(), n, kk)
    }

    pub(crate) fn conv_linear(&mut self, k: &str, cout: usize, cin: usize) -> R<Linear> {
        let kk = 9 * cin;
        let (d, data) = self.take(&format!("{k}.weight"))?;
        if d.first() != Some(&cout) || d[1..].iter().product::<usize>() != kk {
            return Err(SHAPE);
        }
        let b = Some(self.vec(&format!("{k}.bias"), cout)?);
        let perm = |p: usize| (p % cin) * 9 + p / cin;
        let w = match data {
            Data::Int(q) if q.row == kk && q.group == kk && kk.is_multiple_of(16) => {
                Weight::Int(Quant::new(
                    cout,
                    kk,
                    kk,
                    q.bits == 4,
                    |j, p| q.code(j, perm(p)),
                    |j, _| q.scale(j, 0),
                ))
            }
            data => {
                let v = data.f32(&d);
                let pv: Vec<f32> = (0..cout * kk)
                    .map(|i| v[(i / kk) * kk + perm(i % kk)])
                    .collect();
                Weight::F32(Packed::from_rows(&pv, cout, kk))
            }
        };
        Ok(Linear { w, b })
    }

    #[cold]
    fn linear_named(
        &mut self,
        name: &str,
        bias: Option<&str>,
        n: Option<usize>,
        kk: usize,
    ) -> R<Linear> {
        let (d, data) = self.take(name)?;
        let rows = *d.first().ok_or(SHAPE)?;
        let cols: usize = d[1..].iter().product();
        if rows == 0 || n.is_some_and(|n| n != rows) || cols != kk || kk == 0 {
            return Err(SHAPE);
        }
        let b = match bias {
            Some(k) => Some(self.vec(k, rows)?),
            None => None,
        };
        let w = match data {
            Data::Int(q) if q.row == kk && q.group.is_multiple_of(16) => Weight::Int(Quant::new(
                rows,
                kk,
                q.group,
                q.bits == 4,
                |j, p| q.code(j, p),
                |j, c| q.scale(j, c * q.group),
            )),
            data => Weight::F32(Packed::from_rows(&data.f32(&d), rows, kk)),
        };
        Ok(Linear { w, b })
    }
}

// ---------------------------------------------------------------------------------------------- Zipformer2 blocks

#[inline(always)]
fn swoosh_l(x: &mut [f32]) {
    swoosh_inplace(x, 4.0, 0.035);
}

#[inline(always)]
fn swoosh_r(x: &mut [f32]) {
    swoosh_inplace(x, 1.0, 0.313_261_7);
}

struct BiasNorm {
    bias: Vec<f32>,
    scale: f32,
}

impl BiasNorm {
    fn load(w: &mut Tensors, k: &str, dim: usize) -> R<BiasNorm> {
        Ok(BiasNorm {
            bias: w.vec(&format!("{k}.bias"), dim)?,
            scale: exp(w.scalar(&format!("{k}.log_scale"))?),
        })
    }

    fn apply(&self, x: &mut [f32]) {
        let d = self.bias.len();
        let inv_d = 1.0 / d as f32;
        for r in x.chunks_exact_mut(d) {
            let ms = sum_diff_sq(r, &self.bias) * inv_d;
            let s = self.scale / ms.max(1e-12).sqrt();
            r.iter_mut().for_each(|v| *v *= s);
        }
    }
}

fn bypass(orig: &[f32], x: &mut [f32], scale: &[f32]) {
    let d = scale.len();
    for (xr, or) in x.chunks_exact_mut(d).zip(orig.chunks_exact(d)) {
        for ((v, o), s) in xr.iter_mut().zip(or).zip(scale) {
            *v = o + (*v - o) * s;
        }
    }
}

const RB: usize = 64;

fn add_rows(
    x: &mut [f32],
    t: usize,
    work: usize,
    f: impl Fn(&[f32], usize, usize) -> Vec<f32> + Sync,
) {
    let d = x.len() / t;
    let rb = crate::par::block_rows(t, RB);
    crate::par::chunks_mut(x, rb * d, work, |b, xo| {
        let y = f(xo, b * rb, xo.len() / d);
        add(xo, &y);
        give(y);
    });
}

#[inline(always)]
fn add(x: &mut [f32], y: &[f32]) {
    x.iter_mut().zip(y).for_each(|(a, b)| *a += b);
}

fn rel_pe(v: f32, dim: usize, out: &mut [f32]) {
    let cl = (dim as f32).sqrt();
    let xc = cl * v.signum() * ((v.abs() + cl).ln() - cl.ln());
    let ls = dim as f32 / (2.0 * core::f32::consts::PI);
    let a = (xc / ls).atan();
    for f in 0..dim / 2 {
        let (s, c) = (a * (f + 1) as f32).sin_cos();
        out[2 * f] = c;
        out[2 * f + 1] = s;
    }
    out[dim - 1] = 1.0;
}

struct FeedForward {
    inp: Linear,
    out: Linear,
}

impl FeedForward {
    fn add_to(&self, x: &mut [f32], t: usize) {
        let k = x.len() / t;
        add_rows(x, t, 2 * t * k * self.inp.n(), |xb, _, r| {
            let mut h = self.inp.apply(xb, r);
            swoosh_l(&mut h);
            let o = self.out.apply(&h, r);
            give(h);
            o
        });
    }
}

fn cat_cache(cache: Option<&mut Vec<f32>>, new: Vec<f32>) -> Vec<f32> {
    match cache {
        None => new,
        Some(c) => {
            let keep = c.len();
            let mut all = core::mem::take(c);
            all.extend_from_slice(&new);
            *c = all[all.len() - keep..].to_vec();
            all
        }
    }
}

struct AttnWeights {
    in_proj: Linear,
    pos: Linear,
    heads: usize,
    qd: usize,
    pd: usize,
}

impl AttnWeights {
    fn apply(
        &self,
        x: &[f32],
        t: usize,
        keys: Option<&mut Vec<f32>>,
        left: usize,
        masked: &[bool],
        pe: &[f32],
    ) -> Vec<f32> {
        let (h, qd, pd) = (self.heads, self.qd, self.pd);
        let y = self.in_proj.apply(x, t);
        let w = y.len() / t;
        let qdim = h * qd;
        let mut k = zeros(t * qdim);
        for i in 0..t {
            k[i * qdim..(i + 1) * qdim].copy_from_slice(&y[i * w + qdim..i * w + 2 * qdim]);
        }
        let k = cat_cache(keys, k);
        let tk = left + t;
        let np = left + 2 * t - 1;
        let p = self.pos.apply(pe, np);
        let mut out = zeros(h * t * tk);
        crate::par::chunks_mut(&mut out, t * tk, h * t * tk * (qd + pd), |hh, out| {
            let (mut qh, mut pt) = (zeros(t * qd), zeros(pd * np));
            for i in 0..t {
                qh[i * qd..(i + 1) * qd]
                    .copy_from_slice(&y[i * w + hh * qd..i * w + (hh + 1) * qd]);
            }
            let sc = gemm_attn_qk(&qh, t, &k, tk, qd, qdim, hh * qd);
            out.copy_from_slice(&sc);
            give(sc);
            for n in 0..np {
                for c in 0..pd {
                    pt[c * np + n] = p[n * h * pd + hh * pd + c];
                }
            }
            for i in 0..t {
                let row = &mut out[i * tk..(i + 1) * tk];
                let n0 = t - 1 - i;
                for c in 0..pd {
                    let pq = y[i * w + 2 * qdim + hh * pd + c];
                    row.iter_mut()
                        .zip(&pt[c * np + n0..c * np + n0 + tk])
                        .for_each(|(r, v)| *r += pq * v);
                }
                for (r, &m) in row.iter_mut().zip(masked) {
                    if m {
                        *r = -1000.0;
                    }
                }
                softmax_inplace(row);
            }
            [qh, pt].into_iter().for_each(give);
        });
        [y, k, p].into_iter().for_each(give);
        out
    }
}

fn weighted(wts: &[f32], heads: usize, t: usize, tk: usize, v: &[f32], d: usize) -> Vec<f32> {
    let vd = v.len() / tk;
    let mut out = zeros(t * heads * d);
    let per_head = crate::par::map(heads, heads * t * tk * d, |hh| {
        gemm_attn_wv(
            &wts[hh * t * tk..(hh + 1) * t * tk],
            t,
            tk,
            v,
            d,
            vd,
            hh * d,
        )
    });
    for (hh, o) in per_head.iter().enumerate() {
        for i in 0..t {
            out[i * heads * d + hh * d..i * heads * d + (hh + 1) * d]
                .copy_from_slice(&o[i * d..(i + 1) * d]);
        }
    }
    per_head.into_iter().for_each(give);
    out
}

struct SelfAttn {
    inp: Linear,
    out: Linear,
    heads: usize,
}

impl SelfAttn {
    fn add_to(
        &self,
        x: &mut [f32],
        t: usize,
        wts: &[f32],
        tk: usize,
        cache: Option<&mut Vec<f32>>,
    ) {
        let v = cat_cache(cache, self.inp.apply(x, t));
        let d = self.inp.n() / self.heads;
        let o = weighted(wts, self.heads, t, tk, &v, d);
        let k = o.len() / t;
        add_rows(x, t, t * k * self.out.n(), |_, r0, r| {
            self.out.apply(&o[r0 * k..(r0 + r) * k], r)
        });
        give(v);
        give(o);
    }
}

struct NonlinAttn {
    inp: Linear,
    out: Linear,
    hid: usize,
}

impl NonlinAttn {
    fn add_to(
        &self,
        x: &mut [f32],
        t: usize,
        wts: &[f32],
        tk: usize,
        cache: Option<&mut Vec<f32>>,
    ) {
        let hid = self.hid;
        let z = self.inp.apply(x, t);
        let mut xs = zeros(t * hid);
        crate::par::chunks_mut(&mut xs, 64 * hid, t * hid * 16, |b, o| {
            vector(
                #[inline(always)]
                || {
                    for (i, row) in o.chunks_exact_mut(hid).enumerate() {
                        let r = &z[(b * 64 + i) * 3 * hid..(b * 64 + i + 1) * 3 * hid];
                        for c in 0..hid {
                            row[c] = r[hid + c] * tanh(r[c]);
                        }
                    }
                },
            );
        });
        let xs = cat_cache(cache, xs);
        let o = weighted(&wts[..t * tk], 1, t, tk, &xs, hid);
        add_rows(x, t, t * hid * self.out.n(), |_, r0, r| {
            let mut ob = copy(&o[r0 * hid..(r0 + r) * hid]);
            for (i, row) in ob.chunks_exact_mut(hid).enumerate() {
                let zr = &z[(r0 + i) * 3 * hid + 2 * hid..(r0 + i + 1) * 3 * hid];
                row.iter_mut().zip(zr).for_each(|(v, z)| *v *= z);
            }
            let y = self.out.apply(&ob, r);
            give(ob);
            y
        });
        [z, xs, o].into_iter().for_each(give);
    }
}

struct Conv {
    inp: Linear,
    causal_w: Vec<f32>,
    causal_b: Vec<f32>,
    chunk_w: Vec<f32>,
    chunk_b: Vec<f32>,
    scale: Vec<f32>,
    out: Linear,
    dim: usize,
    kernel: usize,
}

impl Conv {
    fn add_to(&self, x: &mut [f32], t: usize, cache: Option<&mut Vec<f32>>) {
        let (d, k) = (self.dim, self.kernel);
        let lp = k / 2;
        let mut g = zeros(t * d);
        let rb = crate::par::block_rows(t, RB);
        crate::par::chunks_mut(&mut g, rb * d, 2 * t * d * d, |b, o| {
            let r = o.len() / d;
            let z = self.inp.apply(&x[b * rb * d..(b * rb + r) * d], r);
            vector(
                #[inline(always)]
                || {
                    for (row, z) in o.chunks_exact_mut(d).zip(z.chunks_exact(2 * d)) {
                        for c in 0..d {
                            row[c] = z[c] * sigmoid(z[d + c]);
                        }
                    }
                },
            );
            give(z);
        });
        let mut pad = match &cache {
            Some(c) => copy(c),
            None => zeros(lp * d),
        };
        pad.extend_from_slice(&g);
        if let Some(c) = cache {
            *c = pad[pad.len() - lp * d..].to_vec();
        }
        let half = lp + 1;
        add_rows(x, t, t * d * (half + k + d), |_, r0, rows| {
            let mut yo = zeros(rows * d);
            let mut b = vec![0.0; d];
            for i in r0..r0 + rows {
                let a = &mut yo[(i - r0) * d..(i - r0 + 1) * d];
                taps(
                    a,
                    Some(&self.causal_b),
                    (0..half).map(|u| {
                        (
                            &self.causal_w[u * d..(u + 1) * d],
                            &pad[(i + u) * d..(i + u + 1) * d],
                        )
                    }),
                );
                let (u0, u1) = (lp.saturating_sub(i), k.min(t + lp - i));
                taps(
                    &mut b,
                    Some(&self.chunk_b),
                    (u0..u1).map(|u| {
                        (
                            &self.chunk_w[u * d..(u + 1) * d],
                            &g[(i + u - lp) * d..(i + u - lp + 1) * d],
                        )
                    }),
                );
                let (l, r) = if t < k {
                    (Some(i), Some(k - t + i))
                } else {
                    ((i < k).then_some(i), (i >= t - k).then(|| i - (t - k)))
                };
                let row = |j: Option<usize>, half: usize| {
                    j.map(|j| &self.scale[(half * k + j) * d..(half * k + j + 1) * d])
                };
                let (le, re) = (row(l, 0), row(r, 1));
                match (le, re) {
                    (None, None) => {
                        for c in 0..d {
                            a[c] += b[c];
                        }
                    }
                    (Some(le), None) => {
                        for c in 0..d {
                            a[c] += b[c] * (1.0 + le[c]);
                        }
                    }
                    (None, Some(re)) => {
                        for c in 0..d {
                            a[c] += b[c] * (1.0 + re[c]);
                        }
                    }
                    (Some(le), Some(re)) => {
                        for c in 0..d {
                            a[c] += b[c] * (1.0 + le[c] + re[c]);
                        }
                    }
                }
            }
            swoosh_r(&mut yo);
            let y = self.out.apply(&yo, rows);
            give(yo);
            y
        });
        give(g);
        give(pad);
    }
}

#[derive(Clone)]
pub struct LayerState {
    key: Vec<f32>,
    nonlin: Vec<f32>,
    val1: Vec<f32>,
    val2: Vec<f32>,
    conv1: Vec<f32>,
    conv2: Vec<f32>,
}

struct Layer {
    attn: AttnWeights,
    ff1: FeedForward,
    ff2: FeedForward,
    ff3: FeedForward,
    nonlin: NonlinAttn,
    sa1: SelfAttn,
    sa2: SelfAttn,
    conv1: Conv,
    conv2: Conv,
    norm: BiasNorm,
    bypass: Vec<f32>,
    bypass_mid: Vec<f32>,
}

impl Layer {
    fn forward(
        &self,
        x: &mut [f32],
        t: usize,
        st: Option<&mut LayerState>,
        left: usize,
        masked: &[bool],
        pe: &[f32],
    ) {
        let orig = copy(x);
        let tk = left + t;
        let (mut key, mut nl, mut v1, mut v2, mut c1, mut c2) =
            (None, None, None, None, None, None);
        if let Some(s) = st {
            key = Some(&mut s.key);
            nl = Some(&mut s.nonlin);
            v1 = Some(&mut s.val1);
            v2 = Some(&mut s.val2);
            c1 = Some(&mut s.conv1);
            c2 = Some(&mut s.conv2);
        }
        let w = self.attn.apply(x, t, key, left, masked, pe);
        self.ff1.add_to(x, t);
        self.nonlin.add_to(x, t, &w, tk, nl);
        self.sa1.add_to(x, t, &w, tk, v1);
        self.conv1.add_to(x, t, c1);
        self.ff2.add_to(x, t);
        let d = x.len() / t;
        let rb = crate::par::block_rows(t, RB);
        crate::par::chunks_mut(x, rb * d, 8 * t * d, |b, xo| {
            bypass(
                &orig[b * rb * d..b * rb * d + xo.len()],
                xo,
                &self.bypass_mid,
            )
        });
        self.sa2.add_to(x, t, &w, tk, v2);
        self.conv2.add_to(x, t, c2);
        self.ff3.add_to(x, t);
        crate::par::chunks_mut(x, rb * d, 8 * t * d, |b, xo| {
            self.norm.apply(xo);
            bypass(&orig[b * rb * d..b * rb * d + xo.len()], xo, &self.bypass);
        });
        give(orig);
        give(w);
    }
}

struct Stack {
    layers: Vec<Layer>,
    dim: usize,
    ds: usize,
    down: Vec<f32>,
    combine: Vec<f32>,
}

fn softmax_vec(b: &[f32]) -> Vec<f32> {
    let mut out = b.to_vec();
    softmax_inplace(&mut out);
    out
}

fn downsample(x: &[f32], t: usize, d: usize, w: &[f32]) -> (Vec<f32>, usize) {
    let ds = w.len();
    let dt = t.div_ceil(ds);
    let mut out = zeros(dt * d);
    for i in 0..dt {
        for (k, wk) in w.iter().enumerate() {
            let s = (i * ds + k).min(t - 1);
            out[i * d..(i + 1) * d]
                .iter_mut()
                .zip(&x[s * d..(s + 1) * d])
                .for_each(|(o, v)| *o += wk * v);
        }
    }
    (out, dt)
}

impl Stack {
    fn forward(
        &self,
        x: &mut Vec<f32>,
        t: usize,
        st: Option<&mut [LayerState]>,
        left_full: usize,
        masked_full: &[bool],
        pos_dim: usize,
    ) {
        let d = self.dim;
        let left = left_full / self.ds;
        let mut masked: Vec<bool> = (0..left)
            .map(|j| masked_full.get(j * self.ds).copied().unwrap_or(false))
            .collect();
        if self.ds == 1 {
            masked.resize(left + t, false);
            run_layers(&self.layers, x, t, st, left, &masked, pos_dim);
            return;
        }
        let orig = copy(x);
        let (mut y, dt) = downsample(x, t, d, &self.down);
        masked.resize(left + dt, false);
        run_layers(&self.layers, &mut y, dt, st, left, &masked, pos_dim);
        let mut up = zeros(t * d);
        for i in 0..t {
            up[i * d..(i + 1) * d].copy_from_slice(&y[(i / self.ds) * d..(i / self.ds + 1) * d]);
        }
        bypass(&orig, &mut up, &self.combine);
        give(core::mem::replace(x, up));
        give(orig);
        give(y);
    }
}

fn run_layers(
    layers: &[Layer],
    x: &mut [f32],
    t: usize,
    st: Option<&mut [LayerState]>,
    left: usize,
    masked: &[bool],
    pos_dim: usize,
) {
    let np = left + 2 * t - 1;
    let mut pe = vec![0.0; np * pos_dim];
    crate::par::chunks_mut(&mut pe, 64 * pos_dim, np * pos_dim * 16, |b, o| {
        for (i, row) in o.chunks_exact_mut(pos_dim).enumerate() {
            rel_pe((b * 64 + i) as f32 - (left + t - 1) as f32, pos_dim, row);
        }
    });
    match st {
        Some(s) => layers
            .iter()
            .zip(s.iter_mut())
            .for_each(|(l, s)| l.forward(x, t, Some(s), left, masked, &pe)),
        None => layers
            .iter()
            .for_each(|l| l.forward(x, t, None, left, masked, &pe)),
    }
}

// ---------------------------------------------------------------------------------------------- Zipformer2 front end

struct Embed {
    c0: Linear,
    c1: Linear,
    c2: Linear,
    dw_w: Vec<f32>,
    dw_b: Vec<f32>,
    pw1: Linear,
    pw2: Linear,
    out: Linear,
    norm: BiasNorm,
}

const FW: usize = 19;
const C3: usize = 128;

#[allow(clippy::too_many_arguments)]
fn conv3c<const CIN: usize>(
    x: &[f32],
    t: usize,
    f: usize,
    lin: &Linear,
    st: usize,
    sf: usize,
    pf: usize,
    pad: usize,
) -> (Vec<f32>, usize, usize) {
    let cin = CIN;
    let to = (t - 3) / st + 1;
    let fo = (f + 2 * pf - 3) / sf + 1;
    let tb = ((1 << 18) / (fo * 9 * cin)).max(1);
    let n = lin.n();
    let mut y = zeros((to + 2 * pad) * fo * n);
    crate::par::chunks_mut(
        &mut y[pad * fo * n..(pad + to) * fo * n],
        tb * fo * n,
        to * fo * 9 * cin * n,
        |blk, yo| {
            let (i0, nb) = (blk * tb, yo.len() / (fo * n));
            let mut col = zeros(nb * fo * 9 * cin);
            for i in i0..i0 + nb {
                for j in 0..fo {
                    let row =
                        &mut col[((i - i0) * fo + j) * 9 * cin..((i - i0) * fo + j + 1) * 9 * cin];
                    for a in 0..3 {
                        for b in 0..3 {
                            let (tt, ff) = (i * st + a, (j * sf + b) as isize - pf as isize);
                            let d: &mut [f32; CIN] = (&mut row
                                [(a * 3 + b) * cin..(a * 3 + b + 1) * cin])
                                .try_into()
                                .unwrap();
                            *d = if ff >= 0 && (ff as usize) < f {
                                let s0 = (tt * f + ff as usize) * cin;
                                x[s0..s0 + cin].try_into().unwrap()
                            } else {
                                [0.0; CIN]
                            };
                        }
                    }
                }
            }
            let mut yb = lin.apply(&col, nb * fo);
            swoosh_r(&mut yb);
            yo.copy_from_slice(&yb);
            give(col);
            give(yb);
        },
    );
    (y, to, fo)
}

impl Embed {
    fn convs(&self, feats: &[f32], t: usize, pad: usize) -> (Vec<f32>, usize) {
        let (x0, t, f) = conv3c::<1>(feats, t, 80, &self.c0, 1, 1, 1, 0);
        let (x1, t, f) = conv3c::<8>(&x0, t, f, &self.c1, 2, 2, 0, 0);
        give(x0);
        let (x, t, _) = conv3c::<32>(&x1, t, f, &self.c2, 1, 2, 0, pad);
        give(x1);
        (x, t)
    }

    fn convnext(&self, rows: &[f32], t_in: usize) -> Vec<f32> {
        let t = t_in - 6;
        let row = FW * C3;
        let tb = (RB / FW).max(1);
        let mut z = zeros(t * row);
        let work = t * FW * (2 * C3 * self.pw1.n() + 49 * C3);
        crate::par::chunks_mut(&mut z, tb * row, work, |blk, zo| {
            let (i0, nb) = (blk * tb, zo.len() / row);
            let mut y = zeros(nb * row);
            for i in i0..i0 + nb {
                for f in 0..FW {
                    let a = &mut y[(i - i0) * row + f * C3..(i - i0) * row + (f + 1) * C3];
                    let (f0, f1) = (3usize.saturating_sub(f), 7.min(FW + 3 - f));
                    let tap = |dt: usize, df: usize| {
                        let ff = f + df - 3;
                        (
                            &self.dw_w[(dt * 7 + df) * C3..(dt * 7 + df + 1) * C3],
                            &rows[(i + dt) * row + ff * C3..(i + dt) * row + (ff + 1) * C3],
                        )
                    };
                    taps(
                        a,
                        Some(&self.dw_b),
                        (0..7)
                            .flat_map(|dt| (f0..f1).map(move |df| (dt, df)))
                            .map(|(dt, df)| tap(dt, df)),
                    );
                }
            }
            let mut h = self.pw1.apply(&y, nb * FW);
            swoosh_l(&mut h);
            let mut zb = self.pw2.apply(&h, nb * FW);
            add(&mut zb, &rows[(3 + i0) * row..(3 + i0 + nb) * row]);
            zo.copy_from_slice(&zb);
            [y, h, zb].into_iter().for_each(give);
        });
        z
    }

    fn finish(&self, x: &[f32], t: usize) -> Vec<f32> {
        let mut y = self.out.apply(x, t);
        self.norm.apply(&mut y);
        y
    }
}

// ---------------------------------------------------------------------------------------------- model

#[derive(Clone, Copy, Debug)]
pub struct Token {
    pub id: u32,
    pub frame: u32,
    pub logp: f32,
}

struct Joiner {
    enc: Linear,
    dec: Linear,
    out: Vec<(Linear, Vec<u32>)>,
}

pub const HEAD_K: usize = 50;

struct Head {
    e: Linear,
    pos: Vec<f32>,
    att: Linear,
    d: Linear,
    out0: Linear,
    out2: Linear,
}

impl Head {
    fn load(w: &mut Tensors, enc_dim: usize, dec_dim: usize) -> R<Option<Head>> {
        if !w.has("eou_head.e.0.weight") {
            return Ok(None);
        }
        let e = w.linear("eou_head.e.0", true, None, enc_dim)?;
        let hd = e.n();
        let d = w.linear("eou_head.d.0", true, None, dec_dim)?;
        let out0 = w.linear("eou_head.out.0", true, None, 2 * hd + d.n())?;
        Ok(Some(Head {
            pos: w.vec("eou_head.pos", HEAD_K * hd)?,
            att: w.linear("eou_head.att", true, Some(1), hd)?,
            out2: w.linear("eou_head.out.2", true, None, out0.n())?,
            e,
            d,
            out0,
        }))
    }

    fn prob(&self, enc: &[f32], valid: usize, dec: &[f32]) -> f32 {
        let k = HEAD_K;
        let valid = valid.clamp(1, k);
        let d = enc.len() / k;
        let mut h = self.e.apply(&enc[(k - valid) * d..], valid);
        gelu_inplace(&mut h);
        let hd = h.len() / valid;
        for (i, row) in h.chunks_exact_mut(hd).enumerate() {
            let p = &self.pos[(k - valid + i) * hd..(k - valid + i + 1) * hd];
            row.iter_mut().zip(p).for_each(|(a, b)| *a += b);
        }
        let mut sc = self.att.apply(&h, valid);
        softmax_inplace(&mut sc);
        let mut x = vec![0.0; 2 * hd];
        for (i, row) in h.chunks_exact(hd).enumerate() {
            let w = sc[i];
            row.iter().enumerate().for_each(|(j, v)| x[j] += w * v);
        }
        x[hd..].copy_from_slice(&h[(valid - 1) * hd..]);
        give(h);
        give(sc);

        let mut dd = self.d.apply(dec, 1);
        gelu_inplace(&mut dd);
        x.extend_from_slice(&dd);
        give(dd);
        let mut y = self.out0.apply(&x, 1);
        gelu_inplace(&mut y);
        let out = self.out2.apply(&y, 1);
        let p = sigmoid(out[0]);
        give(y);
        give(out);
        p
    }
}

struct Lstm {
    ih: Linear,
    hh: Linear,
    proj: Linear,
    gate: f32,
    hidden: usize,
}

impl Lstm {
    fn step(&self, x: &[f32], h: &mut [f32], c: &mut [f32]) {
        let n = self.hidden;
        let mut g = self.ih.apply(x, 1);
        let r = self.hh.apply(h, 1);
        g.iter_mut().zip(&r).for_each(|(a, b)| *a += b);
        vector(
            #[inline(always)]
            || {
                for j in 0..n {
                    let (i, f, gg, o) = (
                        sigmoid(g[j]),
                        sigmoid(g[n + j]),
                        tanh(g[2 * n + j]),
                        sigmoid(g[3 * n + j]),
                    );
                    c[j] = f * c[j] + i * gg;
                    h[j] = o * tanh(c[j]);
                }
            },
        );
        give(g);
        give(r);
    }
}

const NO_TOKEN: u32 = u32::MAX;
const MAX_CONTEXT: usize = 16;

/// Fixed-capacity sliding token context (`<= 16` tokens) avoiding unbounded growth and heap copies during beam search.
#[derive(Clone, Copy, Debug)]
struct DecCtx {
    buf: [u32; MAX_CONTEXT],
    len: u8,
}

impl DecCtx {
    fn new(context: usize) -> Self {
        debug_assert!(context <= MAX_CONTEXT);
        let mut buf = [NO_TOKEN; MAX_CONTEXT];
        if context > 0 {
            buf[context - 1] = 0;
        }
        DecCtx {
            buf,
            len: context as u8,
        }
    }

    #[inline]
    fn push(&mut self, id: u32) {
        let n = self.len as usize;
        if n > 0 {
            self.buf.copy_within(1..n, 0);
            self.buf[n - 1] = id;
        }
    }

    #[inline]
    fn as_slice(&self) -> &[u32] {
        &self.buf[..self.len as usize]
    }
}

enum Emb {
    F32(Vec<f32>, usize),
    I8 { q: Vec<i8>, s: Vec<f32>, d: usize },
}

impl Emb {
    fn row(&self, id: u32) -> Vec<f32> {
        let d = match self {
            Emb::F32(_, d) | Emb::I8 { d, .. } => *d,
        };
        let mut out = vec![0.0; d];
        self.row_into(id, &mut out);
        out
    }

    fn row_into(&self, id: u32, out: &mut [f32]) {
        if id == NO_TOKEN {
            let d = match self {
                Emb::F32(_, d) | Emb::I8 { d, .. } => *d,
            };
            out[..d].fill(0.0);
            return;
        }
        let id = id as usize;
        match self {
            Emb::F32(v, d) => out[..*d].copy_from_slice(&v[id * d..(id + 1) * d]),
            Emb::I8 { q, s, d } => {
                let sc = s[id];
                for (o, &c) in out[..*d].iter_mut().zip(&q[id * d..(id + 1) * d]) {
                    *o = c as f32 * sc;
                }
            }
        }
    }
}

#[derive(Default)]
struct IhCache {
    ids: Vec<u32>,
    rows: Vec<Vec<f32>>,
}

impl IhCache {
    const MAX: usize = 64;

    fn has(&self, id: u32) -> bool {
        self.ids.contains(&id)
    }

    fn get(&self, id: u32) -> &[f32] {
        &self.rows[self.ids.iter().position(|&i| i == id).expect("cached")]
    }

    fn put(&mut self, id: u32, row: &[f32]) {
        if self.ids.len() == Self::MAX {
            self.ids.remove(0);
            self.rows.remove(0);
        }
        self.ids.push(id);
        self.rows.push(row.to_vec());
    }
}

const TDT_MAX_SYM: usize = 5;

#[derive(Clone)]
pub struct Hyp {
    dec: Decoding,
    logp: f32,
    toks: Vec<Token>,
    pending: bool,
    ctx: u32,
}

struct DecConv2 {
    k2: usize,
    dw_w: Vec<f32>,
    dw_b: Vec<f32>,
    lin_in: Linear,
    lin_out: Linear,
    gate: f32,
}

pub struct Model {
    pub(crate) fbank: Fbank,
    head: Option<Head>,
    embed: Option<Embed>,
    stacks: Vec<Stack>,
    out_down: Vec<f32>,
    zap: Option<crate::zapformer::ZapEncoder>,
    lang_vec: Vec<Vec<f32>>,
    lang_dec: Vec<Vec<f32>>,
    dec_emb: Emb,
    dec_conv: Vec<f32>,
    dec_conv2: Option<DecConv2>,
    dec_dim: usize,
    context: usize,
    joiner: Joiner,
    lstm: Option<Lstm>,
    dur: Option<Linear>,
    pos_dim: usize,
    pub left: usize,
    pub chunk: usize,
    pub pieces: Vec<String>,
    pub langs: Vec<LangInfo>,
    pub vad_on: f32,
    pub vad_off: f32,
}

pub struct LangInfo {
    pub code: String,
    pub full_stop: char,
    pub quotes: Option<(char, char)>,
    pub own: String,
    pub units: Units,
    pub ends: String,
    pub trim: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Units {
    Word,
    Char,
    Khmer,
}

impl LangInfo {
    pub(crate) fn new(code: &str) -> LangInfo {
        LangInfo {
            code: code.into(),
            full_stop: '.',
            quotes: None,
            own: String::new(),
            units: Units::Word,
            ends: String::new(),
            trim: String::new(),
        }
    }
}

#[cold]
fn file_langs(w: &Tensors, n: usize) -> R<Vec<LangInfo>> {
    let one = |k: usize, key: &str| {
        w.text
            .get(&format!("lang.{k}.{key}"))
            .and_then(|s| s.chars().next())
    };
    (0..n)
        .map(|k| {
            let code = w
                .text
                .get(&format!("lang.{k}"))
                .filter(|c| !c.is_empty())
                .ok_or(SETTING)?;
            let mut l = LangInfo::new(code);
            l.full_stop = one(k, "full_stop").unwrap_or('.');
            l.quotes = w.text.get(&format!("lang.{k}.quotes")).and_then(|q| {
                let mut c = q.chars();
                Some((c.next()?, c.next()?))
            });
            l.own = w
                .text
                .get(&format!("lang.{k}.own"))
                .cloned()
                .unwrap_or_default();
            if w.cfg
                .get(&format!("lang.{k}.syllables"))
                .is_some_and(|&v| v != 0)
            {
                l.units = Units::Khmer;
            }
            match w.text.get(&format!("lang.{k}.units")).map(String::as_str) {
                Some("char") => l.units = Units::Char,
                Some("khmer") => l.units = Units::Khmer,
                Some("word") => l.units = Units::Word,
                Some(_) => return Err("model file: unknown lang.K.units"),
                None => {}
            }
            l.ends = w
                .text
                .get(&format!("lang.{k}.ends"))
                .cloned()
                .unwrap_or_default();
            l.trim = w
                .text
                .get(&format!("lang.{k}.trim"))
                .cloned()
                .unwrap_or_default();
            Ok(l)
        })
        .collect()
}

impl Model {
    #[cold]
    pub fn from_bytes(b: &[u8]) -> Result<Model, &'static str> {
        Self::from_tensors(Tensors::parse(b)?)
    }

    #[cold]
    pub fn from_file(path: &std::path::Path) -> Result<Model, &'static str> {
        let file = std::fs::File::open(path).map_err(|_| "model file: cannot open")?;
        Self::from_tensors(Tensors::parse_file(file)?)
    }

    #[cold]
    fn from_tensors(mut w: Tensors<'_>) -> Result<Model, &'static str> {
        let left = w.c("left_context", 0, 1024)?;
        let chunk = w.c("chunk", 1, 512)?;
        let context = w.c("context", 1, 16)?;
        let is_zap = w.text.get("arch").map(String::as_str) == Some("zapformer")
            || w.cfg.get("arch") == Some(&1);
        let (embed, stacks, out_down, zap, d0, enc_dim, pos_dim) = if is_zap {
            let z = crate::zapformer::ZapEncoder::load(&mut w)?;
            let (d0, enc_dim) = (z.d0, z.enc_dim);
            (None, Vec::new(), Vec::new(), Some(z), d0, enc_dim, 0usize)
        } else {
            let ns = w.c("n_stacks", 1, 16)?;
            let pos_dim = w.c("pos_dim", 2, 1024)?;
            let mut stacks: Vec<Stack> = Vec::with_capacity(ns);
            for s in 0..ns {
                let g = |w: &Tensors, k: &str, lo, hi| w.c(&format!("{k}.{s}"), lo, hi);
                let dim = g(&w, "encoder_dim", 4, 4096)?;
                let nl = g(&w, "num_encoder_layers", 1, 64)?;
                let ds = g(&w, "downsampling_factor", 1, 64)?;
                let heads = g(&w, "num_heads", 1, 64)?;
                let qd = g(&w, "query_head_dim", 1, 1024)?;
                let pd = g(&w, "pos_head_dim", 1, 1024)?;
                let kernel = g(&w, "cnn_module_kernel", 1, 255)?;
                let half = kernel / 2 + 1;
                let hid = 3 * dim / 4;
                let base = if ds == 1 {
                    format!("encoder.encoders.{s}")
                } else {
                    format!("encoder.encoders.{s}.encoder")
                };
                let mut layers: Vec<Layer> = Vec::with_capacity(nl);
                for l in 0..nl {
                    let p = format!("{base}.layers.{l}");
                    let ff = |w: &mut Tensors, n: &str| -> R<FeedForward> {
                        let pn = format!("{p}.{n}");
                        let inp = w.linear(&format!("{pn}.in_proj"), true, None, dim)?;
                        let out = w.linear(&format!("{pn}.out_proj"), true, Some(dim), inp.n())?;
                        Ok(FeedForward { inp, out })
                    };
                    let conv = |w: &mut Tensors, n: &str| -> R<Conv> {
                        let pn = format!("{p}.{n}");
                        let sc = w.vec(
                            &format!("{pn}.depthwise_conv.chunkwise_conv_scale"),
                            2 * dim * kernel,
                        )?;
                        let (l_sc, r_sc) = sc.split_at(dim * kernel);
                        let mut scale = transpose_2d(l_sc, dim, kernel);
                        scale.extend(transpose_2d(r_sc, dim, kernel));
                        Ok(Conv {
                            inp: w.linear(&format!("{pn}.in_proj"), true, Some(2 * dim), dim)?,
                            causal_w: transpose_2d(
                                &w.vec(
                                    &format!("{pn}.depthwise_conv.causal_conv.weight"),
                                    dim * half,
                                )?,
                                dim,
                                half,
                            ),
                            causal_b: w
                                .vec(&format!("{pn}.depthwise_conv.causal_conv.bias"), dim)?,
                            chunk_w: transpose_2d(
                                &w.vec(
                                    &format!("{pn}.depthwise_conv.chunkwise_conv.weight"),
                                    dim * kernel,
                                )?,
                                dim,
                                kernel,
                            ),
                            chunk_b: w
                                .vec(&format!("{pn}.depthwise_conv.chunkwise_conv.bias"), dim)?,
                            scale,
                            out: w.linear(&format!("{pn}.out_proj"), true, Some(dim), dim)?,
                            dim,
                            kernel,
                        })
                    };
                    let sa = |w: &mut Tensors, n: &str| -> R<SelfAttn> {
                        let pn = format!("{p}.{n}");
                        let inp = w.linear(&format!("{pn}.in_proj"), true, None, dim)?;
                        if !inp.n().is_multiple_of(heads) {
                            return Err(SHAPE);
                        }
                        let out = w.linear(&format!("{pn}.out_proj"), true, Some(dim), inp.n())?;
                        Ok(SelfAttn { inp, out, heads })
                    };
                    let layer = Layer {
                        attn: AttnWeights {
                            in_proj: w.linear(
                                &format!("{p}.self_attn_weights.in_proj"),
                                true,
                                Some(2 * heads * qd + heads * pd),
                                dim,
                            )?,
                            pos: w.linear(
                                &format!("{p}.self_attn_weights.linear_pos"),
                                false,
                                Some(heads * pd),
                                pos_dim,
                            )?,
                            heads,
                            qd,
                            pd,
                        },
                        ff1: ff(&mut w, "feed_forward1")?,
                        ff2: ff(&mut w, "feed_forward2")?,
                        ff3: ff(&mut w, "feed_forward3")?,
                        nonlin: NonlinAttn {
                            inp: w.linear(
                                &format!("{p}.nonlin_attention.in_proj"),
                                true,
                                Some(3 * hid),
                                dim,
                            )?,
                            out: w.linear(
                                &format!("{p}.nonlin_attention.out_proj"),
                                true,
                                Some(dim),
                                hid,
                            )?,
                            hid,
                        },
                        sa1: sa(&mut w, "self_attn1")?,
                        sa2: sa(&mut w, "self_attn2")?,
                        conv1: conv(&mut w, "conv_module1")?,
                        conv2: conv(&mut w, "conv_module2")?,
                        norm: BiasNorm::load(&mut w, &format!("{p}.norm"), dim)?,
                        bypass: w.vec(&format!("{p}.bypass.bypass_scale"), dim)?,
                        bypass_mid: w.vec(&format!("{p}.bypass_mid.bypass_scale"), dim)?,
                    };
                    if let Some(l0) = layers.first()
                        && (layer.sa1.inp.n() != l0.sa1.inp.n()
                            || layer.sa2.inp.n() != l0.sa2.inp.n())
                    {
                        return Err(SHAPE);
                    }
                    layers.push(layer);
                }
                let (down, combine) = if ds == 1 {
                    (Vec::new(), Vec::new())
                } else {
                    (
                        softmax_vec(&w.vec(&format!("encoder.encoders.{s}.downsample.bias"), ds)?),
                        w.vec(
                            &format!("encoder.encoders.{s}.out_combiner.bypass_scale"),
                            dim,
                        )?,
                    )
                };
                stacks.push(Stack {
                    layers,
                    dim,
                    ds,
                    down,
                    combine,
                });
            }
            let d0 = stacks[0].dim;
            let enc_dim = stacks.iter().map(|s| s.dim).max().unwrap_or(d0);
            let out_down = softmax_vec(&w.vec_in("encoder.downsample_output.bias", 1, 64)?);
            let (od, odata) = w.take("encoder_embed.out.weight")?;
            let ok = FW * C3;
            if od.first() != Some(&d0) || od[1..].iter().product::<usize>() != ok {
                return Err(SHAPE);
            }
            let perm = |p: usize| (p % C3) * FW + p / C3;
            let out_w = match odata {
                Data::Int(q) if q.per_row(ok) => Weight::I8(QuantF::new(
                    d0,
                    ok,
                    |j, p| q.code(j, perm(p)),
                    |j| q.scale(j, 0),
                )),
                data => {
                    let ow = data.f32(&od);
                    let ow2: Vec<f32> = (0..d0 * ok)
                        .map(|i| ow[(i / ok) * ok + perm(i % ok)])
                        .collect();
                    Weight::F32(Packed::from_rows(&ow2, d0, ok))
                }
            };
            let pw1 = w.linear("encoder_embed.convnext.pointwise_conv1", true, None, C3)?;
            let embed = Embed {
                c0: w.conv_linear("encoder_embed.conv.0", 8, 1)?,
                c1: w.conv_linear("encoder_embed.conv.4", 32, 8)?,
                c2: w.conv_linear("encoder_embed.conv.7", C3, 32)?,
                dw_w: transpose_2d(
                    &w.vec("encoder_embed.convnext.depthwise_conv.weight", C3 * 49)?,
                    C3,
                    49,
                ),
                dw_b: w.vec("encoder_embed.convnext.depthwise_conv.bias", C3)?,
                pw2: w.linear(
                    "encoder_embed.convnext.pointwise_conv2",
                    true,
                    Some(C3),
                    pw1.n(),
                )?,
                pw1,
                out: Linear {
                    w: out_w,
                    b: Some(w.vec("encoder_embed.out.bias", d0)?),
                },
                norm: BiasNorm::load(&mut w, "encoder_embed.out_norm", d0)?,
            };
            (Some(embed), stacks, out_down, None, d0, enc_dim, pos_dim)
        };

        let n = w.c("n_langs", 1, 256)?;
        let langs = file_langs(&w, n)?;
        let le = w.get("lang_embed.weight")?.1;
        if le.len() < n * d0 {
            return Err(SHAPE);
        }
        let lang_vec = (0..n).map(|k| le[k * d0..(k + 1) * d0].to_vec()).collect();

        let (dd, demb) = w.take("decoder.embedding.weight")?;
        let dec_dim: usize = dd.get(1..).map_or(0, |r| r.iter().product());
        if dd.len() < 2 || dec_dim == 0 || !dec_dim.is_multiple_of(4) || dd[0] == 0 {
            return Err(SHAPE);
        }
        let dec_emb = match demb {
            Data::Int(q) if q.per_row(dec_dim) => Emb::I8 {
                q: (0..dd[0] * dec_dim)
                    .map(|i| q.code(i / dec_dim, i % dec_dim))
                    .collect(),
                s: (0..dd[0]).map(|r| q.scale(r, 0)).collect(),
                d: dec_dim,
            },
            data => Emb::F32(data.f32(&dd), dec_dim),
        };
        let dec_conv2_k = if w.cfg.contains_key("dec_conv2_k") {
            w.c("dec_conv2_k", 0, 16)?
        } else {
            0
        };
        let k1 = if dec_conv2_k > 1 {
            let k = context.checked_sub(dec_conv2_k - 1).ok_or(SETTING)?;
            if k == 0 || !dec_dim.is_multiple_of(2) {
                return Err(SHAPE);
            }
            k
        } else {
            context
        };
        let dec_conv_raw = w.vec("decoder.conv.weight", dec_dim * 4 * k1)?;
        let dec_conv = if dec_dim.is_multiple_of(4) {
            let ng = dec_dim / 4;
            let mut packed = vec![0.0f32; ng * k1 * 16];
            for g in 0..ng {
                for l in 0..4 {
                    let o = g * 4 + l;
                    for i in 0..4 {
                        for k in 0..k1 {
                            packed[(g * k1 + k) * 16 + i * 4 + l] =
                                dec_conv_raw[(o * 4 + i) * k1 + k];
                        }
                    }
                }
            }
            packed
        } else {
            dec_conv_raw
        };
        let dec_conv2 = if dec_conv2_k > 1 {
            let dw_w = w.vec("decoder.conv2_dw.weight", dec_dim * dec_conv2_k)?;
            let dw_b = w.vec("decoder.conv2_dw.bias", dec_dim)?;
            let lin_in = w.linear("decoder.conv2_in", true, Some(dec_dim), dec_dim)?;
            let lin_out = w.linear("decoder.conv2_out", false, Some(dec_dim), dec_dim / 2)?;
            let gate = w.scalar("decoder.conv2_gate.g")?;
            if !gate.is_finite() {
                return Err(SHAPE);
            }
            Some(DecConv2 {
                k2: dec_conv2_k,
                dw_w,
                dw_b,
                lin_in,
                lin_out,
                gate,
            })
        } else {
            None
        };
        let lang_dec: Vec<Vec<f32>> = if w.has("lang_dec.weight") {
            let ld = w.get("lang_dec.weight")?.1;
            if ld.len() < n * dec_dim {
                return Err(SHAPE);
            }
            (0..n)
                .map(|k| ld[k * dec_dim..(k + 1) * dec_dim].to_vec())
                .collect()
        } else {
            Vec::new()
        };

        let shared = w.c("shared", 0, 1 << 16)?;
        let size = w.c("lang_size", 0, 1 << 16)?;
        let enc = w.linear("joiner.encoder_proj", true, None, enc_dim)?;
        let jdim = enc.n();
        let (jd, jdata) = w.take("joiner.output_linear.weight")?;
        let vocab = jd.first().copied().unwrap_or(0);
        if vocab == 0
            || jd[1..].iter().product::<usize>() != jdim
            || shared + size == 0
            || shared + n * size > vocab
            || vocab > dd[0]
        {
            return Err(SHAPE);
        }
        let jw = match jdata {
            Data::Int(q) if q.per_row(jdim) => Ok(q),
            data => Err(data.f32(&jd)),
        };
        let jb = w.vec("joiner.output_linear.bias", vocab)?;
        let (shared, size) = (shared as u32, size as u32);
        let first_all = w.cfg.get("first_block_all").is_none_or(|&v| v != 0);
        let out = (0..n as u32)
            .map(|k| {
                let mine: BTreeSet<char> = langs[k as usize].own.chars().collect();
                let theirs: BTreeSet<char> = langs
                    .iter()
                    .flat_map(|l| l.own.chars())
                    .filter(|c| !mine.contains(c))
                    .collect();
                let first = if first_all || k == 0 {
                    shared + size
                } else {
                    shared
                };
                let mut ids: Vec<u32> = (0..first).collect();
                if k != 0 {
                    ids.extend(shared + k * size..shared + (k + 1) * size);
                }
                if !theirs.is_empty() {
                    ids.retain(|&i| {
                        !w.pieces
                            .get(i as usize)
                            .is_some_and(|p| p.chars().any(|c| theirs.contains(&c)))
                    });
                }
                let lw = match &jw {
                    Ok(q) => Weight::I8(QuantF::new(
                        ids.len(),
                        jdim,
                        |j, p| q.code(ids[j] as usize, p),
                        |j| q.scale(ids[j] as usize, 0),
                    )),
                    Err(jw) => {
                        let mut rows = Vec::with_capacity(ids.len() * jdim);
                        for &i in &ids {
                            rows.extend_from_slice(&jw[i as usize * jdim..(i as usize + 1) * jdim]);
                        }
                        Weight::F32(Packed::from_rows(&rows, ids.len(), jdim))
                    }
                };
                let b = ids.iter().map(|&i| jb[i as usize]).collect();
                (Linear { w: lw, b: Some(b) }, ids)
            })
            .collect::<Vec<_>>();
        if out.iter().any(|(_, ids)| ids.first() != Some(&0)) {
            return Err(SHAPE);
        }
        let joiner = Joiner {
            enc,
            dec: w.linear("joiner.decoder_proj", true, Some(jdim), dec_dim)?,
            out,
        };
        let dur = if w.has("joiner.duration_linear.weight") {
            Some(w.linear("joiner.duration_linear", true, None, jdim)?)
        } else {
            None
        };
        if dur.as_ref().is_some_and(|d| d.n() < 2) {
            return Err(SHAPE);
        }
        let lstm = if w.has("decoder.lstm.weight_ih_l0") {
            let b2 = w.vec_in("decoder.lstm.bias_hh_l0", 4, 1 << 16)?;
            let hidden = b2.len() / 4;
            if !b2.len().is_multiple_of(4) {
                return Err(SHAPE);
            }
            let b1 = w.vec("decoder.lstm.bias_ih_l0", 4 * hidden)?;
            let mut ih =
                w.linear_named("decoder.lstm.weight_ih_l0", None, Some(4 * hidden), dec_dim)?;
            ih.b = Some(b1.iter().zip(&b2).map(|(a, b)| a + b).collect());
            let hh = w.linear_named("decoder.lstm.weight_hh_l0", None, Some(4 * hidden), hidden)?;
            let proj = w.linear_named("decoder.lstm_proj.weight", None, Some(dec_dim), hidden)?;
            Some(Lstm {
                ih,
                hh,
                proj,
                gate: w.scalar("decoder.lstm_gate_m.g")?,
                hidden,
            })
        } else {
            None
        };
        let head = Head::load(&mut w, enc_dim, dec_dim)?;
        let (vad_on, vad_off) = vad_thresholds(&w.text)?;
        Ok(Model {
            fbank: Fbank::new(),
            head,
            embed,
            stacks,
            out_down,
            zap,
            lang_vec,
            lang_dec,
            dec_emb,
            dec_conv,
            dec_conv2,
            dec_dim,
            context,
            joiner,
            lstm,
            dur,
            pos_dim,
            left,
            chunk,
            pieces: core::mem::take(&mut w.pieces),
            langs,
            vad_on,
            vad_off,
        })
    }

    fn encode(
        &self,
        x: Vec<f32>,
        t: usize,
        mut states: Option<&mut [Vec<LayerState>]>,
        masked: &[bool],
    ) -> (Vec<f32>, usize) {
        let mut outs: Vec<Vec<f32>> = Vec::with_capacity(self.stacks.len());
        let mut cur = x;
        let mut cd = self.stacks[0].dim;
        let left = if states.is_some() { self.left } else { 0 };
        for (s, st) in self.stacks.iter().enumerate() {
            if st.dim != cd {
                let mut y = zeros(t * st.dim);
                let m = st.dim.min(cd);
                for i in 0..t {
                    y[i * st.dim..i * st.dim + m].copy_from_slice(&cur[i * cd..i * cd + m]);
                }
                give(core::mem::replace(&mut cur, y));
                cd = st.dim;
            }
            let ls = states.as_deref_mut().map(|all| &mut all[s][..]);
            st.forward(&mut cur, t, ls, left, masked, self.pos_dim);
            outs.push(copy(&cur));
        }
        let last = self.stacks.len() - 1;
        let mut pieces = vec![(last, 0, self.stacks[last].dim)];
        let mut od = self.stacks[last].dim;
        for i in (0..last).rev() {
            let d = self.stacks[i].dim;
            if d > od {
                pieces.push((i, od, d));
                od = d;
            }
        }
        let mut full = zeros(t * od);
        for i in 0..t {
            let mut o = 0;
            for &(s, a, b) in &pieces {
                let sd = self.stacks[s].dim;
                full[i * od + o..i * od + o + b - a]
                    .copy_from_slice(&outs[s][i * sd + a..i * sd + b]);
                o += b - a;
            }
        }
        let r = downsample(&full, t, od, &self.out_down);
        give(full);
        give(cur);
        outs.into_iter().for_each(give);
        r
    }

    /// Full-context encoder output (frames at 25 Hz x `enc_dim`) for fbank features `(t x 80)`.
    pub fn encode_full(&self, feats: &[f32], t: usize, lang: usize) -> (Vec<f32>, usize) {
        if let Some(z) = &self.zap {
            return z.encode(feats, t, &self.lang_vec[lang], 0, 0);
        }
        let Some(emb) = &self.embed else {
            return (Vec::new(), 0);
        };
        let (mut e, tc) = {
            let (rows, tc) = emb.convs(feats, t, 3);
            let x = emb.convnext(&rows, tc + 6);
            give(rows);
            let fin = emb.finish(&x, tc);
            give(x);
            (fin, tc)
        };
        let lv = &self.lang_vec[lang];
        e.chunks_exact_mut(lv.len()).for_each(|r| add(r, lv));
        self.encode(e, tc, None, &[])
    }

    fn decoder_out(&self, ctx: &[u32], h: &[f32], lang: usize) -> Vec<f32> {
        let mut y = self.decoder_y(ctx);
        if let Some(l) = &self.lstm {
            let p = l.proj.apply(h, 1);
            y.iter_mut().zip(&p).for_each(|(a, b)| *a += l.gate * b);
            give(p);
        }
        if let Some(v) = self.lang_dec.get(lang) {
            add(&mut y, v);
        }
        self.joiner.dec.apply(&y, 1)
    }

    fn advance_batch(&self, decs: &mut [&mut Decoding], ids: &[u32], ihc: &mut IhCache) {
        let n = decs.len();
        if n == 0 {
            return;
        }
        let d = self.dec_dim;
        let mut ys: Vec<f32> = if let Some(c2) = &self.dec_conv2 {
            let mut dws = vec![0.0f32; n * d];
            let mut last_h1s = vec![0.0f32; n * d];
            for (b, (dec, &id)) in decs.iter_mut().zip(ids).enumerate() {
                dec.ctx.push(id);
                self.decoder_conv2_pre(
                    dec.ctx.as_slice(),
                    c2,
                    &mut dws[b * d..(b + 1) * d],
                    &mut last_h1s[b * d..(b + 1) * d],
                );
            }
            let vg = c2.lin_in.apply(&dws, n);
            let half = d / 2;
            let mut mids = vec![0.0f32; n * half];
            for b in 0..n {
                let vgr = &vg[b * d..(b + 1) * d];
                let mr = &mut mids[b * half..(b + 1) * half];
                for j in 0..half {
                    let g = vgr[half + j];
                    mr[j] = vgr[j] * (g * sigmoid(g));
                }
            }
            give(vg);
            let res = c2.lin_out.apply(&mids, n);
            let gate = c2.gate;
            for o in 0..n * d {
                last_h1s[o] += gate * res[o];
            }
            give(res);
            last_h1s
        } else {
            let mut ys = Vec::with_capacity(n * d);
            for (dec, &id) in decs.iter_mut().zip(ids) {
                dec.ctx.push(id);
                ys.extend(self.decoder_y(dec.ctx.as_slice()));
            }
            ys
        };
        if let Some(l) = &self.lstm {
            let hn = l.hidden;
            let mut hp = Vec::with_capacity(n * hn);
            for dec in decs.iter() {
                hp.extend_from_slice(&dec.h);
            }
            let mut new: Vec<u32> = Vec::new();
            for &id in ids {
                if !ihc.has(id) && !new.contains(&id) {
                    new.push(id);
                }
            }
            let gi = if new.is_empty() {
                Vec::new()
            } else {
                let mut x = Vec::with_capacity(new.len() * d);
                new.iter()
                    .for_each(|&id| x.extend_from_slice(&self.dec_emb.row(id)));
                l.ih.apply(&x, new.len())
            };
            let mut g = Vec::with_capacity(n * 4 * hn);
            for &id in ids {
                match new.iter().position(|&j| j == id) {
                    Some(j) => g.extend_from_slice(&gi[j * 4 * hn..(j + 1) * 4 * hn]),
                    None => g.extend_from_slice(ihc.get(id)),
                }
            }
            for (j, &id) in new.iter().enumerate() {
                ihc.put(id, &gi[j * 4 * hn..(j + 1) * 4 * hn]);
            }
            give(gi);
            let r = l.hh.apply(&hp, n);
            g.iter_mut().zip(&r).for_each(|(a, b)| *a += b);
            give(r);
            for (b, dec) in decs.iter_mut().enumerate() {
                let g_row = &g[b * 4 * hn..(b + 1) * 4 * hn];
                let (c, h) = (&mut dec.c, &mut dec.h);
                vector(
                    #[inline(always)]
                    || {
                        for j in 0..hn {
                            let (i, f, gg, o) = (
                                sigmoid(g_row[j]),
                                sigmoid(g_row[hn + j]),
                                tanh(g_row[2 * hn + j]),
                                sigmoid(g_row[3 * hn + j]),
                            );
                            c[j] = f * c[j] + i * gg;
                            h[j] = o * tanh(c[j]);
                        }
                    },
                );
            }
            let mut hs = Vec::with_capacity(n * hn);
            decs.iter().for_each(|dec| hs.extend_from_slice(&dec.h));
            let p = l.proj.apply(&hs, n);
            ys.iter_mut().zip(&p).for_each(|(a, b)| *a += l.gate * b);
            give(p);
        }
        if !self.lang_dec.is_empty() {
            for (b, dec) in decs.iter().enumerate() {
                if let Some(v) = self.lang_dec.get(dec.lang) {
                    add(&mut ys[b * d..(b + 1) * d], v);
                }
            }
        }
        let o = self.joiner.dec.apply(&ys, n);
        let jd = o.len() / n;
        for (b, dec) in decs.iter_mut().enumerate() {
            dec.out = o[b * jd..(b + 1) * jd].to_vec();
        }
        give(o);
    }

    fn joint_rows(&self, ep: &[f32], i: usize, decs: &[&Decoding]) -> Vec<f32> {
        let jd = self.joiner.enc.n();
        let mut h = Vec::with_capacity(decs.len() * jd);
        for dec in decs {
            let at = h.len();
            h.resize(at + jd, 0.0);
            let (hr, e) = (&mut h[at..], &ep[i * jd..(i + 1) * jd]);
            vector(
                #[inline(always)]
                || {
                    hr.iter_mut()
                        .zip(e)
                        .zip(&dec.out)
                        .for_each(|((v, e), o)| *v = tanh(e + o))
                },
            );
        }
        h
    }

    fn advance(&self, dec: &mut Decoding, id: u32) {
        dec.ctx.push(id);
        if let Some(l) = &self.lstm {
            l.step(&self.dec_emb.row(id), &mut dec.h, &mut dec.c);
        }
        dec.out = self.decoder_out(dec.ctx.as_slice(), &dec.h, dec.lang);
    }

    fn ensure_lang(&self, dec: &mut Decoding, lang: usize) {
        if dec.lang != lang {
            dec.lang = lang;
            dec.out = self.decoder_out(dec.ctx.as_slice(), &dec.h, lang);
        }
    }

    fn decoder_conv2_pre(&self, ctx: &[u32], c2: &DecConv2, dw: &mut [f32], last_h1: &mut [f32]) {
        let d = self.dec_dim;
        let c = self.context;
        let k2 = c2.k2;
        let k1 = c + 1 - k2;
        let mut rows = vec![0.0f32; c * d];
        for (idx, &tok) in ctx[ctx.len() - c..].iter().enumerate() {
            self.dec_emb
                .row_into(tok, &mut rows[idx * d..(idx + 1) * d]);
        }
        let mut h1 = vec![0.0f32; k2 * d];
        if d.is_multiple_of(4) {
            for t in 0..k2 {
                dec_conv_g4(
                    &self.dec_conv,
                    &rows[t * d..(t + k1) * d],
                    d,
                    k1,
                    &mut h1[t * d..(t + 1) * d],
                );
            }
        } else {
            for t in 0..k2 {
                let h1_t = &mut h1[t * d..(t + 1) * d];
                for (o, h1_to) in h1_t.iter_mut().enumerate() {
                    let g = o / 4;
                    let mut a = 0.0;
                    for i in 0..4 {
                        for k in 0..k1 {
                            a +=
                                self.dec_conv[(o * 4 + i) * k1 + k] * rows[(t + k) * d + g * 4 + i];
                        }
                    }
                    *h1_to = a.max(0.0);
                }
            }
        }
        for (o, dwo) in dw.iter_mut().enumerate().take(d) {
            let mut a = c2.dw_b[o];
            for t in 0..k2 {
                a += c2.dw_w[o * k2 + t] * h1[t * d + o];
            }
            *dwo = a;
        }
        last_h1.copy_from_slice(&h1[(k2 - 1) * d..k2 * d]);
    }

    fn decoder_y(&self, ctx: &[u32]) -> Vec<f32> {
        let d = self.dec_dim;
        let c = self.context;
        if let Some(c2) = &self.dec_conv2 {
            let mut dw = vec![0.0f32; d];
            let mut y = vec![0.0f32; d];
            self.decoder_conv2_pre(ctx, c2, &mut dw, &mut y);
            let vg = c2.lin_in.apply(&dw, 1);
            let half = d / 2;
            let mut mid = vec![0.0f32; half];
            for j in 0..half {
                let g = vg[half + j];
                mid[j] = vg[j] * (g * sigmoid(g));
            }
            give(vg);
            let res = c2.lin_out.apply(&mid, 1);
            for o in 0..d {
                y[o] += c2.gate * res[o];
            }
            give(res);
            return y;
        }
        let mut rows = vec![0.0f32; c * d];
        for (idx, &tok) in ctx[ctx.len() - c..].iter().enumerate() {
            self.dec_emb
                .row_into(tok, &mut rows[idx * d..(idx + 1) * d]);
        }
        let mut y = vec![0.0; d];
        if d.is_multiple_of(4) {
            dec_conv_g4(&self.dec_conv, &rows, d, c, &mut y);
        } else {
            for (o, yo) in y.iter_mut().enumerate() {
                let g = o / 4;
                let mut a = 0.0;
                for i in 0..4 {
                    for k in 0..c {
                        a += self.dec_conv[(o * 4 + i) * c + k] * rows[k * d + g * 4 + i];
                    }
                }
                *yo = a.max(0.0);
            }
        }
        y
    }

    fn greedy(
        &self,
        enc: &[f32],
        t: usize,
        lang: usize,
        dec: &mut Decoding,
        frame0: u32,
        ctx: Option<&ContextGraph>,
    ) -> Vec<Token> {
        if t == 0 {
            return Vec::new();
        }
        let ep = self.joiner.enc.apply(enc, t);
        let toks = self.greedy_ep(&ep, t, lang, dec, frame0, ctx);
        give(ep);
        toks
    }

    fn greedy_ep(
        &self,
        ep: &[f32],
        t: usize,
        lang: usize,
        dec: &mut Decoding,
        frame0: u32,
        ctx: Option<&ContextGraph>,
    ) -> Vec<Token> {
        self.ensure_lang(dec, lang);
        if let Some(dur) = &self.dur {
            return self.greedy_tdt_ep(dur, ep, t, lang, dec, frame0, ctx);
        }
        self.greedy_rnnt_ep(ep, t, lang, dec, frame0, ctx)
    }

    fn greedy_rnnt_ep(
        &self,
        ep: &[f32],
        t: usize,
        lang: usize,
        dec: &mut Decoding,
        frame0: u32,
        ctx: Option<&ContextGraph>,
    ) -> Vec<Token> {
        self.ensure_lang(dec, lang);
        let jd = self.joiner.enc.n();
        let (out, ids) = &self.joiner.out[lang];
        let mut toks = Vec::new();
        let mut h = vec![0.0; jd];
        for i in 0..t {
            for _ in 0..MAX_SYMBOLS {
                let e = &ep[i * jd..(i + 1) * jd];
                vector(
                    #[inline(always)]
                    || {
                        h.iter_mut()
                            .zip(e)
                            .zip(&dec.out)
                            .for_each(|((v, e), o)| *v = tanh(e + o))
                    },
                );
                let logit = out.apply(&h, 1);
                let (mut best, mut max_raw) = (0usize, f32::MIN);
                if let Some(cg) = ctx {
                    let st = dec.cg_state;
                    let max_bonus = cg.max_committed_bonus();
                    let mut best_score = f32::NEG_INFINITY;
                    for (j, &v) in logit.iter().enumerate() {
                        if v > max_raw {
                            max_raw = v;
                        }
                        if v + max_bonus <= best_score {
                            continue;
                        }
                        let id = ids[j];
                        let s = if id != 0 {
                            v + cg.delta_committed(st, id)
                        } else {
                            v
                        };
                        if s > best_score {
                            best_score = s;
                            best = j;
                        }
                    }
                } else {
                    for (j, &v) in logit.iter().enumerate() {
                        if v > max_raw {
                            max_raw = v;
                            best = j;
                        }
                    }
                }
                let id = ids[best];
                if id == 0 {
                    give(logit);
                    break;
                }
                if let Some(cg) = ctx {
                    dec.cg_state = cg.step_committed(dec.cg_state, id).0;
                }
                let lse = log_sum_exp(&logit, max_raw);
                let lp = logit[best] - lse;
                give(logit);
                toks.push(Token {
                    id,
                    frame: frame0 + i as u32,
                    logp: lp,
                });
                self.advance(dec, id);
            }
        }
        toks
    }

    /// Build a per-language context biasing graph from raw prioritized text sources `(text, weight)`.
    pub fn build_context(
        &self,
        lang: usize,
        sources: &[(&str, f32)],
        score: f32,
    ) -> Option<ContextGraph> {
        let (_, ids) = self.joiner.out.get(lang)?;
        ContextGraph::from_sources(&self.pieces, ids, sources, score)
    }

    /// Build a per-language context biasing graph from explicit hotword phrases.
    pub fn build_context_phrases(
        &self,
        lang: usize,
        phrases: &[&str],
        score: f32,
    ) -> Option<ContextGraph> {
        let (_, ids) = self.joiner.out.get(lang)?;
        ContextGraph::from_phrases(&self.pieces, ids, phrases, score)
    }

    /// Build a unified context biasing graph combining explicit hotword `phrases` and prioritized prompt `sources`.
    pub fn build_context_combined(
        &self,
        lang: usize,
        phrases: &[&str],
        sources: &[(&str, f32)],
        score: f32,
    ) -> Option<ContextGraph> {
        let (_, ids) = self.joiner.out.get(lang)?;
        ContextGraph::from_phrases_and_sources(&self.pieces, ids, phrases, sources, score)
    }

    #[allow(clippy::too_many_arguments)]
    fn beam_rnnt_ep(
        &self,
        ep: &[f32],
        t: usize,
        lang: usize,
        hyps: &mut Vec<Hyp>,
        frame0: u32,
        beam: usize,
        ctx: Option<&ContextGraph>,
    ) {
        for h in hyps.iter_mut() {
            self.ensure_lang(&mut h.dec, lang);
        }
        let mut ihc = IhCache::default();
        let (out, ids) = &self.joiner.out[lang];
        let mut cand: Vec<(f32, usize, usize, f32)> = Vec::with_capacity(beam + 1);
        let mut pend: Vec<u32> = Vec::with_capacity(beam);
        for i in 0..t {
            cand.clear();
            let nh = hyps.len();
            let hrows = self.joint_rows(ep, i, &hyps.iter().map(|h| &h.dec).collect::<Vec<_>>());
            let lg = out.apply(&hrows, nh);
            let vn = lg.len() / nh;
            let max_bonus = ctx.map_or(0.0, ContextGraph::max_step_bonus);
            for (hi, hy) in hyps.iter().enumerate() {
                let logit = &lg[hi * vn..(hi + 1) * vn];
                let m = logit.iter().copied().fold(f32::MIN, f32::max);
                let lse = log_sum_exp(logit, m);
                let base = hy.logp - lse;
                for (k, &v) in logit.iter().enumerate() {
                    let raw_score = base + v;
                    if cand.len() == beam
                        && (raw_score + max_bonus)
                            .total_cmp(&cand.last().unwrap().0)
                            .is_le()
                    {
                        continue;
                    }
                    let mut score = raw_score;
                    if let Some(cg) = ctx {
                        let id = ids[k];
                        if id != 0 {
                            score += cg.delta(hy.ctx, id);
                        }
                    }
                    if cand.len() < beam || score.total_cmp(&cand.last().unwrap().0).is_gt() {
                        let pos = cand
                            .iter()
                            .position(|c| score.total_cmp(&c.0).is_gt())
                            .unwrap_or(cand.len());
                        cand.insert(pos, (score, hi, k, v - lse));
                        if cand.len() > beam {
                            cand.pop();
                        }
                    }
                }
            }
            give(lg);
            let n = cand.len();
            let mut next: Vec<Hyp> = Vec::with_capacity(n);
            for &(score, hi, k, lp) in &cand {
                let id = ids[k];
                let mut hy = hyps[hi].clone();
                hy.logp = score;
                if id != 0 {
                    if let Some(cg) = ctx {
                        hy.ctx = cg.step(hy.ctx, id).0;
                    }
                    hy.toks.push(Token {
                        id,
                        frame: frame0 + i as u32,
                        logp: lp,
                    });
                    hy.pending = true;
                }
                if let Some(o) = next.iter_mut().find(|o| {
                    o.toks.len() == hy.toks.len()
                        && o.toks.iter().zip(&hy.toks).all(|(a, b)| a.id == b.id)
                }) {
                    if hy.logp > o.logp {
                        o.toks = hy.toks;
                    }
                    let (a, b) = (o.logp.max(hy.logp), o.logp.min(hy.logp));
                    o.logp = a + (1.0 + exp(b - a)).ln();
                } else {
                    next.push(hy);
                }
            }
            pend.clear();
            pend.extend(
                next.iter()
                    .filter(|h| h.pending)
                    .map(|h| h.toks.last().unwrap().id),
            );
            let mut decs: Vec<&mut Decoding> = next
                .iter_mut()
                .filter(|h| h.pending)
                .map(|h| {
                    h.pending = false;
                    &mut h.dec
                })
                .collect();
            self.advance_batch(&mut decs, &pend, &mut ihc);
            *hyps = next;
        }
    }

    fn beam_tdt_ep(
        &self,
        dur: &Linear,
        ep: &[f32],
        t: usize,
        lang: usize,
        beam: usize,
        ctx: Option<&ContextGraph>,
    ) -> Vec<Token> {
        let mut ihc = IhCache::default();
        let (out, ids) = &self.joiner.out[lang];
        let lsm_into = |v: &[f32], dst: &mut Vec<f32>| {
            let m = v.iter().copied().fold(f32::MIN, f32::max);
            let lse = log_sum_exp(v, m);
            dst.clear();
            dst.extend(v.iter().map(|x| x - lse));
        };
        let same = |a: &Hyp, b: &Hyp| {
            a.toks.len() == b.toks.len() && a.toks.iter().zip(&b.toks).all(|(x, y)| x.id == y.id)
        };
        let push = |list: &mut Vec<Hyp>, hy: Hyp| {
            if let Some(o) = list.iter_mut().find(|o| same(o, &hy)) {
                if hy.logp > o.logp {
                    o.toks = hy.toks;
                }
                let (a, b) = (o.logp.max(hy.logp), o.logp.min(hy.logp));
                o.logp = a + (1.0 + exp(b - a)).ln();
            } else {
                list.push(hy);
            }
        };
        let mut buckets: Vec<Vec<Hyp>> = (0..t).map(|_| Vec::new()).collect();
        let mut done: Vec<Hyp> = Vec::new();
        if t == 0 {
            return Vec::new();
        }
        let mut ld: Vec<f32> = Vec::new();
        let mut pend: Vec<u32> = Vec::with_capacity(beam);
        let mut top: Vec<(f32, f32, usize)> = Vec::with_capacity(beam + 1);
        let mut cand: Vec<(f32, usize, usize, f32)> = Vec::with_capacity(beam + 1);
        let max_bonus = ctx.map_or(0.0, ContextGraph::max_step_bonus);
        buckets[0] = self.start_beam(lang);
        for i in 0..t {
            let mut cur = core::mem::take(&mut buckets[i]);
            for _round in 0..=TDT_MAX_SYM {
                if cur.is_empty() {
                    break;
                }
                let keep = beam.min(cur.len());
                for j in 0..keep {
                    let mut best = j;
                    for m in j + 1..cur.len() {
                        if cur[m].logp.total_cmp(&cur[best].logp).is_gt() {
                            best = m;
                        }
                    }
                    cur.swap(j, best);
                }
                cur.truncate(keep);
                {
                    pend.clear();
                    pend.extend(
                        cur.iter()
                            .filter(|h| h.pending)
                            .map(|h| h.toks.last().unwrap().id),
                    );
                    let mut decs: Vec<&mut Decoding> = cur
                        .iter_mut()
                        .filter(|h| h.pending)
                        .map(|h| {
                            h.pending = false;
                            &mut h.dec
                        })
                        .collect();
                    self.advance_batch(&mut decs, &pend, &mut ihc);
                }
                let mut stay: Vec<Hyp> = Vec::new();
                let nh = cur.len();
                let hrows = self.joint_rows(ep, i, &cur.iter().map(|h| &h.dec).collect::<Vec<_>>());
                let lgall = out.apply(&hrows, nh);
                let ldall = dur.apply(&hrows, nh);
                let (vn, dn) = (lgall.len() / nh, ldall.len() / nh);
                for (hi, hy) in cur.iter().enumerate() {
                    let logit = &lgall[hi * vn..(hi + 1) * vn];
                    let m = logit.iter().copied().fold(f32::MIN, f32::max);
                    let lse = log_sum_exp(logit, m);
                    lsm_into(&ldall[hi * dn..(hi + 1) * dn], &mut ld);
                    let kk = beam.min(logit.len());
                    top.clear();
                    for (idx, &val) in logit.iter().enumerate() {
                        if top.len() == kk && val + max_bonus <= top.last().unwrap().0 {
                            continue;
                        }
                        let biased = if let Some(cg) = ctx {
                            let id = ids[idx];
                            if id != 0 {
                                val + cg.delta(hy.ctx, id)
                            } else {
                                val
                            }
                        } else {
                            val
                        };
                        if top.len() < kk || biased > top.last().unwrap().0 {
                            let pos = top
                                .iter()
                                .position(|&(v, _, _)| biased > v)
                                .unwrap_or(top.len());
                            top.insert(pos, (biased, val, idx));
                            if top.len() > kk {
                                top.pop();
                            }
                        }
                    }
                    cand.clear();
                    for &(biased_raw, raw_val, k) in &top {
                        let biased = biased_raw - lse;
                        let tok_lp = raw_val - lse;
                        for (d, &l) in ld.iter().enumerate() {
                            if ids[k] == 0 && d == 0 {
                                continue;
                            }
                            let score = hy.logp + biased + l;
                            if cand.len() < beam || score.total_cmp(&cand.last().unwrap().0).is_gt()
                            {
                                let pos = cand
                                    .iter()
                                    .position(|c| score.total_cmp(&c.0).is_gt())
                                    .unwrap_or(cand.len());
                                cand.insert(pos, (score, k, d, tok_lp));
                                if cand.len() > beam {
                                    cand.pop();
                                }
                            }
                        }
                    }
                    for &(score, k, d, tok_lp) in &cand {
                        let id = ids[k];
                        let mut nh = hy.clone();
                        nh.logp = score;
                        if id != 0 {
                            if let Some(cg) = ctx {
                                nh.ctx = cg.step(nh.ctx, id).0;
                            }
                            nh.toks.push(Token {
                                id,
                                frame: i as u32,
                                logp: tok_lp,
                            });
                            nh.pending = true;
                        }
                        if d == 0 {
                            push(&mut stay, nh);
                        } else if i + d >= t {
                            push(&mut done, nh);
                        } else {
                            push(&mut buckets[i + d], nh);
                        }
                    }
                }
                give(lgall);
                give(ldall);
                cur = stay;
            }
            for mut hy in cur {
                if hy.pending {
                    let id = hy.toks.last().map(|x| x.id).unwrap_or(0);
                    self.advance(&mut hy.dec, id);
                    hy.pending = false;
                }
                if i + 1 >= t {
                    push(&mut done, hy);
                } else {
                    push(&mut buckets[i + 1], hy);
                }
            }
        }
        if let Some(cg) = ctx {
            for h in &mut done {
                h.logp += cg.finalize(h.ctx);
            }
        }
        Model::best(&done)
    }

    fn start_beam(&self, lang: usize) -> Vec<Hyp> {
        vec![Hyp {
            dec: Decoding::new(self, lang),
            logp: 0.0,
            toks: Vec::new(),
            pending: false,
            ctx: 0,
        }]
    }

    fn best(hyps: &[Hyp]) -> Vec<Token> {
        hyps.iter()
            .max_by(|a, b| a.logp.total_cmp(&b.logp))
            .map(|h| h.toks.clone())
            .unwrap_or_default()
    }

    #[allow(clippy::too_many_arguments)]
    fn greedy_tdt_ep(
        &self,
        dur: &Linear,
        ep: &[f32],
        t: usize,
        lang: usize,
        dec: &mut Decoding,
        frame0: u32,
        ctx: Option<&ContextGraph>,
    ) -> Vec<Token> {
        self.ensure_lang(dec, lang);
        let jd = self.joiner.enc.n();
        let (out, ids) = &self.joiner.out[lang];
        let mut toks = Vec::new();
        let mut h = vec![0.0; jd];
        let argmax = |v: &[f32], from: usize| {
            (from..v.len()).fold(from, |a, j| if v[j] > v[a] { j } else { a })
        };
        let mut i = dec.skip;
        while i < t {
            let e = &ep[i * jd..(i + 1) * jd];
            vector(
                #[inline(always)]
                || {
                    h.iter_mut()
                        .zip(e)
                        .zip(&dec.out)
                        .for_each(|((v, e), o)| *v = tanh(e + o))
                },
            );
            let logit = out.apply(&h, 1);
            let dl = dur.apply(&h, 1);
            let (mut best, mut max_raw) = (0usize, f32::MIN);
            if let Some(cg) = ctx {
                let st = dec.cg_state;
                let max_bonus = cg.max_committed_bonus();
                let mut best_score = f32::NEG_INFINITY;
                for (j, &v) in logit.iter().enumerate() {
                    if v > max_raw {
                        max_raw = v;
                    }
                    if v + max_bonus <= best_score {
                        continue;
                    }
                    let id = ids[j];
                    let s = if id != 0 {
                        v + cg.delta_committed(st, id)
                    } else {
                        v
                    };
                    if s > best_score {
                        best_score = s;
                        best = j;
                    }
                }
            } else {
                for (j, &v) in logit.iter().enumerate() {
                    if v > max_raw {
                        max_raw = v;
                        best = j;
                    }
                }
            }
            let id = ids[best];
            let mut d;
            if id == 0 {
                d = argmax(&dl, 1);
                dec.run = 0;
            } else {
                d = argmax(&dl, 0);
                if let Some(cg) = ctx {
                    dec.cg_state = cg.step_committed(dec.cg_state, id).0;
                }
                let lse = log_sum_exp(&logit, max_raw);
                toks.push(Token {
                    id,
                    frame: frame0 + i as u32,
                    logp: logit[best] - lse,
                });
                self.advance(dec, id);
                dec.run = if d == 0 { dec.run + 1 } else { 0 };
                if dec.run >= TDT_MAX_SYM {
                    d = 1;
                    dec.run = 0;
                }
            }
            give(logit);
            give(dl);
            i += d;
        }
        dec.skip = i - t;
        toks
    }

    pub fn full(
        &self,
        audio: &[f32],
        lang: usize,
        beam: usize,
        serial_dec: bool,
        ctx: Option<&ContextGraph>,
    ) -> Vec<Token> {
        match self.encode_audio(audio, lang) {
            Some((enc, te)) => {
                let toks = self.search(&enc, te, lang, beam, serial_dec, ctx);
                give(enc);
                toks
            }
            None => Vec::new(),
        }
    }

    pub fn encode_audio(&self, audio: &[f32], lang: usize) -> Option<(Vec<f32>, usize)> {
        let clean = sanitize_pcm(audio);
        let t = Fbank::num_frames(clean.len());
        if t < 16 {
            return None;
        }
        let feats = self.fbank.frames(&clean, 0, t);
        let res = self.encode_feats(&feats, t, lang);
        give(feats);
        res
    }

    pub fn encode_feats(&self, feats: &[f32], t: usize, lang: usize) -> Option<(Vec<f32>, usize)> {
        if t < 16 || feats.len() < t * BINS {
            return None;
        }
        let (enc, te) = self.encode_full(feats, t, lang);
        (te > 0).then_some((enc, te))
    }

    pub fn search(
        &self,
        enc: &[f32],
        te: usize,
        lang: usize,
        beam: usize,
        serial_dec: bool,
        ctx: Option<&ContextGraph>,
    ) -> Vec<Token> {
        if te == 0 {
            return Vec::new();
        }
        let ep = self.joiner.enc.apply(enc, te);
        let out = self.search_ep_with_greedy(&ep, te, lang, beam, serial_dec, ctx, None);
        give(ep);
        out
    }

    /// Decode directly from pre-projected `ep = joiner.enc.apply(enc, te)` (reused when EOU triggers).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn search_ep_with_greedy(
        &self,
        ep: &[f32],
        te: usize,
        lang: usize,
        beam: usize,
        serial_dec: bool,
        ctx: Option<&ContextGraph>,
        pre_greedy: Option<Vec<Token>>,
    ) -> Vec<Token> {
        if te == 0 {
            return Vec::new();
        }
        if beam <= 1
            && let Some(g) = pre_greedy
        {
            return g;
        }
        let run_search = || {
            if beam > 1 {
                if let Some(dur) = &self.dur {
                    let best = self.beam_tdt_ep(dur, ep, te, lang, beam, ctx);
                    let greedy = match pre_greedy {
                        Some(g) => Some(g),
                        None if should_check_lost_text(best.len(), te) => {
                            let mut dec = Decoding::new(self, lang);
                            Some(self.greedy_tdt_ep(dur, ep, te, lang, &mut dec, 0, ctx))
                        }
                        None => None,
                    };
                    return match greedy {
                        Some(g) if lost_text(&best, &g) => g,
                        _ => best,
                    };
                }
                let mut hyps = self.start_beam(lang);
                self.beam_rnnt_ep(ep, te, lang, &mut hyps, 0, beam, ctx);
                if let Some(cg) = ctx {
                    for h in &mut hyps {
                        h.logp += cg.finalize(h.ctx);
                    }
                }
                let best = Model::best(&hyps);
                let greedy = match pre_greedy {
                    Some(g) => Some(g),
                    None if should_check_lost_text(best.len(), te) => {
                        let mut dec = Decoding::new(self, lang);
                        Some(self.greedy_rnnt_ep(ep, te, lang, &mut dec, 0, ctx))
                    }
                    None => None,
                };
                return match greedy {
                    Some(g) if lost_text(&best, &g) => g,
                    _ => best,
                };
            }
            let mut dec = Decoding::new(self, lang);
            self.greedy_ep(ep, te, lang, &mut dec, 0, ctx)
        };
        if serial_dec {
            crate::par::serial(run_search)
        } else {
            run_search()
        }
    }

    pub fn full_head(&self, audio: &[f32], lang: usize) -> (Vec<Token>, Option<f32>) {
        match self.encode_audio(audio, lang) {
            Some((enc, te)) => {
                let res = self.head_on(&enc, te, lang);
                give(enc);
                res
            }
            None => (Vec::new(), None),
        }
    }

    pub fn head_on(&self, enc: &[f32], te: usize, lang: usize) -> (Vec<Token>, Option<f32>) {
        let (toks, p, ep) = self.head_on_with_ctx_ep(enc, te, lang, None);
        give(ep);
        (toks, p)
    }

    /// Run EOU head + greedy decode and return the projected joiner encoder matrix `ep` for reuse on sentence commit.
    pub(crate) fn head_on_with_ctx_ep(
        &self,
        enc: &[f32],
        te: usize,
        lang: usize,
        ctx_graph: Option<&ContextGraph>,
    ) -> (Vec<Token>, Option<f32>, Vec<f32>) {
        if te == 0 {
            return (Vec::new(), None, Vec::new());
        }
        let d = self.zap.as_ref().map_or_else(
            || self.stacks.iter().map(|s| s.dim).max().unwrap_or(0),
            |z| z.enc_dim,
        );
        if d == 0 || enc.len() < te * d {
            return (Vec::new(), None, Vec::new());
        }
        let enc = &enc[..te * d];
        let ep = self.joiner.enc.apply(enc, te);
        let mut dec = Decoding::new(self, lang);
        let toks = self.greedy_ep(&ep, te, lang, &mut dec, 0, ctx_graph);
        let p = self.head.as_ref().map(|h| {
            let n = te.min(HEAD_K);
            let mut last = vec![0.0; HEAD_K * d];
            last[(HEAD_K - n) * d..].copy_from_slice(&enc[(te - n) * d..te * d]);
            let has_eou = toks.iter().any(|t| t.id == crate::text::EOU_TOKEN);
            let y = if !has_eou {
                let mut y = self.decoder_y(dec.ctx.as_slice());
                if let Some(l) = &self.lstm {
                    let p = l.proj.apply(&dec.h, 1);
                    y.iter_mut().zip(&p).for_each(|(a, b)| *a += l.gate * b);
                    give(p);
                }
                y
            } else {
                let mut ctx = DecCtx::new(self.context);
                for t in toks.iter().filter(|t| t.id != crate::text::EOU_TOKEN) {
                    ctx.push(t.id);
                }
                let mut y = self.decoder_y(ctx.as_slice());
                if let Some(l) = &self.lstm {
                    let (mut hs, mut cs) = (vec![0.0; l.hidden], vec![0.0; l.hidden]);
                    l.step(&self.dec_emb.row(0), &mut hs, &mut cs);
                    for t in toks.iter().filter(|t| t.id != crate::text::EOU_TOKEN) {
                        l.step(&self.dec_emb.row(t.id), &mut hs, &mut cs);
                    }
                    let p = l.proj.apply(&hs, 1);
                    y.iter_mut().zip(&p).for_each(|(a, b)| *a += l.gate * b);
                    give(p);
                }
                y
            };
            h.prob(&last, n, &y)
        });
        (toks, p, ep)
    }

    pub fn has_head(&self) -> bool {
        self.head.is_some()
    }

    pub fn stream(&self, lang: usize) -> Stream<'_> {
        Stream::new(self, lang)
    }
}

fn lost_text(beam: &[Token], greedy: &[Token]) -> bool {
    beam.len() * 2 < greedy.len()
}

/// Only pay for a second greedy pass when `beam` looks suspiciously sparse (`< 2.5 tok/s` at 25 Hz).
#[inline]
fn should_check_lost_text(beam_len: usize, te: usize) -> bool {
    beam_len == 0 || beam_len * 10 < te
}

#[derive(Clone)]
pub struct Decoding {
    ctx: DecCtx,
    out: Vec<f32>,
    h: Vec<f32>,
    c: Vec<f32>,
    lang: usize,
    skip: usize,
    run: usize,
    cg_state: u32,
}

impl Decoding {
    fn new(m: &Model, lang: usize) -> Decoding {
        let ctx = DecCtx::new(m.context);
        let n = m.lstm.as_ref().map_or(0, |l| l.hidden);
        let (mut h, mut c) = (vec![0.0; n], vec![0.0; n]);
        if let Some(l) = &m.lstm {
            l.step(&m.dec_emb.row(0), &mut h, &mut c);
        }
        let out = m.decoder_out(ctx.as_slice(), &h, lang);
        Decoding {
            ctx,
            out,
            h,
            c,
            lang,
            skip: 0,
            run: 0,
            cg_state: 0,
        }
    }
}

// ---------------------------------------------------------------------------------------------- streaming

pub struct Stream<'m> {
    m: &'m Model,
    lang: usize,
    audio: Vec<f32>,
    audio0: usize,
    feats: Vec<f32>,
    feat0: usize,
    nfeat: usize,
    chunks: usize,
    embed_cache: Vec<f32>,
    states: Vec<Vec<LayerState>>,
    processed: usize,
    dec: Decoding,
    zap_state: Option<crate::zapformer::ZapStreamState>,
    zap_feats: Vec<f32>,
}

impl<'m> Stream<'m> {
    fn new(m: &'m Model, lang: usize) -> Stream<'m> {
        let states = m
            .stacks
            .iter()
            .map(|st| {
                let left = m.left / st.ds;
                let d = st.dim;
                let l0 = &st.layers[0];
                let s = LayerState {
                    key: vec![0.0; left * l0.attn.heads * l0.attn.qd],
                    nonlin: vec![0.0; left * l0.nonlin.hid],
                    val1: vec![0.0; left * l0.sa1.inp.n()],
                    val2: vec![0.0; left * l0.sa2.inp.n()],
                    conv1: vec![0.0; (l0.conv1.kernel / 2) * d],
                    conv2: vec![0.0; (l0.conv2.kernel / 2) * d],
                };
                vec![s; st.layers.len()]
            })
            .collect();
        let zap_state = m
            .zap
            .as_ref()
            .and_then(|z| z.new_stream_state(m.chunk, m.left));
        Stream {
            m,
            lang,
            audio: Vec::new(),
            audio0: 0,
            feats: Vec::new(),
            feat0: 0,
            nfeat: 0,
            chunks: 0,
            embed_cache: vec![0.0; 3 * FW * C3],
            states,
            processed: 0,
            dec: Decoding::new(m, lang),
            zap_state,
            zap_feats: Vec::new(),
        }
    }

    pub fn window(&self) -> usize {
        2 * self.m.chunk + 13
    }

    pub(crate) fn accept(&mut self, x: &[f32], ctx: Option<&ContextGraph>) -> Vec<Token> {
        let clean = sanitize_pcm(x);
        self.audio.extend_from_slice(&clean);
        let n = self.audio0 + self.audio.len();
        let ready = Fbank::num_ready(n);
        if ready > self.nfeat {
            let f = self
                .m
                .fbank
                .frames_at(&self.audio, self.audio0, self.nfeat, ready);
            self.feats.extend_from_slice(&f);
            self.nfeat = ready;
        }
        let mut out = Vec::new();
        let (win, step) = (self.window(), 2 * self.m.chunk);
        while self.chunks * step + win <= self.nfeat {
            let s = self.chunks * step - self.feat0;
            let win_feats = copy(&self.feats[s * BINS..(s + win) * BINS]);
            let t = self.chunk(&win_feats, ctx);
            give(win_feats);
            out.extend(t);
            self.chunks += 1;
        }
        let f0 = self.chunks * step;
        if f0 > self.feat0 {
            self.feats.drain(..(f0 - self.feat0) * BINS);
            self.feat0 = f0;
        }
        let a0 = (self.nfeat * 160).saturating_sub(120).max(self.audio0);
        if self.nfeat > 0 && a0 > self.audio0 {
            self.audio.drain(..a0 - self.audio0);
            self.audio0 = a0;
        }
        out
    }

    fn chunk(&mut self, feats: &[f32], ctx: Option<&ContextGraph>) -> Vec<Token> {
        let m = self.m;
        let win = self.window();
        if let Some(z) = &m.zap {
            if let Some(zst) = &mut self.zap_state {
                let (enc, te) = z.encode_stream_chunk(feats, win, &m.lang_vec[self.lang], zst);
                if te == 0 {
                    give(enc);
                    return Vec::new();
                }
                let frame0 = (self.chunks * te) as u32;
                let toks = m.greedy(&enc, te, self.lang, &mut self.dec, frame0, ctx);
                give(enc);
                return toks;
            }
            // Fallback only for unusual custom models where `chunk % ds_max != 0`.
            let step = 2 * m.chunk;
            let max_f = 2 * (m.left + m.chunk) + 13;
            if self.zap_feats.is_empty() {
                self.zap_feats.extend_from_slice(&feats[..win * BINS]);
            } else {
                let tail_start = (win - step) * BINS;
                self.zap_feats
                    .extend_from_slice(&feats[tail_start..win * BINS]);
                let cur_f = self.zap_feats.len() / BINS;
                if cur_f > max_f {
                    self.zap_feats.drain(..(cur_f - max_f) * BINS);
                }
            }
            let nf = self.zap_feats.len() / BINS;
            let (enc, te) = z.encode(&self.zap_feats, nf, &m.lang_vec[self.lang], m.chunk, m.left);
            let out_step = (m.chunk / z.out_ds).max(1);
            let Some((start, end)) = zap_chunk_slice(te, out_step) else {
                give(enc);
                return Vec::new();
            };
            let slice = &enc[start * z.enc_dim..end * z.enc_dim];
            let frame0 = (self.chunks * out_step) as u32;
            let toks = m.greedy(slice, end - start, self.lang, &mut self.dec, frame0, ctx);
            give(enc);
            return toks;
        }
        let Some(emb) = &m.embed else {
            return Vec::new();
        };
        let (x, tc) = emb.convs(feats, win, 0);
        let row = FW * C3;
        let mut rows = core::mem::take(&mut self.embed_cache);
        rows.extend_from_slice(&x);
        give(x);
        let t = tc - 3;
        let y = emb.convnext(&rows, tc + 3);
        self.embed_cache = rows[t * row..(t + 3) * row].to_vec();
        let mut e = emb.finish(&y, t);
        give(y);
        let lv = &m.lang_vec[self.lang];
        e.chunks_exact_mut(lv.len()).for_each(|r| add(r, lv));
        let left = m.left;
        let masked: Vec<bool> = (0..left).map(|j| j + self.processed < left).collect();
        self.processed += t;
        let (enc, te) = m.encode(e, t, Some(&mut self.states), &masked);
        let frame0 = (self.chunks * t / 2) as u32;
        let toks = m.greedy(&enc, te, self.lang, &mut self.dec, frame0, ctx);
        give(enc);
        toks
    }
}

fn vad_thresholds(text: &BTreeMap<String, String>) -> R<(f32, f32)> {
    let parse_prob = |k: &str| -> R<Option<f32>> {
        match text.get(k) {
            Some(s) => {
                let v: f32 = s.parse().map_err(|_| SETTING)?;
                if v.is_finite() && (0.0..=1.0).contains(&v) {
                    Ok(Some(v))
                } else {
                    Err(SETTING)
                }
            }
            None => Ok(None),
        }
    };
    let vad_on = parse_prob("vad_on")?.unwrap_or(0.5);
    let vad_off = parse_prob("vad_off")?.unwrap_or(if text.contains_key("vad_on") {
        vad_on * 0.7
    } else {
        0.35
    });
    if vad_off > vad_on {
        return Err(SETTING);
    }
    Ok((vad_on, vad_off))
}

fn zap_chunk_slice(te: usize, out_step: usize) -> Option<(usize, usize)> {
    let take = out_step.min(te);
    if take == 0 {
        return None;
    }
    let end = te.saturating_sub(2).max(take);
    Some((end - take, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|&(k, v)| (k.into(), v.into())).collect()
    }

    #[test]
    fn beam_that_lost_most_text() {
        let toks = |n: u32| {
            (0..n)
                .map(|id| Token {
                    id,
                    frame: id,
                    logp: 0.0,
                })
                .collect::<Vec<_>>()
        };
        let lost = |beam, greedy| lost_text(&toks(beam), &toks(greedy));
        assert!(lost(0, 1));
        assert!(lost(1, 8));
        assert!(!lost(4, 8));
        assert!(!lost(8, 6));
        assert!(!lost(0, 0));
    }

    #[test]
    fn vad_thresholds_parse() {
        assert_eq!(vad_thresholds(&map(&[])), Ok((0.5, 0.35)));
        assert_eq!(
            vad_thresholds(&map(&[("vad_on", "0.10"), ("vad_off", "0.06")])),
            Ok((0.10, 0.06))
        );
        assert_eq!(
            vad_thresholds(&map(&[("vad_on", "0.20")])),
            Ok((0.20, 0.14))
        );
        assert_eq!(
            vad_thresholds(&map(&[("vad_on", "0.0"), ("vad_off", "0.0")])),
            Ok((0.0, 0.0))
        );
        assert!(vad_thresholds(&map(&[("vad_on", "0.10"), ("vad_off", "0.20")])).is_err());
        assert!(vad_thresholds(&map(&[("vad_on", "-0.1")])).is_err());
        assert!(vad_thresholds(&map(&[("vad_on", "1.5")])).is_err());
        assert!(vad_thresholds(&map(&[("vad_on", "nan")])).is_err());
        assert!(vad_thresholds(&map(&[("vad_off", "bad")])).is_err());
    }

    #[test]
    fn tzf_parser_rejects_huge_untrusted_counts_without_oom() {
        // 1. Huge cfg count (`u32::MAX`)
        let mut bad_cfg = b"TZF7".to_vec();
        bad_cfg.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(Tensors::parse(&bad_cfg).is_err());

        // 2. Huge text count (`u32::MAX`)
        let mut bad_text = b"TZF7".to_vec();
        bad_text.extend_from_slice(&0u32.to_le_bytes());
        bad_text.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(Tensors::parse(&bad_text).is_err());

        // 3. Huge tensor count (`u32::MAX`)
        let mut bad_tensors = b"TZF7".to_vec();
        bad_tensors.extend_from_slice(&0u32.to_le_bytes());
        bad_tensors.extend_from_slice(&0u32.to_le_bytes());
        bad_tensors.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(Tensors::parse(&bad_tensors).is_err());

        // 4. Huge pieces count (`u32::MAX`, previously allocated 103 GiB!) and in-cap count exceeding remaining bytes
        for bad_n in [u32::MAX, 200_000u32] {
            let mut bad_pieces = b"TZF7".to_vec();
            bad_pieces.extend_from_slice(&0u32.to_le_bytes());
            bad_pieces.extend_from_slice(&0u32.to_le_bytes());
            bad_pieces.extend_from_slice(&0u32.to_le_bytes());
            bad_pieces.extend_from_slice(&bad_n.to_le_bytes());
            assert!(Tensors::parse(&bad_pieces).is_err());
        }
    }

    #[test]
    fn zapformer_rejects_corrupt_files() {
        assert!(Model::from_bytes(&[]).is_err());
        assert!(Model::from_bytes(b"TZF7").is_err());
        assert!(Model::from_bytes(b"TZF1").is_err());
        assert!(Model::from_bytes(b"NOT_A_TZF_FILE_AT_ALL").is_err());

        let mut bad = b"TZF7".to_vec();
        let push_str = |b: &mut Vec<u8>, s: &str| {
            b.extend_from_slice(&(s.len() as u16).to_le_bytes());
            b.extend_from_slice(s.as_bytes());
        };
        bad.extend_from_slice(&7u32.to_le_bytes());
        for (k, v) in [
            ("arch", 1i32),
            ("left_context", 128),
            ("chunk", 16),
            ("context", 6),
            ("dec_conv2_k", -1),
            ("output_downsampling_factor", 0),
            ("n_stacks", 1),
        ] {
            push_str(&mut bad, k);
            bad.extend_from_slice(&v.to_le_bytes());
        }
        bad.extend_from_slice(&0u32.to_le_bytes());
        bad.extend_from_slice(&0u32.to_le_bytes());
        bad.extend_from_slice(&0u32.to_le_bytes());
        assert!(Model::from_bytes(&bad).is_err());
    }

    #[test]
    fn zap_chunk_slice_omits_two_unfinished_trailing_frames() {
        assert_eq!(zap_chunk_slice(0, 8), None);
        assert_eq!(zap_chunk_slice(1, 8), Some((0, 1)));
        assert_eq!(zap_chunk_slice(2, 8), Some((0, 2)));
        assert_eq!(zap_chunk_slice(10, 8), Some((0, 8)));
        assert_eq!(zap_chunk_slice(18, 8), Some((8, 16)));
    }

    #[test]
    fn start_context_pads_leading_slots_with_zero_embedding() {
        assert_eq!(DecCtx::new(0).as_slice(), &[] as &[u32]);
        assert_eq!(DecCtx::new(1).as_slice(), &[0]);
        assert_eq!(DecCtx::new(2).as_slice(), &[NO_TOKEN, 0]);
        assert_eq!(DecCtx::new(3).as_slice(), &[NO_TOKEN, NO_TOKEN, 0]);

        let mut sliding = DecCtx::new(3);
        for id in 10..20 {
            sliding.push(id);
        }
        assert_eq!(sliding.as_slice(), &[17, 18, 19]);

        let f32_emb = Emb::F32(vec![1.0, 2.0, 3.0, 4.0], 2);
        let mut out = vec![9.0, 9.0, 9.0];
        f32_emb.row_into(NO_TOKEN, &mut out);
        assert_eq!(out, vec![0.0, 0.0, 9.0]);
        assert_eq!(f32_emb.row(0), vec![1.0, 2.0]);

        let i8_emb = Emb::I8 {
            q: vec![2, -4, 6, 8],
            s: vec![0.5, 1.0],
            d: 2,
        };
        let mut out = vec![7.0, 7.0];
        i8_emb.row_into(NO_TOKEN, &mut out);
        assert_eq!(out, vec![0.0, 0.0]);
        assert_eq!(i8_emb.row(0), vec![1.0, -2.0]);
    }

    #[test]
    fn tzf_parser_rejects_non_finite_weights_and_oversized_tensors() {
        let push_str = |b: &mut Vec<u8>, s: &str| {
            b.extend_from_slice(&(s.len() as u16).to_le_bytes());
            b.extend_from_slice(s.as_bytes());
        };
        let align4 = |b: &mut Vec<u8>| {
            let pad = (4 - (b.len() % 4)) % 4;
            b.resize(b.len() + pad, 0);
        };

        // 1. Non-finite F32 tensor rejected on `take`.
        let mut nan_f32 = b"TZF7".to_vec();
        nan_f32.extend_from_slice(&0u32.to_le_bytes()); // n_cfg
        nan_f32.extend_from_slice(&0u32.to_le_bytes()); // n_text
        nan_f32.extend_from_slice(&1u32.to_le_bytes()); // n_tensors
        push_str(&mut nan_f32, "w");
        nan_f32.push(0); // F32
        nan_f32.push(1); // nd = 1
        nan_f32.extend_from_slice(&2u32.to_le_bytes());
        align4(&mut nan_f32);
        nan_f32.extend_from_slice(&1.0f32.to_le_bytes());
        nan_f32.extend_from_slice(&f32::NAN.to_le_bytes());
        nan_f32.extend_from_slice(&0u32.to_le_bytes()); // n_pieces
        let mut t = Tensors::parse(&nan_f32).unwrap();
        assert!(t.take("w").is_err());

        // 2. Non-finite F16 scale rejected on `take`.
        let mut inf_sc = b"TZF7".to_vec();
        inf_sc.extend_from_slice(&0u32.to_le_bytes());
        inf_sc.extend_from_slice(&0u32.to_le_bytes());
        inf_sc.extend_from_slice(&1u32.to_le_bytes());
        push_str(&mut inf_sc, "q");
        inf_sc.push(1); // Int
        inf_sc.push(2); // nd = 2
        inf_sc.extend_from_slice(&1u32.to_le_bytes());
        inf_sc.extend_from_slice(&16u32.to_le_bytes());
        inf_sc.push(8); // bits = 8
        inf_sc.extend_from_slice(&16u32.to_le_bytes()); // group = 16
        inf_sc.push(1); // st = f16
        align4(&mut inf_sc);
        inf_sc.extend_from_slice(&[0u8; 16]);
        align4(&mut inf_sc);
        inf_sc.extend_from_slice(&0x7c00u16.to_le_bytes()); // +Inf in binary16
        inf_sc.extend_from_slice(&0u32.to_le_bytes()); // n_pieces
        let mut t = Tensors::parse(&inf_sc).unwrap();
        assert!(t.take("q").is_err());

        // 3. Tensor exceeding MAX_TENSOR_BYTES rejected at header parse.
        let mut huge = b"TZF7".to_vec();
        huge.extend_from_slice(&0u32.to_le_bytes());
        huge.extend_from_slice(&0u32.to_le_bytes());
        huge.extend_from_slice(&1u32.to_le_bytes());
        push_str(&mut huge, "big");
        huge.push(0); // F32
        huge.push(1);
        huge.extend_from_slice(&((MAX_TENSOR_BYTES as u32) / 4 + 1).to_le_bytes());
        assert!(Tensors::parse(&huge).is_err());
    }

    #[test]
    fn should_check_lost_text_triggers_only_on_sparse_beam() {
        assert!(should_check_lost_text(0, 50));
        assert!(should_check_lost_text(4, 50));
        assert!(!should_check_lost_text(5, 50));
        assert!(!should_check_lost_text(20, 50));
    }
}
