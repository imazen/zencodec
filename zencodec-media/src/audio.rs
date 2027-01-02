//! Audio frames and codec session contracts for `zencodec-media`.
//!
//! Mirrors the video session protocol in [`crate::session`] 1:1:
//! - Pipeline audio uses interleaved frames backed by [`SharedStorage`] charged
//!   to [`StorageBudget`], supporting zero-copy cloning and zero-copy trimming
//!   via [`AudioFrame::slice`].
//! - Pipeline sample representations are [`AudioSampleFormat::I16`],
//!   [`AudioSampleFormat::I32`] (with `valid_bits` for lossless 20/24/32-bit PCM),
//!   and [`AudioSampleFormat::F32`]. Wire formats (`u8`, packed 24-bit, `f64`,
//!   A-law, μ-law) stay inside PCM codec adapters.
//! - [`AudioDecoder`] and [`AudioEncoder`] use the same bounded `send` /
//!   `receive` / `end_input` / `reset` backpressure protocol and
//!   `Option<&dyn zencodec::Pulse>` cancellation as [`crate::session::VideoDecoder`]
//!   and [`crate::session::VideoEncoder`].

use alloc::boxed::Box;
use core::fmt;

use zencodec::encode::Fidelity;
use zencodec::storage::{BudgetError, OwnedStorage, SharedStorage, StorageBudget};

use crate::frame::FrameTiming;
use crate::packet::Packet;
use crate::session::{
    CodecConfig, ErasedError, ProtocolViolation, Receive, SendStatus, SessionError,
};
use crate::track::{ChannelOrder, TrackError};

/// Pipeline PCM sample representation carried by [`AudioFrame`].
///
/// Always interleaved by channel (`frame_index * channels + channel_index`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum AudioSampleFormat {
    /// Signed 16-bit integer PCM (`[-32768, 32767]`).
    I16,
    /// Signed 32-bit integer PCM with `valid_bits` (1..=32) significant bits
    /// stored in the most-significant or exact native integer range (e.g. 24-bit FLAC/PCM).
    I32 {
        /// Significant bits per sample (`1..=32`).
        valid_bits: u8,
    },
    /// 32-bit IEEE 754 floating-point PCM (nominal `[-1.0, 1.0]`).
    F32,
}

impl AudioSampleFormat {
    /// Size of one scalar sample in bytes.
    #[inline]
    #[must_use]
    pub const fn sample_bytes(self) -> usize {
        match self {
            Self::I16 => 2,
            Self::I32 { .. } | Self::F32 => 4,
        }
    }

    /// Returns `true` when the format parameters are valid (`valid_bits` in `1..=32`).
    #[inline]
    #[must_use]
    pub const fn is_valid(self) -> bool {
        match self {
            Self::I16 | Self::F32 => true,
            Self::I32 { valid_bits } => valid_bits >= 1 && valid_bits <= 32,
        }
    }
}

/// Validated audio stream format: sample rate, channels, and sample representation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioSpec {
    sample_rate: u32,
    channels: ChannelOrder,
    format: AudioSampleFormat,
}

impl AudioSpec {
    /// Construct a validated [`AudioSpec`].
    ///
    /// # Errors
    ///
    /// Returns [`TrackError::ZeroSampleRate`] if `sample_rate == 0` or
    /// [`TrackError::NoChannels`] if `channels.count == 0` or `format` has invalid `valid_bits`.
    pub const fn new(
        sample_rate: u32,
        channels: ChannelOrder,
        format: AudioSampleFormat,
    ) -> Result<Self, TrackError> {
        if sample_rate == 0 {
            return Err(TrackError::ZeroSampleRate);
        }
        if channels.count == 0 || !format.is_valid() {
            return Err(TrackError::NoChannels);
        }
        Ok(Self {
            sample_rate,
            channels,
            format,
        })
    }

    /// Samples per second per channel.
    #[inline]
    #[must_use]
    pub const fn sample_rate(self) -> u32 {
        self.sample_rate
    }

    /// Channel count and optional channel mask.
    #[inline]
    #[must_use]
    pub const fn channels(self) -> ChannelOrder {
        self.channels
    }

    /// Number of channels (`>= 1`).
    #[inline]
    #[must_use]
    pub const fn channel_count(self) -> u16 {
        self.channels.count
    }

    /// Sample representation.
    #[inline]
    #[must_use]
    pub const fn format(self) -> AudioSampleFormat {
        self.format
    }

    /// Bytes per interleaved multi-channel audio frame (`channels * sample_bytes`).
    #[inline]
    #[must_use]
    pub const fn frame_bytes(self) -> usize {
        (self.channels.count as usize).saturating_mul(self.format.sample_bytes())
    }
}

/// Borrowed view over interleaved audio samples inside an [`AudioFrame`].
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum AudioSamples<'a> {
    /// Interleaved signed 16-bit samples (`num_frames * channels`).
    I16(&'a [i16]),
    /// Interleaved signed 32-bit samples (`num_frames * channels`) with `valid_bits` significance.
    I32 {
        /// Interleaved sample slice.
        samples: &'a [i32],
        /// Significant bits per sample (`1..=32`).
        valid_bits: u8,
    },
    /// Interleaved 32-bit floating-point samples (`num_frames * channels`).
    F32(&'a [f32]),
}

impl AudioSamples<'_> {
    /// Total number of scalar samples across all channels.
    #[inline]
    #[must_use]
    pub const fn len(&self) -> usize {
        match self {
            Self::I16(s) => s.len(),
            Self::I32 { samples, .. } => samples.len(),
            Self::F32(s) => s.len(),
        }
    }

    /// Returns `true` when empty.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Clone)]
enum AudioStorage {
    I16(SharedStorage<i16>),
    I32(SharedStorage<i32>),
    F32(SharedStorage<f32>),
}

/// Failure constructing or slicing an [`AudioFrame`].
#[derive(Debug)]
#[non_exhaustive]
pub enum AudioFrameError {
    /// Sample count does not match `num_frames * channels` or overflows `usize`.
    LengthMismatch,
    /// Storage sample type does not match [`AudioSpec::format`].
    FormatMismatch,
    /// Managed [`StorageBudget`] rejected the allocation or slice range.
    Budget(BudgetError),
}

impl From<BudgetError> for AudioFrameError {
    fn from(e: BudgetError) -> Self {
        Self::Budget(e)
    }
}

impl fmt::Display for AudioFrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LengthMismatch => f.write_str("audio sample count does not match channels"),
            Self::FormatMismatch => f.write_str("audio sample storage does not match AudioSpec"),
            Self::Budget(e) => write!(f, "audio frame storage error: {e}"),
        }
    }
}

impl core::error::Error for AudioFrameError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Budget(e) => Some(e),
            _ => None,
        }
    }
}

/// Decoded or input PCM audio buffer backed by budget-accounted [`SharedStorage`].
///
/// Cloning an `AudioFrame` and trimming it via [`AudioFrame::slice`] are zero-copy
/// operations sharing the underlying allocation charge.
#[derive(Clone)]
pub struct AudioFrame {
    spec: AudioSpec,
    storage: AudioStorage,
    num_frames: usize,
    timing: FrameTiming,
    config_epoch: u32,
}

impl fmt::Debug for AudioFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AudioFrame")
            .field("spec", &self.spec)
            .field("num_frames", &self.num_frames)
            .field("timing", &self.timing)
            .field("config_epoch", &self.config_epoch)
            .finish()
    }
}

impl AudioFrame {
    /// Wrap budget-owned `i16` samples into an [`AudioFrame`].
    pub fn from_owned_i16(
        spec: AudioSpec,
        storage: OwnedStorage<i16>,
        timing: FrameTiming,
    ) -> Result<Self, AudioFrameError> {
        if spec.format() != AudioSampleFormat::I16 {
            return Err(AudioFrameError::FormatMismatch);
        }
        let ch = usize::from(spec.channel_count());
        if !storage.len().is_multiple_of(ch) {
            return Err(AudioFrameError::LengthMismatch);
        }
        let num_frames = storage.len() / ch;
        Ok(Self {
            spec,
            storage: AudioStorage::I16(storage.freeze()),
            num_frames,
            timing,
            config_epoch: 0,
        })
    }

    /// Wrap budget-owned `i32` samples into an [`AudioFrame`].
    pub fn from_owned_i32(
        spec: AudioSpec,
        storage: OwnedStorage<i32>,
        timing: FrameTiming,
    ) -> Result<Self, AudioFrameError> {
        if !matches!(spec.format(), AudioSampleFormat::I32 { .. }) {
            return Err(AudioFrameError::FormatMismatch);
        }
        let ch = usize::from(spec.channel_count());
        if !storage.len().is_multiple_of(ch) {
            return Err(AudioFrameError::LengthMismatch);
        }
        let num_frames = storage.len() / ch;
        Ok(Self {
            spec,
            storage: AudioStorage::I32(storage.freeze()),
            num_frames,
            timing,
            config_epoch: 0,
        })
    }

    /// Wrap budget-owned `f32` samples into an [`AudioFrame`].
    pub fn from_owned_f32(
        spec: AudioSpec,
        storage: OwnedStorage<f32>,
        timing: FrameTiming,
    ) -> Result<Self, AudioFrameError> {
        if spec.format() != AudioSampleFormat::F32 {
            return Err(AudioFrameError::FormatMismatch);
        }
        let ch = usize::from(spec.channel_count());
        if !storage.len().is_multiple_of(ch) {
            return Err(AudioFrameError::LengthMismatch);
        }
        let num_frames = storage.len() / ch;
        Ok(Self {
            spec,
            storage: AudioStorage::F32(storage.freeze()),
            num_frames,
            timing,
            config_epoch: 0,
        })
    }

    /// Copy interleaved `i16` samples into a budget-accounted [`AudioFrame`].
    pub fn copy_from_i16(
        spec: AudioSpec,
        samples: &[i16],
        budget: &StorageBudget,
        timing: FrameTiming,
    ) -> Result<Self, AudioFrameError> {
        if spec.format() != AudioSampleFormat::I16 {
            return Err(AudioFrameError::FormatMismatch);
        }
        let ch = usize::from(spec.channel_count());
        if !samples.len().is_multiple_of(ch) {
            return Err(AudioFrameError::LengthMismatch);
        }
        let mut storage = budget.filled(samples.len(), 0i16)?;
        storage.as_mut_slice().copy_from_slice(samples);
        Self::from_owned_i16(spec, storage, timing)
    }

    /// Copy interleaved `i32` samples into a budget-accounted [`AudioFrame`].
    pub fn copy_from_i32(
        spec: AudioSpec,
        samples: &[i32],
        budget: &StorageBudget,
        timing: FrameTiming,
    ) -> Result<Self, AudioFrameError> {
        if !matches!(spec.format(), AudioSampleFormat::I32 { .. }) {
            return Err(AudioFrameError::FormatMismatch);
        }
        let ch = usize::from(spec.channel_count());
        if !samples.len().is_multiple_of(ch) {
            return Err(AudioFrameError::LengthMismatch);
        }
        let mut storage = budget.filled(samples.len(), 0i32)?;
        storage.as_mut_slice().copy_from_slice(samples);
        Self::from_owned_i32(spec, storage, timing)
    }

    /// Copy interleaved `f32` samples into a budget-accounted [`AudioFrame`].
    pub fn copy_from_f32(
        spec: AudioSpec,
        samples: &[f32],
        budget: &StorageBudget,
        timing: FrameTiming,
    ) -> Result<Self, AudioFrameError> {
        if spec.format() != AudioSampleFormat::F32 {
            return Err(AudioFrameError::FormatMismatch);
        }
        let ch = usize::from(spec.channel_count());
        if !samples.len().is_multiple_of(ch) {
            return Err(AudioFrameError::LengthMismatch);
        }
        let mut storage = budget.floats(samples.len())?;
        storage.as_mut_slice().copy_from_slice(samples);
        Self::from_owned_f32(spec, storage, timing)
    }

    /// Zero-copy sub-frame view over `[start_frame, start_frame + frame_count)`
    /// with updated timing.
    pub fn slice(
        &self,
        start_frame: usize,
        frame_count: usize,
        timing: FrameTiming,
    ) -> Result<Self, AudioFrameError> {
        let end_frame = start_frame
            .checked_add(frame_count)
            .ok_or(AudioFrameError::LengthMismatch)?;
        if end_frame > self.num_frames {
            return Err(AudioFrameError::Budget(BudgetError::Range));
        }
        let ch = usize::from(self.spec.channel_count());
        let start = start_frame
            .checked_mul(ch)
            .ok_or(AudioFrameError::LengthMismatch)?;
        let end = end_frame
            .checked_mul(ch)
            .ok_or(AudioFrameError::LengthMismatch)?;
        let storage = match &self.storage {
            AudioStorage::I16(s) => AudioStorage::I16(s.slice(start..end)?),
            AudioStorage::I32(s) => AudioStorage::I32(s.slice(start..end)?),
            AudioStorage::F32(s) => AudioStorage::F32(s.slice(start..end)?),
        };
        Ok(Self {
            spec: self.spec,
            storage,
            num_frames: frame_count,
            timing,
            config_epoch: self.config_epoch,
        })
    }

    /// Stream format (sample rate, channel order, sample representation).
    #[inline]
    #[must_use]
    pub const fn spec(&self) -> AudioSpec {
        self.spec
    }

    /// Number of multi-channel audio frames (samples per channel).
    #[inline]
    #[must_use]
    pub const fn num_frames(&self) -> usize {
        self.num_frames
    }

    /// Interleaved sample slice with its exact format.
    #[inline]
    #[must_use]
    pub fn samples(&self) -> AudioSamples<'_> {
        match &self.storage {
            AudioStorage::I16(s) => AudioSamples::I16(s.as_slice()),
            AudioStorage::I32(s) => {
                let valid_bits = match self.spec.format() {
                    AudioSampleFormat::I32 { valid_bits } => valid_bits,
                    _ => 32,
                };
                AudioSamples::I32 {
                    samples: s.as_slice(),
                    valid_bits,
                }
            }
            AudioStorage::F32(s) => AudioSamples::F32(s.as_slice()),
        }
    }

    /// Presentation timing carried on this frame.
    #[inline]
    #[must_use]
    pub fn timing(&self) -> &FrameTiming {
        &self.timing
    }

    /// Configuration epoch this frame belongs to.
    #[inline]
    #[must_use]
    pub const fn config_epoch(&self) -> u32 {
        self.config_epoch
    }

    /// Attach a configuration epoch tag.
    #[inline]
    #[must_use]
    pub const fn with_config_epoch(mut self, epoch: u32) -> Self {
        self.config_epoch = epoch;
        self
    }
}

/// Per-stream audio facts known once the bitstream has been inspected.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct AudioStreamInfo {
    /// Decoded PCM specification.
    pub spec: AudioSpec,
    /// Encoder/priming delay in samples at the stream's sample rate, when known.
    pub encoder_delay_samples: u32,
    /// Trailing padding samples declared by the stream, when known.
    pub padding_samples: u32,
}

impl AudioStreamInfo {
    /// Construct stream info with zero declared delay and padding.
    #[must_use]
    pub const fn new(spec: AudioSpec) -> Self {
        Self {
            spec,
            encoder_delay_samples: 0,
            padding_samples: 0,
        }
    }

    /// Set declared encoder priming delay in samples.
    #[must_use]
    pub const fn with_encoder_delay_samples(mut self, samples: u32) -> Self {
        self.encoder_delay_samples = samples;
        self
    }

    /// Set declared trailing padding in samples.
    #[must_use]
    pub const fn with_padding_samples(mut self, samples: u32) -> Self {
        self.padding_samples = samples;
        self
    }
}

/// An audio decoder session: packets in, raw PCM [`AudioFrame`]s out.
///
/// Decoders emit raw samples without discarding container-declared priming;
/// a single presentation trimmer owns `[start, end)` sample intersection.
pub trait AudioDecoder {
    /// The implementation's error (recommended: `whereat::At<E>`).
    type Error: core::error::Error + Send + Sync + 'static;

    /// Start a configuration epoch before the first `send` and on every epoch change.
    fn configure(
        &mut self,
        config: &CodecConfig,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), SessionError<Self::Error>>;

    /// Offer one packet. `Accepted` takes its payload; `ReceivePending` leaves it
    /// intact for retry after `receive`.
    fn send(
        &mut self,
        packet: &mut Packet,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<SendStatus, SessionError<Self::Error>>;

    /// Pull one decoded [`AudioFrame`] at a time.
    fn receive(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Receive<AudioFrame>, SessionError<Self::Error>>;

    /// Declare end of input; idempotent. Then `receive` until `EndOfStream`.
    fn end_input(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), SessionError<Self::Error>>;

    /// Discard queued input, output, and filter state; keep configuration.
    fn reset(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), SessionError<Self::Error>>;

    /// Facts about the audio stream seen so far.
    fn stream_info(&self) -> Option<&AudioStreamInfo>;
}

/// An audio encoder session: PCM [`AudioFrame`]s in, compressed [`Packet`]s out.
pub trait AudioEncoder {
    /// The implementation's error (recommended: `whereat::At<E>`).
    type Error: core::error::Error + Send + Sync + 'static;

    /// Offer an audio frame handle.
    fn send(
        &mut self,
        frame: &AudioFrame,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<SendStatus, SessionError<Self::Error>>;

    /// Pull one encoded [`Packet`] at a time.
    fn receive(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Receive<Packet>, SessionError<Self::Error>>;

    /// Declare end of input; idempotent. Then `receive` until `EndOfStream`.
    fn end_input(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), SessionError<Self::Error>>;

    /// Codec configuration (including `codec_private` and `timing.codec_delay`)
    /// a muxer needs before writing the first packet.
    fn output_config(&self) -> Option<&CodecConfig>;

    /// Fidelity guaranteed by this prepared encoder, if qualified.
    fn output_fidelity(&self) -> Option<Fidelity> {
        None
    }
}

/// A type-erased, sendable audio decoder session.
pub type DynAudioDecoder = dyn AudioDecoder<Error = ErasedError> + Send;
/// A type-erased, sendable audio encoder session.
pub type DynAudioEncoder = dyn AudioEncoder<Error = ErasedError> + Send;

fn erase<E: core::error::Error + Send + Sync + 'static>(
    e: SessionError<E>,
) -> SessionError<ErasedError> {
    e.map_codec(|c| ErasedError::new(Box::new(c)))
}

/// Erases an audio decoder's error type.
pub struct AudioDecoderShim<D>(pub D);

impl<D: AudioDecoder> AudioDecoder for AudioDecoderShim<D> {
    type Error = ErasedError;

    fn configure(
        &mut self,
        config: &CodecConfig,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), SessionError<ErasedError>> {
        self.0.configure(config, pulse).map_err(erase)
    }

    fn send(
        &mut self,
        packet: &mut Packet,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<SendStatus, SessionError<ErasedError>> {
        self.0.send(packet, pulse).map_err(erase)
    }

    fn receive(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Receive<AudioFrame>, SessionError<ErasedError>> {
        self.0.receive(pulse).map_err(erase)
    }

    fn end_input(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), SessionError<ErasedError>> {
        self.0.end_input(pulse).map_err(erase)
    }

    fn reset(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), SessionError<ErasedError>> {
        self.0.reset(pulse).map_err(erase)
    }

    fn stream_info(&self) -> Option<&AudioStreamInfo> {
        self.0.stream_info()
    }
}

/// Erases an audio encoder's error type.
pub struct AudioEncoderShim<E>(pub E);

impl<E: AudioEncoder> AudioEncoder for AudioEncoderShim<E> {
    type Error = ErasedError;

    fn send(
        &mut self,
        frame: &AudioFrame,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<SendStatus, SessionError<ErasedError>> {
        self.0.send(frame, pulse).map_err(erase)
    }

    fn receive(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Receive<Packet>, SessionError<ErasedError>> {
        self.0.receive(pulse).map_err(erase)
    }

    fn end_input(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), SessionError<ErasedError>> {
        self.0.end_input(pulse).map_err(erase)
    }

    fn output_config(&self) -> Option<&CodecConfig> {
        self.0.output_config()
    }

    fn output_fidelity(&self) -> Option<Fidelity> {
        self.0.output_fidelity()
    }
}

/// Box and erase a sendable [`AudioDecoder`].
pub fn erase_audio_decoder<D: AudioDecoder + Send + 'static>(dec: D) -> Box<DynAudioDecoder> {
    Box::new(AudioDecoderShim(dec))
}

/// Box and erase a sendable [`AudioEncoder`].
pub fn erase_audio_encoder<E: AudioEncoder + Send + 'static>(enc: E) -> Box<DynAudioEncoder> {
    Box::new(AudioEncoderShim(enc))
}

/// Makes errors and cancellation terminal for any [`AudioDecoder`] until a successful `reset`.
pub struct FusedAudioDecoder<D> {
    inner: D,
    failed: bool,
}

impl<D> FusedAudioDecoder<D> {
    /// Wrap `inner`.
    pub const fn new(inner: D) -> Self {
        Self {
            inner,
            failed: false,
        }
    }

    /// The wrapped decoder.
    pub fn into_inner(self) -> D {
        self.inner
    }
}

impl<D: AudioDecoder> FusedAudioDecoder<D> {
    fn guard<T>(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
        f: impl FnOnce(&mut D) -> Result<T, SessionError<D::Error>>,
    ) -> Result<T, SessionError<D::Error>> {
        if self.failed {
            return Err(SessionError::Finished);
        }
        self.failed = true;
        if let Some(p) = pulse
            && let Err(r) = p.check()
        {
            return Err(SessionError::Cancelled(r));
        }
        let r = f(&mut self.inner);
        self.failed = r.is_err();
        r
    }
}

impl<D: AudioDecoder> AudioDecoder for FusedAudioDecoder<D> {
    type Error = D::Error;

    fn configure(
        &mut self,
        config: &CodecConfig,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), SessionError<D::Error>> {
        self.guard(pulse, |d| d.configure(config, pulse))
    }

    fn send(
        &mut self,
        packet: &mut Packet,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<SendStatus, SessionError<D::Error>> {
        self.guard(pulse, |d| d.send(packet, pulse))
    }

    fn receive(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Receive<AudioFrame>, SessionError<D::Error>> {
        self.guard(pulse, |d| d.receive(pulse))
    }

    fn end_input(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), SessionError<D::Error>> {
        self.guard(pulse, |d| d.end_input(pulse))
    }

    fn reset(&mut self, pulse: Option<&dyn zencodec::Pulse>) -> Result<(), SessionError<D::Error>> {
        self.failed = true;
        if let Some(p) = pulse
            && let Err(r) = p.check()
        {
            return Err(SessionError::Cancelled(r));
        }
        let r = self.inner.reset(pulse);
        self.failed = r.is_err();
        r
    }

    fn stream_info(&self) -> Option<&AudioStreamInfo> {
        self.inner.stream_info()
    }
}

/// Makes errors and cancellation terminal for any [`AudioEncoder`].
pub struct FusedAudioEncoder<E> {
    inner: E,
    failed: bool,
    ended: bool,
}

impl<E> FusedAudioEncoder<E> {
    /// Wrap `inner`.
    pub const fn new(inner: E) -> Self {
        Self {
            inner,
            failed: false,
            ended: false,
        }
    }

    /// The wrapped encoder.
    pub fn into_inner(self) -> E {
        self.inner
    }
}

impl<E: AudioEncoder> AudioEncoder for FusedAudioEncoder<E> {
    type Error = E::Error;

    fn send(
        &mut self,
        frame: &AudioFrame,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<SendStatus, SessionError<E::Error>> {
        if self.failed {
            return Err(SessionError::Finished);
        }
        if self.ended {
            self.failed = true;
            return Err(SessionError::Protocol(ProtocolViolation::SendAfterEnd));
        }
        self.failed = true;
        if let Some(p) = pulse
            && let Err(r) = p.check()
        {
            return Err(SessionError::Cancelled(r));
        }
        let r = self.inner.send(frame, pulse);
        self.failed = r.is_err();
        r
    }

    fn receive(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Receive<Packet>, SessionError<E::Error>> {
        if self.failed {
            return Err(SessionError::Finished);
        }
        self.failed = true;
        if let Some(p) = pulse
            && let Err(r) = p.check()
        {
            return Err(SessionError::Cancelled(r));
        }
        let r = self.inner.receive(pulse);
        self.failed = r.is_err();
        r
    }

    fn end_input(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), SessionError<E::Error>> {
        if self.failed {
            return Err(SessionError::Finished);
        }
        self.failed = true;
        if let Some(p) = pulse
            && let Err(r) = p.check()
        {
            return Err(SessionError::Cancelled(r));
        }
        let r = self.inner.end_input(pulse);
        self.failed = r.is_err();
        if r.is_ok() {
            self.ended = true;
        }
        r
    }

    fn output_config(&self) -> Option<&CodecConfig> {
        self.inner.output_config()
    }

    fn output_fidelity(&self) -> Option<Fidelity> {
        self.inner.output_fidelity()
    }
}

impl<D: AudioDecoder + ?Sized> AudioDecoder for Box<D> {
    type Error = D::Error;

    fn configure(
        &mut self,
        config: &CodecConfig,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), SessionError<D::Error>> {
        (**self).configure(config, pulse)
    }

    fn send(
        &mut self,
        packet: &mut Packet,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<SendStatus, SessionError<D::Error>> {
        (**self).send(packet, pulse)
    }

    fn receive(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Receive<AudioFrame>, SessionError<D::Error>> {
        (**self).receive(pulse)
    }

    fn end_input(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), SessionError<D::Error>> {
        (**self).end_input(pulse)
    }

    fn reset(&mut self, pulse: Option<&dyn zencodec::Pulse>) -> Result<(), SessionError<D::Error>> {
        (**self).reset(pulse)
    }

    fn stream_info(&self) -> Option<&AudioStreamInfo> {
        (**self).stream_info()
    }
}

impl<E: AudioEncoder + ?Sized> AudioEncoder for Box<E> {
    type Error = E::Error;

    fn send(
        &mut self,
        frame: &AudioFrame,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<SendStatus, SessionError<E::Error>> {
        (**self).send(frame, pulse)
    }

    fn receive(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Receive<Packet>, SessionError<E::Error>> {
        (**self).receive(pulse)
    }

    fn end_input(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), SessionError<E::Error>> {
        (**self).end_input(pulse)
    }

    fn output_config(&self) -> Option<&CodecConfig> {
        (**self).output_config()
    }

    fn output_fidelity(&self) -> Option<Fidelity> {
        (**self).output_fidelity()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zencodec::time::{TimeBase, Timestamp};

    #[test]
    fn audio_frame_budget_and_zero_copy_slice() {
        let budget = StorageBudget::new(1024, 4);
        let spec = AudioSpec::new(48_000, ChannelOrder::new(2), AudioSampleFormat::I16).unwrap();
        let samples = [10i16, 20, 30, 40, 50, 60, 70, 80];
        let tb = TimeBase::new(1, 48_000).unwrap();
        let timing = FrameTiming::at(Timestamp::new(0, tb));

        let frame = AudioFrame::copy_from_i16(spec, &samples, &budget, timing).unwrap();
        assert_eq!(frame.num_frames(), 4);
        let reserved = budget.reserved_bytes();
        assert!(reserved >= 16);

        let sliced = frame
            .slice(1, 2, FrameTiming::at(Timestamp::new(1, tb)))
            .unwrap();
        assert_eq!(sliced.num_frames(), 2);
        assert_eq!(budget.reserved_bytes(), reserved, "slice must not allocate");
        match sliced.samples() {
            AudioSamples::I16(s) => assert_eq!(s, &[30, 40, 50, 60]),
            other => panic!("unexpected format: {other:?}"),
        }

        // Budget exhaustion fails cleanly instead of panicking or over-allocating.
        let tiny = StorageBudget::new(4, 2);
        let err = AudioFrame::copy_from_i16(spec, &samples, &tiny, timing).unwrap_err();
        assert!(matches!(
            err,
            AudioFrameError::Budget(BudgetError::Bytes { .. })
        ));
    }
}
