//! On-device multilingual speech recognition (`tinyasr` v10: Zapformer & Zipformer2 transducers, Silero VAD,
//! `tinylid` spoken language identification, and `tinypar` paragraph formatting) with zero runtime dependencies.
//!
//! Two recognition modes:
//!
//! - [`Session`]: live streaming audio. A stateful causal streaming pass provides immediate partial words while an
//!   incremental fbank-cached full-context pass refines the open sentence at pauses and periodic intervals.
//! - [`Transcription`]: finished recordings fed in chunks. Runs the full-context pass piece-by-piece over bounded
//!   sliding memory, sharing EOU encoder outputs with beam search.
//!
//! Both recognize in a single target language given at construction; use [`lid::Model::detect`] /
//! [`lid::Model::detect_voiced`] to select among candidate languages.

#![deny(unsafe_code)]

use std::path::Path;
use std::sync::Arc;

/// Snapshot of upstream `models.json` bundled as an offline fallback manifest.
pub const EMBEDDED_MODELS_JSON: &str = include_str!("../models.json");

mod context;
mod fbank;
mod file;
mod kernels;
pub mod lid;
mod model;
mod onnx;
mod par;
mod pool;
mod session;
mod text;
mod tinypar;
mod vad;
mod zapformer;

pub use context::DEFAULT_CONTEXT_SCORE;
pub use file::Transcription;
pub use session::Session;
pub use vad::{Vad, VadState};

/// Sample rate of all input audio (mono `f32` in `[-1, 1]`).
pub const SAMPLE_RATE: u32 = 16_000;

/// Default beam width of the full-context pass (`1` = greedy).
pub const DEFAULT_BEAM: usize = 4;

/// Format version of the library and the `.tzf` model packs it reads (`v10`).
pub fn version() -> u32 {
    10
}

fn one_lang(codes: &[&str], lang: &str) -> Result<usize, String> {
    let lang = lang.trim();
    let same = |a: &str, b: &str| {
        a.len() == b.len()
            && a.bytes().zip(b.bytes()).all(|(a, b)| {
                a.eq_ignore_ascii_case(&b) || (matches!(a, b'-' | b'_') && matches!(b, b'-' | b'_'))
            })
    };
    let what = if lang.is_empty() {
        "no language given: "
    } else if lang.contains([',', ';', ' ', '|', '+']) {
        "several languages given: "
    } else if let Some(k) = codes.iter().position(|c| same(c, lang)) {
        return Ok(k);
    } else if let Some(k) = codes
        .iter()
        .position(|c| c.split(['-', '_']).next().is_some_and(|b| same(b, lang)))
    {
        return Ok(k);
    } else {
        "this model does not have the language given: "
    };
    let mut e = String::from(what);
    e.push_str("tinyasr recognizes in exactly one, of this model's: ");
    e.push_str(&codes.join(", "));
    e.push_str(". To choose among several, run tinylid first (tinylid_detect; Rust: lid::Model::detect) and pass its answer");
    Err(e)
}

/// A recognized word or character unit with punctuation and timestamps (`s` from start of audio).
#[derive(Clone, Debug, PartialEq)]
pub struct Word {
    pub text: String,
    pub start: f32,
    pub end: f32,
    pub join: bool,
}

/// Streaming recognition events emitted in order by [`Session`].
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// Final committed words; never change subsequently.
    Commit(Vec<Word>),
    /// Replaces all committed words of the session (emitted at `finish` when `tinypar` formats paragraphs).
    Replace(Vec<Word>),
    /// Uncommitted words replacing the previous `Partial`: `open` from full-context re-decode, `tail` from live stream.
    Partial { open: Vec<Word>, tail: Vec<Word> },
    /// End-of-turn head diagnostic `(time_s, prob_finished)`.
    Eou { at: f32, p: f32 },
}

/// In-memory model byte slices.
pub struct Files<'a> {
    /// Uncompressed `.tzf` recognizer bytes.
    pub asr: &'a [u8],
    /// `silero_vad.onnx` (v5 or v6) bytes.
    pub vad: &'a [u8],
}

/// Loaded read-only ASR + VAD (+ optional `tinypar`) bundle; safe to share across concurrent sessions.
pub struct Models {
    asr: model::Model,
    vad: Vad,
    pub(crate) para: Option<tinypar::TinyPar>,
    exec: Option<Arc<par::Pool>>,
}

impl Models {
    pub fn load(f: Files) -> Result<Models, &'static str> {
        Ok(Models {
            asr: crate::model::Model::from_bytes(f.asr)?,
            vad: Vad::from_onnx(f.vad)?,
            para: None,
            exec: None,
        })
    }

    /// Stream-load `.tzf` weights directly from disk one tensor at a time without holding the whole file in RAM.
    pub fn load_file(asr: impl AsRef<Path>, vad: impl AsRef<Path>) -> Result<Models, &'static str> {
        let vad_bytes = std::fs::read(vad).map_err(|_| "vad file: cannot read")?;
        Ok(Models {
            asr: crate::model::Model::from_file(asr.as_ref())?,
            vad: Vad::from_onnx(&vad_bytes)?,
            para: None,
            exec: None,
        })
    }

    /// Bind an optional `tinypar` paragraph / line-break model (`.tpar`, uncompressed). `None` disables paragraphing.
    pub fn set_para(&mut self, para: Option<&[u8]>) -> Result<(), &'static str> {
        self.para = match para {
            Some(bytes) if !bytes.is_empty() => Some(tinypar::TinyPar::from_bytes(bytes)?),
            _ => None,
        };
        Ok(())
    }

    /// Bind an optional `tinypar` model from a file path. `None` disables paragraphing.
    pub fn set_para_file(&mut self, para: Option<&Path>) -> Result<(), &'static str> {
        self.para = match para {
            Some(p) => {
                let bytes = std::fs::read(p).map_err(|_| "para file: cannot read")?;
                if bytes.is_empty() {
                    None
                } else {
                    Some(tinypar::TinyPar::from_bytes(&bytes)?)
                }
            }
            None => None,
        };
        Ok(())
    }

    /// Run heavy encoder / GEMM steps on up to `threads` threads (`1` = calling thread only).
    pub fn set_threads(&mut self, threads: usize) {
        self.exec = (threads > 1).then(|| Arc::new(par::Pool::new(threads)));
    }

    /// Execute `body` with this model's thread pool while keeping thread-local scratch buffers warm across calls.
    fn with_threads<R>(&self, body: impl FnOnce() -> R) -> R {
        par::enter(self.exec.as_ref(), body)
    }

    /// Supported language codes of the loaded recognizer in model order.
    pub fn langs(&self) -> Vec<&str> {
        self.asr.langs.iter().map(|l| l.code.as_str()).collect()
    }

    fn one_lang(&self, lang: &str) -> Result<usize, String> {
        one_lang(&self.langs(), lang)
    }

    fn code(&self, k: usize) -> &str {
        &self.asr.langs[k].code
    }

    /// Streaming chunk duration of the recognizer (`ms`).
    pub fn chunk_ms(&self) -> u32 {
        (self.asr.chunk * 20) as u32
    }

    fn eou(&self, turn: &[f32], lang: usize) -> Option<f32> {
        self.asr.full_head(turn, lang).1
    }
}

/// Live [`Session`] settings.
pub struct Options {
    pub clock: Option<Box<dyn Fn() -> f64>>,
    pub decode_rtf: f32,
    pub beam: usize,
    pub low_cpu: bool,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            clock: None,
            decode_rtf: 0.1,
            beam: DEFAULT_BEAM,
            low_cpu: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::one_lang;

    #[test]
    fn exactly_one_language() {
        let uz = ["en", "uz-Latn", "uz-Latin-Russian", "uz-Cyrl"];
        for (k, c) in uz.iter().enumerate() {
            assert_eq!(one_lang(&uz, c), Ok(k));
        }
        assert_eq!(one_lang(&uz, " UZ_cyrl "), Ok(3));
        assert_eq!(one_lang(&["bg", "sr", "sr_latn"], "sr"), Ok(1));
        assert_eq!(one_lang(&["bg", "sr", "sr_latn"], "sr-Latn"), Ok(2));
        assert_eq!(one_lang(&uz, "uz"), Ok(1));
        assert_eq!(one_lang(&["nl", "no-Bokmål", "no-Nynorsk"], "no"), Ok(1));
        assert_eq!(one_lang(&["fa"], "fa"), Ok(0));
        assert!(one_lang(&["fa"], "").is_err());
        assert!(one_lang(&["fa"], "en").is_err());
        assert!(one_lang(&["fa"], "fa,en").is_err());
    }

    #[test]
    fn several_or_none_point_to_tinylid() {
        let m = ["en", "ru", "uk"];
        for (lang, why) in [
            ("", "no language"),
            (" ", "no language"),
            ("en,ru", "several"),
            ("en ru", "several"),
            ("en,", "several"),
            ("de", "does not have"),
            ("e", "does not have"),
        ] {
            let e = one_lang(&m, lang).unwrap_err();
            assert!(
                e.contains(why) && e.contains("en, ru, uk") && e.contains("tinylid_detect"),
                "{lang:?}: {e}"
            );
        }
    }
}
