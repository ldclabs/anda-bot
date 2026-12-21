use std::ops::Range;

/// Locate the WAV format chunk and audio data without decoding samples.
/// Metadata chunks can precede the data and are padded to an even length.
pub(crate) fn chunks(audio: &[u8]) -> Option<(&[u8], Range<usize>)> {
    if !infer2::audio::is_wav(audio) {
        return None;
    }
    let mut chunks = &audio[12..];
    let mut format = None;
    let mut samples = None;
    while chunks.len() >= 8 {
        let len = u32::from_le_bytes(chunks[4..8].try_into().ok()?);
        let body = &chunks[8..];
        // A streaming encoder may not know the final data length.
        let len = if &chunks[..4] == b"data" && len == u32::MAX {
            body.len()
        } else {
            len as usize
        };
        let data = body.get(..len)?;
        match &chunks[..4] {
            b"fmt " => format = Some(data),
            b"data" => {
                let start = audio.len() - body.len();
                samples = Some(start..start + len);
            }
            _ => {}
        }
        if let (Some(format), Some(samples)) = (format, &samples) {
            return Some((format, samples.clone()));
        }
        chunks = body.get(len + len % 2..)?;
    }
    None
}

/// Turn a completed HTTP stream into a seekable WAV. Some encoders have
/// to write placeholder lengths before they know how many samples will follow.
pub(crate) fn finish_stream(audio: &mut [u8]) -> Option<()> {
    let (format, mut samples) = chunks(audio)?;
    let riff_size = u32::from_le_bytes(audio[4..8].try_into().ok()?);
    let size = u32::try_from(audio.len() - 8).ok()?;
    if riff_size != u32::MAX && riff_size > size {
        return None;
    }
    if samples.is_empty() {
        samples.end = audio.len();
    }
    if format.len() < 16 || samples.is_empty() {
        return None;
    }
    audio[4..8].copy_from_slice(&size.to_le_bytes());
    audio[samples.start - 4..samples.start].copy_from_slice(&(samples.len() as u32).to_le_bytes());
    Some(())
}

#[cfg(test)]
pub(crate) fn test_wav(seconds: u32) -> Vec<u8> {
    let data_len = seconds * 32_000;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&16_000u32.to_le_bytes());
    bytes.extend_from_slice(&32_000u32.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    bytes.resize(bytes.len() + data_len as usize, 0);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_lengths_account_for_padded_metadata_and_reject_truncation() {
        let mut expected = test_wav(1);
        expected.splice(36..36, *b"JUNK\x01\0\0\0x\0");
        let size = expected.len() as u32 - 8;
        expected[4..8].copy_from_slice(&size.to_le_bytes());
        for placeholder in [0, u32::MAX] {
            let mut stream = expected.clone();
            stream[4..8].copy_from_slice(&placeholder.to_le_bytes());
            stream[50..54].copy_from_slice(&placeholder.to_le_bytes());
            finish_stream(&mut stream).unwrap();
            assert_eq!(stream, expected);
        }
        assert!(finish_stream(&mut test_wav(0)).is_none());
        expected.pop();
        assert!(finish_stream(&mut expected).is_none());
    }
}
