//! WAV and FLAC, mono 16-bit.

use anyhow::{anyhow, bail, Context, Result};
use flacenc::component::BitRepr;
use flacenc::error::Verify;

pub const WAV_HEADER: usize = 44;

pub fn wav_header(samples: usize, rate: u32) -> [u8; WAV_HEADER] {
    // A recording past 4 GB can't say so; readers go by the file's size.
    let data = u32::try_from(samples * 2).unwrap_or(u32::MAX).min(u32::MAX - 36);
    let mut h = [0u8; WAV_HEADER];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&(36 + data).to_le_bytes());
    h[8..16].copy_from_slice(b"WAVEfmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes()); // size of the fmt chunk
    h[20..22].copy_from_slice(&1u16.to_le_bytes());  // PCM
    h[22..24].copy_from_slice(&1u16.to_le_bytes());  // channels
    h[24..28].copy_from_slice(&rate.to_le_bytes());
    h[28..32].copy_from_slice(&(rate * 2).to_le_bytes());
    h[32..34].copy_from_slice(&2u16.to_le_bytes());  // bytes per frame
    h[34..36].copy_from_slice(&16u16.to_le_bytes()); // bits per sample
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data.to_le_bytes());
    h
}

pub fn pcm_bytes(samples: &[i16]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}

pub fn encode_wav(samples: &[i16], rate: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(WAV_HEADER + samples.len() * 2);
    out.extend_from_slice(&wav_header(samples.len(), rate));
    out.extend_from_slice(&pcm_bytes(samples));
    out
}

/// The smallest FLAC block. The last one may be shorter by the letter of the
/// format, but not every decoder takes it.
const MIN_BLOCK: usize = 16;

/// Lossless, but may add under a millisecond of silence at the end.
pub fn encode_flac(samples: &[i16], rate: u32) -> Result<Vec<u8>> {
    if samples.len() < MIN_BLOCK {
        bail!("too short");
    }
    let mut config = flacenc::config::Encoder::default();
    config.multithread = false;
    let config = config.into_verified().map_err(|(_, e)| anyhow!("{e}"))?;
    let mut wide: Vec<i32> = samples.iter().map(|&s| i32::from(s)).collect();
    let last = wide.len() % config.block_size;
    if (1..MIN_BLOCK).contains(&last) {
        wide.resize(wide.len() + MIN_BLOCK - last, 0);
    }
    let source = flacenc::source::MemSource::from_samples(&wide, 1, 16, rate as usize);
    let stream = flacenc::encode_with_fixed_block_size(&config, source, config.block_size).map_err(|e| anyhow!("{e:?}"))?;
    let mut sink = flacenc::bitsink::ByteSink::new();
    stream.write(&mut sink).map_err(|e| anyhow!("{e:?}"))?;
    Ok(sink.into_inner())
}

/// Read a recording of either format, told apart by content. Damaged files
/// give what can still be read.
pub fn decode(bytes: &[u8]) -> Result<(Vec<i16>, u32)> {
    if bytes.starts_with(b"fLaC") { decode_flac(bytes) } else { decode_wav(bytes) }
}

fn decode_flac(bytes: &[u8]) -> Result<(Vec<i16>, u32)> {
    let mut reader = claxon::FlacReader::new(bytes)?;
    let info = reader.streaminfo();
    if info.channels != 1 || info.bits_per_sample != 16 {
        bail!("not a mono 16-bit recording");
    }
    let samples: Vec<i16> = reader.samples().map_while(|s| s.ok()).map(|s| s as i16).collect();
    if samples.is_empty() {
        bail!("the file holds no audio");
    }
    Ok((samples, info.sample_rate))
}

fn decode_wav(bytes: &[u8]) -> Result<(Vec<i16>, u32)> {
    if bytes.len() < 12 || !bytes.starts_with(b"RIFF") || &bytes[8..12] != b"WAVE" {
        bail!("not a WAV or FLAC file");
    }
    let mut rate = None;
    let mut at = 12;
    while let Some(head) = bytes.get(at..at + 8) {
        let size = u32::from_le_bytes(head[4..8].try_into()?) as usize;
        let body = &bytes[at + 8..];
        match &head[..4] {
            b"fmt " => {
                let fmt = body.get(..16).context("the file is cut off")?;
                let word = |i: usize| u16::from_le_bytes([fmt[i], fmt[i + 1]]);
                if (word(0), word(2), word(14)) != (1, 1, 16) {
                    bail!("not a mono 16-bit recording");
                }
                rate = Some(u32::from_le_bytes(fmt[4..8].try_into()?));
            }
            b"data" => {
                // A recorder that was killed never filled the size in.
                let size = if size == 0 { body.len() } else { size.min(body.len()) };
                let samples = body[..size].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
                return Ok((samples, rate.context("the file has no format header")?));
            }
            _ => {}
        }
        at += 8 + size + size % 2;
    }
    bail!("the file holds no audio")
}

#[cfg(test)]
mod tests {
    use super::super::speech::tests::{noise, speech};
    use super::*;

    #[test]
    fn flac_round_trips_exactly_and_is_smaller() {
        for len in [16, 17, 4095, 4096, 4097, 4111, 4112, 40_000] {
            let mut s = speech(3.0, 0.1, 0.01);
            s[100] = i16::MIN;
            s[101] = i16::MAX;
            s.truncate(len);
            let flac = encode_flac(&s, 16_000).unwrap();
            let (got, rate) = decode(&flac).unwrap();
            assert!(rate == 16_000 && got.starts_with(&s), "{len} samples");
            assert!(got.len() - len < MIN_BLOCK && got[len..].iter().all(|&s| s == 0));
        }
        let s = noise(2.0, 0.01);
        assert!(encode_flac(&s, 48_000).unwrap().len() < s.len() * 2);
        assert_eq!(decode(&encode_flac(&s, 48_000).unwrap()).unwrap().1, 48_000);
    }

    #[test]
    fn wav_round_trips() {
        let s = speech(0.5, 0.1, 0.01);
        assert_eq!(decode(&encode_wav(&s, 44_100)).unwrap(), (s, 44_100));
    }

    #[test]
    fn a_wav_whose_recorder_was_killed_is_readable() {
        let s: Vec<i16> = (0..1000).collect();
        let mut wav = encode_wav(&s, 16_000);
        wav[..WAV_HEADER].copy_from_slice(&wav_header(0, 16_000));
        assert_eq!(decode(&wav).unwrap().0, s);
        // The header promises more than there is, and the last sample is torn.
        let mut wav = encode_wav(&s, 16_000);
        wav.truncate(WAV_HEADER + 999);
        assert_eq!(decode(&wav).unwrap().0, s[..499]);
    }

    #[test]
    fn a_truncated_flac_gives_its_beginning() {
        let s = speech(3.0, 0.1, 0.01);
        let flac = encode_flac(&s, 16_000).unwrap();
        let (got, _) = decode(&flac[..flac.len() / 2]).unwrap();
        assert!(got.len() > 4096 && s.starts_with(&got));
    }

    #[test]
    fn other_files_are_refused() {
        assert!(decode(b"").is_err());
        assert!(decode(b"RIFF\0\0\0\0WAVE").is_err());
        assert!(decode(b"root:x:0:0").is_err());
    }
}
