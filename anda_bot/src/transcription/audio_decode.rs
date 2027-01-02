//! Audio container decoding and band-limited resampling to 16 kHz mono `f32` PCM
//! (`[-1.0, 1.0]`) for on-device TinyASR inference.
//!
//! Pure Rust natively decodes arbitrary-rate PCM / IEEE-float WAV files (mono or
//! multi-channel, 8/16/24/32-bit PCM and 32/64-bit float, including
//! `WAVE_FORMAT_EXTENSIBLE`) as well as raw 16 kHz 16-bit LE `.pcm`. When
//! `ffmpeg` is available on `PATH`, compressed containers (Ogg Opus from
//! Telegram/Discord/Lark, MP3, M4A/MP4, FLAC, WebM) are decoded through a
//! bounded, non-interactive `ffmpeg` pipe.

use anda_core::BoxError;
use std::{
    f64::consts::PI,
    path::{Path, PathBuf},
    process::Stdio,
    sync::LazyLock,
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{audio_extension, check_audio_size};
use crate::util::{command_path::command_path, wav};

/// Target sample rate required by `anda_tinyasr` and `tinylid`.
pub(crate) const TARGET_SAMPLE_RATE: u32 = anda_tinyasr::SAMPLE_RATE;

/// Maximum decoded audio duration accepted in a single batch call (30 minutes).
/// Bounds peak decoded `f32` buffer allocation to ~115 MiB even for highly
/// compressed files while covering long voice notes and meeting clips.
const MAX_DECODED_SECONDS: usize = 30 * 60;
const MAX_DECODED_SAMPLES: usize = MAX_DECODED_SECONDS * TARGET_SAMPLE_RATE as usize;

/// Subprocess timeout when transcoding compressed audio via `ffmpeg`.
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(60);

/// Formats decoded directly in pure Rust with zero external binaries.
pub(crate) const NATIVE_AUDIO_FORMATS: &[&str] = &["wav", "pcm"];

/// Formats accepted when `ffmpeg` is available on the host.
pub(crate) const FFMPEG_AUDIO_FORMATS: &[&str] = &[
    "webm", "ogg", "mp4", "m4a", "mp3", "mpeg", "mpga", "wav", "flac", "opus", "pcm",
];

static FFMPEG_PATH: LazyLock<Option<PathBuf>> = LazyLock::new(detect_ffmpeg_on_path);

/// Whether an `ffmpeg` executable was located on the enriched daemon `PATH`.
pub(crate) fn has_ffmpeg() -> bool {
    FFMPEG_PATH.is_some()
}

fn detect_ffmpeg_on_path() -> Option<PathBuf> {
    let path_var = command_path(None)
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_default();
    find_executable_in_path("ffmpeg", &path_var)
}

fn find_executable_in_path(program: &str, path_var: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    let candidates: &[&str] = &["ffmpeg.exe", "ffmpeg"];
    #[cfg(not(windows))]
    let candidates: &[&str] = &[program];

    for dir in std::env::split_paths(path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for name in candidates {
            let full = dir.join(name);
            if is_executable_file(&full) {
                return Some(full);
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Convert 16-bit little-endian mono PCM bytes into normalized `[-1.0, 1.0]` `f32` samples.
pub(crate) fn s16le_bytes_to_f32(pcm: &[u8]) -> Result<Vec<f32>, BoxError> {
    if !pcm.len().is_multiple_of(2) {
        return Err("16-bit PCM byte length must be even".into());
    }
    const SCALE: f32 = 1.0 / 32768.0;
    Ok(pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&b| f32::from(i16::from_le_bytes(b)) * SCALE)
        .collect())
}

/// Decode an audio payload into 16 kHz mono `f32` samples in `[-1.0, 1.0]`.
pub(crate) async fn decode_audio_to_16k_mono(
    audio: Vec<u8>,
    file_name: &str,
    max_audio_bytes: usize,
) -> Result<Vec<f32>, BoxError> {
    decode_audio_with_ffmpeg_override(audio, file_name, max_audio_bytes, FFMPEG_PATH.as_deref())
        .await
}

async fn decode_audio_with_ffmpeg_override(
    audio: Vec<u8>,
    file_name: &str,
    max_audio_bytes: usize,
    ffmpeg_bin: Option<&Path>,
) -> Result<Vec<f32>, BoxError> {
    check_audio_size(&audio, max_audio_bytes)?;

    // 1. Inspect magic bytes first: RIFF WAV can arrive under any extension, and
    //    misnamed Ogg/MP3 files named `audio.wav` should fall through cleanly.
    if infer2::audio::is_wav(&audio) {
        match tokio::task::spawn_blocking({
            let wav_bytes = audio.clone();
            move || decode_wav_to_16k_mono(&wav_bytes)
        })
        .await
        .map_err(|e| format!("WAV decode task failed: {e}"))?
        {
            Ok(samples) => return Ok(samples),
            // Compressed WAV codecs (e.g. ADPCM / mu-law) can still be decoded if ffmpeg is present.
            Err(wav_err) => {
                if let Some(ffmpeg) = ffmpeg_bin {
                    return decode_with_ffmpeg(ffmpeg, audio).await;
                }
                return Err(wav_err);
            }
        }
    }

    let ext = audio_extension(file_name).unwrap_or_default();
    if ext == "pcm" {
        if audio.len() / 2 > MAX_DECODED_SAMPLES {
            return Err(format!(
                "PCM audio exceeds maximum duration of {} minutes",
                MAX_DECODED_SECONDS / 60
            )
            .into());
        }
        return s16le_bytes_to_f32(&audio);
    }

    if let Some(ffmpeg) = ffmpeg_bin {
        let accepted = FFMPEG_AUDIO_FORMATS.contains(&ext.as_str())
            || infer2::get(&audio).is_some_and(|kind| {
                kind.mime_type().starts_with("audio/") || kind.extension() == "webm"
            });
        if !accepted {
            return Err(format!(
                "Unsupported audio format '.{ext}' — accepted: {}",
                FFMPEG_AUDIO_FORMATS.join(", ")
            )
            .into());
        }
        return decode_with_ffmpeg(ffmpeg, audio).await;
    }

    Err(format!(
        "Unsupported audio format '.{ext}' without `ffmpeg` installed — provide WAV/PCM audio or install `ffmpeg` to decode Ogg Opus, MP3, M4A, FLAC, and WebM"
    )
    .into())
}

/// Decode a PCM or IEEE-float RIFF WAV buffer to 16 kHz mono `f32`.
pub(crate) fn decode_wav_to_16k_mono(audio: &[u8]) -> Result<Vec<f32>, BoxError> {
    let (fmt, data_range) = wav::chunks(audio).ok_or("Invalid or truncated RIFF WAV header")?;
    if fmt.len() < 16 {
        return Err("WAV `fmt ` chunk is shorter than 16 bytes".into());
    }
    let raw_tag = u16::from_le_bytes(fmt[0..2].try_into()?);
    let channels = usize::from(u16::from_le_bytes(fmt[2..4].try_into()?));
    let sample_rate = u32::from_le_bytes(fmt[4..8].try_into()?);
    let bits_per_sample = u16::from_le_bytes(fmt[14..16].try_into()?);

    if !(1..=8).contains(&channels) {
        return Err(format!("Unsupported WAV channel count: {channels}").into());
    }
    if !(4_000..=384_000).contains(&sample_rate) {
        return Err(format!("Unsupported WAV sample rate: {sample_rate} Hz").into());
    }

    // WAVE_FORMAT_EXTENSIBLE (0xFFFE) stores the real format tag in bytes 24..26
    // followed by the standard KSDATAFORMAT_SUBTYPE_PCM/IEEE_FLOAT GUID tail.
    const EXTENSIBLE_GUID_TAIL: [u8; 14] = [
        0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
    ];
    let format_tag = if raw_tag == 0xFFFE {
        if fmt.len() < 40 || fmt[26..40] != EXTENSIBLE_GUID_TAIL {
            return Err("Unsupported WAVE_FORMAT_EXTENSIBLE subformat GUID".into());
        }
        u16::from_le_bytes(fmt[24..26].try_into()?)
    } else {
        raw_tag
    };

    let bytes_per_sample = usize::from(bits_per_sample) / 8;
    if bytes_per_sample == 0 || !usize::from(bits_per_sample).is_multiple_of(8) {
        return Err(format!("Unsupported WAV bit depth: {bits_per_sample}").into());
    }
    let frame_bytes = channels * bytes_per_sample;
    let data = &audio[data_range];
    let total_frames = data.len() / frame_bytes;
    if total_frames == 0 {
        return Err("WAV audio contains no sample frames".into());
    }

    let max_source_frames =
        (MAX_DECODED_SECONDS as u64).saturating_mul(u64::from(sample_rate)) as usize;
    if total_frames > max_source_frames {
        return Err(format!(
            "WAV audio exceeds maximum duration of {} minutes",
            MAX_DECODED_SECONDS / 60
        )
        .into());
    }

    let inv_channels = 1.0 / (channels as f32);
    let mut mono = Vec::with_capacity(total_frames);
    let exact_data = &data[..total_frames * frame_bytes];

    match (format_tag, bits_per_sample) {
        // Unsigned 8-bit PCM
        (1, 8) => {
            for frame in exact_data.chunks_exact(frame_bytes) {
                let sum: f32 = frame
                    .iter()
                    .map(|&b| (f32::from(b) - 128.0) * (1.0 / 128.0))
                    .sum();
                mono.push(sum * inv_channels);
            }
        }
        // Signed 16-bit LE PCM
        (1, 16) => {
            const SCALE: f32 = 1.0 / 32768.0;
            for frame in exact_data.chunks_exact(frame_bytes) {
                let sum: f32 = frame
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&b| f32::from(i16::from_le_bytes(b)) * SCALE)
                    .sum();
                mono.push(sum * inv_channels);
            }
        }
        // Signed 24-bit LE PCM
        (1, 24) => {
            const SCALE: f32 = 1.0 / 8_388_608.0;
            for frame in exact_data.chunks_exact(frame_bytes) {
                let sum: f32 = frame
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .map(|&b| {
                        let sign_extended = ((i32::from(b[2]) << 24)
                            | (i32::from(b[1]) << 16)
                            | (i32::from(b[0]) << 8))
                            >> 8;
                        (sign_extended as f32) * SCALE
                    })
                    .sum();
                mono.push(sum * inv_channels);
            }
        }
        // Signed 32-bit LE PCM
        (1, 32) => {
            const SCALE: f64 = 1.0 / 2_147_483_648.0;
            for frame in exact_data.chunks_exact(frame_bytes) {
                let sum: f32 = frame
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&b| (f64::from(i32::from_le_bytes(b)) * SCALE) as f32)
                    .sum();
                mono.push(sum * inv_channels);
            }
        }
        // 32-bit IEEE Float
        (3, 32) => {
            for frame in exact_data.chunks_exact(frame_bytes) {
                let sum: f32 = frame
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&b| sanitize_float_sample(f32::from_le_bytes(b)))
                    .sum();
                mono.push(sum * inv_channels);
            }
        }
        // 64-bit IEEE Float
        (3, 64) => {
            for frame in exact_data.chunks_exact(frame_bytes) {
                let sum: f32 = frame
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|&b| sanitize_float_sample(f64::from_le_bytes(b) as f32))
                    .sum();
                mono.push(sum * inv_channels);
            }
        }
        _ => {
            return Err(format!(
                "Unsupported WAV sample encoding (format_tag={format_tag}, bits={bits_per_sample})"
            )
            .into());
        }
    }

    Ok(resample_to_16k(mono, sample_rate))
}

#[inline]
fn sanitize_float_sample(sample: f32) -> f32 {
    if sample.is_finite() {
        sample.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// Band-limited Blackman-windowed sinc resampler to 16 kHz mono `f32`.
///
/// Prevents high-frequency aliasing when downsampling from 44.1 / 48 kHz and
/// reconstructs smooth speech waveforms when upsampling from 8 / 11.025 kHz.
pub(crate) fn resample_to_16k(input: Vec<f32>, src_rate: u32) -> Vec<f32> {
    if src_rate == TARGET_SAMPLE_RATE || input.is_empty() {
        return input;
    }

    let ratio = f64::from(TARGET_SAMPLE_RATE) / f64::from(src_rate);
    let out_len = ((input.len() as f64) * ratio).round() as usize;
    if out_len == 0 {
        return Vec::new();
    }

    // Anti-aliasing cutoff below Nyquist of the lower sample rate.
    let cutoff = ratio.min(1.0) * 0.92;
    const HALF_LOBES: isize = 16;
    let kernel_scale = cutoff;
    let half_support = (HALF_LOBES as f64) / cutoff;
    let max_tap = half_support.ceil() as isize;

    let in_len = input.len() as isize;
    let inv_ratio = f64::from(src_rate) / f64::from(TARGET_SAMPLE_RATE);
    let mut out = Vec::with_capacity(out_len);

    for out_idx in 0..out_len {
        let center = (out_idx as f64) * inv_ratio;
        let center_floor = center.floor() as isize;
        let start = (center_floor - max_tap).max(0);
        let end = (center_floor + max_tap + 1).min(in_len - 1);

        let mut acc = 0.0f64;
        let mut weight_sum = 0.0f64;
        for src_idx in start..=end {
            let dist = (src_idx as f64) - center;
            let x = dist * kernel_scale;
            if x.abs() >= HALF_LOBES as f64 {
                continue;
            }
            let sinc = if x.abs() < 1e-9 {
                1.0
            } else {
                let pix = PI * x;
                pix.sin() / pix
            };
            // Blackman window over [-HALF_LOBES, +HALF_LOBES], mapped to [0, 1].
            let u = (x + HALF_LOBES as f64) / (2.0 * HALF_LOBES as f64);
            let window = 0.42 - 0.5 * (2.0 * PI * u).cos() + 0.08 * (4.0 * PI * u).cos();
            let w = sinc * window;
            acc += f64::from(input[src_idx as usize]) * w;
            weight_sum += w;
        }
        let sample = if weight_sum.abs() > 1e-12 {
            (acc / weight_sum) as f32
        } else {
            0.0
        };
        out.push(sample.clamp(-1.0, 1.0));
    }

    out
}

async fn decode_with_ffmpeg(ffmpeg_bin: &Path, audio: Vec<u8>) -> Result<Vec<f32>, BoxError> {
    let mut cmd = tokio::process::Command::new(ffmpeg_bin);
    cmd.args([
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-i",
        "pipe:0",
        "-vn",
        "-sn",
        "-dn",
        "-ac",
        "1",
        "-ar",
        "16000",
        "-f",
        "f32le",
        "pipe:1",
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    if let Some(path) = command_path(None) {
        cmd.env("PATH", path);
    }

    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn ffmpeg ({}): {e}", ffmpeg_bin.display()))?;

    let mut stdin = child.stdin.take().ok_or("ffmpeg missing stdin pipe")?;
    let mut stdout = child.stdout.take().ok_or("ffmpeg missing stdout pipe")?;
    let mut stderr = child.stderr.take().ok_or("ffmpeg missing stderr pipe")?;

    let max_bytes = (MAX_DECODED_SAMPLES + 1) * 4;

    let io_future = async move {
        let write_task = async move {
            // ffmpeg may exit early on invalid headers before draining stdin;
            // ignore broken-pipe errors here and inspect exit status + stderr below.
            let _ = stdin.write_all(&audio).await;
            let _ = stdin.shutdown().await;
            drop(stdin);
        };

        let read_out_task = async move {
            let mut buf = Vec::new();
            let mut limited = (&mut stdout).take(max_bytes as u64);
            limited.read_to_end(&mut buf).await?;
            Ok::<Vec<u8>, std::io::Error>(buf)
        };

        let read_err_task = async move {
            let mut buf = Vec::new();
            let mut limited = (&mut stderr).take(4096);
            let _ = limited.read_to_end(&mut buf).await;
            buf
        };

        let (_, pcm_res, err_bytes) = tokio::join!(write_task, read_out_task, read_err_task);
        let pcm_bytes = pcm_res.map_err(|e| format!("Failed reading ffmpeg output: {e}"))?;
        let status = child
            .wait()
            .await
            .map_err(|e| format!("Failed waiting for ffmpeg: {e}"))?;
        Ok::<(std::process::ExitStatus, Vec<u8>, Vec<u8>), BoxError>((status, pcm_bytes, err_bytes))
    };

    let (status, pcm_bytes, err_bytes) = tokio::time::timeout(FFMPEG_TIMEOUT, io_future)
        .await
        .map_err(|_| "ffmpeg audio decoding timed out")??;

    if pcm_bytes.len() >= max_bytes {
        return Err(format!(
            "Audio exceeds maximum decoded duration of {} minutes",
            MAX_DECODED_SECONDS / 60
        )
        .into());
    }
    if !status.success() {
        let detail = String::from_utf8_lossy(&err_bytes).trim().to_string();
        return Err(if detail.is_empty() {
            format!("ffmpeg failed to decode audio ({status})").into()
        } else {
            format!("ffmpeg failed to decode audio: {detail}").into()
        });
    }
    if pcm_bytes.len() < 4 {
        return Err("Decoded audio contains no samples".into());
    }

    let samples: Vec<f32> = pcm_bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&b| sanitize_float_sample(f32::from_le_bytes(b)))
        .collect();
    Ok(samples)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_pcm16_wav(rate: u32, channels: u16, samples_interleaved: &[i16]) -> Vec<u8> {
        let data_len = (samples_interleaved.len() * 2) as u32;
        let block_align = channels * 2;
        let byte_rate = rate * u32::from(block_align);
        let mut out = Vec::with_capacity(44 + data_len as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for &s in samples_interleaved {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    fn build_extensible_float32_wav(rate: u32, samples: &[f32]) -> Vec<u8> {
        let data_len = (samples.len() * 4) as u32;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(60 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&0xFFFEu16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * 4).to_le_bytes());
        out.extend_from_slice(&4u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&22u16.to_le_bytes()); // cbSize
        out.extend_from_slice(&32u16.to_le_bytes()); // wValidBitsPerSample
        out.extend_from_slice(&4u32.to_le_bytes()); // dwChannelMask
        out.extend_from_slice(&3u16.to_le_bytes()); // IEEE_FLOAT
        out.extend_from_slice(&[
            0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
        ]);
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for &s in samples {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    #[test]
    fn wav_decoder_handles_stereo_downmix_resampling_and_extensible_float() {
        // 48 kHz stereo 440 Hz tone -> 16 kHz mono (exact 3:1 length reduction).
        let frames_48k = 48_000usize;
        let mut stereo = Vec::with_capacity(frames_48k * 2);
        for i in 0..frames_48k {
            let t = i as f64 / 48_000.0;
            let s = ((2.0 * PI * 440.0 * t).sin() * 16_384.0) as i16;
            stereo.push(s);
            stereo.push(s);
        }
        let wav_bytes = build_pcm16_wav(48_000, 2, &stereo);
        let mono_16k = decode_wav_to_16k_mono(&wav_bytes).unwrap();
        assert_eq!(mono_16k.len(), 16_000);

        // Verify 440 Hz signal energy survived downmix + anti-aliased resampling.
        let rms = (mono_16k[1000..15000]
            .iter()
            .map(|&x| f64::from(x) * f64::from(x))
            .sum::<f64>()
            / 14_000.0)
            .sqrt();
        assert!((rms - 0.3535).abs() < 0.02, "unexpected RMS: {rms}");

        // Extensible float32 WAV with NaN/out-of-range values sanitized.
        let float_wav =
            build_extensible_float32_wav(16_000, &[0.25, -0.5, f32::NAN, 2.5, -3.0, 0.0]);
        let decoded = decode_wav_to_16k_mono(&float_wav).unwrap();
        assert_eq!(decoded, vec![0.25, -0.5, 0.0, 1.0, -1.0, 0.0]);
    }

    #[test]
    fn resampler_eliminates_nyquist_aliasing_above_8khz() {
        // 12 kHz tone at 48 kHz is above 16 kHz Nyquist (8 kHz) and must be attenuated.
        let tone_12k: Vec<f32> = (0..4800)
            .map(|i| (2.0 * PI * 12_000.0 * (i as f64) / 48_000.0).sin() as f32)
            .collect();
        let down = resample_to_16k(tone_12k, 48_000);
        assert_eq!(down.len(), 1600);
        let peak = down[100..1500]
            .iter()
            .copied()
            .map(f32::abs)
            .fold(0.0f32, f32::max);
        assert!(peak < 0.01, "12 kHz tone aliased into 16 kHz band: {peak}");
    }

    #[tokio::test]
    async fn decode_reports_missing_ffmpeg_cleanly_and_uses_override_when_present() {
        let err =
            decode_audio_with_ffmpeg_override(b"OggS\0\x02fake".to_vec(), "voice.ogg", 1024, None)
                .await
                .unwrap_err()
                .to_string();
        assert!(
            err.contains("without `ffmpeg` installed"),
            "unexpected error: {err}"
        );

        let pcm = decode_audio_with_ffmpeg_override(vec![0, 64, 0, 192], "clip.pcm", 1024, None)
            .await
            .unwrap();
        assert_eq!(pcm, vec![0.5, -0.5]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let fake_ffmpeg = dir.path().join("mock-ffmpeg");
            // Emit two f32le samples: 0.25f32 (0x3e800000) and -0.25f32 (0xbe800000).
            std::fs::write(
                &fake_ffmpeg,
                "#!/bin/sh\ncat >/dev/null\nprintf '\\000\\000\\200\\076\\000\\000\\200\\276'\n",
            )
            .unwrap();
            std::fs::set_permissions(&fake_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();

            let samples = decode_audio_with_ffmpeg_override(
                b"OggS\0\x02opus".to_vec(),
                "voice.oga",
                1024,
                Some(&fake_ffmpeg),
            )
            .await
            .unwrap();
            assert_eq!(samples, vec![0.25, -0.25]);
        }
    }
}
