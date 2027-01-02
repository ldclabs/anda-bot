//! Zapformer (`zapformer_v10`, causal) encoder for tinyasr.
//!
//! Shares the TZF weight format, SIMD `Linear` / `gemm` kernels, Fbank front-end, and TDT + LSTM
//! decoder/joiner with Zipformer2. Activations are row-major `t x channels`.

use crate::kernels::{
    Linear, Packed, Quant, QuantF, Weight, gemm, gemm_attn_qk, gemm_attn_wv, sigmoid_inplace,
    silu_inplace, softmax_inplace, sum_sq, swash_inplace, taps, transpose_2d,
};
use crate::model::{Data, R, SHAPE, Tensors};
use crate::pool::{any, copy, give, zeros};

const FW: usize = 19; // frequency width after the 3 front-end 3x3 convolutions
const C3: usize = 128; // channels out of conv.5 / into ConvNeXt
const NUM_FREQS: usize = 64;
const PRECOMP_LAGS: usize = 512;

#[inline(always)]
fn add(a: &mut [f32], b: &[f32]) {
    for (x, &y) in a.iter_mut().zip(b) {
        *x += y;
    }
}

// ---------------------------------------------------------------------------------------------- norms

struct RmsNorm {
    scale: f32,
    eps2: f32,
}

impl RmsNorm {
    fn load(w: &mut Tensors, k: &str) -> R<Self> {
        let scale = w.scalar(&format!("{k}.scale"))?;
        let eps = w.scalar(&format!("{k}.eps"))?;
        if !scale.is_finite() || !eps.is_finite() {
            return Err(SHAPE);
        }
        Ok(Self {
            scale,
            eps2: (eps * eps).max(1e-12),
        })
    }

    fn apply(&self, x: &mut [f32], d: usize) {
        let inv_d = 1.0 / d as f32;
        for row in x.chunks_exact_mut(d) {
            let s = sum_sq(row);
            let mult = self.scale / (s * inv_d + self.eps2).sqrt();
            for v in row.iter_mut() {
                *v *= mult;
            }
        }
    }
}

struct CausalSeqNorm {
    scale: f32,
    offset: f32,
    ballast_frames: f32,
    ballast_sum: f32,
}

impl CausalSeqNorm {
    fn load(w: &mut Tensors, k: &str) -> R<Self> {
        let scale = w.scalar(&format!("{k}.scale"))?;
        let offset = w.scalar(&format!("{k}.offset"))?;
        let ballast_rms = w.scalar(&format!("{k}.ballast_rms"))?;
        let bf_raw = w.scalar(&format!("{k}.ballast_frames"))?;
        if !scale.is_finite()
            || !offset.is_finite()
            || !ballast_rms.is_finite()
            || !bf_raw.is_finite()
        {
            return Err(SHAPE);
        }
        let ballast_frames = 100.0 * bf_raw.abs();
        let ballast_sum = ballast_frames * ballast_rms * ballast_rms;
        Ok(Self {
            scale,
            offset,
            ballast_frames,
            ballast_sum,
        })
    }

    fn apply(&self, x: &mut [f32], d: usize) {
        let mut run = self.ballast_sum;
        self.apply_stream(x, d, &mut run, 0);
    }

    fn apply_stream(&self, x: &mut [f32], d: usize, run: &mut f32, frames: usize) {
        let inv_d = 1.0 / d as f32;
        for (t, row) in x.chunks_exact_mut(d).enumerate() {
            let s = sum_sq(row);
            *run += s * inv_d;
            let len = self.ballast_frames + (frames + t + 1) as f32;
            let mult = self.scale * (len / (*run).max(1e-12)).sqrt() + self.offset;
            for v in row.iter_mut() {
                *v *= mult;
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------- frontend

struct ZapEmbed {
    c0: Linear,     // 1 -> 16, 3x3 stride (1,1) pad (0,1)
    c1: Linear,     // 16 -> 64, 3x3 stride (2,2) pad (0,0)
    c2: Linear,     // 64 -> 128, 3x3 stride (1,2) pad (0,0)
    dw_w: Vec<f32>, // 7 x 7 x 128 (tap-major)
    dw_b: Vec<f32>,
    pw1: Linear,
    pw2: Linear,
    out: Linear, // input order (f, c) permuted at load from PyTorch's (c, f)
}

#[allow(clippy::too_many_arguments)]
fn conv3_swash<const CIN: usize>(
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
            swash_inplace(&mut yb);
            yo.copy_from_slice(&yb);
            give(col);
            give(yb);
        },
    );
    (y, to, fo)
}

impl ZapEmbed {
    #[cold]
    fn load(w: &mut Tensors, d0: usize) -> R<Self> {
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
        Ok(Self {
            c0: w.conv_linear("encoder_embed.conv.0", 16, 1)?,
            c1: w.conv_linear("encoder_embed.conv.3", 64, 16)?,
            c2: w.conv_linear("encoder_embed.conv.5", C3, 64)?,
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
            out: {
                let mut out = Linear {
                    w: out_w,
                    b: Some(w.vec("encoder_embed.out.bias", d0)?),
                };
                out.scale_output(0.15);
                out
            },
        })
    }

    fn convs(&self, feats: &[f32], t: usize, pad: usize) -> (Vec<f32>, usize) {
        let (x0, t0, f0) = conv3_swash::<1>(feats, t, 80, &self.c0, 1, 1, 1, 0);
        let (x1, t1, f1) = conv3_swash::<16>(&x0, t0, f0, &self.c1, 2, 2, 0, 0);
        give(x0);
        let (rows, tc, _) = conv3_swash::<64>(&x1, t1, f1, &self.c2, 1, 2, 0, pad);
        give(x1);
        (rows, tc)
    }

    /// ConvNeXt + output projection over `rows` (`(tc + 6) x FW x C3` with 3 context rows on each side).
    fn convnext_and_out(&self, rows: &[f32], tc: usize) -> Vec<f32> {
        let row = FW * C3;
        let tb = (128 / FW).max(1);
        let mut z = zeros(tc * row);
        let work = tc * FW * (2 * C3 * self.pw1.n() + 49 * C3);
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
            swash_inplace(&mut h);
            let mut zb = self.pw2.apply(&h, nb * FW);
            add(&mut zb, &rows[(3 + i0) * row..(3 + i0 + nb) * row]);
            zo.copy_from_slice(&zb);
            [y, h, zb].into_iter().for_each(give);
        });

        let out = self.out.apply(&z, tc);
        give(z);
        out
    }

    /// Full-context features `(t x 80)` -> `(tc x d0)`, `tc = (t - 7) / 2` (requires `t >= 9`).
    fn forward(&self, feats: &[f32], t: usize) -> (Vec<f32>, usize) {
        let (rows, tc) = self.convs(feats, t, 3);
        let out = self.convnext_and_out(&rows, tc);
        give(rows);
        (out, tc)
    }

    /// Stateful streaming features `(win x 80)` where `win = 2 * chunk + 13` -> `(chunk x d0)`.
    fn forward_stream(
        &self,
        feats: &[f32],
        win: usize,
        embed_cache: &mut [f32],
    ) -> (Vec<f32>, usize) {
        let (x, tc) = self.convs(feats, win, 0);
        let chunk = tc - 3;
        let row = FW * C3;
        let mut rows = any((tc + 3) * row);
        rows[..3 * row].copy_from_slice(embed_cache);
        rows[3 * row..].copy_from_slice(&x);
        give(x);
        embed_cache.copy_from_slice(&rows[chunk * row..(chunk + 3) * row]);
        let out = self.convnext_and_out(&rows, chunk);
        give(rows);
        (out, chunk)
    }
}

// ---------------------------------------------------------------------------------------------- relpos basis

/// Precomputed triangular angular-frequency basis table so relative position encodings avoid runtime `sin`/`cos`.
struct BasisTable {
    freqs: [f64; NUM_FREQS],
    wl: [f64; NUM_FREQS],
    wr: [f64; NUM_FREQS],
    inv_sf: [f64; NUM_FREQS],
    /// Precomputed `[re[0..64], im[0..64]]` for non-negative lags `0..PRECOMP_LAGS`.
    pos_lags: Vec<f32>,
}

impl BasisTable {
    #[cold]
    fn new() -> Self {
        let low = 0.001f64;
        let lo = low.ln();
        let hi = (1.0 + low).ln();
        let mut freqs = [0.0f64; NUM_FREQS];
        for (k, fk) in freqs.iter_mut().enumerate().skip(1) {
            let a = lo + (hi - lo) * (k as f64) / ((NUM_FREQS - 1) as f64);
            *fk = core::f64::consts::PI * (core::f64::consts::E.powf(a) - low);
        }
        let mut wl = [0.0f64; NUM_FREQS];
        let mut wr = [0.0f64; NUM_FREQS];
        let mut inv_sf = [0.0f64; NUM_FREQS];
        for k in 0..NUM_FREQS {
            wl[k] = if k == 0 {
                freqs[1] - freqs[0]
            } else {
                freqs[k] - freqs[k - 1]
            };
            wr[k] = if k + 1 == NUM_FREQS {
                freqs[NUM_FREQS - 1] - freqs[NUM_FREQS - 2]
            } else {
                freqs[k + 1] - freqs[k]
            };
            inv_sf[k] = 1.0 / (0.5 * (wl[k] + wr[k]));
        }

        let nf2 = 2 * NUM_FREQS;
        let mut table = Self {
            freqs,
            wl,
            wr,
            inv_sf,
            pos_lags: vec![0.0f32; PRECOMP_LAGS * nf2],
        };
        table.pos_lags[..NUM_FREQS].fill(1.0);
        for d in 1..PRECOMP_LAGS {
            let mut row = [0.0f32; 2 * NUM_FREQS];
            table.compute_pos_lag(d, &mut row);
            table.pos_lags[d * nf2..(d + 1) * nf2].copy_from_slice(&row);
        }
        table
    }

    fn compute_pos_lag(&self, d: usize, dst: &mut [f32; 2 * NUM_FREQS]) {
        let dt = d as f64;
        let t2 = dt * dt;
        for k in 0..NUM_FREQS {
            let c = self.freqs[k];
            let ang = c * dt;
            let ang_r = (c - self.wr[k]) * dt;
            let ang_l = (c + self.wl[k]) * dt;
            let isf = self.inv_sf[k];
            let re = (((ang.cos() - ang_r.cos()) / (self.wr[k] * t2)
                + (ang.cos() - ang_l.cos()) / (self.wl[k] * t2))
                * isf) as f32;
            let im = (((ang.sin() - ang_r.sin()) / (self.wr[k] * t2)
                + (ang.sin() - ang_l.sin()) / (self.wl[k] * t2))
                * isf) as f32;
            dst[k] = re;
            dst[NUM_FREQS + k] = im;
        }
    }

    #[inline]
    fn write_lag(&self, d: usize, negate_im: bool, dst: &mut [f32]) {
        let nf2 = 2 * NUM_FREQS;
        if d < PRECOMP_LAGS {
            let src = &self.pos_lags[d * nf2..(d + 1) * nf2];
            if !negate_im {
                dst.copy_from_slice(src);
            } else {
                dst[..NUM_FREQS].copy_from_slice(&src[..NUM_FREQS]);
                for k in 0..NUM_FREQS {
                    dst[NUM_FREQS + k] = -src[NUM_FREQS + k];
                }
            }
            return;
        }
        let mut tmp = [0.0f32; 2 * NUM_FREQS];
        self.compute_pos_lag(d, &mut tmp);
        if negate_im {
            for v in &mut tmp[NUM_FREQS..] {
                *v = -*v;
            }
        }
        dst.copy_from_slice(&tmp);
    }

    /// Pack relative lags `-(neg_max as isize)..=(pos_max as isize)` (`neg_max + pos_max + 1` rows, zero at `neg_max`).
    fn packed_range(&self, neg_max: usize, pos_max: usize) -> Packed {
        let nf2 = 2 * NUM_FREQS;
        let n_lags = neg_max + pos_max + 1;
        let mut basis = any(n_lags * nf2);
        for d in 1..=neg_max {
            let idx = neg_max - d;
            self.write_lag(d, true, &mut basis[idx * nf2..(idx + 1) * nf2]);
        }
        self.write_lag(0, false, &mut basis[neg_max * nf2..(neg_max + 1) * nf2]);
        for d in 1..=pos_max {
            let idx = neg_max + d;
            self.write_lag(d, false, &mut basis[idx * nf2..(idx + 1) * nf2]);
        }
        let p = Packed::from_rows(&basis, n_lags, nf2);
        give(basis);
        p
    }
}

// ---------------------------------------------------------------------------------------------- blocks

struct ZapFfn {
    in_proj: Linear,
    out_proj: Linear,
}

impl ZapFfn {
    fn load(w: &mut Tensors, p: &str, dim: usize) -> R<Self> {
        let in_proj = w.linear(&format!("{p}.in_proj"), true, None, dim)?;
        let out_proj = w.linear(&format!("{p}.out_proj"), true, Some(dim), in_proj.n())?;
        Ok(Self { in_proj, out_proj })
    }

    fn forward(&self, x: &[f32], t: usize) -> Vec<f32> {
        let mut h = self.in_proj.apply(x, t);
        silu_inplace(&mut h);
        let y = self.out_proj.apply(&h, t);
        give(h);
        y
    }
}

struct ZapConv {
    in_proj: Linear,
    dw_w: Vec<f32>, // kernel x dim (tap-major)
    wm_w: Vec<f32>, // dim
    out_proj: Linear,
    dim: usize,
    kernel: usize,
}

impl ZapConv {
    fn load(w: &mut Tensors, p: &str, dim: usize, kernel: usize) -> R<Self> {
        let mut in_proj = w.linear(&format!("{p}.in_proj"), true, Some(2 * dim), dim)?;
        in_proj.scale_weights(3.0);
        Ok(Self {
            in_proj,
            dw_w: transpose_2d(
                &w.vec(&format!("{p}.depthwise_conv.weight"), dim * kernel)?,
                dim,
                kernel,
            ),
            wm_w: w.vec(&format!("{p}.weighted_mean.weights"), dim)?,
            out_proj: w.linear(&format!("{p}.out_proj"), true, Some(dim), dim)?,
            dim,
            kernel,
        })
    }

    fn forward(&self, x: &[f32], t: usize) -> Vec<f32> {
        let mut cumsum = vec![0.0f32; self.dim];
        self.forward_inner(x, t, None, &mut cumsum, 0)
    }

    fn forward_stream(
        &self,
        x: &[f32],
        t: usize,
        conv_cache: &mut [f32],
        cumsum: &mut [f32],
        frames: usize,
    ) -> Vec<f32> {
        self.forward_inner(x, t, Some(conv_cache), cumsum, frames)
    }

    fn forward_inner(
        &self,
        x: &[f32],
        t: usize,
        conv_cache: Option<&mut [f32]>,
        cumsum: &mut [f32],
        frames: usize,
    ) -> Vec<f32> {
        let d = self.dim;
        let k = self.kernel;
        let left_pad = k - 1;
        let xy = self.in_proj.apply(x, t);

        let mut y_gate = any(t * d);
        let mut h = any(t * d);

        match conv_cache {
            Some(cache) => {
                debug_assert_eq!(cache.len(), left_pad * d);
                let mut ext = any((left_pad + t) * d);
                if left_pad > 0 {
                    ext[..left_pad * d].copy_from_slice(cache);
                }
                for i in 0..t {
                    let src = &xy[i * 2 * d..(i + 1) * 2 * d];
                    ext[(left_pad + i) * d..(left_pad + i + 1) * d].copy_from_slice(&src[..d]);
                    y_gate[i * d..(i + 1) * d].copy_from_slice(&src[d..2 * d]);
                }
                give(xy);
                if left_pad > 0 {
                    cache.copy_from_slice(&ext[t * d..(t + left_pad) * d]);
                }
                sigmoid_inplace(&mut y_gate);

                for i in 0..t {
                    let cur = &ext[(left_pad + i) * d..(left_pad + i + 1) * d];
                    for c in 0..d {
                        cumsum[c] += cur[c];
                    }
                    let inv_n = 1.0 / (frames + i + 1) as f32;
                    let dst = &mut h[i * d..(i + 1) * d];
                    taps(
                        dst,
                        None,
                        (0..k).map(|j| {
                            (
                                &self.dw_w[j * d..(j + 1) * d],
                                &ext[(i + j) * d..(i + j + 1) * d],
                            )
                        }),
                    );
                    let yg = &y_gate[i * d..(i + 1) * d];
                    for c in 0..d {
                        dst[c] = (dst[c] + cumsum[c] * inv_n * self.wm_w[c]) * yg[c];
                    }
                }
                give(ext);
            }
            None => {
                let mut x_part = any(t * d);
                for i in 0..t {
                    let src = &xy[i * 2 * d..(i + 1) * 2 * d];
                    x_part[i * d..(i + 1) * d].copy_from_slice(&src[..d]);
                    y_gate[i * d..(i + 1) * d].copy_from_slice(&src[d..2 * d]);
                }
                give(xy);
                sigmoid_inplace(&mut y_gate);

                for i in 0..t {
                    let cur = &x_part[i * d..(i + 1) * d];
                    for c in 0..d {
                        cumsum[c] += cur[c];
                    }
                    let inv_n = 1.0 / (frames + i + 1) as f32;
                    let dst = &mut h[i * d..(i + 1) * d];
                    let j0 = left_pad.saturating_sub(i);
                    taps(
                        dst,
                        None,
                        (j0..k).map(|j| {
                            let ti = i + j - left_pad;
                            (
                                &self.dw_w[j * d..(j + 1) * d],
                                &x_part[ti * d..(ti + 1) * d],
                            )
                        }),
                    );
                    let yg = &y_gate[i * d..(i + 1) * d];
                    for c in 0..d {
                        dst[c] = (dst[c] + cumsum[c] * inv_n * self.wm_w[c]) * yg[c];
                    }
                }
                give(x_part);
            }
        }
        give(y_gate);

        silu_inplace(&mut h);
        let out = self.out_proj.apply(&h, t);
        give(h);
        out
    }
}

struct ZapAttn {
    in_norm: RmsNorm,
    qkp_in_proj: Linear,
    rel_w: Vec<f32>,     // heads * pd * (2*NUM_FREQS)
    rwb_cache: Vec<f32>, // (heads * pd) x (2 * rwb_max_lag + 1), zero lag at `rwb_max_lag`
    rwb_max_lag: usize,
    vg_in_proj: Linear,
    wm_w: Vec<f32>, // heads * vd
    out_proj: Linear,
    heads: usize,
    qd: usize,
    pd: usize,
    vd: usize,
}

impl ZapAttn {
    #[allow(clippy::too_many_arguments)]
    fn load(
        w: &mut Tensors,
        p: &str,
        dim: usize,
        heads: usize,
        qd: usize,
        pd: usize,
        vd: usize,
        basis_cache: &Packed,
        rwb_max_lag: usize,
    ) -> R<Self> {
        let nf2 = 2 * NUM_FREQS;
        let rel_w = w.vec(&format!("{p}.rel_pos.weight"), heads * pd * nf2)?;
        let rwb_cache = gemm(&rel_w, heads * pd, basis_cache, None);
        Ok(Self {
            in_norm: RmsNorm::load(w, &format!("{p}.in_norm"))?,
            qkp_in_proj: w.linear(
                &format!("{p}.qkp_in_proj"),
                true,
                Some(heads * (2 * qd + pd)),
                dim,
            )?,
            rel_w,
            rwb_cache,
            rwb_max_lag,
            vg_in_proj: w.linear(&format!("{p}.vg_in_proj"), true, Some(3 * heads * vd), dim)?,
            wm_w: w.vec(&format!("{p}.weighted_mean.weights"), heads * vd)?,
            out_proj: w.linear(&format!("{p}.out_proj"), true, Some(dim), heads * vd)?,
            heads,
            qd,
            pd,
            vd,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn forward(
        &self,
        x_qkp: &[f32],
        x_vg: &[f32],
        t: usize,
        dim: usize,
        basis_p: Option<&Packed>, // packed (2*t - 1) x (2*NUM_FREQS) when `t - 1 > self.rwb_max_lag`
        chunk_s: usize,           // 0 = full context, >0 = chunk size at this stack's rate
        left_chunks: usize,
    ) -> Vec<f32> {
        let (h, qd, pd, vd) = (self.heads, self.qd, self.pd, self.vd);
        let qdim = h * qd;
        let vdim = h * vd;
        let qkp_dim = 2 * qdim + h * pd;

        let mut xq = copy(x_qkp);
        self.in_norm.apply(&mut xq, dim);
        let qkp = self.qkp_in_proj.apply(&xq, t);
        give(xq);

        let (rwb_tmp, rwb_stride, zero_col) = if t - 1 <= self.rwb_max_lag {
            (None, 2 * self.rwb_max_lag + 1, self.rwb_max_lag)
        } else {
            let bp = basis_p.expect("basis_p required when t exceeds rwb cache");
            (Some(gemm(&self.rel_w, h * pd, bp, None)), 2 * t - 1, t - 1)
        };
        let rwb: &[f32] = rwb_tmp.as_deref().unwrap_or(&self.rwb_cache);

        let vg = self.vg_in_proj.apply(x_vg, t);
        let mut v_all = any(t * vdim);
        let mut g_in = any(t * vdim);
        let mut g_out = any(t * vdim);
        for i in 0..t {
            let src = &vg[i * 3 * vdim..(i + 1) * 3 * vdim];
            v_all[i * vdim..(i + 1) * vdim].copy_from_slice(&src[..vdim]);
            g_in[i * vdim..(i + 1) * vdim].copy_from_slice(&src[vdim..2 * vdim]);
            g_out[i * vdim..(i + 1) * vdim].copy_from_slice(&src[2 * vdim..3 * vdim]);
        }
        give(vg);
        sigmoid_inplace(&mut g_in);
        sigmoid_inplace(&mut g_out);
        for (v, &g) in v_all.iter_mut().zip(&g_in) {
            *v *= g;
        }
        give(g_in);

        let mut wm = any(t * vdim);
        let mut cumsum = vec![0.0f32; vdim];
        for i in 0..t {
            let vrow = &v_all[i * vdim..(i + 1) * vdim];
            let wrow = &mut wm[i * vdim..(i + 1) * vdim];
            let inv_n = 1.0 / (i + 1) as f32;
            for c in 0..vdim {
                cumsum[c] += vrow[c];
                wrow[c] = cumsum[c] * inv_n * self.wm_w[c];
            }
        }

        let k_scale = 1.0 / (qd as f32).sqrt();
        let head_outs = crate::par::map(h, h * t * t * (qd + vd), |hi| {
            let mut qh = any(t * qd);
            let mut ph = any(t * pd);
            for i in 0..t {
                let row = &qkp[i * qkp_dim..(i + 1) * qkp_dim];
                let qs = &row[hi * qd..(hi + 1) * qd];
                let qd_dst = &mut qh[i * qd..(i + 1) * qd];
                for c in 0..qd {
                    qd_dst[c] = qs[c] * k_scale;
                }
                ph[i * pd..(i + 1) * pd]
                    .copy_from_slice(&row[2 * qdim + hi * pd..2 * qdim + (hi + 1) * pd]);
            }

            let mut scores = gemm_attn_qk(&qh, t, &qkp, t, qd, qkp_dim, qdim + hi * qd);
            let rwb_h = &rwb[hi * pd * rwb_stride..(hi + 1) * pd * rwb_stride];

            for i in 0..t {
                let srow = &mut scores[i * t..(i + 1) * t];
                let ph_i = &ph[i * pd..(i + 1) * pd];
                let col0 = zero_col - i;
                let (lo_j, hi_j) = if let Some(tc) = i.checked_div(chunk_s) {
                    let lo_c = tc.saturating_sub(left_chunks);
                    (lo_c * chunk_s, ((tc + 1) * chunk_s).min(t))
                } else {
                    (0, t)
                };
                for pc in 0..pd {
                    let a = ph_i[pc];
                    let rrow = &rwb_h[pc * rwb_stride + col0 + lo_j..pc * rwb_stride + col0 + hi_j];
                    for (s, &r) in srow[lo_j..hi_j].iter_mut().zip(rrow) {
                        *s += a * r;
                    }
                }
                if lo_j > 0 {
                    srow[..lo_j].fill(-1000.0);
                }
                if hi_j < t {
                    srow[hi_j..].fill(-1000.0);
                }
                softmax_inplace(srow);
            }

            let oh = gemm_attn_wv(&scores, t, t, &v_all, vd, vdim, hi * vd);
            [qh, ph, scores].into_iter().for_each(give);
            oh
        });

        let mut out_v = any(t * vdim);
        for (hi, oh) in head_outs.iter().enumerate() {
            for i in 0..t {
                out_v[i * vdim + hi * vd..i * vdim + (hi + 1) * vd]
                    .copy_from_slice(&oh[i * vd..(i + 1) * vd]);
            }
        }
        head_outs.into_iter().for_each(give);
        if let Some(tmp) = rwb_tmp {
            give(tmp);
        }
        [qkp, v_all].into_iter().for_each(give);

        for i in 0..t * vdim {
            out_v[i] = (out_v[i] + wm[i]) * g_out[i];
        }
        give(wm);
        give(g_out);

        let y = self.out_proj.apply(&out_v, t);
        give(out_v);
        y
    }

    #[allow(clippy::too_many_arguments)]
    fn forward_stream(
        &self,
        x_qkp: &[f32],
        x_vg: &[f32],
        c: usize,
        dim: usize,
        basis_p: Option<&Packed>, // packed (tk + c - 1) x (2*NUM_FREQS) when `tk - 1 > self.rwb_max_lag`
        max_left: usize,
        frames: usize,
        k_cache: &mut Vec<f32>,
        v_cache: &mut Vec<f32>,
        wm_cumsum: &mut [f32],
    ) -> Vec<f32> {
        let (h, qd, pd, vd) = (self.heads, self.qd, self.pd, self.vd);
        let qdim = h * qd;
        let vdim = h * vd;
        let qkp_dim = 2 * qdim + h * pd;
        let left_valid = k_cache.len() / qdim;
        let tk = left_valid + c;

        let mut xq = copy(x_qkp);
        self.in_norm.apply(&mut xq, dim);
        let qkp = self.qkp_in_proj.apply(&xq, c);
        give(xq);

        let mut k_all = any(tk * qdim);
        if left_valid > 0 {
            k_all[..left_valid * qdim].copy_from_slice(k_cache);
        }
        for i in 0..c {
            let row = &qkp[i * qkp_dim..(i + 1) * qkp_dim];
            k_all[(left_valid + i) * qdim..(left_valid + i + 1) * qdim]
                .copy_from_slice(&row[qdim..2 * qdim]);
        }
        let keep_k = tk.min(max_left);
        k_cache.clear();
        if keep_k > 0 {
            k_cache.extend_from_slice(&k_all[(tk - keep_k) * qdim..tk * qdim]);
        }

        let (rwb_tmp, rwb_stride, zero_col) = if tk - 1 <= self.rwb_max_lag {
            (None, 2 * self.rwb_max_lag + 1, self.rwb_max_lag)
        } else {
            let bp = basis_p.expect("basis_p required when tk exceeds rwb cache");
            (
                Some(gemm(&self.rel_w, h * pd, bp, None)),
                tk + c - 1,
                tk - 1,
            )
        };
        let rwb: &[f32] = rwb_tmp.as_deref().unwrap_or(&self.rwb_cache);

        let vg = self.vg_in_proj.apply(x_vg, c);
        let mut v_new = any(c * vdim);
        let mut g_in = any(c * vdim);
        let mut g_out = any(c * vdim);
        for i in 0..c {
            let src = &vg[i * 3 * vdim..(i + 1) * 3 * vdim];
            v_new[i * vdim..(i + 1) * vdim].copy_from_slice(&src[..vdim]);
            g_in[i * vdim..(i + 1) * vdim].copy_from_slice(&src[vdim..2 * vdim]);
            g_out[i * vdim..(i + 1) * vdim].copy_from_slice(&src[2 * vdim..3 * vdim]);
        }
        give(vg);
        sigmoid_inplace(&mut g_in);
        sigmoid_inplace(&mut g_out);
        for (v, &g) in v_new.iter_mut().zip(&g_in) {
            *v *= g;
        }
        give(g_in);

        let mut wm = any(c * vdim);
        for i in 0..c {
            let vrow = &v_new[i * vdim..(i + 1) * vdim];
            let wrow = &mut wm[i * vdim..(i + 1) * vdim];
            let inv_n = 1.0 / (frames + i + 1) as f32;
            for ch in 0..vdim {
                wm_cumsum[ch] += vrow[ch];
                wrow[ch] = wm_cumsum[ch] * inv_n * self.wm_w[ch];
            }
        }

        let mut v_all = any(tk * vdim);
        if left_valid > 0 {
            v_all[..left_valid * vdim].copy_from_slice(v_cache);
        }
        v_all[left_valid * vdim..tk * vdim].copy_from_slice(&v_new);
        give(v_new);
        let keep_v = tk.min(max_left);
        v_cache.clear();
        if keep_v > 0 {
            v_cache.extend_from_slice(&v_all[(tk - keep_v) * vdim..tk * vdim]);
        }

        let k_scale = 1.0 / (qd as f32).sqrt();
        let head_outs = crate::par::map(h, h * c * tk * (qd + vd), |hi| {
            let mut qh = any(c * qd);
            let mut ph = any(c * pd);
            for i in 0..c {
                let row = &qkp[i * qkp_dim..(i + 1) * qkp_dim];
                let qs = &row[hi * qd..(hi + 1) * qd];
                let qd_dst = &mut qh[i * qd..(i + 1) * qd];
                for ch in 0..qd {
                    qd_dst[ch] = qs[ch] * k_scale;
                }
                ph[i * pd..(i + 1) * pd]
                    .copy_from_slice(&row[2 * qdim + hi * pd..2 * qdim + (hi + 1) * pd]);
            }

            let mut scores = gemm_attn_qk(&qh, c, &k_all, tk, qd, qdim, hi * qd);
            let rwb_h = &rwb[hi * pd * rwb_stride..(hi + 1) * pd * rwb_stride];

            for i in 0..c {
                let srow = &mut scores[i * tk..(i + 1) * tk];
                let ph_i = &ph[i * pd..(i + 1) * pd];
                let col0 = zero_col - left_valid - i;
                for pc in 0..pd {
                    let a = ph_i[pc];
                    let rrow = &rwb_h[pc * rwb_stride + col0..pc * rwb_stride + col0 + tk];
                    for (s, &r) in srow.iter_mut().zip(rrow) {
                        *s += a * r;
                    }
                }
                softmax_inplace(srow);
            }

            let oh = gemm_attn_wv(&scores, c, tk, &v_all, vd, vdim, hi * vd);
            [qh, ph, scores].into_iter().for_each(give);
            oh
        });

        let mut out_v = any(c * vdim);
        for (hi, oh) in head_outs.iter().enumerate() {
            for i in 0..c {
                out_v[i * vdim + hi * vd..i * vdim + (hi + 1) * vd]
                    .copy_from_slice(&oh[i * vd..(i + 1) * vd]);
            }
        }
        head_outs.into_iter().for_each(give);
        if let Some(tmp) = rwb_tmp {
            give(tmp);
        }
        [qkp, k_all, v_all].into_iter().for_each(give);

        for i in 0..c * vdim {
            out_v[i] = (out_v[i] + wm[i]) * g_out[i];
        }
        give(wm);
        give(g_out);

        let y = self.out_proj.apply(&out_v, c);
        give(out_v);
        y
    }
}

struct ZapLayer {
    ff1: ZapFfn,
    attn: ZapAttn,
    conv: Option<ZapConv>,
    ff2: Option<ZapFfn>,
    norm: CausalSeqNorm,
}

#[derive(Clone)]
struct ZapLayerState {
    k_cache: Vec<f32>,
    v_cache: Vec<f32>,
    attn_wm_cumsum: Vec<f32>,
    conv_cache: Vec<f32>,
    conv_cumsum: Vec<f32>,
    norm_run: f32,
}

impl ZapLayer {
    fn forward(
        &self,
        src: &mut [f32],
        t: usize,
        dim: usize,
        basis_p: Option<&Packed>,
        chunk_s: usize,
        left_chunks: usize,
    ) {
        let src_orig = copy(src);

        let f1 = self.ff1.forward(src, t);
        add(src, &f1);
        give(f1);

        let sa = self
            .attn
            .forward(&src_orig, src, t, dim, basis_p, chunk_s, left_chunks);
        add(src, &sa);
        give(sa);

        if let Some(conv) = &self.conv {
            let cv = conv.forward(src, t);
            add(src, &cv);
            give(cv);
            if let Some(ff2) = &self.ff2 {
                let f2 = ff2.forward(src, t);
                add(src, &f2);
                give(f2);
            }
        }

        for (s, &o) in src.iter_mut().zip(&src_orig) {
            *s = o + 0.25 * (*s - o);
        }
        give(src_orig);

        self.norm.apply(src, dim);
        for v in src.iter_mut() {
            *v = v.clamp(-5.0, 5.0);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn forward_stream(
        &self,
        src: &mut [f32],
        c: usize,
        dim: usize,
        basis_p: Option<&Packed>,
        max_left: usize,
        frames: usize,
        st: &mut ZapLayerState,
    ) {
        let src_orig = copy(src);

        let f1 = self.ff1.forward(src, c);
        add(src, &f1);
        give(f1);

        let sa = self.attn.forward_stream(
            &src_orig,
            src,
            c,
            dim,
            basis_p,
            max_left,
            frames,
            &mut st.k_cache,
            &mut st.v_cache,
            &mut st.attn_wm_cumsum,
        );
        add(src, &sa);
        give(sa);

        if let Some(conv) = &self.conv {
            let cv = conv.forward_stream(src, c, &mut st.conv_cache, &mut st.conv_cumsum, frames);
            add(src, &cv);
            give(cv);
            if let Some(ff2) = &self.ff2 {
                let f2 = ff2.forward(src, c);
                add(src, &f2);
                give(f2);
            }
        }

        for (s, &o) in src.iter_mut().zip(&src_orig) {
            *s = o + 0.25 * (*s - o);
        }
        give(src_orig);

        self.norm.apply_stream(src, dim, &mut st.norm_run, frames);
        for v in src.iter_mut() {
            *v = v.clamp(-5.0, 5.0);
        }
    }
}

struct ZapStack {
    ds: usize,
    dim: usize,
    rwb_max_lag: usize,
    proj: Linear,   // (dim x d0*ds)
    proj_t: Linear, // (d0*ds x dim)
    input_scale: f32,
    residual_scales: Vec<f32>, // nl + 1
    layers: Vec<ZapLayer>,
}

#[derive(Clone)]
struct ZapStackState {
    c: usize,
    max_left: usize,
    frames: usize,
    layers: Vec<ZapLayerState>,
}

impl ZapStack {
    fn forward(
        &self,
        x_full: &mut [f32],
        t_pad: usize,
        d0: usize,
        basis: &BasisTable,
        chunk_size: usize,
        left_chunks: usize,
    ) {
        let t = t_pad / self.ds;
        let full_dim = d0 * self.ds;
        let dim = self.dim;
        let chunk_s = if chunk_size >= self.ds {
            chunk_size / self.ds
        } else {
            0
        };

        let mut src = self.proj.apply(x_full, t);
        let mut bypass = zeros(t * dim);
        let r0 = self.residual_scales[0];
        let isc = self.input_scale;
        for i in 0..t * dim {
            bypass[i] = r0 * src[i];
            src[i] *= isc;
        }

        let basis_p = (t - 1 > self.rwb_max_lag).then(|| basis.packed_range(t - 1, t - 1));
        for (l, layer) in self.layers.iter().enumerate() {
            layer.forward(&mut src, t, dim, basis_p.as_ref(), chunk_s, left_chunks);
            let rl = self.residual_scales[l + 1];
            for (b, &s) in bypass.iter_mut().zip(&src) {
                *b += rl * s;
            }
        }
        give(src);

        let delta = self.proj_t.apply(&bypass, t);
        give(bypass);
        debug_assert_eq!(delta.len(), t * full_dim);
        add(x_full, &delta);
        give(delta);
    }

    fn forward_stream(
        &self,
        x_full: &mut [f32],
        d0: usize,
        basis: &BasisTable,
        st: &mut ZapStackState,
    ) {
        let c = st.c;
        let full_dim = d0 * self.ds;
        let dim = self.dim;
        let left_valid = st.frames.min(st.max_left);
        let tk = left_valid + c;

        let mut src = self.proj.apply(x_full, c);
        let mut bypass = zeros(c * dim);
        let r0 = self.residual_scales[0];
        let isc = self.input_scale;
        for i in 0..c * dim {
            bypass[i] = r0 * src[i];
            src[i] *= isc;
        }

        let basis_p = (tk - 1 > self.rwb_max_lag).then(|| basis.packed_range(tk - 1, c - 1));
        for (l, (layer, lst)) in self.layers.iter().zip(&mut st.layers).enumerate() {
            layer.forward_stream(
                &mut src,
                c,
                dim,
                basis_p.as_ref(),
                st.max_left,
                st.frames,
                lst,
            );
            let rl = self.residual_scales[l + 1];
            for (b, &s) in bypass.iter_mut().zip(&src) {
                *b += rl * s;
            }
        }
        give(src);
        st.frames += c;

        let delta = self.proj_t.apply(&bypass, c);
        give(bypass);
        debug_assert_eq!(delta.len(), c * full_dim);
        add(x_full, &delta);
        give(delta);
    }
}

/// Persistent state across causal streaming chunks for [`ZapEncoder::encode_stream_chunk`].
#[derive(Clone)]
pub struct ZapStreamState {
    chunk: usize,
    embed_cache: Vec<f32>,
    stacks: Vec<ZapStackState>,
}

// ---------------------------------------------------------------------------------------------- encoder

pub struct ZapEncoder {
    embed: ZapEmbed,
    stacks: Vec<ZapStack>,
    out_norm: RmsNorm,
    basis: BasisTable,
    pub d0: usize,
    pub enc_dim: usize,
    pub(crate) ds_max: usize,
    pub(crate) out_ds: usize,
}

impl ZapEncoder {
    #[cold]
    pub(crate) fn load(w: &mut Tensors) -> R<Self> {
        let ns = w.c("n_stacks", 1, 16)?;
        let d0 = w.c("encoder_dim.0", 4, 4096)?;
        let out_ds = if w.cfg.contains_key("output_downsampling_factor") {
            w.c("output_downsampling_factor", 1, 16)?
        } else {
            2
        };
        let enc_dim = d0.checked_mul(out_ds).ok_or(SHAPE)?;

        let basis = BasisTable::new();
        let basis_511 = basis.packed_range(511, 511);
        let basis_255 = basis.packed_range(255, 255);
        let mut stacks = Vec::with_capacity(ns);
        let mut ds_max = 1usize;
        for s in 0..ns {
            let g = |w: &Tensors, k: &str, lo, hi| w.c(&format!("{k}.{s}"), lo, hi);
            let dim = g(w, "encoder_dim", 4, 4096)?;
            let nl = g(w, "num_encoder_layers", 1, 64)?;
            let ds = g(w, "downsampling_factor", 1, 64)?;
            let heads = g(w, "num_heads", 1, 64)?;
            let qd = g(w, "query_head_dim", 1, 1024)?;
            let vd = g(w, "value_head_dim", 1, 1024)?;
            let pd = g(w, "pos_head_dim", 1, 1024)?;
            let kernel = g(w, "cnn_module_kernel", 0, 255)?;
            ds_max = ds_max.max(ds);

            let base = format!("encoder.encoders.{s}");
            let full_dim = d0.checked_mul(ds).ok_or(SHAPE)?;
            let (pd_dims, pdata) = w.take(&format!("{base}.proj.weight"))?;
            if pd_dims.first() != Some(&dim) || pd_dims[1..].iter().product::<usize>() != full_dim {
                return Err(SHAPE);
            }
            let (proj, proj_t) = match pdata {
                Data::Int(q) if q.row == full_dim && q.group % 16 == 0 => {
                    let proj_w = Weight::Int(Quant::new(
                        dim,
                        full_dim,
                        q.group,
                        q.bits == 4,
                        |j, p| q.code(j, p),
                        |j, c| q.scale(j, c * q.group),
                    ));
                    let pw_f32 = Data::Int(q).f32(&pd_dims);
                    let pwt_f32 = transpose_2d(&pw_f32, dim, full_dim);
                    let pwt_w = quantize_proj_t(&pwt_f32, full_dim, dim);
                    (Linear { w: proj_w, b: None }, Linear { w: pwt_w, b: None })
                }
                data => {
                    let pw_f32 = data.f32(&pd_dims);
                    let pwt_f32 = transpose_2d(&pw_f32, dim, full_dim);
                    (
                        Linear {
                            w: Weight::F32(Packed::from_rows(&pw_f32, dim, full_dim)),
                            b: None,
                        },
                        Linear {
                            w: Weight::F32(Packed::from_rows(&pwt_f32, full_dim, dim)),
                            b: None,
                        },
                    )
                }
            };

            let input_scale = w.scalar(&format!("{base}.input_scale"))?;
            if !input_scale.is_finite() {
                return Err(SHAPE);
            }
            let residual_scales = w.vec(&format!("{base}.residual_scales"), nl + 1)?;

            let (rwb_max_lag, basis_cache) = if ds <= 2 {
                (511usize, &basis_511)
            } else {
                (255usize, &basis_255)
            };
            let mut layers = Vec::with_capacity(nl);
            for l in 0..nl {
                let p = format!("{base}.layers.{l}");
                let ff1 = ZapFfn::load(w, &format!("{p}.feed_forward1"), dim)?;
                let attn = ZapAttn::load(
                    w,
                    &format!("{p}.self_attn"),
                    dim,
                    heads,
                    qd,
                    pd,
                    vd,
                    basis_cache,
                    rwb_max_lag,
                )?;
                let (conv, ff2) = if kernel > 0 {
                    (
                        Some(ZapConv::load(w, &format!("{p}.conv_module"), dim, kernel)?),
                        Some(ZapFfn::load(w, &format!("{p}.feed_forward2"), dim)?),
                    )
                } else {
                    (None, None)
                };
                let norm = CausalSeqNorm::load(w, &format!("{p}.norm"))?;
                layers.push(ZapLayer {
                    ff1,
                    attn,
                    conv,
                    ff2,
                    norm,
                });
            }

            stacks.push(ZapStack {
                ds,
                dim,
                rwb_max_lag,
                proj,
                proj_t,
                input_scale,
                residual_scales,
                layers,
            });
        }

        if !ds_max.is_multiple_of(out_ds) {
            return Err(SHAPE);
        }
        let out_norm = RmsNorm::load(w, "encoder.out_norm")?;
        let embed = ZapEmbed::load(w, d0)?;

        Ok(Self {
            embed,
            stacks,
            out_norm,
            basis,
            d0,
            enc_dim,
            ds_max,
            out_ds,
        })
    }

    /// Create stateful chunk-streaming state when `chunk` is divisible by `ds_max` (true for all v10 packs).
    pub(crate) fn new_stream_state(&self, chunk: usize, left: usize) -> Option<ZapStreamState> {
        if chunk == 0 || !chunk.is_multiple_of(self.ds_max) {
            return None;
        }
        let left_chunks = left / chunk;
        let stacks = self
            .stacks
            .iter()
            .map(|st| {
                let c = chunk / st.ds;
                let max_left = left_chunks * c;
                let layers = st
                    .layers
                    .iter()
                    .map(|l| {
                        let qdim = l.attn.heads * l.attn.qd;
                        let vdim = l.attn.heads * l.attn.vd;
                        let conv_pad = l.conv.as_ref().map_or(0, |cv| cv.kernel.saturating_sub(1));
                        ZapLayerState {
                            k_cache: Vec::with_capacity(max_left * qdim),
                            v_cache: Vec::with_capacity(max_left * vdim),
                            attn_wm_cumsum: vec![0.0; vdim],
                            conv_cache: vec![0.0; conv_pad * st.dim],
                            conv_cumsum: vec![0.0; st.dim],
                            norm_run: l.norm.ballast_sum,
                        }
                    })
                    .collect();
                ZapStackState {
                    c,
                    max_left,
                    frames: 0,
                    layers,
                }
            })
            .collect();
        Some(ZapStreamState {
            chunk,
            embed_cache: vec![0.0; 3 * FW * C3],
            stacks,
        })
    }

    /// Stateful streaming encode for one `(2 * chunk + 13) x 80` fbank window -> `((chunk / out_ds) x enc_dim)`.
    pub(crate) fn encode_stream_chunk(
        &self,
        win_feats: &[f32],
        win: usize,
        lang_vec: &[f32],
        st: &mut ZapStreamState,
    ) -> (Vec<f32>, usize) {
        let expected_win = 2 * st.chunk + 13;
        if win != expected_win || win_feats.len() < win * 80 || lang_vec.len() != self.d0 {
            return (Vec::new(), 0);
        }
        let (mut e, tc) = self
            .embed
            .forward_stream(win_feats, win, &mut st.embed_cache);
        debug_assert_eq!(tc, st.chunk);
        let d0 = self.d0;
        e.chunks_exact_mut(d0).for_each(|r| add(r, lang_vec));

        for (stack, sst) in self.stacks.iter().zip(&mut st.stacks) {
            stack.forward_stream(&mut e, d0, &self.basis, sst);
        }

        let t_out = tc / self.out_ds;
        let enc_dim = self.enc_dim;
        debug_assert_eq!(e.len(), t_out * enc_dim);
        self.out_norm.apply(&mut e, enc_dim);
        (e, t_out)
    }

    /// Encode fbank features `(t x 80)` -> `(t_out x enc_dim)`.
    /// `chunk_size == 0` runs full-context; `chunk_size > 0` runs causal chunked attention with `left_frames`.
    pub fn encode(
        &self,
        feats: &[f32],
        t: usize,
        lang_vec: &[f32],
        chunk_size: usize,
        left_frames: usize,
    ) -> (Vec<f32>, usize) {
        // `conv3_swash` runs c0 (st=1) -> c1 (st=2) -> c2 (st=1); `t < 9` produces `t1 < 3`, which would underflow c2.
        if t < 9 || feats.len() < t * 80 || lang_vec.len() != self.d0 {
            return (Vec::new(), 0);
        }
        let (mut e, tc) = self.embed.forward(feats, t);
        if tc == 0 {
            return (Vec::new(), 0);
        }
        let d0 = self.d0;
        e.chunks_exact_mut(d0).for_each(|r| add(r, lang_vec));

        let t_pad = tc.div_ceil(self.ds_max) * self.ds_max;
        if t_pad > tc {
            let last = e[(tc - 1) * d0..tc * d0].to_vec();
            e.resize(t_pad * d0, 0.0);
            for i in tc..t_pad {
                e[i * d0..(i + 1) * d0].copy_from_slice(&last);
            }
        }

        let left_chunks = left_frames.checked_div(chunk_size).unwrap_or(0);
        for st in &self.stacks {
            st.forward(&mut e, t_pad, d0, &self.basis, chunk_size, left_chunks);
        }

        let t_out = tc.div_ceil(self.out_ds);
        let enc_dim = self.enc_dim;
        e.truncate(t_out * enc_dim);
        self.out_norm.apply(&mut e, enc_dim);
        (e, t_out)
    }
}

/// Keep transposed `proj_t` (`full_dim x dim`) quantized in symmetric INT8 per-group (`64/32/16`) when `dim % 16 == 0`.
fn quantize_proj_t(pwt_f32: &[f32], full_dim: usize, dim: usize) -> Weight {
    if !dim.is_multiple_of(16) {
        return Weight::F32(Packed::from_rows(pwt_f32, full_dim, dim));
    }
    let gt = if dim.is_multiple_of(64) {
        64
    } else if dim.is_multiple_of(32) {
        32
    } else {
        16
    };
    let ng = dim / gt;
    let mut codes = vec![0i8; full_dim * dim];
    let mut scales = vec![0.0f32; full_dim * ng];
    for r in 0..full_dim {
        for cg in 0..ng {
            let slice = &pwt_f32[r * dim + cg * gt..r * dim + (cg + 1) * gt];
            let max_abs = slice.iter().fold(0.0f32, |m, v| m.max(v.abs()));
            scales[r * ng + cg] = max_abs / 127.0;
            if max_abs > 0.0 {
                let inv = 127.0 / max_abs;
                let dst = &mut codes[r * dim + cg * gt..r * dim + (cg + 1) * gt];
                for (d, &v) in dst.iter_mut().zip(slice) {
                    *d = (v * inv).round().clamp(-127.0, 127.0) as i8;
                }
            }
        }
    }
    Weight::Int(Quant::new(
        full_dim,
        dim,
        gt,
        false,
        |j, p| codes[j * dim + p],
        |j, c| scales[j * ng + c],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rnd(seed: &mut u32) -> f32 {
        *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        ((*seed >> 8) as f32 / (1u32 << 24) as f32) * 0.4 - 0.2
    }

    fn rand_linear(n: usize, k: usize, bias: bool, seed: &mut u32) -> Linear {
        let w: Vec<f32> = (0..n * k).map(|_| rnd(seed)).collect();
        let b = bias.then(|| (0..n).map(|_| rnd(seed) * 0.2).collect());
        Linear {
            w: Weight::F32(Packed::from_rows(&w, n, k)),
            b,
        }
    }

    fn mini_zap_encoder(seed: &mut u32) -> ZapEncoder {
        let d0 = 8;
        let out_ds = 2;
        let enc_dim = d0 * out_ds;
        let pw_mid = 16;
        let embed = ZapEmbed {
            c0: rand_linear(16, 9, true, seed),
            c1: rand_linear(64, 9 * 16, true, seed),
            c2: rand_linear(C3, 9 * 64, true, seed),
            dw_w: (0..49 * C3).map(|_| rnd(seed) * 0.2).collect(),
            dw_b: (0..C3).map(|_| rnd(seed) * 0.1).collect(),
            pw1: rand_linear(pw_mid, C3, true, seed),
            pw2: rand_linear(C3, pw_mid, true, seed),
            out: rand_linear(d0, FW * C3, true, seed),
        };

        let basis = BasisTable::new();
        let mut stacks = Vec::new();
        for &(ds, dim, heads, qd, pd, vd, kernel, rwb_max_lag) in &[
            // Keep stack 0's cache tiny (`16`) in tests so we exercise BOTH the cached AND dynamic fallback paths!
            (
                1usize, 16usize, 2usize, 4usize, 4usize, 4usize, 5usize, 16usize,
            ),
            (2, 24, 2, 6, 4, 6, 3, 64),
            (4, 32, 4, 4, 4, 4, 3, 64),
        ] {
            let basis_cache = basis.packed_range(rwb_max_lag, rwb_max_lag);
            let full_dim = d0 * ds;
            let pw: Vec<f32> = (0..dim * full_dim).map(|_| rnd(seed)).collect();
            let pwt = transpose_2d(&pw, dim, full_dim);
            let proj = Linear {
                w: Weight::F32(Packed::from_rows(&pw, dim, full_dim)),
                b: None,
            };
            let proj_t = Linear {
                w: Weight::F32(Packed::from_rows(&pwt, full_dim, dim)),
                b: None,
            };
            let mk_layer = |seed: &mut u32| {
                let rel_w: Vec<f32> = (0..heads * pd * 2 * NUM_FREQS)
                    .map(|_| rnd(seed) * 0.3)
                    .collect();
                let rwb_cache = gemm(&rel_w, heads * pd, &basis_cache, None);
                ZapLayer {
                    ff1: ZapFfn {
                        in_proj: rand_linear(dim * 2, dim, true, seed),
                        out_proj: rand_linear(dim, dim * 2, true, seed),
                    },
                    attn: ZapAttn {
                        in_norm: RmsNorm {
                            scale: 0.9,
                            eps2: 1e-6,
                        },
                        qkp_in_proj: rand_linear(heads * (2 * qd + pd), dim, true, seed),
                        rel_w,
                        rwb_cache,
                        rwb_max_lag,
                        vg_in_proj: rand_linear(3 * heads * vd, dim, true, seed),
                        wm_w: (0..heads * vd).map(|_| rnd(seed)).collect(),
                        out_proj: rand_linear(dim, heads * vd, true, seed),
                        heads,
                        qd,
                        pd,
                        vd,
                    },
                    conv: Some(ZapConv {
                        in_proj: rand_linear(2 * dim, dim, true, seed),
                        dw_w: (0..kernel * dim).map(|_| rnd(seed) * 0.3).collect(),
                        wm_w: (0..dim).map(|_| rnd(seed)).collect(),
                        out_proj: rand_linear(dim, dim, true, seed),
                        dim,
                        kernel,
                    }),
                    ff2: Some(ZapFfn {
                        in_proj: rand_linear(dim * 2, dim, true, seed),
                        out_proj: rand_linear(dim, dim * 2, true, seed),
                    }),
                    norm: CausalSeqNorm {
                        scale: 0.85,
                        offset: 0.05,
                        ballast_frames: 25.0,
                        ballast_sum: 20.0,
                    },
                }
            };
            let layers = vec![mk_layer(seed), mk_layer(seed)];
            stacks.push(ZapStack {
                ds,
                dim,
                rwb_max_lag,
                proj,
                proj_t,
                input_scale: 0.5,
                residual_scales: vec![1.0, 0.5, 0.5],
                layers,
            });
        }

        ZapEncoder {
            embed,
            stacks,
            out_norm: RmsNorm {
                scale: 1.0,
                eps2: 1e-6,
            },
            basis,
            d0,
            enc_dim,
            ds_max: 4,
            out_ds,
        }
    }

    #[test]
    fn short_fbank_inputs_never_underflow() {
        let mut seed = 7;
        let enc = mini_zap_encoder(&mut seed);
        let lang = vec![0.1f32; enc.d0];
        for t in 0..=8 {
            let feats = vec![0.25f32; t * 80];
            let (out, te) = enc.encode(&feats, t, &lang, 0, 0);
            assert!(out.is_empty() && te == 0, "t={t} must safely return empty");
        }
        for t in 9..=12 {
            let feats = vec![0.25f32; t * 80];
            let (out, te) = enc.encode(&feats, t, &lang, 0, 0);
            assert!(te >= 1 && out.len() == te * enc.enc_dim, "t={t}");
        }
    }

    #[test]
    fn stateful_stream_matches_chunk_masked_full_encode() {
        let mut seed = 42;
        let enc = mini_zap_encoder(&mut seed);
        let chunk = 8usize; // multiple of ds_max = 4
        let left = 16usize; // 2 left chunks, so chunks 3..6 exercise KV cache eviction too!
        let n_chunks = 6usize;
        let win = 2 * chunk + 13;
        let step = 2 * chunk;
        let total_fbank = n_chunks * step + 13;
        let feats: Vec<f32> = (0..total_fbank * 80).map(|_| rnd(&mut seed)).collect();
        let lang: Vec<f32> = (0..enc.d0).map(|_| rnd(&mut seed)).collect();

        // Reference: single chunk-masked `encode` over the full sequence (whose first `n_chunks * (chunk / out_ds)`
        // output frames have complete right ConvNeXt context and no repeat-last padding).
        let (ref_enc, ref_te) = enc.encode(&feats, total_fbank, &lang, chunk, left);
        let want_frames = n_chunks * (chunk / enc.out_ds);
        assert!(ref_te >= want_frames);

        // Stateful streaming chunk-by-chunk:
        let mut st = enc
            .new_stream_state(chunk, left)
            .expect("chunk % ds_max == 0");
        let mut got_enc = Vec::new();
        let mut got_te = 0usize;
        for c_idx in 0..n_chunks {
            let s = c_idx * step;
            let slice = &feats[s * 80..(s + win) * 80];
            let (ce, cte) = enc.encode_stream_chunk(slice, win, &lang, &mut st);
            assert_eq!(cte, chunk / enc.out_ds);
            got_enc.extend_from_slice(&ce);
            got_te += cte;
        }
        assert_eq!(got_te, want_frames);

        let ref_slice = &ref_enc[..want_frames * enc.enc_dim];
        let max_diff = ref_slice
            .iter()
            .zip(&got_enc)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(
            max_diff < 1e-4,
            "stateful Zapformer stream diverged from chunk-masked encode: max_diff = {max_diff}"
        );
    }
}
