//! Object-safe layered decode traits — zero-generics codec-agnostic dispatch.
//!
//! Mirrors the generic decode hierarchy with dyn-safe traits:
//!
//!   DynDecoderConfig → DynDecodeJob → DynDecoder / DynAnimationFrameDecoder / DynStreamingDecoder
//!
//! Each layer is a separate trait with blanket impls via private shim structs.
//! Every method from the generic traits is exposed.

use alloc::borrow::Cow;
use alloc::boxed::Box;
use core::any::Any;

use crate::estimate::{ComputeEnvironment, ImageCharacteristics, ResourceEstimate};
use crate::format::ImageFormat;
use crate::orientation::OrientationHint;
use crate::output::OwnedAnimationFrame;
use crate::{DecodeCapabilities, DecodeOutput, ImageInfo, OutputInfo, ResourceLimits};

use zenpixels::{PixelFormat, PixelView};

use super::BoxedError;
use super::decoder::{AnimationFrameDecoder, Decode, StreamingDecode};
use super::decoding::{DecodeJob, DecoderConfig};

// ===========================================================================
// DynDecoder
// ===========================================================================

/// Object-safe one-shot decoder.
///
/// Wraps [`Decode`] for dyn dispatch. Produced by
/// [`DynDecodeJob::into_decoder`].
pub trait DynDecoder {
    /// Optional early output facts from the retained configured decoder.
    /// See [`Decode::prepare_output`]; `None` preserves ordinary execution.
    fn prepare_output(&mut self) -> Result<Option<zenpixels::PixelFormat>, BoxedError> {
        Ok(None)
    }

    /// Decode to owned pixels (consumes self).
    fn decode(self: Box<Self>) -> Result<DecodeOutput, BoxedError>;
}

impl core::fmt::Debug for dyn DynDecoder + '_ {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DynDecoder").finish_non_exhaustive()
    }
}

pub(super) struct DecoderShim<D>(pub(super) D);

impl<D: Decode> DynDecoder for DecoderShim<D> {
    fn prepare_output(&mut self) -> Result<Option<zenpixels::PixelFormat>, BoxedError> {
        self.0
            .prepare_output()
            .map_err(|e| Box::new(e) as BoxedError)
    }

    fn decode(self: Box<Self>) -> Result<DecodeOutput, BoxedError> {
        self.0.decode().map_err(|e| Box::new(e) as BoxedError)
    }
}

// ===========================================================================
// DynAnimationFrameDecoder
// ===========================================================================

/// Object-safe full-frame animation decoder.
///
/// Wraps [`AnimationFrameDecoder`] for dyn dispatch. Produced by
/// [`DynDecodeJob::into_animation_frame_decoder`].
///
/// # Downcasting
///
/// Use [`as_any()`](DynAnimationFrameDecoder::as_any) to downcast back to the
/// concrete codec type for format-specific animation controls.
pub trait DynAnimationFrameDecoder: Send {
    /// Downcast to the concrete frame decoder type.
    fn as_any(&self) -> &dyn Any;

    /// Downcast to the concrete frame decoder type (mutable).
    fn as_any_mut(&mut self) -> &mut dyn Any;

    /// Consume and downcast to the concrete frame decoder type.
    fn into_any(self: Box<Self>) -> Box<dyn Any>;

    /// Image metadata, available after construction.
    fn info(&self) -> &ImageInfo;

    /// Number of frames, if known without decoding.
    fn frame_count(&self) -> Option<u32>;

    /// Animation loop count from the container.
    fn loop_count(&self) -> Option<u32>;

    /// Borrow the next frame directly from the decoder's canvas.
    fn render_next_frame(
        &mut self,
        pulse: Option<&dyn crate::Pulse>,
    ) -> Result<Option<crate::decode::AnimationFrame<'_>>, BoxedError>;

    /// Render the next frame as an owned copy.
    fn render_next_frame_owned(
        &mut self,
        pulse: Option<&dyn crate::Pulse>,
    ) -> Result<Option<OwnedAnimationFrame>, BoxedError>;

    /// Render the next frame directly into a caller-owned sink.
    fn render_next_frame_to_sink(
        &mut self,
        pulse: Option<&dyn crate::Pulse>,
        sink: &mut dyn crate::DecodeRowSink,
    ) -> Result<Option<OutputInfo>, BoxedError>;
}

impl core::fmt::Debug for dyn DynAnimationFrameDecoder + '_ {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DynAnimationFrameDecoder")
            .finish_non_exhaustive()
    }
}

pub(super) struct AnimationFrameDecoderShim<F>(pub(super) F);

impl<F: AnimationFrameDecoder + Send + 'static> DynAnimationFrameDecoder
    for AnimationFrameDecoderShim<F>
{
    fn as_any(&self) -> &dyn Any {
        &self.0
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        &mut self.0
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        Box::new(self.0)
    }

    fn info(&self) -> &ImageInfo {
        self.0.info()
    }

    fn frame_count(&self) -> Option<u32> {
        self.0.frame_count()
    }

    fn loop_count(&self) -> Option<u32> {
        self.0.loop_count()
    }

    fn render_next_frame(
        &mut self,
        pulse: Option<&dyn crate::Pulse>,
    ) -> Result<Option<crate::decode::AnimationFrame<'_>>, BoxedError> {
        self.0
            .render_next_frame(pulse)
            .map_err(|e| Box::new(e) as BoxedError)
    }

    fn render_next_frame_owned(
        &mut self,
        pulse: Option<&dyn crate::Pulse>,
    ) -> Result<Option<OwnedAnimationFrame>, BoxedError> {
        self.0
            .render_next_frame_owned(pulse)
            .map_err(|e| Box::new(e) as BoxedError)
    }

    fn render_next_frame_to_sink(
        &mut self,
        pulse: Option<&dyn crate::Pulse>,
        sink: &mut dyn crate::DecodeRowSink,
    ) -> Result<Option<OutputInfo>, BoxedError> {
        self.0
            .render_next_frame_to_sink(pulse, sink)
            .map_err(|e| Box::new(e) as BoxedError)
    }
}

// ===========================================================================
// DynStreamingDecoder
// ===========================================================================

/// Object-safe streaming scanline-batch decoder.
///
/// Wraps [`StreamingDecode`] for dyn dispatch. Produced by
/// [`DynDecodeJob::into_streaming_decoder`].
pub trait DynStreamingDecoder: Send {
    /// Pull the next batch of scanlines.
    fn next_batch(&mut self) -> Result<Option<(u32, PixelView<'_>)>, BoxedError>;

    /// Lend a native packed or planar strip; see [`StreamingDecode::next_strip`].
    fn next_strip(&mut self) -> Result<Option<zenpixels::StripEntry<'_>>, BoxedError> {
        self.next_batch().map(|batch| {
            batch.map(|(start_y, pixels)| zenpixels::StripEntry {
                start_y,
                strip: zenpixels::Strip::Packed(
                    pixels.bands().next().expect("contiguous PixelView"),
                ),
            })
        })
    }

    /// Image metadata, available after construction.
    fn info(&self) -> &ImageInfo;
}

impl core::fmt::Debug for dyn DynStreamingDecoder + '_ {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DynStreamingDecoder")
            .finish_non_exhaustive()
    }
}

pub(super) struct StreamingDecoderShim<S>(pub(super) S);

impl<S: StreamingDecode + Send> DynStreamingDecoder for StreamingDecoderShim<S> {
    fn next_batch(&mut self) -> Result<Option<(u32, PixelView<'_>)>, BoxedError> {
        self.0.next_batch().map_err(|e| Box::new(e) as BoxedError)
    }

    fn next_strip(&mut self) -> Result<Option<zenpixels::StripEntry<'_>>, BoxedError> {
        self.0.next_strip().map_err(|e| Box::new(e) as BoxedError)
    }

    fn info(&self) -> &ImageInfo {
        self.0.info()
    }
}

// ===========================================================================
// DynDecodeJob
// ===========================================================================

/// Object-safe decode job.
///
/// Wraps [`DecodeJob`] for dyn dispatch. Produced by
/// [`DynDecoderConfig::dyn_job`]. Use the `set_*` methods to configure,
/// then call one of the `into_*` methods to create a decoder.
pub trait DynDecodeJob<'a> {
    /// Retain all operation control capabilities through type erasure.
    fn set_pulse(&mut self, pulse: how_far::SharedPulse);

    /// Override resource limits.
    fn set_limits(&mut self, limits: ResourceLimits);

    /// Apply a required policy or return a recoverable rejection.
    ///
    /// Manual implementations default to accepting only the empty policy;
    /// generated shims delegate to the concrete job's `try_set_policy`.
    /// A rejection must leave the job unchanged.
    fn try_set_policy(&mut self, policy: crate::DecodePolicy) -> Result<(), BoxedError> {
        if policy != crate::DecodePolicy::none() {
            return Err(Box::new(crate::UnsupportedOperation::DecodePolicy));
        }
        Ok(())
    }

    /// Probe image metadata without decoding pixels (header parse).
    fn probe(&self, data: &[u8]) -> Result<ImageInfo, BoxedError>;

    /// Probe image metadata with a full parse.
    fn probe_full(&self, data: &[u8]) -> Result<ImageInfo, BoxedError>;

    /// Map every structural part of `data`; see
    /// [`DecodeJob::inventory`](crate::decode::DecodeJob::inventory).
    ///
    /// Default: an unsupported-inventory error with a recoverable shared envelope.
    fn inventory(&self, data: &[u8]) -> Result<crate::inventory::Inventory, BoxedError> {
        let _ = data;
        Err(Box::new(crate::inventory::unsupported()))
    }

    /// Hint: crop to this region in source coordinates.
    fn set_crop_hint(&mut self, crop: zenpixels::PixelRect);

    /// Set orientation handling strategy.
    fn set_orientation(&mut self, hint: OrientationHint);

    /// Hint: start decoding from a specific frame (0-based).
    fn set_start_frame_index(&mut self, index: u32);

    /// Opt in to supplementary gain map extraction.
    fn set_extract_gain_map(&mut self, _extract: bool) {}

    /// Select how a gain-map (HDR) image is rendered. See
    /// [`DecodeJob::with_gain_map_render`](crate::decode::DecodeJob::with_gain_map_render).
    fn set_gain_map_render(&mut self, _render: crate::GainMapRender) {}

    /// Access codec-specific extensions for this job.
    ///
    /// Returns a reference to a `'static` extension type stored inside the
    /// concrete job. Downcast to the codec's extension type to access
    /// codec-specific configuration or alternate decode paths.
    fn extensions(&self) -> Option<&dyn Any>;

    /// Mutable access to codec-specific extensions.
    fn extensions_mut(&mut self) -> Option<&mut dyn Any>;

    /// Predict native output given current hints, without format preferences.
    /// This is not admission evidence for a subsequent negotiated decode.
    fn output_info(&self, data: &[u8]) -> Result<OutputInfo, BoxedError>;

    /// Create a one-shot decoder bound to `data` (consumes this job).
    fn into_decoder(
        self: Box<Self>,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<Box<dyn DynDecoder + 'a>, BoxedError>;

    /// Decode into a caller-owned sink (consumes this job).
    fn push_decode(
        self: Box<Self>,
        data: Cow<'a, [u8]>,
        sink: &mut dyn crate::DecodeRowSink,
        preferred: &[PixelFormat],
    ) -> Result<OutputInfo, BoxedError>;

    /// Create a streaming decoder (consumes this job).
    fn into_streaming_decoder(
        self: Box<Self>,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<Box<dyn DynStreamingDecoder + 'a>, BoxedError>;

    /// Create a full-frame animation decoder (consumes this job).
    ///
    /// The returned decoder is `'static` — it owns all its data.
    /// Pass `Cow::Owned(vec)` to avoid a copy.
    fn into_animation_frame_decoder(
        self: Box<Self>,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<Box<dyn DynAnimationFrameDecoder>, BoxedError>;

    /// Create an incremental Sans-I/O decoder (consumes this job).
    fn into_incremental_decoder(
        self: Box<Self>,
        preferred: &[PixelFormat],
    ) -> Result<Box<super::incremental::DynIncrementalDecoder>, BoxedError> {
        let _ = preferred;
        Err(Box::new(
            crate::capabilities::UnsupportedOperation::IncrementalDecode,
        ))
    }

    /// Start a controlled session with this job's bound configuration.
    /// Default refusal prevents an ordinary incremental implementation from
    /// being used as evidence of mandatory interpretation suspension.
    fn into_controlled_decoder(
        self: Box<Self>,
        preferred: &[PixelFormat],
        storage: crate::storage::StorageBudget,
    ) -> Result<Box<super::control::DynControlledDecoder>, BoxedError> {
        let _ = (preferred, storage);
        Err(Box::new(super::control::ControlError::NotControlled))
    }

    /// Decode from a random-access source into `sink` (consumes this job).
    fn push_decoder_from_source(
        self: Box<Self>,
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

struct DecodeJobShim<J>(Option<J>);

impl<J> DecodeJobShim<J> {
    fn take(&mut self) -> Result<J, BoxedError> {
        self.0
            .take()
            .ok_or_else(|| "DecodeJobShim: job already consumed (double take)".into())
    }

    fn as_ref(&self) -> Result<&J, BoxedError> {
        self.0
            .as_ref()
            .ok_or_else(|| "DecodeJobShim: job already consumed (double take)".into())
    }

    /// Apply `f` to the inner job if it has not been consumed.
    ///
    /// `DynDecodeJob` setters return `()` for ergonomics and backwards
    /// compatibility, so a setter call after the inner job has been
    /// consumed by an `into_*` method has no return path. We
    /// `debug_assert!` here so the misuse fires in tests and dev builds;
    /// in release the call still silently no-ops, but any subsequent
    /// `into_*` call will return the "job already consumed" error so the
    /// problem surfaces at the next observable boundary.
    fn try_apply<F: FnOnce(J) -> J>(&mut self, f: F) {
        match self.0.take() {
            Some(job) => self.0 = Some(f(job)),
            None => {
                debug_assert!(
                    false,
                    "DynDecodeJob setter called after the inner job was consumed by an into_* method; the call has no effect"
                );
            }
        }
    }
}

impl<'a, J> DynDecodeJob<'a> for DecodeJobShim<J>
where
    J: DecodeJob<'a> + 'a,
    J::StreamDec: Send,
    J::AnimationFrameDec: Send,
{
    fn set_pulse(&mut self, pulse: how_far::SharedPulse) {
        self.try_apply(|job| job.with_pulse(pulse));
    }

    fn set_limits(&mut self, limits: ResourceLimits) {
        self.try_apply(|job| job.with_limits(limits));
    }

    fn try_set_policy(&mut self, policy: crate::DecodePolicy) -> Result<(), BoxedError> {
        let Some(job) = self.0.as_mut() else {
            return Err("DecodeJobShim: job already consumed (double take)".into());
        };
        job.try_set_policy(policy)
            .map_err(|error| Box::new(error) as BoxedError)
    }

    fn probe(&self, data: &[u8]) -> Result<ImageInfo, BoxedError> {
        self.as_ref()?
            .probe(data)
            .map_err(|e| Box::new(e) as BoxedError)
    }

    fn probe_full(&self, data: &[u8]) -> Result<ImageInfo, BoxedError> {
        self.as_ref()?
            .probe_full(data)
            .map_err(|e| Box::new(e) as BoxedError)
    }

    fn inventory(&self, data: &[u8]) -> Result<crate::inventory::Inventory, BoxedError> {
        self.as_ref()?
            .inventory(data)
            .map_err(|e| Box::new(e) as BoxedError)
    }

    fn set_crop_hint(&mut self, crop: zenpixels::PixelRect) {
        self.try_apply(|job| job.with_crop_hint(crop));
    }

    fn set_orientation(&mut self, hint: OrientationHint) {
        self.try_apply(|job| job.with_orientation(hint));
    }

    fn set_start_frame_index(&mut self, index: u32) {
        self.try_apply(|job| job.with_start_frame_index(index));
    }

    fn set_extract_gain_map(&mut self, extract: bool) {
        self.try_apply(|job| job.with_extract_gain_map(extract));
    }

    fn set_gain_map_render(&mut self, render: crate::GainMapRender) {
        self.try_apply(|job| job.with_gain_map_render(render));
    }

    fn extensions(&self) -> Option<&dyn Any> {
        self.0.as_ref().and_then(|j| j.extensions())
    }

    fn extensions_mut(&mut self) -> Option<&mut dyn Any> {
        self.0.as_mut().and_then(|j| j.extensions_mut())
    }

    fn output_info(&self, data: &[u8]) -> Result<OutputInfo, BoxedError> {
        self.as_ref()?
            .output_info(data)
            .map_err(|e| Box::new(e) as BoxedError)
    }

    fn into_decoder(
        mut self: Box<Self>,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<Box<dyn DynDecoder + 'a>, BoxedError> {
        let job = self.take()?;
        let dec = job
            .decoder(data, preferred)
            .map_err(|e| Box::new(e) as BoxedError)?;
        Ok(Box::new(DecoderShim(dec)))
    }

    fn push_decode(
        mut self: Box<Self>,
        data: Cow<'a, [u8]>,
        sink: &mut dyn crate::DecodeRowSink,
        preferred: &[PixelFormat],
    ) -> Result<OutputInfo, BoxedError> {
        let job = self.take()?;
        job.push_decoder(data, sink, preferred)
            .map_err(|e| Box::new(e) as BoxedError)
    }

    fn into_streaming_decoder(
        mut self: Box<Self>,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<Box<dyn DynStreamingDecoder + 'a>, BoxedError> {
        let job = self.take()?;
        let dec = job
            .streaming_decoder(data, preferred)
            .map_err(|e| Box::new(e) as BoxedError)?;
        Ok(Box::new(StreamingDecoderShim(dec)))
    }

    fn into_animation_frame_decoder(
        mut self: Box<Self>,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<Box<dyn DynAnimationFrameDecoder>, BoxedError> {
        let job = self.take()?;
        let dec = job
            .animation_frame_decoder(data, preferred)
            .map_err(|e| Box::new(e) as BoxedError)?;
        Ok(Box::new(AnimationFrameDecoderShim(dec)))
    }

    fn into_incremental_decoder(
        mut self: Box<Self>,
        preferred: &[PixelFormat],
    ) -> Result<Box<super::incremental::DynIncrementalDecoder>, BoxedError> {
        let job = self.take()?;
        job.dyn_incremental_decoder(preferred)
    }

    fn into_controlled_decoder(
        mut self: Box<Self>,
        preferred: &[PixelFormat],
        storage: crate::storage::StorageBudget,
    ) -> Result<Box<super::control::DynControlledDecoder>, BoxedError> {
        self.take()?.dyn_controlled_decoder(preferred, storage)
    }

    fn push_decoder_from_source(
        mut self: Box<Self>,
        source: &mut dyn crate::source::DynReadAt,
        sink: &mut dyn crate::DecodeRowSink,
        preferred: &[PixelFormat],
    ) -> Result<OutputInfo, BoxedError> {
        let job = self.take()?;
        job.push_decoder_from_source(source, sink, preferred)
    }
}

/// Deferred-failure [`DynDecodeJob`] shim returned by
/// [`DynDecoderConfig::dyn_job_with`] when [`DecoderConfig::try_with_params`]
/// fails (for example, when [`CodecSet::decode_job_with`](crate::CodecSet::decode_job_with)
/// detects a format that rejects foreign [`CustomCodecParams`](crate::encode::CustomCodecParams)
/// under [`ConflictPolicy::Strict`](crate::encode::ConflictPolicy::Strict)).
///
/// All setters are no-ops; every fallible execution method deterministically
/// returns `Err(Box::new(self.err.clone()))`.
struct FailedDecodeJobShim {
    err: crate::decode::DecodeParamsError,
}

impl FailedDecodeJobShim {
    fn new(err: crate::decode::DecodeParamsError) -> Self {
        Self { err }
    }

    fn boxed_err(&self) -> BoxedError {
        Box::new(self.err.clone())
    }
}

impl<'a> DynDecodeJob<'a> for FailedDecodeJobShim {
    fn set_pulse(&mut self, _pulse: how_far::SharedPulse) {}

    fn set_limits(&mut self, _limits: ResourceLimits) {}

    fn try_set_policy(&mut self, _policy: crate::DecodePolicy) -> Result<(), BoxedError> {
        Ok(())
    }

    fn probe(&self, _data: &[u8]) -> Result<ImageInfo, BoxedError> {
        Err(self.boxed_err())
    }

    fn probe_full(&self, _data: &[u8]) -> Result<ImageInfo, BoxedError> {
        Err(self.boxed_err())
    }

    fn inventory(&self, _data: &[u8]) -> Result<crate::inventory::Inventory, BoxedError> {
        Err(self.boxed_err())
    }

    fn set_crop_hint(&mut self, _crop: zenpixels::PixelRect) {}

    fn set_orientation(&mut self, _hint: OrientationHint) {}

    fn set_start_frame_index(&mut self, _index: u32) {}

    fn set_extract_gain_map(&mut self, _extract: bool) {}

    fn set_gain_map_render(&mut self, _render: crate::GainMapRender) {}

    fn extensions(&self) -> Option<&dyn Any> {
        None
    }

    fn extensions_mut(&mut self) -> Option<&mut dyn Any> {
        None
    }

    fn output_info(&self, _data: &[u8]) -> Result<OutputInfo, BoxedError> {
        Err(self.boxed_err())
    }

    fn into_decoder(
        self: Box<Self>,
        _data: Cow<'a, [u8]>,
        _preferred: &[PixelFormat],
    ) -> Result<Box<dyn DynDecoder + 'a>, BoxedError> {
        Err(self.boxed_err())
    }

    fn push_decode(
        self: Box<Self>,
        _data: Cow<'a, [u8]>,
        _sink: &mut dyn crate::DecodeRowSink,
        _preferred: &[PixelFormat],
    ) -> Result<OutputInfo, BoxedError> {
        Err(self.boxed_err())
    }

    fn into_streaming_decoder(
        self: Box<Self>,
        _data: Cow<'a, [u8]>,
        _preferred: &[PixelFormat],
    ) -> Result<Box<dyn DynStreamingDecoder + 'a>, BoxedError> {
        Err(self.boxed_err())
    }

    fn into_animation_frame_decoder(
        self: Box<Self>,
        _data: Cow<'a, [u8]>,
        _preferred: &[PixelFormat],
    ) -> Result<Box<dyn DynAnimationFrameDecoder>, BoxedError> {
        Err(self.boxed_err())
    }

    fn into_incremental_decoder(
        self: Box<Self>,
        _preferred: &[PixelFormat],
    ) -> Result<Box<super::incremental::DynIncrementalDecoder>, BoxedError> {
        Err(self.boxed_err())
    }

    fn into_controlled_decoder(
        self: Box<Self>,
        _preferred: &[PixelFormat],
        _storage: crate::storage::StorageBudget,
    ) -> Result<Box<super::control::DynControlledDecoder>, BoxedError> {
        Err(self.boxed_err())
    }

    fn push_decoder_from_source(
        self: Box<Self>,
        _source: &mut dyn crate::source::DynReadAt,
        _sink: &mut dyn crate::DecodeRowSink,
        _preferred: &[PixelFormat],
    ) -> Result<OutputInfo, BoxedError> {
        Err(self.boxed_err())
    }
}

// ===========================================================================
// DynDecoderConfig
// ===========================================================================

/// Object-safe decoder configuration.
///
/// Blanket-implemented for all [`DecoderConfig`] types. Enables fully
/// codec-agnostic decode with no generic parameters.
///
/// ```rust,ignore
/// fn load(config: &dyn DynDecoderConfig, data: &[u8]) -> Result<DecodeOutput, BoxedError> {
///     config.dyn_job().into_decoder(Cow::Borrowed(data), &[])?.decode()
/// }
///
/// let jpeg = JpegDecoderConfig::new();
/// let webp = WebpDecoderConfig::new();
/// let img = load(&jpeg, &jpeg_bytes)?;
/// let img = load(&webp, &webp_bytes)?;
/// ```
pub trait DynDecoderConfig: Send + Sync {
    /// Downcast to the concrete config type.
    ///
    /// ```rust,ignore
    /// let config: &dyn DynDecoderConfig = &JpegDecoderConfig::new();
    /// let jpeg = config.as_any().downcast_ref::<JpegDecoderConfig>().unwrap();
    /// ```
    fn as_any(&self) -> &dyn Any;

    /// The image formats this decoder handles.
    fn formats(&self) -> &'static [ImageFormat];

    /// Pixel formats this decoder can produce natively.
    fn supported_pixel_formats(&self) -> &'static [PixelFormat];

    /// Decoder capabilities (metadata support, cancellation, etc.).
    fn capabilities(&self) -> &'static DecodeCapabilities;

    /// Predict peak memory / time / core-scaling for decoding an image with
    /// the given `image` characteristics on `compute` (forwards to
    /// [`DecoderConfig::estimate_decode_resources`](crate::decode::DecoderConfig::estimate_decode_resources)).
    fn estimate_decode_resources(
        &self,
        image: &ImageCharacteristics,
        compute: &ComputeEnvironment,
    ) -> ResourceEstimate {
        // Default mirrors `DecoderConfig::estimate_decode_resources` —
        // `unknown()` (every field `None`). The blanket impl over
        // `DecoderConfig` overrides this; the default keeps adding this method
        // semver-additive for any direct implementor of the dyn trait.
        let _ = (image, compute);
        ResourceEstimate::unknown()
    }

    /// Create a dyn-dispatched decode job.
    fn dyn_job(&self) -> Box<dyn DynDecodeJob<'_> + '_>;

    /// Create a dyn-dispatched decode job with per-request
    /// [`DecodeParams`](crate::decode::DecodeParams) applied.
    ///
    /// Blanket implementations over [`DecoderConfig`] apply config-level
    /// overrides (`prefer_streaming` and optional
    /// [`CustomCodecParams`](crate::encode::CustomCodecParams)) via
    /// [`DecoderConfig::try_with_params`] on a cloned config before creating
    /// the job, then stamp job-level hints (`orientation`, `crop_hint`,
    /// `gain_map_render`, `start_frame_index`). If `try_with_params` returns
    /// an error (e.g. foreign custom params under
    /// [`ConflictPolicy::Strict`](crate::encode::ConflictPolicy::Strict)),
    /// returns a deferred-failure job whose execution methods deterministically
    /// return that [`DecodeParamsError`](crate::decode::DecodeParamsError).
    fn dyn_job_with(&self, params: &crate::decode::DecodeParams) -> Box<dyn DynDecodeJob<'_> + '_> {
        if let Some(custom) = params.custom()
            && matches!(
                params.conflict_policy(),
                crate::encode::ConflictPolicy::Strict | crate::encode::ConflictPolicy::PreferCustom
            )
        {
            return Box::new(FailedDecodeJobShim::new(
                crate::decode::DecodeParamsError::Custom(
                    crate::encode::CustomParamsError::ForeignType {
                        actual_type: custom.type_name(),
                    },
                ),
            ));
        }
        let mut job = self.dyn_job();
        params.apply_dyn_job(&mut *job);
        job
    }

    /// Static schema describing codec-specific custom decode parameters.
    fn dyn_custom_param_schema(&self) -> &'static [crate::params::ParamDescriptor] {
        &[]
    }

    /// Parse a dynamic [`ParamMap`](crate::params::ParamMap) into validated
    /// [`DecodeParams`](crate::decode::DecodeParams) for this decoder's formats,
    /// honoring `map.namespace_policy()`.
    fn dyn_decode_params_from_map(
        &self,
        map: &crate::params::ParamMap,
    ) -> Result<crate::decode::DecodeParams, crate::params::ParamParseError> {
        let split = crate::params::split_decode_param_map_for_formats(
            map,
            self.formats(),
            self.dyn_custom_param_schema(),
        )?;
        if !split.custom().is_empty() {
            split
                .custom()
                .validate_against_schema(self.dyn_custom_param_schema())?;
        }
        Ok(split.into_parts().0)
    }
}

impl<C> DynDecoderConfig for C
where
    C: DecoderConfig + 'static,
{
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn formats(&self) -> &'static [ImageFormat] {
        C::formats()
    }

    fn supported_pixel_formats(&self) -> &'static [PixelFormat] {
        C::supported_pixel_formats()
    }

    fn capabilities(&self) -> &'static DecodeCapabilities {
        C::capabilities()
    }

    fn estimate_decode_resources(
        &self,
        image: &ImageCharacteristics,
        compute: &ComputeEnvironment,
    ) -> ResourceEstimate {
        DecoderConfig::estimate_decode_resources(self, image, compute)
    }

    fn dyn_job(&self) -> Box<dyn DynDecodeJob<'_> + '_> {
        Box::new(DecodeJobShim(Some(self.clone().job())))
    }

    fn dyn_job_with(&self, params: &crate::decode::DecodeParams) -> Box<dyn DynDecodeJob<'_> + '_> {
        match self.clone().try_with_params(params) {
            Ok(config) => {
                let job = params.apply_job(config.job());
                Box::new(DecodeJobShim(Some(job)))
            }
            Err(err) => Box::new(FailedDecodeJobShim::new(err)),
        }
    }

    fn dyn_custom_param_schema(&self) -> &'static [crate::params::ParamDescriptor] {
        DecoderConfig::custom_param_schema(self)
    }

    fn dyn_decode_params_from_map(
        &self,
        map: &crate::params::ParamMap,
    ) -> Result<crate::decode::DecodeParams, crate::params::ParamParseError> {
        DecoderConfig::decode_params_from_map(self, map)
    }
}
