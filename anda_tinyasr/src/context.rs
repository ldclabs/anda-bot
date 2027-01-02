//! Shallow-fusion context biasing for RNN-T / TDT beam and greedy search.
//!
//! Features:
//! 1. Language-agnostic BPE fertility filtering over the loaded model's own vocabulary (works across all 75+ languages,
//!    including unspaced scripts such as Chinese, Japanese, Cantonese, Thai, Lao, Myanmar, and Khmer).
//! 2. Exact bitmask-tracked Aho-Corasick transducer `(node: u16, paid_mask: u16)` packed into a `u32` state:
//!    - 100% partial-match refund on abandoned prefixes.
//!    - Exact suffix-match retention on fallback (`[[10, 20, 30, 40], [20, 30]]` on `[10, 20, 30, 99]` keeps `+2*score`).
//!    - Zero double-counting on overlapping matches (`[[10, 20, 30], [20, 30, 40]]` on `[10, 20, 30, 40]` gives `+4*score`).
//! 3. Committed-only step (`step_committed`) for greedy / first-pass live streaming so single-token and multi-token
//!    hotwords are rescued without optimistic prefix hallucinations.

use std::collections::VecDeque;

/// Default per-BPE-token log-probability bonus for context biasing.
pub const DEFAULT_CONTEXT_SCORE: f32 = 1.3;

/// Maximum number of extracted phrases kept from raw prompt sources.
const MAX_PHRASES: usize = 32;

/// Maximum BPE token length of a single biased phrase (fits in 15-bit `paid_mask`).
const MAX_SEQ_TOKENS: usize = 15;

#[derive(Clone, Debug)]
struct Node {
    edges: Vec<(u32, u16)>, // sorted by token id
    fail: u16,
    depth: u8,
    max_end: u8, // max phrase length ending at this node or any of its Aho-Corasick suffix links
}

/// Compact Aho-Corasick context graph over BPE token IDs for one language.
#[derive(Clone, Debug)]
pub struct ContextGraph {
    nodes: Vec<Node>,
    /// Fast O(1) root transition table indexed by token id (`0` = no root edge).
    root: Vec<u16>,
    score: f32,
    max_committed_bonus: f32,
}

#[inline]
fn win_mask(d: u8) -> u16 {
    if d == 0 {
        0
    } else {
        ((1u32 << (d.min(15) as u32)) - 1) as u16
    }
}

impl ContextGraph {
    /// Build a context graph from raw prioritized text sources `(text, weight)`.
    pub fn from_sources(
        pieces: &[String],
        allowed_ids: &[u32],
        sources: &[(&str, f32)],
        score: f32,
    ) -> Option<Self> {
        Self::from_phrases_and_sources(pieces, allowed_ids, &[], sources, score)
    }

    /// Build a context graph from explicit hotword phrases.
    pub fn from_phrases(
        pieces: &[String],
        allowed_ids: &[u32],
        phrases: &[&str],
        score: f32,
    ) -> Option<Self> {
        Self::from_phrases_and_sources(pieces, allowed_ids, phrases, &[], score)
    }

    /// Build a unified context graph combining explicit hotword `phrases` (kept verbatim, including rare single-piece
    /// hotwords and unspaced CJK mid-sentence variants) with automatically extracted phrases from `sources`.
    pub fn from_phrases_and_sources(
        pieces: &[String],
        allowed_ids: &[u32],
        phrases: &[&str],
        sources: &[(&str, f32)],
        score: f32,
    ) -> Option<Self> {
        if pieces.is_empty() || (phrases.is_empty() && sources.is_empty()) {
            return None;
        }
        let score = if score > 0.0 && score.is_finite() {
            score
        } else {
            DEFAULT_CONTEXT_SCORE
        };
        let bpe = BpeEncoder::new(pieces, allowed_ids);
        let mut seqs: Vec<Vec<u32>> = Vec::new();

        let mut add_phrase = |raw: &str, allow_single_piece: bool| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return;
            }
            let mut variants: Vec<String> = Vec::with_capacity(3);
            variants.push(String::from(trimmed));
            let lower = to_lower(trimmed);
            if lower != trimmed {
                variants.push(lower.clone());
            }
            let titled = title_case(&lower);
            if titled != trimmed && titled != lower {
                variants.push(titled);
            }
            let min_len = if allow_single_piece { 1 } else { 2 };
            for v in variants {
                for ids in bpe.encode_phrase_variants(&v) {
                    if ids.len() >= min_len && ids.len() <= MAX_SEQ_TOKENS && !seqs.contains(&ids) {
                        seqs.push(ids);
                    }
                }
            }
        };

        for &raw in phrases.iter().take(MAX_PHRASES * 2) {
            add_phrase(raw, true);
        }

        if !sources.is_empty() {
            let extracted = extract_phrases(pieces, allowed_ids, sources, MAX_PHRASES);
            for p in &extracted {
                let single_ok = p.chars().any(is_unspaced_script) && p.chars().count() >= 2;
                add_phrase(p, single_ok);
            }
        }

        if seqs.is_empty() {
            return None;
        }
        Some(Self::from_token_seqs(&seqs, pieces.len(), score))
    }

    /// Build the Aho-Corasick automaton directly from token ID sequences.
    pub(crate) fn from_token_seqs(seqs: &[Vec<u32>], vocab_size: usize, score: f32) -> Self {
        let score = if score > 0.0 && score.is_finite() {
            score
        } else {
            DEFAULT_CONTEXT_SCORE
        };
        let mut nodes = vec![Node {
            edges: Vec::new(),
            fail: 0,
            depth: 0,
            max_end: 0,
        }];
        let mut is_end = vec![false];

        for seq in seqs {
            if seq.is_empty() {
                continue;
            }
            let capped = &seq[..seq.len().min(MAX_SEQ_TOKENS)];
            let mut cur = 0usize;
            for (d_idx, &tok) in capped.iter().enumerate() {
                if let Some(&(_, next)) = nodes[cur].edges.iter().find(|&&(t, _)| t == tok) {
                    cur = next as usize;
                } else {
                    if nodes.len() >= u16::MAX as usize {
                        break;
                    }
                    let next = nodes.len() as u16;
                    nodes[cur].edges.push((tok, next));
                    nodes.push(Node {
                        edges: Vec::new(),
                        fail: 0,
                        depth: (d_idx + 1) as u8,
                        max_end: 0,
                    });
                    is_end.push(false);
                    cur = next as usize;
                }
            }
            is_end[cur] = true;
        }

        for n in &mut nodes {
            n.edges.sort_unstable_by_key(|&(t, _)| t);
        }

        let mut q = VecDeque::new();
        let root_edges = nodes[0].edges.clone();
        for &(_, child) in &root_edges {
            let c = child as usize;
            nodes[c].fail = 0;
            nodes[c].max_end = if is_end[c] { nodes[c].depth } else { 0 };
            q.push_back(c);
        }

        while let Some(u) = q.pop_front() {
            let u_edges = nodes[u].edges.clone();
            for &(tok, child) in &u_edges {
                let c = child as usize;
                let mut f = nodes[u].fail as usize;
                while f != 0 && find_edge(&nodes[f].edges, tok).is_none() {
                    f = nodes[f].fail as usize;
                }
                let fail_target = find_edge(&nodes[f].edges, tok).unwrap_or(0);
                nodes[c].fail = fail_target;
                nodes[c].max_end = if is_end[c] {
                    nodes[c].depth
                } else {
                    nodes[fail_target as usize].max_end
                };
                q.push_back(c);
            }
        }

        let mut root = vec![0u16; vocab_size.max(1)];
        for &(tok, child) in &nodes[0].edges {
            if (tok as usize) < root.len() {
                root[tok as usize] = child;
            }
        }
        let max_committed_bonus =
            (nodes.iter().map(|n| n.max_end).max().unwrap_or(0) as f32) * score;

        ContextGraph {
            nodes,
            root,
            score,
            max_committed_bonus,
        }
    }

    /// Strict upper bound on the log-probability bonus returned by [`Self::delta`] / [`Self::step`] for any token.
    #[inline]
    pub fn max_step_bonus(&self) -> f32 {
        self.score
    }

    /// Strict upper bound on the log-probability bonus returned by [`Self::delta_committed`] / [`Self::step_committed`].
    #[inline]
    pub fn max_committed_bonus(&self) -> f32 {
        self.max_committed_bonus
    }

    #[inline]
    fn goto(&self, u: usize, token_id: u32) -> u16 {
        if u == 0 {
            return self.root.get(token_id as usize).copied().unwrap_or(0);
        }
        let mut cur = u;
        loop {
            let Some(cn) = self.nodes.get(cur) else {
                return 0;
            };
            if let Some(n) = find_edge(&cn.edges, token_id) {
                return n;
            }
            if cur == 0 {
                return 0;
            }
            cur = cn.fail as usize;
            if cur == 0 {
                return self.root.get(token_id as usize).copied().unwrap_or(0);
            }
        }
    }

    /// Optimistic + refund transition for beam search: returns `(next_state, logp_delta)`.
    #[inline]
    pub fn step(&self, state: u32, token_id: u32) -> (u32, f32) {
        let u = (state & 0xffff) as usize;
        let Some(prev_node) = self.nodes.get(u) else {
            return (0, 0.0);
        };
        let prev_d = prev_node.depth;
        let prev_mask = ((state >> 16) as u16) & win_mask(prev_d);
        let prev_uncomm = (prev_d as i32) - (prev_mask.count_ones() as i32);

        let next = self.goto(u, token_id);
        if next == 0 {
            return (0, -(prev_uncomm as f32) * self.score);
        }
        let Some(cn) = self.nodes.get(next as usize) else {
            return (0, -(prev_uncomm as f32) * self.score);
        };
        let d = cn.depth;
        let mut mask = (prev_mask << 1) & win_mask(d);
        let newly_committed = if cn.max_end > 0 {
            let end_m = win_mask(cn.max_end);
            let nc = (end_m & !mask).count_ones() as i32;
            mask |= end_m;
            nc
        } else {
            0
        };
        let new_uncomm = (d as i32) - (mask.count_ones() as i32);
        let next_state = (next as u32) | ((mask as u32) << 16);
        let delta = (newly_committed + new_uncomm - prev_uncomm) as f32 * self.score;
        (next_state, delta)
    }

    /// Optimistic score delta only (used in inner beam pruning loop).
    #[inline]
    pub fn delta(&self, state: u32, token_id: u32) -> f32 {
        self.step(state, token_id).1
    }

    /// Committed-only transition for greedy / first-pass streaming search (zero optimistic prefix credit, so prefixes
    /// never hallucinate when backtracking is absent).
    #[inline]
    pub fn step_committed(&self, state: u32, token_id: u32) -> (u32, f32) {
        let u = (state & 0xffff) as usize;
        let Some(prev_node) = self.nodes.get(u) else {
            return (0, 0.0);
        };
        let prev_mask = ((state >> 16) as u16) & win_mask(prev_node.depth);
        let next = self.goto(u, token_id);
        if next == 0 {
            return (0, 0.0);
        }
        let Some(cn) = self.nodes.get(next as usize) else {
            return (0, 0.0);
        };
        let mut mask = (prev_mask << 1) & win_mask(cn.depth);
        let newly_committed = if cn.max_end > 0 {
            let end_m = win_mask(cn.max_end);
            let nc = (end_m & !mask).count_ones();
            mask |= end_m;
            nc
        } else {
            0
        };
        let next_state = (next as u32) | ((mask as u32) << 16);
        (next_state, (newly_committed as f32) * self.score)
    }

    #[inline]
    pub fn delta_committed(&self, state: u32, token_id: u32) -> f32 {
        self.step_committed(state, token_id).1
    }

    /// End-of-utterance adjustment for beam search: refunds any uncommitted partial prefix bonus.
    #[inline]
    pub fn finalize(&self, state: u32) -> f32 {
        let u = (state & 0xffff) as usize;
        let Some(prev_node) = self.nodes.get(u) else {
            return 0.0;
        };
        let prev_d = prev_node.depth;
        let prev_mask = ((state >> 16) as u16) & win_mask(prev_d);
        let prev_uncomm = (prev_d as i32) - (prev_mask.count_ones() as i32);
        -(prev_uncomm as f32) * self.score
    }
}

#[inline]
fn find_edge(edges: &[(u32, u16)], tok: u32) -> Option<u16> {
    if edges.len() <= 8 {
        edges.iter().find(|&&(t, _)| t == tok).map(|&(_, n)| n)
    } else {
        edges
            .binary_search_by_key(&tok, |&(t, _)| t)
            .ok()
            .map(|i| edges[i].1)
    }
}

/// True for script characters normally written without inter-word spaces (CJK, Kana, Thai, Lao, Myanmar, Khmer),
/// excluding CJK/Kana punctuation (`0x3000..=0x303F`, `・`, etc.) so punctuation splits candidate phrases cleanly.
#[inline]
fn is_unspaced_script(c: char) -> bool {
    let u = c as u32;
    !matches!(u, 0x3000..=0x3004 | 0x3008..=0x303F | 0x30A0 | 0x30FB)
        && matches!(
            u,
            0x0E00..=0x0EFF // Thai & Lao
                | 0x1000..=0x109F // Myanmar
                | 0x1780..=0x17FF // Khmer
                | 0x2E80..=0x2FDF // CJK Radicals
                | 0x3005..=0x3007 // CJK iteration / ideographic zero
                | 0x3040..=0x30FF // Hiragana & Katakana
                | 0x31F0..=0x31FF // Katakana Phonetic Extensions
                | 0x3400..=0x4DBF // CJK Extension A
                | 0x4E00..=0x9FFF // CJK Unified Ideographs
                | 0xF900..=0xFAFF // CJK Compatibility Ideographs
                | 0x20000..=0x2FA1F // CJK Extensions B..F
        )
}

struct BpeEncoder<'a> {
    pieces: &'a [String],
    by_first: [Vec<u32>; 256],
    vocab_size: usize,
}

impl<'a> BpeEncoder<'a> {
    fn new(pieces: &'a [String], allowed_ids: &[u32]) -> Self {
        let mut allowed: Vec<u32> = allowed_ids
            .iter()
            .copied()
            .filter(|&id| {
                id != 0
                    && id != crate::text::EOU_TOKEN
                    && pieces
                        .get(id as usize)
                        .is_some_and(|p| !p.is_empty() && !p.starts_with('<'))
            })
            .collect();
        allowed.sort_unstable();
        allowed.dedup();
        let mut by_first: [Vec<u32>; 256] = core::array::from_fn(|_| Vec::new());
        for id in allowed {
            if let Some(b0) = pieces.get(id as usize).and_then(|p| p.as_bytes().first()) {
                by_first[*b0 as usize].push(id);
            }
        }
        BpeEncoder {
            pieces,
            by_first,
            vocab_size: pieces.len().max(1),
        }
    }

    fn encode_raw(&self, s: &str) -> Option<Vec<u32>> {
        if s.is_empty() {
            return None;
        }
        let n = s.len();
        let mut dp: Vec<(usize, u64, usize, u32)> = vec![(usize::MAX, u64::MAX, 0, 0); n + 1];
        dp[0] = (0, 0, 0, 0);
        for pos in 0..n {
            let (cnt, sum, _, _) = dp[pos];
            if cnt == usize::MAX {
                continue;
            }
            let Some(rem) = s.get(pos..) else {
                continue;
            };
            let b0 = rem.as_bytes()[0] as usize;
            for &id in &self.by_first[b0] {
                let Some(p) = self.pieces.get(id as usize) else {
                    continue;
                };
                let plen = p.len();
                if plen == 0 || plen > rem.len() || !rem.starts_with(p.as_str()) {
                    continue;
                }
                let next = pos + plen;
                let ncnt = cnt + 1;
                let nsum = sum.saturating_add(id as u64);
                let cur = dp[next];
                if ncnt < cur.0 || (ncnt == cur.0 && nsum < cur.1) {
                    dp[next] = (ncnt, nsum, pos, id);
                }
            }
        }
        if dp[n].0 == usize::MAX {
            return None;
        }
        let mut out = Vec::with_capacity(dp[n].0);
        let mut cur = n;
        while cur > 0 {
            let (_, _, prev, id) = dp[cur];
            out.push(id);
            if prev >= cur {
                return None;
            }
            cur = prev;
        }
        out.reverse();
        Some(out)
    }

    fn encode_word(&self, word: &str) -> Option<Vec<u32>> {
        if word.is_empty() {
            return None;
        }
        let mut s = String::with_capacity(word.len() + 3);
        s.push('▁');
        s.push_str(word);
        if let Some(ids) = self.encode_raw(&s) {
            return Some(ids);
        }
        // Fallback for unspaced scripts whose BPE vocabulary has no `▁`-prefixed piece for this character.
        if word.chars().next().is_some_and(is_unspaced_script) {
            return self.encode_raw(word);
        }
        None
    }

    /// Encode a phrase into one or two BPE token sequences:
    /// - Standard SentencePiece `▁`-prefixed words.
    /// - For unspaced scripts (CJK / Thai / Khmer), also an unprefixed mid-sentence variant without leading `▁` so
    ///   hotwords spoken mid-sentence without spaces match the automaton.
    fn encode_phrase_variants(&self, phrase: &str) -> Vec<Vec<u32>> {
        let words: Vec<&str> = phrase.split_whitespace().collect();
        if words.is_empty() {
            return Vec::new();
        }
        let mut results = Vec::with_capacity(2);

        let mut spaced = Vec::new();
        let mut spaced_ok = true;
        for &w in &words {
            if let Some(ids) = self.encode_word(w) {
                spaced.extend_from_slice(&ids);
            } else {
                spaced_ok = false;
                break;
            }
        }
        if spaced_ok && !spaced.is_empty() {
            results.push(spaced);
        }

        if words[0].chars().next().is_some_and(is_unspaced_script) {
            let mut unprefixed = Vec::new();
            let mut unpref_ok = true;
            for (idx, &w) in words.iter().enumerate() {
                let ids_opt = if idx == 0 || w.chars().next().is_some_and(is_unspaced_script) {
                    self.encode_raw(w).or_else(|| self.encode_word(w))
                } else {
                    self.encode_word(w)
                };
                if let Some(ids) = ids_opt {
                    unprefixed.extend_from_slice(&ids);
                } else {
                    unpref_ok = false;
                    break;
                }
            }
            if unpref_ok && !unprefixed.is_empty() && !results.contains(&unprefixed) {
                results.push(unprefixed);
            }
        }

        results
    }
}

/// Split raw text into candidate tokens, breaking both on whitespace and on punctuation/script transitions so
/// Chinese/Japanese prompt strings (which lack whitespace) yield clean 2..8-char domain terms alongside Latin terms.
fn tokenize_source_candidates(text: &str) -> Vec<(&str, bool)> {
    let mut out = Vec::new();
    for raw in text.split_whitespace() {
        let ends_sent = raw.ends_with(['.', '!', '?', '…', '。', '！', '？', '\n']);
        if !raw.chars().any(is_unspaced_script) {
            out.push((raw, ends_sent));
            continue;
        }
        // Split mixed / unspaced CJK text on punctuation and script boundaries.
        let mut seg_start: Option<(usize, bool)> = None;
        for (i, c) in raw.char_indices() {
            let is_unsp = is_unspaced_script(c);
            let is_word_char = is_unsp || c.is_alphanumeric() || matches!(c, '-' | '\'');
            if is_word_char {
                match seg_start {
                    None => seg_start = Some((i, is_unsp)),
                    Some((s0, prev_unsp)) if prev_unsp != is_unsp => {
                        out.push((&raw[s0..i], false));
                        seg_start = Some((i, is_unsp));
                    }
                    _ => {}
                }
            } else if let Some((s0, _)) = seg_start.take() {
                let seg_end_sent = matches!(c, '.' | '!' | '?' | '…' | '。' | '！' | '？');
                out.push((&raw[s0..i], seg_end_sent));
            }
        }
        if let Some((s0, _)) = seg_start {
            out.push((&raw[s0..], ends_sent));
        }
    }
    out
}

/// Extract the top rare / OOV words and title bigrams from prioritized raw text sources using the model's BPE vocab.
pub fn extract_phrases(
    pieces: &[String],
    allowed_ids: &[u32],
    sources: &[(&str, f32)],
    max_phrases: usize,
) -> Vec<String> {
    if max_phrases == 0 || sources.is_empty() || pieces.is_empty() {
        return Vec::new();
    }
    let bpe = BpeEncoder::new(pieces, allowed_ids);
    let mut best: Vec<(String, String, f32)> = Vec::new();

    let mut add_cand = |key: String, display: String, score: f32| {
        if let Some(entry) = best.iter_mut().find(|e| e.0 == key) {
            if score > entry.2 {
                entry.1 = display;
                entry.2 = score;
            }
        } else {
            best.push((key, display, score));
        }
    };

    for &(text, src_weight) in sources {
        if text.is_empty() || src_weight <= 0.0 {
            continue;
        }
        let is_title = src_weight >= 1.8;
        let mut prev_sent_end = true;
        let mut prev_title_word: Option<(String, usize)> = None;

        for (raw, ends_sent) in tokenize_source_candidates(text) {
            let cleaned = clean_token(raw);
            let char_len = cleaned.chars().count();
            let has_unsp = cleaned.chars().any(is_unspaced_script);
            let min_chars = if has_unsp { 2 } else { 3 };
            let max_chars = if has_unsp { 8 } else { 32 };
            if char_len < min_chars || char_len > max_chars || !is_pronounceable(cleaned) {
                prev_sent_end = ends_sent;
                prev_title_word = None;
                continue;
            }

            let lower = to_lower(cleaned);
            let Some(lower_ids) = (if has_unsp {
                bpe.encode_raw(&lower).or_else(|| bpe.encode_word(&lower))
            } else {
                bpe.encode_word(&lower)
            }) else {
                prev_sent_end = ends_sent;
                prev_title_word = None;
                continue;
            };

            let (is_mid_cap, is_camel, is_acronym) = ortho_flags(cleaned, !prev_sent_end);
            let n_pieces = lower_ids.len();

            let keep = if n_pieces <= 1 {
                is_title
                    && ((is_camel || is_acronym) && char_len >= 3 || (has_unsp && char_len >= 2))
            } else {
                n_pieces <= 8
            };

            if keep {
                let avg_rank = lower_ids.iter().map(|&id| id as f32).sum::<f32>()
                    / (n_pieces as f32 * bpe.vocab_size as f32);
                let ortho = (if is_camel { 1.5 } else { 0.0 })
                    + (if is_mid_cap { 1.0 } else { 0.0 })
                    + (if is_acronym { 1.2 } else { 0.0 });
                let score = src_weight * (n_pieces as f32 + avg_rank + ortho);
                add_cand(lower.clone(), String::from(cleaned), score);
            }

            if is_title && !has_unsp && n_pieces <= 6 {
                if let Some((ref prev_w, prev_n)) = prev_title_word
                    && prev_n + n_pieces >= 3
                    && prev_n + n_pieces <= 9
                {
                    let bigram = format!("{prev_w} {cleaned}");
                    let bigram_key = to_lower(&bigram);
                    let score = src_weight * ((prev_n + n_pieces) as f32 + 1.5);
                    add_cand(bigram_key, bigram, score);
                }
                prev_title_word = Some((String::from(cleaned), n_pieces));
            } else {
                prev_title_word = None;
            }

            prev_sent_end = ends_sent;
        }
    }

    best.sort_by(|a, b| b.2.total_cmp(&a.2));
    best.truncate(max_phrases);
    best.into_iter().map(|(_, display, _)| display).collect()
}

fn clean_token(raw: &str) -> &str {
    let s = raw.trim_start_matches(|c: char| {
        matches!(
            c,
            '@' | '#'
                | '('
                | '['
                | '{'
                | '"'
                | '\''
                | '«'
                | '“'
                | '「'
                | '『'
                | '《'
                | '—'
                | '–'
                | '-'
        )
    });
    s.trim_end_matches(|c: char| !c.is_alphanumeric())
}

fn is_pronounceable(s: &str) -> bool {
    let mut letters = 0usize;
    let mut digits = 0usize;
    for c in s.chars() {
        if matches!(c, '_' | '/' | '=' | '\\') {
            return false;
        }
        if c.is_alphabetic() {
            letters += 1;
        } else if c.is_numeric() {
            digits += 1;
        } else if !matches!(c, '-' | '\'' | '’') {
            return false;
        }
    }
    letters >= 2 && digits <= 2
}

fn ortho_flags(s: &str, mid_sentence: bool) -> (bool, bool, bool) {
    let mut chars = s.chars();
    let first = chars.next().unwrap_or('a');
    let first_upper = first.is_uppercase();
    let mut has_lower = first.is_lowercase();
    let mut has_internal_upper = false;
    let mut all_upper = first_upper;
    let mut letter_count = usize::from(first.is_alphabetic());
    for c in chars {
        if c.is_alphabetic() {
            letter_count += 1;
            if c.is_uppercase() {
                if has_lower {
                    has_internal_upper = true;
                }
            } else {
                all_upper = false;
                if c.is_lowercase() {
                    has_lower = true;
                }
            }
        }
    }
    let is_acronym = all_upper && (3..=6).contains(&letter_count);
    let is_camel = has_internal_upper
        || (first_upper && has_lower && s.chars().skip(1).any(char::is_uppercase));
    let is_mid_cap = mid_sentence && first_upper && has_lower;
    (is_mid_cap, is_camel, is_acronym)
}

fn to_lower(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        out.extend(c.to_lowercase());
    }
    out
}

fn title_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut cap_next = true;
    for c in s.chars() {
        if c.is_whitespace() {
            out.push(c);
            cap_next = true;
        } else if cap_next {
            out.extend(c.to_uppercase());
            cap_next = false;
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_seq(cg: &ContextGraph, toks: &[u32]) -> f32 {
        let mut st = 0u32;
        let mut sum = 0.0f32;
        for &t in toks {
            let (ns, d) = cg.step(st, t);
            st = ns;
            sum += d;
        }
        sum + cg.finalize(st)
    }

    #[test]
    fn aho_corasick_complete_partial_overlap_and_suffix_refund() {
        let cg = ContextGraph::from_token_seqs(&[vec![10, 20, 30]], 64, 1.5);
        assert!((run_seq(&cg, &[10, 20, 30, 99]) - 4.5).abs() < 1e-5);
        assert!(run_seq(&cg, &[10, 20, 99]).abs() < 1e-5);
        assert!(run_seq(&cg, &[10, 20]).abs() < 1e-5);

        // Suffix match inside an aborted longer phrase: [20, 30] MUST retain +3.0!
        let cg_suf = ContextGraph::from_token_seqs(&[vec![10, 20, 30, 40], vec![20, 30]], 64, 1.5);
        assert!((run_seq(&cg_suf, &[10, 20, 30, 99]) - 3.0).abs() < 1e-5);
        assert!((run_seq(&cg_suf, &[10, 20, 30, 40]) - 6.0).abs() < 1e-5);

        // Overlapping phrases [10, 20, 30] + [20, 30, 40] on [10, 20, 30, 40]: MUST give 4 * 1.5 = +6.0 (no double count)!
        let cg_ov = ContextGraph::from_token_seqs(&[vec![10, 20, 30], vec![20, 30, 40]], 64, 1.5);
        assert!((run_seq(&cg_ov, &[10, 20, 30, 40]) - 6.0).abs() < 1e-5);

        // Overlapping prefix + aborted extension: [10, 20, 30] + [20, 30, 40, 50] on [10, 20, 30, 40, 99] -> +4.5!
        let cg_ov2 =
            ContextGraph::from_token_seqs(&[vec![10, 20, 30], vec![20, 30, 40, 50]], 64, 1.5);
        assert!((run_seq(&cg_ov2, &[10, 20, 30, 40, 99]) - 4.5).abs() < 1e-5);

        // Greedy committed-only step: zero credit on partial prefix, full credit on completion.
        let (gs1, gd1) = cg.step_committed(0, 10);
        let (gs2, gd2) = cg.step_committed(gs1, 20);
        let (_gs3, gd3) = cg.step_committed(gs2, 30);
        assert_eq!(gd1, 0.0);
        assert_eq!(gd2, 0.0);
        assert!((gd3 - 4.5).abs() < 1e-5);
    }

    #[test]
    fn cjk_unspaced_hotwords_and_prompt_extraction() {
        let pieces: Vec<String> = vec![
            "<blk>", "▁", "安", "达", "知", "识", "图", "谱", "▁Anda", "▁Bot",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let allowed: Vec<u32> = (1..pieces.len() as u32).collect();

        let cg = ContextGraph::from_phrases_and_sources(
            &pieces,
            &allowed,
            &["安达", "Anda"],
            &[("欢迎使用「知识图谱」功能", 1.5)],
            1.5,
        )
        .expect("build CJK + Latin context graph");

        // Mid-sentence CJK without `▁` ("安" = 2, "达" = 3) matches!
        assert!((run_seq(&cg, &[2, 3]) - 3.0).abs() < 1e-5);
        // Extracted 4-char CJK phrase ("知"=4, "识"=5, "图"=6, "谱"=7) matches mid-sentence!
        assert!((run_seq(&cg, &[4, 5, 6, 7]) - 6.0).abs() < 1e-5);
        // Single-token explicit hotword ("▁Anda" = 8) matches!
        assert!((run_seq(&cg, &[8]) - 1.5).abs() < 1e-5);
    }

    #[test]
    fn bpe_filter_drops_common_single_piece_words() {
        let pieces: Vec<String> = vec![
            "<blk>",
            "▁the",
            "▁channel",
            "▁official",
            "▁hello",
            "▁video",
            "▁t",
            "iny",
            "as",
            "r",
            "▁z",
            "ap",
            "<eou>",
            "form",
            "er",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let allowed: Vec<u32> = (1..pieces.len() as u32).collect();

        let extracted = extract_phrases(
            &pieces,
            &allowed,
            &[
                ("TinyASR", 2.0),
                (
                    "hello the official channel video about Zapformer https://t.me/test добрый",
                    1.0,
                ),
            ],
            10,
        );
        assert!(extracted.iter().any(|w| w.eq_ignore_ascii_case("TinyASR")));
        assert!(
            extracted
                .iter()
                .any(|w| w.eq_ignore_ascii_case("Zapformer"))
        );
        assert!(!extracted.iter().any(|w| w.eq_ignore_ascii_case("channel")));
        assert!(!extracted.iter().any(|w| w.eq_ignore_ascii_case("official")));
        assert!(!extracted.iter().any(|w| w.eq_ignore_ascii_case("video")));
    }

    #[test]
    fn context_never_panics_on_arbitrary_utf8_and_edge_cases() {
        let pieces: Vec<String> = vec!["<blk>", "▁a", "b", "▁д", "о", "б", "р", "ы", "й"]
            .into_iter()
            .map(String::from)
            .collect();
        let allowed: Vec<u32> = (1..pieces.len() as u32).collect();
        let nasty = [
            "",
            " ",
            "@",
            "@@@",
            "д",
            "д@а",
            "добрый день 🎉🚀🔥",
            "مرحبا بالعالم 中文 日本語 한국어 ខ្មែរ",
            "e\u{0301}xample\u{200d}test",
            "https://t.me/канал/123 user@домен.рф",
            "a_b_c 1234567890 ---...!!!",
        ];
        for s in nasty {
            let _ = ContextGraph::from_sources(&pieces, &allowed, &[(s, 2.0), (s, 1.0)], f32::NAN);
            let _ = ContextGraph::from_sources(&pieces, &allowed, &[(s, -1.0)], f32::INFINITY);
            let _ = ContextGraph::from_phrases(&pieces, &allowed, &[s], 0.0);
        }
        if let Some(cg) = ContextGraph::from_phrases(&pieces, &allowed, &["добрый"], 1.5) {
            let _ = cg.step(u32::MAX, u32::MAX);
            let _ = cg.delta(u32::MAX, u32::MAX);
            let _ = cg.step_committed(u32::MAX, u32::MAX);
            let _ = cg.finalize(u32::MAX);
        }
    }

    #[test]
    fn dp_bpe_finds_minimum_piece_segmentation() {
        let pieces: Vec<String> = vec!["<blk>", "▁Avias", "▁Avia", "sales", "a", "l", "e", "s"]
            .into_iter()
            .map(String::from)
            .collect();
        let allowed: Vec<u32> = (1..pieces.len() as u32).collect();
        let bpe = BpeEncoder::new(&pieces, &allowed);
        assert_eq!(bpe.encode_word("Aviasales"), Some(vec![2, 3]));
    }

    #[test]
    fn max_bonus_bounds_hold_for_all_states_and_tokens() {
        let seqs = vec![
            vec![1, 2, 3, 4],
            vec![2, 3],
            vec![3, 4, 5],
            vec![2, 3, 4, 5, 6],
            vec![7],
        ];
        let cg = ContextGraph::from_token_seqs(&seqs, 16, 1.4);
        for u in 0..cg.nodes.len() {
            let d = cg.nodes[u].depth;
            let max_m = 1u32 << d;
            for m in 0..max_m {
                let st = (u as u32) | (m << 16);
                for tok in 1..10u32 {
                    assert!(
                        cg.delta(st, tok) <= cg.max_step_bonus() + 1e-5,
                        "step bound violated at u={u} m={m:#b} tok={tok}"
                    );
                    assert!(
                        cg.delta_committed(st, tok) <= cg.max_committed_bonus() + 1e-5,
                        "committed bound violated at u={u} m={m:#b} tok={tok}"
                    );
                }
            }
        }
    }
}
