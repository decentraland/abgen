//! `ogg-mono` audio variants (the `a` class): the source clip decoded, every frame averaged
//! across its channels to one, at the source sample rate (no resampling), and encoded as Ogg
//! Vorbis (VBR quality [`AUDIO_QUALITY`], stream serial [`AUDIO_STREAM_SERIAL`], so the bytes
//! depend on the clip alone). The web Explorer plays every clip as one channel, so there the
//! second channel of a stereo clip is download and decode work it never uses.
//!
//! Inputs are `.mp3` and `.ogg` content files (the build picks them by extension; the decode
//! itself probes the container). `.wav` and `.flac` clips get no variant: a lossless original
//! decodes sample-exact and loops seamlessly, while the Explorer's decoder returns the tail
//! padding of an Ogg Vorbis stream, so a variant would put a gap in a seamless loop. The source
//! is decoded gapless: the encoder delay and padding its container records (the end granule of
//! an Ogg stream, the LAME tag of an MP3) are trimmed, not carried into the variant. An MP3
//! whose LAME tag records no delay or padding, or more than its frame count, is decoded as
//! it is. WAV bytes probe as WAV whatever the file is named, so a `.mp3` or `.ogg` file that
//! holds a WAV gets a variant too, within the same limits.
//!
//! A clip that is already mono,
//! does not decode, declares a sample rate above [`AUDIO_MAX_RATE`] or more than
//! [`AUDIO_MAX_CHANNELS`] channels, or is longer than [`AUDIO_MAX_SECONDS`] or
//! [`AUDIO_MAX_FRAMES`] gets no variant ([`NoAudioVariant`]). Decoding is symphonia (pure Rust), encoding is libvorbis through
//! `vorbis_rs`; both are pinned exactly, because the variant bytes are CIDs.
//!
//! A variant is kept only when it is smaller than its clip ([`size_gated`]): the encoder's rate
//! follows its quality setting, not the source's bitrate, and every Ogg Vorbis stream starts
//! with a few kilobytes of headers, so a low-bitrate or very short clip can come out larger.
//! Such a clip gets no variant (`size-gate`) and the client reads the original.
//!
//! A clip is untrusted input. What it can make the decoder allocate is bounded: the decoded
//! audio by [`AUDIO_MAX_FRAMES`], and a Vorbis setup header's codebooks by the vendored
//! `symphonia-codec-vorbis` (`crate/third_party`, the published crate with that bound added),
//! which is why the decoders are registered here (`codecs`) and not taken from symphonia's
//! default registry. Every sample handed to the C encoder is finite and within
//! [`AUDIO_MAX_SAMPLE`].
//!
//! `ABGEN_BEVY_AUDIO=1` turns audio variants on (off by default).

use std::io::Cursor;
use std::num::{NonZeroU32, NonZeroU8};
use std::sync::OnceLock;

use symphonia::core::audio::AudioBuffer;
use symphonia::core::codecs::{
    CodecParameters, CodecRegistry, DecoderOptions, CODEC_TYPE_MP1, CODEC_TYPE_MP2, CODEC_TYPE_MP3,
    CODEC_TYPE_VORBIS,
};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use vorbis_rs::{VorbisBitrateManagementStrategy, VorbisEncoderBuilder};

/// The manifest `format` of the lane's audio variants.
pub const AUDIO_FORMAT: &str = "ogg-mono";
/// Longest clip that gets a variant, in seconds at the rate the clip declares.
pub const AUDIO_MAX_SECONDS: u64 = 600;
/// Most frames a clip may decode to, whatever rate it declares ([`AUDIO_MAX_SECONDS`] at
/// 48 kHz). The rate comes from the file's header, so the seconds limit alone bounds nothing;
/// this one bounds the decode memory: the mono `f32` buffer is the only decoded audio kept, 4
/// bytes a frame (115 MB at the limit, up to twice that as capacity while it grows).
pub const AUDIO_MAX_FRAMES: u64 = 48_000 * AUDIO_MAX_SECONDS;
/// Highest source sample rate that gets a variant, in Hz. The variant keeps the source rate
/// and libvorbis refuses rates above 200 kHz, so a clip above this is refused before decoding.
pub const AUDIO_MAX_RATE: u32 = 192_000;
/// Most source channels that get a variant.
pub const AUDIO_MAX_CHANNELS: usize = 8;
/// Largest magnitude of a sample handed to the encoder (full scale is 1.0). A decoder can
/// return anything a float holds (a float WAV stores its samples as they are), and the
/// encoder is C code: a sample beyond this is clamped, and one that is not finite is silence.
/// Four times full scale leaves the overshoot of an ordinary lossy clip untouched.
pub const AUDIO_MAX_SAMPLE: f32 = 4.0;
/// Malformed packets a clip may have skipped and still get a variant, when that is more than
/// one packet in [`AUDIO_SKIPPED_SHARE`].
pub const AUDIO_MAX_SKIPPED: u64 = 8;
/// A clip may also have one malformed packet skipped for every this many packets.
pub const AUDIO_SKIPPED_SHARE: u64 = 100;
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
    /// The decoder rejects the file, it has no audio frames, or too many of its packets are
    /// malformed.
    Undecodable,
    /// A sample rate above [`AUDIO_MAX_RATE`] or more than [`AUDIO_MAX_CHANNELS`] channels.
    Unsupported,
    /// More than [`AUDIO_MAX_SECONDS`] of audio, or more than [`AUDIO_MAX_FRAMES`] frames.
    TooLong,
    /// The variant is not smaller than the clip ([`size_gated`]).
    SizeGate,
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

/// The length limits of a decode.
#[derive(Clone, Copy)]
struct Limits {
    seconds: u64,
    frames: u64,
}

impl Limits {
    const DEFAULT: Limits = Limits {
        seconds: AUDIO_MAX_SECONDS,
        frames: AUDIO_MAX_FRAMES,
    };

    /// Most frames a clip at `rate` may have.
    fn max_frames(self, rate: u32) -> u64 {
        (u64::from(rate) * self.seconds).min(self.frames)
    }
}

/// The decoders a clip may use: MP3 and PCM from symphonia, and Vorbis from the vendored
/// `symphonia-codec-vorbis`, which bounds what a setup header's codebooks may allocate.
/// symphonia's own `vorbis` feature is off, so the published Vorbis decoder is not in the build.
fn codecs() -> &'static CodecRegistry {
    static CODECS: OnceLock<CodecRegistry> = OnceLock::new();
    CODECS.get_or_init(|| {
        let mut r = CodecRegistry::new();
        r.register_all::<symphonia::default::codecs::MpaDecoder>();
        r.register_all::<symphonia::default::codecs::PcmDecoder>();
        r.register_all::<symphonia_codec_vorbis::VorbisDecoder>();
        r
    })
}

/// A sample as the encoder gets it: silence when it is not finite, otherwise within
/// [`AUDIO_MAX_SAMPLE`].
fn bounded_sample(x: f32) -> f32 {
    if x.is_finite() {
        x.clamp(-AUDIO_MAX_SAMPLE, AUDIO_MAX_SAMPLE)
    } else {
        0.0
    }
}

/// Whether `skipped` malformed packets out of `packets` are more than a clip may lose: more
/// than [`AUDIO_MAX_SKIPPED`] and more than one in [`AUDIO_SKIPPED_SHARE`].
fn too_many_skipped(skipped: u64, packets: u64) -> bool {
    skipped > AUDIO_MAX_SKIPPED.max(packets / AUDIO_SKIPPED_SHARE)
}

/// The source clip as one Ogg Vorbis channel at its own sample rate.
pub fn mono_ogg(bytes: &[u8]) -> Result<Vec<u8>, NoAudioVariant> {
    let d = decode(bytes, true, Limits::DEFAULT)?;
    encode(&d.mono, d.sample_rate)
}

/// Whether a variant of `variant_len` bytes is dropped for a clip of `source_len` bytes: a
/// variant is kept only when it is smaller than its clip (the rule of the model lane's `.br`
/// sidecars). The build applies it to what [`mono_ogg`] returns.
pub fn size_gated(source_len: usize, variant_len: usize) -> bool {
    variant_len >= source_len
}

/// Source channel count, sample rate and frame count of a clip (for checks and tests).
pub fn decode_info(bytes: &[u8]) -> Result<(usize, u32, usize), NoAudioVariant> {
    let d = decode(bytes, false, Limits::DEFAULT)?;
    Ok((d.channels, d.sample_rate, d.mono.len()))
}

/// The clip's container, opened with or without gapless trimming. Gapless, a reader marks the
/// delay and padding frames of each packet and the MP3 and Vorbis decoders drop them from the
/// buffers they return.
fn open(bytes: &[u8], gapless: bool) -> Result<Box<dyn FormatReader>, NoAudioVariant> {
    // An owned copy: the stream's source is a `'static` trait object.
    let mss = MediaSourceStream::new(
        Box::new(Cursor::new(bytes.to_vec())),
        MediaSourceStreamOptions::default(),
    );
    let options = FormatOptions {
        enable_gapless: gapless,
        ..FormatOptions::default()
    };
    symphonia::default::get_probe()
        .format(&Hint::new(), mss, &options, &MetadataOptions::default())
        .map(|probed| probed.format)
        .map_err(|_| NoAudioVariant::Undecodable)
}

/// Whether a clip opened as it is should be opened again gapless: see [`decode`].
fn gapless(params: &CodecParameters) -> bool {
    if params.codec == CODEC_TYPE_VORBIS {
        return true;
    }
    if ![CODEC_TYPE_MP1, CODEC_TYPE_MP2, CODEC_TYPE_MP3].contains(&params.codec) {
        return false;
    }
    let trim = u64::from(params.delay.unwrap_or(0)) + u64::from(params.padding.unwrap_or(0));
    trim > 0 && params.n_frames.is_none_or(|n| n > trim)
}

/// The id and codec parameters of the track a clip is decoded from.
fn default_track(format: &dyn FormatReader) -> Result<(u32, CodecParameters), NoAudioVariant> {
    let t = format.default_track().ok_or(NoAudioVariant::Undecodable)?;
    Ok((t.id, t.codec_params.clone()))
}

/// Decode every frame of the default track, averaging each frame's channels. A packet the
/// decoder reports as malformed is skipped, as a player skips it (an MP3 cut out of a longer
/// one starts with such frames), up to [`too_many_skipped`]; past that, and on any other
/// error than the end of the stream, the clip is [`NoAudioVariant::Undecodable`]. The rate, channel count and length the header declares
/// are checked before anything is decoded, and again on what the decoder returns.
/// `reject_mono` stops at the first buffer of a one-channel clip.
fn decode(bytes: &[u8], reject_mono: bool, limits: Limits) -> Result<Decoded, NoAudioVariant> {
    use NoAudioVariant::{AlreadyMono, TooLong, Undecodable, Unsupported};
    // Opened as it is first, then again gapless where the container records the trim:
    // always for Ogg Vorbis (the granule positions), and for an MP3 only when its LAME tag
    // records a delay or padding shorter than its frame count. Any other MP3 (no tag, the tag
    // of another encoder, or a trim longer than the clip) has nothing trustworthy to trim by,
    // and the frame count the reader has may be an estimate the gapless reader would cut it
    // at. Checking the trim against the frame count first also keeps the gapless reader's
    // own `frames - delay - padding` from wrapping.
    let mut format = open(bytes, false)?;
    let (mut track_id, mut params) = default_track(format.as_ref())?;
    if gapless(&params) {
        format = open(bytes, true)?;
        (track_id, params) = default_track(format.as_ref())?;
    }
    if reject_mono && params.channels.is_some_and(|c| c.count() == 1) {
        return Err(AlreadyMono);
    }
    if params.sample_rate.is_some_and(|r| r > AUDIO_MAX_RATE)
        || params
            .channels
            .is_some_and(|c| c.count() > AUDIO_MAX_CHANNELS)
    {
        return Err(Unsupported);
    }
    if params
        .n_frames
        .zip(params.sample_rate)
        .is_some_and(|(n, rate)| n > limits.max_frames(rate))
    {
        return Err(TooLong);
    }
    let mut decoder = codecs()
        .make(&params, &DecoderOptions::default())
        .map_err(|_| Undecodable)?;

    let mut first: Option<(usize, u32)> = None;
    let mut mono: Vec<f32> = Vec::new();
    let mut scratch: Option<AudioBuffer<f32>> = None;
    let (mut packets, mut skipped) = (0u64, 0u64);
    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(_) => return Err(Undecodable),
        };
        if packet.track_id() != track_id {
            continue;
        }
        packets += 1;
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymError::DecodeError(_)) => {
                skipped += 1;
                continue;
            }
            Err(_) => return Err(Undecodable),
        };
        let spec = *decoded.spec();
        let channels = spec.channels.count();
        if channels == 0 || spec.rate == 0 {
            return Err(Undecodable);
        }
        if spec.rate > AUDIO_MAX_RATE || channels > AUDIO_MAX_CHANNELS {
            return Err(Unsupported);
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
        if (mono.len() + frames) as u64 > limits.max_frames(spec.rate) {
            return Err(TooLong);
        }
        if scratch
            .as_ref()
            // The same capacity exactly: the conversion lays the planes out by the source's.
            .is_none_or(|b| b.capacity() != decoded.capacity() || *b.spec() != spec)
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
            mono.push(bounded_sample(sum / n));
        }
    }
    if too_many_skipped(skipped, packets) {
        return Err(Undecodable);
    }
    // An Ogg Vorbis stream ends at its last page's granule position, and what the last block
    // decodes past it is the encoder's padding. The reader trims that, except on a stream
    // whose audio fits in its first audio page, which it queues before it knows the end.
    let vorbis_frames = (params.codec == CODEC_TYPE_VORBIS)
        .then_some(params.n_frames)
        .flatten()
        .and_then(|n| usize::try_from(n).ok());
    if let Some(n) = vorbis_frames {
        mono.truncate(n);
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

/// A 32-bit float WAV of `samples` (interleaved, `channels` a frame), stored as they are (for
/// tests).
#[cfg(test)]
pub(crate) fn float_wav(channels: u16, rate: u32, samples: &[f32]) -> Vec<u8> {
    let data_len = (samples.len() * 4) as u32;
    let mut w = Vec::with_capacity(44 + data_len as usize);
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data_len).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&3u16.to_le_bytes());
    w.extend_from_slice(&channels.to_le_bytes());
    w.extend_from_slice(&rate.to_le_bytes());
    w.extend_from_slice(&(rate * u32::from(channels) * 4).to_le_bytes());
    w.extend_from_slice(&(channels * 4).to_le_bytes());
    w.extend_from_slice(&32u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        w.extend_from_slice(&s.to_le_bytes());
    }
    w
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
        // Decoded here, the variant has the source's frame count exactly: the encoder's tail
        // padding is past the stream's end granule.
        assert_eq!(decode_info(&ogg).unwrap(), (1, 48_000, 24_000));
        for (rate, seconds, frames) in [(22_050, 0.3, 6_615), (44_100, 0.1, 4_410)] {
            let ogg = mono_ogg(&sine_wav(2, rate, seconds)).unwrap();
            assert_eq!(decode_info(&ogg).unwrap(), (1, rate, frames));
        }
        // Fixed serial and settings: the same clip is the same bytes.
        assert_eq!(mono_ogg(&wav).unwrap(), ogg);
    }

    #[test]
    fn the_mean_of_the_channels_is_kept() {
        let wav = sine_wav(2, 22_050, 0.25);
        let d = decode(&wav, true, Limits::DEFAULT).unwrap();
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
        let seconds = Limits {
            seconds: 0,
            ..Limits::DEFAULT
        };
        assert_eq!(
            decode(&wav, true, seconds).err(),
            Some(NoAudioVariant::TooLong)
        );
    }

    #[test]
    fn the_declared_rate_does_not_lift_the_length_limit() {
        // The frame limit holds whatever rate the header declares: 4,000 frames against 1,000.
        let frames = Limits {
            frames: 1_000,
            ..Limits::DEFAULT
        };
        assert_eq!(frames.max_frames(8_000), 1_000);
        assert_eq!(frames.max_frames(1), 600);
        assert_eq!(
            Limits::DEFAULT.max_frames(u32::MAX),
            AUDIO_MAX_FRAMES,
            "a declared rate cannot raise the limit"
        );
        assert_eq!(
            decode(&sine_wav(2, 8_000, 0.5), true, frames).err(),
            Some(NoAudioVariant::TooLong)
        );
        // A rate above the limit is refused from the header, before anything is decoded.
        assert_eq!(
            mono_ogg(&sine_wav(2, AUDIO_MAX_RATE + 1, 0.01)),
            Err(NoAudioVariant::Unsupported)
        );
        assert_eq!(
            mono_ogg(&sine_wav(2, 400_000, 0.01)),
            Err(NoAudioVariant::Unsupported)
        );
        assert!(mono_ogg(&sine_wav(2, AUDIO_MAX_RATE, 0.01)).is_ok());
    }

    const STEREO_MP3: &[u8] = include_bytes!("../../testdata/audio/stereo.mp3");
    const STEREO_OGG: &[u8] = include_bytes!("../../testdata/audio/stereo.ogg");
    /// Frames of the clip the fixtures were encoded from: 0.25 s at 22,050 Hz, 440 Hz on the
    /// left and 880 Hz on the right, each at an eighth of full scale.
    const FIXTURE_FRAMES: usize = 5513;

    #[test]
    fn mp3_and_ogg_clips_become_one_channel() {
        for (name, clip) in [("mp3", STEREO_MP3), ("ogg", STEREO_OGG)] {
            let (channels, rate, frames) = decode_info(clip).unwrap();
            assert_eq!((channels, rate), (2, 22_050), "{name}");
            // At most the source's frames plus whatever delay and padding its container does
            // not record.
            assert!(
                (FIXTURE_FRAMES..FIXTURE_FRAMES + 4096).contains(&frames),
                "{name}: {frames} frames"
            );
            let ogg = mono_ogg(clip).unwrap();
            assert_eq!(&ogg[..4], b"OggS", "{name}");
            assert_eq!(decode_info(&ogg).unwrap(), (1, 22_050, frames), "{name}");
        }
    }

    #[test]
    fn two_different_channels_are_averaged() {
        // 440 Hz on the left and 880 Hz on the right, as a float WAV (stored as they are).
        let tau = std::f32::consts::TAU;
        let side = |i: usize, hz: f32| 0.125 * (tau * hz * i as f32 / 22_050.0).sin();
        let mut samples = Vec::new();
        for i in 0..5_513usize {
            samples.extend_from_slice(&[side(i, 440.0), side(i, 880.0)]);
        }
        let d = decode(&float_wav(2, 22_050, &samples), true, Limits::DEFAULT).unwrap();
        assert_eq!(
            (d.channels, d.sample_rate, d.mono.len()),
            (2, 22_050, 5_513)
        );
        for i in [100usize, 1000, 5000] {
            let want = (side(i, 440.0) + side(i, 880.0)) / 2.0;
            assert!(
                (d.mono[i] - want).abs() < 1e-6,
                "frame {i}: {} vs {want}",
                d.mono[i]
            );
        }
    }

    /// Where the fixture's 12 audio frames start: after a 20-byte ID3 tag and a 182-byte
    /// info frame (Xing "Info" tag with a frame count, then a "Lavf" LAME tag that records
    /// 1,105 frames of delay and 294 of padding). Each frame is 576 samples.
    const MP3_FRAMES: [usize; 12] = [
        202, 306, 411, 515, 620, 724, 829, 933, 1038, 1142, 1247, 1351,
    ];

    #[test]
    fn an_mp3_is_trimmed_only_by_a_delay_and_padding_it_records() {
        assert_eq!(
            decode_info(STEREO_MP3).unwrap(),
            (2, 22_050, FIXTURE_FRAMES)
        );
        // Without the info frame there is nothing to trim by, and the frame count the reader
        // has is an estimate: every decoded frame is kept.
        let (channels, rate, all) = decode_info(&STEREO_MP3[MP3_FRAMES[0]..]).unwrap();
        assert_eq!((channels, rate), (2, 22_050));
        assert!(
            all.is_multiple_of(576) && all > FIXTURE_FRAMES && all <= 12 * 576,
            "{all} frames"
        );
        let info = STEREO_MP3.windows(4).position(|w| w == b"Info").unwrap();
        // Flags (all four fields present), then the frame count.
        assert_eq!(STEREO_MP3[info + 4..info + 8], 15u32.to_be_bytes());
        let count = info + 8;
        // Frame count, byte count, table of contents, quality: then the LAME tag.
        let lame = info + 8 + 4 + 4 + 100 + 4;
        assert_eq!(&STEREO_MP3[lame..lame + 4], b"Lavf");
        // The tag of another encoder records no delay or padding: decoded as it is, even with
        // a frame count that disagrees with the frames that follow.
        let mut other = STEREO_MP3.to_vec();
        other[lame..lame + 4].copy_from_slice(b"Enc ");
        other[count..count + 4].copy_from_slice(&3u32.to_be_bytes());
        assert_eq!(decode_info(&other).unwrap(), (2, 22_050, all));
        // A delay and padding longer than the frame count are not trusted either (and the
        // gapless reader would compute a negative length from them).
        let mut short = STEREO_MP3.to_vec();
        short[count..count + 4].copy_from_slice(&1u32.to_be_bytes());
        assert_eq!(decode_info(&short).unwrap(), (2, 22_050, all));
    }

    #[test]
    fn malformed_mp3_frames_are_skipped_up_to_the_limit() {
        // All nine bits of a frame's first big_values (side information bits 22 to 30, after
        // an 8-bit main_data_begin, 2 private bits and a 12-bit part2_3_length) make it 511,
        // over the 288 the decoder accepts: the decoder reports the frame as malformed.
        let corrupt = |n: usize| {
            let mut clip = STEREO_MP3.to_vec();
            for &f in MP3_FRAMES.iter().rev().take(n) {
                assert_eq!(clip[f..f + 2], [0xff, 0xf3]);
                clip[f + 4 + 2] |= 0x03;
                clip[f + 4 + 3] |= 0xfe;
            }
            clip
        };
        assert!(mono_ogg(&corrupt(3)).is_ok());
        assert_eq!(
            mono_ogg(&corrupt(AUDIO_MAX_SKIPPED as usize + 1)),
            Err(NoAudioVariant::Undecodable)
        );
    }

    /// The Ogg page CRC: polynomial 0x04c11db7, no reflection, initial value 0.
    fn ogg_crc(page: &[u8]) -> u32 {
        let mut crc = 0u32;
        for &b in page {
            crc ^= u32::from(b) << 24;
            for _ in 0..8 {
                crc = if crc & 0x8000_0000 != 0 {
                    (crc << 1) ^ 0x04c1_1db7
                } else {
                    crc << 1
                };
            }
        }
        crc
    }

    /// Where the last page of `ogg` starts.
    fn last_page(ogg: &[u8]) -> usize {
        ogg.windows(4).rposition(|w| w == b"OggS").unwrap()
    }

    /// `ogg` with the granule position of its last page set to `granule`, and the page's CRC
    /// computed again.
    fn with_end_granule(ogg: &[u8], granule: u64) -> Vec<u8> {
        let mut out = ogg.to_vec();
        let last = last_page(&out);
        let segments = usize::from(out[last + 26]);
        let body: usize = out[last + 27..last + 27 + segments]
            .iter()
            .map(|&s| usize::from(s))
            .sum();
        assert_eq!(last + 27 + segments + body, out.len());
        out[last + 6..last + 14].copy_from_slice(&granule.to_le_bytes());
        out[last + 22..last + 26].fill(0);
        let crc = ogg_crc(&out[last..]);
        out[last + 22..last + 26].copy_from_slice(&crc.to_le_bytes());
        out
    }

    #[test]
    fn an_ogg_end_granule_cannot_lengthen_a_clip() {
        let ogg = mono_ogg(&sine_wav(2, 48_000, 2.0)).unwrap();
        assert_eq!(decode_info(&ogg).unwrap(), (1, 48_000, 96_000));
        // The same granule again gives the same bytes: the CRC is computed as the page has it.
        let last = last_page(&ogg);
        let end = u64::from_le_bytes(ogg[last + 6..last + 14].try_into().unwrap());
        assert_eq!(with_end_granule(&ogg, end), ogg);
        // A huge one is refused from the header, before anything is decoded.
        assert_eq!(
            decode_info(&with_end_granule(&ogg, 1 << 40)),
            Err(NoAudioVariant::TooLong)
        );
        // A smaller one cuts the clip there.
        assert_eq!(
            decode_info(&with_end_granule(&ogg, 48_000)).unwrap(),
            (1, 48_000, 48_000)
        );
        // Zero leaves at most the audio of the pages read before the end was known.
        match decode_info(&with_end_granule(&ogg, 0)) {
            Ok((1, 48_000, n)) => assert!(n < 96_000, "{n} frames"),
            other => assert_eq!(other, Err(NoAudioVariant::Undecodable)),
        }
    }

    #[test]
    fn a_clip_cut_short_still_gets_a_variant() {
        let cut = &STEREO_MP3[..STEREO_MP3.len() - 50];
        let ogg = mono_ogg(cut).unwrap();
        let (channels, rate, frames) = decode_info(&ogg).unwrap();
        assert_eq!((channels, rate), (1, 22_050));
        assert!(frames > FIXTURE_FRAMES / 2, "{frames} frames");
    }

    #[test]
    fn samples_reach_the_encoder_finite_and_bounded() {
        assert_eq!(bounded_sample(0.25), 0.25);
        assert_eq!(bounded_sample(-1.5), -1.5);
        assert_eq!(bounded_sample(1e30), AUDIO_MAX_SAMPLE);
        assert_eq!(bounded_sample(f32::NEG_INFINITY), 0.0);
        assert_eq!(bounded_sample(f32::NAN), 0.0);
        // A float WAV stores its samples as they are: every kind of value, in both channels.
        let odd = [
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::MAX,
            f32::MIN,
            1e30,
            -1e30,
            f32::MIN_POSITIVE,
        ];
        let mut samples = Vec::new();
        for i in 0..8_000usize {
            let quiet = ((i as f32) * 0.05).sin() * 0.25;
            let l = if i.is_multiple_of(7) {
                odd[(i / 7) % odd.len()]
            } else {
                quiet
            };
            let r = if i.is_multiple_of(11) {
                odd[(i / 11) % odd.len()]
            } else {
                quiet
            };
            samples.extend_from_slice(&[l, r]);
        }
        let wav = float_wav(2, 16_000, &samples);
        let d = decode(&wav, true, Limits::DEFAULT).unwrap();
        assert_eq!(
            (d.channels, d.sample_rate, d.mono.len()),
            (2, 16_000, 8_000)
        );
        assert!(d
            .mono
            .iter()
            .all(|x| x.is_finite() && x.abs() <= AUDIO_MAX_SAMPLE));
        // Frame 1 has no odd value in it: the mean of two equal samples is the sample.
        assert!((d.mono[1] - (0.05f32).sin() * 0.25).abs() < 1e-6);
        let ogg = mono_ogg(&wav).unwrap();
        let (channels, rate, _) = decode_info(&ogg).unwrap();
        assert_eq!((channels, rate), (1, 16_000));
    }

    #[test]
    fn a_few_malformed_packets_are_skipped_and_many_are_not() {
        assert!(!too_many_skipped(0, 0));
        assert!(!too_many_skipped(AUDIO_MAX_SKIPPED, 10));
        assert!(too_many_skipped(AUDIO_MAX_SKIPPED + 1, 10));
        // A long clip may lose one packet in a hundred.
        assert!(!too_many_skipped(100, 10_000));
        assert!(too_many_skipped(101, 10_000));
    }

    /// Bits written least significant first, as a Vorbis header packs them.
    struct Bits {
        bytes: Vec<u8>,
        used: u32,
    }

    impl Bits {
        fn put(&mut self, value: u32, bits: u32) {
            for i in 0..bits {
                if self.used.is_multiple_of(8) {
                    self.bytes.push(0);
                }
                if (value >> i) & 1 == 1 {
                    *self.bytes.last_mut().unwrap() |= 1 << (self.used % 8);
                }
                self.used += 1;
            }
        }
    }

    /// The decoder's answer to a Vorbis stream whose setup header starts with `codebook`:
    /// the identification header, then the setup header up to and including that data.
    fn vorbis_setup_error(codebook: &Bits) -> Option<&'static str> {
        let mut extra = Vec::new();
        extra.extend_from_slice(b"\x01vorbis");
        extra.extend_from_slice(&0u32.to_le_bytes());
        extra.push(2);
        extra.extend_from_slice(&44_100u32.to_le_bytes());
        extra.extend_from_slice(&[0u8; 12]);
        // Block sizes 256 and 2048, then the framing bit.
        extra.extend_from_slice(&[0xb8, 0x01]);
        extra.extend_from_slice(b"\x05vorbis");
        extra.extend_from_slice(&codebook.bytes);
        let mut params = CodecParameters::new();
        params
            .for_codec(CODEC_TYPE_VORBIS)
            .with_extra_data(extra.into_boxed_slice());
        match codecs().make(&params, &DecoderOptions::default()) {
            Err(SymError::DecodeError(msg)) => Some(msg),
            _ => None,
        }
    }

    /// A setup header that starts with one codebook of `dims` dimensions and `entries`
    /// entries, every codeword `len` bits long (length ordered), and lookup type `lookup`.
    fn one_codebook(dims: u32, entries: u32, len: u32, lookup: u32) -> Bits {
        let mut b = Bits {
            bytes: Vec::new(),
            used: 0,
        };
        // One codebook, its sync pattern, dimensions and entries.
        b.put(0, 8);
        b.put(0x0056_4342, 24);
        b.put(dims, 16);
        b.put(entries, 24);
        // Length ordered: the first length, then how many entries have it, in as many bits as
        // the entry count needs.
        b.put(1, 1);
        b.put(len - 1, 5);
        b.put(entries, 32 - entries.leading_zeros());
        b.put(lookup, 4);
        b
    }

    #[test]
    fn a_vorbis_setup_header_cannot_size_its_own_codebooks() {
        // 2^24 - 1 entries: refused when the entry count is read.
        assert_eq!(
            vorbis_setup_error(&one_codebook(1, 0x00ff_ffff, 24, 0)),
            Some("vorbis: codebooks exceed the entry limit")
        );
        // 2^17 entries (the entry limit) of 31 dimensions with a lookup table: 4,063,232
        // values, refused when the lookup type is read, before the table is unpacked.
        assert_eq!(
            vorbis_setup_error(&one_codebook(31, 1 << 17, 17, 1)),
            Some("vorbis: codebooks exceed the lookup value limit")
        );
        // 2^17 codewords of 17 bits: a complete code within the entry limit, whose decode
        // table needs a block for each of the 65,536 distinct 16-bit prefixes. Refused before
        // the table is built.
        assert_eq!(
            vorbis_setup_error(&one_codebook(1, 1 << 17, 17, 0)),
            Some("vorbis: codebooks exceed the table block limit")
        );
        // No dimensions.
        assert_eq!(
            vorbis_setup_error(&one_codebook(0, 1, 1, 0)),
            Some("vorbis: codebook has no dimensions")
        );
    }

    #[test]
    fn only_a_missing_file_is_retried() {
        use NoAudioVariant::*;
        for r in [
            AlreadyMono,
            Undecodable,
            Unsupported,
            TooLong,
            SizeGate,
            Error,
        ] {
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
        assert_eq!(
            serde_json::to_value(Unsupported).unwrap(),
            serde_json::json!("unsupported")
        );
        assert_eq!(
            serde_json::to_value(SizeGate).unwrap(),
            serde_json::json!("size-gate")
        );
    }

    #[test]
    fn a_variant_is_kept_only_when_smaller_than_its_clip() {
        assert!(!size_gated(1000, 999));
        assert!(size_gated(1000, 1000));
        assert!(size_gated(1000, 1001));
        // Half a second of 16-bit stereo PCM is far larger than its mono Ogg Vorbis.
        let wav = sine_wav(2, 48_000, 0.5);
        assert!(!size_gated(wav.len(), mono_ogg(&wav).unwrap().len()));
        // 80 frames are 364 bytes of WAV: less than the headers of an Ogg Vorbis stream.
        let tiny = sine_wav(2, 8_000, 0.01);
        assert_eq!(tiny.len(), 364);
        assert!(size_gated(tiny.len(), mono_ogg(&tiny).unwrap().len()));
    }
}
