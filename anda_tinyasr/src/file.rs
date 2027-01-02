//! Chunked full-context batch transcription of a recording.
//!
//! Audio is fed via [`Transcription::push`] in arbitrary chunks (and ended with [`Transcription::finish`]). Silero VAD
//! runs incrementally as audio arrives, and already-decoded audio is drained behind a sliding window so long
//! recordings use constant RAM (~2–3 MiB). When the end-of-turn head ends a sentence, both the encoder output and the
//! greedy tokens computed for the head are reused by [`crate::model::Model::search_with_greedy`].

use std::collections::VecDeque;

use crate::context::ContextGraph;
use crate::kernels::sanitize_pcm;
use crate::model::Token;
use crate::pool::give;
use crate::session::{CAP, FR, PAD, SR, close, compress, longest_pause, open_end};
use crate::text::{
    W, balance_quotes, cap, end_mark, heard_until, is_end, show_quotes, since, spans, trim_trail,
    units, words,
};
use crate::vad::{CHUNK, VadState};
use crate::{Models, Word};

/// Frames of silence that end a sentence (3 s).
const LONG: usize = 75;
/// Frames of silence (1 s) kept before speech the VAD has not flagged yet.
const LEAD: usize = 25;
/// Maximum left context frames a subsequent piece may request (4 s).
const MAX_CTX: usize = (4 * SR / FR) as usize;

/// Recognition of a recording fed in chunks; pull decoded pieces via `Iterator::next`.
pub struct Transcription<'m> {
    m: &'m Models,
    audio: Vec<f32>,
    vf: Vec<bool>,
    base_frame: usize,
    total_samples: usize,
    audio_eof: bool,
    vad: VadState,
    vad_in: bool,
    vad_done: usize,
    lang: usize,
    beam: usize,
    open0: usize,
    ctx: usize,
    eou_tried_to: usize,
    ended: bool,
    last_end: f64,
    para: crate::tinypar::ParaState,
    pending: VecDeque<Vec<Word>>,
    ctx_graph: Option<ContextGraph>,
    eof: bool,
}

impl Drop for Transcription<'_> {
    fn drop(&mut self) {
        crate::pool::clear();
    }
}

impl<'m> Transcription<'m> {
    pub fn new(m: &'m Models, lang: &str, beam: usize) -> Result<Transcription<'m>, String> {
        let lang = m.one_lang(lang)?;
        Ok(Transcription {
            m,
            audio: Vec::new(),
            vf: Vec::new(),
            base_frame: 0,
            total_samples: 0,
            audio_eof: false,
            vad: VadState::new(),
            vad_in: false,
            vad_done: 0,
            lang,
            beam: beam.max(1),
            open0: 0,
            ctx: 0,
            eou_tried_to: 0,
            ended: true,
            last_end: 0.0,
            para: crate::tinypar::ParaState::new(),
            pending: VecDeque::new(),
            ctx_graph: None,
            eof: false,
        })
    }

    /// Bias search toward rare / OOV words automatically extracted from prioritized raw text sources `(text, weight)`.
    pub fn set_context(&mut self, sources: &[(&str, f32)], score: f32) {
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

    /// Bias search toward explicit hotword phrases.
    pub fn set_context_phrases(&mut self, phrases: &[&str], score: f32) {
        if phrases.is_empty() || phrases.iter().all(|p| p.trim().is_empty()) {
            self.ctx_graph = None;
            return;
        }
        self.ctx_graph = self.m.asr.build_context_phrases(self.lang, phrases, score);
    }

    /// Bias search toward both explicit hotword `phrases` and prioritized prompt `sources` simultaneously.
    pub fn set_context_with_phrases(
        &mut self,
        phrases: &[&str],
        sources: &[(&str, f32)],
        score: f32,
    ) {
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

    /// Append a chunk of 16 kHz mono `f32` samples. Ignored after [`Self::finish`].
    pub fn push(&mut self, pcm: &[f32]) {
        if self.audio_eof || pcm.is_empty() {
            return;
        }
        let clean = sanitize_pcm(pcm);
        self.audio.extend_from_slice(&clean);
        self.total_samples += clean.len();
    }

    /// Mark end-of-audio: pads any trailing partial 40 ms frame with zeros and allows remaining pieces to flush.
    pub fn finish(&mut self) {
        if self.audio_eof {
            return;
        }
        self.audio_eof = true;
        let rem = self.audio.len() % FR as usize;
        if rem != 0 {
            self.audio
                .resize(self.audio.len() + (FR as usize - rem), 0.0);
        }
    }

    #[inline]
    fn total_frames(&self) -> usize {
        self.base_frame + self.audio.len() / FR as usize
    }

    #[inline]
    fn audio_slice(&self, f0: usize, f1: usize) -> &[f32] {
        let s = f0.saturating_sub(self.base_frame) * FR as usize;
        let e = (f1.saturating_sub(self.base_frame) * FR as usize).min(self.audio.len());
        &self.audio[s.min(e)..e]
    }

    #[inline]
    fn vf_slice(&self, f0: usize, f1: usize) -> &[bool] {
        let s = f0.saturating_sub(self.base_frame);
        let e = f1.saturating_sub(self.base_frame).min(self.vf.len());
        &self.vf[s.min(e)..e]
    }

    #[inline]
    fn vf_at(&self, f: usize) -> bool {
        f.checked_sub(self.base_frame)
            .and_then(|i| self.vf.get(i).copied())
            .unwrap_or(false)
    }

    fn drain_old(&mut self) {
        let keep = self
            .open0
            .saturating_sub(self.ctx.max(MAX_CTX))
            .min(self.vad_done / FR as usize);
        if keep > self.base_frame {
            let drop_f = (keep - self.base_frame)
                .min(self.vf.len())
                .min(self.audio.len() / FR as usize);
            if drop_f > 0 {
                self.audio.drain(..drop_f * FR as usize);
                self.vf.drain(..drop_f);
                self.base_frame += drop_f;
            }
        }
    }

    fn heard_to(&mut self, to: usize) {
        let to = to.min(self.total_frames());
        let (vad_on, vad_off) = (self.m.asr.vad_on, self.m.asr.vad_off);
        let base_samp = self.base_frame * FR as usize;
        for f in self.base_frame + self.vf.len()..to {
            let end = (f + 1) * FR as usize;
            while self.vad_done + CHUNK <= end {
                let off = self.vad_done.saturating_sub(base_samp);
                let Some(chunk) = self.audio.get(off..off + CHUNK) else {
                    break;
                };
                let p = self.m.vad.chunk(&mut self.vad, chunk);
                self.vad_in = p > vad_on || (self.vad_in && p > vad_off);
                self.vad_done += CHUNK;
            }
            self.vf.push(self.vad_in);
        }
    }

    fn speech_from(&mut self, from: usize) -> Option<usize> {
        const STEP: usize = 250;
        let n = self.total_frames();
        let mut i = from;
        while i < n {
            self.heard_to(i + STEP);
            let end = self.base_frame + self.vf.len();
            if let Some(f) = (i..end).find(|&f| self.vf_at(f)) {
                return Some(f);
            }
            i = end;
        }
        None
    }

    pub fn lang(&self) -> &str {
        self.m.code(self.lang)
    }

    pub fn duration(&self) -> f32 {
        let padded = self.total_samples.div_ceil(FR as usize) * FR as usize;
        padded as f32 / SR as f32
    }

    pub fn position(&self) -> f32 {
        (self.open0 as i64 * FR) as f32 / SR as f32
    }

    fn out(&mut self, ws: &[W]) -> Vec<Word> {
        let vf = &self.vf;
        let base = self.base_frame;
        let ws = units(ws.to_vec(), self.m.asr.langs[self.lang].units);
        let sp = spans(&ws, self.last_end, |f| {
            usize::try_from(f)
                .ok()
                .and_then(|i| i.checked_sub(base))
                .and_then(|i| vf.get(i).copied())
        });
        if let Some(&(_, e)) = sp.last() {
            self.last_end = e as f64;
        }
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
}

impl Iterator for Transcription<'_> {
    type Item = Vec<Word>;

    fn next(&mut self) -> Option<Vec<Word>> {
        let m = self.m;
        if let Some(ref para) = m.para {
            if self.pending.is_empty() && !self.eof {
                match m.with_threads(|| self.next_here()) {
                    Some(w) => self.pending.push_back(w),
                    None => {
                        if self.audio_eof {
                            self.eof = true;
                        } else {
                            return None;
                        }
                    }
                }
            }
            let ready = self
                .pending
                .front()
                .is_some_and(|w| !self.para.reads_lookahead(w));
            while !ready && !self.eof && self.pending.len() < 5 {
                match m.with_threads(|| self.next_here()) {
                    Some(w) => self.pending.push_back(w),
                    None => {
                        if self.audio_eof {
                            self.eof = true;
                        } else {
                            return None;
                        }
                    }
                }
            }
            let Some(cur_w) = self.pending.pop_front() else {
                if self.audio_eof {
                    crate::pool::clear();
                }
                return None;
            };
            let mut la_words = Vec::new();
            for pw in &self.pending {
                la_words.extend_from_slice(pw);
            }
            let la_sents = crate::tinypar::ParaState::split_sentences(&la_words);
            return Some(
                self.para
                    .format_piece(para, cur_w, &la_sents, m.code(self.lang)),
            );
        }
        let out = m.with_threads(|| self.next_here());
        if out.is_none() && self.audio_eof {
            crate::pool::clear();
        }
        out
    }
}

impl Transcription<'_> {
    fn next_here(&mut self) -> Option<Vec<Word>> {
        let n = self.total_frames();
        let tail_pad = (SR / FR) as usize;
        let share = self.m.asr.has_head();
        loop {
            let Some(first) = self.speech_from(self.open0) else {
                if self.audio_eof {
                    self.open0 = n;
                } else if self.ctx == 0 {
                    self.open0 = self.open0.max(n.saturating_sub(LEAD));
                    self.eou_tried_to = 0;
                    self.drain_old();
                }
                return None;
            };
            let cap_end = first + (CAP / FR) as usize;
            self.heard_to(cap_end + 6 + tail_pad);
            let (mut b, mut quiet, mut eou) = (first, 0, false);
            let mut pre = None;
            let mut heard = None;
            while b < n && b < cap_end && quiet < LONG {
                quiet = if self.vf_at(b) { 0 } else { quiet + 1 };
                b += 1;
                if quiet == 6 && self.m.asr.has_head() {
                    if !self.audio_eof && b + 6 + tail_pad > n {
                        return None;
                    }
                    if b > self.eou_tried_to && self.vf_slice(b, (b + 6).min(n)).iter().all(|v| !v)
                    {
                        self.eou_tried_to = b;
                        let p = if share && self.ctx == 0 {
                            let (mut x, map) = compress(
                                self.audio_slice(self.open0, b),
                                self.vf_slice(self.open0, b),
                                self.open0 as i64,
                            );
                            x.truncate(map.len() * FR as usize);
                            let e = self.m.asr.encode_audio(&x, self.lang);
                            match e {
                                Some((enc, te)) => {
                                    let (gtoks, p, ep) = self.m.asr.head_on_with_ctx_ep(
                                        &enc,
                                        te,
                                        self.lang,
                                        self.ctx_graph.as_ref(),
                                    );
                                    give(enc);
                                    if p.is_some_and(|prob| prob > 0.5) {
                                        pre = Some((map, ep, te, gtoks));
                                        heard = Some((b as i64 * FR) as f64 / SR as f64);
                                    } else {
                                        give(ep);
                                    }
                                    p
                                }
                                None => None,
                            }
                        } else {
                            let from = self.open0.max(b.saturating_sub(750));
                            self.m.eou(self.audio_slice(from, b), self.lang)
                        };
                        if p.is_some_and(|p| p > 0.5) {
                            b = (b + 6).min(n);
                            eou = true;
                            break;
                        }
                    }
                }
            }
            let end = eou || quiet >= LONG;
            if !self.audio_eof && ((!end && b < cap_end) || b + tail_pad > n) {
                return None;
            }
            let full = !end && b >= cap_end && (b < n || !self.audio_eof);
            let last = !end && self.audio_eof && b >= n;
            let a = self.open0.saturating_sub(self.ctx).max(self.base_frame);
            let cg = self.ctx_graph.as_ref();
            let (tk, map) = match pre {
                Some((map, ep, te, gtoks)) => {
                    let toks = self.m.asr.search_ep_with_greedy(
                        &ep,
                        te,
                        self.lang,
                        self.beam,
                        false,
                        cg,
                        Some(gtoks),
                    );
                    give(ep);
                    (toks, map)
                }
                None => {
                    let (x, map) = compress(self.audio_slice(a, b), self.vf_slice(a, b), a as i64);
                    (self.m.asr.full(&x, self.lang, self.beam, false, cg), map)
                }
            };
            let tk: Vec<Token> = if map.is_empty() {
                Vec::new()
            } else {
                tk.iter()
                    .map(|t| Token {
                        frame: map[(t.frame as usize).min(map.len() - 1)] as u32,
                        ..*t
                    })
                    .collect()
            };
            let o0 = (self.open0 as i64 * FR) as f64 / SR as f64 - 0.02;
            let mut ws = since(words(&self.m.asr.pieces, &tk, 0.0), o0);
            if let (Some(t), Some(w)) = (heard, ws.last_mut()) {
                heard_until(w, t);
            }
            let (keep, next, ctx) = if !full || ws.len() < 2 {
                if end {
                    if let Some(last_w) = ws.last_mut()
                        && !is_end(&last_w.w, &self.m.asr.langs[self.lang])
                    {
                        let trimmed = trim_trail(&last_w.w, &self.m.asr.langs[self.lang]);
                        let mark = end_mark(&self.m.asr.langs[self.lang]);
                        let mut s = String::with_capacity(trimmed.len() + mark.len_utf8());
                        s.push_str(trimmed);
                        s.push(mark);
                        last_w.w = s;
                    }
                } else if last
                    && ws
                        .last()
                        .is_some_and(|w| open_end(&w.w, &self.m.asr.langs[self.lang]))
                {
                    let from = self.open0.max(b.saturating_sub(750));
                    let mut turn = self.audio_slice(from, b).to_vec();
                    turn.resize(
                        turn.len() + (PAD as usize - quiet.min(PAD as usize)) * FR as usize,
                        0.0,
                    );
                    if let (Some(p), Some(w)) = (self.m.eou(&turn, self.lang), ws.last_mut()) {
                        w.w = close(&w.w, p > 0.5, &self.m.asr.langs[self.lang]);
                    }
                }
                (ws.len(), b, 0)
            } else if let Some(j) = (0..ws.len() - 1)
                .rev()
                .find(|&j| is_end(&ws[j].w, &self.m.asr.langs[self.lang]))
            {
                (j + 1, cut(&ws, j), (SR / FR) as usize)
            } else {
                let j = longest_pause(&ws).unwrap_or(ws.len() - 2);
                (j + 1, cut(&ws, j), (4 * SR / FR) as usize)
            };
            let next = next.max(self.open0 + 1);
            ws.truncate(keep);
            if ws.is_empty() {
                self.open0 = next;
                self.ctx = ctx;
                self.eou_tried_to = 0;
                self.drain_old();
                continue;
            }
            let ended = is_end(&ws[ws.len() - 1].w, &self.m.asr.langs[self.lang]);
            if self.ended {
                ws[0].w = cap(&ws[0].w);
            }
            let out = self.out(&balance_quotes(ws));
            self.open0 = next;
            self.ctx = ctx;
            self.eou_tried_to = 0;
            self.drain_old();
            self.ended = ended;
            return Some(out);
        }
    }
}

fn cut(ws: &[W], j: usize) -> usize {
    ((ws[j].te + ws[j + 1].t) / 2.0 / 0.04 + 0.5) as usize
}
