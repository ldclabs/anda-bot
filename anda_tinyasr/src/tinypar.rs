//! tinypar: ~790 KB int4-g64 multilingual paragraph & line-break model (`0` = space, `1` = `\n`, `2` = `\n\n`).

use std::collections::BTreeSet;

use crate::Word;
use crate::kernels::{self, Packed, f16_to_f32};

const NUM_BUCKETS: usize = 8192;
const EMB_DIM: usize = 64;
const LANG_EMB_DIM: usize = 16;
const N_SCALARS: usize = 15;
const IN_DIM: usize = EMB_DIM * 3 + N_SCALARS + LANG_EMB_DIM; // 223
const D_MODEL: usize = 160;
const N_HEADS: usize = 4;
const HEAD_DIM: usize = D_MODEL / N_HEADS; // 40
const FFN_DIM: usize = 320;
const N_LAYERS: usize = 4;
const MAX_POS: usize = 64;
pub(crate) const MIN_PARA_CHARS: usize = 300;
const MIN_BLOCK_SENTS: usize = 2;
const MIN_BLOCK_CHARS: usize = 180;
const BALANCED_TAU_PP: f32 = 0.50;

struct Layer {
    qkv_w: Packed,
    qkv_b: Vec<f32>,
    out_w: Packed,
    out_b: Vec<f32>,
    ff1_w: Packed,
    ff1_b: Vec<f32>,
    ff2_w: Packed,
    ff2_b: Vec<f32>,
    n1_w: Vec<f32>,
    n1_b: Vec<f32>,
    n2_w: Vec<f32>,
    n2_b: Vec<f32>,
}

pub(crate) struct TinyPar {
    lang_list: Vec<String>,
    pub(crate) tau_pp: f32,
    pub(crate) tau_nl: f32,
    emb_q4: Vec<u8>,
    emb_sc: Vec<f32>,
    lang_emb: Vec<f32>,
    in_w: Packed,
    in_b: Vec<f32>,
    in_nw: Vec<f32>,
    in_nb: Vec<f32>,
    pos_emb: Vec<f32>,
    layers: Vec<Layer>,
    h_nw: Vec<f32>,
    h_nb: Vec<f32>,
    h1_w: Packed,
    h1_b: Vec<f32>,
    h3_w: Packed,
    h3_b: Vec<f32>,
}

#[inline]
fn gelu_tanh(x: f32) -> f32 {
    0.5 * x * (1.0 + kernels::tanh(0.797_884_6 * (x + 0.044_715 * x * x * x)))
}

fn layer_norm(x: &[f32], w: &[f32], b: &[f32], out: &mut [f32]) {
    let d = x.len();
    let inv_d = 1.0 / d as f32;
    let mean: f32 = x.iter().sum::<f32>() * inv_d;
    let var: f32 = x
        .iter()
        .map(|&v| {
            let t = v - mean;
            t * t
        })
        .sum::<f32>()
        * inv_d;
    let inv_std = 1.0 / (var + 1e-5).sqrt();
    for i in 0..d {
        out[i] = (x[i] - mean) * inv_std * w[i] + b[i];
    }
}

fn find_json_str_array(s: &str, key: &str) -> Option<Vec<String>> {
    let needle = format!("\"{key}\":");
    let pos = s.find(&needle)? + needle.len();
    let rest = &s[pos..];
    let start = rest.find('[')? + 1;
    let end = rest[start..].find(']')?;
    let mut out = Vec::new();
    let mut cur = &rest[start..start + end];
    while let Some(q1) = cur.find('"') {
        let after = &cur[q1 + 1..];
        let q2 = after.find('"')?;
        out.push(String::from(&after[..q2]));
        cur = &after[q2 + 1..];
    }
    Some(out)
}

fn find_json_f32(s: &str, key: &str) -> Option<f32> {
    let needle = format!("\"{key}\":");
    let pos = s.find(&needle)? + needle.len();
    let rest = s[pos..].trim_start();
    let end = rest
        .find(|c: char| !matches!(c, '0'..='9' | '.' | '-' | '+' | 'e' | 'E'))
        .unwrap_or(rest.len());
    rest[..end].parse::<f32>().ok()
}

struct TensorSpec {
    name: String,
    is_q4: bool,
    numel: usize,
    n_packed: usize,
    n_scales: usize,
    n_bytes: usize,
}

fn find_json_usize(s: &str, key: &str) -> Option<usize> {
    let needle = format!("\"{key}\":");
    let pos = s.find(&needle)? + needle.len();
    let rest = s[pos..].trim_start();
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse::<usize>().ok()
}

fn find_json_str(s: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":");
    let pos = s.find(&needle)? + needle.len();
    let rest = s[pos..].trim_start();
    let after = rest.strip_prefix('"')?;
    let q2 = after.find('"')?;
    Some(String::from(&after[..q2]))
}

#[cold]
fn parse_tensors_header(hdr: &str) -> Option<Vec<TensorSpec>> {
    let pos = hdr.find("\"tensors\":")? + "\"tensors\":".len();
    let mut cur = &hdr[pos..];
    let mut out = Vec::new();
    while let Some(b1) = cur.find('{') {
        let after = &cur[b1 + 1..];
        let b2 = after.find('}')?;
        let obj = &after[..b2];
        let name = find_json_str(obj, "name")?;
        let dtype = find_json_str(obj, "dtype")?;
        let sp = obj.find("\"shape\":")? + "\"shape\":".len();
        let s1 = obj[sp..].find('[')? + 1;
        let s2 = obj[sp + s1..].find(']')?;
        let mut numel = 1usize;
        for part in obj[sp + s1..sp + s1 + s2].split(',') {
            let d = part.trim().parse::<usize>().ok()?;
            numel = numel.checked_mul(d)?;
        }
        let is_q4 = dtype == "q4g64";
        let n_packed = if is_q4 {
            find_json_usize(obj, "n_packed")?
        } else {
            0
        };
        let n_scales = if is_q4 {
            find_json_usize(obj, "n_scales")?
        } else {
            0
        };
        let n_bytes = if !is_q4 {
            find_json_usize(obj, "n_bytes")?
        } else {
            0
        };
        out.push(TensorSpec {
            name,
            is_q4,
            numel,
            n_packed,
            n_scales,
            n_bytes,
        });
        cur = &after[b2 + 1..];
    }
    Some(out)
}

impl TinyPar {
    #[cold]
    pub(crate) fn from_bytes(data: &[u8]) -> Result<TinyPar, &'static str> {
        if data.len() < 12 || &data[0..8] != b"TPAR4\0\0\0" {
            return Err("not a TPAR4 paragraph model");
        }
        let hlen = u32::from_le_bytes([data[8], data[9], data[10], data[11]]) as usize;
        if hlen > data.len() - 12 || hlen > 1024 * 1024 {
            return Err("truncated or oversized TPAR4 header");
        }
        let hdr =
            core::str::from_utf8(&data[12..12 + hlen]).map_err(|_| "invalid TPAR4 header utf8")?;
        let lang_list = find_json_str_array(hdr, "lang_list").ok_or("missing lang_list")?;
        if lang_list.is_empty() || lang_list.len() > 512 {
            return Err("invalid TPAR4 lang_list");
        }
        let tau_pp = find_json_f32(hdr, "tau_pp").unwrap_or(0.34);
        let tau_nl = find_json_f32(hdr, "tau_nl").unwrap_or(0.45);
        if !tau_pp.is_finite() || !tau_nl.is_finite() {
            return Err("non-finite TPAR4 thresholds");
        }
        let tau_pp = tau_pp.clamp(0.05, 0.95);
        let tau_nl = tau_nl.clamp(0.05, 0.95);
        let specs = parse_tensors_header(hdr).ok_or("invalid TPAR4 tensors header")?;
        if specs.is_empty() || specs.len() > 256 {
            return Err("invalid TPAR4 tensor count");
        }

        let mut off = 12 + hlen;
        let mut emb_q4: Option<Vec<u8>> = None;
        let mut emb_sc: Option<Vec<f32>> = None;
        let mut map: Vec<(String, Vec<f32>)> = Vec::with_capacity(specs.len());
        for sp in &specs {
            if sp.numel == 0 || sp.numel > 2_000_000 {
                return Err("invalid TPAR4 tensor numel");
            }
            if sp.name == "emb.weight" && sp.is_q4 && sp.numel == NUM_BUCKETS * EMB_DIM {
                let end = off
                    .checked_add(sp.n_packed)
                    .and_then(|x| x.checked_add(sp.n_scales))
                    .ok_or("TPAR4 offset overflow")?;
                if end > data.len()
                    || sp.n_packed != NUM_BUCKETS * 32
                    || sp.n_scales != NUM_BUCKETS * 2
                {
                    return Err("truncated TPAR4 emb tensor");
                }
                emb_q4 = Some(data[off..off + sp.n_packed].to_vec());
                let sc_bytes = &data[off + sp.n_packed..end];
                let mut sc = Vec::with_capacity(NUM_BUCKETS);
                for g in 0..NUM_BUCKETS {
                    let v = f16_to_f32(u16::from_le_bytes([sc_bytes[2 * g], sc_bytes[2 * g + 1]]));
                    if !v.is_finite() {
                        return Err("non-finite TPAR4 emb scale");
                    }
                    sc.push(v);
                }
                emb_sc = Some(sc);
                off = end;
                continue;
            }
            let mut vals = Vec::with_capacity(sp.numel);
            if sp.is_q4 {
                let end = off
                    .checked_add(sp.n_packed)
                    .and_then(|x| x.checked_add(sp.n_scales))
                    .ok_or("TPAR4 offset overflow")?;
                let need_groups = sp.numel.div_ceil(64);
                let need_packed = sp.numel.div_ceil(2);
                if end > data.len()
                    || sp.n_packed < need_packed
                    || !sp.n_scales.is_multiple_of(2)
                    || sp.n_scales / 2 < need_groups
                {
                    return Err("truncated TPAR4 q4 tensor");
                }
                let packed = &data[off..off + sp.n_packed];
                let sc_bytes = &data[off + sp.n_packed..end];
                off = end;
                let n_groups = sp.n_scales / 2;
                let mut scales = Vec::with_capacity(n_groups);
                for g in 0..n_groups {
                    let v = f16_to_f32(u16::from_le_bytes([sc_bytes[2 * g], sc_bytes[2 * g + 1]]));
                    if !v.is_finite() {
                        return Err("non-finite TPAR4 scale");
                    }
                    scales.push(v);
                }
                let mut idx = 0usize;
                for &byte in packed {
                    if idx >= sp.numel {
                        break;
                    }
                    let q0 = (byte & 0x0f) as i32 - 8;
                    vals.push(q0 as f32 * scales[idx / 64]);
                    idx += 1;
                    if idx >= sp.numel {
                        break;
                    }
                    let q1 = (byte >> 4) as i32 - 8;
                    vals.push(q1 as f32 * scales[idx / 64]);
                    idx += 1;
                }
            } else {
                let expect_bytes = sp.numel.checked_mul(2).ok_or("TPAR4 size overflow")?;
                let end = off.checked_add(sp.n_bytes).ok_or("TPAR4 offset overflow")?;
                if end > data.len() || sp.n_bytes != expect_bytes {
                    return Err("truncated TPAR4 f16 tensor");
                }
                let raw = &data[off..end];
                off = end;
                for i in 0..sp.numel {
                    let v = f16_to_f32(u16::from_le_bytes([raw[2 * i], raw[2 * i + 1]]));
                    if !v.is_finite() {
                        return Err("non-finite TPAR4 f16 weight");
                    }
                    vals.push(v);
                }
            }
            map.push((sp.name.clone(), vals));
        }

        let mut take = |name: &str, expect: usize| -> Result<Vec<f32>, &'static str> {
            let pos = map
                .iter()
                .position(|(k, _)| k == name)
                .ok_or("missing TPAR4 tensor")?;
            let (_, v) = map.swap_remove(pos);
            if v.len() != expect {
                return Err("unexpected TPAR4 tensor size");
            }
            Ok(v)
        };

        let emb_q4 = emb_q4.ok_or("missing TPAR4 emb.weight")?;
        let emb_sc = emb_sc.ok_or("missing TPAR4 emb.weight scales")?;
        let lang_emb = take("lang_emb.weight", lang_list.len() * LANG_EMB_DIM)?;
        let in_w = Packed::from_rows(
            &take("in_proj.0.weight", D_MODEL * IN_DIM)?,
            D_MODEL,
            IN_DIM,
        );
        let in_b = take("in_proj.0.bias", D_MODEL)?;
        let in_nw = take("in_proj.1.weight", D_MODEL)?;
        let in_nb = take("in_proj.1.bias", D_MODEL)?;
        let pos_emb = take("pos_emb.weight", MAX_POS * D_MODEL)?;

        let mut layers = Vec::with_capacity(N_LAYERS);
        for l in 0..N_LAYERS {
            let p = format!("encoder.layers.{l}");
            layers.push(Layer {
                qkv_w: Packed::from_rows(
                    &take(
                        &format!("{p}.self_attn.in_proj_weight"),
                        3 * D_MODEL * D_MODEL,
                    )?,
                    3 * D_MODEL,
                    D_MODEL,
                ),
                qkv_b: take(&format!("{p}.self_attn.in_proj_bias"), 3 * D_MODEL)?,
                out_w: Packed::from_rows(
                    &take(&format!("{p}.self_attn.out_proj.weight"), D_MODEL * D_MODEL)?,
                    D_MODEL,
                    D_MODEL,
                ),
                out_b: take(&format!("{p}.self_attn.out_proj.bias"), D_MODEL)?,
                ff1_w: Packed::from_rows(
                    &take(&format!("{p}.linear1.weight"), FFN_DIM * D_MODEL)?,
                    FFN_DIM,
                    D_MODEL,
                ),
                ff1_b: take(&format!("{p}.linear1.bias"), FFN_DIM)?,
                ff2_w: Packed::from_rows(
                    &take(&format!("{p}.linear2.weight"), D_MODEL * FFN_DIM)?,
                    D_MODEL,
                    FFN_DIM,
                ),
                ff2_b: take(&format!("{p}.linear2.bias"), D_MODEL)?,
                n1_w: take(&format!("{p}.norm1.weight"), D_MODEL)?,
                n1_b: take(&format!("{p}.norm1.bias"), D_MODEL)?,
                n2_w: take(&format!("{p}.norm2.weight"), D_MODEL)?,
                n2_b: take(&format!("{p}.norm2.bias"), D_MODEL)?,
            });
        }

        let h_nw = take("head.0.weight", 2 * D_MODEL)?;
        let h_nb = take("head.0.bias", 2 * D_MODEL)?;
        let h1_w = Packed::from_rows(
            &take("head.1.weight", D_MODEL * 2 * D_MODEL)?,
            D_MODEL,
            2 * D_MODEL,
        );
        let h1_b = take("head.1.bias", D_MODEL)?;
        let h3_w = Packed::from_rows(&take("head.3.weight", 3 * D_MODEL)?, 3, D_MODEL);
        let h3_b = take("head.3.bias", 3)?;

        Ok(TinyPar {
            lang_list,
            tau_pp,
            tau_nl,
            emb_q4,
            emb_sc,
            lang_emb,
            in_w,
            in_b,
            in_nw,
            in_nb,
            pos_emb,
            layers,
            h_nw,
            h_nb,
            h1_w,
            h1_b,
            h3_w,
            h3_b,
        })
    }

    pub(crate) fn lang_id(&self, code: &str) -> usize {
        let base = code.split(['-', '_']).next().unwrap_or("");
        self.lang_list
            .iter()
            .position(|c| c.eq_ignore_ascii_case(base))
            .unwrap_or(0)
    }

    pub(crate) fn predict_probs(
        &self,
        sents: &[&str],
        pauses: &[Option<f32>],
        lang_code: &str,
    ) -> Vec<[f32; 3]> {
        let n = sents.len();
        if n == 0 {
            return Vec::new();
        }
        let lid = self.lang_id(lang_code);
        let l_emb = &self.lang_emb[lid * LANG_EMB_DIM..(lid + 1) * LANG_EMB_DIM];

        let c_sets: Vec<BTreeSet<String>> = sents.iter().map(|s| lexical_set(s)).collect();
        let w_sets: Vec<BTreeSet<String>> = sents.iter().map(|s| word_set(s)).collect();

        let mut feats = vec![0.0f32; n * IN_DIM];

        for (i, &s) in sents.iter().enumerate() {
            let chars: Vec<char> = s.chars().collect();
            let head_s: String = chars.iter().take(24).collect();
            let body_s: String = chars.iter().take(220).collect();
            let tail_s: String = if chars.len() > 20 {
                chars[chars.len() - 20..].iter().collect()
            } else {
                String::from(s)
            };

            let feat = &mut feats[i * IN_DIM..(i + 1) * IN_DIM];
            self.embed_bag(&head_s, &mut feat[0..EMB_DIM]);
            self.embed_bag(&body_s, &mut feat[EMB_DIM..2 * EMB_DIM]);
            self.embed_bag(&tail_s, &mut feat[2 * EMB_DIM..3 * EMB_DIM]);

            let clen = chars.len() as f32;
            let wlen = s.split_whitespace().count() as f32;
            let last_ch = chars.last().copied().unwrap_or(' ');
            let first_ch = chars.first().copied().unwrap_or(' ');
            let sim_prev1 = if i > 0 {
                jaccard(&c_sets[i - 1], &c_sets[i])
            } else {
                0.0
            };
            let sim_prev2 = if i >= 2 {
                let mut u = c_sets[i - 1].clone();
                u.extend(c_sets[i - 2].iter().cloned());
                jaccard(&u, &c_sets[i])
            } else if i == 1 {
                sim_prev1
            } else {
                0.0
            };
            let sim_prev3 = if i > 0 {
                let mut u = BTreeSet::new();
                for cs in &c_sets[i.saturating_sub(3)..i] {
                    u.extend(cs.iter().cloned());
                }
                jaccard(&u, &c_sets[i])
            } else {
                0.0
            };
            let sim_next1 = if i + 1 < n {
                jaccard(&c_sets[i], &c_sets[i + 1])
            } else {
                0.0
            };
            let wsim_prev = if i > 0 {
                jaccard(&w_sets[i - 1], &w_sets[i])
            } else {
                0.0
            };

            let (pause_val, has_pause) = match pauses.get(i).copied().flatten() {
                Some(sec) if i > 0 => ((sec.clamp(0.0, 4.0)) / 4.0, 1.0),
                _ => (0.0, 0.0),
            };

            let sc = &mut feat[3 * EMB_DIM..3 * EMB_DIM + N_SCALARS];
            sc[0] = (1.0 + clen).ln() / 5.0;
            sc[1] = (1.0 + wlen).ln() / 4.0;
            sc[2] = if matches!(last_ch, '?' | '؟' | '？') {
                1.0
            } else {
                0.0
            };
            sc[3] = if matches!(last_ch, '!' | '！') {
                1.0
            } else {
                0.0
            };
            sc[4] = if last_ch == ':' { 1.0 } else { 0.0 };
            sc[5] = if s.ends_with("...") || s.ends_with('…') {
                1.0
            } else {
                0.0
            };
            sc[6] = if chars.iter().any(char::is_ascii_digit) {
                1.0
            } else {
                0.0
            };
            sc[7] = if matches!(first_ch, '"' | '\'' | '«' | '“' | '—' | '-') {
                1.0
            } else {
                0.0
            };
            sc[8] = sim_prev1;
            sc[9] = sim_prev2;
            sc[10] = sim_prev3;
            sc[11] = sim_next1;
            sc[12] = wsim_prev;
            sc[13] = pause_val;
            sc[14] = has_pause;

            feat[3 * EMB_DIM + N_SCALARS..IN_DIM].copy_from_slice(l_emb);
        }

        let mut lin_in = vec![0.0f32; n * D_MODEL];
        kernels::gemm_into(&feats, n, &self.in_w, Some(&self.in_b), &mut lin_in);
        let mut h = vec![0.0f32; n * D_MODEL];
        for i in 0..n {
            let dst = &mut h[i * D_MODEL..(i + 1) * D_MODEL];
            layer_norm(
                &lin_in[i * D_MODEL..(i + 1) * D_MODEL],
                &self.in_nw,
                &self.in_nb,
                dst,
            );
            let pos = i.min(MAX_POS - 1);
            let pe = &self.pos_emb[pos * D_MODEL..(pos + 1) * D_MODEL];
            for (d, &p) in dst.iter_mut().zip(pe) {
                *d = gelu_tanh(*d) + p;
            }
        }

        let mut norm_buf = vec![0.0f32; n * D_MODEL];
        let mut qkv = vec![0.0f32; n * 3 * D_MODEL];
        let mut attn_out = vec![0.0f32; n * D_MODEL];
        let mut proj_buf = vec![0.0f32; n * D_MODEL];
        let mut ff_mid = vec![0.0f32; n * FFN_DIM];
        let mut scores = vec![0.0f32; n];
        let inv_sqrt_hd = 1.0 / (HEAD_DIM as f32).sqrt();

        for layer in &self.layers {
            for i in 0..n {
                layer_norm(
                    &h[i * D_MODEL..(i + 1) * D_MODEL],
                    &layer.n1_w,
                    &layer.n1_b,
                    &mut norm_buf[i * D_MODEL..(i + 1) * D_MODEL],
                );
            }
            kernels::gemm_into(&norm_buf, n, &layer.qkv_w, Some(&layer.qkv_b), &mut qkv);

            attn_out.fill(0.0);
            for head in 0..N_HEADS {
                let ho = head * HEAD_DIM;
                for i in 0..n {
                    let qi = &qkv[i * 3 * D_MODEL + ho..i * 3 * D_MODEL + ho + HEAD_DIM];
                    let mut mx = f32::NEG_INFINITY;
                    for (j, sc_j) in scores.iter_mut().enumerate() {
                        let kj = &qkv[j * 3 * D_MODEL + D_MODEL + ho
                            ..j * 3 * D_MODEL + D_MODEL + ho + HEAD_DIM];
                        let dot: f32 = qi.iter().zip(kj).map(|(a, b)| a * b).sum();
                        let sc = dot * inv_sqrt_hd;
                        *sc_j = sc;
                        if sc > mx {
                            mx = sc;
                        }
                    }
                    let mut sum = 0.0f32;
                    for sc_j in &mut scores {
                        let w = kernels::exp(*sc_j - mx);
                        *sc_j = w;
                        sum += w;
                    }
                    let inv_sum = 1.0 / sum;
                    let dst = &mut attn_out[i * D_MODEL + ho..i * D_MODEL + ho + HEAD_DIM];
                    for (j, &sc_j) in scores.iter().enumerate() {
                        let w = sc_j * inv_sum;
                        let vj = &qkv[j * 3 * D_MODEL + 2 * D_MODEL + ho
                            ..j * 3 * D_MODEL + 2 * D_MODEL + ho + HEAD_DIM];
                        for (d, &v) in dst.iter_mut().zip(vj) {
                            *d += w * v;
                        }
                    }
                }
            }
            kernels::gemm_into(
                &attn_out,
                n,
                &layer.out_w,
                Some(&layer.out_b),
                &mut proj_buf,
            );
            for (hk, &pk) in h.iter_mut().zip(&proj_buf) {
                *hk += pk;
            }

            for i in 0..n {
                layer_norm(
                    &h[i * D_MODEL..(i + 1) * D_MODEL],
                    &layer.n2_w,
                    &layer.n2_b,
                    &mut norm_buf[i * D_MODEL..(i + 1) * D_MODEL],
                );
            }
            kernels::gemm_into(&norm_buf, n, &layer.ff1_w, Some(&layer.ff1_b), &mut ff_mid);
            kernels::map(&mut ff_mid, gelu_tanh);
            kernels::gemm_into(&ff_mid, n, &layer.ff2_w, Some(&layer.ff2_b), &mut proj_buf);
            for (hk, &pk) in h.iter_mut().zip(&proj_buf) {
                *hk += pk;
            }
        }

        let mut pairs_n = vec![0.0f32; n * 2 * D_MODEL];
        let mut pair_tmp = [0.0f32; 2 * D_MODEL];
        for i in 0..n {
            let prev = i.saturating_sub(1);
            pair_tmp[0..D_MODEL].copy_from_slice(&h[prev * D_MODEL..(prev + 1) * D_MODEL]);
            pair_tmp[D_MODEL..2 * D_MODEL].copy_from_slice(&h[i * D_MODEL..(i + 1) * D_MODEL]);
            layer_norm(
                &pair_tmp,
                &self.h_nw,
                &self.h_nb,
                &mut pairs_n[i * 2 * D_MODEL..(i + 1) * 2 * D_MODEL],
            );
        }
        let mut h1 = vec![0.0f32; n * D_MODEL];
        kernels::gemm_into(&pairs_n, n, &self.h1_w, Some(&self.h1_b), &mut h1);
        kernels::map(&mut h1, gelu_tanh);
        let mut logits = vec![0.0f32; n * 3];
        kernels::gemm_into(&h1, n, &self.h3_w, Some(&self.h3_b), &mut logits);

        let mut probs = Vec::with_capacity(n);
        for l in logits.as_chunks::<3>().0 {
            let mx = l[0].max(l[1]).max(l[2]);
            let e0 = kernels::exp(l[0] - mx);
            let e1 = kernels::exp(l[1] - mx);
            let e2 = kernels::exp(l[2] - mx);
            let inv = 1.0 / (e0 + e1 + e2);
            probs.push([e0 * inv, e1 * inv, e2 * inv]);
        }
        probs
    }

    #[inline]
    fn accum_emb_row(&self, bucket: usize, out: &mut [f32]) {
        let sc = self.emb_sc[bucket];
        let row = &self.emb_q4[bucket * 32..(bucket + 1) * 32];
        for (j, &byte) in row.iter().enumerate() {
            out[2 * j] += ((byte & 0x0f) as i32 - 8) as f32 * sc;
            out[2 * j + 1] += ((byte >> 4) as i32 - 8) as f32 * sc;
        }
    }

    fn embed_bag(&self, s: &str, out: &mut [f32]) {
        out.fill(0.0);
        let lower = s.trim().to_lowercase();
        let mut padded = String::with_capacity(lower.len() + 2);
        padded.push(' ');
        padded.push_str(&lower);
        padded.push(' ');
        let chars: Vec<char> = padded.chars().collect();
        let n = if chars.iter().any(|&c| is_cjk(c)) {
            2
        } else {
            3
        };
        let mut count = 0usize;
        if chars.len() < n {
            let b = fnv1a_32(padded.as_bytes()) as usize % NUM_BUCKETS;
            self.accum_emb_row(b, out);
            return;
        }
        let mut buf = String::with_capacity(16);
        for i in 0..=chars.len() - n {
            buf.clear();
            for &ch in &chars[i..i + n] {
                buf.push(ch);
            }
            let b = fnv1a_32(buf.as_bytes()) as usize % NUM_BUCKETS;
            self.accum_emb_row(b, out);
            count += 1;
        }
        if count > 0 {
            let inv = 1.0 / count as f32;
            for v in out.iter_mut() {
                *v *= inv;
            }
        }
    }
}

#[inline]
fn fnv1a_32(bytes: &[u8]) -> u32 {
    let mut h: u32 = 2_166_136_261;
    for &b in bytes {
        h ^= b as u32;
        h = h.wrapping_mul(16_777_619);
    }
    h
}

#[inline]
fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF)
}

fn lexical_set(s: &str) -> BTreeSet<String> {
    let lower = s.trim().to_lowercase();
    let chars: Vec<char> = lower.chars().take(220).collect();
    let n = if chars.iter().any(|&c| is_cjk(c)) {
        2
    } else {
        4
    };
    let mut set = BTreeSet::new();
    if chars.len() < n {
        if !lower.is_empty() {
            set.insert(lower);
        }
        return set;
    }
    for i in 0..=chars.len() - n {
        let mut gram = String::with_capacity(n * 3);
        for &ch in &chars[i..i + n] {
            gram.push(ch);
        }
        set.insert(gram);
    }
    set
}

fn word_set(s: &str) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    let mut cur = String::new();
    for c in s.to_lowercase().chars() {
        if c.is_alphanumeric() || c == '_' {
            cur.push(c);
        } else if !cur.is_empty() {
            if cur.chars().count() >= 3 {
                set.insert(core::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if cur.chars().count() >= 3 {
        set.insert(cur);
    }
    set
}

fn jaccard(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f32 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count();
    inter as f32 / (a.len() + b.len() - inter) as f32
}

fn split_into_sentences(ws: Vec<Word>) -> Vec<Vec<Word>> {
    let words: Vec<Word> = ws
        .into_iter()
        .filter(|w| w.text != "\n" && w.text != "\n\n")
        .collect();
    let mut out = Vec::new();
    let mut cur = Vec::new();
    for i in 0..words.len() {
        let ends = is_sent_end(&words[i].text);
        let next_lower = words
            .get(i + 1)
            .is_some_and(|nw| starts_lowercase(&nw.text));
        cur.push(words[i].clone());
        if ends && !next_lower {
            out.push(core::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[inline]
fn starts_lowercase(s: &str) -> bool {
    s.chars()
        .find(|c| c.is_alphabetic())
        .is_some_and(char::is_lowercase)
}

#[inline]
fn is_sent_end(s: &str) -> bool {
    let t = s.trim_end_matches(['"', '\'', '»', '”', ')', ']', '」', '』', '》', '）', '】']);
    if t.ends_with("...") || t.ends_with('…') {
        return false;
    }
    let Some(c) = t.chars().last() else {
        return false;
    };
    matches!(
        c,
        '.' | '!'
            | '?'
            | '。'
            | '？'
            | '！'
            | '؟'
            | '।'
            | '॥'
            | '។'
            | '៕'
            | '။'
            | '።'
            | '։'
            | '۔'
            | '།'
    )
}

fn join_words(ws: &[Word]) -> String {
    let mut out = String::new();
    for (i, w) in ws.iter().enumerate() {
        if w.text == "\n" || w.text == "\n\n" {
            continue;
        }
        if i > 0 && !w.join && !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&w.text);
    }
    out
}

#[inline]
fn sentence_pause(prev_end: Option<f32>, cur_start: f32) -> Option<f32> {
    let pe = prev_end?;
    if pe.is_finite() && cur_start.is_finite() {
        Some((cur_start - pe).max(0.0))
    } else {
        None
    }
}

pub(crate) struct ParaState {
    hist_sents: Vec<(String, Option<f32>)>,
    last_sent_end: Option<f32>,
    para_sents: usize,
    para_chars: usize,
    total_chars: usize,
    prev_ended: bool,
}

impl ParaState {
    pub(crate) fn new() -> ParaState {
        ParaState {
            hist_sents: Vec::new(),
            last_sent_end: None,
            para_sents: 0,
            para_chars: 0,
            total_chars: 0,
            prev_ended: true,
        }
    }

    pub(crate) fn format_piece(
        &mut self,
        para: &TinyPar,
        ws: Vec<Word>,
        lookahead_sents: &[(String, f32, f32)],
        lang_code: &str,
    ) -> Vec<Word> {
        let sent_pieces = split_into_sentences(ws);
        if sent_pieces.is_empty() {
            return Vec::new();
        }
        let sent_meta: Vec<(String, f32, f32)> = sent_pieces
            .iter()
            .map(|p| {
                let start = p[0].start;
                let end = p.last().map_or(start, |w| w.end);
                (join_words(p), start, end)
            })
            .collect();
        let tau_pp = para.tau_pp.max(BALANCED_TAU_PP);
        let mut out = Vec::new();

        for (si, sp) in sent_pieces.into_iter().enumerate() {
            let (sent_text, start, end) = sent_meta[si].clone();
            if sent_text.is_empty() {
                out.extend(sp);
                continue;
            }
            let ends_here = sp.last().is_some_and(|w| is_sent_end(&w.text));
            let sent_chars = sent_text.chars().count();
            self.total_chars += sent_chars;

            if self.hist_sents.is_empty() {
                self.hist_sents.push((sent_text, None));
                self.last_sent_end = Some(end);
                self.para_sents = 1;
                self.para_chars = sent_chars;
                self.prev_ended = ends_here;
                out.extend(sp);
                continue;
            }

            if !self.prev_ended || starts_lowercase(&sent_text) {
                if let Some((last, _)) = self.hist_sents.last_mut() {
                    if !sp[0].join && !last.is_empty() {
                        last.push(' ');
                    }
                    last.push_str(&sent_text);
                }
                self.last_sent_end = Some(end);
                self.para_chars += sent_chars;
                self.prev_ended = ends_here;
                out.extend(sp);
                continue;
            }

            let cur_pause = sentence_pause(self.last_sent_end, start);
            while self.hist_sents.len() >= 44 {
                self.hist_sents.remove(0);
            }
            let cur_idx = self.hist_sents.len();
            self.hist_sents.push((sent_text, cur_pause));
            self.last_sent_end = Some(end);
            self.prev_ended = ends_here;

            if self.total_chars < MIN_PARA_CHARS {
                self.para_sents += 1;
                self.para_chars += sent_chars;
                out.extend(sp);
                continue;
            }

            let mut s_refs: Vec<&str> = self.hist_sents.iter().map(|(s, _)| s.as_str()).collect();
            let mut p_refs: Vec<Option<f32>> = self.hist_sents.iter().map(|(_, p)| *p).collect();
            let mut prev_end = self.last_sent_end;
            for (nxt, ns, ne) in &sent_meta[si + 1..] {
                if !nxt.is_empty() && s_refs.len() < MAX_POS {
                    s_refs.push(nxt.as_str());
                    p_refs.push(sentence_pause(prev_end, *ns));
                    prev_end = Some(*ne);
                }
            }
            for (la, ls, le) in lookahead_sents {
                if !la.is_empty() && s_refs.len() < MAX_POS {
                    s_refs.push(la.as_str());
                    p_refs.push(sentence_pause(prev_end, *ls));
                    prev_end = Some(*le);
                }
            }

            let probs = para.predict_probs(&s_refs, &p_refs, lang_code);
            let [_, p1, p2] = probs[cur_idx];

            let mut brk = if p1 >= para.tau_nl && p1 >= p2 {
                1u8
            } else if p2 >= tau_pp {
                2u8
            } else {
                0u8
            };

            if brk == 2 && (self.para_sents < MIN_BLOCK_SENTS || self.para_chars < MIN_BLOCK_CHARS)
            {
                brk = 0;
            }
            if brk == 0 && self.para_sents >= 8 && p2 >= 0.22 {
                brk = 2;
            }

            if brk == 0 {
                self.para_sents += 1;
                self.para_chars += sent_chars;
                out.extend(sp);
            } else {
                self.para_sents = 1;
                self.para_chars = sent_chars;
                out.push(Word {
                    text: String::from(if brk == 2 { "\n\n" } else { "\n" }),
                    start,
                    end: start,
                    join: true,
                });
                for (wi, mut w) in sp.into_iter().enumerate() {
                    if wi == 0 {
                        w.join = true;
                    }
                    out.push(w);
                }
            }
        }
        out
    }

    pub(crate) fn reads_lookahead(&self, ws: &[Word]) -> bool {
        let (mut first, mut prev_ended, mut total) = (
            self.hist_sents.is_empty(),
            self.prev_ended,
            self.total_chars,
        );
        for sp in split_into_sentences(ws.to_vec()) {
            let text = join_words(&sp);
            if text.is_empty() {
                continue;
            }
            let ends_here = sp.last().is_some_and(|w| is_sent_end(&w.text));
            total += text.chars().count();
            let merged = !first && (!prev_ended || starts_lowercase(&text));
            first = false;
            prev_ended = ends_here;
            if merged || total < MIN_PARA_CHARS {
                continue;
            }
            return true;
        }
        false
    }

    pub(crate) fn split_sentences(ws: &[Word]) -> Vec<(String, f32, f32)> {
        split_into_sentences(ws.to_vec())
            .into_iter()
            .filter_map(|p| {
                let text = join_words(&p);
                if text.is_empty() {
                    return None;
                }
                let start = p[0].start;
                let end = p.last().map_or(start, |w| w.end);
                Some((text, start, end))
            })
            .collect()
    }

    pub(crate) fn split_texts(ws: &[Word]) -> Vec<String> {
        Self::split_sentences(ws)
            .into_iter()
            .map(|(s, _, _)| s)
            .collect()
    }
}

impl TinyPar {
    pub(crate) fn format_all(&self, pieces: Vec<Vec<Word>>, lang_code: &str) -> Vec<Word> {
        let all_words: Vec<Word> = pieces.into_iter().flatten().collect();
        let non_empty = split_into_sentences(all_words);
        let n = non_empty.len();
        if n == 0 {
            return Vec::new();
        }
        if n == 1 {
            return non_empty.into_iter().next().unwrap();
        }
        let sents: Vec<String> = non_empty.iter().map(|ws| join_words(ws)).collect();
        let total_chars: usize = sents.iter().map(|s| s.chars().count()).sum();
        if total_chars < MIN_PARA_CHARS {
            return non_empty.into_iter().flatten().collect();
        }
        let mut pauses: Vec<Option<f32>> = Vec::with_capacity(n);
        pauses.push(None);
        for i in 1..n {
            let prev_end = non_empty[i - 1].last().map(|w| w.end);
            let cur_start = non_empty[i][0].start;
            pauses.push(sentence_pause(prev_end, cur_start));
        }

        let mut all_probs: Vec<[f32; 3]> = vec![[1.0, 0.0, 0.0]; n];
        let mut start = 0usize;
        while start < n {
            let end = (start + 60).min(n);
            let s_refs: Vec<&str> = sents[start..end].iter().map(String::as_str).collect();
            let pr = self.predict_probs(&s_refs, &pauses[start..end], lang_code);
            let write_from = if start == 0 { 1 } else { 4.min(pr.len()) };
            all_probs[start + write_from..start + pr.len()].copy_from_slice(&pr[write_from..]);
            if end >= n {
                break;
            }
            start += 56;
        }

        let tau_pp = self.tau_pp.max(BALANCED_TAU_PP);
        let mut preds = vec![0u8; n];
        for i in 1..n {
            let [_, p1, p2] = all_probs[i];
            if p1 >= self.tau_nl && p1 >= p2 {
                preds[i] = 1;
            } else if p2 >= tau_pp {
                preds[i] = 2;
            }
        }
        let mut last_brk = 0usize;
        for i in 1..n {
            if preds[i] == 2 {
                let para_chars: usize = sents[last_brk..i].iter().map(|s| s.chars().count()).sum();
                if i - last_brk < MIN_BLOCK_SENTS || para_chars < MIN_BLOCK_CHARS {
                    preds[i] = 0;
                } else {
                    last_brk = i;
                }
            } else if preds[i] == 1 {
                last_brk = i;
            }
        }
        last_brk = 0;
        let mut i = 1usize;
        while i < n {
            if preds[i] != 0 {
                last_brk = i;
                i += 1;
                continue;
            }
            if i - last_brk >= 8 {
                let lo = last_brk + 3;
                let hi = i.min(n - 1);
                let mut best_j = lo;
                for j in lo..=hi {
                    if all_probs[j][2] > all_probs[best_j][2] {
                        best_j = j;
                    }
                }
                if all_probs[best_j][2] >= 0.22 {
                    preds[best_j] = 2;
                    last_brk = best_j;
                    i = best_j + 1;
                    continue;
                }
            }
            i += 1;
        }

        let mut out = Vec::new();
        for (idx, ws) in non_empty.into_iter().enumerate() {
            if idx > 0 && preds[idx] != 0 {
                let st = ws[0].start;
                out.push(Word {
                    text: String::from(if preds[idx] == 2 { "\n\n" } else { "\n" }),
                    start: st,
                    end: st,
                    join: true,
                });
                for (wi, mut w) in ws.into_iter().enumerate() {
                    if wi == 0 {
                        w.join = true;
                    }
                    out.push(w);
                }
            } else {
                out.extend(ws);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tpar4_rejects_corrupt_files() {
        assert!(TinyPar::from_bytes(&[]).is_err());
        assert!(TinyPar::from_bytes(b"TPAR4\0\0\0").is_err());
        let mut bad_hdr = b"TPAR4\0\0\0\xff\xff\xff\xff".to_vec();
        assert!(TinyPar::from_bytes(&bad_hdr).is_err());
        let js = br#"{"lang_list":[],"tensors":[]}"#;
        bad_hdr = b"TPAR4\0\0\0".to_vec();
        bad_hdr.extend_from_slice(&(js.len() as u32).to_le_bytes());
        bad_hdr.extend_from_slice(js);
        assert!(TinyPar::from_bytes(&bad_hdr).is_err());
        let js2 = br#"{"lang_list":["unk"],"tensors":[{"name":"x","dtype":"q4g64","shape":[64,64],"n_packed":2048,"n_scales":0}]}"#;
        let mut bad_sc = b"TPAR4\0\0\0".to_vec();
        bad_sc.extend_from_slice(&(js2.len() as u32).to_le_bytes());
        bad_sc.extend_from_slice(js2);
        bad_sc.resize(bad_sc.len() + 2048, 0);
        assert!(TinyPar::from_bytes(&bad_sc).is_err());
    }

    #[test]
    fn sentence_splitting_respects_ellipsis_and_abbreviations() {
        let mk = |s: &str| -> Vec<Word> {
            s.split_whitespace()
                .map(|w| Word {
                    text: String::from(w),
                    start: 0.0,
                    end: 0.1,
                    join: false,
                })
                .collect()
        };
        assert!(!is_sent_end("ну..."));
        assert!(!is_sent_end("ну…"));
        let s = split_into_sentences(mk(
            "Мы используем т.е. обычную модель. Затем переходим дальше.",
        ));
        assert_eq!(s.len(), 2);
    }

    #[test]
    fn cjk_closing_quotes_and_sentence_pause() {
        for s in [
            "好的。」",
            "真的吗？』",
            "见上文。）",
            "确认！】",
            "标题。》",
        ] {
            assert!(is_sent_end(s), "expected sentence end for {s}");
        }
        assert_eq!(sentence_pause(None, 1.0), None);
        assert_eq!(sentence_pause(Some(1.0), 2.5), Some(1.5));
        assert_eq!(sentence_pause(Some(2.5), 2.0), Some(0.0));
        assert_eq!(sentence_pause(Some(f32::NAN), 2.0), None);
    }
}
