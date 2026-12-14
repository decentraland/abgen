//! `ogg-mono` audio variants (the `a` class): the source clip decoded, every frame averaged
//! across its channels to one, at the source sample rate (no resampling), and encoded as Ogg
//! Vorbis (VBR quality [`AUDIO_QUALITY`], stream serial [`AUDIO_STREAM_SERIAL`], so the bytes
//! depend on the clip alone). The web Explorer plays every clip as one channel, so there the
//! second channel of a stereo clip is download and decode work it never uses.
//!
//! Inputs are `.mp3`, `.ogg`, `.wav` and `.flac` content files. A clip that is already mono,
//! does not decode, or is longer than [`AUDIO_MAX_SECONDS`] gets no variant
//! ([`NoAudioVariant`]). Decoding is symphonia (pure Rust), encoding is libvorbis through
//! `vorbis_rs`; both are pinned exactly, because the variant bytes are CIDs.
//!
//! `ABGEN_BEVY_AUDIO=1` turns audio variants on (off by default).

use std::io::Cursor;
use std::num::{NonZeroU32, NonZeroU8};

use symphonia::core::audio::AudioBuffer;
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::errors::Error as DecodeError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use vorbis_rs::{VorbisBitrateManagementStrategy, VorbisEncoderBuilder};

/// The manifest `format` of the lane's audio variants.
pub const AUDIO_FORMAT: &str = "ogg-mono";
/// Longest clip that gets a variant, in seconds. Bounds the decode memory: a stereo clip is
/// 8 bytes a frame as decoded `f32`.
pub const AUDIO_MAX_SECONDS: u64 = 600;
/// Vorbis VBR target quality of the variant.
pub const AUDIO_QUALITY: f32 = 0.3;
/// Ogg stream serial of the variant. Fixed: the encoder's default is a random serial, which
/// would make the same clip a different file on every run.
pub const AUDIO_STREAM_SERIAL: i32 = 0;
/// Frames handed to the encoder at a time.
const ENCODE_BLOCK: usize = 4096;

/// Why an audio clip got no `ogg-mono` variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NoAudioVariant {
    /// Content not available.
    Missing,
    /// The clip has one channel already: nothing to gain.
    AlreadyMono,
    /// The decoder rejects the file, or it has no audio frames.
    Undecodable,
    /// More than [`AUDIO_MAX_SECONDS`] of audio.
    TooLong,
    /// The encoder refused the clip or failed on it.
    Error,
}

/// A decoded clip: its source channel count and rate, and one `f32` a frame (the channels'
/// mean).
struct Decoded {
    channels: usize,
    sample_rate: u32,
    mono: Vec<f32>,
}

/// The source clip as one Ogg Vorbis channel at its own sample rate.
pub fn mono_ogg(bytes: &[u8]) -> Result<Vec<u8>, NoAudioVariant> {
    let d = decode(bytes, true, AUDIO_MAX_SECONDS)?;
    encode(&d.mono, d.sample_rate)
}

/// Source channel count, sample rate and frame count of a clip (for checks and tests).
pub fn decode_info(bytes: &[u8]) -> Result<(usize, u32, usize), NoAudioVariant> {
    let d = decode(bytes, false, AUDIO_MAX_SECONDS)?;
    Ok((d.channels, d.sample_rate, d.mono.len()))
}

/// Decode every frame of the default track, averaging each frame's channels. Any decode error
/// other than the end of the stream is [`NoAudioVariant::Undecodable`]: a variant is never a
/// truncated clip. `reject_mono` stops at the first buffer of a one-channel clip.
fn decode(bytes: &[u8], reject_mono: bool, max_seconds: u64) -> Result<Decoded, NoAudioVariant> {
    use NoAudioVariant::{AlreadyMono, TooLong, Undecodable};
    let mss = MediaSourceStream::new(
        Box::new(Cursor::new(bytes.to_vec())),
        MediaSourceStreamOptions::default(),
    );
    let mut format = symphonia::default::get_probe()
        .format(
            &Hint::new(),
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|_| Undecodable)?
        .format;
    let (track_id, params) = {
        let t = format.default_track().ok_or(Undecodable)?;
        (t.id, t.codec_params.clone())
    };
    if reject_mono && params.channels.is_some_and(|c| c.count() == 1) {
        return Err(AlreadyMono);
    }
    let mut decoder = symphonia::default::get_codecs()
        .make(&params, &DecoderOptions::default())
        .map_err(|_| Undecodable)?;

    let mut first: Option<(usize, u32)> = None;
    let mut mono: Vec<f32> = Vec::new();
    let mut scratch: Option<AudioBuffer<f32>> = None;
    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(DecodeError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(_) => return Err(Undecodable),
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = decoder.decode(&packet).map_err(|_| Undecodable)?;
        let spec = *decoded.spec();
        let channels = spec.channels.count();
        if channels == 0 || spec.rate == 0 {
            return Err(Undecodable);
        }
        match first {
            None => {
                if reject_mono && channels == 1 {
                    return Err(AlreadyMono);
                }
                first = Some((channels, spec.rate));
            }
            // A stream that changes shape mid-clip has no single mono rendering.
            Some(f) if f != (channels, spec.rate) => return Err(Undecodable),
            Some(_) => {}
        }
        let frames = decoded.frames();
        if frames == 0 {
            continue;
        }
        if (mono.len() + frames) as u64 > u64::from(spec.rate) * max_seconds {
            return Err(TooLong);
        }
        if scratch
            .as_ref()
            .is_none_or(|b| b.capacity() < decoded.capacity() || *b.spec() != spec)
        {
            scratch = Some(decoded.make_equivalent::<f32>());
        }
        let buf = scratch.as_mut().expect("scratch buffer was just set");
        decoded.convert(buf);
        let planes = buf.planes();
        let planes = planes.planes();
        let n = channels as f32;
        mono.reserve(frames);
        for i in 0..frames {
            let mut sum = 0f32;
            for p in planes {
                sum += p[i];
            }
            mono.push(sum / n);
        }
    }
    match first {
        Some((channels, sample_rate)) if !mono.is_empty() => Ok(Decoded {
            channels,
            sample_rate,
            mono,
        }),
        _ => Err(Undecodable),
    }
}

/// One-channel Ogg Vorbis of `mono` at `sample_rate`.
fn encode(mono: &[f32], sample_rate: u32) -> Result<Vec<u8>, NoAudioVariant> {
    let rate = NonZeroU32::new(sample_rate).ok_or(NoAudioVariant::Undecodable)?;
    let mut enc = VorbisEncoderBuilder::new_with_serial(
        rate,
        NonZeroU8::MIN,
        Vec::<u8>::new(),
        AUDIO_STREAM_SERIAL,
    )
    .bitrate_management_strategy(VorbisBitrateManagementStrategy::QualityVbr {
        target_quality: AUDIO_QUALITY,
    })
    .build()
    .map_err(|_| NoAudioVariant::Error)?;
    for block in mono.chunks(ENCODE_BLOCK) {
        enc.encode_audio_block([block])
            .map_err(|_| NoAudioVariant::Error)?;
    }
    enc.finish().map_err(|_| NoAudioVariant::Error)
}

/// Whether a no-variant outcome is a property of the input (recorded, never retried) or of
/// the run (not recorded: a missing file may appear). A failed encode is recorded too: an
/// outcome that is not final leaves the entity without a manifest, and a clip the encoder
/// refuses every time would then cost the entity its other variants.
pub fn audio_reason_is_final(r: NoAudioVariant) -> bool {
    !matches!(r, NoAudioVariant::Missing)
}

/// A 16-bit PCM WAV of a 440 Hz sine: `channels` interleaved channels, `seconds` long (for
/// tests).
#[cfg(test)]
pub(crate) fn sine_wav(channels: u16, rate: u32, seconds: f32) -> Vec<u8> {
    let frames = (rate as f32 * seconds) as usize;
    let data_len = (frames * channels as usize * 2) as u32;
    let mut w = Vec::with_capacity(44 + data_len as usize);
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data_len).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&channels.to_le_bytes());
    w.extend_from_slice(&rate.to_le_bytes());
    w.extend_from_slice(&(rate * u32::from(channels) * 2).to_le_bytes());
    w.extend_from_slice(&(channels * 2).to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&data_len.to_le_bytes());
    for i in 0..frames {
        let t = i as f32 / rate as f32;
        let s = ((t * 440.0 * std::f32::consts::TAU).sin() * 0.5 * 32767.0) as i16;
        for _ in 0..channels {
            w.extend_from_slice(&s.to_le_bytes());
        }
    }
    w
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_wav_becomes_one_channel_ogg_at_the_source_rate() {
        let wav = sine_wav(2, 48_000, 0.5);
        let ogg = mono_ogg(&wav).unwrap();
        assert_eq!(&ogg[..4], b"OggS");
        let (channels, rate, frames) = decode_info(&ogg).unwrap();
        assert_eq!((channels, rate), (1, 48_000));
        let want = 24_000f64;
        assert!(
            (frames as f64 - want).abs() <= want * 0.05,
            "{frames} frames, expected about {want}"
        );
        // Fixed serial and settings: the same clip is the same bytes.
        assert_eq!(mono_ogg(&wav).unwrap(), ogg);
    }

    #[test]
    fn the_mean_of_the_channels_is_kept() {
        let wav = sine_wav(2, 22_050, 0.25);
        let d = decode(&wav, true, AUDIO_MAX_SECONDS).unwrap();
        assert_eq!((d.channels, d.sample_rate, d.mono.len()), (2, 22_050, 5512));
        // The two channels are equal, so their mean is the sample itself (16-bit to f32).
        let want = (((100.0f32 / 22_050.0) * 440.0 * std::f32::consts::TAU).sin() * 0.5 * 32767.0)
            .trunc()
            / 32768.0;
        assert!(
            (d.mono[100] - want).abs() < 1e-4,
            "{} vs {want}",
            d.mono[100]
        );
    }

    #[test]
    fn mono_garbage_and_long_clips_get_no_variant() {
        assert_eq!(
            mono_ogg(&sine_wav(1, 44_100, 0.2)),
            Err(NoAudioVariant::AlreadyMono)
        );
        assert_eq!(mono_ogg(&[0x42u8; 1000]), Err(NoAudioVariant::Undecodable));
        assert_eq!(mono_ogg(&[]), Err(NoAudioVariant::Undecodable));
        // Over the length limit (here 0 seconds): no variant, not a truncated one.
        let wav = sine_wav(2, 8_000, 0.5);
        assert_eq!(decode(&wav, true, 0).err(), Some(NoAudioVariant::TooLong));
    }

    #[test]
    fn only_a_missing_file_is_retried() {
        use NoAudioVariant::*;
        for r in [AlreadyMono, Undecodable, TooLong, Error] {
            assert!(audio_reason_is_final(r));
        }
        assert!(!audio_reason_is_final(Missing));
        assert_eq!(
            serde_json::to_value(AlreadyMono).unwrap(),
            serde_json::json!("already-mono")
        );
        assert_eq!(
            serde_json::from_value::<NoAudioVariant>(serde_json::json!("too-long")).unwrap(),
            TooLong
        );
    }
}
