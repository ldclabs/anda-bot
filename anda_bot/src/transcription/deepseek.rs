use anda_core::BoxError;
use async_trait::async_trait;
use reqwest::multipart::{Form, Part};

use super::{TRANSCRIPTION_TIMEOUT, TranscriptionProvider, check_audio_size, parse_text_response};
use crate::{config, util::wav};

const MAX_AUDIO_BYTES: usize = 8 * 1024 * 1024;
const MAX_SECONDS: u64 = 120;
const TOO_LONG: &str = "DeepSeek ASR accepts at most 120 seconds of audio";
const UNSUPPORTED: &str = "DeepSeek ASR requires 16-bit PCM WAV or Ogg Opus audio";

pub struct DeepSeekSttProvider {
    api_url: reqwest::Url,
    api_key: String,
    http: reqwest::Client,
}

impl DeepSeekSttProvider {
    pub fn new(
        config: &config::DeepSeekSttConfig,
        http: reqwest::Client,
    ) -> Result<Self, BoxError> {
        let (api_url, api_key) =
            config::deepseek_speech_endpoint("transcription", &config.api_url, &config.api_key)?;
        Ok(Self {
            api_url,
            api_key,
            http,
        })
    }
}

#[async_trait]
impl TranscriptionProvider for DeepSeekSttProvider {
    fn supported_audio_formats(&self) -> &'static [&'static str] {
        &["wav", "ogg"]
    }

    async fn transcribe(&self, audio: Vec<u8>, _file_name: &str) -> Result<String, BoxError> {
        // DeepSeek detects the container from the bytes. Give it a matching
        // filename even for .oga/.opus attachments or a missing extension.
        let (name, mime) = audio_format(&audio)?;
        let file = Part::bytes(audio).file_name(name).mime_str(mime)?;
        let resp = self
            .http
            .post(self.api_url.clone())
            .bearer_auth(&self.api_key)
            .multipart(Form::new().part("file", file))
            .timeout(TRANSCRIPTION_TIMEOUT)
            .send()
            .await
            .map_err(|err| {
                format!(
                    "Failed to send DeepSeek ASR request: {:?}",
                    err.without_url()
                )
            })?;
        parse_text_response(resp, "DeepSeek ASR").await
    }
}

fn audio_format(audio: &[u8]) -> Result<(&'static str, &'static str), BoxError> {
    check_audio_size(audio, MAX_AUDIO_BYTES)?;
    if let Some((fmt, samples)) = wav::chunks(audio) {
        if fmt.len() < 16 || samples.is_empty() {
            return Err(UNSUPPORTED.into());
        }
        let codec = u16::from_le_bytes(fmt[..2].try_into()?);
        let channels = u16::from_le_bytes(fmt[2..4].try_into()?);
        let rate = u32::from_le_bytes(fmt[4..8].try_into()?);
        let bits = u16::from_le_bytes(fmt[14..16].try_into()?);
        // WAVE_FORMAT_EXTENSIBLE puts the codec in its subformat GUID.
        let pcm = codec == 1 || (codec == 0xfffe && fmt.get(24..28) == Some(&[1, 0, 0, 0]));
        if !pcm || bits != 16 {
            return Err(UNSUPPORTED.into());
        }
        if !matches!(rate, 8000 | 16000 | 22050 | 24000 | 32000 | 44100 | 48000) {
            return Err(format!("DeepSeek ASR does not support {rate} Hz WAV audio").into());
        }
        check_channels(channels)?;
        if samples.len() as u64 > MAX_SECONDS * u64::from(rate) * u64::from(channels) * 2 {
            return Err(TOO_LONG.into());
        }
        return Ok(("audio.wav", "audio/wav"));
    }
    if infer2::audio::is_ogg_opus(audio) && audio.len() >= 47 {
        // The first page contains OpusHead. Its channel count and pre-skip
        // are at offsets 9 and 10 of the identification packet.
        check_channels(u16::from(audio[37]))?;
        let pre_skip = u16::from_le_bytes(audio[38..40].try_into()?);
        if let Some(samples) = final_granule(audio)
            && samples > MAX_SECONDS * 48_000 + u64::from(pre_skip)
        {
            return Err(TOO_LONG.into());
        }
        return Ok(("audio.ogg", "audio/ogg"));
    }
    Err(UNSUPPORTED.into())
}

fn check_channels(channels: u16) -> Result<(), BoxError> {
    if !matches!(channels, 1 | 2) {
        return Err("DeepSeek ASR requires mono or stereo audio".into());
    }
    Ok(())
}

/// Opus timestamps use 48 kHz regardless of the recording rate (RFC 7845 §4).
/// Leave streams without a final timestamp to the server.
fn final_granule(audio: &[u8]) -> Option<u64> {
    let end = audio
        .windows(6)
        .rposition(|p| p.starts_with(b"OggS\0") && p[5] & 4 != 0)?;
    let page = audio.get(end..end + 27)?;
    if page[14..18] != audio[14..18] {
        return None;
    }
    let granule = u64::from_le_bytes(page[6..14].try_into().ok()?);
    (granule != u64::MAX).then_some(granule)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcription::TranscriptionManager;
    use crate::util::{http_client::new_reqwest_client, wav::test_wav};
    use axum::{Json, Router, body::Bytes, http::HeaderMap, routing::post};
    use serde_json::json;

    fn opus(seconds: u64) -> Vec<u8> {
        let mut audio = vec![0; 47];
        audio[..6].copy_from_slice(b"OggS\0\x02");
        audio[26..28].copy_from_slice(&[1, 19]);
        audio[28..38].copy_from_slice(b"OpusHead\x01\x02");
        audio[38..40].copy_from_slice(&312u16.to_le_bytes());
        let mut end = [0; 27];
        end[..6].copy_from_slice(b"OggS\0\x04");
        end[6..14].copy_from_slice(&(seconds * 48_000 + 312).to_le_bytes());
        audio.extend_from_slice(&end);
        audio
    }

    #[tokio::test]
    async fn deepseek_asr_sends_only_the_audio_file_and_reads_text() {
        let app = Router::new().route("/v1/tools/asr", post(
            |headers: HeaderMap, body: Bytes| async move {
                assert_eq!(headers["authorization"], "Bearer sk-test");
                let content_type = headers["content-type"].to_str().unwrap();
                let boundary = content_type.strip_prefix("multipart/form-data; boundary=").unwrap();
                let (name, mime, audio) = if body.windows(4).any(|s| s == b"RIFF") {
                    ("audio.wav", "audio/wav", test_wav(1))
                } else {
                    ("audio.ogg", "audio/ogg", opus(1))
                };
                let mut expected = format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: {mime}\r\n\r\n"
                ).into_bytes();
                expected.extend_from_slice(&audio);
                expected.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
                assert!(body.as_ref() == expected);
                Json(json!({"request_id": "request-1", "text": "你好", "duration_ms": 1000}))
            },
        ));
        let base = crate::test_support::spawn_http_mock(app).await;
        let config = config::TranscriptionConfig {
            enabled: true,
            default_provider: "deepseek".into(),
            initial_prompt: Some("Whisper only".into()),
            deepseek: Some(config::DeepSeekSttConfig {
                api_key: " sk-test ".into(),
                api_url: format!("{base}/v1/tools/asr"),
            }),
            ..Default::default()
        };
        let manager = TranscriptionManager::new(&config, new_reqwest_client())
            .unwrap()
            .unwrap();
        assert_eq!(manager.supported_audio_formats(), ["wav", "ogg"]);
        for (audio, name) in [
            (test_wav(1), "clip.WAV"),
            (opus(1), "voice.oga"),
            (opus(1), "audio.wav"),
        ] {
            assert_eq!(manager.transcribe(audio, name).await.unwrap(), "你好");
        }
    }

    #[test]
    fn deepseek_asr_checks_audio_contents_size_and_duration() {
        assert!(audio_format(&test_wav(120)).is_ok());
        assert!(audio_format(&opus(120)).is_ok());
        for audio in [test_wav(121), opus(121)] {
            assert_eq!(audio_format(&audio).unwrap_err().to_string(), TOO_LONG);
        }
        assert!(audio_format(&[]).is_err());
        assert!(
            audio_format(&vec![0; MAX_AUDIO_BYTES + 1])
                .unwrap_err()
                .to_string()
                .contains("too large")
        );
        for audio in [b"ID3".as_slice(), b"OggS", b"RIFF", b"webm"] {
            assert_eq!(audio_format(audio).unwrap_err().to_string(), UNSUPPORTED);
        }
        for (offset, value) in [(20, 3), (22, 3), (24, 1), (34, 24)] {
            let mut audio = test_wav(1);
            audio[offset] = value;
            assert!(audio_format(&audio).is_err());
        }
        let mut ogg = opus(1);
        ogg[37] = 3;
        assert!(audio_format(&ogg).is_err());
    }

    #[tokio::test]
    async fn deepseek_asr_distinguishes_silence_from_invalid_responses() {
        let app = Router::new()
            .route(
                "/error",
                post(|| async {
                    (
                        http::StatusCode::BAD_REQUEST,
                        Json(json!({"error":{"message":"invalid audio"}})),
                    )
                }),
            )
            .route(
                "/invalid",
                post(|| async { Json(json!({"duration_ms": 1000})) }),
            )
            .route("/silence", post(|| async { Json(json!({"text":""})) }));
        let base = crate::test_support::spawn_http_mock(app).await;
        let provider = |path: &str| {
            DeepSeekSttProvider::new(
                &config::DeepSeekSttConfig {
                    api_key: "key".into(),
                    api_url: format!("{base}/{path}"),
                },
                new_reqwest_client(),
            )
            .unwrap()
        };
        for (path, expected) in [
            ("error", "invalid audio"),
            ("invalid", "missing field `text`"),
        ] {
            let err = provider(path)
                .transcribe(opus(1), "audio.opus")
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(expected) && err.contains("DeepSeek ASR"),
                "{err}"
            );
        }
        assert_eq!(
            provider("silence")
                .transcribe(opus(1), "audio.ogg")
                .await
                .unwrap(),
            ""
        );
    }
}
