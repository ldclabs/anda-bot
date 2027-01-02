//! On-demand model download, decompression, version resolution, locale-aware
//! candidate language selection, and bounded LRU memory caching for TinyASR.

use anda_core::BoxError;
use flate2::read::GzDecoder;
use ic_auth_types::Xid;
use parking_lot::Mutex as SyncMutex;
use serde::Deserialize;
use std::{
    collections::{HashMap, VecDeque},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::Mutex as AsyncMutex;

use crate::{config::DEFAULT_TINYASR_BASE_URL, util::http_client::check_http_response};

/// Maximum unpacked model file size allowed when decompressing `.gz` archives (512 MiB).
const MAX_UNPACKED_MODEL_BYTES: u64 = 512 * 1024 * 1024;

/// Timeout for downloading a single ~35 MiB `.tzf.gz` model pack.
const MODEL_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);

const HELPER_VAD: &str = "silero-vad";
const HELPER_LID: &str = "tinylid";
const HELPER_PAR: &str = "tinypar";

#[derive(Debug, Clone, Deserialize)]
struct RawManifestEntry {
    languages: Vec<String>,
    model: String,
    version: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedEntry {
    pub canonical_code: String,
    pub model_url: String,
    /// Relative path under `base_url` (e.g. `"models/zh.tzf.gz"`).
    pub rel_path: String,
    /// Unpacked unversioned filename (e.g. `"zh.tzf"` or `"silero_vad.onnx"`).
    pub plain_file_name: String,
    /// Unpacked versioned filename (e.g. `"zh.v10.tzf"`).
    pub versioned_file_name: String,
    pub version: u32,
}

/// Resolved TinyASR `models.json` table filtered by `version <= lib_version`.
#[derive(Debug, Clone)]
pub(crate) struct Manifest {
    /// Ordered speech language codes (helpers excluded) preserving upstream display priority.
    speech_order: Vec<String>,
    /// Map from lowercase normalized code (`_` -> `-`) to its resolved entry.
    by_norm_code: HashMap<String, ResolvedEntry>,
}

impl Manifest {
    pub fn embedded() -> Self {
        Self::parse(anda_tinyasr::EMBEDDED_MODELS_JSON, anda_tinyasr::version())
            .expect("embedded TinyASR models.json must be valid")
    }

    /// Implements upstream's `resolve(entries, lib_version)` rule:
    /// for each code, keep the entry with the highest `version <= lib_version`
    /// (first entry wins on ties).
    pub fn parse(json_str: &str, lib_version: u32) -> Result<Self, BoxError> {
        let raw: Vec<RawManifestEntry> = serde_json::from_str(json_str)
            .map_err(|e| format!("Invalid TinyASR models.json: {e}"))?;

        let mut speech_order = Vec::new();
        let mut by_norm_code: HashMap<String, ResolvedEntry> = HashMap::new();

        for entry in raw {
            if entry.version > lib_version {
                continue;
            }
            let (rel_path, plain_file_name, versioned_file_name) =
                parse_model_location(&entry.model, entry.version)?;

            for code in &entry.languages {
                let canonical = code.trim();
                if canonical.is_empty() {
                    continue;
                }
                let norm = normalize_code_key(canonical);
                let replace = match by_norm_code.get(&norm) {
                    None => true,
                    Some(existing) => entry.version > existing.version,
                };
                if replace {
                    if !is_helper_code(&norm) && !by_norm_code.contains_key(&norm) {
                        speech_order.push(canonical.to_string());
                    }
                    by_norm_code.insert(
                        norm,
                        ResolvedEntry {
                            canonical_code: canonical.to_string(),
                            model_url: entry.model.clone(),
                            rel_path: rel_path.clone(),
                            plain_file_name: plain_file_name.clone(),
                            versioned_file_name: versioned_file_name.clone(),
                            version: entry.version,
                        },
                    );
                }
            }
        }

        if !by_norm_code.contains_key(HELPER_VAD) {
            return Err("TinyASR manifest missing `silero-vad` entry".into());
        }
        Ok(Self {
            speech_order,
            by_norm_code,
        })
    }

    pub fn helper(&self, name: &str) -> Result<&ResolvedEntry, BoxError> {
        self.by_norm_code
            .get(&normalize_code_key(name))
            .ok_or_else(|| format!("TinyASR manifest has no `{name}` helper model").into())
    }

    /// Resolve a user-configured language tag, BCP-47 locale tag, or `tinylid`
    /// output code to a canonical TinyASR speech language entry.
    pub fn resolve_language(&self, raw: &str) -> Option<&ResolvedEntry> {
        let norm = normalize_code_key(raw);
        if norm.is_empty() || is_helper_code(&norm) {
            return None;
        }

        // 1. Explicit locale / ISO-639-3 aliases before generic base-language fallback
        //    so `zh-TW`/`zh-HK` select Traditional Chinese (`zh-Hant`) rather than `zh-Hans`.
        if let Some(alias) = alias_for_locale(&norm)
            && let Some(entry) = self.by_norm_code.get(&normalize_code_key(alias))
        {
            return Some(entry);
        }

        // 2. Exact case-insensitive match against manifest codes.
        if let Some(entry) = self.by_norm_code.get(&norm)
            && !is_helper_code(&normalize_code_key(&entry.canonical_code))
        {
            return Some(entry);
        }

        // 3. Base-language prefix match (e.g. `en-us` -> `en`, `ja-jp` -> `ja`, `uz` -> `uz-Latn`).
        let base = norm.split('-').next().unwrap_or(&norm);
        if let Some(alias) = alias_for_locale(base)
            && let Some(entry) = self.by_norm_code.get(&normalize_code_key(alias))
        {
            return Some(entry);
        }
        if let Some(entry) = self.by_norm_code.get(base)
            && !is_helper_code(&normalize_code_key(&entry.canonical_code))
        {
            return Some(entry);
        }

        let prefix = format!("{base}-");
        for canonical in &self.speech_order {
            let key = normalize_code_key(canonical);
            if key.starts_with(&prefix) {
                return self.by_norm_code.get(&key);
            }
        }
        None
    }

    /// Build the ordered candidate language list for `language = "auto"`.
    ///
    /// When `configured` is empty, places the user's highest-priority supported
    /// UI/system locale first and ensures Chinese (`zh-Hans` or `zh-Hant`
    /// matching locale script) and `"en"` are always included as fallbacks.
    pub fn resolve_candidates(
        &self,
        configured: &[String],
        locale_tags: &[String],
    ) -> Result<Vec<String>, BoxError> {
        let explicit: Vec<&str> = configured
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();

        if !explicit.is_empty() {
            let mut out = Vec::with_capacity(explicit.len());
            for raw in explicit {
                let entry = self.resolve_language(raw).ok_or_else(|| {
                    format!(
                        "`transcription.tinyasr.candidate_languages` contains unsupported language '{raw}'"
                    )
                })?;
                if !out.contains(&entry.canonical_code) {
                    out.push(entry.canonical_code.clone());
                }
            }
            return Ok(out);
        }

        let mut out = Vec::with_capacity(3);
        let mut prefers_traditional_zh = false;
        for tag in locale_tags {
            let norm = normalize_code_key(tag);
            if matches!(norm.as_str(), "zh-tw" | "zh-hk" | "zh-mo" | "zh-hant")
                || norm.starts_with("zh-hant-")
            {
                prefers_traditional_zh = true;
            }
            if out.is_empty()
                && let Some(entry) = self.resolve_language(tag)
            {
                out.push(entry.canonical_code.clone());
            }
        }

        let zh_code = if prefers_traditional_zh {
            "zh-Hant"
        } else {
            "zh-Hans"
        };
        // Spelling variants (`zh-Hans` and `zh-Hant`) sound identical to `tinylid`,
        // so only include the user's preferred Chinese script variant.
        if !out.iter().any(|c| c == "zh-Hans" || c == "zh-Hant")
            && let Some(zh) = self.resolve_language(zh_code)
        {
            out.push(zh.canonical_code.clone());
        }
        if !out.iter().any(|c| c == "en")
            && let Some(en) = self.resolve_language("en")
        {
            out.push(en.canonical_code.clone());
        }
        Ok(out)
    }
}

fn is_helper_code(norm: &str) -> bool {
    matches!(norm, HELPER_VAD | HELPER_LID | HELPER_PAR)
}

fn normalize_code_key(raw: &str) -> String {
    raw.trim()
        .trim_matches('"')
        .split('.')
        .next()
        .unwrap_or_default()
        .replace('_', "-")
        .to_ascii_lowercase()
}

fn alias_for_locale(norm: &str) -> Option<&'static str> {
    if matches!(norm, "zh-tw" | "zh-hk" | "zh-mo" | "zh-hant") || norm.starts_with("zh-hant-") {
        return Some("zh-Hant");
    }
    if matches!(norm, "zh" | "zh-cn" | "zh-sg" | "zh-hans")
        || norm.starts_with("zh-hans-")
        || norm.starts_with("chinese")
    {
        return Some("zh-Hans");
    }
    if norm == "nb" || norm.starts_with("nb-") {
        return Some("no-Bokmål");
    }
    if norm == "nn" || norm.starts_with("nn-") {
        return Some("no-Nynorsk");
    }
    if norm == "kmr" || norm.starts_with("kmr-") {
        return Some("ku-Kurmanji");
    }
    if norm == "ckb" || norm.starts_with("ckb-") {
        return Some("ku-Sorani");
    }
    None
}

fn parse_model_location(url: &str, version: u32) -> Result<(String, String, String), BoxError> {
    let url = url.trim();
    let rel_path = url
        .strip_prefix(DEFAULT_TINYASR_BASE_URL)
        .map(|rest| rest.trim_start_matches('/').to_string())
        .unwrap_or_else(|| {
            url.rsplit_once('/')
                .map(|(_, file)| format!("models/{file}"))
                .unwrap_or_else(|| url.to_string())
        });

    let gz_file_name = rel_path
        .rsplit_once('/')
        .map(|(_, name)| name)
        .unwrap_or(&rel_path);
    if gz_file_name.is_empty() || gz_file_name.contains("..") {
        return Err(format!("Invalid TinyASR model path in manifest: {url:?}").into());
    }

    let plain = gz_file_name
        .strip_suffix(".gz")
        .unwrap_or(gz_file_name)
        .to_string();
    let versioned = match plain.rsplit_once('.') {
        Some((stem, ext)) => format!("{stem}.v{version}.{ext}"),
        None => format!("{plain}.v{version}"),
    };
    Ok((rel_path, plain, versioned))
}

// ── ModelStore (Download + Decompress + LRU Memory Cache) ───────

pub(crate) struct ModelStoreConfig {
    pub model_dir: PathBuf,
    pub base_url: String,
    pub auto_download: bool,
    pub paragraphing: bool,
    pub threads: usize,
    pub max_loaded_models: usize,
    pub http: reqwest::Client,
}

pub(crate) struct ModelStore {
    cfg: ModelStoreConfig,
    manifest: Manifest,
    file_locks: AsyncMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    pack_locks: AsyncMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    speech_lru: SyncMutex<VecDeque<(String, Arc<anda_tinyasr::Models>)>>,
    lid_cache: AsyncMutex<Option<Arc<anda_tinyasr::lid::Model>>>,
}

impl ModelStore {
    pub fn new(cfg: ModelStoreConfig, manifest: Manifest) -> Self {
        Self {
            cfg,
            manifest,
            file_locks: AsyncMutex::new(HashMap::new()),
            pack_locks: AsyncMutex::new(HashMap::new()),
            speech_lru: SyncMutex::new(VecDeque::new()),
            lid_cache: AsyncMutex::new(None),
        }
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Return a cached `Models` instance synchronously on a hit, updating LRU order.
    pub fn get_cached_speech(&self, pack_key: &str) -> Option<Arc<anda_tinyasr::Models>> {
        let mut lru = self.speech_lru.lock();
        let pos = lru.iter().position(|(key, _)| key == pack_key)?;
        let entry = lru.remove(pos)?;
        let models = entry.1.clone();
        lru.push_back(entry);
        Some(models)
    }

    /// Ensure the speech recognizer pack (`.tzf` + `silero_vad.onnx` + optional `tinypar.tpar`)
    /// for `canonical_lang` is downloaded, unpacked, and loaded into the bounded LRU cache.
    pub async fn ensure_speech_models(
        &self,
        canonical_lang: &str,
    ) -> Result<Arc<anda_tinyasr::Models>, BoxError> {
        let entry = self
            .manifest
            .resolve_language(canonical_lang)
            .ok_or_else(|| format!("Unsupported TinyASR language '{canonical_lang}'"))?
            .clone();
        let pack_key = entry.versioned_file_name.clone();

        if let Some(cached) = self.get_cached_speech(&pack_key) {
            return Ok(cached);
        }

        let lock = self.keyed_lock(&self.pack_locks, &pack_key).await;
        let _guard = lock.lock().await;

        if let Some(cached) = self.get_cached_speech(&pack_key) {
            return Ok(cached);
        }

        let vad_entry = self.manifest.helper(HELPER_VAD)?.clone();
        let par_entry = if self.cfg.paragraphing {
            self.manifest.helper(HELPER_PAR).ok().cloned()
        } else {
            None
        };

        let models = match self
            .load_speech_once(&entry, &vad_entry, par_entry.as_ref(), false)
            .await
        {
            Ok(models) => models,
            Err(first_err) if self.cfg.auto_download => {
                log::warn!(
                    "TinyASR failed to load cached pack '{}' ({first_err}); re-downloading once",
                    entry.versioned_file_name
                );
                self.load_speech_once(&entry, &vad_entry, par_entry.as_ref(), true)
                    .await?
            }
            Err(err) => return Err(err),
        };

        let shared = Arc::new(models);
        let mut lru = self.speech_lru.lock();
        if let Some(pos) = lru.iter().position(|(k, _)| k == &pack_key) {
            lru.remove(pos);
        }
        while lru.len() >= self.cfg.max_loaded_models.max(1) {
            lru.pop_front();
        }
        lru.push_back((pack_key, shared.clone()));
        Ok(shared)
    }

    async fn load_speech_once(
        &self,
        asr_entry: &ResolvedEntry,
        vad_entry: &ResolvedEntry,
        par_entry: Option<&ResolvedEntry>,
        force_redownload: bool,
    ) -> Result<anda_tinyasr::Models, BoxError> {
        let asr_path = self.ensure_file(asr_entry, force_redownload).await?;
        let vad_path = self.ensure_file(vad_entry, force_redownload).await?;
        let par_path = match par_entry {
            Some(par) => match self.ensure_file(par, force_redownload).await {
                Ok(path) => Some(path),
                Err(err) => {
                    log::warn!(
                        "TinyASR optional paragraph model unavailable, continuing without tinypar: {err}"
                    );
                    None
                }
            },
            None => None,
        };

        let threads = self.cfg.threads;
        tokio::task::spawn_blocking(move || -> Result<anda_tinyasr::Models, BoxError> {
            let mut models = anda_tinyasr::Models::load_file(&asr_path, &vad_path)
                .map_err(|e| format!("Failed loading TinyASR model {}: {e}", asr_path.display()))?;
            if let Some(ref p) = par_path
                && let Err(e) = models.set_para_file(Some(p.as_path()))
            {
                log::warn!(
                    "Skipping invalid TinyASR paragraph model {}: {e}",
                    p.display()
                );
            }
            if threads > 1 {
                models.set_threads(threads);
            }
            Ok(models)
        })
        .await
        .map_err(|e| format!("TinyASR model loader task failed: {e}"))?
    }

    /// Ensure `tinylid` + `silero_vad` are downloaded and loaded for automatic language detection.
    pub async fn ensure_lid(&self) -> Result<Arc<anda_tinyasr::lid::Model>, BoxError> {
        let mut guard = self.lid_cache.lock().await;
        if let Some(existing) = guard.as_ref() {
            return Ok(existing.clone());
        }

        let lid_entry = self.manifest.helper(HELPER_LID)?.clone();
        let vad_entry = self.manifest.helper(HELPER_VAD)?.clone();

        let lid = match self.load_lid_once(&lid_entry, &vad_entry, false).await {
            Ok(lid) => lid,
            Err(first_err) if self.cfg.auto_download => {
                log::warn!(
                    "TinyASR failed to load cached tinylid ({first_err}); re-downloading once"
                );
                self.load_lid_once(&lid_entry, &vad_entry, true).await?
            }
            Err(err) => return Err(err),
        };

        let shared = Arc::new(lid);
        *guard = Some(shared.clone());
        Ok(shared)
    }

    async fn load_lid_once(
        &self,
        lid_entry: &ResolvedEntry,
        vad_entry: &ResolvedEntry,
        force_redownload: bool,
    ) -> Result<anda_tinyasr::lid::Model, BoxError> {
        let lid_path = self.ensure_file(lid_entry, force_redownload).await?;
        let vad_path = self.ensure_file(vad_entry, force_redownload).await?;
        let threads = self.cfg.threads;

        tokio::task::spawn_blocking(move || -> Result<anda_tinyasr::lid::Model, BoxError> {
            let lid_bytes = std::fs::read(&lid_path)
                .map_err(|e| format!("Failed reading {}: {e}", lid_path.display()))?;
            let vad_bytes = std::fs::read(&vad_path)
                .map_err(|e| format!("Failed reading {}: {e}", vad_path.display()))?;
            let mut lid = anda_tinyasr::lid::Model::from_bytes(&lid_bytes)
                .map_err(|e| format!("Invalid tinylid model {}: {e}", lid_path.display()))?;
            lid.set_vad(&vad_bytes).map_err(|e| {
                format!("Invalid Silero VAD for tinylid {}: {e}", vad_path.display())
            })?;
            if threads > 1 {
                lid.set_threads(threads);
            }
            Ok(lid)
        })
        .await
        .map_err(|e| format!("TinyASR tinylid loader task failed: {e}"))?
    }

    /// Ensure an unpacked model file exists on disk, singleflighting downloads per filename.
    pub async fn ensure_file(
        &self,
        entry: &ResolvedEntry,
        force_redownload: bool,
    ) -> Result<PathBuf, BoxError> {
        let file_lock = self
            .keyed_lock(&self.file_locks, &entry.versioned_file_name)
            .await;
        let _guard = file_lock.lock().await;

        let versioned_path = self.cfg.model_dir.join(&entry.versioned_file_name);
        if force_redownload {
            let _ = tokio::fs::remove_file(&versioned_path).await;
        } else {
            if is_nonempty_file(&versioned_path).await {
                return Ok(versioned_path);
            }
            // Offline air-gapped convenience: accept manually placed unversioned
            // unpacked files (`zh.tzf`) or local `.gz` archives (`zh.tzf.gz`).
            let plain_path = self.cfg.model_dir.join(&entry.plain_file_name);
            if is_nonempty_file(&plain_path).await {
                return Ok(plain_path);
            }
            let local_gz = self
                .cfg
                .model_dir
                .join(format!("{}.gz", entry.plain_file_name));
            if is_nonempty_file(&local_gz).await {
                let compressed = tokio::fs::read(&local_gz).await?;
                unpack_to_path(compressed, &versioned_path, true).await?;
                return Ok(versioned_path);
            }
        }

        let download_url = self.download_url(entry);
        if !self.cfg.auto_download {
            return Err(format!(
                "TinyASR model '{}' is not present in {} and `transcription.tinyasr.auto_download` is disabled (download {})",
                entry.plain_file_name,
                self.cfg.model_dir.display(),
                download_url
            )
            .into());
        }

        tokio::fs::create_dir_all(&self.cfg.model_dir).await?;
        log::info!(
            "Downloading TinyASR model '{}' from {download_url}",
            entry.versioned_file_name
        );

        let resp = self
            .cfg
            .http
            .get(&download_url)
            .timeout(MODEL_DOWNLOAD_TIMEOUT)
            .send()
            .await
            .map_err(|err| {
                format!(
                    "Failed to download TinyASR model '{}': {:?}",
                    entry.plain_file_name,
                    err.without_url()
                )
            })?;
        let checked = check_http_response(resp, "TinyASR model download").await?;
        let bytes = checked
            .bytes()
            .await
            .map_err(|err| {
                format!(
                    "Interrupted downloading TinyASR model '{}': {:?}",
                    entry.plain_file_name,
                    err.without_url()
                )
            })?
            .to_vec();

        let is_gzip = entry.rel_path.ends_with(".gz") || bytes.starts_with(&[0x1f, 0x8b]);
        unpack_to_path(bytes, &versioned_path, is_gzip).await?;
        Ok(versioned_path)
    }

    fn download_url(&self, entry: &ResolvedEntry) -> String {
        let base = self.cfg.base_url.trim_end_matches('/');
        if base != DEFAULT_TINYASR_BASE_URL || entry.model_url.starts_with(DEFAULT_TINYASR_BASE_URL)
        {
            format!("{base}/{}", entry.rel_path.trim_start_matches('/'))
        } else {
            entry.model_url.clone()
        }
    }

    async fn keyed_lock(
        &self,
        map: &AsyncMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
        key: &str,
    ) -> Arc<AsyncMutex<()>> {
        let mut locks = map.lock().await;
        locks
            .entry(key.to_owned())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }
}

async fn is_nonempty_file(path: &Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
}

async fn unpack_to_path(
    payload: Vec<u8>,
    target_path: &Path,
    is_gzip: bool,
) -> Result<(), BoxError> {
    if payload.is_empty() {
        return Err("Downloaded TinyASR model archive is empty".into());
    }
    let parent = target_path
        .parent()
        .ok_or("Invalid TinyASR target model path")?
        .to_path_buf();
    tokio::fs::create_dir_all(&parent).await?;

    let target = target_path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<(), BoxError> {
        let tmp_name = format!(
            ".{}.part.{}",
            target
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("model"),
            Xid::new()
        );
        let tmp_path = parent.join(tmp_name);
        let write_result = (|| -> Result<(), BoxError> {
            let mut file = std::fs::File::create(&tmp_path)?;
            if is_gzip {
                let decoder = GzDecoder::new(payload.as_slice());
                let mut limited = decoder.take(MAX_UNPACKED_MODEL_BYTES + 1);
                let written = std::io::copy(&mut limited, &mut file)?;
                if written == 0 {
                    return Err("Unpacked TinyASR model is empty".into());
                }
                if written > MAX_UNPACKED_MODEL_BYTES {
                    return Err("Unpacked TinyASR model exceeds 512 MiB safety limit".into());
                }
            } else {
                if payload.len() as u64 > MAX_UNPACKED_MODEL_BYTES {
                    return Err("TinyASR model exceeds 512 MiB safety limit".into());
                }
                file.write_all(&payload)?;
            }
            file.flush()?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }

        if let Err(err) = std::fs::rename(&tmp_path, &target) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(format!(
                "Failed moving unpacked TinyASR model into {}: {err}",
                target.display()
            )
            .into());
        }
        Ok(())
    })
    .await
    .map_err(|e| format!("TinyASR unpack worker failed: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::http_client::new_reqwest_client;
    use axum::{Router, routing::get};
    use flate2::{Compression, write::GzEncoder};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(raw).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn manifest_enforces_version_rule_and_resolves_aliases() {
        let sample = r#"[
            {"languages": ["silero-vad"], "model": "https://huggingface.co/TelegramMessenger/TinyASR/resolve/main/models/silero_vad.onnx.gz", "version": 10},
            {"languages": ["en", "ru", "uk"], "model": "https://huggingface.co/TelegramMessenger/TinyASR/resolve/main/models/en-ru-uk.tzf.gz", "version": 10},
            {"languages": ["uk"], "model": "https://huggingface.co/TelegramMessenger/TinyASR/resolve/main/models/uk-v11.tzf.gz", "version": 11},
            {"languages": ["zh-Hans", "zh-Hant"], "model": "https://huggingface.co/TelegramMessenger/TinyASR/resolve/main/models/zh.tzf.gz", "version": 10}
        ]"#;

        let v10 = Manifest::parse(sample, 10).unwrap();
        assert_eq!(
            v10.resolve_language("uk").unwrap().versioned_file_name,
            "en-ru-uk.v10.tzf"
        );
        let v11 = Manifest::parse(sample, 11).unwrap();
        assert_eq!(
            v11.resolve_language("uk").unwrap().versioned_file_name,
            "uk-v11.v11.tzf"
        );
        assert_eq!(
            v11.resolve_language("en").unwrap().versioned_file_name,
            "en-ru-uk.v10.tzf"
        );

        let embedded = Manifest::embedded();
        assert_eq!(
            embedded.resolve_language("zh").unwrap().canonical_code,
            "zh-Hans"
        );
        assert_eq!(
            embedded.resolve_language("zh_TW").unwrap().canonical_code,
            "zh-Hant"
        );
        assert_eq!(
            embedded.resolve_language("zh-HK").unwrap().canonical_code,
            "zh-Hant"
        );
        assert_eq!(
            embedded.resolve_language("en-US").unwrap().canonical_code,
            "en"
        );
        assert_eq!(
            embedded.resolve_language("nb-NO").unwrap().canonical_code,
            "no-Bokmål"
        );
        assert_eq!(
            embedded.resolve_language("nn").unwrap().canonical_code,
            "no-Nynorsk"
        );
        assert!(embedded.resolve_language("silero-vad").is_none());
        assert!(embedded.resolve_language("klingon").is_none());
    }

    #[test]
    fn candidate_languages_prioritize_system_locale_with_zh_and_en_fallbacks() {
        let m = Manifest::embedded();

        assert_eq!(
            m.resolve_candidates(&[], &["ja-jp".into()]).unwrap(),
            vec!["ja", "zh-Hans", "en"]
        );
        assert_eq!(
            m.resolve_candidates(&[], &["en-us".into()]).unwrap(),
            vec!["en", "zh-Hans"]
        );
        assert_eq!(
            m.resolve_candidates(&[], &["zh-tw".into()]).unwrap(),
            vec!["zh-Hant", "en"]
        );
        assert_eq!(
            m.resolve_candidates(&[], &["zh-cn".into()]).unwrap(),
            vec!["zh-Hans", "en"]
        );
        assert_eq!(
            m.resolve_candidates(&[], &[]).unwrap(),
            vec!["zh-Hans", "en"]
        );
        assert_eq!(
            m.resolve_candidates(&["yue".into(), "en".into()], &["ja-jp".into()])
                .unwrap(),
            vec!["yue", "en"]
        );
        assert!(m.resolve_candidates(&["invalid-lang".into()], &[]).is_err());
    }

    #[tokio::test]
    async fn store_singleflights_gzip_downloads_and_supports_offline_files() {
        let hits = Arc::new(AtomicUsize::new(0));
        let payload = gzip_bytes(b"unpacked-silero-vad-payload");
        let hits_route = hits.clone();
        let app = Router::new().route(
            "/models/silero_vad.onnx.gz",
            get(move || {
                let hits_route = hits_route.clone();
                let body = payload.clone();
                async move {
                    hits_route.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    body
                }
            }),
        );
        let base_url = crate::test_support::spawn_http_mock(app).await;
        let dir = tempfile::tempdir().unwrap();

        let store = Arc::new(ModelStore::new(
            ModelStoreConfig {
                model_dir: dir.path().to_path_buf(),
                base_url,
                auto_download: true,
                paragraphing: false,
                threads: 1,
                max_loaded_models: 2,
                http: new_reqwest_client(),
            },
            Manifest::embedded(),
        ));
        let vad_entry = store.manifest().helper(HELPER_VAD).unwrap().clone();

        // Fire 4 concurrent requests for the same missing file: only 1 HTTP GET must occur.
        let mut tasks = Vec::new();
        for _ in 0..4 {
            let s = store.clone();
            let e = vad_entry.clone();
            tasks.push(tokio::spawn(async move { s.ensure_file(&e, false).await }));
        }
        for t in tasks {
            let path = t.await.unwrap().unwrap();
            assert_eq!(
                tokio::fs::read(&path).await.unwrap(),
                b"unpacked-silero-vad-payload"
            );
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Offline store rejects missing files cleanly, but unpacks a local `.gz` archive without network.
        let offline_dir = tempfile::tempdir().unwrap();
        let offline_store = ModelStore::new(
            ModelStoreConfig {
                model_dir: offline_dir.path().to_path_buf(),
                base_url: "http://127.0.0.1:9".into(),
                auto_download: false,
                paragraphing: false,
                threads: 1,
                max_loaded_models: 1,
                http: new_reqwest_client(),
            },
            Manifest::embedded(),
        );
        assert!(
            offline_store
                .ensure_file(&vad_entry, false)
                .await
                .unwrap_err()
                .to_string()
                .contains("auto_download` is disabled")
        );

        tokio::fs::write(
            offline_dir.path().join("silero_vad.onnx.gz"),
            gzip_bytes(b"local-airgapped-vad"),
        )
        .await
        .unwrap();
        let unpacked = offline_store.ensure_file(&vad_entry, false).await.unwrap();
        assert_eq!(
            tokio::fs::read(&unpacked).await.unwrap(),
            b"local-airgapped-vad"
        );
    }
}
