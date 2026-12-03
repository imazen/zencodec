//! Codec-authoring adapters and advanced execution helpers.
//!
//! Ordinary consumers use the crate root ([`CodecSet`](crate::CodecSet),
//! [`operation::DecodeOptions`](crate::operation::DecodeOptions),
//! [`operation::EncodeOptions`](crate::operation::EncodeOptions)) and the
//! [`decode`](crate::decode) / [`encode`](crate::encode) modules.
//!
//! Codec authors implementing a simple one-shot still-image codec can
//! implement [`StillDecoder`] or [`StillEncoder`] and wrap it in
//! [`StillDecoderConfig`] or [`StillEncoderConfig`] to obtain a complete
//! [`DecoderConfig`] / [`EncoderConfig`] implementation without writing
//! boilerplate job, push-sink, or animation-stub glue.

use alloc::borrow::Cow;
use alloc::vec::Vec;
use zenpixels::{PixelFormat, PixelView};

use crate::decode::{
    Decode, DecodeCapabilities, DecodeJob, DecodeOutput, DecoderConfig, OutputInfo, SinkError,
};
use crate::encode::{EncodeCapabilities, EncodeJob, EncodeOutput, Encoder, EncoderConfig};
use crate::{ImageFormat, ImageInfo, Metadata, ResourceLimits, SharedPulse, UnsupportedOperation};

// Re-export advanced codec-authoring and driver primitives in one discoverable place.
pub use crate::decode::{
    BoundaryAction, BoundaryId, ControlError, ControlledIncrementalDecode, ControlledProgress,
    DecodeBoundary, DynControlledDecoder, ErasedIncrementalDecoder, FusedIncrementalDecoder,
    IncrementalDecode, Input, InputRequest, InterpretationFacts, InterpretationState,
    InterpretationUnavailable, Progress, RowStrip, StepError, StripDimensions, erase_controlled,
    erase_incremental,
};
pub use crate::encode::{
    ColorCarriers, EncodeDeclaration, EncodePlan, EncodePlanError, EncodeRows, InputRequirement,
    InputRetention, OrientationPlan, OutputPhase, OutputTiming, PullProgress, RowDemand,
    RowFillError, SourcePasses,
};
pub use crate::extensions::Extensions;
pub use crate::format::ImageFormatDefinition;
pub use crate::helpers;
pub use crate::info::Supplements;
pub use crate::metadata::MetadataFields;
pub use crate::set::{
    FactoryRole, ImageDecodeRole, ImageEncodeFactory, ImageEncodeRole, NamedFactory,
    RegistrationError, RegistrationId,
};
pub use crate::traits::Unsupported;

// =========================================================================
// StillEncoder / StillEncoderConfig
// =========================================================================

/// Simplified authoring trait for a one-shot still-image encoder.
///
/// Wrap an implementation in [`StillEncoderConfig`] to satisfy the full
/// [`EncoderConfig`] → [`EncodeJob`] → [`Encoder`] hierarchy without writing
/// boilerplate job or animation stubs.
///
/// Codecs that support streaming row push, animation, checked metadata
/// policies, or custom fidelity negotiation should implement [`EncoderConfig`]
/// directly.
pub trait StillEncoder: Clone + Send + Sync + 'static {
    /// Codec error type.
    type Error: core::error::Error + Send + Sync + 'static;

    /// Image format produced by this encoder.
    fn format() -> ImageFormat;

    /// Pixel formats accepted natively by [`encode_still`](Self::encode_still).
    fn supported_pixel_formats() -> &'static [PixelFormat];

    /// Static encoder capabilities.
    fn capabilities() -> &'static EncodeCapabilities;

    /// Reject an unsupported operation using this codec's error type.
    fn reject(op: UnsupportedOperation) -> Self::Error;

    /// Set the encode fidelity target (best-effort; default no-op).
    fn with_fidelity(self, _fidelity: crate::encode::Fidelity) -> Self {
        self
    }

    /// Resolved target fidelity, or `None` if this codec has no fidelity control.
    fn resolved_target_fidelity(&self) -> Option<crate::encode::Fidelity> {
        None
    }

    /// Set generic encoding effort (default no-op).
    fn with_generic_effort(self, _effort: i32) -> Self {
        self
    }

    /// Current generic effort, or `None` if unsupported.
    fn generic_effort(&self) -> Option<i32> {
        None
    }

    /// Set independent alpha quality (default no-op).
    fn with_alpha_quality(self, _quality: f32) -> Self {
        self
    }

    /// Current alpha quality, or `None` if unsupported.
    fn alpha_quality(&self) -> Option<f32> {
        None
    }

    /// Apply a checked [`EncodePolicy`](crate::encode::EncodePolicy) (default accepts only `none()`).
    fn try_set_policy(
        &mut self,
        policy: crate::encode::EncodePolicy,
    ) -> Result<(), UnsupportedOperation> {
        if policy != crate::encode::EncodePolicy::none() {
            return Err(UnsupportedOperation::EncodePolicy);
        }
        Ok(())
    }

    /// Encode one complete still image.
    fn encode_still(
        self,
        pixels: PixelView<'_>,
        metadata: Option<Metadata>,
        limits: ResourceLimits,
        pulse: SharedPulse,
    ) -> Result<EncodeOutput, Self::Error>;
}

/// Adapter that turns any [`StillEncoder`] into a complete [`EncoderConfig`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StillEncoderConfig<T> {
    inner: T,
}

impl<T> StillEncoderConfig<T> {
    /// Wrap a [`StillEncoder`] implementation.
    pub const fn new(inner: T) -> Self {
        Self { inner }
    }

    /// Borrow the underlying still encoder configuration.
    pub const fn inner(&self) -> &T {
        &self.inner
    }

    /// Mutably borrow the underlying still encoder configuration.
    pub fn inner_mut(&mut self) -> &mut T {
        &mut self.inner
    }

    /// Unwrap the underlying still encoder configuration.
    pub fn into_inner(self) -> T {
        self.inner
    }
}

impl<T: StillEncoder> EncoderConfig for StillEncoderConfig<T> {
    type Error = T::Error;
    type Job = StillEncodeJob<T>;

    fn format() -> ImageFormat {
        T::format()
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        T::supported_pixel_formats()
    }

    fn capabilities() -> &'static EncodeCapabilities {
        T::capabilities()
    }

    fn with_fidelity(mut self, fidelity: crate::encode::Fidelity) -> Self {
        self.inner = self.inner.with_fidelity(fidelity);
        self
    }

    fn resolved_target_fidelity(&self) -> Option<crate::encode::Fidelity> {
        self.inner.resolved_target_fidelity()
    }

    fn with_generic_effort(mut self, effort: i32) -> Self {
        self.inner = self.inner.with_generic_effort(effort);
        self
    }

    fn generic_effort(&self) -> Option<i32> {
        self.inner.generic_effort()
    }

    fn with_alpha_quality(mut self, quality: f32) -> Self {
        self.inner = self.inner.with_alpha_quality(quality);
        self
    }

    fn alpha_quality(&self) -> Option<f32> {
        self.inner.alpha_quality()
    }

    fn job(self) -> Self::Job {
        StillEncodeJob {
            config: self.inner,
            metadata: None,
            limits: ResourceLimits::none(),
            pulse: SharedPulse::default(),
        }
    }
}

/// Per-image encode job produced by [`StillEncoderConfig`].
#[derive(Clone, Debug)]
pub struct StillEncodeJob<T> {
    config: T,
    metadata: Option<Metadata>,
    limits: ResourceLimits,
    pulse: SharedPulse,
}

impl<T: StillEncoder> EncodeJob for StillEncodeJob<T> {
    type Error = T::Error;
    type Enc = StillEncodeExec<T>;
    type RowEnc = Unsupported<T::Error>;
    type AnimationFrameEnc = Unsupported<T::Error>;

    fn with_pulse(mut self, pulse: SharedPulse) -> Self {
        self.pulse = pulse;
        self
    }

    fn with_limits(mut self, limits: ResourceLimits) -> Self {
        self.limits = limits;
        self
    }

    fn resource_limits(&self) -> Option<ResourceLimits> {
        Some(self.limits)
    }

    fn try_set_policy(
        &mut self,
        policy: crate::encode::EncodePolicy,
    ) -> Result<(), UnsupportedOperation> {
        self.config.try_set_policy(policy)
    }

    fn with_unfiltered_metadata(mut self, meta: Metadata) -> Self {
        self.metadata = Some(meta);
        self
    }

    fn encoder(self) -> Result<Self::Enc, Self::Error> {
        Ok(StillEncodeExec {
            config: self.config,
            metadata: self.metadata,
            limits: self.limits,
            pulse: self.pulse,
        })
    }

    fn row_encoder(
        self,
        _declaration: &crate::encode::EncodeDeclaration,
    ) -> Result<Self::RowEnc, Self::Error> {
        Err(T::reject(UnsupportedOperation::RowLevelEncode))
    }

    fn animation_frame_encoder(self) -> Result<Self::AnimationFrameEnc, Self::Error> {
        Err(T::reject(UnsupportedOperation::AnimationEncode))
    }
}

/// One-shot encoder executor produced by [`StillEncodeJob`].
#[derive(Clone, Debug)]
pub struct StillEncodeExec<T> {
    config: T,
    metadata: Option<Metadata>,
    limits: ResourceLimits,
    pulse: SharedPulse,
}

impl<T: StillEncoder> Encoder for StillEncodeExec<T> {
    type Error = T::Error;

    fn reject(op: UnsupportedOperation) -> Self::Error {
        T::reject(op)
    }

    fn encode(self, pixels: PixelView<'_>) -> Result<EncodeOutput, Self::Error> {
        self.config
            .encode_still(pixels, self.metadata, self.limits, self.pulse)
    }
}

// =========================================================================
// StillDecoder / StillDecoderConfig
// =========================================================================

/// Simplified authoring trait for a one-shot still-image decoder.
///
/// Wrap an implementation in [`StillDecoderConfig`] to satisfy the full
/// [`DecoderConfig`] → [`DecodeJob`] → [`Decode`] hierarchy (including
/// [`DecodeJob::push_decoder`] via [`helpers::copy_decode_to_sink`]) without
/// writing streaming or animation stubs.
///
/// Codecs that support native row streaming, incremental byte-driven decoding,
/// animation, or checked decode policies should implement [`DecoderConfig`]
/// directly.
pub trait StillDecoder: Clone + Send + Sync + 'static {
    /// Codec error type.
    type Error: core::error::Error + Send + Sync + 'static;

    /// Image formats recognized by this decoder.
    fn formats() -> &'static [ImageFormat];

    /// Pixel formats this decoder can produce natively.
    fn supported_pixel_formats() -> &'static [PixelFormat];

    /// Static decoder capabilities.
    fn capabilities() -> &'static DecodeCapabilities;

    /// Reject an unsupported operation using this codec's error type.
    fn reject(op: UnsupportedOperation) -> Self::Error;

    /// Convert a [`SinkError`] from the default `push_decoder` bridge into
    /// this codec's error type.
    fn wrap_sink_error(err: SinkError) -> Self::Error;

    /// Probe image metadata from header bytes without decoding pixels.
    fn probe_still(&self, data: &[u8], limits: &ResourceLimits) -> Result<ImageInfo, Self::Error>;

    /// Predict decoded dimensions and pixel format without decoding pixels.
    fn output_info_still(
        &self,
        data: &[u8],
        limits: &ResourceLimits,
    ) -> Result<OutputInfo, Self::Error>;

    /// Validate input before constructing the one-shot decoder.
    ///
    /// By default this calls [`probe_still`](Self::probe_still) so malformed
    /// headers and limit violations fail fast with exact codec-side error traces
    /// before constructing [`StillDecodeExec`]. Codecs with expensive header
    /// probes that validate inside [`decode_still`](Self::decode_still) can
    /// override this to return `Ok(())` and avoid a double header parse.
    fn validate_input(&self, data: &[u8], limits: &ResourceLimits) -> Result<(), Self::Error> {
        self.probe_still(data, limits).map(|_| ())
    }

    /// Record a crop hint on the decoder config (default no-op).
    fn with_crop_hint(self, _crop: crate::PixelRect) -> Self {
        self
    }

    /// Record an orientation hint on the decoder config (default no-op).
    fn with_orientation(self, _hint: crate::OrientationHint) -> Self {
        self
    }

    /// Apply a checked [`DecodePolicy`](crate::decode::DecodePolicy) (default accepts only `none()`).
    fn try_set_policy(
        &mut self,
        policy: crate::decode::DecodePolicy,
    ) -> Result<(), UnsupportedOperation> {
        if policy != crate::decode::DecodePolicy::none() {
            return Err(UnsupportedOperation::DecodePolicy);
        }
        Ok(())
    }

    /// Decode one complete still image.
    fn decode_still(
        self,
        data: Cow<'_, [u8]>,
        preferred: &[PixelFormat],
        limits: ResourceLimits,
        pulse: SharedPulse,
    ) -> Result<DecodeOutput, Self::Error>;
}

/// Adapter that turns any [`StillDecoder`] into a complete [`DecoderConfig`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StillDecoderConfig<T> {
    inner: T,
}

impl<T> StillDecoderConfig<T> {
    /// Wrap a [`StillDecoder`] implementation.
    pub const fn new(inner: T) -> Self {
        Self { inner }
    }

    /// Borrow the underlying still decoder configuration.
    pub const fn inner(&self) -> &T {
        &self.inner
    }

    /// Mutably borrow the underlying still decoder configuration.
    pub fn inner_mut(&mut self) -> &mut T {
        &mut self.inner
    }

    /// Unwrap the underlying still decoder configuration.
    pub fn into_inner(self) -> T {
        self.inner
    }
}

impl<T: StillDecoder> DecoderConfig for StillDecoderConfig<T> {
    type Error = T::Error;
    type Job<'a> = StillDecodeJob<T>;

    fn formats() -> &'static [ImageFormat] {
        T::formats()
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        T::supported_pixel_formats()
    }

    fn capabilities() -> &'static DecodeCapabilities {
        T::capabilities()
    }

    fn job<'a>(self) -> Self::Job<'a> {
        StillDecodeJob {
            config: self.inner,
            limits: ResourceLimits::none(),
            pulse: SharedPulse::default(),
        }
    }
}

/// Per-image decode job produced by [`StillDecoderConfig`].
#[derive(Clone, Debug)]
pub struct StillDecodeJob<T> {
    config: T,
    limits: ResourceLimits,
    pulse: SharedPulse,
}

impl<'a, T: StillDecoder> DecodeJob<'a> for StillDecodeJob<T> {
    type Error = T::Error;
    type Dec = StillDecodeExec<'a, T>;
    type StreamDec = Unsupported<T::Error>;
    type AnimationFrameDec = Unsupported<T::Error>;

    fn with_pulse(mut self, pulse: SharedPulse) -> Self {
        self.pulse = pulse;
        self
    }

    fn with_limits(mut self, limits: ResourceLimits) -> Self {
        self.limits = limits;
        self
    }

    fn try_set_policy(
        &mut self,
        policy: crate::decode::DecodePolicy,
    ) -> Result<(), UnsupportedOperation> {
        self.config.try_set_policy(policy)
    }

    fn with_crop_hint(mut self, crop: crate::PixelRect) -> Self {
        self.config = self.config.with_crop_hint(crop);
        self
    }

    fn with_orientation(mut self, hint: crate::OrientationHint) -> Self {
        self.config = self.config.with_orientation(hint);
        self
    }

    fn wrap_sink_error(err: SinkError) -> Self::Error {
        T::wrap_sink_error(err)
    }

    fn probe(&self, data: &[u8]) -> Result<ImageInfo, Self::Error> {
        self.config.probe_still(data, &self.limits)
    }

    fn output_info(&self, data: &[u8]) -> Result<OutputInfo, Self::Error> {
        self.config.output_info_still(data, &self.limits)
    }

    fn decoder(
        self,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<Self::Dec, Self::Error> {
        self.config.validate_input(&data, &self.limits)?;
        Ok(StillDecodeExec {
            config: self.config,
            data,
            preferred: preferred.to_vec(),
            limits: self.limits,
            pulse: self.pulse,
        })
    }

    fn streaming_decoder(
        self,
        _data: Cow<'a, [u8]>,
        _preferred: &[PixelFormat],
    ) -> Result<Self::StreamDec, Self::Error> {
        Err(T::reject(UnsupportedOperation::RowLevelDecode))
    }

    fn animation_frame_decoder(
        self,
        _data: Cow<'a, [u8]>,
        _preferred: &[PixelFormat],
    ) -> Result<Self::AnimationFrameDec, Self::Error> {
        Err(T::reject(UnsupportedOperation::AnimationDecode))
    }
}

/// One-shot decoder executor produced by [`StillDecodeJob`].
#[derive(Debug)]
pub struct StillDecodeExec<'a, T> {
    config: T,
    data: Cow<'a, [u8]>,
    preferred: Vec<PixelFormat>,
    limits: ResourceLimits,
    pulse: SharedPulse,
}

impl<T: StillDecoder> Decode for StillDecodeExec<'_, T> {
    type Error = T::Error;

    fn decode(self) -> Result<DecodeOutput, Self::Error> {
        self.config
            .decode_still(self.data, &self.preferred, self.limits, self.pulse)
    }
}
