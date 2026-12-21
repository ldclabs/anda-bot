//! Ephemeral, single-use pairing between a voice socket and a foreground
//! request by the same caller. A preview never blocks or modifies inference.
use anda_core::Principal;
use anda_engine::model::{CompletionText, TextObserver};
use parking_lot::Mutex;
use serde_json::{Map, Value};
use std::{collections::HashMap, sync::Arc};
use tokio::sync::{mpsc, oneshot};

use crate::{tts::SpeechEvent, util::request_meta::keys};

type Input = mpsc::Receiver<SpeechEvent>;

/// The model streams text much faster than it is spoken, and live TTS reads
/// these events only as playback advances. A full queue ends the preview, so
/// it holds a whole reply: every event but the step markers carries text that
/// `tts.max_text_length` (4096 characters by default) bounds. Tokio allocates
/// channel blocks on demand, not for the whole capacity.
const PREVIEW_EVENTS: usize = 4096;

#[derive(Default)]
pub(super) struct Replies(Mutex<HashMap<(Principal, String), oneshot::Sender<Input>>>);

impl Replies {
    pub fn register(&self, caller: Principal, id: String) -> oneshot::Receiver<Input> {
        let (tx, rx) = oneshot::channel();
        let mut pending = self.0.lock();
        pending.retain(|_, tx| !tx.is_closed());
        pending.insert((caller, id), tx);
        rx
    }

    pub fn claim(&self, caller: &Principal, meta: &Map<String, Value>) -> Option<SpokenReply> {
        if !meta.get(keys::VOICE_REPLY)?.as_bool()? {
            return None;
        }
        let id = meta.get(keys::VOICE_STREAM)?.as_str()?;
        let pending = self.0.lock().remove(&(*caller, id.to_owned()))?;
        let (tx, rx) = mpsc::channel(PREVIEW_EVENTS);
        pending.send(rx).ok()?;
        Some(SpokenReply(Arc::new(Mutex::new(Preview::new(tx)))))
    }
}

pub(super) struct SpokenReply(Arc<Mutex<Preview>>);

impl SpokenReply {
    pub fn observer(&self) -> TextObserver {
        let preview = self.0.clone();
        Arc::new(move |event| preview.lock().update(event))
    }

    pub fn next_step(&self) {
        self.0.lock().next_step();
    }

    pub fn finish(self) {
        self.0.lock().finish();
    }
}

struct Preview {
    tx: Option<mpsc::Sender<SpeechEvent>>,
    cleaner: SpeechCleaner,
    pending: String,
    step_started: bool,
    step_sent: bool,
    step_ended: bool,
    ever_sent: bool,
    needs_break: bool,
    suppressed: bool,
}

impl Preview {
    fn new(tx: mpsc::Sender<SpeechEvent>) -> Self {
        Self {
            tx: Some(tx),
            cleaner: SpeechCleaner::default(),
            pending: String::new(),
            step_started: false,
            step_sent: false,
            step_ended: false,
            ever_sent: false,
            needs_break: false,
            suppressed: false,
        }
    }

    fn send(&mut self, event: SpeechEvent) -> bool {
        let Some(tx) = &self.tx else {
            return false;
        };
        if tx.try_send(event).is_ok() {
            true
        } else {
            self.tx = None;
            false
        }
    }

    fn update(&mut self, event: CompletionText<'_>) {
        if self.tx.is_none() {
            return;
        }
        match event {
            CompletionText::Start => {
                self.pending.clear();
                self.cleaner.reset();
                self.suppressed = false;
                // Audio already heard in this attempt cannot be retracted or replayed on retry.
                if self.step_sent {
                    self.tx = None;
                    return;
                }
                if !self.step_started && self.send(SpeechEvent::Start) {
                    self.step_started = true;
                    self.step_ended = false;
                }
            }
            CompletionText::Suppress => {
                // Flush any already-sanitized lead-in phrase before closing the
                // step, or discard buffered noise if nothing was flushed yet.
                if self.step_sent {
                    let tail = self.cleaner.finish();
                    self.pending.push_str(&tail);
                    self.flush();
                } else {
                    self.pending.clear();
                    self.cleaner.reset();
                }
                self.suppressed = true;
                if (self.step_started || self.step_sent) && !self.step_ended {
                    self.send(SpeechEvent::StepEnd);
                    self.step_started = false;
                    self.step_ended = true;
                }
            }
            CompletionText::Delta(s) if !self.suppressed => {
                if self.pending.len() + s.len() > 65536 {
                    self.pending.clear();
                    self.cleaner.reset();
                    self.suppressed = true;
                    return;
                }
                let cleaned = self.cleaner.push(s);
                if cleaned.is_empty() {
                    return;
                }
                self.pending.push_str(&cleaned);
                if self.should_flush(&cleaned) {
                    self.flush();
                }
            }
            _ => {}
        }
    }

    fn should_flush(&self, recent: &str) -> bool {
        let char_count = self.pending.chars().count();
        let limit = if self.ever_sent { 48 } else { 12 };
        if char_count >= limit && !ends_mid_numeric_punct(&self.pending) {
            return true;
        }
        if recent.contains(['。', '！', '？', '，', '；', '：', '!', '?', '\n']) {
            return true;
        }
        if recent.contains(['.', ',']) && has_safe_ascii_punct_boundary(&self.pending) {
            return true;
        }
        false
    }

    fn next_step(&mut self) {
        if !self.suppressed {
            let tail = self.cleaner.finish();
            self.pending.push_str(&tail);
            self.flush();
        } else {
            self.pending.clear();
            self.cleaner.reset();
        }
        if (self.step_started || self.step_sent) && !self.step_ended {
            self.send(SpeechEvent::StepEnd);
        }
        self.needs_break |= self.ever_sent;
        self.step_started = false;
        self.step_sent = false;
        self.step_ended = false;
        self.suppressed = false;
    }

    fn finish(&mut self) {
        if self.suppressed {
            self.pending.clear();
            self.cleaner.reset();
            self.tx = None;
            return;
        }
        let tail = self.cleaner.finish();
        self.pending.push_str(&tail);
        self.flush();
        if let Some(tx) = self.tx.take() {
            let _ = tx.try_send(SpeechEvent::Finish);
        }
    }

    fn flush(&mut self) {
        if self.pending.trim().is_empty() {
            return;
        }
        let mut text = std::mem::take(&mut self.pending);
        if self.needs_break {
            text.insert(0, '\n');
            self.needs_break = false;
        }
        if self.send(SpeechEvent::Text(text)) {
            self.step_sent = true;
            self.ever_sent = true;
        }
    }
}

/// Do not split immediately after a digit followed by `.` or `,` (e.g. `0.` in
/// `0.5` or `1,` in `1,000`), because the next delta may continue the number.
fn ends_mid_numeric_punct(text: &str) -> bool {
    let mut iter = text.chars().rev();
    matches!(iter.next(), Some('.' | ',')) && matches!(iter.next(), Some(c) if c.is_ascii_digit())
}

/// True when `text` contains an ASCII `.` or `,` that is not part of a number,
/// version string, or file name (e.g. `0.5`, `v0.16.7`, `main.rs`).
fn has_safe_ascii_punct_boundary(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if !matches!(c, '.' | ',') {
            continue;
        }
        let prev = i.checked_sub(1).map(|idx| chars[idx]);
        let next = chars.get(i + 1).copied();
        if next.is_some_and(|n| n.is_ascii_alphanumeric()) {
            continue;
        }
        if next.is_none() && prev.is_some_and(|p| p.is_ascii_digit()) {
            continue;
        }
        return true;
    }
    false
}

/// Incremental Markdown, `<think>...</think>`, code-fence, URL, and emoji
/// filter for streaming TTS previews.
#[derive(Default)]
struct SpeechCleaner {
    /// Lookahead buffer for partial `<think` / `</think>`, fences, URLs, or links.
    raw: String,
    in_think: bool,
    in_fence: bool,
    fence_char: char,
    fence_info_line: bool,
    at_line_start: bool,
    in_bracket: bool,
    bracket_is_image: bool,
    bracket_buf: String,
    expect_link_paren: bool,
    in_link_url: bool,
    in_bare_url: bool,
    prev_was_space: bool,
    initialized: bool,
}

impl SpeechCleaner {
    fn reset(&mut self) {
        *self = Self::default();
        self.at_line_start = true;
        self.initialized = true;
    }

    fn ensure_init(&mut self) {
        if !self.initialized {
            self.at_line_start = true;
            self.initialized = true;
        }
    }

    fn push(&mut self, delta: &str) -> String {
        self.ensure_init();
        self.raw.push_str(delta);
        self.drain(false)
    }

    fn finish(&mut self) -> String {
        self.ensure_init();
        self.drain(true)
    }

    fn drain(&mut self, eof: bool) -> String {
        let mut out = String::new();
        loop {
            if self.raw.is_empty() {
                break;
            }
            if self.in_think {
                if let Some(end) = find_think_close(&self.raw) {
                    self.raw.drain(..end);
                    self.in_think = false;
                    self.at_line_start = true;
                    continue;
                }
                if !eof {
                    // Keep up to 16 trailing bytes in case `</think...>` spans chunks.
                    let keep = tail_utf8_len(&self.raw, 16);
                    let drop_len = self.raw.len() - keep;
                    if drop_len > 0 {
                        self.raw.drain(..drop_len);
                    }
                } else {
                    self.raw.clear();
                }
                break;
            }

            if self.in_fence {
                if self.fence_info_line {
                    if let Some(nl) = self.raw.find('\n') {
                        self.raw.drain(..=nl);
                        self.fence_info_line = false;
                        self.at_line_start = true;
                        continue;
                    }
                    self.raw.clear();
                    break;
                }
                if let Some(nl) = self.raw.find('\n') {
                    let line = &self.raw[..nl];
                    let trimmed = line.trim();
                    let closes =
                        trimmed.len() >= 3 && trimmed.chars().all(|c| c == self.fence_char);
                    self.raw.drain(..=nl);
                    if closes {
                        self.in_fence = false;
                        self.at_line_start = true;
                    }
                    continue;
                }
                if eof {
                    self.raw.clear();
                }
                break;
            }

            if self.in_link_url {
                if let Some(pos) = self.raw.find([')', '\n']) {
                    let ch = self.raw.as_bytes()[pos];
                    self.raw.drain(..=pos);
                    self.in_link_url = false;
                    if ch == b'\n' {
                        self.emit_char(&mut out, '\n');
                    }
                    continue;
                }
                self.raw.clear();
                break;
            }

            if self.in_bare_url {
                let mut end = None;
                for (i, ch) in self.raw.char_indices() {
                    if ch.is_whitespace()
                        || matches!(ch, '。' | '，' | '！' | '？' | ')' | ']' | '>')
                    {
                        end = Some(i);
                        break;
                    }
                }
                if let Some(pos) = end {
                    self.raw.drain(..pos);
                    self.in_bare_url = false;
                    continue;
                }
                self.raw.clear();
                break;
            }

            if self.expect_link_paren {
                if self.raw.starts_with('(') {
                    self.raw.drain(..1);
                    self.expect_link_paren = false;
                    self.in_link_url = true;
                    if !self.bracket_is_image {
                        let label = std::mem::take(&mut self.bracket_buf);
                        self.emit_clean_str(&mut out, &label);
                    } else {
                        self.bracket_buf.clear();
                    }
                    self.bracket_is_image = false;
                    continue;
                }
                // Not a Markdown link; flush literal bracket contents.
                self.expect_link_paren = false;
                if self.bracket_is_image {
                    self.emit_char(&mut out, '!');
                }
                let literal = std::mem::take(&mut self.bracket_buf);
                self.emit_clean_str(&mut out, &literal);
                self.bracket_is_image = false;
                continue;
            }

            if self.in_bracket {
                if let Some(pos) = self.raw.find([']', '\n']) {
                    let ch = self.raw.as_bytes()[pos];
                    self.bracket_buf.push_str(&self.raw[..pos]);
                    self.raw.drain(..=pos);
                    self.in_bracket = false;
                    if ch == b']' && self.bracket_buf.len() <= 256 {
                        self.expect_link_paren = true;
                    } else {
                        let literal = std::mem::take(&mut self.bracket_buf);
                        if !self.bracket_is_image {
                            self.emit_clean_str(&mut out, &literal);
                        }
                        self.bracket_is_image = false;
                        if ch == b'\n' {
                            self.emit_char(&mut out, '\n');
                        }
                    }
                    continue;
                }
                if self.bracket_buf.len() + self.raw.len() > 256 || eof {
                    self.bracket_buf.push_str(&self.raw);
                    self.raw.clear();
                    self.in_bracket = false;
                    let literal = std::mem::take(&mut self.bracket_buf);
                    if !self.bracket_is_image {
                        self.emit_clean_str(&mut out, &literal);
                    }
                    self.bracket_is_image = false;
                    continue;
                }
                self.bracket_buf.push_str(&self.raw);
                self.raw.clear();
                break;
            }

            // Detect `<think` even across deltas.
            if self.raw.starts_with('<') {
                const TAG: &[u8] = b"<think";
                let bytes = self.raw.as_bytes();
                if bytes.len() >= TAG.len() {
                    if bytes[..TAG.len()].eq_ignore_ascii_case(TAG) {
                        self.in_think = true;
                        self.raw.drain(..TAG.len());
                        continue;
                    }
                } else if !eof && TAG[..bytes.len()].eq_ignore_ascii_case(bytes) {
                    break;
                }
            }

            // Detect fenced code blocks and line-start Markdown prefixes.
            if self.at_line_start {
                if self.raw.starts_with(' ') || self.raw.starts_with('\t') {
                    self.raw.drain(..1);
                    continue;
                }
                if self.raw.starts_with('`') || self.raw.starts_with('~') {
                    let fc = self.raw.chars().next().unwrap();
                    let count = self.raw.chars().take_while(|&c| c == fc).count();
                    if count >= 3 {
                        self.in_fence = true;
                        self.fence_char = fc;
                        self.fence_info_line = true;
                        self.raw.drain(..count);
                        continue;
                    } else if !eof && count == self.raw.len() {
                        break;
                    }
                }
                if self.raw.starts_with('#') || self.raw.starts_with('>') {
                    self.raw.drain(..1);
                    continue;
                }
                if self.raw.starts_with("- ")
                    || self.raw.starts_with("* ")
                    || self.raw.starts_with("+ ")
                {
                    self.raw.drain(..2);
                    continue;
                }
                if !eof && matches!(self.raw.as_str(), "-" | "*" | "+") {
                    break;
                }
            }

            // Detect image `![alt](url)` or link `[label](url)`.
            if self.raw.starts_with("![") {
                self.raw.drain(..2);
                self.in_bracket = true;
                self.bracket_is_image = true;
                self.bracket_buf.clear();
                continue;
            }
            if !eof && self.raw == "!" && (self.at_line_start || self.prev_was_space) {
                break;
            }
            if self.raw.starts_with('[') {
                self.raw.drain(..1);
                self.in_bracket = true;
                self.bracket_is_image = false;
                self.bracket_buf.clear();
                continue;
            }

            // Strip bare http:// or https:// URLs.
            if self.raw.starts_with("https://") || self.raw.starts_with("http://") {
                self.in_bare_url = true;
                continue;
            }
            if !eof && is_url_prefix(&self.raw) {
                break;
            }

            let ch = self.raw.chars().next().unwrap();
            self.raw.drain(..ch.len_utf8());
            self.emit_char(&mut out, ch);
        }

        // An unclosed `[` holds the rest of the step; speak it as text.
        if eof && self.in_bracket {
            self.in_bracket = false;
            let literal = std::mem::take(&mut self.bracket_buf);
            if !self.bracket_is_image {
                self.emit_clean_str(&mut out, &literal);
            }
            self.bracket_is_image = false;
        }
        if eof && self.expect_link_paren {
            self.expect_link_paren = false;
            if self.bracket_is_image {
                self.emit_char(&mut out, '!');
            }
            let literal = std::mem::take(&mut self.bracket_buf);
            self.emit_clean_str(&mut out, &literal);
            self.bracket_is_image = false;
        }
        out
    }

    fn emit_clean_str(&mut self, out: &mut String, text: &str) {
        for ch in text.chars() {
            self.emit_char(out, ch);
        }
    }

    fn emit_char(&mut self, out: &mut String, ch: char) {
        if ch == '\n' {
            self.at_line_start = true;
            self.prev_was_space = false;
            out.push('\n');
            return;
        }
        self.at_line_start = false;
        let Some(ch) = normalize_speech_char(ch) else {
            return;
        };
        if ch == ' ' {
            if !self.prev_was_space {
                out.push(' ');
                self.prev_was_space = true;
            }
        } else {
            out.push(ch);
            self.prev_was_space = false;
        }
    }
}

fn find_think_close(s: &str) -> Option<usize> {
    let lower = s.to_ascii_lowercase();
    let start = lower.find("</think")?;
    let end = lower[start..].find('>')?;
    Some(start + end + 1)
}

fn tail_utf8_len(s: &str, max_bytes: usize) -> usize {
    if s.len() <= max_bytes {
        return s.len();
    }
    let mut start = s.len() - max_bytes;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    s.len() - start
}

fn is_url_prefix(s: &str) -> bool {
    (s.len() < 8 && "https://".starts_with(s)) || (s.len() < 7 && "http://".starts_with(s))
}

fn normalize_speech_char(ch: char) -> Option<char> {
    if matches!(
        ch as u32,
        0x200D
            | 0xFE0E
            | 0xFE0F
            | 0x2600..=0x27BF
            | 0x1F000..=0x1FAFF
            | 0xE0020..=0xE007F
    ) {
        return None;
    }
    match ch {
        '`' | '*' | '_' | '#' => None,
        '\r' | '\t' | '\u{00a0}' => Some(' '),
        '—' | '–' => Some('，'),
        _ => Some(ch),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anda_engine::model::CompletionText::*;
    use serde_json::json;

    #[tokio::test]
    async fn preview_is_caller_scoped_single_use_and_finishes_only_once() {
        let replies = Replies::default();
        let caller = Principal::anonymous();
        let rx = replies.register(caller, "id".into());
        let meta = json!({"voice_reply":true, "voice_stream":"id"});
        let meta = meta.as_object().unwrap();
        assert!(
            replies
                .claim(&Principal::management_canister(), meta)
                .is_none()
        );
        let reply = replies.claim(&caller, meta).unwrap();
        assert!(replies.claim(&caller, meta).is_none());
        let mut rx = rx.await.unwrap();
        let observe = reply.observer();
        for event in [
            Start,
            Delta("tool"),
            Suppress,
            Delta("skip."),
            Start,
            Delta("你好，"),
        ] {
            observe(event);
        }
        assert_eq!(rx.try_recv().unwrap(), SpeechEvent::Start);
        assert_eq!(rx.try_recv().unwrap(), SpeechEvent::StepEnd);
        assert_eq!(rx.try_recv().unwrap(), SpeechEvent::Start);
        assert_eq!(rx.try_recv().unwrap(), SpeechEvent::Text("你好，".into()));
        observe(Delta("世界"));
        reply.finish();
        assert_eq!(rx.recv().await, Some(SpeechEvent::Text("世界".into())));
        assert_eq!(rx.recv().await, Some(SpeechEvent::Finish));
        assert_eq!(rx.recv().await, None);
    }

    #[tokio::test]
    async fn long_reply_survives_a_speaker_that_reads_behind_the_model() {
        let replies = Replies::default();
        let caller = Principal::anonymous();
        let rx = replies.register(caller, "id".into());
        let meta = json!({"voice_reply":true, "voice_stream":"id"});
        let reply = replies.claim(&caller, meta.as_object().unwrap()).unwrap();
        let mut rx = rx.await.unwrap();
        let observe = reply.observer();
        // Every clause flushes, and playback reads nothing until the model ends.
        observe(Start);
        for _ in 0..200 {
            observe(Delta("好的，"));
        }
        reply.finish();
        let mut texts = 0;
        let mut last = None;
        while let Some(event) = rx.recv().await {
            texts += usize::from(matches!(event, SpeechEvent::Text(_)));
            last = Some(event);
        }
        assert_eq!(texts, 200);
        assert_eq!(last, Some(SpeechEvent::Finish));
    }

    #[test]
    fn unclosed_bracket_text_is_spoken_when_the_step_ends() {
        let mut cleaner = SpeechCleaner::default();
        assert_eq!(cleaner.push("区间是 [0, 1"), "区间是 ");
        assert_eq!(cleaner.finish(), "0, 1");
    }

    #[test]
    fn suppress_split_thinking_and_do_not_replay_retries() {
        let (tx, mut rx) = mpsc::channel(16);
        let mut preview = Preview::new(tx);
        for event in [
            Start,
            Delta("<th"),
            Delta("ink>hidden."),
            Start,
            Delta("once."),
            Start,
            Delta("once."),
        ] {
            preview.update(event);
        }
        assert_eq!(rx.try_recv().unwrap(), SpeechEvent::Start);
        assert_eq!(rx.try_recv().unwrap(), SpeechEvent::Text("once.".into()));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn resumes_speech_after_closed_think_tag_and_strips_markdown_code_and_urls() {
        let (tx, mut rx) = mpsc::channel(32);
        let mut preview = Preview::new(tx);
        for event in [
            Start,
            Delta("<think>secret</th"),
            Delta("ink>**你好**，请看 [文档](https://example.com/a) 和 "),
            Delta("https://example.com/raw ！\n```rust\nfn main() {}\n```\n"),
            Delta("版本 v0."),
            Delta("16."),
            Delta("7 已就绪。"),
        ] {
            preview.update(event);
        }
        preview.finish();
        let mut texts = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let SpeechEvent::Text(t) = ev {
                texts.push(t);
            }
        }
        let combined = texts.concat();
        assert!(!combined.contains("secret"), "got: {combined}");
        assert!(!combined.contains("https://"), "got: {combined}");
        assert!(!combined.contains("fn main"), "got: {combined}");
        assert!(!combined.contains("**"), "got: {combined}");
        assert!(combined.contains("你好"), "got: {combined}");
        assert!(combined.contains("文档"), "got: {combined}");
        assert!(combined.contains("v0.16.7"), "got: {combined}");
        // Ensure `v0.16.7` was not split across flushes on its dots.
        assert!(
            texts.iter().any(|t| t.contains("v0.16.7")),
            "version was split: {texts:?}"
        );
    }

    #[tokio::test]
    async fn continues_live_speech_across_tool_steps_and_allows_ordinary_angle_brackets() {
        let replies = Replies::default();
        let caller = Principal::anonymous();
        let rx = replies.register(caller, "id".into());
        let meta = json!({"voice_reply":true, "voice_stream":"id"});
        let reply = replies.claim(&caller, meta.as_object().unwrap()).unwrap();
        let mut rx = rx.await.unwrap();
        let observe = reply.observer();

        // Step 1 speaks a progress note before invoking a tool.
        for event in [Start, Delta("我帮你查一下。"), Suppress, Delta("ignored")] {
            observe(event);
        }
        assert_eq!(rx.try_recv().unwrap(), SpeechEvent::Start);
        assert_eq!(
            rx.try_recv().unwrap(),
            SpeechEvent::Text("我帮你查一下。".into())
        );
        assert_eq!(rx.try_recv().unwrap(), SpeechEvent::StepEnd);
        reply.next_step();

        // Step 2 speaks the final answer, including an ordinary `<` comparison split across deltas.
        for event in [Start, Delta("温度 "), Delta("<"), Delta(" 5 度。")] {
            observe(event);
        }
        reply.finish();
        assert_eq!(rx.recv().await, Some(SpeechEvent::Start));
        assert_eq!(
            rx.recv().await,
            Some(SpeechEvent::Text("\n温度 < 5 度。".into()))
        );
        assert_eq!(rx.recv().await, Some(SpeechEvent::Finish));
        assert_eq!(rx.recv().await, None);
    }

    #[tokio::test]
    async fn suppressed_final_step_drops_channel_without_finish() {
        let replies = Replies::default();
        let caller = Principal::anonymous();
        let rx = replies.register(caller, "id".into());
        let meta = json!({"voice_reply":true, "voice_stream":"id"});
        let reply = replies.claim(&caller, meta.as_object().unwrap()).unwrap();
        let mut rx = rx.await.unwrap();
        let observe = reply.observer();

        for event in [Start, Delta("我帮你查一下。"), Suppress] {
            observe(event);
        }
        reply.next_step();
        for event in [Start, Suppress, Delta("commentary")] {
            observe(event);
        }
        reply.finish();

        assert_eq!(rx.recv().await, Some(SpeechEvent::Start));
        assert_eq!(
            rx.recv().await,
            Some(SpeechEvent::Text("我帮你查一下。".into()))
        );
        assert_eq!(rx.recv().await, Some(SpeechEvent::StepEnd));
        assert_eq!(rx.recv().await, Some(SpeechEvent::Start));
        assert_eq!(rx.recv().await, Some(SpeechEvent::StepEnd));
        // Final suppressed step must close the channel without SpeechEvent::Finish
        // so downstream TTS does not treat the partial multi-step reply as complete.
        assert_eq!(rx.recv().await, None);
    }
}
