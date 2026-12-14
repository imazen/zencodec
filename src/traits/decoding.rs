//! Decoder configuration and decode jobs.

use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::sync::Arc;
use core::fmt;

use crate::error::{CategorizedError, ErrorCategory, InvalidKind, RequestError};
use crate::estimate::{ComputeEnvironment, ImageCharacteristics, ResourceEstimate};
use crate::format::ImageFormat;
use crate::operating_point::{ConflictPolicy, CustomCodecParams, CustomParamsError};
use crate::orientation::OrientationHint;
use crate::{
    DecodeCapabilities, DecodeOutput, ImageInfo, OutputInfo, ResourceLimits, UnsupportedOperation,
};
use zenpixels::PixelFormat;

use super::BoxedError;
use super::decoder::{AnimationFrameDecoder, Decode, StreamingDecode};
use super::dyn_decoding::{
    AnimationFrameDecoderShim, DecoderShim, DynAnimationFrameDecoder, DynDecoder,
    DynStreamingDecoder, StreamingDecoderShim,
};

// ===========================================================================
// Per-request decode parameters
// ===========================================================================

/// Codec-agnostic per-request decode hints and configuration overrides.
///
/// Lets type-erased callers ([`DynDecoderConfig::dyn_job_with`](crate::decode::DynDecoderConfig::dyn_job_with),
/// [`CodecSet::decode_job_with`](crate::CodecSet::decode_job_with),
/// [`CodecSet::incremental_decoder_with`](crate::CodecSet::incremental_decoder_with))
/// supply quality-preserving streaming preferences, decode hints (`crop_hint`,
/// `orientation`, `gain_map_render`, `start_frame_index`), an optional erased
/// codec-specific [`CustomCodecParams`] patch, and an explicit [`ConflictPolicy`]
/// without losing format auto-detection or `Send + 'static` erasure.
///
/// Any field left `None` leaves the registered template / job default intact.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct DecodeParams {
    prefer_streaming: Option<bool>,
    orientation: Option<OrientationHint>,
    crop_hint: Option<zenpixels::PixelRect>,
    gain_map_render: Option<crate::GainMapRender>,
    start_frame_index: Option<u32>,
    custom: Option<Arc<dyn CustomCodecParams>>,
    conflict_policy: ConflictPolicy,
}

impl PartialEq for DecodeParams {
    fn eq(&self, other: &Self) -> bool {
        let custom_eq = match (&self.custom, &other.custom) {
            (None, None) => true,
            (Some(a), Some(b)) => a.dyn_eq(b.as_ref()),
            _ => false,
        };
        self.prefer_streaming == other.prefer_streaming
            && self.orientation == other.orientation
            && self.crop_hint == other.crop_hint
            && self.gain_map_render == other.gain_map_render
            && self.start_frame_index == other.start_frame_index
            && self.conflict_policy == other.conflict_policy
            && custom_eq
    }
}

impl DecodeParams {
    /// Empty parameter overrides (inherits every setting from the template,
    /// with [`ConflictPolicy::Strict`]).
    #[inline]
    pub const fn new() -> Self {
        Self {
            prefer_streaming: None,
            orientation: None,
            crop_hint: None,
            gain_map_render: None,
            start_frame_index: None,
            custom: None,
            conflict_policy: ConflictPolicy::Strict,
        }
    }

    /// Set the quality-preserving streaming decode preference for this request.
    /// See [`DecoderConfig::with_prefer_streaming`].
    #[inline]
    pub const fn with_prefer_streaming(mut self, prefer: bool) -> Self {
        self.prefer_streaming = Some(prefer);
        self
    }

    /// Set the orientation handling strategy for this request.
    #[inline]
    pub const fn with_orientation(mut self, hint: OrientationHint) -> Self {
        self.orientation = Some(hint);
        self
    }

    /// Set a source-coordinate crop hint for this request.
    #[inline]
    pub const fn with_crop_hint(mut self, crop: zenpixels::PixelRect) -> Self {
        self.crop_hint = Some(crop);
        self
    }

    /// Set the gain-map rendering intent for this request.
    #[inline]
    pub const fn with_gain_map_render(mut self, render: crate::GainMapRender) -> Self {
        self.gain_map_render = Some(render);
        self
    }

    /// Set the starting animation frame index (0-based) for this request.
    #[inline]
    pub const fn with_start_frame_index(mut self, index: u32) -> Self {
        self.start_frame_index = Some(index);
        self
    }

    /// Attach a codec-specific [`CustomCodecParams`] patch to this request.
    #[inline]
    pub fn with_custom<P: CustomCodecParams + 'static>(mut self, custom: P) -> Self {
        self.custom = Some(Arc::new(custom));
        self
    }

    /// Attach an already-shared [`CustomCodecParams`] patch to this request.
    #[inline]
    pub fn with_custom_arc(mut self, custom: Arc<dyn CustomCodecParams>) -> Self {
        self.custom = Some(custom);
        self
    }

    /// Set how foreign [`CustomCodecParams`] and conflicts should be resolved
    /// (default: [`ConflictPolicy::Strict`]).
    #[inline]
    pub const fn with_conflict_policy(mut self, policy: ConflictPolicy) -> Self {
        self.conflict_policy = policy;
        self
    }

    /// Configured streaming preference override, if any.
    #[inline]
    pub const fn prefer_streaming(&self) -> Option<bool> {
        self.prefer_streaming
    }

    /// Configured orientation hint, if any.
    #[inline]
    pub const fn orientation(&self) -> Option<OrientationHint> {
        self.orientation
    }

    /// Configured crop hint, if any.
    #[inline]
    pub const fn crop_hint(&self) -> Option<zenpixels::PixelRect> {
        self.crop_hint
    }

    /// Configured gain-map render intent, if any.
    #[inline]
    pub const fn gain_map_render(&self) -> Option<crate::GainMapRender> {
        self.gain_map_render
    }

    /// Configured animation start frame index, if any.
    #[inline]
    pub const fn start_frame_index(&self) -> Option<u32> {
        self.start_frame_index
    }

    /// Attached codec-specific [`CustomCodecParams`] patch, if any.
    #[inline]
    pub fn custom(&self) -> Option<&dyn CustomCodecParams> {
        self.custom.as_deref()
    }

    /// Attached [`Arc<dyn CustomCodecParams>`], if any.
    #[inline]
    pub fn custom_arc(&self) -> Option<&Arc<dyn CustomCodecParams>> {
        self.custom.as_ref()
    }

    /// Downcast the attached [`CustomCodecParams`] patch to a concrete codec type `P`.
    #[inline]
    pub fn custom_as<P: CustomCodecParams + 'static>(&self) -> Option<&P> {
        self.custom
            .as_deref()
            .and_then(|c| (c as &dyn core::any::Any).downcast_ref::<P>())
    }

    /// Configured [`ConflictPolicy`] (default: [`ConflictPolicy::Strict`]).
    #[inline]
    pub const fn conflict_policy(&self) -> ConflictPolicy {
        self.conflict_policy
    }

    /// Whether no overrides, hints, or custom params are set.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.prefer_streaming.is_none()
            && self.orientation.is_none()
            && self.crop_hint.is_none()
            && self.gain_map_render.is_none()
            && self.start_frame_index.is_none()
            && self.custom.is_none()
    }

    /// Merge `overrides` on top of `self` in place.
    ///
    /// - Every `Some` field in `overrides` replaces the corresponding field in
    ///   `self` (`prefer_streaming`, `orientation`, `crop_hint`,
    ///   `gain_map_render`, `start_frame_index`).
    /// - Custom params: if both layers have a custom payload, calls
    ///   [`CustomCodecParams::merge_override`] and falls back to replacing
    ///   with `overrides.custom` if it returns `None`.
    /// - `conflict_policy`: if `overrides.conflict_policy()` is not
    ///   [`ConflictPolicy::Strict`], replaces `self.conflict_policy`.
    pub fn merge(&mut self, overrides: &DecodeParams) {
        if overrides.prefer_streaming.is_some() {
            self.prefer_streaming = overrides.prefer_streaming;
        }
        if overrides.orientation.is_some() {
            self.orientation = overrides.orientation;
        }
        if overrides.crop_hint.is_some() {
            self.crop_hint = overrides.crop_hint;
        }
        if overrides.gain_map_render.is_some() {
            self.gain_map_render = overrides.gain_map_render;
        }
        if overrides.start_frame_index.is_some() {
            self.start_frame_index = overrides.start_frame_index;
        }
        match (&self.custom, &overrides.custom) {
            (Some(base), Some(over)) => {
                self.custom = Some(
                    base.merge_override(over.as_ref())
                        .unwrap_or_else(|| Arc::clone(over)),
                );
            }
            (None, Some(over)) => {
                self.custom = Some(Arc::clone(over));
            }
            (_, None) => {}
        }
        if overrides.conflict_policy != ConflictPolicy::Strict {
            self.conflict_policy = overrides.conflict_policy;
        }
    }

    /// Return a copy of `self` with `overrides` merged on top (see [`merge`](Self::merge)).
    #[must_use]
    pub fn merged_with(&self, overrides: &DecodeParams) -> Self {
        let mut merged = self.clone();
        merged.merge(overrides);
        merged
    }

    /// Apply config-level overrides (currently `prefer_streaming`) to `config`.
    pub fn apply_config<C: DecoderConfig>(&self, mut config: C) -> C {
        if let Some(prefer) = self.prefer_streaming {
            config = config.with_prefer_streaming(prefer);
        }
        config
    }

    /// Apply job-level hints (`orientation`, `crop_hint`, `gain_map_render`,
    /// `start_frame_index`) to `job`.
    pub fn apply_job<'a, J: DecodeJob<'a>>(&self, mut job: J) -> J {
        if let Some(hint) = self.orientation {
            job = job.with_orientation(hint);
        }
        if let Some(crop) = self.crop_hint {
            job = job.with_crop_hint(crop);
        }
        if let Some(render) = self.gain_map_render {
            job = job.with_gain_map_render(render);
        }
        if let Some(index) = self.start_frame_index {
            job = job.with_start_frame_index(index);
        }
        job
    }

    /// Apply job-level hints to a type-erased [`DynDecodeJob`](crate::decode::DynDecodeJob).
    pub fn apply_dyn_job(&self, job: &mut dyn crate::traits::DynDecodeJob<'_>) {
        if let Some(hint) = self.orientation {
            job.set_orientation(hint);
        }
        if let Some(crop) = self.crop_hint {
            job.set_crop_hint(crop);
        }
        if let Some(render) = self.gain_map_render {
            job.set_gain_map_render(render);
        }
        if let Some(index) = self.start_frame_index {
            job.set_start_frame_index(index);
        }
    }
}

/// Structured error returned when applying [`DecodeParams`] to a
/// [`DecoderConfig`] or executing a deferred-error
/// [`DynDecodeJob`](crate::decode::DynDecodeJob).
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum DecodeParamsError {
    /// [`CustomCodecParams`] or [`ConflictPolicy`] conflict / foreign type.
    Custom(CustomParamsError),
    /// A decode parameter knob is not supported by this decoder.
    UnsupportedKnob {
        /// Name of the unsupported knob.
        knob: &'static str,
    },
    /// A decode parameter knob value was invalid.
    InvalidValue {
        /// Name of the knob with an invalid value.
        knob: &'static str,
        /// Explanation of why the value was rejected.
        detail: Cow<'static, str>,
    },
}

impl fmt::Display for DecodeParamsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Custom(e) => write!(f, "{e}"),
            Self::UnsupportedKnob { knob } => {
                write!(f, "unsupported decode parameter `{knob}`")
            }
            Self::InvalidValue { knob, detail } => {
                write!(f, "invalid decode parameter `{knob}`: {detail}")
            }
        }
    }
}

impl core::error::Error for DecodeParamsError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Custom(e) => Some(e),
            Self::UnsupportedKnob { .. } | Self::InvalidValue { .. } => None,
        }
    }
}

impl From<CustomParamsError> for DecodeParamsError {
    fn from(err: CustomParamsError) -> Self {
        Self::Custom(err)
    }
}

impl CategorizedError for DecodeParamsError {
    fn codec_name(&self) -> Option<&'static str> {
        None
    }

    fn category(&self) -> ErrorCategory {
        match self {
            Self::Custom(CustomParamsError::ForeignType { .. }) | Self::UnsupportedKnob { .. } => {
                ErrorCategory::Request(RequestError::Unsupported(
                    UnsupportedOperation::DecodePolicy,
                ))
            }
            Self::Custom(e) => e.category(),
            Self::InvalidValue { .. } => {
                ErrorCategory::Request(RequestError::Invalid(InvalidKind::Parameters))
            }
        }
    }
}

// ===========================================================================
// Decoder configuration
// ===========================================================================

/// Reusable decoder configuration.
///
/// Implemented by each codec's config type. Config types are `Clone + Send +
/// Sync` with no lifetimes.
///
/// Probing lives on [`DecodeJob`], not here, because probing needs limits
/// and cancellation context.
pub trait DecoderConfig: Clone + Send + Sync {
    /// The codec-specific error type.
    type Error: core::error::Error + Send + Sync + 'static;

    /// Per-operation job type.
    ///
    /// The GAT lifetime `'a` is the data lifetime — it becomes concrete
    /// when the caller passes data to [`DecodeJob::decoder`].
    type Job<'a>: DecodeJob<'a, Error = Self::Error> + 'static;

    /// The image formats this decoder handles.
    ///
    /// A single-format decoder returns one element. Multi-format decoders
    /// (e.g., a bitmap crate handling BMP, ICO, CUR, TGA, PNM) return all
    /// formats they can decode. The dispatch layer registers this config
    /// for each format in the list.
    ///
    /// Must not be empty.
    fn formats() -> &'static [ImageFormat];

    /// Pixel formats this decoder can produce natively.
    ///
    /// Every pixel format is a guarantee: the decoder can produce this format
    /// without lossy conversion. Must not be empty.
    fn supported_pixel_formats() -> &'static [PixelFormat];

    /// Decoder capabilities (metadata support, cancellation, etc.).
    ///
    /// Returns a static reference describing what this decoder supports.
    fn capabilities() -> &'static DecodeCapabilities {
        &DecodeCapabilities::EMPTY
    }

    /// Prefer (or not) a streaming execution strategy that emits decoded rows
    /// incrementally before EOF whenever the input bitstream allows it.
    ///
    /// This hint governs **quality-preserving** execution tradeoffs only — for
    /// example, using a small sliding row window for full-quality chroma
    /// upsampling (such as triangle/fancy 4:2:0 upsampling across adjacent MCU
    /// rows), skipping optional whole-frame post-passes when the format does
    /// not require them, or trading modest CPU/buffer overhead for early row
    /// delivery and bounded working memory.
    ///
    /// Implementations must **never** sacrifice visual quality (such as
    /// switching to lower-quality chroma resampling or approximate IDCTs) in
    /// response to this hint. Inputs whose bitstream inherently requires the
    /// complete file before final rows exist (such as progressive JPEG or
    /// interlaced PNG) continue to decode accurately at full quality.
    ///
    /// Inspect [`IncrementalDecode::streams_before_eof`](crate::decode::IncrementalDecode::streams_before_eof)
    /// after the header is parsed to observe whether a specific input actually
    /// streams rows before EOF.
    ///
    /// # Note
    ///
    /// The default implementation is a no-op: codecs that always stream or
    /// never stream have no choice to make. Use
    /// [`prefers_streaming()`](DecoderConfig::prefers_streaming) to see whether
    /// the codec accepted the preference.
    fn with_prefer_streaming(self, _prefer: bool) -> Self {
        self
    }

    /// The streaming preference set with
    /// [`with_prefer_streaming`](DecoderConfig::with_prefer_streaming), or
    /// `None` if the codec has no such choice.
    fn prefers_streaming(&self) -> Option<bool> {
        None
    }

    /// Static schema describing codec-specific custom decode parameters
    /// accepted by [`parse_custom_params`](Self::parse_custom_params).
    ///
    /// Returns `&[]` by default (decoder accepts no dynamic custom parameters).
    fn custom_param_schema(&self) -> &'static [crate::params::ParamDescriptor] {
        &[]
    }

    /// Validate and parse codec-specific custom decode keys from `map` into an
    /// erased [`CustomCodecParams`] payload.
    ///
    /// The default validates `map` strictly against
    /// [`custom_param_schema`](Self::custom_param_schema) (failing closed on
    /// unknown keys or invalid values) and returns `Ok(None)`.
    fn parse_custom_params(
        &self,
        map: &crate::params::ParamMap,
    ) -> Result<Option<Arc<dyn CustomCodecParams>>, crate::params::ParamParseError> {
        map.validate_against_schema(self.custom_param_schema())?;
        Ok(None)
    }

    /// Apply a codec-specific [`CustomCodecParams`] payload to this decoder
    /// configuration.
    ///
    /// Codecs with custom decode parameters downcast `custom` to their own
    /// params type; the default rejects every payload with
    /// [`CustomParamsError::ForeignType`].
    fn try_with_custom_params(
        self,
        custom: &dyn CustomCodecParams,
    ) -> Result<Self, CustomParamsError> {
        Err(CustomParamsError::ForeignType {
            actual_type: custom.type_name(),
        })
    }

    /// Atomically apply config-level [`DecodeParams`] (`prefer_streaming` and
    /// optional [`CustomCodecParams`]) to this decoder configuration, honoring
    /// [`DecodeParams::conflict_policy`].
    ///
    /// - Under [`ConflictPolicy::Strict`] / [`ConflictPolicy::PreferCustom`],
    ///   propagates [`CustomParamsError`] (including `ForeignType`).
    /// - Under [`ConflictPolicy::PreferStandard`] /
    ///   [`ConflictPolicy::SnapToSupported`], ignores
    ///   [`CustomParamsError::ForeignType`] and falls back to standard decode
    ///   settings.
    fn try_with_params(mut self, params: &DecodeParams) -> Result<Self, DecodeParamsError> {
        if let Some(prefer) = params.prefer_streaming() {
            self = self.with_prefer_streaming(prefer);
        }
        if let Some(custom) = params.custom() {
            match self.clone().try_with_custom_params(custom) {
                Ok(configured) => self = configured,
                Err(CustomParamsError::ForeignType { .. })
                    if matches!(
                        params.conflict_policy(),
                        ConflictPolicy::PreferStandard | ConflictPolicy::SnapToSupported
                    ) => {}
                Err(err) => return Err(DecodeParamsError::Custom(err)),
            }
        }
        Ok(self)
    }

    /// Parse a dynamic [`ParamMap`](crate::params::ParamMap) (standard keys,
    /// `<fmt>.<subkey>` format-namespaced keys, and codec-specific custom keys)
    /// into a validated [`DecodeParams`] for this decoder, honoring
    /// `map.namespace_policy()`.
    fn decode_params_from_map(
        &self,
        map: &crate::params::ParamMap,
    ) -> Result<DecodeParams, crate::params::ParamParseError> {
        let split = crate::params::split_decode_param_map_for_formats(
            map,
            Self::formats(),
            self.custom_param_schema(),
        )?;
        let mut params = split.standard().clone();
        if !split.custom().is_empty()
            && let Some(custom) = self.parse_custom_params(split.custom())?
        {
            params = params.with_custom_arc(custom);
        }
        Ok(params)
    }

    /// Predict peak memory, wall time, and CPU-core scaling for decoding an
    /// image with the given [`ImageCharacteristics`] on the `compute`
    /// environment.
    ///
    /// The default is [`ResourceEstimate::unknown`] — every field `None`,
    /// i.e. "this codec does not model its resource use." Codecs with a
    /// calibrated decode `heuristics` model override this (a quick option is
    /// [`ResourceEstimate::conservative`]`(image).at_cores(compute.cores())`).
    fn estimate_decode_resources(
        &self,
        image: &ImageCharacteristics,
        compute: &ComputeEnvironment,
    ) -> ResourceEstimate {
        let _ = (image, compute);
        ResourceEstimate::unknown()
    }

    /// Create a per-operation job, consuming the config.
    ///
    /// The job owns the config and all configuration set on it.
    /// The lifetime parameter is the data lifetime, inferred from usage.
    fn job<'a>(self) -> Self::Job<'a>;

    /// One-shot convenience: decode `data` to owned pixels in the decoder's
    /// native pixel format, with default job settings.
    ///
    /// Equivalent to `self.job().decoder(Cow::Borrowed(data), &[])?.decode()`.
    /// For limits, cancellation, decode hints, or pixel-format preferences, go
    /// through [`job()`](DecoderConfig::job).
    ///
    /// ```rust,ignore
    /// let image = zenjpeg::JpegDecoderConfig::new().decode(&bytes)?;
    /// ```
    fn decode(self, data: &[u8]) -> Result<DecodeOutput, Self::Error>
    where
        Self: Sized,
    {
        self.job().decoder(Cow::Borrowed(data), &[])?.decode()
    }

    /// One-shot convenience: probe image metadata (header parse only, cheap)
    /// with default job settings.
    ///
    /// Equivalent to `self.clone().job().probe(data)`. For limits or
    /// cancellation context, go through [`job()`](DecoderConfig::job).
    ///
    /// ```rust,ignore
    /// let info = zenjpeg::JpegDecoderConfig::new().probe(&bytes)?;
    /// println!("{}x{}", info.width, info.height);
    /// ```
    fn probe(&self, data: &[u8]) -> Result<ImageInfo, Self::Error>
    where
        Self: Sized,
    {
        self.clone().job().probe(data)
    }
}

// ===========================================================================
// Decode job
// ===========================================================================

/// Per-operation decode job.
///
/// Created by [`DecoderConfig::job()`]. Holds limits, cancellation, and
/// decode hints. Probing lives here because it needs the limits/stop context.
///
/// # Decode hints
///
/// Hints let the caller request spatial transforms (crop, scale, orientation)
/// that the decoder may apply during decode. The decoder is free to ignore
/// any hint. Call [`output_info()`](DecodeJob::output_info) after setting
/// hints to learn what the decoder will actually produce.
pub trait DecodeJob<'a>: Sized {
    /// The codec-specific error type.
    type Error: core::error::Error + Send + Sync + 'static;

    /// Single-image decoder type.
    type Dec: Decode<Error = Self::Error>;

    /// Streaming decoder type.
    ///
    /// Implements [`StreamingDecode`] for batch/scanline-level decode.
    /// Set to [`Unsupported<Self::Error>`](super::Unsupported) if the codec does
    /// not support streaming decode.
    type StreamDec: StreamingDecode<Error = Self::Error> + Send;

    /// Full-frame animation decoder type.
    ///
    /// Must be `'static` and `Send` — frame decoders own their data (typically by
    /// copying the input slice at construction time). This lets callers
    /// drop the input buffer while still iterating frames, and use decoders
    /// across thread boundaries (e.g., in pipeline `Source` implementations).
    type AnimationFrameDec: AnimationFrameDecoder<Error = Self::Error> + Send + 'static;

    /// Retain progress, cancellation, phase planning and sharing for this job.
    /// Codecs must not erase this to a cancellation-only token.
    fn with_pulse(self, pulse: how_far::SharedPulse) -> Self;

    /// Override resource limits for this operation.
    fn with_limits(self, limits: ResourceLimits) -> Self;

    /// Apply every specified policy field, or reject without changing this job.
    ///
    /// The default accepts only [`DecodePolicy::none()`](crate::DecodePolicy::none)
    /// as a no-op. Codecs override this single primitive once they can enforce
    /// the requested fields; type-erased jobs delegate to the same primitive.
    /// Acceptance does not guarantee that content-dependent processing succeeds.
    fn try_set_policy(
        &mut self,
        policy: crate::DecodePolicy,
    ) -> Result<(), crate::UnsupportedOperation> {
        if policy != crate::DecodePolicy::none() {
            return Err(crate::UnsupportedOperation::DecodePolicy);
        }
        Ok(())
    }

    /// Builder form of [`try_set_policy`](Self::try_set_policy).
    ///
    /// A rejection consumes this builder. Use the mutable setter to retain it.
    fn try_with_policy(
        mut self,
        policy: crate::DecodePolicy,
    ) -> Result<Self, crate::UnsupportedOperation> {
        self.try_set_policy(policy)?;
        Ok(self)
    }

    // --- Probing (needs limits + stop context) ---

    /// Probe image metadata cheaply (header parse only).
    ///
    /// O(header), not O(pixels). Parses container headers to extract
    /// dimensions, format, and basic metadata. May not return frame
    /// counts or data requiring a full parse.
    fn probe(&self, data: &[u8]) -> Result<ImageInfo, Self::Error>;

    /// Probe image metadata with a full parse.
    ///
    /// May be expensive (e.g., parsing all GIF frames to count them).
    /// Returns complete metadata including frame counts.
    ///
    /// Default: delegates to [`probe()`](DecodeJob::probe).
    fn probe_full(&self, data: &[u8]) -> Result<ImageInfo, Self::Error> {
        self.probe(data)
    }

    /// Map every structural part of `data` without decoding pixels.
    ///
    /// The returned [`Inventory`](crate::inventory::Inventory) attributes every
    /// byte of the input to a part — segment, chunk, box, item extent, block,
    /// trailer or gap — and says what this decoder does with it
    /// ([`Disposition`](crate::inventory::Disposition)). Bytes the decoder never
    /// reads are listed, not skipped, so the inventory can be used to audit a
    /// file for metadata that would slip through a pipeline.
    ///
    /// Malformed or truncated input still yields an inventory: record what was
    /// understood and mark the rest
    /// [`Malformed`](crate::inventory::Disposition::Malformed). Reserve errors
    /// for cancellation and resource limits. The result must pass
    /// [`Inventory::validate`](crate::inventory::Inventory::validate).
    ///
    /// Default: an [`UnsupportedOperation::Inventory`](crate::UnsupportedOperation::Inventory)
    /// error. Codecs gate the walker behind a default-off `inventory` feature;
    /// this method stays callable when that feature is disabled. A codec that
    /// enables it also sets
    /// [`DecodeCapabilities::with_inventory`](crate::decode::DecodeCapabilities::with_inventory).
    /// The shared error envelope lets this default work without changing the
    /// published bounds on [`Self::Error`]. Implementations preserve native
    /// errors as its detail and retain location traces.
    fn inventory(
        &self,
        data: &[u8],
    ) -> Result<crate::inventory::Inventory, crate::At<crate::CodecError>> {
        let _ = data;
        Err(crate::inventory::unsupported())
    }

    // --- Decode hints (optional, decoder may ignore) ---

    /// Hint: crop to this region in source coordinates.
    ///
    /// The decoder may adjust for block alignment (JPEG MCU boundaries).
    fn with_crop_hint(self, _crop: zenpixels::PixelRect) -> Self {
        self
    }

    /// Set orientation handling strategy.
    ///
    /// See [`OrientationHint`] for the available strategies.
    /// Default: [`OrientationHint::Preserve`].
    fn with_orientation(self, _hint: OrientationHint) -> Self {
        self
    }

    /// Hint: start decoding from a specific frame (0-based).
    ///
    /// For animation formats, the decoder seeks to the nearest keyframe
    /// at or before `index` and composites forward to produce the
    /// requested frame as the first yielded result.
    ///
    /// Only meaningful before [`animation_frame_decoder()`](DecodeJob::animation_frame_decoder).
    fn with_start_frame_index(self, _index: u32) -> Self {
        self
    }

    /// Opt in to supplementary gain map extraction.
    ///
    /// When true, codecs that support gain maps (AVIF tmap, JXL jhgm,
    /// JPEG UltraHDR) extract and attach gain map data to decode output
    /// extras. Typically set after probing reveals a gain map is present.
    ///
    /// This is the 2-way toggle; `with_extract_gain_map(true)` is equivalent to
    /// [`with_gain_map_render`](Self::with_gain_map_render) with
    /// [`GainMapRender::Components`](crate::decode::GainMapRender::Components). Prefer
    /// `with_gain_map_render` when you also want the HDR-reconstruction intent.
    fn with_extract_gain_map(self, _extract: bool) -> Self {
        self
    }

    /// Select how a gain-map (HDR) image is rendered — the caller's intent for what
    /// `decode()` produces (SDR base, surfaced components, or reconstructed HDR).
    ///
    /// Default is a no-op (the codec's own default, normally
    /// [`GainMapRender::BaseOnly`](crate::decode::GainMapRender)). Codecs that
    /// support gain maps override this; check the codec's
    /// [`DecodeCapabilities`](crate::decode::DecodeCapabilities) —
    /// [`gain_map`](crate::decode::DecodeCapabilities::gain_map) for
    /// `Components`/extraction, and
    /// [`reconstructs_hdr`](crate::decode::DecodeCapabilities::reconstructs_hdr) for
    /// [`ReconstructHdr`](crate::decode::GainMapRender::ReconstructHdr). zencodec
    /// carries no HDR math: a codec that can't reconstruct surfaces `Components` (or
    /// errors), and the apply happens one layer up (`ultrahdr-core`).
    fn with_gain_map_render(self, _render: crate::GainMapRender) -> Self {
        self
    }

    /// Access codec-specific extensions for this job.
    ///
    /// Returns a reference to a `'static` extension type stored inside
    /// the job. Callers downcast via `Any::downcast_ref` to the codec's
    /// extension type. Returns `None` if the codec has no extensions.
    fn extensions(&self) -> Option<&dyn core::any::Any> {
        None
    }

    /// Mutable access to codec-specific extensions.
    fn extensions_mut(&mut self) -> Option<&mut dyn core::any::Any> {
        None
    }

    // --- Output prediction ---

    /// Predict what the decoder will produce given current hints.
    ///
    /// Returns dimensions, pixel format, and which hints were honored.
    /// Call after setting hints, before creating a decoder. This method receives
    /// no output preferences: `native_format` is not proof of the format selected
    /// by a subsequent negotiated decode. Do not use it to reject a requested
    /// format that differs from the native default.
    fn output_info(&self, data: &[u8]) -> Result<OutputInfo, Self::Error>;

    // --- Executor creation ---
    //
    // All executors bind `data` here so the DecodeJob is the single
    // place where input is provided. This keeps Decode/StreamingDecode/
    // AnimationFrameDecoder free of data parameters, and prepares for future
    // IO-read sources (the job can bind a reader instead of a slice).
    //
    // Consistent parameter order: data, [sink], preferred.

    /// Create a one-shot decoder bound to `data`.
    ///
    /// The decoder stores the [`Cow`] and borrows from it via [`core::ops::Deref`].
    /// Pass `Cow::Borrowed(&slice)` for zero-copy slice access, or
    /// `Cow::Owned(vec)` to donate a buffer (avoids a copy in codecs
    /// that need owned data internally).
    ///
    /// `preferred` is a ranked list of desired output formats. The decoder
    /// picks the first it can produce without lossy conversion. Pass `&[]`
    /// for the decoder's native format.
    fn decoder(
        self,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<Self::Dec, Self::Error>;

    /// Convert a [`SinkError`](crate::decode::SinkError) from the default
    /// [`push_decoder`](Self::push_decoder) bridge into this codec's error type.
    fn wrap_sink_error(err: crate::sink::SinkError) -> Self::Error;

    /// Decode directly into a caller-owned sink (push model).
    ///
    /// Calls [`begin()`](crate::DecodeRowSink::begin) once, then pushes
    /// strips via [`provide_next_buffer()`](crate::DecodeRowSink::provide_next_buffer),
    /// then calls [`finish()`](crate::DecodeRowSink::finish).
    /// Returns [`OutputInfo`] describing what was produced.
    ///
    /// `preferred` is a ranked list of desired output formats.
    ///
    /// Codecs with native row/strip streaming override this to write decoded rows
    /// directly into the sink. The default delegates to
    /// [`helpers::copy_decode_to_sink`](crate::helpers::copy_decode_to_sink).
    fn push_decoder(
        self,
        data: Cow<'a, [u8]>,
        sink: &mut dyn crate::DecodeRowSink,
        preferred: &[PixelFormat],
    ) -> Result<OutputInfo, Self::Error> {
        crate::helpers::copy_decode_to_sink(self, data, sink, preferred, Self::wrap_sink_error)
    }

    /// Create a streaming decoder that yields scanline batches.
    ///
    /// Returns an error if the codec does not support streaming decode.
    ///
    /// `preferred` is a ranked list of desired output formats.
    ///
    /// See [`StreamingDecode`] for the batch pull API.
    fn streaming_decoder(
        self,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<Self::StreamDec, Self::Error>;

    /// Create a full-frame animation decoder.
    ///
    /// The decoder composites internally and yields full-canvas frames.
    /// The decoder calls [`Cow::into_owned()`] to take ownership of the
    /// data (required because `AnimationFrameDec: 'static`). When the caller
    /// passes `Cow::Owned(vec)`, this is a free move with no copy.
    ///
    /// `preferred` is a ranked list of desired output formats.
    fn animation_frame_decoder(
        self,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<Self::AnimationFrameDec, Self::Error>;

    // --- Type-erased convenience methods ---

    /// Create a type-erased one-shot decoder.
    ///
    /// Returns a boxed closure that decodes to owned pixels. All hints
    /// and preferences are bound before this call.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// let decode = config.job()
    ///     .with_crop_hint(zenpixels::PixelRect::new(0, 0, 800, 600))
    ///     .dyn_decoder(data, &[PixelFormat::RGB8_SRGB])?;
    ///
    /// let output: DecodeOutput = decode.decode()?;
    /// ```
    fn dyn_decoder(
        self,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<Box<dyn DynDecoder + 'a>, BoxedError>
    where
        Self: 'a,
    {
        let dec = self
            .decoder(data, preferred)
            .map_err(|e| Box::new(e) as BoxedError)?;
        Ok(Box::new(DecoderShim(dec)))
    }

    /// Create a type-erased full-frame animation decoder.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// let mut dec = config.job()
    ///     .dyn_animation_frame_decoder(data, &[])?;
    ///
    /// while let Some(frame) = dec.render_next_frame_owned(None)? {
    ///     // process frame
    /// }
    /// ```
    fn dyn_animation_frame_decoder(
        self,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<Box<dyn DynAnimationFrameDecoder>, BoxedError>
    where
        Self: 'a,
        Self::AnimationFrameDec: Send,
    {
        let dec = self
            .animation_frame_decoder(data, preferred)
            .map_err(|e| Box::new(e) as BoxedError)?;
        Ok(Box::new(AnimationFrameDecoderShim(dec)))
    }

    /// Create a type-erased streaming decoder.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// let mut dec = config.job()
    ///     .dyn_streaming_decoder(data, &[])?;
    ///
    /// while let Some((y, strip)) = dec.next_batch()? {
    ///     // process strip
    /// }
    /// ```
    fn dyn_streaming_decoder(
        self,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<Box<dyn DynStreamingDecoder + 'a>, BoxedError>
    where
        Self: 'a,
        Self::StreamDec: Send,
    {
        let dec = self
            .streaming_decoder(data, preferred)
            .map_err(|e| Box::new(e) as BoxedError)?;
        Ok(Box::new(StreamingDecoderShim(dec)))
    }

    /// Create a type-erased incremental (Sans-I/O) decoder.
    ///
    /// Codecs that support incremental decoding override this method.
    /// Default implementation returns [`UnsupportedOperation::IncrementalDecode`](crate::UnsupportedOperation::IncrementalDecode).
    ///
    /// The returned decoder is built with
    /// [`erase_incremental`](crate::decode::erase_incremental), so the
    /// termination rules hold whatever the codec does. Drivers for files,
    /// streams and async sources are in `zencodec-io`; this loop is the
    /// whole protocol, over bytes already in memory:
    ///
    /// ```
    /// use zencodec::decode::{BoxedError, DecodeJob, DecodeRowSink, Event, Input, InputRequest};
    ///
    /// fn decode_in_memory<'a, J: DecodeJob<'a>>(
    ///     job: J,
    ///     data: &[u8],
    ///     sink: &mut dyn DecodeRowSink,
    /// ) -> Result<(), BoxedError> {
    ///     let mut dec = job.dyn_incremental_decoder(&[])?;
    ///     let total = data.len() as u64;
    ///     let mut at = 0usize;
    ///     loop {
    ///         let input = Input::new(at as u64, &data[at..]).with_total_len(total);
    ///         let p = dec.step(input, sink, None)?;
    ///         at += p.consumed;
    ///         match p.event {
    ///             // Satisfy any one request; the length is always known here.
    ///             Event::Need => match dec.requested()[0] {
    ///                 InputRequest::AtLeast { offset, .. } => at = offset as usize,
    ///                 InputRequest::Range(r) => at = r.offset as usize,
    ///                 _ => {}
    ///             },
    ///             Event::Done(_) => return Ok(()),
    ///             _ => {} // rows, metadata, or an event added later
    ///         }
    ///         at = at.min(data.len());
    ///     }
    /// }
    /// ```
    fn dyn_incremental_decoder(
        self,
        preferred: &[PixelFormat],
    ) -> Result<Box<super::incremental::DynIncrementalDecoder>, BoxedError> {
        let _ = preferred;
        Err(Box::new(
            crate::capabilities::UnsupportedOperation::IncrementalDecode,
        ))
    }

    /// Start a decoder that must suspend before interpretation-dependent work.
    ///
    /// The default refuses; ordinary incremental support does not establish this
    /// contract. Implementations preserve this job's configuration and return an
    /// [`erase_controlled`](crate::decode::erase_controlled) session. `storage`
    /// admits participating owned buffers; it is not a native-workspace bound.
    /// Preferred descriptors remain preferences. A required output is checked
    /// before adoption by [`DecodeOptions`](crate::operation::DecodeOptions).
    fn dyn_controlled_decoder(
        self,
        preferred: &[PixelFormat],
        storage: crate::storage::StorageBudget,
    ) -> Result<Box<super::control::DynControlledDecoder>, BoxedError> {
        let _ = (preferred, storage);
        Err(Box::new(super::control::ControlError::NotControlled))
    }

    /// Decode from a random-access source into a caller-owned sink (pull
    /// model).
    ///
    /// The codec reads exactly the byte ranges it needs from `source`, in
    /// straight-line code, and writes rows into `sink` exactly as
    /// [`push_decoder`](DecodeJob::push_decoder) does. Crop and region
    /// intent stay bound on the job; the sink's coordinate space is the
    /// output image. Codecs whose core reads a seekable input natively
    /// (directory and tile formats) override this and set
    /// [`DecodeCapabilities::with_seekable`](crate::decode::DecodeCapabilities::with_seekable);
    /// drivers with a sequential or async source manufacture one with the
    /// adapters in `zencodec-io`.
    ///
    /// Default implementation returns [`UnsupportedOperation::SeekableDecode`](crate::UnsupportedOperation::SeekableDecode).
    fn push_decoder_from_source(
        self,
        source: &mut dyn crate::source::DynReadAt,
        sink: &mut dyn crate::DecodeRowSink,
        preferred: &[PixelFormat],
    ) -> Result<OutputInfo, BoxedError> {
        let _ = (source, sink, preferred);
        Err(Box::new(
            crate::capabilities::UnsupportedOperation::SeekableDecode,
        ))
    }
}
