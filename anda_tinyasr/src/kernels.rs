//! SIMD matrix and activation kernels for 64-bit ARM (`aarch64` NEON / `dotprod` / `i8mm`) and 64-bit x86
//! (`AVX2+FMA` / `AVX-VNNI` / `AVX-512 VNNI`), with portable fallbacks.

use std::borrow::Cow;

const NR: usize = 16; // output columns per f32 panel
#[cfg(target_arch = "aarch64")]
const MR: usize = 5; // 5x4 = 20 acc + 5 a + 4 b = 29 <= 32 q registers
#[cfg(not(target_arch = "aarch64"))]
const MR: usize = 6;
const MB: usize = 64; // rows per cache block

// ---------------------------------------------------------------------------------------------- shared utilities

/// Convert IEEE 754 binary16 bits to `f32`.
#[inline]
pub(crate) fn f16_to_f32(h: u16) -> f32 {
    let sign = ((h >> 15) as u32) << 31;
    let exp = ((h >> 10) & 0x1f) as u32;
    let man = (h & 0x3ff) as u32;
    let bits = match exp {
        0 if man == 0 => sign,
        0 => {
            let (mut e, mut m) = (127 - 15 + 1, man);
            while m & 0x400 == 0 {
                m <<= 1;
                e -= 1;
            }
            sign | (e << 23) | ((m & 0x3ff) << 13)
        }
        31 => sign | 0x7f80_0000 | (man << 13),
        _ => sign | ((exp + 127 - 15) << 23) | (man << 13),
    };
    f32::from_bits(bits)
}

/// Replace any non-finite (`NaN` / `±Inf`) audio samples with `0.0`, borrowing zero-copy when already finite.
#[inline]
pub(crate) fn sanitize_pcm(pcm: &[f32]) -> Cow<'_, [f32]> {
    if pcm.iter().all(|v| v.is_finite()) {
        Cow::Borrowed(pcm)
    } else {
        Cow::Owned(
            pcm.iter()
                .map(|&v| if v.is_finite() { v } else { 0.0 })
                .collect(),
        )
    }
}

/// Transpose row-major `(rows x cols)` into `(cols x rows)`.
pub(crate) fn transpose_2d(x: &[f32], rows: usize, cols: usize) -> Vec<f32> {
    let mut y = vec![0.0; rows * cols];
    for r in 0..rows {
        for c in 0..cols {
            y[c * rows + r] = x[r * cols + c];
        }
    }
    y
}

/// Rows of `[channel][tap]` for a `k = 3, pad = 1` 1D convolution over time-major input `(frames x ch)` written
/// into preallocated `col` (`out_frames * ch * 3`).
pub(crate) fn im2col_k3_into(
    x: &[f32],
    frames: usize,
    ch: usize,
    out_frames: usize,
    stride: usize,
    col: &mut [f32],
) {
    assert_eq!(col.len(), out_frames * ch * 3);
    col.fill(0.0);
    for (t, row) in col.chunks_exact_mut(ch * 3).enumerate() {
        for j in 0..3 {
            let src = (t * stride + j) as isize - 1;
            if src < 0 || src as usize >= frames {
                continue;
            }
            let s = &x[src as usize * ch..(src as usize + 1) * ch];
            for (i, &v) in s.iter().enumerate() {
                row[i * 3 + j] = v;
            }
        }
    }
}

/// Rows of `[channel][tap]` for a `k = 3, pad = 1` 1D convolution over time-major input `(frames x ch)`.
pub(crate) fn im2col_k3(
    x: &[f32],
    frames: usize,
    ch: usize,
    out_frames: usize,
    stride: usize,
) -> Vec<f32> {
    let mut col = crate::pool::any(out_frames * ch * 3);
    im2col_k3_into(x, frames, ch, out_frames, stride, &mut col);
    col
}

#[derive(Clone, Copy)]
struct OutPtr(*mut f32);

impl OutPtr {
    #[inline(always)]
    fn as_ptr(self) -> *mut f32 {
        self.0
    }
}

#[allow(unsafe_code)]
// SAFETY: used only for disjoint column slices across parallel tasks, joined before the buffer is read or dropped.
unsafe impl Sync for OutPtr {}
#[allow(unsafe_code)]
unsafe impl Send for OutPtr {}

/// Register-blocked depthwise tap accumulation: `out[c] = init[c] + sum_k w_k[c] * x_k[c]`.
#[inline(always)]
pub(crate) fn taps<'a>(
    out: &mut [f32],
    init: Option<&[f32]>,
    it: impl Iterator<Item = (&'a [f32], &'a [f32])> + Clone,
) {
    #[inline(always)]
    fn block<'a, const B: usize>(
        out: &mut [f32],
        init: Option<&[f32]>,
        c0: usize,
        it: impl Iterator<Item = (&'a [f32], &'a [f32])>,
    ) {
        let mut acc: [f32; B] = match init {
            Some(bias) => bias[c0..c0 + B].try_into().unwrap(),
            None => [0.0; B],
        };
        for (w, x) in it {
            let (w, x): (&[f32; B], &[f32; B]) = (
                w[c0..c0 + B].try_into().unwrap(),
                x[c0..c0 + B].try_into().unwrap(),
            );
            for l in 0..B {
                acc[l] += w[l] * x[l];
            }
        }
        out[c0..c0 + B].copy_from_slice(&acc);
    }
    vector(
        #[inline(always)]
        || {
            let d = out.len();
            let mut c0 = 0;
            while c0 + 64 <= d {
                block::<64>(out, init, c0, it.clone());
                c0 += 64;
            }
            while c0 + 16 <= d {
                block::<16>(out, init, c0, it.clone());
                c0 += 16;
            }
            if c0 < d {
                match init {
                    Some(bias) => out[c0..].copy_from_slice(&bias[c0..]),
                    None => out[c0..].fill(0.0),
                }
                for (w, x) in it {
                    for ((o, &wi), &xi) in out[c0..].iter_mut().zip(&w[c0..]).zip(&x[c0..]) {
                        *o += wi * xi;
                    }
                }
            }
        },
    );
}

// ---------------------------------------------------------------------------------------------- f32 GEMM

/// Right-hand matrix packed into panels of `NR` output columns, `k`-major inside a panel.
pub struct Packed {
    pub n: usize,
    pub k: usize,
    data: Vec<f32>,
}

impl Packed {
    /// Pack `b` (`n x k`, PyTorch Linear row-major layout).
    pub fn from_rows(b: &[f32], n: usize, k: usize) -> Packed {
        Self::from_strided_rows(b, n, k, k, 0)
    }

    /// Pack an `(n x k)` row slice at column offset `col0` inside rows of stride `stride`.
    pub fn from_strided_rows(b: &[f32], n: usize, k: usize, stride: usize, col0: usize) -> Packed {
        let mut data = vec![0.0; n.div_ceil(NR) * k * NR];
        for j in 0..n {
            let (panel, l) = (j / NR, j % NR);
            let row = &b[j * stride + col0..j * stride + col0 + k];
            for (p, &v) in row.iter().enumerate() {
                data[(panel * k + p) * NR + l] = v;
            }
        }
        Packed { n, k, data }
    }

    /// Pack a `(k x n)` column slice at offset `col0` inside rows of stride `stride`.
    pub fn from_strided_cols(b: &[f32], k: usize, n: usize, stride: usize, col0: usize) -> Packed {
        let mut data = vec![0.0; n.div_ceil(NR) * k * NR];
        let np = n / NR;
        for p in 0..k {
            let row = &b[p * stride + col0..p * stride + col0 + n];
            for panel in 0..np {
                let dst = (panel * k + p) * NR;
                data[dst..dst + NR].copy_from_slice(&row[panel * NR..(panel + 1) * NR]);
            }
            let j0 = np * NR;
            if j0 < n {
                let dst = (np * k + p) * NR;
                data[dst..dst + (n - j0)].copy_from_slice(&row[j0..n]);
            }
        }
        Packed { n, k, data }
    }

    #[inline]
    fn panel(&self, i: usize) -> &[f32] {
        &self.data[i * self.k * NR..(i + 1) * self.k * NR]
    }
}

/// `out (m x n) = a (m x k) * B (+ bias)`.
pub fn gemm(a: &[f32], m: usize, b: &Packed, bias: Option<&[f32]>) -> Vec<f32> {
    let (n, k) = (b.n, b.k);
    assert!(a.len() >= m * k);
    let mut out = crate::pool::any(m * n);
    blocked(&a[..m * k], b, bias, &mut out);
    out
}

/// `gemm` into preallocated `out (m x n)`.
pub fn gemm_into(a: &[f32], m: usize, b: &Packed, bias: Option<&[f32]>, out: &mut [f32]) {
    assert!(a.len() >= m * b.k && out.len() == m * b.n);
    blocked(&a[..m * b.k], b, bias, out);
}

trait Panels {
    fn n(&self) -> usize;
    fn k(&self) -> usize;
    fn panel<'s>(&'s self, jp: usize, scratch: &'s mut [f32]) -> &'s [f32];
    fn widens(&self) -> bool {
        true
    }
}

impl Panels for Packed {
    fn n(&self) -> usize {
        self.n
    }
    fn k(&self) -> usize {
        self.k
    }
    fn panel<'s>(&'s self, jp: usize, _: &'s mut [f32]) -> &'s [f32] {
        Packed::panel(self, jp)
    }
    fn widens(&self) -> bool {
        false
    }
}

#[inline(never)]
fn blocked(a: &[f32], b: &(dyn Panels + Sync), bias: Option<&[f32]>, out: &mut [f32]) {
    let (n, k) = (b.n(), b.k());
    if k == 0 || n == 0 || out.is_empty() {
        return;
    }
    let m = a.len() / k;
    let mb = crate::par::block_rows(m, MB);
    crate::par::chunks_mut(out, mb * n, m * n * k, |blk, out| {
        let i0 = blk * mb;
        let i1 = (i0 + mb).min(m);
        let mut scratch = vec![0f32; if b.widens() { k * NR } else { 0 }];
        for jp in 0..n.div_ceil(NR) {
            let panel = b.panel(jp, &mut scratch);
            let j0 = jp * NR;
            let cols = NR.min(n - j0);
            let mut init = [0f32; NR];
            if let Some(bias) = bias {
                init[..cols].copy_from_slice(&bias[j0..j0 + cols]);
            }
            let o = &mut out[j0..];
            #[cfg(target_arch = "x86_64")]
            #[allow(unsafe_code)]
            // SAFETY: SIMD level was detected at runtime via `x86()`.
            match x86() {
                X86::Avx512 => unsafe {
                    x86::rows_avx512(&a[i0 * k..i1 * k], k, panel, &init, o, n, cols);
                },
                X86::Avx2 => unsafe {
                    x86::rows_avx2(&a[i0 * k..i1 * k], k, panel, &init, o, n, cols);
                },
                X86::Avx => unsafe {
                    x86::rows_avx(&a[i0 * k..i1 * k], k, panel, &init, o, n, cols);
                },
                X86::Sse2 => rows(&a[i0 * k..i1 * k], k, panel, &init, o, n, cols),
            }
            #[cfg(not(target_arch = "x86_64"))]
            rows(&a[i0 * k..i1 * k], k, panel, &init, o, n, cols);
        }
    });
}

#[inline(never)]
fn rows(
    a: &[f32],
    k: usize,
    panel: &[f32],
    init: &[f32; NR],
    out: &mut [f32],
    stride: usize,
    cols: usize,
) {
    let m = a.len() / k;
    #[cfg(not(target_arch = "aarch64"))]
    let mut tile = [[0f32; NR]; MR];
    let mut i = 0;
    while i < m {
        let r_cnt = MR.min(m - i);
        #[cfg(target_arch = "aarch64")]
        {
            if cols == NR {
                let a_slice = &a[i * k..(i + r_cnt) * k];
                let o_slice = &mut out[i * stride..];
                match r_cnt {
                    5 => kernel_store::<5>(a_slice, k, panel, init, o_slice, stride),
                    4 => kernel_store::<4>(a_slice, k, panel, init, o_slice, stride),
                    3 => kernel_store::<3>(a_slice, k, panel, init, o_slice, stride),
                    2 => kernel_store::<2>(a_slice, k, panel, init, o_slice, stride),
                    _ => kernel_store::<1>(a_slice, k, panel, init, o_slice, stride),
                }
                i += r_cnt;
                continue;
            }
            for r in 0..r_cnt {
                let mut one = [[0f32; NR]; 1];
                kernel::<1>(&a[(i + r) * k..(i + r + 1) * k], k, panel, init, &mut one);
                out[(i + r) * stride..(i + r) * stride + cols].copy_from_slice(&one[0][..cols]);
            }
            i += r_cnt;
            continue;
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            if r_cnt == MR {
                kernel::<MR>(&a[i * k..(i + MR) * k], k, panel, init, &mut tile);
            } else {
                for r in 0..r_cnt {
                    let mut one = [[0f32; NR]; 1];
                    kernel::<1>(&a[(i + r) * k..(i + r + 1) * k], k, panel, init, &mut one);
                    tile[r] = one[0];
                }
            }
            for r in 0..r_cnt {
                out[(i + r) * stride..(i + r) * stride + cols].copy_from_slice(&tile[r][..cols]);
            }
            i += r_cnt;
        }
    }
}

#[cfg(not(target_arch = "aarch64"))]
#[inline(always)]
fn kernel<const R: usize>(
    a: &[f32],
    k: usize,
    panel: &[f32],
    init: &[f32; NR],
    out: &mut [[f32; NR]; R],
) {
    let rows: [&[f32]; R] = core::array::from_fn(|r| &a[r * k..(r + 1) * k]);
    let mut acc = [*init; R];
    for (p, b) in panel[..k * NR].as_chunks::<NR>().0.iter().enumerate() {
        for r in 0..R {
            let x = rows[r][p];
            for l in 0..NR {
                acc[r][l] += x * b[l];
            }
        }
    }
    *out = acc;
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
#[allow(unsafe_code)]
fn kernel_acc<const R: usize>(
    a: &[f32],
    k: usize,
    panel: &[f32],
    init: &[f32; NR],
) -> [[core::arch::aarch64::float32x4_t; 4]; R] {
    use core::arch::aarch64::{float32x4_t, vdupq_n_f32, vfmaq_f32, vfmaq_laneq_f32, vld1q_f32};
    const { assert!(NR == 16) };
    assert!(a.len() >= R * k && panel.len() >= k * NR);
    // SAFETY: NEON is mandatory on aarch64; slice lengths are asserted above.
    unsafe {
        let ip = init.as_ptr();
        let start: [float32x4_t; 4] = [
            vld1q_f32(ip),
            vld1q_f32(ip.add(4)),
            vld1q_f32(ip.add(8)),
            vld1q_f32(ip.add(12)),
        ];
        let mut acc = [start; R];
        let (ap, bp) = (a.as_ptr(), panel.as_ptr());
        let a_ptrs: [*const f32; R] = core::array::from_fn(|r| ap.add(r * k));
        macro_rules! step {
            ($l:literal, $p:expr, $av:expr) => {
                let b = bp.add($p * NR);
                let (b0, b1, b2, b3) = (
                    vld1q_f32(b),
                    vld1q_f32(b.add(4)),
                    vld1q_f32(b.add(8)),
                    vld1q_f32(b.add(12)),
                );
                for (acc, x) in acc.iter_mut().zip($av.iter()) {
                    acc[0] = vfmaq_laneq_f32::<$l>(acc[0], b0, *x);
                    acc[1] = vfmaq_laneq_f32::<$l>(acc[1], b1, *x);
                    acc[2] = vfmaq_laneq_f32::<$l>(acc[2], b2, *x);
                    acc[3] = vfmaq_laneq_f32::<$l>(acc[3], b3, *x);
                }
            };
        }
        let k4 = k / 4 * 4;
        let mut p = 0;
        while p < k4 {
            let av: [float32x4_t; R] = core::array::from_fn(|r| vld1q_f32(a_ptrs[r].add(p)));
            step!(0, p, av);
            step!(1, p + 1, av);
            step!(2, p + 2, av);
            step!(3, p + 3, av);
            p += 4;
        }
        for p in k4..k {
            let b = bp.add(p * NR);
            let (b0, b1, b2, b3) = (
                vld1q_f32(b),
                vld1q_f32(b.add(4)),
                vld1q_f32(b.add(8)),
                vld1q_f32(b.add(12)),
            );
            for (r, acc) in acc.iter_mut().enumerate() {
                let x = vdupq_n_f32(*a_ptrs[r].add(p));
                acc[0] = vfmaq_f32(acc[0], b0, x);
                acc[1] = vfmaq_f32(acc[1], b1, x);
                acc[2] = vfmaq_f32(acc[2], b2, x);
                acc[3] = vfmaq_f32(acc[3], b3, x);
            }
        }
        acc
    }
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
#[allow(unsafe_code)]
fn kernel<const R: usize>(
    a: &[f32],
    k: usize,
    panel: &[f32],
    init: &[f32; NR],
    out: &mut [[f32; NR]; R],
) {
    use core::arch::aarch64::vst1q_f32;
    let acc = kernel_acc::<R>(a, k, panel, init);
    // SAFETY: `out` holds `R` rows of `NR = 16` floats.
    unsafe {
        for (o, acc) in out.iter_mut().zip(&acc) {
            for (j, v) in acc.iter().enumerate() {
                vst1q_f32(o.as_mut_ptr().add(4 * j), *v);
            }
        }
    }
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
#[allow(unsafe_code)]
fn kernel_store<const R: usize>(
    a: &[f32],
    k: usize,
    panel: &[f32],
    init: &[f32; NR],
    out: &mut [f32],
    stride: usize,
) {
    use core::arch::aarch64::vst1q_f32;
    assert!(out.len() >= (R - 1) * stride + NR);
    let acc = kernel_acc::<R>(a, k, panel, init);
    // SAFETY: `out` holds at least `(R - 1) * stride + NR` floats (asserted).
    unsafe {
        let op = out.as_mut_ptr();
        for (r, acc) in acc.iter().enumerate() {
            let row = op.add(r * stride);
            vst1q_f32(row, acc[0]);
            vst1q_f32(row.add(4), acc[1]);
            vst1q_f32(row.add(8), acc[2]);
            vst1q_f32(row.add(12), acc[3]);
        }
    }
}

// ---------------------------------------------------------------------------------------------- math & activations

/// Branch-free vectorizable `exp(x)` (~2e-7 relative error).
#[inline(always)]
#[allow(clippy::approx_constant)]
pub fn exp(x: f32) -> f32 {
    let t = (x * core::f32::consts::LOG2_E).clamp(-126.0, 126.0);
    #[cfg(not(target_arch = "x86_64"))]
    let i = t.floor();
    #[cfg(target_arch = "x86_64")]
    let i = {
        let r = (t + 12_582_912.0) - 12_582_912.0;
        if r > t { r - 1.0 } else { r }
    };
    let f = t - i;
    let p = 1.0
        + f * (0.693_147_2
            + f * (0.240_226_5 + f * (0.055_504_11 + f * (0.009_618_129 + f * 0.001_333_355))));
    f32::from_bits(((i + 127.0 + 8_388_608.0).to_bits() - 0x4b00_0000) << 23) * p
}

/// Branch-free vectorizable `ln(x)` for positive normal `x` (<1e-8 relative error).
#[inline(always)]
pub fn ln(x: f32) -> f32 {
    let b = x.to_bits();
    let e = ((b.wrapping_sub(0x3f35_04f3)) as i32) >> 23;
    let m = f32::from_bits(b.wrapping_sub((e as u32) << 23));
    let s = (m - 1.0) / (m + 1.0);
    let z = s * s;
    let p = 2.0
        + z * (0.666_666_7 + z * (0.4 + z * (0.285_714_3 + z * (0.222_222_2 + z * 0.181_818_2))));
    e as f32 * core::f32::consts::LN_2 + s * p
}

/// Shared 4-vector NEON `exp(t / log2(e))` given `t_k` already scaled by `LOG2_E` and clamped to `[-126, 126]`.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
#[allow(unsafe_code, clippy::approx_constant)]
unsafe fn neon_exp2_clamped(
    t: [core::arch::aarch64::float32x4_t; 4],
) -> [core::arch::aarch64::float32x4_t; 4] {
    use core::arch::aarch64::*;
    // SAFETY: register-only NEON (mandatory on aarch64).
    unsafe {
        let v_127 = vdupq_n_s32(127);
        let i0 = vrndmq_f32(t[0]);
        let i1 = vrndmq_f32(t[1]);
        let i2 = vrndmq_f32(t[2]);
        let i3 = vrndmq_f32(t[3]);
        let fr0 = vsubq_f32(t[0], i0);
        let fr1 = vsubq_f32(t[1], i1);
        let fr2 = vsubq_f32(t[2], i2);
        let fr3 = vsubq_f32(t[3], i3);
        let mut p0 = vdupq_n_f32(0.001_333_355);
        let mut p1 = p0;
        let mut p2 = p0;
        let mut p3 = p0;
        for k in [0.009_618_129, 0.055_504_11, 0.240_226_5, 0.693_147_2, 1.0] {
            let ck = vdupq_n_f32(k);
            p0 = vfmaq_f32(ck, p0, fr0);
            p1 = vfmaq_f32(ck, p1, fr1);
            p2 = vfmaq_f32(ck, p2, fr2);
            p3 = vfmaq_f32(ck, p3, fr3);
        }
        [
            vmulq_f32(
                vreinterpretq_f32_s32(vshlq_n_s32::<23>(vaddq_s32(vcvtq_s32_f32(i0), v_127))),
                p0,
            ),
            vmulq_f32(
                vreinterpretq_f32_s32(vshlq_n_s32::<23>(vaddq_s32(vcvtq_s32_f32(i1), v_127))),
                p1,
            ),
            vmulq_f32(
                vreinterpretq_f32_s32(vshlq_n_s32::<23>(vaddq_s32(vcvtq_s32_f32(i2), v_127))),
                p2,
            ),
            vmulq_f32(
                vreinterpretq_f32_s32(vshlq_n_s32::<23>(vaddq_s32(vcvtq_s32_f32(i3), v_127))),
                p3,
            ),
        ]
    }
}

#[cfg(target_arch = "aarch64")]
#[allow(unsafe_code)]
fn swoosh_affine4(x: &mut [f32], a: f32, b: f32, shift: f32, c: f32) {
    use core::arch::aarch64::*;
    // SAFETY: NEON is mandatory on aarch64; every pointer access stays within `x`.
    unsafe {
        let f = |v: f32| vdupq_n_f32(v);
        let (v_a, v_b, v_nshift, v_nc) = (f(a), f(b), f(-shift), f(-c));
        let (v_008, v_zero, v_nlog2e, v_n126) =
            (f(0.08), f(0.0), f(-core::f32::consts::LOG2_E), f(-126.0));
        let n16 = x.len() / 16 * 16;
        let mut p = x.as_mut_ptr();
        let end16 = p.add(n16);
        while p < end16 {
            let v0 = vld1q_f32(p);
            let v1 = vld1q_f32(p.add(4));
            let v2 = vld1q_f32(p.add(8));
            let v3 = vld1q_f32(p.add(12));
            let y0 = vfmaq_f32(v_nshift, v0, v_b);
            let y1 = vfmaq_f32(v_nshift, v1, v_b);
            let y2 = vfmaq_f32(v_nshift, v2, v_b);
            let y3 = vfmaq_f32(v_nshift, v3, v_b);
            let [e0, e1, e2, e3] = neon_exp2_clamped([
                vmaxq_f32(vmulq_f32(vabsq_f32(y0), v_nlog2e), v_n126),
                vmaxq_f32(vmulq_f32(vabsq_f32(y1), v_nlog2e), v_n126),
                vmaxq_f32(vmulq_f32(vabsq_f32(y2), v_nlog2e), v_n126),
                vmaxq_f32(vmulq_f32(vabsq_f32(y3), v_nlog2e), v_n126),
            ]);
            let mut q0 = f(-0.006_452_612_6);
            let (mut q1, mut q2, mut q3) = (q0, q0, q0);
            for k in [
                0.036_084_52,
                -0.095_322_49,
                0.167_647_85,
                -0.240_730_76,
                0.331_798_26,
                -0.499_874_06,
                0.999_996_4,
            ] {
                let ck = f(k);
                q0 = vfmaq_f32(ck, q0, e0);
                q1 = vfmaq_f32(ck, q1, e1);
                q2 = vfmaq_f32(ck, q2, e2);
                q3 = vfmaq_f32(ck, q3, e3);
            }
            let sp0 = vfmaq_f32(vmaxq_f32(y0, v_zero), e0, q0);
            let sp1 = vfmaq_f32(vmaxq_f32(y1, v_zero), e1, q1);
            let sp2 = vfmaq_f32(vmaxq_f32(y2, v_zero), e2, q2);
            let sp3 = vfmaq_f32(vmaxq_f32(y3, v_zero), e3, q3);
            vst1q_f32(p, vfmsq_f32(vfmaq_f32(v_nc, v_a, sp0), v_008, v0));
            vst1q_f32(p.add(4), vfmsq_f32(vfmaq_f32(v_nc, v_a, sp1), v_008, v1));
            vst1q_f32(p.add(8), vfmsq_f32(vfmaq_f32(v_nc, v_a, sp2), v_008, v2));
            vst1q_f32(p.add(12), vfmsq_f32(vfmaq_f32(v_nc, v_a, sp3), v_008, v3));
            p = p.add(16);
        }
    }
    let n16 = x.len() / 16 * 16;
    for v in &mut x[n16..] {
        let y = b * *v - shift;
        let sp = y.max(0.0) + ln(1.0 + exp(-y.abs()));
        *v = a * sp - 0.08 * *v - c;
    }
}

/// `swoosh(x) = softplus(v - shift) - 0.08 * v - c`, in place.
pub fn swoosh_inplace(x: &mut [f32], shift: f32, c: f32) {
    #[cfg(target_arch = "aarch64")]
    {
        swoosh_affine4(x, 1.0, 1.0, shift, c);
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        map(x, |v| {
            let y = v - shift;
            (y.max(0.0) + ln(1.0 + exp(-y.abs()))) - 0.08 * v - c
        });
    }
}

/// `swash(x) = 0.25 * softplus(4*v - 1.0) - 0.08 * v - 0.07831542`, in place.
pub fn swash_inplace(x: &mut [f32]) {
    #[cfg(target_arch = "aarch64")]
    {
        swoosh_affine4(x, 0.25, 4.0, 1.0, 0.078_315_42);
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        map(x, |v| {
            let y = 4.0 * v - 1.0;
            0.25 * (y.max(0.0) + ln(1.0 + exp(-y.abs()))) - 0.08 * v - 0.078_315_42
        });
    }
}

/// `silu(x) = x * sigmoid(x)`, in place.
pub fn silu_inplace(x: &mut [f32]) {
    #[cfg(target_arch = "aarch64")]
    {
        logistic_neon(x, true);
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        map(x, |v| v * sigmoid(v));
    }
}

/// `sigmoid(x) = 1 / (1 + exp(-x))`, in place.
pub fn sigmoid_inplace(x: &mut [f32]) {
    #[cfg(target_arch = "aarch64")]
    {
        logistic_neon(x, false);
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        map(x, sigmoid);
    }
}

#[cfg(target_arch = "aarch64")]
#[inline(never)]
#[allow(unsafe_code)]
fn logistic_neon(x: &mut [f32], mul_x: bool) {
    use core::arch::aarch64::*;
    // SAFETY: NEON is mandatory on aarch64; every pointer access stays within `x`.
    unsafe {
        let f = |v: f32| vdupq_n_f32(v);
        let (v_nlog2e, v_126, v_n126, v_one) =
            (f(-core::f32::consts::LOG2_E), f(126.0), f(-126.0), f(1.0));
        let n16 = x.len() / 16 * 16;
        let mut p = x.as_mut_ptr();
        let end16 = p.add(n16);
        while p < end16 {
            let v0 = vld1q_f32(p);
            let v1 = vld1q_f32(p.add(4));
            let v2 = vld1q_f32(p.add(8));
            let v3 = vld1q_f32(p.add(12));
            let [e0, e1, e2, e3] = neon_exp2_clamped([
                vmaxq_f32(vminq_f32(vmulq_f32(v0, v_nlog2e), v_126), v_n126),
                vmaxq_f32(vminq_f32(vmulq_f32(v1, v_nlog2e), v_126), v_n126),
                vmaxq_f32(vminq_f32(vmulq_f32(v2, v_nlog2e), v_126), v_n126),
                vmaxq_f32(vminq_f32(vmulq_f32(v3, v_nlog2e), v_126), v_n126),
            ]);
            let (n0, n1, n2, n3) = if mul_x {
                (v0, v1, v2, v3)
            } else {
                (v_one, v_one, v_one, v_one)
            };
            vst1q_f32(p, vdivq_f32(n0, vaddq_f32(v_one, e0)));
            vst1q_f32(p.add(4), vdivq_f32(n1, vaddq_f32(v_one, e1)));
            vst1q_f32(p.add(8), vdivq_f32(n2, vaddq_f32(v_one, e2)));
            vst1q_f32(p.add(12), vdivq_f32(n3, vaddq_f32(v_one, e3)));
            p = p.add(16);
        }
    }
    let n16 = x.len() / 16 * 16;
    for v in &mut x[n16..] {
        *v = if mul_x { *v * sigmoid(*v) } else { sigmoid(*v) };
    }
}

/// Grouped 1D conv (group size 4) with ReLU for the stateless/hybrid decoder.
pub fn dec_conv_g4(w: &[f32], rows: &[f32], d: usize, k1: usize, out: &mut [f32]) {
    assert!(
        d.is_multiple_of(4)
            && out.len() >= d
            && rows.len() >= k1 * d
            && w.len() >= (d / 4) * k1 * 16
    );
    #[cfg(target_arch = "aarch64")]
    #[allow(unsafe_code)]
    // SAFETY: NEON is mandatory on aarch64; slice lengths are asserted above.
    unsafe {
        use core::arch::aarch64::*;
        let zero = vdupq_n_f32(0.0);
        let ng = d / 4;
        let wp0 = w.as_ptr();
        let rp0 = rows.as_ptr();
        let op = out.as_mut_ptr();
        for g in 0..ng {
            let mut acc = zero;
            let mut wp = wp0.add(g * k1 * 16);
            let mut rp = rp0.add(g * 4);
            for _ in 0..k1 {
                let x = vld1q_f32(rp);
                acc = vfmaq_laneq_f32::<0>(acc, vld1q_f32(wp), x);
                acc = vfmaq_laneq_f32::<1>(acc, vld1q_f32(wp.add(4)), x);
                acc = vfmaq_laneq_f32::<2>(acc, vld1q_f32(wp.add(8)), x);
                acc = vfmaq_laneq_f32::<3>(acc, vld1q_f32(wp.add(12)), x);
                wp = wp.add(16);
                rp = rp.add(d);
            }
            vst1q_f32(op.add(g * 4), vmaxq_f32(acc, zero));
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    vector(
        #[inline(always)]
        || {
            let ng = d / 4;
            for g in 0..ng {
                let mut acc = [0.0f32; 4];
                for k in 0..k1 {
                    let x = &rows[k * d + g * 4..k * d + g * 4 + 4];
                    let wb = (g * k1 + k) * 16;
                    for i in 0..4 {
                        let xi = x[i];
                        for l in 0..4 {
                            acc[l] += w[wb + i * 4 + l] * xi;
                        }
                    }
                }
                for l in 0..4 {
                    out[g * 4 + l] = acc[l].max(0.0);
                }
            }
        },
    );
}

/// In-place softmax over `x`.
pub fn softmax_inplace(x: &mut [f32]) {
    if x.is_empty() {
        return;
    }
    #[cfg(target_arch = "aarch64")]
    #[allow(unsafe_code)]
    // SAFETY: NEON is mandatory on aarch64; accesses stay within `x`.
    unsafe {
        use core::arch::aarch64::*;
        let n16 = x.len() / 16 * 16;
        let ptr = x.as_mut_ptr();
        let mut m0 = vdupq_n_f32(f32::MIN);
        let (mut m1, mut m2, mut m3) = (m0, m0, m0);
        let mut p = ptr;
        let end16 = ptr.add(n16);
        while p < end16 {
            m0 = vmaxq_f32(m0, vld1q_f32(p));
            m1 = vmaxq_f32(m1, vld1q_f32(p.add(4)));
            m2 = vmaxq_f32(m2, vld1q_f32(p.add(8)));
            m3 = vmaxq_f32(m3, vld1q_f32(p.add(12)));
            p = p.add(16);
        }
        let mut max = vmaxvq_f32(vmaxq_f32(vmaxq_f32(m0, m1), vmaxq_f32(m2, m3)));
        for &v in &x[n16..] {
            if v > max {
                max = v;
            }
        }
        let v_max = vdupq_n_f32(max);
        let v_log2e = vdupq_n_f32(core::f32::consts::LOG2_E);
        let v_n126 = vdupq_n_f32(-126.0);
        let mut s0 = vdupq_n_f32(0.0);
        let (mut s1, mut s2, mut s3) = (s0, s0, s0);
        p = ptr;
        while p < end16 {
            let [e0, e1, e2, e3] = neon_exp2_clamped([
                vmaxq_f32(vmulq_f32(vsubq_f32(vld1q_f32(p), v_max), v_log2e), v_n126),
                vmaxq_f32(
                    vmulq_f32(vsubq_f32(vld1q_f32(p.add(4)), v_max), v_log2e),
                    v_n126,
                ),
                vmaxq_f32(
                    vmulq_f32(vsubq_f32(vld1q_f32(p.add(8)), v_max), v_log2e),
                    v_n126,
                ),
                vmaxq_f32(
                    vmulq_f32(vsubq_f32(vld1q_f32(p.add(12)), v_max), v_log2e),
                    v_n126,
                ),
            ]);
            vst1q_f32(p, e0);
            vst1q_f32(p.add(4), e1);
            vst1q_f32(p.add(8), e2);
            vst1q_f32(p.add(12), e3);
            s0 = vaddq_f32(s0, e0);
            s1 = vaddq_f32(s1, e1);
            s2 = vaddq_f32(s2, e2);
            s3 = vaddq_f32(s3, e3);
            p = p.add(16);
        }
        let mut sum = vaddvq_f32(vaddq_f32(vaddq_f32(s0, s1), vaddq_f32(s2, s3)));
        for v in &mut x[n16..] {
            let e = exp(*v - max);
            *v = e;
            sum += e;
        }
        let inv = 1.0 / sum;
        let v_inv = vdupq_n_f32(inv);
        p = ptr;
        while p < end16 {
            vst1q_f32(p, vmulq_f32(vld1q_f32(p), v_inv));
            vst1q_f32(p.add(4), vmulq_f32(vld1q_f32(p.add(4)), v_inv));
            vst1q_f32(p.add(8), vmulq_f32(vld1q_f32(p.add(8)), v_inv));
            vst1q_f32(p.add(12), vmulq_f32(vld1q_f32(p.add(12)), v_inv));
            p = p.add(16);
        }
        for v in &mut x[n16..] {
            *v *= inv;
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    vector(
        #[inline(always)]
        || {
            let mut m = [f32::MIN; 8];
            for c in x.chunks(8) {
                for (m, &v) in m.iter_mut().zip(c) {
                    *m = m.max(v);
                }
            }
            let max = m.iter().copied().fold(f32::MIN, f32::max);
            for v in x.iter_mut() {
                *v = exp(*v - max);
            }
            let mut s = [0f32; 8];
            for c in x.chunks(8) {
                for (s, &v) in s.iter_mut().zip(c) {
                    *s += v;
                }
            }
            let inv = 1.0 / s.iter().sum::<f32>();
            for v in x.iter_mut() {
                *v *= inv;
            }
        },
    );
}

/// Exact GELU in place: `0.5 * x * (1 + erf(x / sqrt(2)))`.
pub fn gelu_inplace(x: &mut [f32]) {
    #[cfg(target_arch = "aarch64")]
    #[allow(unsafe_code)]
    // SAFETY: NEON is mandatory on aarch64; accesses stay within `x`.
    unsafe {
        use core::arch::aarch64::*;
        let n16 = x.len() / 16 * 16;
        let ptr = x.as_mut_ptr();
        let f = |v: f32| vdupq_n_f32(v);
        let v_inv_sqrt2 = f(core::f32::consts::FRAC_1_SQRT_2);
        let v_p = f(0.327_591_1);
        let (v_one, v_half) = (f(1.0), f(0.5));
        let (v_nlog2e, v_n126) = (f(-core::f32::consts::LOG2_E), f(-126.0));
        let v_sign = vdupq_n_u32(0x8000_0000);
        let mut p = ptr;
        let end16 = ptr.add(n16);
        while p < end16 {
            let x0 = vld1q_f32(p);
            let x1 = vld1q_f32(p.add(4));
            let x2 = vld1q_f32(p.add(8));
            let x3 = vld1q_f32(p.add(12));
            let z0 = vmulq_f32(x0, v_inv_sqrt2);
            let z1 = vmulq_f32(x1, v_inv_sqrt2);
            let z2 = vmulq_f32(x2, v_inv_sqrt2);
            let z3 = vmulq_f32(x3, v_inv_sqrt2);
            let t0 = vdivq_f32(v_one, vfmaq_f32(v_one, v_p, vabsq_f32(z0)));
            let t1 = vdivq_f32(v_one, vfmaq_f32(v_one, v_p, vabsq_f32(z1)));
            let t2 = vdivq_f32(v_one, vfmaq_f32(v_one, v_p, vabsq_f32(z2)));
            let t3 = vdivq_f32(v_one, vfmaq_f32(v_one, v_p, vabsq_f32(z3)));
            let [e0, e1, e2, e3] = neon_exp2_clamped([
                vmaxq_f32(vmulq_f32(vmulq_f32(z0, z0), v_nlog2e), v_n126),
                vmaxq_f32(vmulq_f32(vmulq_f32(z1, z1), v_nlog2e), v_n126),
                vmaxq_f32(vmulq_f32(vmulq_f32(z2, z2), v_nlog2e), v_n126),
                vmaxq_f32(vmulq_f32(vmulq_f32(z3, z3), v_nlog2e), v_n126),
            ]);
            let mut q0 = f(1.061_405_4);
            let (mut q1, mut q2, mut q3) = (q0, q0, q0);
            for k in [-1.453_152, 1.421_413_7, -0.284_496_74, 0.254_829_6] {
                let ck = f(k);
                q0 = vfmaq_f32(ck, q0, t0);
                q1 = vfmaq_f32(ck, q1, t1);
                q2 = vfmaq_f32(ck, q2, t2);
                q3 = vfmaq_f32(ck, q3, t3);
            }
            let erf0 = vfmsq_f32(v_one, vmulq_f32(t0, q0), e0);
            let erf1 = vfmsq_f32(v_one, vmulq_f32(t1, q1), e1);
            let erf2 = vfmsq_f32(v_one, vmulq_f32(t2, q2), e2);
            let erf3 = vfmsq_f32(v_one, vmulq_f32(t3, q3), e3);
            let s0 = vreinterpretq_f32_u32(veorq_u32(
                vreinterpretq_u32_f32(erf0),
                vandq_u32(vreinterpretq_u32_f32(z0), v_sign),
            ));
            let s1 = vreinterpretq_f32_u32(veorq_u32(
                vreinterpretq_u32_f32(erf1),
                vandq_u32(vreinterpretq_u32_f32(z1), v_sign),
            ));
            let s2 = vreinterpretq_f32_u32(veorq_u32(
                vreinterpretq_u32_f32(erf2),
                vandq_u32(vreinterpretq_u32_f32(z2), v_sign),
            ));
            let s3 = vreinterpretq_f32_u32(veorq_u32(
                vreinterpretq_u32_f32(erf3),
                vandq_u32(vreinterpretq_u32_f32(z3), v_sign),
            ));
            vst1q_f32(p, vmulq_f32(vmulq_f32(v_half, x0), vaddq_f32(v_one, s0)));
            vst1q_f32(
                p.add(4),
                vmulq_f32(vmulq_f32(v_half, x1), vaddq_f32(v_one, s1)),
            );
            vst1q_f32(
                p.add(8),
                vmulq_f32(vmulq_f32(v_half, x2), vaddq_f32(v_one, s2)),
            );
            vst1q_f32(
                p.add(12),
                vmulq_f32(vmulq_f32(v_half, x3), vaddq_f32(v_one, s3)),
            );
            p = p.add(16);
        }
        for v in &mut x[n16..] {
            *v = gelu_scalar(*v);
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    map(x, gelu_scalar);
}

#[inline(always)]
pub(crate) fn gelu_scalar(v: f32) -> f32 {
    let z = v * core::f32::consts::FRAC_1_SQRT_2;
    let t = 1.0 / (1.0 + 0.327_591_1 * z.abs());
    let poly = t
        * (0.254_829_6
            + t * (-0.284_496_74 + t * (1.421_413_7 + t * (-1.453_152 + t * 1.061_405_4))));
    let erf = 1.0 - poly * exp(-z * z);
    0.5 * v * (1.0 + if z < 0.0 { -erf } else { erf })
}

/// Sum of `x[i]^2`.
#[inline(always)]
pub fn sum_sq(x: &[f32]) -> f32 {
    #[cfg(target_arch = "aarch64")]
    #[allow(unsafe_code)]
    // SAFETY: NEON is mandatory on aarch64; accesses stay within `x`.
    unsafe {
        use core::arch::aarch64::*;
        let n16 = x.len() / 16 * 16;
        let ptr = x.as_ptr();
        let mut s0 = vdupq_n_f32(0.0);
        let (mut s1, mut s2, mut s3) = (s0, s0, s0);
        let mut p = ptr;
        let end16 = ptr.add(n16);
        while p < end16 {
            let v0 = vld1q_f32(p);
            let v1 = vld1q_f32(p.add(4));
            let v2 = vld1q_f32(p.add(8));
            let v3 = vld1q_f32(p.add(12));
            s0 = vfmaq_f32(s0, v0, v0);
            s1 = vfmaq_f32(s1, v1, v1);
            s2 = vfmaq_f32(s2, v2, v2);
            s3 = vfmaq_f32(s3, v3, v3);
            p = p.add(16);
        }
        let mut sum = vaddvq_f32(vaddq_f32(vaddq_f32(s0, s1), vaddq_f32(s2, s3)));
        for &v in &x[n16..] {
            sum += v * v;
        }
        sum
    }
    #[cfg(not(target_arch = "aarch64"))]
    vector(
        #[inline(always)]
        || {
            let mut s = [0.0f32; 8];
            for c in x.chunks(8) {
                for (a, &v) in s.iter_mut().zip(c) {
                    *a += v * v;
                }
            }
            s.iter().sum()
        },
    )
}

/// Sum of `(x[i] - b[i])^2`.
#[inline(always)]
pub fn sum_diff_sq(x: &[f32], b: &[f32]) -> f32 {
    assert_eq!(x.len(), b.len());
    #[cfg(target_arch = "aarch64")]
    #[allow(unsafe_code)]
    // SAFETY: NEON is mandatory on aarch64; `x` and `b` have identical length.
    unsafe {
        use core::arch::aarch64::*;
        let n16 = x.len() / 16 * 16;
        let mut xp = x.as_ptr();
        let mut bp = b.as_ptr();
        let end16 = xp.add(n16);
        let mut s0 = vdupq_n_f32(0.0);
        let (mut s1, mut s2, mut s3) = (s0, s0, s0);
        while xp < end16 {
            let d0 = vsubq_f32(vld1q_f32(xp), vld1q_f32(bp));
            let d1 = vsubq_f32(vld1q_f32(xp.add(4)), vld1q_f32(bp.add(4)));
            let d2 = vsubq_f32(vld1q_f32(xp.add(8)), vld1q_f32(bp.add(8)));
            let d3 = vsubq_f32(vld1q_f32(xp.add(12)), vld1q_f32(bp.add(12)));
            s0 = vfmaq_f32(s0, d0, d0);
            s1 = vfmaq_f32(s1, d1, d1);
            s2 = vfmaq_f32(s2, d2, d2);
            s3 = vfmaq_f32(s3, d3, d3);
            xp = xp.add(16);
            bp = bp.add(16);
        }
        let mut sum = vaddvq_f32(vaddq_f32(vaddq_f32(s0, s1), vaddq_f32(s2, s3)));
        for (&v, &bv) in x[n16..].iter().zip(&b[n16..]) {
            let d = v - bv;
            sum += d * d;
        }
        sum
    }
    #[cfg(not(target_arch = "aarch64"))]
    vector(
        #[inline(always)]
        || {
            let mut s = [0.0f32; 8];
            for (xc, bc) in x.chunks(8).zip(b.chunks(8)) {
                for ((a, &v), &bv) in s.iter_mut().zip(xc).zip(bc) {
                    let d = v - bv;
                    *a += d * d;
                }
            }
            s.iter().sum()
        },
    )
}

/// LayerNorm (`eps = 1e-5`) over each row of length `d` in `x`.
pub fn layer_norm_inplace(x: &mut [f32], d: usize, w: &[f32], b: &[f32]) {
    assert!(w.len() == d && b.len() == d);
    let inv_d = 1.0 / d as f32;
    #[cfg(target_arch = "aarch64")]
    #[allow(unsafe_code)]
    // SAFETY: NEON is mandatory on aarch64; row lengths match `w` and `b`.
    unsafe {
        use core::arch::aarch64::*;
        let d16 = d / 16 * 16;
        let wp = w.as_ptr();
        let bp = b.as_ptr();
        for r in x.chunks_exact_mut(d) {
            let rp = r.as_mut_ptr();
            let mut s0 = vdupq_n_f32(0.0);
            let (mut s1, mut s2, mut s3) = (s0, s0, s0);
            let mut p = rp as *const f32;
            let end16 = p.add(d16);
            while p < end16 {
                s0 = vaddq_f32(s0, vld1q_f32(p));
                s1 = vaddq_f32(s1, vld1q_f32(p.add(4)));
                s2 = vaddq_f32(s2, vld1q_f32(p.add(8)));
                s3 = vaddq_f32(s3, vld1q_f32(p.add(12)));
                p = p.add(16);
            }
            let mut sum = vaddvq_f32(vaddq_f32(vaddq_f32(s0, s1), vaddq_f32(s2, s3)));
            for &v in &r[d16..] {
                sum += v;
            }
            let mean = sum * inv_d;
            let v_mean = vdupq_n_f32(mean);
            let mut q0 = vdupq_n_f32(0.0);
            let (mut q1, mut q2, mut q3) = (q0, q0, q0);
            p = rp as *const f32;
            while p < end16 {
                let a0 = vsubq_f32(vld1q_f32(p), v_mean);
                let a1 = vsubq_f32(vld1q_f32(p.add(4)), v_mean);
                let a2 = vsubq_f32(vld1q_f32(p.add(8)), v_mean);
                let a3 = vsubq_f32(vld1q_f32(p.add(12)), v_mean);
                q0 = vfmaq_f32(q0, a0, a0);
                q1 = vfmaq_f32(q1, a1, a1);
                q2 = vfmaq_f32(q2, a2, a2);
                q3 = vfmaq_f32(q3, a3, a3);
                p = p.add(16);
            }
            let mut var = vaddvq_f32(vaddq_f32(vaddq_f32(q0, q1), vaddq_f32(q2, q3)));
            for &v in &r[d16..] {
                let t = v - mean;
                var += t * t;
            }
            let inv = 1.0 / (var * inv_d + 1e-5).sqrt();
            let v_inv = vdupq_n_f32(inv);
            let (mut mp, mut wq, mut bq) = (rp, wp, bp);
            let end_m = rp.add(d16);
            while mp < end_m {
                let a0 = vmulq_f32(vsubq_f32(vld1q_f32(mp), v_mean), v_inv);
                let a1 = vmulq_f32(vsubq_f32(vld1q_f32(mp.add(4)), v_mean), v_inv);
                let a2 = vmulq_f32(vsubq_f32(vld1q_f32(mp.add(8)), v_mean), v_inv);
                let a3 = vmulq_f32(vsubq_f32(vld1q_f32(mp.add(12)), v_mean), v_inv);
                vst1q_f32(mp, vfmaq_f32(vld1q_f32(bq), a0, vld1q_f32(wq)));
                vst1q_f32(
                    mp.add(4),
                    vfmaq_f32(vld1q_f32(bq.add(4)), a1, vld1q_f32(wq.add(4))),
                );
                vst1q_f32(
                    mp.add(8),
                    vfmaq_f32(vld1q_f32(bq.add(8)), a2, vld1q_f32(wq.add(8))),
                );
                vst1q_f32(
                    mp.add(12),
                    vfmaq_f32(vld1q_f32(bq.add(12)), a3, vld1q_f32(wq.add(12))),
                );
                mp = mp.add(16);
                wq = wq.add(16);
                bq = bq.add(16);
            }
            for ((v, &wv), &bv) in r[d16..].iter_mut().zip(&w[d16..]).zip(&b[d16..]) {
                *v = (*v - mean) * inv * wv + bv;
            }
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    vector(
        #[inline(always)]
        || {
            for r in x.chunks_exact_mut(d) {
                let mean = r.iter().sum::<f32>() * inv_d;
                let var = r.iter().map(|v| (v - mean) * (v - mean)).sum::<f32>() * inv_d;
                let inv = 1.0 / (var + 1e-5).sqrt();
                for ((v, &wv), &bv) in r.iter_mut().zip(w).zip(b) {
                    *v = (*v - mean) * inv * wv + bv;
                }
            }
        },
    );
}

/// Run `f` under runtime-detected AVX / AVX2+FMA / AVX-512 target features on `x86_64`.
#[inline(always)]
pub fn vector<R>(f: impl FnOnce() -> R) -> R {
    #[cfg(target_arch = "x86_64")]
    {
        #[target_feature(enable = "avx")]
        fn avx<R>(f: impl FnOnce() -> R) -> R {
            f()
        }
        #[target_feature(enable = "avx2,fma")]
        fn avx2<R>(f: impl FnOnce() -> R) -> R {
            f()
        }
        #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl,avx2,fma")]
        fn avx512<R>(f: impl FnOnce() -> R) -> R {
            f()
        }
        #[allow(unsafe_code)]
        // SAFETY: SIMD level was detected at runtime via `x86()`.
        match x86() {
            X86::Avx512 => return unsafe { avx512(f) },
            X86::Avx2 => return unsafe { avx2(f) },
            X86::Avx => return unsafe { avx(f) },
            X86::Sse2 => {}
        }
    }
    f()
}

#[inline(always)]
pub fn map(x: &mut [f32], f: impl Fn(f32) -> f32) {
    vector(
        #[inline(always)]
        || x.iter_mut().for_each(|v| *v = f(*v)),
    );
}

#[inline(always)]
pub fn log_sum_exp(v: &[f32], m: f32) -> f32 {
    #[cfg(target_arch = "aarch64")]
    #[allow(unsafe_code)]
    let sum = unsafe {
        // SAFETY: NEON is mandatory on aarch64; all loads stay within `v`.
        use core::arch::aarch64::*;
        let n16 = v.len() / 16 * 16;
        let v_max = vdupq_n_f32(m);
        let v_log2e = vdupq_n_f32(core::f32::consts::LOG2_E);
        let v_126 = vdupq_n_f32(126.0);
        let v_n126 = vdupq_n_f32(-126.0);
        let mut s0 = vdupq_n_f32(0.0);
        let (mut s1, mut s2, mut s3) = (s0, s0, s0);
        let mut p = v.as_ptr();
        let end16 = p.add(n16);
        while p < end16 {
            let [e0, e1, e2, e3] = neon_exp2_clamped([
                vmaxq_f32(
                    vminq_f32(vmulq_f32(vsubq_f32(vld1q_f32(p), v_max), v_log2e), v_126),
                    v_n126,
                ),
                vmaxq_f32(
                    vminq_f32(
                        vmulq_f32(vsubq_f32(vld1q_f32(p.add(4)), v_max), v_log2e),
                        v_126,
                    ),
                    v_n126,
                ),
                vmaxq_f32(
                    vminq_f32(
                        vmulq_f32(vsubq_f32(vld1q_f32(p.add(8)), v_max), v_log2e),
                        v_126,
                    ),
                    v_n126,
                ),
                vmaxq_f32(
                    vminq_f32(
                        vmulq_f32(vsubq_f32(vld1q_f32(p.add(12)), v_max), v_log2e),
                        v_126,
                    ),
                    v_n126,
                ),
            ]);
            s0 = vaddq_f32(s0, e0);
            s1 = vaddq_f32(s1, e1);
            s2 = vaddq_f32(s2, e2);
            s3 = vaddq_f32(s3, e3);
            p = p.add(16);
        }
        let mut total = vaddvq_f32(vaddq_f32(vaddq_f32(s0, s1), vaddq_f32(s2, s3)));
        for &x in &v[n16..] {
            total += exp(x - m);
        }
        total
    };
    #[cfg(not(target_arch = "aarch64"))]
    let sum = vector(
        #[inline(always)]
        || {
            let mut acc = [0.0f32; 8];
            let (chunks, rem) = v.as_chunks::<8>();
            for c in chunks {
                for l in 0..8 {
                    acc[l] += exp(c[l] - m);
                }
            }
            let mut total: f32 = acc.iter().sum();
            for &x in rem {
                total += exp(x - m);
            }
            total
        },
    );
    m + sum.ln()
}

#[inline(always)]
pub fn sigmoid(x: f32) -> f32 {
    1.0 / (1.0 + exp(-x))
}

#[inline(always)]
pub fn tanh(x: f32) -> f32 {
    1.0 - 2.0 / (exp(2.0 * x) + 1.0)
}

// ---------------------------------------------------------------------------------------------- integer weights

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(dead_code)]
pub enum Path {
    F32,
    Scalar,
    Neon,
    Dot,
    Mmla,
    X86,
}

const RPMAX: usize = 4;
const MMLA_LANES: [(usize, usize); 4] = [(0, 0), (0, 1), (1, 0), (1, 1)];

pub fn path() -> Path {
    #[cfg(target_arch = "aarch64")]
    {
        static P: std::sync::OnceLock<Path> = std::sync::OnceLock::new();
        *P.get_or_init(|| {
            let mmla = std::arch::is_aarch64_feature_detected!("i8mm");
            let dot = std::arch::is_aarch64_feature_detected!("dotprod");
            // On Apple Silicon, sdot matches smmla throughput without row-pair interleaving overhead.
            if mmla && dot && !cfg!(target_vendor = "apple") {
                Path::Mmla
            } else if dot {
                Path::Dot
            } else {
                Path::Neon
            }
        })
    }
    #[cfg(target_arch = "x86_64")]
    {
        static P: std::sync::OnceLock<Path> = std::sync::OnceLock::new();
        *P.get_or_init(|| {
            if x86() >= X86::Avx2 {
                Path::X86
            } else {
                Path::F32
            }
        })
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        Path::F32
    }
}

#[cfg(target_arch = "aarch64")]
fn has_i8mm() -> bool {
    std::arch::is_aarch64_feature_detected!("i8mm")
        && std::arch::is_aarch64_feature_detected!("dotprod")
}

/// Packed INT4 / INT8 weights (`n x k`) with per-group `f32` scales.
pub struct Quant {
    pub n: usize,
    pub k: usize,
    group: usize,
    int4: bool,
    lay: Lay,
    w: Vec<u8>,
    s: Vec<f32>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Lay {
    Pair,
    Dot4,
}

impl Lay {
    #[inline]
    fn width(self) -> usize {
        8
    }
}

#[inline(always)]
fn place(lay: Lay, int4: bool, o: usize, kk: usize) -> (usize, bool) {
    match (lay, int4) {
        (Lay::Pair, false) => ((o / 2) * 16 + (o % 2) * 8 + (kk / 8) * 64 + kk % 8, false),
        (Lay::Pair, true) => (
            (o / 2) * 16 + (o % 2) * 8 + (kk / 16) * 64 + kk % 8,
            !(kk / 8).is_multiple_of(2),
        ),
        (Lay::Dot4, false) => ((kk / 4) * 32 + (o / 4) * 16 + (o % 4) * 4 + kk % 4, false),
        (Lay::Dot4, true) => (
            (kk / 8) * 32 + (o / 4) * 16 + (o % 4) * 4 + kk % 4,
            !(kk / 4).is_multiple_of(2),
        ),
    }
}

struct Act {
    q: Vec<i8>,
    s: Vec<f32>,
}

impl Quant {
    pub fn new(
        n: usize,
        k: usize,
        group: usize,
        int4: bool,
        code: impl Fn(usize, usize) -> i8,
        scale: impl Fn(usize, usize) -> f32,
    ) -> Quant {
        let lay = if path() == Path::Dot {
            Lay::Dot4
        } else {
            Lay::Pair
        };
        Quant::with_layout(n, k, group, int4, lay, code, scale)
    }

    fn with_layout(
        n: usize,
        k: usize,
        group: usize,
        int4: bool,
        lay: Lay,
        code: impl Fn(usize, usize) -> i8,
        scale: impl Fn(usize, usize) -> f32,
    ) -> Quant {
        assert!(n > 0 && group > 0 && group.is_multiple_of(16) && k.is_multiple_of(group));
        let wd = lay.width();
        let pb = k * wd / if int4 { 2 } else { 1 };
        let ng = k / group;
        let np = n.div_ceil(wd);
        let mut w = vec![0u8; np * pb];
        let mut s = vec![0.0f32; np * ng * wd];
        for j in 0..n {
            let (jp, o) = (j / wd, j % wd);
            for kk in 0..k {
                let v = code(j, kk);
                let (b, hi) = place(lay, int4, o, kk);
                if int4 {
                    debug_assert!((-8..=7).contains(&v));
                    let nib = v as u8 & 15;
                    w[jp * pb + b] |= if hi { nib << 4 } else { nib };
                } else {
                    w[jp * pb + b] = v as u8;
                }
            }
            for c in 0..ng {
                s[(jp * ng + c) * wd + o] = scale(j, c) / if int4 { 16.0 } else { 1.0 };
            }
        }
        Quant {
            n,
            k,
            group,
            int4,
            lay,
            w,
            s,
        }
    }

    #[inline]
    fn panel_bytes(&self) -> usize {
        self.k * self.lay.width() / if self.int4 { 2 } else { 1 }
    }

    fn at(&self, j: usize, kk: usize) -> (i8, f32) {
        let wd = self.lay.width();
        let (jp, o) = (j / wd, j % wd);
        let (b, hi) = place(self.lay, self.int4, o, kk);
        let b = self.w[jp * self.panel_bytes() + b];
        let v = if self.int4 {
            (if hi { b & 0xf0 } else { b << 4 }) as i8
        } else {
            b as i8
        };
        (
            v,
            self.s[(jp * (self.k / self.group) + kk / self.group) * wd + o],
        )
    }

    pub(crate) fn gemm(&self, a: &[f32], m: usize, bias: Option<&[f32]>) -> Vec<f32> {
        self.gemm_as(a, m, bias, false)
    }

    fn gemm_wide(&self, a: &[f32], m: usize, bias: Option<&[f32]>) -> Vec<f32> {
        let n = self.n;
        let two = self.gemm_as(a, 2 * m, None, true);
        let mut out = crate::pool::any(m * n);
        for (r, o) in out.chunks_exact_mut(n).enumerate() {
            let (hi, lo) = (
                &two[2 * r * n..(2 * r + 1) * n],
                &two[(2 * r + 1) * n..(2 * r + 2) * n],
            );
            match bias {
                Some(b) => {
                    for (((o, &h), &l), &b) in o.iter_mut().zip(hi).zip(lo).zip(b) {
                        *o = h + l + b;
                    }
                }
                None => {
                    for ((o, &h), &l) in o.iter_mut().zip(hi).zip(lo) {
                        *o = h + l;
                    }
                }
            }
        }
        crate::pool::give(two);
        out
    }

    fn gemm_as(&self, a: &[f32], m: usize, bias: Option<&[f32]>, wide: bool) -> Vec<f32> {
        let per = if wide { 2 } else { 1 };
        assert!(
            m.is_multiple_of(per)
                && a.len() >= m / per * self.k
                && bias.is_none_or(|b| b.len() >= self.n)
        );
        if m == 0 {
            return Vec::new();
        }
        let a = &a[..m / per * self.k];
        let path = path();
        assert!(
            !wide || !matches!(path, Path::F32 | Path::X86),
            "16-bit activations: ARM integer kernels only"
        );
        if !matches!(path, Path::F32 | Path::X86) && self.lay == Lay::Dot4 {
            return self.gemm4(a, m, bias, wide);
        }
        let mut out = crate::pool::any(m * self.n);
        if path == Path::F32 {
            blocked(a, self, bias, &mut out);
            return out;
        }
        #[cfg(target_arch = "x86_64")]
        if path == Path::X86 {
            self.gemm_x86(a, m, bias, &mut out);
            return out;
        }
        #[cfg(target_arch = "aarch64")]
        let path = match path {
            Path::Dot if has_i8mm() => Path::Mmla,
            Path::Dot => Path::Neon,
            p => p,
        };
        let (n, k, g) = (self.n, self.k, self.group);
        let pairs = m.div_ceil(2);
        let np = n.div_ceil(8);
        static ZERO_BIAS: [f32; 4096] = [0.0; 4096];
        let zero = if bias.is_some() || np * 8 <= ZERO_BIAS.len() {
            Vec::new()
        } else {
            crate::pool::zeros(np * 8)
        };
        let bias = bias.unwrap_or(if zero.is_empty() {
            &ZERO_BIAS[..np * 8]
        } else {
            &zero
        });
        let work = m * n * k;
        const MBP: usize = 16;
        let mbp = crate::par::block_rows(2 * pairs, 2 * MBP) / 2;
        let threads = crate::par::threads();
        if threads > 1
            && pairs.div_ceil(mbp) < 2 * threads
            && np >= 2 * threads
            && work >= crate::par::MIN_WORK
        {
            let act = if wide {
                pack_act16(a, m / 2, k, g)
            } else {
                pack_act(a, m, k, g)
            };
            let pg = np.div_ceil(4 * threads);
            let out_ptr = OutPtr(out.as_mut_ptr());
            let out_len = out.len();
            crate::par::run(np.div_ceil(pg), &|grp| {
                let (jp0, jp1) = (grp * pg, (grp * pg + pg).min(np));
                #[allow(unsafe_code)]
                // SAFETY: each `grp` writes exclusively to columns `[jp0 * 8 .. (jp1 * 8).min(n))` across all rows.
                unsafe {
                    self.block_raw(
                        path,
                        &act,
                        0,
                        pairs,
                        m,
                        jp0,
                        jp1,
                        bias,
                        out_ptr.as_ptr(),
                        out_len,
                        0,
                        0,
                        n,
                    );
                }
            });
            crate::pool::give_i8(act.q);
            crate::pool::give(act.s);
            if !zero.is_empty() {
                crate::pool::give(zero);
            }
            return out;
        }
        crate::par::chunks_mut(&mut out, 2 * mbp * n, work, |blk, out| {
            let (p0, r0) = (blk * mbp, 2 * blk * mbp);
            let rows = out.len() / n;
            let act = if wide {
                pack_act16(&a[r0 / 2 * k..(r0 + rows) / 2 * k], rows / 2, k, g)
            } else {
                pack_act(&a[r0 * k..(r0 + rows) * k], rows, k, g)
            };
            #[allow(unsafe_code)]
            // SAFETY: `out` is exclusive to this row chunk.
            unsafe {
                self.block_raw(
                    path,
                    &act,
                    p0,
                    (p0 + mbp).min(pairs),
                    m,
                    0,
                    np,
                    bias,
                    out.as_mut_ptr(),
                    out.len(),
                    r0,
                    0,
                    n,
                );
            }
            crate::pool::give_i8(act.q);
            crate::pool::give(act.s);
        });
        if !zero.is_empty() {
            crate::pool::give(zero);
        }
        out
    }

    #[cfg(target_arch = "x86_64")]
    fn gemm_x86(&self, a: &[f32], m: usize, bias: Option<&[f32]>, out: &mut [f32]) {
        let (n, k, g) = (self.n, self.k, self.group);
        let np = n.div_ceil(8);
        let mut init = vec![0f32; np * 8];
        if let Some(b) = bias {
            init[..n].copy_from_slice(&b[..n]);
        }
        let work = m * n * k;
        let kern = int_x86();
        const MBX: usize = 32;
        let mb = crate::par::block_rows(m, MBX);
        let threads = crate::par::threads();
        if threads > 1
            && m.div_ceil(mb) < 2 * threads
            && np >= 2 * threads
            && work >= crate::par::MIN_WORK
        {
            let act = ActX::new(a, m, k, g);
            let pg = np.div_ceil(4 * threads);
            assert!(out.len() >= m * n);
            struct Out(*mut f32);
            #[allow(unsafe_code)]
            // SAFETY: tasks write disjoint column ranges and `map` joins before `out` ends.
            unsafe impl Sync for Out {}
            let o = Out(out.as_mut_ptr());
            crate::par::map(np.div_ceil(pg), work, |grp| {
                let (jp0, jp1) = (grp * pg, (grp * pg + pg).min(np));
                let o = &o;
                #[allow(unsafe_code)]
                // SAFETY: columns `jp0*8 ..` are exclusive to `grp`.
                unsafe {
                    x86::int_raw(
                        kern,
                        self,
                        &act,
                        &init,
                        jp0,
                        jp1,
                        ((jp1 - jp0) * 8).min(n - jp0 * 8),
                        o.0.add(jp0 * 8),
                        n,
                    );
                }
            });
            return;
        }
        crate::par::chunks_mut(out, mb * n, work, |blk, out| {
            let (r0, rows) = (blk * mb, out.len() / n);
            let act = ActX::new(&a[r0 * k..(r0 + rows) * k], rows, k, g);
            x86::int(kern, self, &act, &init, 0, np, n, out, n);
        });
    }

    #[allow(clippy::too_many_arguments, unsafe_code)]
    #[inline(never)]
    unsafe fn block_raw(
        &self,
        path: Path,
        act: &Act,
        p0: usize,
        p1: usize,
        m: usize,
        jp0: usize,
        jp1: usize,
        bias: &[f32],
        out: *mut f32,
        out_len: usize,
        r0: usize,
        c0: usize,
        stride: usize,
    ) {
        let (n, k, g) = (self.n, self.k, self.group);
        let ng = k / g;
        let pb = self.panel_bytes();
        assert!(bias.len() >= n);
        let mut jp = jp0;
        #[cfg(target_arch = "aarch64")]
        if path == Path::Mmla
            && (p1 - p0 == 1 || p1 - p0 == 2)
            && (2 * p1) <= m
            && g.is_multiple_of(16)
            && k.is_multiple_of(g)
        {
            let pairs = p1 - p0;
            let o0 = (2 * p0 - r0) * stride - c0;
            assert!(act.q.len() >= pairs * 2 * k && act.s.len() >= pairs * ng * 4);
            while jp + 2 <= jp1 && (jp + 2) * 8 <= n {
                let j0 = jp * 8;
                let w0 = &self.w[jp * pb..(jp + 1) * pb];
                let w1 = &self.w[(jp + 1) * pb..(jp + 2) * pb];
                let sw0 = &self.s[jp * ng * 8..(jp + 1) * ng * 8];
                let sw1 = &self.s[(jp + 1) * ng * 8..(jp + 2) * ng * 8];
                assert!(o0 + j0 + (2 * pairs - 1) * stride + 16 <= out_len);
                assert!(
                    w0.len() >= k * if self.int4 { 4 } else { 8 }
                        && w1.len() >= k * if self.int4 { 4 } else { 8 }
                );
                assert!(sw0.len() >= ng * 8 && sw1.len() >= ng * 8);
                // SAFETY: slice bounds asserted above; `i8mm` detected on `Path::Mmla`.
                unsafe {
                    let op = out.add(o0 + j0);
                    let bp = bias[j0..j0 + 16].as_ptr();
                    for pp in 0..pairs {
                        let qa = act.q.as_ptr().add(pp * 2 * k);
                        let sa = act.s.as_ptr().add(pp * ng * 4);
                        let opp = op.add(2 * pp * stride);
                        if self.int4 {
                            neon::panel_mm2::<true>(
                                qa,
                                sa,
                                w0.as_ptr(),
                                w1.as_ptr(),
                                sw0.as_ptr(),
                                sw1.as_ptr(),
                                ng,
                                g,
                                bp,
                                opp,
                                stride,
                            );
                        } else {
                            neon::panel_mm2::<false>(
                                qa,
                                sa,
                                w0.as_ptr(),
                                w1.as_ptr(),
                                sw0.as_ptr(),
                                sw1.as_ptr(),
                                ng,
                                g,
                                bp,
                                opp,
                                stride,
                            );
                        }
                    }
                }
                jp += 2;
            }
        }
        while jp < jp1 {
            let w = &self.w[jp * pb..(jp + 1) * pb];
            let sw = &self.s[jp * ng * 8..(jp + 1) * ng * 8];
            let j0 = jp * 8;
            #[cfg(target_arch = "aarch64")]
            if path == Path::Mmla {
                let pairs = p1 - p0;
                let (rows, cols) = ((2 * p1).min(m) - 2 * p0, 8.min(n - j0));
                let direct = rows == 2 * pairs && cols == 8;
                let mut b8 = [0f32; 8];
                b8[..cols].copy_from_slice(&bias[j0..j0 + cols]);
                let mut part_stk = [0f32; 256];
                let mut part_vec = if direct || pairs * 16 <= part_stk.len() {
                    Vec::new()
                } else {
                    vec![0f32; pairs * 16]
                };
                let part: &mut [f32] = if direct {
                    &mut []
                } else if part_vec.is_empty() {
                    &mut part_stk[..pairs * 16]
                } else {
                    &mut part_vec
                };
                let o0 = (2 * p0 - r0) * stride + j0 - c0;
                assert!(rows == 0 || o0 + (rows - 1) * stride + cols <= out_len);
                let (op, st) = if direct {
                    // SAFETY: `o0 <= out_len` verified above.
                    (unsafe { out.add(o0) }, stride)
                } else {
                    (part.as_mut_ptr(), 8)
                };
                assert!(
                    act.q.len() >= pairs * 2 * k
                        && act.s.len() >= pairs * ng * 4
                        && w.len() >= k * if self.int4 { 4 } else { 8 }
                        && sw.len() >= ng * 8
                );
                assert!(g.is_multiple_of(16) && k.is_multiple_of(g));
                // SAFETY: `i8mm` was detected for `Path::Mmla` and bounds are asserted above.
                unsafe {
                    if self.int4 {
                        neon::panel_mm::<true>(
                            act.q.as_ptr(),
                            act.s.as_ptr(),
                            pairs,
                            w.as_ptr(),
                            sw.as_ptr(),
                            k,
                            ng,
                            g,
                            b8.as_ptr(),
                            op,
                            st,
                        );
                    } else {
                        neon::panel_mm::<false>(
                            act.q.as_ptr(),
                            act.s.as_ptr(),
                            pairs,
                            w.as_ptr(),
                            sw.as_ptr(),
                            k,
                            ng,
                            g,
                            b8.as_ptr(),
                            op,
                            st,
                        );
                    }
                    for (r, p) in part.as_chunks::<8>().0.iter().take(rows).enumerate() {
                        core::ptr::copy_nonoverlapping(p.as_ptr(), out.add(o0 + r * stride), cols);
                    }
                }
                jp += 1;
                continue;
            }
            let mut p = p0;
            while p < p1 {
                let rp = if path == Path::Mmla && p1 - p >= 4 {
                    4
                } else if p1 - p >= 2 {
                    2
                } else {
                    1
                };
                let (a, sa) = (
                    &act.q[(p - p0) * 2 * k..(p - p0 + rp) * 2 * k],
                    &act.s[(p - p0) * ng * 4..(p - p0 + rp) * ng * 4],
                );
                let mut t = [[[0f32; 4]; 4]; RPMAX];
                tile(path, rp, self.int4, a, sa, w, sw, k, g, &mut t);
                for (r, t) in t.iter().enumerate().take(rp) {
                    let rr = 2 * (p + r);
                    if rr + 2 <= m && j0 + 8 <= n {
                        let b = &bias[j0..j0 + 8];
                        #[cfg(target_arch = "aarch64")]
                        {
                            use core::arch::aarch64::*;
                            let o0 = (rr - r0) * stride + j0 - c0;
                            assert!(o0 + stride + 8 <= out_len);
                            // SAFETY: NEON is mandatory on aarch64; bounds asserted above.
                            unsafe {
                                let tv: [float32x4_t; 4] =
                                    core::array::from_fn(|pp| vld1q_f32(t[pp].as_ptr()));
                                let (b0, b1) =
                                    (vld1q_f32(b.as_ptr()), vld1q_f32(b.as_ptr().add(4)));
                                let op = out.add(o0);
                                vst1q_f32(
                                    op,
                                    vaddq_f32(
                                        vcombine_f32(vget_low_f32(tv[0]), vget_low_f32(tv[1])),
                                        b0,
                                    ),
                                );
                                vst1q_f32(
                                    op.add(4),
                                    vaddq_f32(
                                        vcombine_f32(vget_low_f32(tv[2]), vget_low_f32(tv[3])),
                                        b1,
                                    ),
                                );
                                vst1q_f32(
                                    op.add(stride),
                                    vaddq_f32(
                                        vcombine_f32(vget_high_f32(tv[0]), vget_high_f32(tv[1])),
                                        b0,
                                    ),
                                );
                                vst1q_f32(
                                    op.add(stride + 4),
                                    vaddq_f32(
                                        vcombine_f32(vget_high_f32(tv[2]), vget_high_f32(tv[3])),
                                        b1,
                                    ),
                                );
                            }
                        }
                        #[cfg(not(target_arch = "aarch64"))]
                        for h in 0..2 {
                            let o0 = (rr + h - r0) * stride + j0 - c0;
                            assert!(o0 + 8 <= out_len);
                            // SAFETY: bounds asserted above; column slice is exclusive to this task.
                            unsafe {
                                let op = out.add(o0);
                                for pp in 0..4 {
                                    *op.add(2 * pp) = t[pp][2 * h] + b[2 * pp];
                                    *op.add(2 * pp + 1) = t[pp][2 * h + 1] + b[2 * pp + 1];
                                }
                            }
                        }
                        continue;
                    }
                    for (pp, t) in t.iter().enumerate() {
                        for (lane, &(ri, oi)) in MMLA_LANES.iter().enumerate() {
                            let (row, o) = (rr + ri, j0 + 2 * pp + oi);
                            if row < m && o < n {
                                let idx = (row - r0) * stride + o - c0;
                                assert!(idx < out_len);
                                // SAFETY: bounds asserted above; column `o` is exclusive to this task.
                                unsafe {
                                    *out.add(idx) = t[lane] + bias[o];
                                }
                            }
                        }
                    }
                }
                p += rp;
            }
            jp += 1;
        }
    }

    #[inline(never)]
    fn gemm4(&self, a: &[f32], m: usize, bias: Option<&[f32]>, wide: bool) -> Vec<f32> {
        let (n, k, g) = (self.n, self.k, self.group);
        assert!(bias.is_none_or(|b| b.len() >= n));
        if m == 0 {
            return Vec::new();
        }
        let np = n.div_ceil(8);
        static ZERO_BIAS: [f32; 4096] = [0.0; 4096];
        let zero = if bias.is_some() || np * 8 <= ZERO_BIAS.len() {
            Vec::new()
        } else {
            crate::pool::zeros(np * 8)
        };
        let bias = bias.unwrap_or(if zero.is_empty() {
            &ZERO_BIAS[..np * 8]
        } else {
            &zero
        });
        let mut out = crate::pool::any(m * n);
        let work = m * n * k;
        let mb = crate::par::block_rows(m, 32);
        let threads = crate::par::threads();
        if threads > 1
            && m.div_ceil(mb) < 2 * threads
            && np >= 2 * threads
            && work >= crate::par::MIN_WORK
        {
            let (q, sa) = if wide {
                pack_rows16(a, m / 2, k, g)
            } else {
                pack_rows(a, m, k, g)
            };
            let pg = np.div_ceil(4 * threads);
            let out_ptr = OutPtr(out.as_mut_ptr());
            let out_len = out.len();
            crate::par::run(np.div_ceil(pg), &|grp| {
                let (jp0, jp1) = (grp * pg, (grp * pg + pg).min(np));
                #[allow(unsafe_code)]
                // SAFETY: each `grp` writes exclusively to columns `[jp0 * 8 .. (jp1 * 8).min(n))` across all rows.
                unsafe {
                    self.block4_raw(&q, &sa, m, jp0, jp1, bias, out_ptr.as_ptr(), out_len, 0, n);
                }
            });
            crate::pool::give_i8(q);
            crate::pool::give(sa);
            if !zero.is_empty() {
                crate::pool::give(zero);
            }
            return out;
        }
        crate::par::chunks_mut(&mut out, mb * n, work, |blk, out| {
            let (r0, rows) = (blk * mb, out.len() / n);
            let (q, sa) = if wide {
                pack_rows16(&a[r0 / 2 * k..(r0 + rows) / 2 * k], rows / 2, k, g)
            } else {
                pack_rows(&a[r0 * k..(r0 + rows) * k], rows, k, g)
            };
            #[allow(unsafe_code)]
            // SAFETY: `out` is exclusive to this row chunk.
            unsafe {
                self.block4_raw(
                    &q,
                    &sa,
                    rows,
                    0,
                    np,
                    bias,
                    out.as_mut_ptr(),
                    out.len(),
                    0,
                    n,
                );
            }
            crate::pool::give_i8(q);
            crate::pool::give(sa);
        });
        if !zero.is_empty() {
            crate::pool::give(zero);
        }
        out
    }

    #[allow(clippy::too_many_arguments, unsafe_code)]
    #[inline(never)]
    unsafe fn block4_raw(
        &self,
        q: &[i8],
        sa: &[f32],
        rows: usize,
        jp0: usize,
        jp1: usize,
        bias: &[f32],
        out: *mut f32,
        out_len: usize,
        c0: usize,
        stride: usize,
    ) {
        let (n, k, g) = (self.n, self.k, self.group);
        let ng = k / g;
        let pb = self.panel_bytes();
        assert!(
            q.len() >= rows * k && sa.len() >= rows * ng && g.is_multiple_of(16) && bias.len() >= n
        );
        let mut jp = jp0;
        #[cfg(target_arch = "aarch64")]
        if (rows == 1 || rows == 2) && k.is_multiple_of(g) {
            while jp + 2 <= jp1 && (jp + 2) * 8 <= n {
                let w0 = &self.w[jp * pb..(jp + 1) * pb];
                let w1 = &self.w[(jp + 1) * pb..(jp + 2) * pb];
                let sw0 = &self.s[jp * ng * 8..(jp + 1) * ng * 8];
                let sw1 = &self.s[(jp + 1) * ng * 8..(jp + 2) * ng * 8];
                let j0 = jp * 8;
                assert!((rows - 1) * stride + j0 - c0 + 16 <= out_len);
                assert!(
                    w0.len() >= k * if self.int4 { 4 } else { 8 }
                        && w1.len() >= k * if self.int4 { 4 } else { 8 }
                );
                assert!(sw0.len() >= ng * 8 && sw1.len() >= ng * 8);
                // SAFETY: `dotprod` detected on this path; bounds asserted above.
                unsafe {
                    let op = out.add(j0 - c0);
                    let bp = bias[j0..j0 + 16].as_ptr();
                    match (self.int4, rows) {
                        (true, 1) => neon::dot4_2p::<1, true>(
                            q.as_ptr(),
                            sa.as_ptr(),
                            w0.as_ptr(),
                            w1.as_ptr(),
                            sw0.as_ptr(),
                            sw1.as_ptr(),
                            k,
                            ng,
                            g,
                            bp,
                            op,
                            stride,
                        ),
                        (true, _) => neon::dot4_2p::<2, true>(
                            q.as_ptr(),
                            sa.as_ptr(),
                            w0.as_ptr(),
                            w1.as_ptr(),
                            sw0.as_ptr(),
                            sw1.as_ptr(),
                            k,
                            ng,
                            g,
                            bp,
                            op,
                            stride,
                        ),
                        (false, 1) => neon::dot4_2p::<1, false>(
                            q.as_ptr(),
                            sa.as_ptr(),
                            w0.as_ptr(),
                            w1.as_ptr(),
                            sw0.as_ptr(),
                            sw1.as_ptr(),
                            k,
                            ng,
                            g,
                            bp,
                            op,
                            stride,
                        ),
                        (false, _) => neon::dot4_2p::<2, false>(
                            q.as_ptr(),
                            sa.as_ptr(),
                            w0.as_ptr(),
                            w1.as_ptr(),
                            sw0.as_ptr(),
                            sw1.as_ptr(),
                            k,
                            ng,
                            g,
                            bp,
                            op,
                            stride,
                        ),
                    }
                }
                jp += 2;
            }
        }
        while jp < jp1 {
            let w = &self.w[jp * pb..(jp + 1) * pb];
            let sw = &self.s[jp * ng * 8..(jp + 1) * ng * 8];
            let j0 = jp * 8;
            let cols = 8.min(n - j0);
            assert!(rows == 0 || (rows - 1) * stride + j0 - c0 + cols <= out_len);
            #[cfg(target_arch = "aarch64")]
            {
                let mut b8 = [0f32; 8];
                b8[..cols].copy_from_slice(&bias[j0..j0 + cols]);
                let mut part_stk = [0f32; 256];
                let mut part_vec = if cols == 8 || rows * 8 <= part_stk.len() {
                    Vec::new()
                } else {
                    vec![0f32; rows * 8]
                };
                let part: &mut [f32] = if cols == 8 {
                    &mut []
                } else if part_vec.is_empty() {
                    &mut part_stk[..rows * 8]
                } else {
                    &mut part_vec
                };
                let (op, st) = if cols < 8 {
                    (part.as_mut_ptr(), 8)
                } else {
                    // SAFETY: `j0 - c0 + 8 <= out_len` verified above when `rows > 0`.
                    (unsafe { out.add(j0 - c0) }, stride)
                };
                assert!(
                    w.len() >= k * if self.int4 { 4 } else { 8 }
                        && sw.len() >= ng * 8
                        && k.is_multiple_of(g)
                );
                // SAFETY: `dotprod` detected when `Lay::Dot4` is active; bounds asserted above.
                unsafe {
                    if self.int4 {
                        neon::panel4::<true>(
                            q.as_ptr(),
                            sa.as_ptr(),
                            rows,
                            w.as_ptr(),
                            sw.as_ptr(),
                            k,
                            ng,
                            g,
                            b8.as_ptr(),
                            op,
                            st,
                        );
                    } else {
                        neon::panel4::<false>(
                            q.as_ptr(),
                            sa.as_ptr(),
                            rows,
                            w.as_ptr(),
                            sw.as_ptr(),
                            k,
                            ng,
                            g,
                            b8.as_ptr(),
                            op,
                            st,
                        );
                    }
                    for (r, p) in part.as_chunks::<8>().0.iter().enumerate() {
                        core::ptr::copy_nonoverlapping(
                            p.as_ptr(),
                            out.add(r * stride + j0 - c0),
                            cols,
                        );
                    }
                }
            }
            #[cfg(not(target_arch = "aarch64"))]
            {
                let mut r = 0;
                while r < rows {
                    let rr = 4.min(rows - r);
                    let mut t = [[0f32; 8]; 4];
                    tile4(
                        rr,
                        self.int4,
                        &q[r * k..(r + rr) * k],
                        &sa[r * ng..(r + rr) * ng],
                        w,
                        sw,
                        k,
                        g,
                        &mut t,
                    );
                    for (i, t) in t.iter().enumerate().take(rr) {
                        let o = (r + i) * stride + j0 - c0;
                        // SAFETY: bounds verified above; column slice is exclusive to this task.
                        unsafe {
                            let op = out.add(o);
                            for l in 0..cols {
                                *op.add(l) = t[l] + bias[j0 + l];
                            }
                        }
                    }
                    r += rr;
                }
            }
            jp += 1;
        }
    }
}

#[cfg(not(target_arch = "aarch64"))]
#[allow(clippy::too_many_arguments)]
fn tile4(
    rr: usize,
    int4: bool,
    a: &[i8],
    sa: &[f32],
    w: &[u8],
    sw: &[f32],
    k: usize,
    g: usize,
    t: &mut [[f32; 8]; 4],
) {
    let ng = k / g;
    assert!((1..=4).contains(&rr) && a.len() >= rr * k && sa.len() >= rr * ng);
    assert!(
        w.len() >= k * if int4 { 4 } else { 8 }
            && sw.len() >= ng * 8
            && g.is_multiple_of(16)
            && k.is_multiple_of(g)
    );
    for (r, tr) in t.iter_mut().enumerate().take(rr) {
        for (o, tro) in tr.iter_mut().enumerate() {
            let mut f = 0f32;
            for c in 0..ng {
                let mut d = 0i32;
                for kk in c * g..(c + 1) * g {
                    let (b, hi) = place(Lay::Dot4, int4, o, kk);
                    let v = if int4 {
                        (if hi { w[b] & 0xf0 } else { w[b] << 4 }) as i8
                    } else {
                        w[b] as i8
                    };
                    d += a[r * k + kk] as i32 * v as i32;
                }
                f += d as f32 * (sw[c * 8 + o] * sa[r * ng + c]);
            }
            *tro = f;
        }
    }
}

fn pack_act(a: &[f32], m: usize, k: usize, g: usize) -> Act {
    let pairs = m.div_ceil(2);
    let ng = k / g;
    let mut q = if m.is_multiple_of(2) {
        crate::pool::any_i8(pairs * 2 * k)
    } else {
        crate::pool::zeros_i8(pairs * 2 * k)
    };
    let mut s = if m.is_multiple_of(2) {
        crate::pool::any(pairs * ng * 4)
    } else {
        crate::pool::zeros(pairs * ng * 4)
    };
    for p in 0..pairs {
        let r0 = 2 * p;
        let dst = &mut q[p * 2 * k..(p + 1) * 2 * k];
        if r0 + 1 < m {
            let r1 = r0 + 1;
            for c in 0..ng {
                let x0 = &a[r0 * k + c * g..r0 * k + (c + 1) * g];
                let x1 = &a[r1 * k + c * g..r1 * k + (c + 1) * g];
                let max0 = absmax(x0);
                let max1 = absmax(x1);
                let inv0 = if max0 > 0.0 { 127.0 / max0 } else { 0.0 };
                let inv1 = if max1 > 0.0 { 127.0 / max1 } else { 0.0 };
                for st in 0..g / 8 {
                    let o = (c * g / 8 + st) * 16;
                    let (d0, d1) = dst[o..o + 16].split_at_mut(8);
                    quant8(&x0[st * 8..st * 8 + 8], inv0, d0);
                    quant8(&x1[st * 8..st * 8 + 8], inv1, d1);
                }
                let sv = &mut s[(p * ng + c) * 4..(p * ng + c + 1) * 4];
                let (s0, s1) = (max0 / 127.0, max1 / 127.0);
                sv[0] = s0;
                sv[1] = s0;
                sv[2] = s1;
                sv[3] = s1;
            }
        } else {
            for c in 0..ng {
                let x = &a[r0 * k + c * g..r0 * k + (c + 1) * g];
                let max = absmax(x);
                let inv = if max > 0.0 { 127.0 / max } else { 0.0 };
                for st in 0..g / 8 {
                    let o = (c * g / 8 + st) * 16;
                    quant8(&x[st * 8..st * 8 + 8], inv, &mut dst[o..o + 8]);
                }
                let sv = &mut s[(p * ng + c) * 4..(p * ng + c + 1) * 4];
                let s0 = max / 127.0;
                sv[0] = s0;
                sv[1] = s0;
            }
        }
    }
    Act { q, s }
}

fn pack_rows(a: &[f32], m: usize, k: usize, g: usize) -> (Vec<i8>, Vec<f32>) {
    let ng = k / g;
    let mut q = crate::pool::any_i8(m * k);
    let mut s = crate::pool::any(m * ng);
    for r in 0..m {
        for c in 0..ng {
            let x = &a[r * k + c * g..r * k + (c + 1) * g];
            let max = absmax(x);
            let inv = if max > 0.0 { 127.0 / max } else { 0.0 };
            #[cfg(target_arch = "aarch64")]
            {
                let dst = &mut q[r * k + c * g..r * k + (c + 1) * g];
                quant_group_neon(x, inv, dst);
            }
            #[cfg(not(target_arch = "aarch64"))]
            for st in 0..g / 8 {
                let o = r * k + c * g + st * 8;
                quant8(&x[st * 8..st * 8 + 8], inv, &mut q[o..o + 8]);
            }
            s[r * ng + c] = max / 127.0;
        }
    }
    (q, s)
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
#[allow(unsafe_code)]
fn quant_group_neon(x: &[f32], inv: f32, out: &mut [i8]) {
    use core::arch::aarch64::*;
    assert!(x.len() == out.len() && x.len().is_multiple_of(16));
    // SAFETY: NEON is mandatory on aarch64; slice lengths are equal multiples of 16.
    unsafe {
        let v = vdupq_n_f32(inv);
        let mut xp = x.as_ptr();
        let mut op = out.as_mut_ptr();
        let end = xp.add(x.len());
        while xp < end {
            let a0 = vcvtaq_s32_f32(vmulq_f32(vld1q_f32(xp), v));
            let a1 = vcvtaq_s32_f32(vmulq_f32(vld1q_f32(xp.add(4)), v));
            let a2 = vcvtaq_s32_f32(vmulq_f32(vld1q_f32(xp.add(8)), v));
            let a3 = vcvtaq_s32_f32(vmulq_f32(vld1q_f32(xp.add(12)), v));
            let h0 = vcombine_s16(vqmovn_s32(a0), vqmovn_s32(a1));
            let h1 = vcombine_s16(vqmovn_s32(a2), vqmovn_s32(a3));
            vst1q_s8(op, vcombine_s8(vqmovn_s16(h0), vqmovn_s16(h1)));
            xp = xp.add(16);
            op = op.add(16);
        }
    }
}

fn pack_act16(a: &[f32], m: usize, k: usize, g: usize) -> Act {
    let ng = k / g;
    let mut q = crate::pool::any_i8(m * 2 * k);
    let mut s = crate::pool::any(m * ng * 4);
    for r in 0..m {
        let dst = &mut q[r * 2 * k..(r + 1) * 2 * k];
        for c in 0..ng {
            let x = &a[r * k + c * g..r * k + (c + 1) * g];
            let max = absmax(x);
            let inv = if max > 0.0 { W16 / max } else { 0.0 };
            for st in 0..g / 8 {
                let o = (c * g / 8 + st) * 16;
                let (hi, lo) = dst[o..o + 16].split_at_mut(8);
                quant16(&x[st * 8..st * 8 + 8], inv, hi, lo);
            }
            let sv = &mut s[(r * ng + c) * 4..(r * ng + c + 1) * 4];
            for (l, &(ri, _)) in MMLA_LANES.iter().enumerate() {
                sv[l] = max / W16 * if ri == 0 { 255.0 } else { 1.0 };
            }
        }
    }
    Act { q, s }
}

fn pack_rows16(a: &[f32], m: usize, k: usize, g: usize) -> (Vec<i8>, Vec<f32>) {
    let ng = k / g;
    let mut q = crate::pool::any_i8(2 * m * k);
    let mut s = crate::pool::any(2 * m * ng);
    for r in 0..m {
        let (hi, lo) = q[2 * r * k..(2 * r + 2) * k].split_at_mut(k);
        for c in 0..ng {
            let x = &a[r * k + c * g..r * k + (c + 1) * g];
            let max = absmax(x);
            let inv = if max > 0.0 { W16 / max } else { 0.0 };
            for st in 0..g / 8 {
                let o = c * g + st * 8;
                quant16(
                    &x[st * 8..st * 8 + 8],
                    inv,
                    &mut hi[o..o + 8],
                    &mut lo[o..o + 8],
                );
            }
            s[2 * r * ng + c] = 255.0 * max / W16;
            s[(2 * r + 1) * ng + c] = max / W16;
        }
    }
    (q, s)
}

const W16: f32 = 32512.0;

#[inline(always)]
fn quant16(x: &[f32], inv: f32, hi: &mut [i8], lo: &mut [i8]) {
    assert!(x.len() >= 8 && hi.len() >= 8 && lo.len() >= 8);
    #[cfg(target_arch = "aarch64")]
    #[allow(unsafe_code)]
    // SAFETY: NEON is mandatory on aarch64; slice lengths >= 8 asserted above.
    unsafe {
        use core::arch::aarch64::*;
        let (iv, b, ib, lim) = (
            vdupq_n_f32(inv),
            vdupq_n_f32(255.0),
            vdupq_n_f32(1.0 / 255.0),
            vdupq_n_s32(127),
        );
        let mut h = [vdupq_n_s32(0); 2];
        let mut l = [vdupq_n_s32(0); 2];
        for i in 0..2 {
            let v = vmulq_f32(vld1q_f32(x.as_ptr().add(4 * i)), iv);
            let hv = vcvtaq_s32_f32(vmulq_f32(v, ib));
            let lv = vcvtaq_s32_f32(vfmsq_f32(v, vcvtq_f32_s32(hv), b));
            h[i] = hv;
            l[i] = vmaxq_s32(vminq_s32(lv, lim), vnegq_s32(lim));
        }
        vst1_s8(
            hi.as_mut_ptr(),
            vqmovn_s16(vcombine_s16(vqmovn_s32(h[0]), vqmovn_s32(h[1]))),
        );
        vst1_s8(
            lo.as_mut_ptr(),
            vqmovn_s16(vcombine_s16(vqmovn_s32(l[0]), vqmovn_s32(l[1]))),
        );
    }
    #[cfg(not(target_arch = "aarch64"))]
    for i in 0..8 {
        let v = x[i] * inv;
        let h = (v * (1.0 / 255.0)).round();
        hi[i] = h as i8;
        lo[i] = (v - 255.0 * h).round().clamp(-127.0, 127.0) as i8;
    }
}

#[inline(always)]
pub(crate) fn absmax(x: &[f32]) -> f32 {
    #[cfg(target_arch = "aarch64")]
    #[allow(unsafe_code)]
    // SAFETY: NEON is mandatory on aarch64; `as_chunks::<16>()` guarantees 16-element aligned-length slices.
    unsafe {
        use core::arch::aarch64::*;
        let mut m0 = vdupq_n_f32(0.0);
        let (mut m1, mut m2, mut m3) = (m0, m0, m0);
        let (chunks, rem) = x.as_chunks::<16>();
        for c in chunks {
            let p = c.as_ptr();
            m0 = vmaxnmq_f32(m0, vabsq_f32(vld1q_f32(p)));
            m1 = vmaxnmq_f32(m1, vabsq_f32(vld1q_f32(p.add(4))));
            m2 = vmaxnmq_f32(m2, vabsq_f32(vld1q_f32(p.add(8))));
            m3 = vmaxnmq_f32(m3, vabsq_f32(vld1q_f32(p.add(12))));
        }
        let mut max = vmaxnmvq_f32(vmaxnmq_f32(vmaxnmq_f32(m0, m1), vmaxnmq_f32(m2, m3)));
        for &v in rem {
            let av = v.abs();
            if av > max {
                max = av;
            }
        }
        max
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let mut m = [0f32; 16];
        let (chunks, rem) = x.as_chunks::<16>();
        for c in chunks {
            for l in 0..16 {
                let v = c[l].abs();
                m[l] = if v > m[l] { v } else { m[l] };
            }
        }
        let mut max = m.iter().fold(0f32, |a, &b| a.max(b));
        for &v in rem {
            let av = v.abs();
            if av > max {
                max = av;
            }
        }
        max
    }
}

#[inline(always)]
pub(crate) fn quant8(x: &[f32], inv: f32, out: &mut [i8]) {
    #[cfg(target_arch = "aarch64")]
    #[allow(unsafe_code)]
    // SAFETY: NEON is mandatory on aarch64; slice lengths >= 8 asserted.
    unsafe {
        use core::arch::aarch64::*;
        assert!(x.len() >= 8 && out.len() >= 8);
        let v = vdupq_n_f32(inv);
        let a = vcvtaq_s32_f32(vmulq_f32(vld1q_f32(x.as_ptr()), v));
        let b = vcvtaq_s32_f32(vmulq_f32(vld1q_f32(x.as_ptr().add(4)), v));
        vst1_s8(
            out.as_mut_ptr(),
            vqmovn_s16(vcombine_s16(vqmovn_s32(a), vqmovn_s32(b))),
        );
    }
    #[cfg(not(target_arch = "aarch64"))]
    for (v, o) in x[..8].iter().zip(out[..8].iter_mut()) {
        let r = v * inv;
        *o = (r + if r >= 0.0 { 0.5 } else { -0.5 }) as i8;
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn tile(
    path: Path,
    rp: usize,
    int4: bool,
    a: &[i8],
    sa: &[f32],
    w: &[u8],
    sw: &[f32],
    k: usize,
    g: usize,
    t: &mut [[[f32; 4]; 4]; RPMAX],
) {
    let ng = k / g;
    assert!(
        (1..=RPMAX).contains(&rp)
            && (rp <= 2 || path == Path::Mmla)
            && a.len() >= rp * 2 * k
            && sa.len() >= rp * ng * 4
    );
    assert!(
        w.len() >= k * if int4 { 4 } else { 8 }
            && sw.len() >= ng * 8
            && g.is_multiple_of(16)
            && k.is_multiple_of(g)
    );
    match path {
        #[cfg(target_arch = "aarch64")]
        Path::Mmla | Path::Neon => {
            #[allow(unsafe_code)]
            // SAFETY: CPU features checked by `path()`; bounds asserted above.
            unsafe {
                macro_rules! go {
                    ($f:ident) => {
                        match (rp, int4) {
                            (2, true) => neon::$f::<2, true>(
                                a.as_ptr(),
                                sa.as_ptr(),
                                w.as_ptr(),
                                sw.as_ptr(),
                                k,
                                g,
                                t,
                            ),
                            (2, false) => neon::$f::<2, false>(
                                a.as_ptr(),
                                sa.as_ptr(),
                                w.as_ptr(),
                                sw.as_ptr(),
                                k,
                                g,
                                t,
                            ),
                            (_, true) => neon::$f::<1, true>(
                                a.as_ptr(),
                                sa.as_ptr(),
                                w.as_ptr(),
                                sw.as_ptr(),
                                k,
                                g,
                                t,
                            ),
                            (_, false) => neon::$f::<1, false>(
                                a.as_ptr(),
                                sa.as_ptr(),
                                w.as_ptr(),
                                sw.as_ptr(),
                                k,
                                g,
                                t,
                            ),
                        }
                    };
                }
                match path {
                    Path::Mmla if rp == 4 => {
                        if int4 {
                            neon::mmla::<4, true>(
                                a.as_ptr(),
                                sa.as_ptr(),
                                w.as_ptr(),
                                sw.as_ptr(),
                                k,
                                g,
                                t,
                            );
                        } else {
                            neon::mmla::<4, false>(
                                a.as_ptr(),
                                sa.as_ptr(),
                                w.as_ptr(),
                                sw.as_ptr(),
                                k,
                                g,
                                t,
                            );
                        }
                    }
                    Path::Mmla => go!(mmla),
                    _ => go!(plain),
                }
            }
        }
        _ => tile_scalar(rp, int4, a, sa, w, sw, k, g, t),
    }
}

#[allow(clippy::too_many_arguments)]
fn tile_scalar(
    rp: usize,
    int4: bool,
    a: &[i8],
    sa: &[f32],
    w: &[u8],
    sw: &[f32],
    k: usize,
    g: usize,
    t: &mut [[[f32; 4]; 4]; RPMAX],
) {
    let ng = k / g;
    let wv = |o: usize, kk: usize| -> i32 {
        let base = (o / 2) * 16 + (o % 2) * 8 + kk % 8;
        if int4 {
            let b = w[base + (kk / 16) * 64];
            (if (kk / 8).is_multiple_of(2) {
                b << 4
            } else {
                b & 0xf0
            }) as i8 as i32
        } else {
            w[base + (kk / 8) * 64] as i8 as i32
        }
    };
    for (r, tr) in t.iter_mut().enumerate().take(rp) {
        for (pp, trp) in tr.iter_mut().enumerate() {
            for (lane, &(ri, oi)) in MMLA_LANES.iter().enumerate() {
                let o = 2 * pp + oi;
                let mut f = 0f32;
                for c in 0..ng {
                    let mut d = 0i32;
                    for kk in c * g..(c + 1) * g {
                        d += a[r * 2 * k + (kk / 8) * 16 + ri * 8 + kk % 8] as i32 * wv(o, kk);
                    }
                    f += d as f32 * (sa[(r * ng + c) * 4 + lane] * sw[c * 8 + o]);
                }
                trp[lane] = f;
            }
        }
    }
}

#[cfg(target_arch = "aarch64")]
#[allow(unsafe_code, clippy::needless_range_loop)]
mod neon {
    use core::arch::aarch64::*;

    #[inline(always)]
    unsafe fn wscale(sw: *const f32) -> float32x4_t {
        // SAFETY: `sw` points to 2 valid `f32`s.
        unsafe {
            let v = vld1_f32(sw);
            vcombine_f32(v, v)
        }
    }

    #[inline(always)]
    unsafe fn unpack(v: int8x16_t) -> (int8x16_t, int8x16_t) {
        // SAFETY: register-only NEON.
        unsafe { (vshlq_n_s8::<4>(v), vandq_s8(v, vdupq_n_s8(0xf0u8 as i8))) }
    }

    #[inline(always)]
    unsafe fn store<const RP: usize>(
        accf: &[[float32x4_t; 4]; RP],
        t: &mut [[[f32; 4]; 4]; super::RPMAX],
    ) {
        for r in 0..RP {
            for p in 0..4 {
                // SAFETY: `t[r][p]` holds 4 floats.
                unsafe { vst1q_f32(t[r][p].as_mut_ptr(), accf[r][p]) };
            }
        }
    }

    macro_rules! smmla {
        ($acc:expr, $a:expr, $w:expr) => {
            core::arch::asm!(
                "smmla {acc:v}.4s, {a:v}.16b, {w:v}.16b",
                acc = inout(vreg) $acc,
                a = in(vreg) $a,
                w = in(vreg) $w,
                options(pure, nomem, nostack)
            )
        };
    }

    #[inline]
    #[target_feature(enable = "i8mm")]
    unsafe fn mmla_acc<const RP: usize, const INT4: bool>(
        a: *const i8,
        sa: *const f32,
        w: *const u8,
        sw: *const f32,
        k: usize,
        ng: usize,
        g: usize,
    ) -> [[float32x4_t; 4]; RP] {
        // SAFETY: caller guarantees `RP` row pairs and one full panel with `g % 16 == 0`.
        unsafe {
            let mut accf = [[vdupq_n_f32(0.0); 4]; RP];
            let steps = if INT4 { g / 16 } else { g / 8 };
            if steps == 0 {
                return accf;
            }
            let mask = vdupq_n_s8(0xf0u8 as i8);
            let mut wp = w as *const i8;
            let mut a_off = 0usize;
            for c in 0..ng {
                let mut acc = [[vdupq_n_s32(0); 4]; RP];
                for _ in 0..steps {
                    if INT4 {
                        let w0 = vld1q_s8(wp);
                        let w1 = vld1q_s8(wp.add(16));
                        let w2 = vld1q_s8(wp.add(32));
                        let w3 = vld1q_s8(wp.add(48));
                        let l0 = vshlq_n_s8::<4>(w0);
                        let l1 = vshlq_n_s8::<4>(w1);
                        let l2 = vshlq_n_s8::<4>(w2);
                        let l3 = vshlq_n_s8::<4>(w3);
                        let h0 = vandq_s8(w0, mask);
                        let h1 = vandq_s8(w1, mask);
                        let h2 = vandq_s8(w2, mask);
                        let h3 = vandq_s8(w3, mask);
                        for r in 0..RP {
                            let ap = a.add(r * 2 * k + a_off);
                            let (a0, a1) = (vld1q_s8(ap), vld1q_s8(ap.add(16)));
                            smmla!(acc[r][0], a0, l0);
                            smmla!(acc[r][1], a0, l1);
                            smmla!(acc[r][2], a0, l2);
                            smmla!(acc[r][3], a0, l3);
                            smmla!(acc[r][0], a1, h0);
                            smmla!(acc[r][1], a1, h1);
                            smmla!(acc[r][2], a1, h2);
                            smmla!(acc[r][3], a1, h3);
                        }
                        wp = wp.add(64);
                        a_off += 32;
                    } else {
                        let w0 = vld1q_s8(wp);
                        let w1 = vld1q_s8(wp.add(16));
                        let w2 = vld1q_s8(wp.add(32));
                        let w3 = vld1q_s8(wp.add(48));
                        for r in 0..RP {
                            let a0 = vld1q_s8(a.add(r * 2 * k + a_off));
                            smmla!(acc[r][0], a0, w0);
                            smmla!(acc[r][1], a0, w1);
                            smmla!(acc[r][2], a0, w2);
                            smmla!(acc[r][3], a0, w3);
                        }
                        wp = wp.add(64);
                        a_off += 16;
                    }
                }
                let sw_p = sw.add(c * 8);
                let s0 = wscale(sw_p);
                let s1 = wscale(sw_p.add(2));
                let s2 = wscale(sw_p.add(4));
                let s3 = wscale(sw_p.add(6));
                for r in 0..RP {
                    let sav = vld1q_f32(sa.add((r * ng + c) * 4));
                    accf[r][0] =
                        vfmaq_f32(accf[r][0], vcvtq_f32_s32(acc[r][0]), vmulq_f32(sav, s0));
                    accf[r][1] =
                        vfmaq_f32(accf[r][1], vcvtq_f32_s32(acc[r][1]), vmulq_f32(sav, s1));
                    accf[r][2] =
                        vfmaq_f32(accf[r][2], vcvtq_f32_s32(acc[r][2]), vmulq_f32(sav, s2));
                    accf[r][3] =
                        vfmaq_f32(accf[r][3], vcvtq_f32_s32(acc[r][3]), vmulq_f32(sav, s3));
                }
            }
            accf
        }
    }

    #[target_feature(enable = "i8mm")]
    pub unsafe fn mmla<const RP: usize, const INT4: bool>(
        a: *const i8,
        sa: *const f32,
        w: *const u8,
        sw: *const f32,
        k: usize,
        g: usize,
        t: &mut [[[f32; 4]; 4]; super::RPMAX],
    ) {
        // SAFETY: as `mmla_acc`.
        unsafe { store(&mmla_acc::<RP, INT4>(a, sa, w, sw, k, k / g, g), t) }
    }

    #[allow(clippy::too_many_arguments)]
    #[target_feature(enable = "i8mm")]
    pub unsafe fn panel_mm<const INT4: bool>(
        a: *const i8,
        sa: *const f32,
        pairs: usize,
        w: *const u8,
        sw: *const f32,
        k: usize,
        ng: usize,
        g: usize,
        bias: *const f32,
        out: *mut f32,
        stride: usize,
    ) {
        // SAFETY: caller verified bounds for `pairs` row pairs and 8 panel outputs.
        unsafe {
            let (b0, b1) = (vld1q_f32(bias), vld1q_f32(bias.add(4)));
            let mut p = 0;
            macro_rules! go {
                ($n:literal) => {{
                    let acc =
                        mmla_acc::<$n, INT4>(a.add(p * 2 * k), sa.add(p * ng * 4), w, sw, k, ng, g);
                    for (r, t) in acc.iter().enumerate() {
                        let o = out.add(2 * (p + r) * stride);
                        vst1q_f32(
                            o,
                            vaddq_f32(vcombine_f32(vget_low_f32(t[0]), vget_low_f32(t[1])), b0),
                        );
                        vst1q_f32(
                            o.add(4),
                            vaddq_f32(vcombine_f32(vget_low_f32(t[2]), vget_low_f32(t[3])), b1),
                        );
                        vst1q_f32(
                            o.add(stride),
                            vaddq_f32(vcombine_f32(vget_high_f32(t[0]), vget_high_f32(t[1])), b0),
                        );
                        vst1q_f32(
                            o.add(stride + 4),
                            vaddq_f32(vcombine_f32(vget_high_f32(t[2]), vget_high_f32(t[3])), b1),
                        );
                    }
                    p += $n;
                }};
            }
            while p < pairs {
                match pairs - p {
                    4.. => go!(4),
                    2..4 => go!(2),
                    _ => go!(1),
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    #[target_feature(enable = "i8mm")]
    pub unsafe fn panel_mm2<const INT4: bool>(
        a: *const i8,
        sa: *const f32,
        w0: *const u8,
        w1: *const u8,
        sw0: *const f32,
        sw1: *const f32,
        ng: usize,
        g: usize,
        bias: *const f32,
        out: *mut f32,
        stride: usize,
    ) {
        // SAFETY: caller verified bounds for 1 row pair x 2 panels (16 outputs).
        unsafe {
            let mut accf0 = [vdupq_n_f32(0.0); 4];
            let mut accf1 = [vdupq_n_f32(0.0); 4];
            let steps = if INT4 { g / 16 } else { g / 8 };
            if steps == 0 {
                return;
            }
            let mask = vdupq_n_s8(0xf0u8 as i8);
            let mut wp0 = w0 as *const i8;
            let mut wp1 = w1 as *const i8;
            let mut ap = a;
            for c in 0..ng {
                let mut acc0 = [vdupq_n_s32(0); 4];
                let mut acc1 = [vdupq_n_s32(0); 4];
                for _ in 0..steps {
                    if INT4 {
                        let a0 = vld1q_s8(ap);
                        let a1 = vld1q_s8(ap.add(16));
                        let v0 = vld1q_s8(wp0);
                        let v1 = vld1q_s8(wp0.add(16));
                        let v2 = vld1q_s8(wp0.add(32));
                        let v3 = vld1q_s8(wp0.add(48));
                        smmla!(acc0[0], a0, vshlq_n_s8::<4>(v0));
                        smmla!(acc0[1], a0, vshlq_n_s8::<4>(v1));
                        smmla!(acc0[2], a0, vshlq_n_s8::<4>(v2));
                        smmla!(acc0[3], a0, vshlq_n_s8::<4>(v3));
                        smmla!(acc0[0], a1, vandq_s8(v0, mask));
                        smmla!(acc0[1], a1, vandq_s8(v1, mask));
                        smmla!(acc0[2], a1, vandq_s8(v2, mask));
                        smmla!(acc0[3], a1, vandq_s8(v3, mask));
                        let u0 = vld1q_s8(wp1);
                        let u1 = vld1q_s8(wp1.add(16));
                        let u2 = vld1q_s8(wp1.add(32));
                        let u3 = vld1q_s8(wp1.add(48));
                        smmla!(acc1[0], a0, vshlq_n_s8::<4>(u0));
                        smmla!(acc1[1], a0, vshlq_n_s8::<4>(u1));
                        smmla!(acc1[2], a0, vshlq_n_s8::<4>(u2));
                        smmla!(acc1[3], a0, vshlq_n_s8::<4>(u3));
                        smmla!(acc1[0], a1, vandq_s8(u0, mask));
                        smmla!(acc1[1], a1, vandq_s8(u1, mask));
                        smmla!(acc1[2], a1, vandq_s8(u2, mask));
                        smmla!(acc1[3], a1, vandq_s8(u3, mask));
                        wp0 = wp0.add(64);
                        wp1 = wp1.add(64);
                        ap = ap.add(32);
                    } else {
                        let a0 = vld1q_s8(ap);
                        smmla!(acc0[0], a0, vld1q_s8(wp0));
                        smmla!(acc0[1], a0, vld1q_s8(wp0.add(16)));
                        smmla!(acc0[2], a0, vld1q_s8(wp0.add(32)));
                        smmla!(acc0[3], a0, vld1q_s8(wp0.add(48)));
                        smmla!(acc1[0], a0, vld1q_s8(wp1));
                        smmla!(acc1[1], a0, vld1q_s8(wp1.add(16)));
                        smmla!(acc1[2], a0, vld1q_s8(wp1.add(32)));
                        smmla!(acc1[3], a0, vld1q_s8(wp1.add(48)));
                        wp0 = wp0.add(64);
                        wp1 = wp1.add(64);
                        ap = ap.add(16);
                    }
                }
                let sav = vld1q_f32(sa.add(c * 4));
                let swp0 = sw0.add(c * 8);
                let swp1 = sw1.add(c * 8);
                for p in 0..4 {
                    accf0[p] = vfmaq_f32(
                        accf0[p],
                        vcvtq_f32_s32(acc0[p]),
                        vmulq_f32(sav, wscale(swp0.add(2 * p))),
                    );
                    accf1[p] = vfmaq_f32(
                        accf1[p],
                        vcvtq_f32_s32(acc1[p]),
                        vmulq_f32(sav, wscale(swp1.add(2 * p))),
                    );
                }
            }
            let (b0, b1, b2, b3) = (
                vld1q_f32(bias),
                vld1q_f32(bias.add(4)),
                vld1q_f32(bias.add(8)),
                vld1q_f32(bias.add(12)),
            );
            vst1q_f32(
                out,
                vaddq_f32(
                    vcombine_f32(vget_low_f32(accf0[0]), vget_low_f32(accf0[1])),
                    b0,
                ),
            );
            vst1q_f32(
                out.add(4),
                vaddq_f32(
                    vcombine_f32(vget_low_f32(accf0[2]), vget_low_f32(accf0[3])),
                    b1,
                ),
            );
            vst1q_f32(
                out.add(8),
                vaddq_f32(
                    vcombine_f32(vget_low_f32(accf1[0]), vget_low_f32(accf1[1])),
                    b2,
                ),
            );
            vst1q_f32(
                out.add(12),
                vaddq_f32(
                    vcombine_f32(vget_low_f32(accf1[2]), vget_low_f32(accf1[3])),
                    b3,
                ),
            );
            vst1q_f32(
                out.add(stride),
                vaddq_f32(
                    vcombine_f32(vget_high_f32(accf0[0]), vget_high_f32(accf0[1])),
                    b0,
                ),
            );
            vst1q_f32(
                out.add(stride + 4),
                vaddq_f32(
                    vcombine_f32(vget_high_f32(accf0[2]), vget_high_f32(accf0[3])),
                    b1,
                ),
            );
            vst1q_f32(
                out.add(stride + 8),
                vaddq_f32(
                    vcombine_f32(vget_high_f32(accf1[0]), vget_high_f32(accf1[1])),
                    b2,
                ),
            );
            vst1q_f32(
                out.add(stride + 12),
                vaddq_f32(
                    vcombine_f32(vget_high_f32(accf1[2]), vget_high_f32(accf1[3])),
                    b3,
                ),
            );
        }
    }

    macro_rules! sdot_lane {
        ($acc:expr, $w:expr, $a:expr, $l:literal) => {
            core::arch::asm!(
                concat!("sdot {acc:v}.4s, {w:v}.16b, {a:v}.4b[", $l, "]"),
                acc = inout(vreg) $acc,
                w = in(vreg) $w,
                a = in(vreg) $a,
                options(pure, nomem, nostack)
            )
        };
    }

    #[allow(clippy::too_many_arguments)]
    #[target_feature(enable = "dotprod")]
    pub unsafe fn panel4<const INT4: bool>(
        q: *const i8,
        sa: *const f32,
        rows: usize,
        w: *const u8,
        sw: *const f32,
        k: usize,
        ng: usize,
        g: usize,
        bias: *const f32,
        out: *mut f32,
        stride: usize,
    ) {
        let mut r = 0;
        // SAFETY: caller verified bounds for `rows` activation rows and 1 panel of 8 outputs.
        unsafe {
            macro_rules! go {
                ($n:literal) => {{
                    dot4::<$n, INT4>(
                        q.add(r * k),
                        sa.add(r * ng),
                        w,
                        sw,
                        k,
                        ng,
                        g,
                        bias,
                        out.add(r * stride),
                        stride,
                    );
                    r += $n;
                }};
            }
            while r < rows {
                match rows - r {
                    8.. => go!(8),
                    4..8 => go!(4),
                    2..4 => go!(2),
                    _ => go!(1),
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[inline]
    #[target_feature(enable = "dotprod")]
    unsafe fn dot4<const R: usize, const INT4: bool>(
        a: *const i8,
        sa: *const f32,
        w: *const u8,
        sw: *const f32,
        k: usize,
        ng: usize,
        g: usize,
        bias: *const f32,
        out: *mut f32,
        stride: usize,
    ) {
        // SAFETY: as `panel4`.
        unsafe {
            let mut accf = [[vdupq_n_f32(0.0); 2]; R];
            let steps = g / 16;
            if steps == 0 {
                return;
            }
            let mask = vdupq_n_s8(0xf0u8 as i8);
            let mut wp = w as *const i8;
            let mut a_off = 0usize;
            for c in 0..ng {
                let mut acc = [[vdupq_n_s32(0); 2]; R];
                for _ in 0..steps {
                    let av: [int8x16_t; R] =
                        core::array::from_fn(|r| vld1q_s8(a.add(r * k + a_off)));
                    macro_rules! half {
                        ($w0:expr, $w1:expr, $l0:literal, $l1:literal) => {
                            let (w0, w1) = ($w0, $w1);
                            for r in 0..R {
                                sdot_lane!(acc[r][0], w0.0, av[r], $l0);
                                sdot_lane!(acc[r][1], w0.1, av[r], $l0);
                            }
                            for r in 0..R {
                                sdot_lane!(acc[r][0], w1.0, av[r], $l1);
                                sdot_lane!(acc[r][1], w1.1, av[r], $l1);
                            }
                        };
                    }
                    if INT4 {
                        let v0 = vld1q_s8(wp);
                        let v1 = vld1q_s8(wp.add(16));
                        half!(
                            (vshlq_n_s8::<4>(v0), vshlq_n_s8::<4>(v1)),
                            (vandq_s8(v0, mask), vandq_s8(v1, mask)),
                            "0",
                            "1"
                        );
                        let v2 = vld1q_s8(wp.add(32));
                        let v3 = vld1q_s8(wp.add(48));
                        half!(
                            (vshlq_n_s8::<4>(v2), vshlq_n_s8::<4>(v3)),
                            (vandq_s8(v2, mask), vandq_s8(v3, mask)),
                            "2",
                            "3"
                        );
                        wp = wp.add(64);
                    } else {
                        half!(
                            (vld1q_s8(wp), vld1q_s8(wp.add(16))),
                            (vld1q_s8(wp.add(32)), vld1q_s8(wp.add(48))),
                            "0",
                            "1"
                        );
                        half!(
                            (vld1q_s8(wp.add(64)), vld1q_s8(wp.add(80))),
                            (vld1q_s8(wp.add(96)), vld1q_s8(wp.add(112))),
                            "2",
                            "3"
                        );
                        wp = wp.add(128);
                    }
                    a_off += 16;
                }
                let (s0, s1) = (vld1q_f32(sw.add(c * 8)), vld1q_f32(sw.add(c * 8 + 4)));
                for r in 0..R {
                    let x = *sa.add(r * ng + c);
                    accf[r][0] =
                        vfmaq_f32(accf[r][0], vcvtq_f32_s32(acc[r][0]), vmulq_n_f32(s0, x));
                    accf[r][1] =
                        vfmaq_f32(accf[r][1], vcvtq_f32_s32(acc[r][1]), vmulq_n_f32(s1, x));
                }
            }
            let (b0, b1) = (vld1q_f32(bias), vld1q_f32(bias.add(4)));
            for r in 0..R {
                vst1q_f32(out.add(r * stride), vaddq_f32(accf[r][0], b0));
                vst1q_f32(out.add(r * stride + 4), vaddq_f32(accf[r][1], b1));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    #[target_feature(enable = "dotprod")]
    pub unsafe fn dot4_2p<const R: usize, const INT4: bool>(
        a: *const i8,
        sa: *const f32,
        w0: *const u8,
        w1: *const u8,
        sw0: *const f32,
        sw1: *const f32,
        k: usize,
        ng: usize,
        g: usize,
        bias: *const f32,
        out: *mut f32,
        stride: usize,
    ) {
        // SAFETY: caller verified bounds for `R` rows x 2 panels (16 outputs).
        unsafe {
            let mut accf = [[vdupq_n_f32(0.0); 4]; R];
            let steps = g / 16;
            if steps == 0 {
                return;
            }
            let mask = vdupq_n_s8(0xf0u8 as i8);
            let mut wp0 = w0 as *const i8;
            let mut wp1 = w1 as *const i8;
            let mut a_off = 0usize;
            for c in 0..ng {
                let mut acc = [[vdupq_n_s32(0); 4]; R];
                for _ in 0..steps {
                    let av: [int8x16_t; R] =
                        core::array::from_fn(|r| vld1q_s8(a.add(r * k + a_off)));
                    macro_rules! half2 {
                        ($p0:expr, $p1:expr, $q0:expr, $q1:expr, $l0:literal, $l1:literal) => {
                            for r in 0..R {
                                sdot_lane!(acc[r][0], $p0.0, av[r], $l0);
                                sdot_lane!(acc[r][1], $p0.1, av[r], $l0);
                                sdot_lane!(acc[r][2], $q0.0, av[r], $l0);
                                sdot_lane!(acc[r][3], $q0.1, av[r], $l0);
                            }
                            for r in 0..R {
                                sdot_lane!(acc[r][0], $p1.0, av[r], $l1);
                                sdot_lane!(acc[r][1], $p1.1, av[r], $l1);
                                sdot_lane!(acc[r][2], $q1.0, av[r], $l1);
                                sdot_lane!(acc[r][3], $q1.1, av[r], $l1);
                            }
                        };
                    }
                    if INT4 {
                        let a0 = vld1q_s8(wp0);
                        let a1 = vld1q_s8(wp0.add(16));
                        let b0 = vld1q_s8(wp1);
                        let b1 = vld1q_s8(wp1.add(16));
                        half2!(
                            (vshlq_n_s8::<4>(a0), vshlq_n_s8::<4>(a1)),
                            (vandq_s8(a0, mask), vandq_s8(a1, mask)),
                            (vshlq_n_s8::<4>(b0), vshlq_n_s8::<4>(b1)),
                            (vandq_s8(b0, mask), vandq_s8(b1, mask)),
                            "0",
                            "1"
                        );
                        let a2 = vld1q_s8(wp0.add(32));
                        let a3 = vld1q_s8(wp0.add(48));
                        let b2 = vld1q_s8(wp1.add(32));
                        let b3 = vld1q_s8(wp1.add(48));
                        half2!(
                            (vshlq_n_s8::<4>(a2), vshlq_n_s8::<4>(a3)),
                            (vandq_s8(a2, mask), vandq_s8(a3, mask)),
                            (vshlq_n_s8::<4>(b2), vshlq_n_s8::<4>(b3)),
                            (vandq_s8(b2, mask), vandq_s8(b3, mask)),
                            "2",
                            "3"
                        );
                        wp0 = wp0.add(64);
                        wp1 = wp1.add(64);
                    } else {
                        half2!(
                            (vld1q_s8(wp0), vld1q_s8(wp0.add(16))),
                            (vld1q_s8(wp0.add(32)), vld1q_s8(wp0.add(48))),
                            (vld1q_s8(wp1), vld1q_s8(wp1.add(16))),
                            (vld1q_s8(wp1.add(32)), vld1q_s8(wp1.add(48))),
                            "0",
                            "1"
                        );
                        half2!(
                            (vld1q_s8(wp0.add(64)), vld1q_s8(wp0.add(80))),
                            (vld1q_s8(wp0.add(96)), vld1q_s8(wp0.add(112))),
                            (vld1q_s8(wp1.add(64)), vld1q_s8(wp1.add(80))),
                            (vld1q_s8(wp1.add(96)), vld1q_s8(wp1.add(112))),
                            "2",
                            "3"
                        );
                        wp0 = wp0.add(128);
                        wp1 = wp1.add(128);
                    }
                    a_off += 16;
                }
                let (s0, s1) = (vld1q_f32(sw0.add(c * 8)), vld1q_f32(sw0.add(c * 8 + 4)));
                let (s2, s3) = (vld1q_f32(sw1.add(c * 8)), vld1q_f32(sw1.add(c * 8 + 4)));
                for r in 0..R {
                    let x = *sa.add(r * ng + c);
                    accf[r][0] =
                        vfmaq_f32(accf[r][0], vcvtq_f32_s32(acc[r][0]), vmulq_n_f32(s0, x));
                    accf[r][1] =
                        vfmaq_f32(accf[r][1], vcvtq_f32_s32(acc[r][1]), vmulq_n_f32(s1, x));
                    accf[r][2] =
                        vfmaq_f32(accf[r][2], vcvtq_f32_s32(acc[r][2]), vmulq_n_f32(s2, x));
                    accf[r][3] =
                        vfmaq_f32(accf[r][3], vcvtq_f32_s32(acc[r][3]), vmulq_n_f32(s3, x));
                }
            }
            let (b0, b1, b2, b3) = (
                vld1q_f32(bias),
                vld1q_f32(bias.add(4)),
                vld1q_f32(bias.add(8)),
                vld1q_f32(bias.add(12)),
            );
            for r in 0..R {
                let row = out.add(r * stride);
                vst1q_f32(row, vaddq_f32(accf[r][0], b0));
                vst1q_f32(row.add(4), vaddq_f32(accf[r][1], b1));
                vst1q_f32(row.add(8), vaddq_f32(accf[r][2], b2));
                vst1q_f32(row.add(12), vaddq_f32(accf[r][3], b3));
            }
        }
    }

    #[inline(never)]
    pub unsafe fn plain<const RP: usize, const INT4: bool>(
        a: *const i8,
        sa: *const f32,
        w: *const u8,
        sw: *const f32,
        k: usize,
        g: usize,
        t: &mut [[[f32; 4]; 4]; super::RPMAX],
    ) {
        let ng = k / g;
        #[inline(always)]
        unsafe fn mac2(
            acc: &mut [int32x4_t; 4],
            a0: int8x16_t,
            w0: int8x16_t,
            a1: int8x16_t,
            w1: int8x16_t,
        ) {
            // SAFETY: register-only NEON.
            unsafe {
                let (al, ah, wl, wh) = (
                    vget_low_s8(a0),
                    vget_high_s8(a0),
                    vget_low_s8(w0),
                    vget_high_s8(w0),
                );
                let (bl, bh, vl, vh) = (
                    vget_low_s8(a1),
                    vget_high_s8(a1),
                    vget_low_s8(w1),
                    vget_high_s8(w1),
                );
                acc[0] = vpadalq_s16(acc[0], vmlal_s8(vmull_s8(al, wl), bl, vl));
                acc[1] = vpadalq_s16(acc[1], vmlal_s8(vmull_s8(al, wh), bl, vh));
                acc[2] = vpadalq_s16(acc[2], vmlal_s8(vmull_s8(ah, wl), bh, vl));
                acc[3] = vpadalq_s16(acc[3], vmlal_s8(vmull_s8(ah, wh), bh, vh));
            }
        }
        // SAFETY: as `mmla`.
        unsafe {
            let mut accf = [[vdupq_n_f32(0.0); 4]; RP];
            for half in 0..2 {
                for c in 0..ng {
                    let mut acc = [[[vdupq_n_s32(0); 4]; 2]; RP];
                    let mut kk = c * g;
                    while kk < (c + 1) * g {
                        for r in 0..RP {
                            let ap = a.add(r * 2 * k + kk * 2);
                            let (a0, a1) = (vld1q_s8(ap), vld1q_s8(ap.add(16)));
                            for p in 0..2 {
                                if INT4 {
                                    let (lo, hi) = unpack(vld1q_s8(
                                        w.add(kk * 4 + 32 * half + 16 * p) as *const i8,
                                    ));
                                    mac2(&mut acc[r][p], a0, lo, a1, hi);
                                } else {
                                    let wp = w.add(kk * 8 + 32 * half + 16 * p) as *const i8;
                                    mac2(
                                        &mut acc[r][p],
                                        a0,
                                        vld1q_s8(wp),
                                        a1,
                                        vld1q_s8(wp.add(64)),
                                    );
                                }
                            }
                        }
                        kk += 16;
                    }
                    for p in 0..2 {
                        let pp = 2 * half + p;
                        let s = wscale(sw.add(c * 8 + 2 * pp));
                        for r in 0..RP {
                            let q = &acc[r][p];
                            let sum = vpaddq_s32(vpaddq_s32(q[0], q[1]), vpaddq_s32(q[2], q[3]));
                            let sc = vmulq_f32(vld1q_f32(sa.add((r * ng + c) * 4)), s);
                            accf[r][pp] = vfmaq_f32(accf[r][pp], vcvtq_f32_s32(sum), sc);
                        }
                    }
                }
            }
            store(&accf, t);
        }
    }
}

impl Panels for Quant {
    fn n(&self) -> usize {
        self.n
    }
    fn k(&self) -> usize {
        self.k
    }
    fn panel<'s>(&'s self, jp: usize, scratch: &'s mut [f32]) -> &'s [f32] {
        const { assert!(NR == 16) };
        let k = self.k;
        let j0 = jp * NR;
        let cols = NR.min(self.n - j0);
        if cols < NR {
            scratch[..k * NR].fill(0.0);
        }
        for l in 0..cols {
            for p in 0..k {
                let (q, s) = self.at(j0 + l, p);
                scratch[p * NR + l] = q as f32 * s;
            }
        }
        scratch
    }
}

/// Per-row INT8 weights (`n x k`), multiplied via 16-bit integer kernels on `aarch64` or FMA register widening on `x86_64`.
pub struct QuantF {
    pub n: usize,
    pub k: usize,
    q: Vec<i8>,
    s: Vec<f32>,
    wide: Option<Quant>,
}

impl QuantF {
    pub fn new(
        n: usize,
        k: usize,
        code: impl Fn(usize, usize) -> i8,
        scale: impl Fn(usize) -> f32,
    ) -> QuantF {
        let int = cfg!(target_arch = "aarch64")
            && matches!(path(), Path::Neon | Path::Dot | Path::Mmla)
            && k.is_multiple_of(16);
        QuantF::new_as(n, k, int, code, scale)
    }

    fn new_as(
        n: usize,
        k: usize,
        wide: bool,
        code: impl Fn(usize, usize) -> i8,
        scale: impl Fn(usize) -> f32,
    ) -> QuantF {
        if wide {
            return QuantF {
                n,
                k,
                q: Vec::new(),
                s: Vec::new(),
                wide: Some(Quant::new(n, k, k, false, code, |j, _| scale(j))),
            };
        }
        let mut q = vec![0i8; n.div_ceil(NR) * k * NR];
        let mut s = vec![0f32; n.div_ceil(NR) * NR];
        for (j, sj) in s.iter_mut().enumerate().take(n) {
            let (panel, l) = (j / NR, j % NR);
            for p in 0..k {
                q[(panel * k + p) * NR + l] = code(j, p);
            }
            *sj = scale(j);
        }
        QuantF {
            n,
            k,
            q,
            s,
            wide: None,
        }
    }

    fn gemm(&self, a: &[f32], m: usize, bias: Option<&[f32]>) -> Vec<f32> {
        assert!(a.len() >= m * self.k && bias.is_none_or(|b| b.len() >= self.n));
        if m == 0 {
            return Vec::new();
        }
        if let Some(w) = &self.wide {
            return w.gemm_wide(a, m, bias);
        }
        let mut out = crate::pool::any(m * self.n);
        if m <= 8 {
            let (n, k) = (self.n, self.k);
            let np = n.div_ceil(NR);
            const PG: usize = 8;
            let dispatch = |jp0: usize, jp1: usize, out_ptr: OutPtr, out_len: usize| {
                #[cfg(target_arch = "x86_64")]
                {
                    #[target_feature(enable = "avx2,fma")]
                    #[allow(clippy::too_many_arguments, unsafe_code)]
                    unsafe fn avx2(
                        q: &QuantF,
                        a: &[f32],
                        m: usize,
                        bias: Option<&[f32]>,
                        jp0: usize,
                        jp1: usize,
                        o: *mut f32,
                        o_len: usize,
                        stride: usize,
                    ) {
                        unsafe { q.panels_small_raw(a, m, bias, jp0, jp1, o, o_len, stride) };
                    }
                    #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl,avx2,fma")]
                    #[allow(clippy::too_many_arguments, unsafe_code)]
                    unsafe fn avx512(
                        q: &QuantF,
                        a: &[f32],
                        m: usize,
                        bias: Option<&[f32]>,
                        jp0: usize,
                        jp1: usize,
                        o: *mut f32,
                        o_len: usize,
                        stride: usize,
                    ) {
                        unsafe { q.panels_small_raw(a, m, bias, jp0, jp1, o, o_len, stride) };
                    }
                    #[allow(unsafe_code)]
                    // SAFETY: SIMD level detected via `x86()`; each group writes disjoint columns of `out`.
                    unsafe {
                        match x86() {
                            X86::Avx512 => {
                                avx512(self, a, m, bias, jp0, jp1, out_ptr.0, out_len, n)
                            }
                            X86::Avx2 => avx2(self, a, m, bias, jp0, jp1, out_ptr.0, out_len, n),
                            _ => self.panels_small_raw(a, m, bias, jp0, jp1, out_ptr.0, out_len, n),
                        }
                    }
                }
                #[cfg(not(target_arch = "x86_64"))]
                #[allow(unsafe_code)]
                // SAFETY: each group writes disjoint columns of `out`.
                unsafe {
                    self.panels_small_raw(a, m, bias, jp0, jp1, out_ptr.0, out_len, n);
                }
            };
            let out_ptr = OutPtr(out.as_mut_ptr());
            let out_len = out.len();
            if crate::par::threads() < 2 || m * n * k < crate::par::MIN_WORK || np <= PG {
                dispatch(0, np, out_ptr, out_len);
            } else {
                crate::par::run(np.div_ceil(PG), &|grp| {
                    let (jp0, jp1) = (grp * PG, (grp * PG + PG).min(np));
                    dispatch(jp0, jp1, out_ptr, out_len);
                });
            }
            return out;
        }
        blocked(&a[..m * self.k], self, bias, &mut out);
        out
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments, unsafe_code)]
    unsafe fn panels_small_raw(
        &self,
        a: &[f32],
        m: usize,
        bias: Option<&[f32]>,
        jp0: usize,
        jp1: usize,
        o: *mut f32,
        o_len: usize,
        stride: usize,
    ) {
        let (n, k) = (self.n, self.k);
        #[cfg(target_arch = "x86_64")]
        let start = {
            let mut jp = jp0;
            let lvl = x86();
            let pp = if m <= 2 && lvl >= X86::Avx2 {
                4
            } else if m <= 4 && lvl >= X86::Avx512 {
                2
            } else {
                0
            };
            if pp > 0 {
                let zero = [0f32; 4 * NR];
                while jp + pp <= jp1 && (jp + pp) * NR <= n {
                    let init = bias.map_or(&zero[..], |b| &b[jp * NR..(jp + pp) * NR]);
                    let c0 = jp * NR;
                    assert!(
                        a.len() >= m * k
                            && c0 + pp * NR + (m - 1) * stride <= o_len
                            && self.q.len() >= (jp + pp) * k * NR
                            && self.s.len() >= (jp + pp) * NR
                    );
                    // SAFETY: bounds asserted above; SIMD level detected via `x86()`.
                    unsafe {
                        let (q, sc, op) = (
                            self.q.as_ptr().add(jp * k * NR),
                            self.s.as_ptr().add(jp * NR),
                            o.add(c0),
                        );
                        match (lvl, m) {
                            (X86::Avx512, 4) => {
                                x86::q8p_avx512::<4, 2>(
                                    a.as_ptr(),
                                    k,
                                    q,
                                    sc,
                                    init.as_ptr(),
                                    op,
                                    stride,
                                );
                            }
                            (X86::Avx512, 3) => {
                                x86::q8p_avx512::<3, 2>(
                                    a.as_ptr(),
                                    k,
                                    q,
                                    sc,
                                    init.as_ptr(),
                                    op,
                                    stride,
                                );
                            }
                            (X86::Avx512, 2) => {
                                x86::q8p_avx512::<2, 4>(
                                    a.as_ptr(),
                                    k,
                                    q,
                                    sc,
                                    init.as_ptr(),
                                    op,
                                    stride,
                                );
                            }
                            (X86::Avx512, _) => {
                                x86::q8p_avx512::<1, 4>(
                                    a.as_ptr(),
                                    k,
                                    q,
                                    sc,
                                    init.as_ptr(),
                                    op,
                                    stride,
                                );
                            }
                            (_, 2) => {
                                x86::q8p_avx2::<2>(a.as_ptr(), k, q, sc, init.as_ptr(), op, stride);
                            }
                            _ => {
                                x86::q8p_avx2::<1>(a.as_ptr(), k, q, sc, init.as_ptr(), op, stride);
                            }
                        }
                    }
                    jp += pp;
                }
            }
            jp
        };
        #[cfg(not(target_arch = "x86_64"))]
        let start = jp0;
        for jp in start..jp1 {
            let j0 = jp * NR;
            let cols = NR.min(n - j0);
            assert!((m - 1) * stride + j0 + cols <= o_len);
            let mut init = [0f32; NR];
            if let Some(b) = bias {
                init[..cols].copy_from_slice(&b[j0..j0 + cols]);
            }
            let panel = &self.q[jp * k * NR..(jp + 1) * k * NR];
            let sc: &[f32; NR] = self.s[j0..j0 + NR].try_into().unwrap();
            let mut i = 0;
            while i < m {
                let r_cnt = 4.min(m - i);
                let mut tile = [[0f32; NR]; 4];
                let a_sub = &a[i * k..(i + r_cnt) * k];
                match r_cnt {
                    4 => kernel_q8::<4>(a_sub, k, panel, sc, &init, &mut tile),
                    3 => kernel_q8::<3>(
                        a_sub,
                        k,
                        panel,
                        sc,
                        &init,
                        (&mut tile[..3]).try_into().unwrap(),
                    ),
                    2 => kernel_q8::<2>(
                        a_sub,
                        k,
                        panel,
                        sc,
                        &init,
                        (&mut tile[..2]).try_into().unwrap(),
                    ),
                    _ => kernel_q8::<1>(
                        a_sub,
                        k,
                        panel,
                        sc,
                        &init,
                        (&mut tile[..1]).try_into().unwrap(),
                    ),
                }
                for (r, tr) in tile.iter().enumerate().take(r_cnt) {
                    let o0 = (i + r) * stride + j0;
                    // SAFETY: bounds verified above; column slice `[j0..j0 + cols)` is exclusive to this task.
                    unsafe {
                        core::ptr::copy_nonoverlapping(tr.as_ptr(), o.add(o0), cols);
                    }
                }
                i += r_cnt;
            }
        }
    }
}

#[cfg(not(target_arch = "aarch64"))]
#[inline(always)]
fn kernel_q8<const R: usize>(
    a: &[f32],
    k: usize,
    panel: &[i8],
    sc: &[f32; NR],
    init: &[f32; NR],
    out: &mut [[f32; NR]; R],
) {
    let rows: [&[f32]; R] = core::array::from_fn(|r| &a[r * k..(r + 1) * k]);
    let mut acc = [[0f32; NR]; R];
    for (p, q) in panel[..k * NR].as_chunks::<NR>().0.iter().enumerate() {
        let mut b = [0f32; NR];
        for l in 0..NR {
            b[l] = q[l] as f32;
        }
        for r in 0..R {
            let x = rows[r][p];
            for l in 0..NR {
                acc[r][l] += x * b[l];
            }
        }
    }
    for r in 0..R {
        for l in 0..NR {
            out[r][l] = init[l] + acc[r][l] * sc[l];
        }
    }
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
#[allow(unsafe_code)]
fn kernel_q8<const R: usize>(
    a: &[f32],
    k: usize,
    panel: &[i8],
    sc: &[f32; NR],
    init: &[f32; NR],
    out: &mut [[f32; NR]; R],
) {
    use core::arch::aarch64::*;
    assert!(a.len() >= R * k && panel.len() >= k * NR);
    // SAFETY: NEON is mandatory on aarch64; slice lengths checked above.
    unsafe {
        let ip = init.as_ptr();
        let start: [float32x4_t; 4] = [
            vld1q_f32(ip),
            vld1q_f32(ip.add(4)),
            vld1q_f32(ip.add(8)),
            vld1q_f32(ip.add(12)),
        ];
        let s: [float32x4_t; 4] = core::array::from_fn(|j| vld1q_f32(sc.as_ptr().add(4 * j)));
        let mut acc = [[vdupq_n_f32(0.0); 4]; R];
        let (ap, bp) = (a.as_ptr(), panel.as_ptr());
        for p in 0..k {
            let q = vld1q_s8(bp.add(p * NR));
            let (lo, hi) = (vmovl_s8(vget_low_s8(q)), vmovl_high_s8(q));
            let b = [
                vcvtq_f32_s32(vmovl_s16(vget_low_s16(lo))),
                vcvtq_f32_s32(vmovl_high_s16(lo)),
                vcvtq_f32_s32(vmovl_s16(vget_low_s16(hi))),
                vcvtq_f32_s32(vmovl_high_s16(hi)),
            ];
            for (r, acc) in acc.iter_mut().enumerate() {
                let x = vdupq_n_f32(*ap.add(r * k + p));
                for j in 0..4 {
                    acc[j] = vfmaq_f32(acc[j], b[j], x);
                }
            }
        }
        for (o, acc) in out.iter_mut().zip(&acc) {
            for (j, v) in acc.iter().enumerate() {
                vst1q_f32(o.as_mut_ptr().add(4 * j), vfmaq_f32(start[j], *v, s[j]));
            }
        }
    }
}

impl Panels for QuantF {
    fn n(&self) -> usize {
        self.n
    }
    fn k(&self) -> usize {
        self.k
    }
    fn panel<'s>(&'s self, jp: usize, scratch: &'s mut [f32]) -> &'s [f32] {
        let k = self.k;
        let q = &self.q[jp * k * NR..(jp + 1) * k * NR];
        let s = &self.s[jp * NR..(jp + 1) * NR];
        for (o, q) in scratch[..k * NR]
            .as_chunks_mut::<NR>()
            .0
            .iter_mut()
            .zip(q.as_chunks::<NR>().0)
        {
            for l in 0..NR {
                o[l] = q[l] as f32 * s[l];
            }
        }
        scratch
    }
}

/// Dynamic INT8 attention `Q * K^T` (`(rows x dh) * (tk x dh)^T -> (rows x tk)`) on `aarch64` (`dotprod`/`i8mm`) and
/// `x86_64` (`AVX2` / `VNNI`), falling back to `Packed` `f32` GEMM for small shapes.
pub fn gemm_attn_qk(
    q: &[f32],
    rows: usize,
    k: &[f32],
    tk: usize,
    dh: usize,
    k_stride: usize,
    col0: usize,
) -> Vec<f32> {
    let p = path();
    let use_int8 = matches!(p, Path::Dot | Path::Mmla | Path::X86);
    if use_int8 && dh >= 16 && dh.is_multiple_of(16) && rows >= 32 && tk >= 32 {
        let group = if dh.is_multiple_of(64) {
            64
        } else if dh.is_multiple_of(32) {
            32
        } else {
            16
        };
        let ng = dh / group;
        let lay = if p == Path::Dot { Lay::Dot4 } else { Lay::Pair };
        let wd = lay.width();
        let pb = dh * wd;
        let np = tk.div_ceil(wd);
        let mut w = vec![0u8; np * pb];
        let mut s = crate::pool::zeros(np * ng * wd);
        let mut qrow = [0i8; 64];
        for j in 0..tk {
            let (jp, o) = (j / wd, j % wd);
            let src = &k[j * k_stride + col0..j * k_stride + col0 + dh];
            let dst_p = &mut w[jp * pb..(jp + 1) * pb];
            for c in 0..ng {
                let x = &src[c * group..(c + 1) * group];
                let max = absmax(x);
                let inv = if max > 0.0 { 127.0 / max } else { 0.0 };
                s[(jp * ng + c) * wd + o] = max / 127.0;
                for st in 0..group / 8 {
                    quant8(&x[st * 8..st * 8 + 8], inv, &mut qrow[st * 8..st * 8 + 8]);
                }
                if lay == Lay::Dot4 {
                    for kk4 in 0..group / 4 {
                        let kk = c * group + kk4 * 4;
                        let off = (kk / 4) * 32 + (o / 4) * 16 + (o % 4) * 4;
                        for l in 0..4 {
                            dst_p[off + l] = qrow[kk4 * 4 + l] as u8;
                        }
                    }
                } else {
                    for kk8 in 0..group / 8 {
                        let kk = c * group + kk8 * 8;
                        let off = (o / 2) * 16 + (o % 2) * 8 + (kk / 8) * 64;
                        for l in 0..8 {
                            dst_p[off + l] = qrow[kk8 * 8 + l] as u8;
                        }
                    }
                }
            }
        }
        let qk = Quant {
            n: tk,
            k: dh,
            group,
            int4: false,
            lay,
            w,
            s,
        };
        let out = qk.gemm(q, rows, None);
        crate::pool::give(qk.s);
        return out;
    }
    let kp = Packed::from_strided_rows(k, tk, dh, k_stride, col0);
    gemm(q, rows, &kp, None)
}

/// Dynamic INT8 attention `W * V` (`(rows x tk) * (tk x dh) -> (rows x dh)`).
pub fn gemm_attn_wv(
    att: &[f32],
    rows: usize,
    tk: usize,
    v: &[f32],
    dh: usize,
    v_stride: usize,
    col0: usize,
) -> Vec<f32> {
    let p = path();
    let use_int8 = matches!(p, Path::Dot | Path::Mmla | Path::X86);
    if use_int8 && rows >= 32 && tk >= 32 {
        const G: usize = 64;
        let k_pad = tk.next_multiple_of(G);
        let ng = k_pad / G;
        let lay = if p == Path::Dot { Lay::Dot4 } else { Lay::Pair };
        let wd = lay.width();
        let pb = k_pad * wd;
        let np = dh.div_ceil(wd);
        let mut w = vec![0u8; np * pb];
        let mut s = crate::pool::zeros(np * ng * wd);
        let mut tile = [[0f32; G]; 8];
        let mut qbuf = [0i8; G];
        for jp in 0..np {
            let j0 = jp * wd;
            let cols = wd.min(dh - j0);
            let dst_p = &mut w[jp * pb..(jp + 1) * pb];
            for c in 0..ng {
                let t0 = c * G;
                let t1 = (t0 + G).min(tk);
                let len = t1 - t0;
                for l in 0..len {
                    let row = &v[(t0 + l) * v_stride + col0 + j0..];
                    for o in 0..cols {
                        tile[o][l] = row[o];
                    }
                }
                if len < G {
                    for to in tile.iter_mut().take(cols) {
                        to[len..G].fill(0.0);
                    }
                }
                for o in 0..cols {
                    let max = absmax(&tile[o]);
                    let inv = if max > 0.0 { 127.0 / max } else { 0.0 };
                    s[(jp * ng + c) * wd + o] = max / 127.0;
                    for st in 0..G / 8 {
                        quant8(
                            &tile[o][st * 8..st * 8 + 8],
                            inv,
                            &mut qbuf[st * 8..st * 8 + 8],
                        );
                    }
                    if lay == Lay::Dot4 {
                        for kk4 in 0..G / 4 {
                            let kk = t0 + kk4 * 4;
                            let off = (kk / 4) * 32 + (o / 4) * 16 + (o % 4) * 4;
                            for l in 0..4 {
                                dst_p[off + l] = qbuf[kk4 * 4 + l] as u8;
                            }
                        }
                    } else {
                        for kk8 in 0..G / 8 {
                            let kk = t0 + kk8 * 8;
                            let off = (o / 2) * 16 + (o % 2) * 8 + (kk / 8) * 64;
                            for l in 0..8 {
                                dst_p[off + l] = qbuf[kk8 * 8 + l] as u8;
                            }
                        }
                    }
                }
            }
        }
        let vm = Quant {
            n: dh,
            k: k_pad,
            group: G,
            int4: false,
            lay,
            w,
            s,
        };
        let out = if k_pad == tk {
            vm.gemm(att, rows, None)
        } else {
            let mut att_pad = crate::pool::zeros(rows * k_pad);
            for r in 0..rows {
                att_pad[r * k_pad..r * k_pad + tk].copy_from_slice(&att[r * tk..(r + 1) * tk]);
            }
            let o = vm.gemm(&att_pad, rows, None);
            crate::pool::give(att_pad);
            o
        };
        crate::pool::give(vm.s);
        return out;
    }
    let vp = Packed::from_strided_cols(v, tk, dh, v_stride, col0);
    gemm(att, rows, &vp, None)
}

pub enum Weight {
    F32(Packed),
    Int(Quant),
    I8(QuantF),
}

pub struct Linear {
    pub w: Weight,
    pub b: Option<Vec<f32>>,
}

impl Linear {
    pub fn n(&self) -> usize {
        match &self.w {
            Weight::F32(p) => p.n,
            Weight::Int(q) => q.n,
            Weight::I8(q) => q.n,
        }
    }

    pub fn apply(&self, x: &[f32], m: usize) -> Vec<f32> {
        match &self.w {
            Weight::F32(p) => gemm(x, m, p, self.b.as_deref()),
            Weight::Int(q) => q.gemm(x, m, self.b.as_deref()),
            Weight::I8(q) => q.gemm(x, m, self.b.as_deref()),
        }
    }

    /// Fold an input scalar multiplier into the weight matrix (`W * (factor * x) + b == (factor * W) * x + b`).
    pub fn scale_weights(&mut self, factor: f32) {
        match &mut self.w {
            Weight::F32(p) => p.data.iter_mut().for_each(|v| *v *= factor),
            Weight::Int(q) => q.s.iter_mut().for_each(|v| *v *= factor),
            Weight::I8(q) => {
                q.s.iter_mut().for_each(|v| *v *= factor);
                if let Some(w) = &mut q.wide {
                    w.s.iter_mut().for_each(|v| *v *= factor);
                }
            }
        }
    }

    /// Fold an output scalar multiplier into both weights and bias (`factor * (W * x + b)`).
    pub fn scale_output(&mut self, factor: f32) {
        self.scale_weights(factor);
        if let Some(b) = &mut self.b {
            b.iter_mut().for_each(|v| *v *= factor);
        }
    }
}

// ---------------------------------------------------------------------------------------------- x86-64

#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum X86 {
    Sse2,
    Avx,
    Avx2,
    Avx512,
}

#[cfg(target_arch = "x86_64")]
pub fn x86() -> X86 {
    static L: std::sync::OnceLock<X86> = std::sync::OnceLock::new();
    *L.get_or_init(|| {
        use std::arch::is_x86_feature_detected as has;
        let avx2 = has!("avx2") && has!("fma");
        let avx512 =
            avx2 && has!("avx512f") && has!("avx512bw") && has!("avx512dq") && has!("avx512vl");
        if avx512 {
            X86::Avx512
        } else if avx2 {
            X86::Avx2
        } else if has!("avx") {
            X86::Avx
        } else {
            X86::Sse2
        }
    })
}

#[cfg(target_arch = "x86_64")]
struct ActX {
    q: Vec<i8>,
    s: Vec<f32>,
    sum: Vec<i32>,
    k: usize,
    ng: usize,
}

#[cfg(target_arch = "x86_64")]
impl ActX {
    fn new(a: &[f32], m: usize, k: usize, g: usize) -> ActX {
        let ng = k / g;
        let mut q = crate::pool::any_i8(m * k);
        let mut s = crate::pool::any(m * ng);
        let mut sum = vec![0i32; m * ng];
        if g.is_multiple_of(16) && x86() >= X86::Avx2 {
            assert!(a.len() >= m * k);
            #[allow(unsafe_code)]
            // SAFETY: slice bounds verified; `x86() >= X86::Avx2` ensures AVX2/AVX-512 support.
            unsafe {
                if x86() >= X86::Avx512 {
                    x86::act_avx512(a, m, k, g, &mut q, &mut s, &mut sum);
                } else {
                    x86::act_avx2(a, m, k, g, &mut q, &mut s, &mut sum);
                }
            }
            return ActX { q, s, sum, k, ng };
        }
        for r in 0..m {
            for c in 0..ng {
                let x = &a[r * k + c * g..r * k + (c + 1) * g];
                let max = absmax(x);
                let inv = if max > 0.0 { 127.0 / max } else { 0.0 };
                let qr = &mut q[r * k + c * g..r * k + (c + 1) * g];
                let mut sm = 0i32;
                for (o, &v) in qr.iter_mut().zip(x) {
                    let rv = v * inv;
                    let code = (rv + if rv >= 0.0 { 0.5 } else { -0.5 }) as i8;
                    *o = code;
                    sm += code as i32;
                }
                s[r * ng + c] = max / 127.0;
                sum[r * ng + c] = sm;
            }
        }
        ActX { q, s, sum, k, ng }
    }

    fn rows(&self) -> usize {
        self.q.len() / self.k
    }
}

#[cfg(target_arch = "x86_64")]
impl Drop for ActX {
    fn drop(&mut self) {
        crate::pool::give_i8(core::mem::take(&mut self.q));
        crate::pool::give(core::mem::take(&mut self.s));
    }
}

#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IntX86 {
    Avx2,
    AvxVnni,
    Avx512Vnni,
}

#[cfg(target_arch = "x86_64")]
pub fn int_x86() -> IntX86 {
    static K: std::sync::OnceLock<IntX86> = std::sync::OnceLock::new();
    *K.get_or_init(|| {
        use std::arch::is_x86_feature_detected as has;
        let lvl = x86();
        if lvl >= X86::Avx512 && has!("avx512vnni") {
            IntX86::Avx512Vnni
        } else if lvl >= X86::Avx2 && has!("avxvnni") {
            IntX86::AvxVnni
        } else {
            IntX86::Avx2
        }
    })
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code, clippy::needless_range_loop)]
mod x86 {
    use super::NR;
    use core::arch::x86_64::*;

    #[inline(always)]
    unsafe fn kernel_avx<const R: usize>(
        a: *const f32,
        k: usize,
        panel: *const f32,
        init: &[f32; NR],
        out: &mut [[f32; NR]],
    ) {
        // SAFETY: caller verified `a` holds `R` rows of `k`, `panel` `k x 16`, `out` `R` rows.
        unsafe {
            let start = [
                _mm256_loadu_ps(init.as_ptr()),
                _mm256_loadu_ps(init.as_ptr().add(8)),
            ];
            let mut acc = [start; R];
            for p in 0..k {
                let b = panel.add(p * NR);
                let (b0, b1) = (_mm256_loadu_ps(b), _mm256_loadu_ps(b.add(8)));
                for r in 0..R {
                    let x = _mm256_broadcast_ss(&*a.add(r * k + p));
                    acc[r][0] = _mm256_add_ps(acc[r][0], _mm256_mul_ps(x, b0));
                    acc[r][1] = _mm256_add_ps(acc[r][1], _mm256_mul_ps(x, b1));
                }
            }
            for r in 0..R {
                _mm256_storeu_ps(out[r].as_mut_ptr(), acc[r][0]);
                _mm256_storeu_ps(out[r].as_mut_ptr().add(8), acc[r][1]);
            }
        }
    }

    #[inline(always)]
    unsafe fn kernel_avx2<const R: usize>(
        a: *const f32,
        k: usize,
        panel: *const f32,
        init: &[f32; NR],
        out: &mut [[f32; NR]],
    ) {
        // SAFETY: caller verified `a` holds `R` rows of `k`, `panel` `k x 16`, `out` `R` rows; FMA enabled.
        unsafe {
            let start = [
                _mm256_loadu_ps(init.as_ptr()),
                _mm256_loadu_ps(init.as_ptr().add(8)),
            ];
            let mut acc = [start; R];
            for p in 0..k {
                let b = panel.add(p * NR);
                let (b0, b1) = (_mm256_loadu_ps(b), _mm256_loadu_ps(b.add(8)));
                for r in 0..R {
                    let x = _mm256_broadcast_ss(&*a.add(r * k + p));
                    acc[r][0] = _mm256_fmadd_ps(x, b0, acc[r][0]);
                    acc[r][1] = _mm256_fmadd_ps(x, b1, acc[r][1]);
                }
            }
            for r in 0..R {
                _mm256_storeu_ps(out[r].as_mut_ptr(), acc[r][0]);
                _mm256_storeu_ps(out[r].as_mut_ptr().add(8), acc[r][1]);
            }
        }
    }

    #[inline(always)]
    unsafe fn kernel_avx512<const R: usize>(
        a: *const f32,
        k: usize,
        panel: *const f32,
        init: &[f32; NR],
        out: &mut [[f32; NR]],
    ) {
        // SAFETY: as `kernel_avx2` on AVX-512.
        unsafe {
            let mut acc = [_mm512_loadu_ps(init.as_ptr()); R];
            for p in 0..k {
                let b = _mm512_loadu_ps(panel.add(p * NR));
                for r in 0..R {
                    acc[r] = _mm512_fmadd_ps(_mm512_set1_ps(*a.add(r * k + p)), b, acc[r]);
                }
            }
            for r in 0..R {
                _mm512_storeu_ps(out[r].as_mut_ptr(), acc[r]);
            }
        }
    }

    macro_rules! rows {
        ($name:ident, $feat:literal, $kernel:ident, $mr:literal, $($r:literal)*) => {
            #[target_feature(enable = $feat)]
            pub unsafe fn $name(
                a: &[f32],
                k: usize,
                panel: &[f32],
                init: &[f32; NR],
                out: &mut [f32],
                stride: usize,
                cols: usize,
            ) {
                let m = a.len() / k;
                assert!(
                    panel.len() >= k * NR
                        && cols <= NR
                        && (m == 0 || out.len() >= (m - 1) * stride + cols)
                );
                let mut tile = [[0f32; NR]; $mr];
                let mut i = 0;
                while i < m {
                    let rows = (m - i).min($mr);
                    // SAFETY: bounds asserted above.
                    unsafe {
                        match rows {
                            $($r => $kernel::<$r>(a.as_ptr().add(i * k), k, panel.as_ptr(), init, &mut tile),)*
                            _ => unreachable!(),
                        }
                    }
                    for r in 0..rows {
                        out[(i + r) * stride..(i + r) * stride + cols].copy_from_slice(&tile[r][..cols]);
                    }
                    i += rows;
                }
            }
        };
    }

    rows!(rows_avx, "avx", kernel_avx, 6, 1 2 3 4 5 6);
    rows!(rows_avx2, "avx2,fma", kernel_avx2, 6, 1 2 3 4 5 6);
    rows!(rows_avx512, "avx512f,avx512bw,avx512dq,avx512vl,avx2,fma", kernel_avx512, 12, 1 2 3 4 5 6 7 8 9 10 11 12);

    #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl,avx2,fma")]
    pub unsafe fn act_avx512(
        a: &[f32],
        m: usize,
        k: usize,
        g: usize,
        q: &mut [i8],
        s: &mut [f32],
        sum: &mut [i32],
    ) {
        let ng = k / g;
        assert!(
            g.is_multiple_of(16)
                && a.len() >= m * k
                && q.len() >= m * k
                && s.len() >= m * ng
                && sum.len() >= m * ng
        );
        // SAFETY: slice bounds asserted above.
        unsafe {
            let (ap, qp) = (a.as_ptr(), q.as_mut_ptr());
            let (half, sign) = (_mm512_set1_ps(0.5), _mm512_set1_ps(-0.0));
            for i in 0..m * ng {
                let x = ap.add(i * g);
                let mut mx = _mm512_setzero_ps();
                for j in (0..g).step_by(16) {
                    mx = _mm512_max_ps(_mm512_andnot_ps(sign, _mm512_loadu_ps(x.add(j))), mx);
                }
                let max = _mm512_reduce_max_ps(mx);
                let inv = if max > 0.0 { 127.0 / max } else { 0.0 };
                let vi = _mm512_set1_ps(inv);
                let mut sm = _mm512_setzero_si512();
                for j in (0..g).step_by(16) {
                    let r = _mm512_mul_ps(_mm512_loadu_ps(x.add(j)), vi);
                    let y = _mm512_add_ps(r, _mm512_or_ps(half, _mm512_and_ps(r, sign)));
                    let t = _mm512_cvttps_epi32(y);
                    sm = _mm512_add_epi32(sm, t);
                    _mm_storeu_si128(qp.add(i * g + j) as *mut _, _mm512_cvtepi32_epi8(t));
                }
                *s.get_unchecked_mut(i) = max / 127.0;
                *sum.get_unchecked_mut(i) = _mm512_reduce_add_epi32(sm);
            }
        }
    }

    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn act_avx2(
        a: &[f32],
        m: usize,
        k: usize,
        g: usize,
        q: &mut [i8],
        s: &mut [f32],
        sum: &mut [i32],
    ) {
        let ng = k / g;
        assert!(
            g.is_multiple_of(16)
                && a.len() >= m * k
                && q.len() >= m * k
                && s.len() >= m * ng
                && sum.len() >= m * ng
        );
        // SAFETY: slice bounds asserted above.
        unsafe {
            let (ap, qp) = (a.as_ptr(), q.as_mut_ptr());
            let (half, sign) = (_mm256_set1_ps(0.5), _mm256_set1_ps(-0.0));
            for i in 0..m * ng {
                let x = ap.add(i * g);
                let mut mx = [_mm256_setzero_ps(); 2];
                for j in (0..g).step_by(16) {
                    for h in 0..2 {
                        mx[h] = _mm256_max_ps(
                            _mm256_andnot_ps(sign, _mm256_loadu_ps(x.add(j + 8 * h))),
                            mx[h],
                        );
                    }
                }
                let m8 = _mm256_max_ps(mx[0], mx[1]);
                let m4 = _mm_max_ps(_mm256_castps256_ps128(m8), _mm256_extractf128_ps::<1>(m8));
                let m2 = _mm_max_ps(m4, _mm_movehl_ps(m4, m4));
                let max = _mm_cvtss_f32(_mm_max_ss(m2, _mm_shuffle_ps::<1>(m2, m2)));
                let inv = if max > 0.0 { 127.0 / max } else { 0.0 };
                let vi = _mm256_set1_ps(inv);
                let mut s8 = _mm256_setzero_si256();
                for j in (0..g).step_by(16) {
                    let r0 = _mm256_mul_ps(_mm256_loadu_ps(x.add(j)), vi);
                    let r1 = _mm256_mul_ps(_mm256_loadu_ps(x.add(j + 8)), vi);
                    let c0 = _mm256_cvttps_epi32(_mm256_add_ps(
                        r0,
                        _mm256_or_ps(half, _mm256_and_ps(r0, sign)),
                    ));
                    let c1 = _mm256_cvttps_epi32(_mm256_add_ps(
                        r1,
                        _mm256_or_ps(half, _mm256_and_ps(r1, sign)),
                    ));
                    s8 = _mm256_add_epi32(s8, _mm256_add_epi32(c0, c1));
                    let p16 = _mm256_permute4x64_epi64::<0b11_01_10_00>(_mm256_packs_epi32(c0, c1));
                    let p8 = _mm_packs_epi16(
                        _mm256_castsi256_si128(p16),
                        _mm256_extracti128_si256::<1>(p16),
                    );
                    _mm_storeu_si128(qp.add(i * g + j) as *mut _, p8);
                }
                *s.get_unchecked_mut(i) = max / 127.0;
                let s4 = _mm_add_epi32(
                    _mm256_castsi256_si128(s8),
                    _mm256_extracti128_si256::<1>(s8),
                );
                let s2 = _mm_add_epi32(s4, _mm_unpackhi_epi64(s4, s4));
                *sum.get_unchecked_mut(i) =
                    _mm_cvtsi128_si32(_mm_add_epi32(s2, _mm_shuffle_epi32::<1>(s2)));
            }
        }
    }

    #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl,avx2,fma")]
    pub unsafe fn q8p_avx512<const R: usize, const P: usize>(
        a: *const f32,
        k: usize,
        q: *const i8,
        sc: *const f32,
        init: *const f32,
        o: *mut f32,
        stride: usize,
    ) {
        // SAFETY: caller verified slice bounds.
        unsafe {
            let mut acc = [[_mm512_setzero_ps(); P]; R];
            for p in 0..k {
                let b: [__m512; P] = core::array::from_fn(|j| {
                    _mm512_cvtepi32_ps(_mm512_cvtepi8_epi32(_mm_loadu_si128(
                        q.add((j * k + p) * NR) as *const _,
                    )))
                });
                for r in 0..R {
                    let x = _mm512_set1_ps(*a.add(r * k + p));
                    for j in 0..P {
                        acc[r][j] = _mm512_fmadd_ps(x, b[j], acc[r][j]);
                    }
                }
            }
            for r in 0..R {
                for j in 0..P {
                    let v = _mm512_fmadd_ps(
                        acc[r][j],
                        _mm512_loadu_ps(sc.add(j * NR)),
                        _mm512_loadu_ps(init.add(j * NR)),
                    );
                    _mm512_storeu_ps(o.add(r * stride + j * NR), v);
                }
            }
        }
    }

    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn q8p_avx2<const R: usize>(
        a: *const f32,
        k: usize,
        q: *const i8,
        sc: *const f32,
        init: *const f32,
        o: *mut f32,
        stride: usize,
    ) {
        // SAFETY: caller verified slice bounds; AVX2+FMA enabled.
        unsafe {
            let widen = |p: *const i8| {
                _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(p as *const _)))
            };
            let mut acc = [[_mm256_setzero_ps(); 8]; R];
            for p in 0..k {
                let b: [__m256; 8] =
                    core::array::from_fn(|h| widen(q.add(((h / 2) * k + p) * NR + 8 * (h % 2))));
                for r in 0..R {
                    let x = _mm256_set1_ps(*a.add(r * k + p));
                    for h in 0..8 {
                        acc[r][h] = _mm256_fmadd_ps(x, b[h], acc[r][h]);
                    }
                }
            }
            for r in 0..R {
                for h in 0..8 {
                    let v = _mm256_fmadd_ps(
                        acc[r][h],
                        _mm256_loadu_ps(sc.add(8 * h)),
                        _mm256_loadu_ps(init.add(8 * h)),
                    );
                    _mm256_storeu_ps(o.add(r * stride + 8 * h), v);
                }
            }
        }
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    unsafe fn int512<const R: usize, const INT4: bool, const _V: bool>(
        act: &super::ActX,
        r0: usize,
        w: *const u8,
        sw: *const f32,
        g: usize,
        o: *mut f32,
        stride: usize,
        init: *const f32,
        c: usize,
    ) {
        let (k, ng) = (act.k, act.ng);
        let ks = if INT4 { 16 } else { 8 };
        // SAFETY: rows `r0..r0 + R` of `act` and panel `w`/`sw` verified by caller.
        unsafe {
            let aq = act.q.as_ptr().add(r0 * k);
            let (m0f, m88, m80) = (
                _mm512_set1_epi8(0x0f),
                _mm512_set1_epi8(0x88u8 as i8),
                _mm512_set1_epi8(0x80u8 as i8),
            );
            let mut f = [_mm256_setzero_ps(); R];
            for cg in 0..ng {
                let mut acc = [_mm512_setzero_si512(); R];
                for b in cg * g / ks..(cg + 1) * g / ks {
                    let v = _mm512_loadu_si512(w.add(b * 64) as *const _);
                    let k0 = b * ks;
                    let a8 = |r: usize, kk: usize| {
                        _mm512_set1_epi64((aq.add(r * k + kk) as *const i64).read_unaligned())
                    };
                    if INT4 {
                        let lo = _mm512_and_si512(_mm512_xor_si512(v, m88), m0f);
                        let hi =
                            _mm512_and_si512(_mm512_srli_epi16::<4>(_mm512_xor_si512(v, m88)), m0f);
                        for r in 0..R {
                            acc[r] = _mm512_dpbusd_epi32(acc[r], lo, a8(r, k0));
                            acc[r] = _mm512_dpbusd_epi32(acc[r], hi, a8(r, k0 + 8));
                        }
                    } else {
                        let u = _mm512_xor_si512(v, m80);
                        for r in 0..R {
                            acc[r] = _mm512_dpbusd_epi32(acc[r], u, a8(r, k0));
                        }
                    }
                }
                let sw8 = _mm256_loadu_ps(sw.add(cg * 8));
                for r in 0..R {
                    let d = _mm512_cvtepi64_epi32(_mm512_add_epi32(
                        acc[r],
                        _mm512_srli_epi64::<32>(acc[r]),
                    ));
                    let i = (r0 + r) * ng + cg;
                    f[r] = step::<INT4>(
                        f[r],
                        d,
                        *act.sum.as_ptr().add(i),
                        *act.s.as_ptr().add(i),
                        sw8,
                    );
                }
            }
            let mask = ((1u32 << c) - 1) as __mmask8;
            let b = _mm256_maskz_loadu_ps(mask, init);
            for r in 0..R {
                _mm256_mask_storeu_ps(o.add(r * stride), mask, _mm256_add_ps(f[r], b));
            }
        }
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    unsafe fn int512x2<const R: usize, const INT4: bool, const _V: bool>(
        act: &super::ActX,
        r0: usize,
        w: *const u8,
        pb: usize,
        sw: *const f32,
        swb: *const f32,
        g: usize,
        o: *mut f32,
        stride: usize,
        init: *const f32,
        c: usize,
    ) {
        let (k, ng) = (act.k, act.ng);
        let ks = if INT4 { 16 } else { 8 };
        // SAFETY: rows `r0..r0 + R` of `act` and two panels of `w`/`sw` verified by caller.
        unsafe {
            let aq = act.q.as_ptr().add(r0 * k);
            let (m0f, m88, m80) = (
                _mm512_set1_epi8(0x0f),
                _mm512_set1_epi8(0x88u8 as i8),
                _mm512_set1_epi8(0x80u8 as i8),
            );
            let ev = _mm512_setr_epi32(0, 2, 4, 6, 8, 10, 12, 14, 16, 18, 20, 22, 24, 26, 28, 30);
            let od = _mm512_setr_epi32(1, 3, 5, 7, 9, 11, 13, 15, 17, 19, 21, 23, 25, 27, 29, 31);
            let mut f = [_mm512_setzero_ps(); R];
            for cg in 0..ng {
                let mut acc = [[_mm512_setzero_si512(); 2]; R];
                let mut acc2 = [[_mm512_setzero_si512(); 2]; R];
                macro_rules! blk {
                    ($b:expr, $acc:ident) => {{
                        let (b, acc) = ($b, &mut $acc);
                        let k0 = b * ks;
                        let a8 = |r: usize, kk: usize| {
                            _mm512_set1_epi64((aq.add(r * k + kk) as *const i64).read_unaligned())
                        };
                        let v = [
                            _mm512_loadu_si512(w.add(b * 64) as *const _),
                            _mm512_loadu_si512(w.add(pb + b * 64) as *const _),
                        ];
                        if INT4 {
                            let v = v.map(|v| _mm512_xor_si512(v, m88));
                            let lo = v.map(|v| _mm512_and_si512(v, m0f));
                            let hi = v.map(|v| _mm512_and_si512(_mm512_srli_epi16::<4>(v), m0f));
                            for r in 0..R {
                                let (x, y) = (a8(r, k0), a8(r, k0 + 8));
                                for p in 0..2 {
                                    acc[r][p] = _mm512_dpbusd_epi32(acc[r][p], lo[p], x);
                                    acc[r][p] = _mm512_dpbusd_epi32(acc[r][p], hi[p], y);
                                }
                            }
                        } else {
                            let u = v.map(|v| _mm512_xor_si512(v, m80));
                            for r in 0..R {
                                let x = a8(r, k0);
                                for p in 0..2 {
                                    acc[r][p] = _mm512_dpbusd_epi32(acc[r][p], u[p], x);
                                }
                            }
                        }
                    }};
                }
                let (b0, b1) = (cg * g / ks, (cg + 1) * g / ks);
                if R <= 2 {
                    let mut b = b0;
                    while b + 2 <= b1 {
                        blk!(b, acc);
                        blk!(b + 1, acc2);
                        b += 2;
                    }
                    if b < b1 {
                        blk!(b, acc);
                    }
                    for r in 0..R {
                        for p in 0..2 {
                            acc[r][p] = _mm512_add_epi32(acc[r][p], acc2[r][p]);
                        }
                    }
                } else {
                    for b in b0..b1 {
                        blk!(b, acc);
                    }
                }
                let sw16 = _mm512_insertf32x8::<1>(
                    _mm512_castps256_ps512(_mm256_loadu_ps(sw.add(cg * 8))),
                    _mm256_loadu_ps(swb.add(cg * 8)),
                );
                for r in 0..R {
                    let (x, y) = (acc[r][0], acc[r][1]);
                    let d = _mm512_add_epi32(
                        _mm512_permutex2var_epi32(x, ev, y),
                        _mm512_permutex2var_epi32(x, od, y),
                    );
                    let i = (r0 + r) * ng + cg;
                    let (sum, sa) = (*act.sum.as_ptr().add(i), *act.s.as_ptr().add(i));
                    let d =
                        _mm512_sub_epi32(d, _mm512_set1_epi32(if INT4 { 8 } else { 128 } * sum));
                    let d = if INT4 { _mm512_slli_epi32::<4>(d) } else { d };
                    f[r] = _mm512_add_ps(
                        f[r],
                        _mm512_mul_ps(
                            _mm512_cvtepi32_ps(d),
                            _mm512_mul_ps(_mm512_set1_ps(sa), sw16),
                        ),
                    );
                }
            }
            let mask = ((1u32 << c) - 1) as __mmask16;
            let b = _mm512_maskz_loadu_ps(mask, init);
            for r in 0..R {
                _mm512_mask_storeu_ps(o.add(r * stride), mask, _mm512_add_ps(f[r], b));
            }
        }
    }

    #[inline(always)]
    unsafe fn step<const INT4: bool>(
        f: __m256,
        d: __m256i,
        sum: i32,
        sa: f32,
        sw8: __m256,
    ) -> __m256 {
        // SAFETY: register-only AVX2.
        unsafe {
            let d = _mm256_sub_epi32(d, _mm256_set1_epi32(if INT4 { 8 } else { 128 } * sum));
            let d = if INT4 { _mm256_slli_epi32::<4>(d) } else { d };
            _mm256_add_ps(
                f,
                _mm256_mul_ps(
                    _mm256_cvtepi32_ps(d),
                    _mm256_mul_ps(_mm256_set1_ps(sa), sw8),
                ),
            )
        }
    }

    #[inline(always)]
    unsafe fn dp<const VNNI: bool>(acc: __m256i, w: __m256i, a: __m256i) -> __m256i {
        // SAFETY: register-only AVX2 / AVX-VNNI.
        unsafe {
            if VNNI {
                _mm256_dpbusd_avx_epi32(acc, w, a)
            } else {
                _mm256_add_epi32(
                    acc,
                    _mm256_madd_epi16(_mm256_maddubs_epi16(w, a), _mm256_set1_epi16(1)),
                )
            }
        }
    }

    #[inline(always)]
    unsafe fn dp8(acc: __m256i, wa: __m256i, w: __m256i, a: __m256i) -> __m256i {
        // SAFETY: register-only AVX2.
        unsafe {
            _mm256_add_epi32(
                acc,
                _mm256_madd_epi16(
                    _mm256_maddubs_epi16(wa, _mm256_sign_epi8(a, w)),
                    _mm256_set1_epi16(1),
                ),
            )
        }
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    unsafe fn int256<const R: usize, const INT4: bool, const VNNI: bool>(
        act: &super::ActX,
        r0: usize,
        w: *const u8,
        sw: *const f32,
        g: usize,
        o: *mut f32,
        stride: usize,
        init: *const f32,
        c: usize,
    ) {
        let (k, ng) = (act.k, act.ng);
        let ks = if INT4 { 16 } else { 8 };
        // SAFETY: as `int512`.
        unsafe {
            let aq = act.q.as_ptr().add(r0 * k);
            let (m0f, m88, m80) = (
                _mm256_set1_epi8(0x0f),
                _mm256_set1_epi8(0x88u8 as i8),
                _mm256_set1_epi8(0x80u8 as i8),
            );
            let mut f = [_mm256_setzero_ps(); R];
            let ones = _mm256_set1_epi16(1);
            let nb = g / ks;
            for cg in 0..ng {
                let mut acc = [[_mm256_setzero_si256(); 2]; R];
                if INT4 && !VNNI && nb <= 4 {
                    let mut s16 = [[_mm256_setzero_si256(); 2]; R];
                    for b in cg * nb..(cg + 1) * nb {
                        let k0 = b * ks;
                        for h in 0..2 {
                            let v = _mm256_loadu_si256(w.add(b * 64 + 32 * h) as *const _);
                            let lo = _mm256_and_si256(_mm256_xor_si256(v, m88), m0f);
                            let hi = _mm256_and_si256(
                                _mm256_srli_epi16::<4>(_mm256_xor_si256(v, m88)),
                                m0f,
                            );
                            for r in 0..R {
                                let x = _mm256_set1_epi64x(
                                    (aq.add(r * k + k0) as *const i64).read_unaligned(),
                                );
                                let y = _mm256_set1_epi64x(
                                    (aq.add(r * k + k0 + 8) as *const i64).read_unaligned(),
                                );
                                s16[r][h] = _mm256_add_epi16(
                                    s16[r][h],
                                    _mm256_add_epi16(
                                        _mm256_maddubs_epi16(lo, x),
                                        _mm256_maddubs_epi16(hi, y),
                                    ),
                                );
                            }
                        }
                    }
                    for r in 0..R {
                        for h in 0..2 {
                            acc[r][h] = _mm256_madd_epi16(s16[r][h], ones);
                        }
                    }
                }
                let mut b = if INT4 && !VNNI && nb <= 4 {
                    (cg + 1) * nb
                } else {
                    cg * nb
                };
                while b < (cg + 1) * nb {
                    let be = if INT4 && !VNNI {
                        (b + 4).min((cg + 1) * nb)
                    } else {
                        (cg + 1) * nb
                    };
                    let mut s16 = [[_mm256_setzero_si256(); 2]; R];
                    for b in b..be {
                        let k0 = b * ks;
                        let a8 = |r: usize, kk: usize| {
                            _mm256_set1_epi64x((aq.add(r * k + kk) as *const i64).read_unaligned())
                        };
                        for h in 0..2 {
                            let v = _mm256_loadu_si256(w.add(b * 64 + 32 * h) as *const _);
                            if INT4 {
                                let lo = _mm256_and_si256(_mm256_xor_si256(v, m88), m0f);
                                let hi = _mm256_and_si256(
                                    _mm256_srli_epi16::<4>(_mm256_xor_si256(v, m88)),
                                    m0f,
                                );
                                for r in 0..R {
                                    if VNNI {
                                        acc[r][h] = dp::<true>(acc[r][h], lo, a8(r, k0));
                                        acc[r][h] = dp::<true>(acc[r][h], hi, a8(r, k0 + 8));
                                    } else {
                                        let p = _mm256_add_epi16(
                                            _mm256_maddubs_epi16(lo, a8(r, k0)),
                                            _mm256_maddubs_epi16(hi, a8(r, k0 + 8)),
                                        );
                                        s16[r][h] = _mm256_add_epi16(s16[r][h], p);
                                    }
                                }
                            } else if VNNI {
                                let u = _mm256_xor_si256(v, m80);
                                for r in 0..R {
                                    acc[r][h] = dp::<true>(acc[r][h], u, a8(r, k0));
                                }
                            } else {
                                let va = _mm256_abs_epi8(v);
                                for r in 0..R {
                                    acc[r][h] = dp8(acc[r][h], va, v, a8(r, k0));
                                }
                            }
                        }
                    }
                    if INT4 && !VNNI {
                        for r in 0..R {
                            for h in 0..2 {
                                acc[r][h] =
                                    _mm256_add_epi32(acc[r][h], _mm256_madd_epi16(s16[r][h], ones));
                            }
                        }
                    }
                    b = be;
                }
                let sw8 = _mm256_loadu_ps(sw.add(cg * 8));
                for r in 0..R {
                    let d = _mm256_permute4x64_epi64::<0b11_01_10_00>(_mm256_hadd_epi32(
                        acc[r][0], acc[r][1],
                    ));
                    let i = (r0 + r) * ng + cg;
                    let sum = if !INT4 && !VNNI {
                        0
                    } else {
                        *act.sum.as_ptr().add(i)
                    };
                    f[r] = step::<INT4>(f[r], d, sum, *act.s.as_ptr().add(i), sw8);
                }
            }
            if c == 8 {
                let b = _mm256_loadu_ps(init);
                for r in 0..R {
                    _mm256_storeu_ps(o.add(r * stride), _mm256_add_ps(f[r], b));
                }
            } else {
                let mut t = [0f32; 8];
                for r in 0..R {
                    _mm256_storeu_ps(t.as_mut_ptr(), f[r]);
                    for j in 0..c {
                        *o.add(r * stride + j) = t[j] + *init.add(j);
                    }
                }
            }
        }
    }

    macro_rules! int_rows {
        ($rows:expr, $int4:expr, $kern:ident, $v:tt, $args:tt) => {
            int_rows!(@ $rows, $int4, $kern, $v, $args, 1 2 3 4 5 6 7 8)
        };
        (@ $rows:expr, $int4:expr, $kern:ident, $v:tt, $args:tt, $($r:literal)*) => {
            match ($rows, $int4) {
                $(($r, true) => $kern::<$r, true, $v> $args,
                ($r, false) => $kern::<$r, false, $v> $args,)*
                _ => unreachable!(),
            }
        };
    }

    #[allow(clippy::too_many_arguments)]
    pub fn int(
        kern: super::IntX86,
        q: &super::Quant,
        act: &super::ActX,
        init: &[f32],
        jp0: usize,
        jp1: usize,
        cols: usize,
        o: &mut [f32],
        stride: usize,
    ) {
        let m = act.rows();
        assert!(m == 0 || o.len() >= (m - 1) * stride + cols);
        // SAFETY: `o` holds `m` rows of `cols` values (asserted).
        unsafe { int_raw(kern, q, act, init, jp0, jp1, cols, o.as_mut_ptr(), stride) }
    }

    #[allow(clippy::too_many_arguments)]
    pub unsafe fn int_raw(
        kern: super::IntX86,
        q: &super::Quant,
        act: &super::ActX,
        init: &[f32],
        jp0: usize,
        jp1: usize,
        cols: usize,
        o: *mut f32,
        stride: usize,
    ) {
        let m = act.rows();
        let (ng, pb) = (q.k / q.group, q.panel_bytes());
        assert!(
            act.k == q.k
                && act.ng == ng
                && jp1 <= q.n.div_ceil(8)
                && init.len() >= jp1 * 8
                && cols <= (jp1 - jp0) * 8
        );
        macro_rules! drive {
            ($name:ident, $feat:literal, $kern:ident, $v:tt, $mr:literal) => {{
                #[target_feature(enable = $feat)]
                #[allow(clippy::too_many_arguments)]
                fn $name(
                    q: &super::Quant,
                    act: &super::ActX,
                    init: &[f32],
                    jp0: usize,
                    jp1: usize,
                    cols: usize,
                    o: *mut f32,
                    stride: usize,
                    m: usize,
                    ng: usize,
                    pb: usize,
                ) {
                    for jp in jp0..jp1 {
                        let c0 = (jp - jp0) * 8;
                        if c0 >= cols {
                            break;
                        }
                        let c = (cols - c0).min(8);
                        let mut i = 0;
                        while i < m {
                            let rows = (m - i).min($mr);
                            // SAFETY: bounds checked by `int` / `int_raw`.
                            unsafe {
                                let (w, sw) =
                                    (q.w.as_ptr().add(jp * pb), q.s.as_ptr().add(jp * ng * 8));
                                let (op, ip) = (o.add(i * stride + c0), init.as_ptr().add(jp * 8));
                                int_rows!(
                                    rows,
                                    q.int4,
                                    $kern,
                                    $v,
                                    (act, i, w, sw, q.group, op, stride, ip, c)
                                );
                            }
                            i += rows;
                        }
                    }
                }
                // SAFETY: `kern` was selected via `int_x86()`.
                unsafe { $name(q, act, init, jp0, jp1, cols, o, stride, m, ng, pb) }
            }};
        }
        match kern {
            super::IntX86::Avx512Vnni => {
                #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl,avx512vnni,avx2,fma")]
                #[allow(clippy::too_many_arguments)]
                fn d512(
                    q: &super::Quant,
                    act: &super::ActX,
                    init: &[f32],
                    jp0: usize,
                    jp1: usize,
                    cols: usize,
                    o: *mut f32,
                    stride: usize,
                    m: usize,
                    ng: usize,
                    pb: usize,
                ) {
                    const MR: usize = 6;
                    let mut jp = jp0;
                    while jp < jp1 {
                        let c0 = (jp - jp0) * 8;
                        if c0 >= cols {
                            break;
                        }
                        let two = jp + 1 < jp1 && c0 + 8 < cols;
                        let c = (cols - c0).min(if two { 16 } else { 8 });
                        let mut i = 0;
                        while i < m {
                            let rows = (m - i).min(if two { MR } else { 8 });
                            // SAFETY: bounds checked by `int` / `int_raw`.
                            unsafe {
                                let (w, sw) =
                                    (q.w.as_ptr().add(jp * pb), q.s.as_ptr().add(jp * ng * 8));
                                let (op, ip) = (o.add(i * stride + c0), init.as_ptr().add(jp * 8));
                                if two {
                                    int_rows!(
                                        rows,
                                        q.int4,
                                        int512x2,
                                        true,
                                        (
                                            act,
                                            i,
                                            w,
                                            pb,
                                            sw,
                                            sw.add(ng * 8),
                                            q.group,
                                            op,
                                            stride,
                                            ip,
                                            c
                                        )
                                    );
                                } else {
                                    int_rows!(
                                        rows,
                                        q.int4,
                                        int512,
                                        true,
                                        (act, i, w, sw, q.group, op, stride, ip, c)
                                    );
                                }
                            }
                            i += rows;
                        }
                        jp += if two { 2 } else { 1 };
                    }
                }
                // SAFETY: `kern` was selected via `int_x86()`.
                unsafe { d512(q, act, init, jp0, jp1, cols, o, stride, m, ng, pb) }
            }
            super::IntX86::AvxVnni => drive!(dvnni, "avxvnni,avx2,fma", int256, true, 4),
            super::IntX86::Avx2 => drive!(d256, "avx2,fma", int256, false, 4),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rnd(seed: &mut u64) -> f32 {
        *seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((*seed >> 33) as f32 / (1u64 << 31) as f32) * 2.0 - 1.0
    }

    #[test]
    fn sanitize_pcm_handles_nan_and_inf_zero_copy_when_clean() {
        let clean = [0.0f32, -0.5, 0.5, 1.0];
        assert!(matches!(sanitize_pcm(&clean), Cow::Borrowed(_)));
        let dirty = [0.25f32, f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.25];
        let fixed = sanitize_pcm(&dirty);
        assert!(matches!(fixed, Cow::Owned(_)));
        assert_eq!(&*fixed, &[0.25, 0.0, 0.0, 0.0, -0.25]);
    }

    #[test]
    fn quant_kernels_match_reference() {
        let mut seed = 1;
        for &(m, n, k, g, int4) in &[
            (1, 8, 64, 64, true),
            (5, 19, 128, 64, true),
            (33, 40, 512, 64, true),
            (3, 13, 512, 512, false),
            (36, 24, 96, 32, false),
            (2, 7, 32, 16, true),
        ] {
            let codes: Vec<i8> = (0..n * k)
                .map(|_| {
                    (rnd(&mut seed) * if int4 { 8.0 } else { 127.0 })
                        .floor()
                        .clamp(
                            if int4 { -8.0 } else { -127.0 },
                            if int4 { 7.0 } else { 127.0 },
                        ) as i8
                })
                .collect();
            let scales: Vec<f32> = (0..n * k / g)
                .map(|_| 0.01 + rnd(&mut seed).abs() * 0.05)
                .collect();
            let q = Quant::with_layout(
                n,
                k,
                g,
                int4,
                Lay::Pair,
                |j, p| codes[j * k + p],
                |j, c| scales[j * (k / g) + c],
            );
            let a: Vec<f32> = (0..m * k).map(|_| rnd(&mut seed)).collect();
            let bias: Vec<f32> = (0..n).map(|_| rnd(&mut seed)).collect();
            let dense: Vec<f32> = (0..n * k)
                .map(|i| codes[i] as f32 * scales[(i / k) * (k / g) + (i % k) / g])
                .collect();
            let want_f32 = gemm(&a, m, &Packed::from_rows(&dense, n, k), Some(&bias));
            let mut want = vec![0f32; m * n];
            for r in 0..m {
                for j in 0..n {
                    let mut f = bias[j] as f64;
                    for c in 0..k / g {
                        let x = &a[r * k + c * g..r * k + (c + 1) * g];
                        let max = x.iter().fold(0f32, |m, v| m.max(v.abs()));
                        let inv = if max > 0.0 { 127.0 / max } else { 0.0 };
                        let d: i64 = (0..g)
                            .map(|p| (x[p] * inv).round() as i64 * codes[j * k + c * g + p] as i64)
                            .sum();
                        f += d as f64 * (max / 127.0) as f64 * scales[j * (k / g) + c] as f64;
                    }
                    want[r * n + j] = f as f32;
                    assert!(
                        (want[r * n + j] - want_f32[r * n + j]).abs()
                            < 0.05 * (k as f32).sqrt() * if int4 { 0.1 } else { 1.0 }
                    );
                }
            }
            #[cfg_attr(not(target_arch = "aarch64"), allow(unused_mut))]
            let mut paths = vec![Path::Scalar];
            #[cfg(target_arch = "aarch64")]
            {
                paths.push(Path::Neon);
                if std::arch::is_aarch64_feature_detected!("i8mm") {
                    paths.push(Path::Mmla);
                }
            }
            let mut first: Option<Vec<f32>> = None;
            for &p in &paths {
                let act = pack_act(&a, m, k, g);
                let mut got = vec![0f32; m * n];
                let pb = k * if int4 { 4 } else { 8 };
                let ng = k / g;
                for pr in 0..m.div_ceil(2) {
                    for jp in 0..n.div_ceil(8) {
                        let mut t = [[[0f32; 4]; 4]; RPMAX];
                        tile(
                            p,
                            1,
                            int4,
                            &act.q[pr * 2 * k..],
                            &act.s[pr * ng * 4..],
                            &q.w[jp * pb..],
                            &q.s[jp * ng * 8..],
                            k,
                            g,
                            &mut t,
                        );
                        for (pp, tp) in t[0].iter().enumerate() {
                            for (l, &(ri, oi)) in MMLA_LANES.iter().enumerate() {
                                let (r, o) = (2 * pr + ri, jp * 8 + 2 * pp + oi);
                                if r < m && o < n {
                                    got[r * n + o] = tp[l] + bias[o];
                                }
                            }
                        }
                    }
                }
                for i in 0..m * n {
                    let tol = 1e-3 * (1.0 + want[i].abs());
                    assert!((got[i] - want[i]).abs() < tol);
                    if let Some(f) = &first {
                        assert!((f[i] - got[i]).abs() < 1e-4 * (1.0 + got[i].abs()));
                    }
                }
                first.get_or_insert(got);
            }
            let q_native = Quant::new(
                n,
                k,
                g,
                int4,
                |j, p| codes[j * k + p],
                |j, c| scales[j * (k / g) + c],
            );
            let got_native = q_native.gemm(&a, m, Some(&bias));
            for i in 0..m * n {
                assert!((got_native[i] - want[i]).abs() < 1e-3 * (1.0 + want[i].abs()));
            }
        }
    }

    #[test]
    fn exp_same_bits() {
        #[allow(clippy::approx_constant)]
        let plain = |x: f32| {
            let t = (x * core::f32::consts::LOG2_E).clamp(-126.0, 126.0);
            let i = t.floor();
            let f = t - i;
            let p = 1.0
                + f * (0.693_147_2
                    + f * (0.240_226_5
                        + f * (0.055_504_11 + f * (0.009_618_129 + f * 0.001_333_355))));
            f32::from_bits(((i as i32 + 127) as u32) << 23) * p
        };
        let mut seed = 9;
        for x in [
            0.0,
            -0.0,
            1.0,
            -1.0,
            87.0,
            -87.0,
            f32::INFINITY,
            f32::NEG_INFINITY,
        ]
        .into_iter()
        .chain((0..200_000).map(|_| rnd(&mut seed) * 100.0))
        {
            assert_eq!(exp(x).to_bits(), plain(x).to_bits(), "{x}");
        }
    }

    #[test]
    fn threads_same_bits() {
        use crate::par::{Pool, enter};
        let ex = std::sync::Arc::new(Pool::new(3));
        let mut seed = 11;
        for &(m, n, k, g, int4) in &[
            (1, 2080, 512, 512, false),
            (4, 2048, 512, 512, false),
            (16, 1536, 512, 64, true),
            (300, 768, 256, 64, true),
            (77, 384, 128, 128, false),
        ] {
            let codes: Vec<i8> = (0..n * k)
                .map(|_| (rnd(&mut seed) * 7.9).floor() as i8)
                .collect();
            let sc: Vec<f32> = (0..n * k / g)
                .map(|_| 0.01 + rnd(&mut seed).abs() * 0.05)
                .collect();
            let q = Quant::new(
                n,
                k,
                g,
                int4,
                |j, p| codes[j * k + p],
                |j, c| sc[j * (k / g) + c],
            );
            let qf = QuantF::new(n, k, |j, p| codes[j * k + p], |j| sc[j * (k / g)]);
            let a: Vec<f32> = (0..m * k).map(|_| rnd(&mut seed)).collect();
            let bias: Vec<f32> = (0..n).map(|_| rnd(&mut seed)).collect();
            let dense: Vec<f32> = (0..n * k)
                .map(|i| codes[i] as f32 * sc[(i / k) * (k / g)])
                .collect();
            let packed = Packed::from_rows(&dense, n, k);
            let one = (
                q.gemm(&a, m, Some(&bias)),
                qf.gemm(&a, m, Some(&bias)),
                gemm(&a, m, &packed, None),
            );
            let three = enter(Some(&ex), || {
                (
                    q.gemm(&a, m, Some(&bias)),
                    qf.gemm(&a, m, Some(&bias)),
                    gemm(&a, m, &packed, None),
                )
            });
            assert_eq!(one, three, "m{m} n{n} k{k}");
        }
    }

    #[test]
    fn activations_and_softmax_match_scalar() {
        let inp: Vec<f32> = (-200..=200).map(|i| i as f32 * 0.075).collect();

        let mut g = inp.clone();
        gelu_inplace(&mut g);
        for (&x, &y) in inp.iter().zip(&g) {
            let want = gelu_scalar(x);
            assert!((y - want).abs() < 2e-6, "gelu({x}): got {y}, want {want}");
        }

        let mut sm: Vec<f32> = (0..137).map(|i| (i as f32 * 0.13).sin() * 3.0).collect();
        let max = sm.iter().copied().fold(f32::MIN, f32::max);
        let exps: Vec<f32> = sm.iter().map(|&v| exp(v - max)).collect();
        let sum: f32 = exps.iter().sum();
        softmax_inplace(&mut sm);
        for (i, (&got, &e)) in sm.iter().zip(&exps).enumerate() {
            let want = e / sum;
            assert!(
                (got - want).abs() < 2e-6,
                "softmax[{i}]: got {got}, want {want}"
            );
        }

        let mut sw = inp.clone();
        swash_inplace(&mut sw);
        for (&x, &y) in inp.iter().zip(&sw) {
            let yy = 4.0 * x - 1.0;
            let sp = yy.max(0.0) + ln(1.0 + exp(-yy.abs()));
            let want = 0.25 * sp - 0.08 * x - 0.078_315_42;
            assert!((y - want).abs() < 2e-6, "swash({x}): got {y}, want {want}");
        }

        let mut si = inp.clone();
        silu_inplace(&mut si);
        for (&x, &y) in inp.iter().zip(&si) {
            let want = x * sigmoid(x);
            assert!((y - want).abs() < 2e-6, "silu({x}): got {y}, want {want}");
        }

        for (shift, c) in [(4.0, 0.035), (1.0, 0.313_261_7)] {
            let mut y = inp.clone();
            swoosh_inplace(&mut y, shift, c);
            for (&v, &a) in inp.iter().zip(&y) {
                let sp = (v - shift).max(0.0) + ln(1.0 + exp(-(v - shift).abs()));
                let want = sp - 0.08 * v - c;
                assert!((a - want).abs() <= 2e-6 * (1.0 + want.abs()));
            }
        }
    }

    #[test]
    fn log_sum_exp_matches_scalar_and_handles_all_lengths() {
        let mut seed = 77u64;
        for len in [1usize, 7, 15, 16, 17, 31, 32, 137, 2048] {
            let v: Vec<f32> = (0..len).map(|_| rnd(&mut seed) * 12.0).collect();
            let max = v.iter().copied().fold(f32::MIN, f32::max);
            let want = max + v.iter().map(|&x| exp(x - max)).sum::<f32>().ln();
            let got = log_sum_exp(&v, max);
            assert!(
                (got - want).abs() < 1e-5 * (1.0 + want.abs()),
                "len={len}: got {got}, want {want}"
            );
        }
    }

    #[test]
    fn quant_zero_rows_and_linear_scaling_and_im2col_into() {
        let mut seed = 31u64;
        let (m, n, k, g) = (4usize, 19usize, 64usize, 64usize);
        let a: Vec<f32> = (0..m * k).map(|_| rnd(&mut seed)).collect();
        let codes: Vec<i8> = (0..n * k)
            .map(|_| (rnd(&mut seed) * 7.9).floor().clamp(-8.0, 7.0) as i8)
            .collect();
        let sc: Vec<f32> = (0..n).map(|_| 0.02 + rnd(&mut seed).abs() * 0.05).collect();
        let bias: Vec<f32> = (0..n).map(|_| rnd(&mut seed)).collect();
        let dense: Vec<f32> = (0..n * k).map(|i| codes[i] as f32 * sc[i / k]).collect();

        let q = Quant::new(n, k, g, true, |j, p| codes[j * k + p], |j, _| sc[j]);
        let qf = QuantF::new(n, k, |j, p| codes[j * k + p], |j| sc[j]);
        assert!(q.gemm(&[], 0, Some(&bias)).is_empty());
        assert!(qf.gemm(&[], 0, Some(&bias)).is_empty());

        for mut lin in [
            Linear {
                w: Weight::F32(Packed::from_rows(&dense, n, k)),
                b: Some(bias.clone()),
            },
            Linear {
                w: Weight::Int(Quant::new(
                    n,
                    k,
                    g,
                    true,
                    |j, p| codes[j * k + p],
                    |j, _| sc[j],
                )),
                b: Some(bias.clone()),
            },
            Linear {
                w: Weight::I8(QuantF::new(n, k, |j, p| codes[j * k + p], |j| sc[j])),
                b: Some(bias.clone()),
            },
        ] {
            let a3: Vec<f32> = a.iter().map(|&v| v * 3.0).collect();
            let want_w = lin.apply(&a3, m);
            lin.scale_weights(3.0);
            let got_w = lin.apply(&a, m);
            for (x, y) in want_w.iter().zip(&got_w) {
                assert!((x - y).abs() < 1e-4 * (1.0 + x.abs()));
            }
            let want_o: Vec<f32> = got_w.iter().map(|&v| v * 0.15).collect();
            lin.scale_output(0.15);
            let got_o = lin.apply(&a, m);
            for (x, y) in want_o.iter().zip(&got_o) {
                assert!((x - y).abs() < 1e-4 * (1.0 + x.abs()));
            }
        }

        let x: Vec<f32> = (0..5 * 7).map(|i| i as f32 * 0.25).collect();
        let want = im2col_k3(&x, 5, 7, 3, 2);
        let mut got = vec![99.0f32; 3 * 7 * 3];
        im2col_k3_into(&x, 5, 7, 3, 2, &mut got);
        assert_eq!(got, want);
    }
}
