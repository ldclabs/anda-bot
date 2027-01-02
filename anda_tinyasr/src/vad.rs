//! Silero VAD v5 / v6 (16 kHz branch of `silero_vad.onnx`): speech probability per 512-sample chunk.

use crate::kernels::{Packed, gemm_into, im2col_k3_into, sigmoid, tanh};
use crate::onnx::Graph;

pub const CHUNK: usize = 512;
const CTX: usize = 64;
const H: usize = 128;

struct Conv {
    w: Packed, // out x (in * 3), [in channel][tap]
    b: Vec<f32>,
    stride: usize,
}

pub struct Vad {
    basis: Packed, // 258 x 256: rows 0..129 real, 129..258 imaginary
    convs: Vec<Conv>,
    w_ih: Packed,
    w_hh: Packed,
    b: Vec<f32>, // b_ih + b_hh
    out_w: Vec<f32>,
    out_b: f32,
}

/// Running state of one audio stream.
#[derive(Clone)]
pub struct VadState {
    h: [f32; H],
    c: [f32; H],
    ctx: [f32; CTX],
}

impl VadState {
    pub fn new() -> VadState {
        VadState {
            h: [0.0; H],
            c: [0.0; H],
            ctx: [0.0; CTX],
        }
    }
}

impl Default for VadState {
    fn default() -> VadState {
        VadState::new()
    }
}

impl Vad {
    #[cold]
    pub fn from_onnx(b: &[u8]) -> Result<Vad, &'static str> {
        let g = Graph::parse(b)?;
        let pfx = if g.tensor("16k/stft.forward_basis_buffer").is_ok() {
            "16k/"
        } else {
            "If_0_then_branch__Inline_0__"
        };
        let w = |name: &str| -> Result<Vec<f32>, &'static str> {
            let key = format!("{pfx}{name}");
            Ok(g.tensor(&key)
                .map_err(|_| "silero_vad.onnx: weights not found (Silero VAD v5 or v6 expected)")?
                .f32s())
        };
        let wn = |name: &str, n: usize| -> Result<Vec<f32>, &'static str> {
            let v = w(name)?;
            if v.len() != n {
                return Err(
                    "silero_vad.onnx: a weight has an unexpected size (Silero VAD v5 or v6 expected)",
                );
            }
            if !v.iter().all(|x| x.is_finite()) {
                return Err("silero_vad.onnx: non-finite weight");
            }
            Ok(v)
        };
        let basis = wn("stft.forward_basis_buffer", 258 * 256)?;
        let mut convs = Vec::new();
        for (i, (cin, cout, stride)) in [(129, 128, 1), (128, 64, 2), (64, 64, 2), (64, 128, 1)]
            .into_iter()
            .enumerate()
        {
            let wt = wn(&format!("encoder.{i}.reparam_conv.weight"), cout * cin * 3)?;
            convs.push(Conv {
                w: Packed::from_rows(&wt, cout, cin * 3),
                b: wn(&format!("encoder.{i}.reparam_conv.bias"), cout)?,
                stride,
            });
        }
        let (bi, bh) = (
            wn("decoder.rnn.bias_ih", 4 * H)?,
            wn("decoder.rnn.bias_hh", 4 * H)?,
        );
        Ok(Vad {
            basis: Packed::from_rows(&basis, 258, 256),
            convs,
            w_ih: Packed::from_rows(&wn("decoder.rnn.weight_ih", 4 * H * H)?, 4 * H, H),
            w_hh: Packed::from_rows(&wn("decoder.rnn.weight_hh", 4 * H * H)?, 4 * H, H),
            b: bi.iter().zip(&bh).map(|(a, b)| a + b).collect(),
            out_w: wn("decoder.decoder.2.weight", H)?,
            out_b: wn("decoder.decoder.2.bias", 1)?[0],
        })
    }

    /// Speech probability of the next 512 samples.
    pub fn chunk(&self, st: &mut VadState, x: &[f32]) -> f32 {
        assert_eq!(x.len(), CHUNK);
        const N: usize = CTX + CHUNK;
        let mut a = [0.0f32; N + 64];
        a[..CTX].copy_from_slice(&st.ctx);
        for (dst, &v) in a[CTX..N].iter_mut().zip(x) {
            *dst = if v.is_finite() { v } else { 0.0 };
        }
        for i in 0..64 {
            a[N + i] = a[N - 2 - i];
        }
        st.ctx.copy_from_slice(&a[N - CTX..N]);

        let t = (a.len() - 256) / 128 + 1;
        let mut frames = [0.0f32; 4 * 256];
        for (i, f) in frames[..t * 256]
            .as_chunks_mut::<256>()
            .0
            .iter_mut()
            .enumerate()
        {
            f.copy_from_slice(&a[i * 128..i * 128 + 256]);
        }
        let mut spec = [0.0f32; 4 * 258];
        gemm_into(
            &frames[..t * 256],
            t,
            &self.basis,
            None,
            &mut spec[..t * 258],
        );
        let mut h = [0.0f32; 4 * 129];
        for (i, r) in spec[..t * 258].as_chunks::<258>().0.iter().enumerate() {
            let dst = &mut h[i * 129..(i + 1) * 129];
            for k in 0..129 {
                dst[k] = (r[k] * r[k] + r[129 + k] * r[129 + k]).sqrt();
            }
        }
        let mut col = [0.0f32; 4 * 129 * 3];
        let (mut n_frames, mut ch) = (t, 129);
        for c in &self.convs {
            let out_t = (n_frames - 1) / c.stride + 1;
            let col_len = out_t * ch * 3;
            im2col_k3_into(
                &h[..n_frames * ch],
                n_frames,
                ch,
                out_t,
                c.stride,
                &mut col[..col_len],
            );
            let out_len = out_t * c.w.n;
            gemm_into(&col[..col_len], out_t, &c.w, Some(&c.b), &mut h[..out_len]);
            for v in &mut h[..out_len] {
                *v = v.max(0.0);
            }
            (n_frames, ch) = (out_t, c.w.n);
        }
        let mut gi = [0.0f32; 4 * H];
        let mut gh = [0.0f32; 4 * H];
        gemm_into(&h[..H], 1, &self.w_ih, Some(&self.b), &mut gi);
        gemm_into(&st.h, 1, &self.w_hh, None, &mut gh);
        for j in 0..H {
            let g = |k: usize| gi[k * H + j] + gh[k * H + j];
            let (i, f, c, o) = (sigmoid(g(0)), sigmoid(g(1)), tanh(g(2)), sigmoid(g(3)));
            st.c[j] = f * st.c[j] + i * c;
            st.h[j] = o * tanh(st.c[j]);
        }
        let z: f32 =
            st.h.iter()
                .zip(&self.out_w)
                .map(|(h, w)| h.max(0.0) * w)
                .sum::<f32>()
                + self.out_b;
        sigmoid(z)
    }
}
