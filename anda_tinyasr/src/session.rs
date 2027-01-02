//! Live streaming speech recognition session.
//!
//! Combines a low-latency causal streaming pass (`Stream`) for immediate partial tail words with an incremental
//! fbank-cached full-context second pass over the open sentence, Silero VAD speech gating, and end-of-turn (`eou_head`)
//! detection that shares its encoder output and greedy decode with sentence finalization.

use crate::context::ContextGraph;
use crate::fbank::{BINS, Fbank};
use crate::kernels::sanitize_pcm;
use crate::model::Token;
use crate::pool::give;
use crate::text::{
    W, balance_quotes, cap, end_mark, heard_until, is_end, norm, show_quotes, since, spans,
    trim_trail, units, words,
};
use crate::vad::{CHUNK, VadState};
use crate::{Event, Models, Options, Word};

pub(crate) const SR: i64 = 16000;
/// 40 ms frames (`640` samples = `4` 10 ms fbank frames): the unit of all cuts and VAD flags.
pub(crate) const FR: i64 = 640;
const FB_PER_FR: usize = 4;
const FB_STRIDE: usize = FB_PER_FR * BINS;
/// Left context of forced mid-sentence cuts (4 s).
const CTX: i64 = 4 * SR;
/// Frames of quiet that count as a pause (0.32 s).
const PAUSE: i64 = 8;
/// Silence the end-of-turn head is asked after (0.24 s).
pub(crate) const PAD: i64 = 6;
/// Periodic re-decode interval (0.32 s).
const REFRESH: i64 = 5120;
/// Speech onset guard (0.2 s).
const ONSET: usize = 5;
/// Speech frames behind words preserved when a subsequent re-decode returns empty (0.4 s).
const HEARD: usize = 10;
/// Audio required after a sentence end inside a re-decode before freezing it (s).
const SURE: f64 = 1.5;
/// Timing skew allowed for the first word after a committed sentence (s).
const CUT_SKEW: f64 = 0.25;
/// Re-decoded length that forces a cut at the longest pause (20 s).
pub(crate) const CAP: i64 = 20 * SR;
/// Trailing silence appended to a full pass (0.8 s = 20 frames).
pub(crate) const TAIL: usize = 12800;
/// Minimum leading silence frames (0.32 s) before the first voiced frame of a full pass.
const LEAD_MIN: usize = 8;

static ZERO_FRAME_PCM: [f32; FR as usize] = [0.0; FR as usize];

fn silent_past_bound(dec_len: i64, words: usize) -> bool {
    dec_len > CAP && words == 0
}

struct EouCache {
    pos: i64,
    map: Vec<i64>,
    ep: Vec<f32>,
    te: usize,
    greedy_toks: Vec<Token>,
}

impl Drop for EouCache {
    fn drop(&mut self) {
        let ep = core::mem::take(&mut self.ep);
        give(ep);
    }
}

pub struct Session<'m> {
    m: &'m Models,
    opt: Options,
    t_start: std::time::Instant,
    lang: usize,
    stream: crate::model::Stream<'m>,
    stoks: Vec<Token>,
    pending: Vec<f32>,
    aud: Vec<f32>,
    fbank_cache: Vec<f32>, // `4 * BINS` per 40 ms frame in `aud`
    fbank_valid: Vec<bool>,
    vf: Vec<bool>,
    last_end: f64,
    aud0: i64,
    pos: i64,
    open0: i64,
    open: Vec<W>,
    sure: Vec<W>,
    heard: usize,
    full_at: i64,
    full_dirty: bool,
    quiet: i64,
    vbuf: Vec<f32>,
    vst: VadState,
    v_on: bool,
    spoke: bool,
    eou: bool,
    eou_cache: Option<EouCache>,
    turn0: i64,
    gap: f64,
    ctx_len: i64,
    ended: bool,
    ntok: usize,
    dec_len: i64,
    last_shown: String,
    finished: bool,
    ev: Vec<Event>,
    unfinished: bool,
    display_dirty: bool,
    skip_stream: bool,
    slow_redecodes: u8,
    slow_stream: u8,
    stream_secs: f64,
    stream_aud: i64,
    open_ends: Vec<(f64, String)>,
    prev_ends: Vec<(f64, String)>,
    last_frozen: Vec<(f64, String)>,
    committed: Vec<Vec<Word>>,
    ctx_graph: Option<ContextGraph>,
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        self.eou_cache = None;
        crate::pool::clear();
    }
}

impl<'m> Session<'m> {
    pub fn new(m: &'m Models, lang: &str, opt: Options) -> Result<Session<'m>, String> {
        let lang = m.one_lang(lang)?;
        Ok(Session {
            m,
            t_start: std::time::Instant::now(),
            opt,
            lang,
            stream: m.asr.stream(lang),
            stoks: Vec::new(),
            pending: Vec::new(),
            aud: Vec::new(),
            fbank_cache: Vec::new(),
            fbank_valid: Vec::new(),
            vf: Vec::new(),
            last_end: 0.0,
            aud0: 0,
            pos: 0,
            open0: 0,
            open: Vec::new(),
            sure: Vec::new(),
            heard: 0,
            full_at: 0,
            full_dirty: false,
            quiet: 0,
            vbuf: Vec::new(),
            vst: VadState::new(),
            v_on: false,
            spoke: false,
            eou: false,
            eou_cache: None,
            turn0: 0,
            gap: 0.0,
            ctx_len: 0,
            ended: true,
            ntok: 0,
            dec_len: 0,
            last_shown: String::new(),
            finished: false,
            ev: Vec::new(),
            unfinished: false,
            display_dirty: false,
            skip_stream: false,
            slow_redecodes: 0,
            slow_stream: 0,
            stream_secs: 0.0,
            stream_aud: 0,
            open_ends: Vec::new(),
            prev_ends: Vec::new(),
            last_frozen: Vec::new(),
            committed: Vec::new(),
            ctx_graph: None,
        })
    }

    /// Bias recognition toward rare / OOV words extracted from prioritized raw text sources `(text, weight)`.
    pub fn set_context(&mut self, sources: &[(&str, f32)], score: f32) {
        self.eou_cache = None;
        if sources.is_empty()
            || sources
                .iter()
                .all(|(s, w)| s.trim().is_empty() || *w <= 0.0)
        {
            self.ctx_graph = None;
            return;
        }
        self.ctx_graph = self.m.asr.build_context(self.lang, sources, score);
    }

    /// Bias recognition toward explicit hotword phrases.
    pub fn set_context_phrases(&mut self, phrases: &[&str], score: f32) {
        self.eou_cache = None;
        if phrases.is_empty() || phrases.iter().all(|p| p.trim().is_empty()) {
            self.ctx_graph = None;
            return;
        }
        self.ctx_graph = self.m.asr.build_context_phrases(self.lang, phrases, score);
    }

    /// Bias recognition toward both explicit hotword `phrases` and prioritized prompt `sources` simultaneously.
    pub fn set_context_with_phrases(
        &mut self,
        phrases: &[&str],
        sources: &[(&str, f32)],
        score: f32,
    ) {
        self.eou_cache = None;
        let has_phrases = phrases.iter().any(|p| !p.trim().is_empty());
        let has_sources = sources
            .iter()
            .any(|(s, w)| !s.trim().is_empty() && *w > 0.0);
        if !has_phrases && !has_sources {
            self.ctx_graph = None;
            return;
        }
        self.ctx_graph = self
            .m
            .asr
            .build_context_combined(self.lang, phrases, sources, score);
    }

    /// The session's language code.
    pub fn lang(&self) -> &str {
        self.m.code(self.lang)
    }

    /// Feed 16 kHz audio (any length); returns emitted events.
    pub fn push(&mut self, x: &[f32]) -> Vec<Event> {
        let m = self.m;
        m.with_threads(|| self.push_here(x))
    }

    fn push_here(&mut self, x: &[f32]) -> Vec<Event> {
        if self.finished {
            return Vec::new();
        }
        let clean = sanitize_pcm(x);
        self.pending.extend_from_slice(&clean);
        let n = self.pending.len() / FR as usize * FR as usize;
        let frames: Vec<f32> = self.pending.drain(..n).collect();
        for f in frames.as_chunks::<{ FR as usize }>().0 {
            self.frame(f);
        }
        core::mem::take(&mut self.ev)
    }

    /// End of audio: everything is frozen and temporary thread-local buffers are released.
    #[cold]
    pub fn finish(&mut self) -> Vec<Event> {
        let m = self.m;
        let ev = m.with_threads(|| self.finish_here());
        crate::pool::clear();
        ev
    }

    fn finish_here(&mut self) -> Vec<Event> {
        if self.finished {
            return Vec::new();
        }
        if !self.pending.is_empty() {
            let rest = core::mem::take(&mut self.pending);
            self.frame(&rest);
        }
        self.finished = true;
        self.eou_cache = None;
        self.redecode(true);
        self.close_last();
        self.commit(true);
        self.stoks.clear();
        self.display();
        if let Some(ref para) = self.m.para {
            let pieces = core::mem::take(&mut self.committed);
            let total_chars: usize = pieces
                .iter()
                .map(|ws| {
                    crate::tinypar::ParaState::split_texts(ws)
                        .iter()
                        .map(|s| s.chars().count())
                        .sum::<usize>()
                })
                .sum();
            if pieces.len() >= 2 && total_chars >= crate::tinypar::MIN_PARA_CHARS {
                let formatted = para.format_all(pieces, self.m.code(self.lang));
                self.ev.push(Event::Replace(formatted));
            }
        }
        core::mem::take(&mut self.ev)
    }

    fn now(&self) -> Option<f64> {
        if let Some(c) = &self.opt.clock {
            return Some(c());
        }
        Some(self.t_start.elapsed().as_secs_f64())
    }

    fn out(&self, ws: &[W], texts: impl Iterator<Item = String>, from: f64) -> Vec<Word> {
        let f0 = self.aud0 / FR;
        let mut ws: Vec<W> = ws
            .iter()
            .zip(texts)
            .map(|(w, text)| W {
                w: text,
                ..w.clone()
            })
            .collect();
        ws = units(ws, self.m.asr.langs[self.lang].units);
        let sp = spans(&ws, from, |f| {
            usize::try_from(f - f0)
                .ok()
                .and_then(|i| self.vf.get(i).copied())
        });
        ws.into_iter()
            .zip(sp)
            .map(|(w, (start, end))| Word {
                text: show_quotes(w.w, &self.m.asr.langs[self.lang]),
                start,
                end,
                join: w.join,
            })
            .collect()
    }

    fn stream_words(&self) -> Vec<W> {
        words(&self.m.asr.pieces, &self.stoks, 0.0)
    }

    #[allow(clippy::type_complexity)]
    fn frames_with_fbank(&self, a: i64, b: i64) -> (&[f32], &[bool], &[f32], &[bool]) {
        let f0 = self.aud0 / FR;
        let (na, nv, nf) = (
            self.aud.len() / FR as usize,
            self.vf.len(),
            self.fbank_valid.len(),
        );
        let (i, j) = ((a - f0) as usize, ((b - f0) as usize).min(na));
        (
            &self.aud[i * FR as usize..j * FR as usize],
            &self.vf[i.min(nv)..j.min(nv)],
            &self.fbank_cache[i.min(nf) * FB_STRIDE..j.min(nf) * FB_STRIDE],
            &self.fbank_valid[i.min(nf)..j.min(nf)],
        )
    }

    fn audio(&self, a: i64, b: i64) -> &[f32] {
        let lo = (a - self.aud0).clamp(0, self.aud.len() as i64) as usize;
        let hi = (b - self.aud0).clamp(lo as i64, self.aud.len() as i64) as usize;
        &self.aud[lo..hi]
    }

    fn push_frame_fbank(&mut self, f: &[f32; FR as usize]) {
        self.aud.extend_from_slice(f);
        self.fbank_cache
            .resize(self.fbank_cache.len() + FB_STRIDE, 0.0);
        self.fbank_valid.push(false);
        let n = self.aud.len() / FR as usize;
        if n >= 3 {
            let k = n - 2;
            if !self.fbank_valid[k] {
                let fr = FR as usize;
                let three = &self.aud[(k - 1) * fr..(k + 2) * fr];
                let dst = &mut self.fbank_cache[k * FB_STRIDE..(k + 1) * FB_STRIDE];
                for sub in 0..FB_PER_FR {
                    self.m.asr.fbank.frame(
                        three,
                        0,
                        4 + sub,
                        &mut dst[sub * BINS..(sub + 1) * BINS],
                    );
                }
                self.fbank_valid[k] = true;
            }
        }
    }

    fn trim(&mut self) {
        let keep = (self.open0 - CTX).max(0);
        let k = ((keep - self.aud0) / FR).max(0) as usize;
        let k = k.min(self.aud.len() / FR as usize);
        if k > 0 {
            self.aud.drain(..k * FR as usize);
            self.fbank_cache
                .drain(..k.min(self.fbank_valid.len()) * FB_STRIDE);
            self.fbank_valid.drain(..k.min(self.fbank_valid.len()));
            self.vf.drain(..k.min(self.vf.len()));
            self.aud0 += k as i64 * FR;
        }
        let first = |t: &Token| t.frame as i64 * FR >= keep;
        let word = |t: &Token| {
            self.m
                .asr
                .pieces
                .get(t.id as usize)
                .is_some_and(|p| p.starts_with('▁'))
        };
        if let Some(i) = self.stoks.iter().position(first) {
            let j = (1..=i).rev().find(|&j| word(&self.stoks[j])).unwrap_or(i);
            if j > 0 {
                self.stoks.drain(..j);
                self.ntok = self.ntok.saturating_sub(j);
            }
        } else if !self.stoks.is_empty() && keep > 0 {
            self.stoks.clear();
            self.ntok = 0;
        }
    }

    fn cap_first(&self, ws: &[W]) -> Vec<Word> {
        self.out(
            ws,
            ws.iter().enumerate().map(|(i, w)| {
                if i == 0 && self.ended {
                    cap(&w.w)
                } else {
                    w.w.clone()
                }
            }),
            self.last_end,
        )
    }

    #[cold]
    fn display(&mut self) {
        self.display_dirty = false;
        let o0 = self.open0 as f64 / SR as f64;
        let after = self.open.last().map_or(o0, |w| w.te + 0.04);
        let mut tw: Vec<W> = since(self.stream_words(), after.max(o0));
        let (lw_te, last): (Option<f64>, Vec<String>) = if let Some(lw) = self.open.last() {
            (
                Some(lw.te),
                self.open[self.open.len().saturating_sub(3)..]
                    .iter()
                    .map(|w| norm(&w.w))
                    .collect(),
            )
        } else if let Some((te, _)) = self.last_frozen.last() {
            (
                Some(*te),
                self.last_frozen.iter().map(|(_, w)| w.clone()).collect(),
            )
        } else {
            (None, Vec::new())
        };
        if let Some(lw_te) = lw_te {
            let (mut k, mut j) = (0, 0);
            while k < tw.len() && tw[k].t < lw_te + 0.8 {
                let nt = norm(&tw[k].w);
                let Some(i) = last[j.min(last.len())..].iter().position(|w| {
                    *w == nt
                        || (!w.is_empty()
                            && nt.chars().count() >= 2
                            && (w.starts_with(&nt) || nt.starts_with(w.as_str())))
                }) else {
                    break;
                };
                j += i + 1;
                k += 1;
            }
            tw.drain(..k);
        }
        let mut open = self.cap_first(&self.open);
        let from = open.last().map_or(self.last_end, |w| w.end as f64);
        let mut tail: Vec<Word> = self.out(&tw, tw.iter().map(|w| w.w.clone()), from);
        if self.open.is_empty()
            && self.ended
            && let Some(w) = tail
                .iter_mut()
                .find(|w| w.text.chars().any(|c| c.is_alphanumeric()))
        {
            w.text = cap(&w.text);
        }
        let lang = &self.m.asr.langs[self.lang];
        if let Some(w) = if tail.is_empty() {
            open.last_mut()
        } else {
            tail.last_mut()
        }
        .filter(|w| self.unfinished && open_end(&w.text, lang))
        {
            w.text = close(&w.text, false, lang);
        }
        let mut key = String::new();
        for w in open
            .iter()
            .chain(
                [Word {
                    text: "\0".into(),
                    start: 0.0,
                    end: 0.0,
                    join: false,
                }]
                .iter(),
            )
            .chain(&tail)
        {
            key.push_str(&w.text);
            key.push(' ');
        }
        if key != self.last_shown {
            self.last_shown = key;
            self.ev.push(Event::Partial { open, tail });
        }
    }

    fn redecode(&mut self, final_pass: bool) {
        let a = self.aud0.max(self.open0 - self.ctx_len) / FR;
        let b = self.pos / FR;
        if b * FR - self.open0 < SR / 5 {
            return;
        }
        let (feats, n_fb, map) = {
            let (fr, v, fb_data, fb_valid) = self.frames_with_fbank(a, b);
            compress_fbank(&self.m.asr.fbank, fr, v, a, fb_data, fb_valid, true)
        };
        self.dec_len = map.len() as i64 * FR;
        if map.is_empty() {
            give(feats);
            return;
        }
        let t0 = self.now();
        let beam = if self.opt.low_cpu && !final_pass {
            1
        } else {
            self.opt.beam
        };
        let tk = match self.m.asr.encode_feats(&feats, n_fb, self.lang) {
            Some((enc, te)) => {
                let toks =
                    self.m
                        .asr
                        .search(&enc, te, self.lang, beam, true, self.ctx_graph.as_ref());
                give(enc);
                toks
            }
            None => Vec::new(),
        };
        give(feats);
        let audio_len = map.len() * FR as usize + TAIL;
        let secs = match (t0, self.now()) {
            (Some(t_a), Some(t_b)) => t_b - t_a,
            _ => audio_len as f64 / SR as f64 * self.opt.decode_rtf as f64,
        };
        if !self.skip_stream && audio_len >= SR as usize {
            let rtf = secs / (audio_len as f64 / SR as f64);
            if rtf > 0.45 {
                self.slow_redecodes = self.slow_redecodes.saturating_add(1);
                if self.slow_redecodes >= 2 {
                    self.skip_stream = true;
                    self.stoks.clear();
                    self.display_dirty = true;
                }
            } else {
                self.slow_redecodes = 0;
            }
        }
        let mult = if self.skip_stream {
            1.5
        } else if self.opt.low_cpu {
            3.0
        } else {
            2.0
        };
        self.gap = mult * secs * SR as f64;
        self.apply_redecode_tokens(&tk, &map, a, b, None);
    }

    fn redecode_from_eou_cache(&mut self, mut cached: EouCache) {
        let a = self.open0 / FR;
        let b = cached.pos / FR;
        self.dec_len = cached.map.len() as i64 * FR;
        if cached.map.is_empty() {
            return;
        }
        let greedy = core::mem::take(&mut cached.greedy_toks);
        let tk = self.m.asr.search_ep_with_greedy(
            &cached.ep,
            cached.te,
            self.lang,
            self.opt.beam,
            true,
            self.ctx_graph.as_ref(),
            Some(greedy),
        );
        let heard_stop = Some(cached.pos as f64 / SR as f64);
        self.apply_redecode_tokens(&tk, &cached.map, a, b, heard_stop);
    }

    fn apply_redecode_tokens(
        &mut self,
        tk: &[Token],
        map: &[i64],
        a: i64,
        b: i64,
        heard_stop: Option<f64>,
    ) {
        let tk: Vec<Token> = tk
            .iter()
            .map(|t| Token {
                frame: map[(t.frame as usize).min(map.len() - 1)] as u32,
                ..*t
            })
            .collect();
        let all = words(&self.m.asr.pieces, &tk, 0.0);
        let prev = core::mem::take(&mut self.open);
        let o0 = self.open0 as f64 / SR as f64 - 0.02;
        let mut open = Vec::new();
        for w in all {
            if keep_open_word(&w, o0, &self.last_frozen) {
                open.push(w);
            } else {
                open.extend(since(vec![w], o0));
            }
        }
        if let (Some(t), Some(w)) = (heard_stop, open.last_mut()) {
            heard_until(w, t);
        }
        let wrote = !open.is_empty();
        let near = |w: &W, l: &[W]| {
            l.iter()
                .any(|o| (o.te - w.te).abs() < 0.5 && norm(&o.w) == norm(&w.w))
        };
        if open.len() < prev.len() {
            let t1 = open.first().map_or(f64::INFINITY, |w| w.t - 0.1);
            let mut keep: Vec<W> = prev
                .iter()
                .filter(|w| {
                    w.te < t1 && (near(w, &self.sure) || (open.is_empty() && self.heard >= HEARD))
                })
                .cloned()
                .collect();
            keep.extend(open);
            open = keep;
        }
        if wrote {
            let (_, v, _, _) = self.frames_with_fbank(a, b);
            self.heard = v.iter().filter(|v| **v).count();
        }
        self.sure = open.iter().filter(|w| near(w, &prev)).cloned().collect();
        let ends = open
            .iter()
            .filter(|w| is_end(&w.w, &self.m.asr.langs[self.lang]))
            .map(|w| (w.te, norm(&w.w)))
            .collect();
        self.prev_ends = core::mem::replace(&mut self.open_ends, ends);
        self.open = open;
        self.full_at = b * FR;
        self.full_dirty = false;
        self.ntok = self.stoks.len();
        self.display_dirty = true;
        self.commit(false);
    }

    fn run_eou_check(&mut self, eou_win: i64) -> Option<f32> {
        // When `ctx_len == 0` and the open utterance fits in the window, compress `[open0..pos)` without `TAIL`
        // (matching `file.rs`) so the projected encoder output + greedy tokens can finalize the sentence at EOU!
        if self.ctx_len == 0 && self.open0 >= self.aud0 && self.pos - self.open0 <= eou_win {
            let a = self.open0 / FR;
            let b = self.pos / FR;
            let (feats, n_fb, map) = {
                let (fr, v, fb_data, fb_valid) = self.frames_with_fbank(a, b);
                compress_fbank(&self.m.asr.fbank, fr, v, a, fb_data, fb_valid, false)
            };
            let encoded = self.m.asr.encode_feats(&feats, n_fb, self.lang);
            give(feats);
            if let Some((enc, te)) = encoded {
                let (greedy_toks, p, ep) =
                    self.m
                        .asr
                        .head_on_with_ctx_ep(&enc, te, self.lang, self.ctx_graph.as_ref());
                give(enc);
                if p.is_some_and(|prob| prob > 0.5) {
                    self.eou_cache = Some(EouCache {
                        pos: self.pos,
                        map,
                        ep,
                        te,
                        greedy_toks,
                    });
                } else {
                    give(ep);
                }
                return p;
            }
            return None;
        }
        let from = self.aud0.max(self.turn0).max(self.pos - eou_win);
        self.m.eou(self.audio(from, self.pos), self.lang)
    }

    fn freeze(&mut self, n: usize, cut: i64, ctx: i64) {
        if n == 0 {
            return;
        }
        let mut ws = self.open[..n].to_vec();
        if self.ended {
            ws[0].w = cap(&ws[0].w);
        }
        let ws = balance_quotes(ws);
        let words = self.out(&ws, ws.iter().map(|w| w.w.clone()), self.last_end);
        if let Some(w) = words.last() {
            self.last_end = w.end as f64;
        }
        if self.m.para.is_some() {
            self.committed.push(words.clone());
        }
        self.ev.push(Event::Commit(words));
        self.ended = is_end(&self.open[n - 1].w, &self.m.asr.langs[self.lang]);
        let start = n.saturating_sub(3);
        self.last_frozen = self.open[start..n]
            .iter()
            .map(|w| (w.te, norm(&w.w)))
            .collect();
        let b = (cut as f64 / FR as f64).round() as i64 * FR;
        self.open.drain(..n);
        self.open0 = b;
        self.ctx_len = ctx;
        if self.ended || ctx == 0 {
            self.turn0 = self.turn0.max(b);
        }
        self.display_dirty = true;
        self.trim();
    }

    fn commit(&mut self, all: bool) {
        let ws = &self.open;
        let words = ws.len();
        if all {
            self.freeze(ws.len(), self.pos, 0);
            return;
        }
        let at = |j: usize| ((ws[j].te + ws[j + 1].t) / 2.0 * SR as f64).round() as i64;
        if let Some(j) = sentence_cut(
            ws,
            &self.prev_ends,
            self.full_at as f64 / SR as f64,
            self.dec_len > CAP,
            &self.m.asr.langs[self.lang],
        ) {
            let cut = at(j);
            self.freeze(j + 1, cut, SR);
            return;
        }
        if self.dec_len > CAP
            && ws.len() > 1
            && let Some(j) = longest_pause(ws)
        {
            let cut = at(j);
            self.freeze(j + 1, cut, CTX);
        }
        let silent = silent_past_bound(self.dec_len, words);
        if silent {
            self.open0 = self.pos - FR;
            self.ctx_len = 0;
            self.turn0 = self.turn0.max(self.open0);
            self.display_dirty = true;
            self.trim();
        }
    }

    fn end_sentence(&mut self) {
        let p0 = self.pos - self.quiet * FR;
        if let Some(cached) = self.eou_cache.take() {
            self.redecode_from_eou_cache(cached);
        } else if self.full_dirty || self.full_at < self.pos - FR {
            self.redecode(true);
        }
        let o0 = self.open0 as f64 / SR as f64;
        let after = self.open.last().map_or(o0, |w| w.te + 0.04);
        let lim = p0 as f64 / SR as f64 + 0.5;
        let mut extra: Vec<W> = since(self.stream_words(), after.max(o0));
        extra.retain(|w| w.t < lim);
        self.open.extend(extra);
        self.spoke = false;
        self.unfinished = false;
        self.display_dirty = true;
        self.turn0 = self.pos;
        let Some(last) = self.open.last_mut() else {
            self.open0 = self.pos - FR;
            self.ctx_len = 0;
            self.trim();
            return;
        };
        if !is_end(&last.w, &self.m.asr.langs[self.lang]) {
            let trimmed = trim_trail(&last.w, &self.m.asr.langs[self.lang]);
            let mark = end_mark(&self.m.asr.langs[self.lang]);
            let mut s = String::with_capacity(trimmed.len() + mark.len_utf8());
            s.push_str(trimmed);
            s.push(mark);
            last.w = s;
        }
        self.freeze(self.open.len(), self.pos - FR, 0);
    }

    fn close_last(&mut self) {
        let lang = &self.m.asr.langs[self.lang];
        if self.open.last().is_none_or(|w| !open_end(&w.w, lang)) {
            return;
        }
        let eou_win = if self.opt.low_cpu { 10 * SR } else { 30 * SR };
        let from = self.aud0.max(self.turn0).max(self.pos - eou_win);
        let mut turn = self.audio(from, self.pos).to_vec();
        turn.resize(
            turn.len() + (PAD - self.quiet.min(PAD)) as usize * FR as usize,
            0.0,
        );
        let Some(p) = self.m.eou(&turn, self.lang) else {
            return;
        };
        self.ev.push(Event::Eou {
            at: self.pos as f32 / SR as f32,
            p,
        });
        if let Some(last) = self.open.last_mut() {
            last.w = close(&last.w, p > 0.5, &self.m.asr.langs[self.lang]);
        }
    }

    fn frame(&mut self, fr: &[f32]) {
        let mut f = [0.0f32; FR as usize];
        f[..fr.len()].copy_from_slice(fr);
        self.push_frame_fbank(&f);
        self.pos += FR;
        if !self.skip_stream {
            let t0 = self.now();
            let new = self.stream.accept(fr, self.ctx_graph.as_ref());
            if !new.is_empty() {
                self.stoks.extend(new);
                self.display_dirty = true;
            }
            if let (Some(a), Some(b)) = (t0, self.now()) {
                self.stream_secs += b - a;
                self.stream_aud += FR;
                if self.stream_aud >= SR {
                    if self.stream_secs / (self.stream_aud as f64 / SR as f64) > 0.55 {
                        self.slow_stream = self.slow_stream.saturating_add(1);
                        if self.slow_stream >= 2 {
                            self.skip_stream = true;
                            self.stoks.clear();
                            self.display_dirty = true;
                        }
                    } else {
                        self.slow_stream = 0;
                    }
                    self.stream_secs = 0.0;
                    self.stream_aud = 0;
                }
            }
        }
        let (vad_on, vad_off) = (self.m.asr.vad_on, self.m.asr.vad_off);
        self.vbuf.extend_from_slice(&f);
        while self.vbuf.len() >= CHUNK {
            let p = self.m.vad.chunk(&mut self.vst, &self.vbuf[..CHUNK]);
            self.vbuf.drain(..CHUNK);
            self.v_on = p > vad_on || (self.v_on && p > vad_off);
        }
        let voiced = self.v_on;
        self.vf.push(voiced);
        let prev_unfinished = self.unfinished;
        if voiced {
            self.spoke = true;
            self.eou = false;
            self.eou_cache = None;
            self.unfinished = false;
        } else if self.spoke {
            let q = self.quiet + 1;
            self.quiet = q;
            let head = self.m.asr.has_head();
            let eou_win = if self.opt.low_cpu { 10 * SR } else { 30 * SR };
            if head && !self.opt.low_cpu && q == 6 {
                if let Some(p) = self.run_eou_check(eou_win) {
                    self.ev.push(Event::Eou {
                        at: self.pos as f32 / SR as f32,
                        p,
                    });
                    if p > 0.5 {
                        self.eou = true;
                    } else {
                        self.unfinished = true;
                    }
                }
            } else if head && q == 12 {
                let mut end = self.eou;
                if !end {
                    let from = self.aud0.max(self.turn0).max(self.pos - eou_win);
                    let x_len = (self.pos - from).max(0) as usize;
                    let t0 = if self.opt.low_cpu { self.now() } else { None };
                    if let Some(p) = self.run_eou_check(eou_win) {
                        if self.opt.low_cpu {
                            let secs = match (t0, self.now()) {
                                (Some(a), Some(b)) => b - a,
                                _ => x_len as f64 / SR as f64 * self.opt.decode_rtf as f64,
                            };
                            self.gap += 3.0 * secs * SR as f64;
                        }
                        self.ev.push(Event::Eou {
                            at: self.pos as f32 / SR as f32,
                            p,
                        });
                        end = p > 0.5;
                        self.unfinished = !end;
                    }
                }
                self.eou = false;
                if end {
                    self.end_sentence();
                } else {
                    self.eou_cache = None;
                }
            } else if q == if head { 75 } else { 40 } {
                self.eou_cache = None;
                self.end_sentence();
            }
            self.quiet = q - 1;
        }
        if self.unfinished != prev_unfinished {
            self.display_dirty = true;
        }
        self.quiet = if voiced { 0 } else { self.quiet + 1 };
        if voiced {
            self.full_dirty = true;
        }
        if self.stoks.len() > self.ntok {
            self.full_dirty = true;
        }
        let refresh = if self.opt.low_cpu {
            REFRESH * 2
        } else {
            REFRESH
        };
        let onset = voiced && self.vf.iter().rev().take(ONSET).any(|v| !v);
        if !self.eou
            && should_redecode(
                self.full_dirty,
                onset,
                self.pos - self.open0,
                self.pos - self.full_at,
                self.gap,
                self.quiet,
                refresh,
            )
        {
            self.redecode(false);
        }
        if self.display_dirty {
            self.display();
        }
    }
}

fn should_redecode(
    full_dirty: bool,
    onset: bool,
    open_len: i64,
    since_full: i64,
    gap: f64,
    quiet: i64,
    refresh: i64,
) -> bool {
    let overdue = open_len >= CAP && since_full >= CAP / 4;
    full_dirty
        && !onset
        && (overdue || since_full as f64 >= gap)
        && (quiet >= PAUSE || since_full >= refresh)
}

fn compress_plan(n: usize, v: &[bool], a: i64) -> (usize, Vec<usize>, Vec<i64>) {
    let voiced = |i: usize| v.get(i).copied().unwrap_or(false);
    let first = (0..n).find(|&i| voiced(i));
    let mut keep = Vec::new();
    let mut i = 0;
    while i < n {
        if voiced(i) {
            keep.push(i);
            i += 1;
            continue;
        }
        let mut j = i;
        while j < n && !voiced(j) {
            j += 1;
        }
        let lead = first.is_none_or(|f| i < f);
        for k in i..j {
            let ok = if lead {
                j - k <= 25
            } else {
                j - i <= 40 || k - i < 20 || j - k <= 20
            };
            if ok || (j == n && k - i < 20) {
                keep.push(k);
            }
        }
        i = j;
    }
    let pad = match first {
        Some(f) => LEAD_MIN.saturating_sub(keep.iter().position(|&k| k >= f).unwrap_or(keep.len())),
        None => 0,
    };
    let first_frame = a + keep.first().copied().unwrap_or(0) as i64;
    let map = core::iter::repeat_n(first_frame, pad)
        .chain(keep.iter().map(|&k| a + k as i64))
        .collect();
    (pad, keep, map)
}

/// Pause-compressed PCM + frame map for batch / non-cached paths.
pub(crate) fn compress(fr: &[f32], v: &[bool], a: i64) -> (Vec<f32>, Vec<i64>) {
    let n = fr.len() / FR as usize;
    let (pad, keep, map) = compress_plan(n, v, a);
    let mut x = Vec::with_capacity((pad + keep.len()) * FR as usize + TAIL);
    x.resize(pad * FR as usize, 0.0);
    for &k in &keep {
        x.extend_from_slice(&fr[k * FR as usize..(k + 1) * FR as usize]);
    }
    x.resize(x.len() + TAIL, 0.0);
    (x, map)
}

/// Build pause-compressed fbank features directly from incrementally cached per-frame fbanks (bit-identical to
/// running `Fbank::frames` over `compress`, while computing FFTs only on the ~4–8 seam frames).
fn compress_fbank(
    fb: &Fbank,
    fr: &[f32],
    v: &[bool],
    a: i64,
    cache_data: &[f32],
    cache_valid: &[bool],
    include_tail: bool,
) -> (Vec<f32>, usize, Vec<i64>) {
    let fr_len = FR as usize;
    let n = fr.len() / fr_len;
    let (pad, keep, map) = compress_plan(n, v, a);
    if map.is_empty() {
        return (Vec::new(), 0, map);
    }
    let tail_fr = if include_tail { TAIL / fr_len } else { 0 };
    let total_fr = pad + keep.len() + tail_fr;
    let n_fb = total_fr * FB_PER_FR;
    let mut feats = crate::pool::any(n_fb * BINS);

    let is_zero_slot = |p: usize| p < pad || p >= pad + keep.len();
    let slot_pcm = |p: usize| -> &[f32] {
        if is_zero_slot(p) {
            &ZERO_FRAME_PCM
        } else {
            let ki = keep[p - pad];
            &fr[ki * fr_len..(ki + 1) * fr_len]
        }
    };
    let zf = fb.zero_frame();

    for pos_fr in 0..total_fr {
        let dst = &mut feats[pos_fr * FB_STRIDE..(pos_fr + 1) * FB_STRIDE];
        if !is_zero_slot(pos_fr) {
            let out_idx = pos_fr - pad;
            let ki = keep[out_idx];
            if out_idx > 0
                && keep[out_idx - 1] + 1 == ki
                && out_idx + 1 < keep.len()
                && keep[out_idx + 1] == ki + 1
                && cache_valid.get(ki).copied().unwrap_or(false)
            {
                dst.copy_from_slice(&cache_data[ki * FB_STRIDE..(ki + 1) * FB_STRIDE]);
                continue;
            }
        } else {
            let left_zero = pos_fr == 0 || is_zero_slot(pos_fr - 1);
            let right_zero = pos_fr + 1 == total_fr || is_zero_slot(pos_fr + 1);
            if left_zero && right_zero {
                for sub in 0..FB_PER_FR {
                    dst[sub * BINS..(sub + 1) * BINS].copy_from_slice(zf);
                }
                continue;
            }
        }

        if total_fr == 1 {
            let s0 = slot_pcm(0);
            for sub in 0..FB_PER_FR {
                fb.frame(s0, 0, sub, &mut dst[sub * BINS..(sub + 1) * BINS]);
            }
        } else if pos_fr == 0 {
            let mut two = [0.0f32; 2 * FR as usize];
            two[..fr_len].copy_from_slice(slot_pcm(0));
            two[fr_len..].copy_from_slice(slot_pcm(1));
            for sub in 0..FB_PER_FR {
                fb.frame(&two, 0, sub, &mut dst[sub * BINS..(sub + 1) * BINS]);
            }
        } else if pos_fr + 1 == total_fr {
            let mut two = [0.0f32; 2 * FR as usize];
            two[..fr_len].copy_from_slice(slot_pcm(total_fr - 2));
            two[fr_len..].copy_from_slice(slot_pcm(total_fr - 1));
            for sub in 0..FB_PER_FR {
                fb.frame(&two, 0, 4 + sub, &mut dst[sub * BINS..(sub + 1) * BINS]);
            }
        } else {
            let mut three = [0.0f32; 3 * FR as usize];
            three[..fr_len].copy_from_slice(slot_pcm(pos_fr - 1));
            three[fr_len..2 * fr_len].copy_from_slice(slot_pcm(pos_fr));
            three[2 * fr_len..].copy_from_slice(slot_pcm(pos_fr + 1));
            for sub in 0..FB_PER_FR {
                fb.frame(&three, 0, 4 + sub, &mut dst[sub * BINS..(sub + 1) * BINS]);
            }
        }
    }

    (feats, n_fb, map)
}

fn sentence_cut(
    ws: &[W],
    prev: &[(f64, String)],
    heard: f64,
    past_cap: bool,
    lang: &crate::model::LangInfo,
) -> Option<usize> {
    let sure = |&j: &usize| {
        heard - ws[j].te >= SURE
            && prev
                .iter()
                .any(|(te, w)| (te - ws[j].te).abs() < 0.12 && *w == norm(&ws[j].w))
    };
    let mut ends = (0..ws.len().saturating_sub(1))
        .rev()
        .filter(|&j| is_end(&ws[j].w, lang));
    if past_cap {
        ends.find(sure)
    } else {
        ends.next().filter(sure)
    }
}

pub(crate) fn longest_pause(ws: &[W]) -> Option<usize> {
    let mut best = None;
    let mut g = 0.0;
    for j in 0..ws.len().saturating_sub(1) {
        let d = ws[j + 1].t - ws[j].te;
        if d > g {
            g = d;
            best = Some(j);
        }
    }
    best
}

pub(crate) fn open_end(w: &str, lang: &crate::model::LangInfo) -> bool {
    lang.code != "km" && (!is_end(w, lang) || (w.ends_with(end_mark(lang)) && !w.ends_with("...")))
}

pub(crate) fn close(w: &str, finished: bool, lang: &crate::model::LangInfo) -> String {
    let base = trim_trail(w.trim_end_matches(end_mark(lang)), lang);
    if finished {
        let mark = end_mark(lang);
        let mut s = String::with_capacity(base.len() + mark.len_utf8());
        s.push_str(base);
        s.push(mark);
        s
    } else {
        format!("{base}...")
    }
}

fn keep_open_word(w: &W, cut: f64, last_frozen: &[(f64, String)]) -> bool {
    w.t >= cut || (w.t >= cut - CUT_SKEW && !last_frozen.iter().any(|(_, f)| *f == norm(&w.w)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::LangInfo;

    #[test]
    fn sentence_cut_past_cap() {
        let en = LangInfo::new("en");
        let ws: Vec<W> = [
            ("One.", 2.0),
            ("two", 4.0),
            ("three.", 6.0),
            ("Four.", 21.0),
            ("five", 22.0),
        ]
        .map(|(w, te)| W {
            w: w.into(),
            t: te - 0.2,
            te,
            ..W::default()
        })
        .into();
        let prev = |l: &[(f64, &str)]| l.iter().map(|&(te, w)| (te, norm(w))).collect::<Vec<_>>();
        let cut =
            |p: &[(f64, &str)], heard, past_cap| sentence_cut(&ws, &prev(p), heard, past_cap, &en);
        let all = [(2.0, "One."), (6.05, "three."), (21.0, "Four.")];
        assert_eq!(
            (cut(&all, 23.0, false), cut(&all, 23.0, true)),
            (Some(3), Some(3))
        );
        assert_eq!(
            (cut(&all, 22.0, false), cut(&all, 22.0, true)),
            (None, Some(2))
        );
        assert_eq!(
            (cut(&all[..2], 23.0, false), cut(&all[..2], 23.0, true)),
            (None, Some(2))
        );
        assert_eq!(cut(&[(6.5, "three."), (2.0, "On.")], 23.0, true), None);
        assert_eq!(cut(&[], 23.0, true), None);
    }

    #[test]
    fn silent_region_bound() {
        assert!(!silent_past_bound(0, 0));
        assert!(!silent_past_bound(CAP, 0));
        assert!(silent_past_bound(CAP + FR, 0));
        assert!(!silent_past_bound(CAP + FR, 1));
        assert!(!silent_past_bound(CAP + FR, 5));
    }

    #[test]
    fn compress_pads_short_lead_without_negative_frames() {
        let fr = vec![0.0; 20 * FR as usize];
        let mut v = vec![true; 20];
        let (x, map) = compress(&fr, &v, 0);
        assert_eq!(x.len(), (LEAD_MIN + 20) * FR as usize + TAIL);
        assert_eq!(map.len(), LEAD_MIN + 20);
        assert!(map[..LEAD_MIN].iter().all(|&f| f == 0));
        assert_eq!(map[LEAD_MIN], 0);
        assert_eq!(map[LEAD_MIN + 1], 1);
        v[..2].fill(false);
        let (x, map) = compress(&fr, &v, 174);
        assert_eq!(x.len(), (6 + 20) * FR as usize + TAIL);
        assert!(map[..6].iter().all(|&f| f == 174));
        assert_eq!(map[6], 174);
        assert_eq!(map[8], 176);
        v[..10].fill(false);
        let (x, map) = compress(&fr, &v, 100);
        assert_eq!(x.len(), 20 * FR as usize + TAIL);
        assert_eq!(map[0], 100);
        let (x, map) = compress(&fr, &[false; 20], 0);
        assert_eq!(x.len(), 20 * FR as usize + TAIL);
        assert_eq!(map.len(), 20);
    }

    #[test]
    fn incremental_compress_fbank_matches_full_fbank_bit_for_bit() {
        let fb = Fbank::new();
        let n_frames = 120usize;
        let fr_len = FR as usize;
        let mut seed = 12345u32;
        let mut aud = Vec::with_capacity(n_frames * fr_len);
        let mut cache = Vec::new();
        let mut valid = Vec::new();

        for _ in 0..n_frames {
            let mut f = [0.0f32; FR as usize];
            for v in &mut f {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *v = ((*seed_ref(&seed) >> 8) as f32 / (1u32 << 24) as f32) * 1.6 - 0.8;
            }
            aud.extend_from_slice(&f);
            cache.resize(cache.len() + FB_STRIDE, 0.0);
            valid.push(false);
            let cur_n = aud.len() / fr_len;
            if cur_n >= 3 {
                let k = cur_n - 2;
                let three = &aud[(k - 1) * fr_len..(k + 2) * fr_len];
                let dst = &mut cache[k * FB_STRIDE..(k + 1) * FB_STRIDE];
                for sub in 0..FB_PER_FR {
                    fb.frame(three, 0, 4 + sub, &mut dst[sub * BINS..(sub + 1) * BINS]);
                }
                valid[k] = true;
            }
        }
        fn seed_ref(s: &u32) -> &u32 {
            s
        }

        // Exercise:
        // 1) immediate voiced start (`LEAD_MIN` zero-pad),
        // 2) >40-frame mid-utterance silence gap (cut to 20 + 20 with seam in the middle),
        // 3) trailing silence, both `include_tail = true` and `include_tail = false`,
        // 4) post-trim sub-slice `a > 0`.
        let mut vf = vec![false; n_frames];
        vf[0..15].fill(true); // immediate onset -> 8 zero-pad frames
        // 15..70 = 55 silent frames -> compressed to 20 + 20 frames with seam!
        vf[70..112].fill(true);
        // 112..120 = 8 trailing silent frames

        for &(lo, hi, include_tail) in &[
            (0usize, n_frames, true),
            (0, n_frames, false),
            (10, n_frames, true),
            (72, 73, false), // 1 single voiced frame + pad
        ] {
            let sub_aud = &aud[lo * fr_len..hi * fr_len];
            let sub_vf = &vf[lo..hi];
            let sub_cache = &cache[lo * FB_STRIDE..hi * FB_STRIDE];
            let sub_valid = &valid[lo..hi];

            let (mut x_ref, map_ref) = compress(sub_aud, sub_vf, lo as i64);
            if !include_tail {
                x_ref.truncate(map_ref.len() * fr_len);
            }
            let want_n = Fbank::num_frames(x_ref.len());
            let want = fb.frames(&x_ref, 0, want_n);

            let (got, got_n, map_got) = compress_fbank(
                &fb,
                sub_aud,
                sub_vf,
                lo as i64,
                sub_cache,
                sub_valid,
                include_tail,
            );
            assert_eq!(map_got, map_ref);
            assert_eq!(got_n, want_n);
            assert_eq!(got.len(), want.len());
            for (idx, (&g, &w)) in got.iter().zip(&want).enumerate() {
                assert_eq!(
                    g.to_bits(),
                    w.to_bits(),
                    "mismatch at lo={lo} hi={hi} tail={include_tail} idx={idx}: got {g}, want {w}"
                );
            }
        }
    }

    #[test]
    fn closing_marks() {
        let (ru, km) = (
            LangInfo::new("ru"),
            LangInfo {
                full_stop: '។',
                ..LangInfo::new("km")
            },
        );
        for w in ["идея", "идея.", "идея,", "идея;"] {
            assert!(open_end(w, &ru), "{w}");
            assert_eq!(close(w, false, &ru), "идея...", "{w}");
            assert_eq!(close(w, true, &ru), "идея.", "{w}");
        }
        for w in ["идея?", "идея!", "идея...", "идея…", "«идея?»"] {
            assert!(!open_end(w, &ru), "{w}");
        }
        for w in ["ទៅ", "ទៅ។"] {
            assert!(!open_end(w, &km), "{w}");
        }
    }

    #[test]
    fn overdue_redecode_does_not_wait_for_unbounded_gap() {
        let huge_gap = (80 * SR) as f64;
        assert!(!should_redecode(
            true,
            false,
            CAP - 1,
            CAP / 4,
            huge_gap,
            0,
            REFRESH
        ));
        assert!(!should_redecode(
            true,
            false,
            CAP,
            CAP / 4 - 1,
            huge_gap,
            0,
            REFRESH
        ));
        assert!(should_redecode(
            true,
            false,
            CAP,
            CAP / 4,
            huge_gap,
            0,
            REFRESH
        ));
        assert!(!should_redecode(
            false,
            false,
            CAP,
            CAP / 4,
            huge_gap,
            0,
            REFRESH
        ));
        assert!(!should_redecode(
            true,
            true,
            CAP,
            CAP / 4,
            huge_gap,
            0,
            REFRESH
        ));
    }

    fn sample_word(w: &str, t: f64) -> W {
        W {
            w: w.into(),
            t,
            te: t,
            ..W::default()
        }
    }

    #[test]
    fn keeps_first_word_slightly_before_sentence_cut() {
        let frozen = vec![(5.0, norm("sentence."))];
        assert!(keep_open_word(&sample_word("Am", 5.08), 5.10, &frozen));
        assert!(keep_open_word(&sample_word("next", 5.10), 5.10, &frozen));
        assert!(!keep_open_word(&sample_word("old", 4.80), 5.10, &frozen));
    }

    #[test]
    fn does_not_reintroduce_recent_frozen_word() {
        let frozen = vec![(5.0, norm("Am"))];
        assert!(!keep_open_word(&sample_word("Am", 5.08), 5.10, &frozen));
    }
}
