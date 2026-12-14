//! Object-safe layered encode traits — zero-generics codec-agnostic dispatch.
//!
//! Mirrors the generic encode hierarchy with dyn-safe traits:
//!
//!   DynEncoderConfig → DynEncodeJob → DynEncoder / DynRowEncoder / DynAnimationFrameEncoder
//!
//! Each layer is a separate trait with blanket impls via private shim structs.
//! Every method from the generic traits is exposed.
//!
//! ```rust,ignore
//! fn save(config: &dyn DynEncoderConfig, pixels: PixelView<'_>) -> Result<Vec<u8>, BoxedError> {
//!     let mut job = config.dyn_job();
//!     job.try_set_metadata_policy(meta, MetadataPolicy::Web)?;
//!     job.set_limits(limits);
//!     let encoder = job.into_encoder()?;
//!     let output = encoder.encode(pixels)?;
//!     Ok(output.into_vec())
//! }
//! ```

use alloc::boxed::Box;
use core::any::Any;

use crate::estimate::{ComputeEnvironment, ImageCharacteristics, ResourceEstimate};
use crate::format::ImageFormat;
use crate::{EncodeCapabilities, EncodeOutput, Metadata, ResourceLimits};

use zenpixels::{PixelFormat, PixelView, PixelViewMut};

use super::BoxedError;
use super::encoder::{AnimationFrameEncoder, Encoder, RowEncoder};
use super::encoding::{EncodeJob, EncoderConfig};

// ===========================================================================
// DynEncoder
// ===========================================================================

/// Object-safe one-shot single-image encoder.
///
/// Wraps [`Encoder`] for dyn dispatch. Produced by
/// [`DynEncodeJob::into_encoder`].
///
/// For streaming strip-by-strip or replay encoding, see [`DynRowEncoder`]
/// (produced by [`DynEncodeJob::into_row_encoder`] or
/// [`DynEncodeJob::into_buffered_row_encoder`]).
///
/// Attach codec-specific output data via
/// [`EncodeOutput::with_extras`](crate::EncodeOutput::with_extras) instead
/// of downcasting.
pub trait DynEncoder: Send {
    /// Encode a complete image from type-erased pixels (consumes self).
    fn encode(self: Box<Self>, pixels: PixelView<'_>) -> Result<EncodeOutput, BoxedError>;

    /// Encode a complete image permitting destructive in-place buffer
    /// modification (consumes self). See [`Encoder::encode_in_place`].
    fn encode_in_place(
        self: Box<Self>,
        pixels: PixelViewMut<'_>,
    ) -> Result<EncodeOutput, BoxedError> {
        self.encode(pixels.as_view())
    }

    /// Encode a complete image, appending encoded bytes into `out` and
    /// returning the number of bytes appended (consumes self). See
    /// [`Encoder::encode_into`].
    fn encode_into(
        self: Box<Self>,
        pixels: PixelView<'_>,
        out: &mut alloc::vec::Vec<u8>,
    ) -> Result<usize, BoxedError> {
        let output = self.encode(pixels)?;
        let bytes = output.data();
        out.extend_from_slice(bytes);
        Ok(bytes.len())
    }
}

impl core::fmt::Debug for dyn DynEncoder + '_ {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DynEncoder").finish_non_exhaustive()
    }
}

pub(super) struct EncoderShim<E>(pub(super) E);

impl<E: Encoder + Send> DynEncoder for EncoderShim<E> {
    fn encode(self: Box<Self>, pixels: PixelView<'_>) -> Result<EncodeOutput, BoxedError> {
        self.0.encode(pixels).map_err(|e| Box::new(e) as BoxedError)
    }

    fn encode_in_place(
        self: Box<Self>,
        pixels: PixelViewMut<'_>,
    ) -> Result<EncodeOutput, BoxedError> {
        self.0
            .encode_in_place(pixels)
            .map_err(|e| Box::new(e) as BoxedError)
    }

    fn encode_into(
        self: Box<Self>,
        pixels: PixelView<'_>,
        out: &mut alloc::vec::Vec<u8>,
    ) -> Result<usize, BoxedError> {
        self.0
            .encode_into(pixels, out)
            .map_err(|e| Box::new(e) as BoxedError)
    }
}

// ===========================================================================
// DynRowEncoder
// ===========================================================================

/// Object-safe started row-level / streaming single-image encoder.
///
/// Wraps [`RowEncoder`] for dyn dispatch. Produced by
/// [`DynEncodeJob::into_row_encoder`] (native streaming) or
/// [`DynEncodeJob::into_buffered_row_encoder`] (buffered over any one-shot
/// encoder).
pub trait DynRowEncoder: Send {
    /// Committed [`EncodePlan`](crate::encode::EncodePlan) for this started row encoder.
    fn plan(&self) -> &crate::encode::EncodePlan;

    /// Suggested strip height for optimal row-level encoding.
    fn preferred_strip_height(&self) -> u32 {
        0
    }

    /// Push scanline rows incrementally; see [`RowEncoder::push_rows`].
    fn push_rows(&mut self, _rows: PixelView<'_>) -> Result<(), BoxedError> {
        Err(Box::new(crate::UnsupportedOperation::RowLevelEncode))
    }

    /// Push borrowed native packed or planar samples; see [`RowEncoder::push_strip`].
    fn push_strip(&mut self, strip: zenpixels::Strip<'_>) -> Result<(), BoxedError> {
        match strip {
            zenpixels::Strip::Planar(planar) => self.push_planar(planar),
            packed => {
                self.push_rows(packed.into_pixel_view().ok_or_else(|| {
                    Box::new(crate::UnsupportedOperation::PixelFormat) as BoxedError
                })?)
            }
        }
    }

    /// Push native primary planes; the default refuses without converting samples.
    fn push_planar(&mut self, _planes: zenpixels::PlanarView<'_>) -> Result<(), BoxedError> {
        Err(Box::new(crate::UnsupportedOperation::PixelFormat))
    }

    /// Push scanline rows permitting destructive in-place buffer modification;
    /// see [`RowEncoder::push_rows_in_place`].
    fn push_rows_in_place(&mut self, rows: PixelViewMut<'_>) -> Result<(), BoxedError> {
        self.push_rows(rows.as_view())
    }

    /// Encoder-driven row acquisition; see [`RowEncoder::pull_rows`].
    /// The default refuses before calling the source or changing state.
    fn pull_rows(
        &mut self,
        _rows: &mut dyn crate::encode::EncodeRows,
        _pulse: Option<&dyn crate::Pulse>,
    ) -> Result<crate::encode::PullProgress, BoxedError> {
        Err(Box::new(crate::UnsupportedOperation::PullEncode))
    }

    /// Encoded bytes ready to send; see [`RowEncoder::pending_output`].
    fn pending_output(&self) -> &[u8] {
        &[]
    }

    /// Mark pending bytes as sent; see [`RowEncoder::consume_output`].
    fn consume_output(&mut self, n: usize) {
        let _ = n;
    }

    /// Append pending bytes to `into` and consume them; see [`RowEncoder::take_output`].
    fn take_output(&mut self, into: &mut alloc::vec::Vec<u8>) {
        let pending = self.pending_output();
        let n = pending.len();
        into.extend_from_slice(pending);
        self.consume_output(n);
    }

    /// Complete negotiated bytes and patches; see [`RowEncoder::finish_output`].
    fn finish_output(
        self: Box<Self>,
    ) -> Result<crate::output_patch::OutputFinish<EncodeOutput>, BoxedError>;

    /// Complete a forward-only row encode, refusing if finish patches would be
    /// discarded; see [`RowEncoder::finish`].
    fn finish(self: Box<Self>) -> Result<EncodeOutput, BoxedError> {
        let finished = self.finish_output()?;
        if !finished.patches.is_empty() {
            return Err(Box::new(crate::UnsupportedOperation::FinishPatches));
        }
        Ok(finished.tail)
    }
}

impl core::fmt::Debug for dyn DynRowEncoder + '_ {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DynRowEncoder").finish_non_exhaustive()
    }
}

pub(crate) struct RowEncoderShim<R>(pub(crate) R);

impl<R: RowEncoder + Send> DynRowEncoder for RowEncoderShim<R> {
    fn plan(&self) -> &crate::encode::EncodePlan {
        self.0.plan()
    }

    fn preferred_strip_height(&self) -> u32 {
        self.0.preferred_strip_height()
    }

    fn push_rows(&mut self, rows: PixelView<'_>) -> Result<(), BoxedError> {
        self.0
            .push_rows(rows)
            .map_err(|e| Box::new(e) as BoxedError)
    }

    fn push_strip(&mut self, strip: zenpixels::Strip<'_>) -> Result<(), BoxedError> {
        self.0
            .push_strip(strip)
            .map_err(|e| Box::new(e) as BoxedError)
    }
    fn push_planar(&mut self, planes: zenpixels::PlanarView<'_>) -> Result<(), BoxedError> {
        self.0
            .push_planar(planes)
            .map_err(|e| Box::new(e) as BoxedError)
    }

    fn push_rows_in_place(&mut self, rows: PixelViewMut<'_>) -> Result<(), BoxedError> {
        self.0
            .push_rows_in_place(rows)
            .map_err(|e| Box::new(e) as BoxedError)
    }

    fn pull_rows(
        &mut self,
        rows: &mut dyn crate::encode::EncodeRows,
        pulse: Option<&dyn crate::Pulse>,
    ) -> Result<crate::encode::PullProgress, BoxedError> {
        self.0
            .pull_rows(rows, pulse)
            .map_err(|error| Box::new(error) as BoxedError)
    }

    fn pending_output(&self) -> &[u8] {
        self.0.pending_output()
    }

    fn consume_output(&mut self, n: usize) {
        self.0.consume_output(n)
    }

    fn take_output(&mut self, into: &mut alloc::vec::Vec<u8>) {
        self.0.take_output(into)
    }

    fn finish_output(
        self: Box<Self>,
    ) -> Result<crate::output_patch::OutputFinish<EncodeOutput>, BoxedError> {
        self.0
            .finish_output()
            .map_err(|e| Box::new(e) as BoxedError)
    }

    fn finish(self: Box<Self>) -> Result<EncodeOutput, BoxedError> {
        self.0.finish().map_err(|e| Box::new(e) as BoxedError)
    }
}

// ===========================================================================
// DynAnimationFrameEncoder
// ===========================================================================

/// Object-safe full-frame animation encoder.
///
/// Wraps [`AnimationFrameEncoder`] for dyn dispatch. Produced by
/// [`DynEncodeJob::into_animation_frame_encoder`].
///
/// # Downcasting
///
/// Use [`as_any()`](DynAnimationFrameEncoder::as_any) to downcast back to the
/// concrete codec type for format-specific animation controls.
pub trait DynAnimationFrameEncoder: Send {
    /// Downcast to the concrete frame encoder type.
    fn as_any(&self) -> &dyn Any;

    /// Downcast to the concrete frame encoder type (mutable).
    fn as_any_mut(&mut self) -> &mut dyn Any;

    /// Consume and downcast to the concrete frame encoder type.
    fn into_any(self: Box<Self>) -> Box<dyn Any>;

    /// Declare the animation and learn when its bytes arrive; see
    /// [`AnimationFrameEncoder::begin`].
    fn begin(
        &mut self,
        width: u32,
        height: u32,
        descriptor: PixelFormat,
        frame_count: Option<u32>,
    ) -> Result<crate::encode::AnimationOutputTiming, BoxedError> {
        let _ = (width, height, descriptor, frame_count);
        Ok(crate::encode::AnimationOutputTiming::AT_FINISH)
    }

    /// Encoded bytes ready to send; see
    /// [`AnimationFrameEncoder::pending_output`].
    fn pending_output(&self) -> &[u8] {
        &[]
    }

    /// Mark pending bytes as sent; see
    /// [`AnimationFrameEncoder::consume_output`].
    fn consume_output(&mut self, n: usize) {
        let _ = n;
    }

    /// Append pending bytes to `into` and consume them; see
    /// [`AnimationFrameEncoder::take_output`].
    fn take_output(&mut self, into: &mut alloc::vec::Vec<u8>) {
        let pending = self.pending_output();
        let n = pending.len();
        into.extend_from_slice(pending);
        self.consume_output(n);
    }

    /// Push a complete full-canvas frame using destination-aware timing
    /// resolution and return the actual encoded duration.
    /// See [`AnimationFrameEncoder::push_frame`].
    fn push_frame(
        &mut self,
        pixels: PixelView<'_>,
        duration: crate::animation::FrameDuration,
        pulse: Option<&dyn crate::Pulse>,
    ) -> Result<crate::animation::FrameDuration, BoxedError>;

    /// Push an exact source duration, or reject without silently quantizing it.
    /// See [`AnimationFrameEncoder::push_frame_exact`].
    fn push_frame_exact(
        &mut self,
        _pixels: PixelView<'_>,
        _duration: crate::animation::FrameDuration,
        _pulse: Option<&dyn crate::Pulse>,
    ) -> Result<(), BoxedError> {
        Err(Box::new(crate::UnsupportedOperation::AnimationTiming))
    }

    /// Finalize animation. Returns encoded output.
    fn finish(
        self: Box<Self>,
        pulse: Option<&dyn crate::Pulse>,
    ) -> Result<EncodeOutput, BoxedError>;
}

impl core::fmt::Debug for dyn DynAnimationFrameEncoder + '_ {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DynAnimationFrameEncoder")
            .finish_non_exhaustive()
    }
}

pub(super) struct AnimationFrameEncoderShim<F>(pub(super) F);

impl<F: AnimationFrameEncoder + Send + 'static> DynAnimationFrameEncoder
    for AnimationFrameEncoderShim<F>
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

    fn begin(
        &mut self,
        width: u32,
        height: u32,
        descriptor: PixelFormat,
        frame_count: Option<u32>,
    ) -> Result<crate::encode::AnimationOutputTiming, BoxedError> {
        self.0
            .begin(width, height, descriptor, frame_count)
            .map_err(|e| Box::new(e) as BoxedError)
    }

    fn pending_output(&self) -> &[u8] {
        self.0.pending_output()
    }

    fn consume_output(&mut self, n: usize) {
        self.0.consume_output(n)
    }

    fn take_output(&mut self, into: &mut alloc::vec::Vec<u8>) {
        self.0.take_output(into)
    }

    fn push_frame(
        &mut self,
        pixels: PixelView<'_>,
        duration: crate::animation::FrameDuration,
        pulse: Option<&dyn crate::Pulse>,
    ) -> Result<crate::animation::FrameDuration, BoxedError> {
        self.0
            .push_frame(pixels, duration, pulse)
            .map_err(|e| Box::new(e) as BoxedError)
    }

    fn push_frame_exact(
        &mut self,
        pixels: PixelView<'_>,
        duration: crate::animation::FrameDuration,
        pulse: Option<&dyn crate::Pulse>,
    ) -> Result<(), BoxedError> {
        self.0
            .push_frame_exact(pixels, duration, pulse)
            .map_err(|e| Box::new(e) as BoxedError)
    }

    fn finish(
        self: Box<Self>,
        pulse: Option<&dyn crate::Pulse>,
    ) -> Result<EncodeOutput, BoxedError> {
        self.0.finish(pulse).map_err(|e| Box::new(e) as BoxedError)
    }
}

// ===========================================================================
// DynEncodeJob
// ===========================================================================

/// Object-safe encode job.
///
/// Wraps [`EncodeJob`] for dyn dispatch. Produced by
/// [`DynEncoderConfig::dyn_job`]. Use the `set_*` methods to configure,
/// then call [`into_encoder`](DynEncodeJob::into_encoder) or
/// [`into_animation_frame_encoder`](DynEncodeJob::into_animation_frame_encoder).
pub trait DynEncodeJob {
    /// Plan the retained effective job before native startup. Generated shims
    /// forward the concrete job's implementation, retaining original errors.
    fn plan_encode(
        &self,
        _declaration: &crate::encode::EncodeDeclaration,
    ) -> Result<crate::encode::EncodePlan, BoxedError> {
        Err(Box::new(crate::UnsupportedOperation::EncodePlanning))
    }

    /// Retain all operation control capabilities through type erasure.
    fn set_pulse(&mut self, pulse: how_far::SharedPulse);

    /// Override resource limits.
    fn set_limits(&mut self, limits: ResourceLimits);

    /// Apply a required policy or return a recoverable rejection.
    ///
    /// Manual implementations default to accepting only the empty policy;
    /// generated shims delegate to the concrete job's `try_set_policy`.
    /// A rejection must leave the job unchanged.
    fn try_set_policy(&mut self, policy: crate::EncodePolicy) -> Result<(), BoxedError> {
        if policy != crate::EncodePolicy::none() {
            return Err(Box::new(crate::UnsupportedOperation::EncodePolicy));
        }
        Ok(())
    }

    /// Require stored or baked orientation. Refusal leaves the job unchanged;
    /// generated shims use the concrete job's checked setter.
    fn try_set_orientation_mode(
        &mut self,
        _mode: crate::encode::EncodeOrientation,
    ) -> Result<(), BoxedError> {
        Err(Box::new(crate::UnsupportedOperation::EncodeOrientation))
    }

    /// Require exact physical density or unknown-unit aspect. Refusal leaves
    /// the job unchanged. Generated shims call the concrete checked setter.
    fn try_set_resolution(&mut self, resolution: crate::Resolution) -> Result<(), BoxedError> {
        resolution.validate()?;
        Err(Box::new(crate::ResolutionError::Unsupported))
    }

    /// Require policy-filtered metadata retention on the retained job.
    /// Refusal leaves the job unchanged. The generated shim forwards to
    /// [`EncodeJob::try_set_metadata_policy`](crate::encode::EncodeJob::try_set_metadata_policy),
    /// preserving native causes and obligations through later configuration.
    /// Manual implementations default to refusal, including empty metadata.
    fn try_set_metadata_policy(
        &mut self,
        _meta: Metadata,
        _policy: crate::MetadataPolicy,
    ) -> Result<(), BoxedError> {
        Err(Box::new(crate::UnsupportedOperation::MetadataRetention))
    }

    /// Attach raw, unfiltered metadata for best-effort embedding without
    /// policy checks. Prefer [`try_set_metadata_policy`](Self::try_set_metadata_policy)
    /// whenever checked retention or PII stripping matters.
    fn set_unfiltered_metadata(&mut self, meta: Metadata);

    /// Set animation canvas dimensions.
    fn set_canvas_size(&mut self, width: u32, height: u32);

    /// Set animation loop count.
    fn set_loop_count(&mut self, count: Option<u32>);

    /// Embed a gain map supplied as decoded pixels; see
    /// [`EncodeJob::with_gain_map_pixels`](crate::encode::EncodeJob::with_gain_map_pixels).
    ///
    /// Because the underlying generic setter consumes `self`, a failure from a
    /// shim-wrapped job may consume the inner job; check
    /// [`EncodeCapabilities::gain_map`](crate::EncodeCapabilities::gain_map)
    /// beforehand when the job must remain usable on refusal.
    fn try_set_gain_map_pixels(
        &mut self,
        _gain_map: crate::gainmap::DecodedGainMap,
    ) -> Result<(), BoxedError> {
        Err(Box::new(crate::UnsupportedOperation::GainMapEncode))
    }

    /// Embed an already-encoded gain map bitstream; see
    /// [`EncodeJob::with_gain_map_encoded`](crate::encode::EncodeJob::with_gain_map_encoded).
    ///
    /// Because the underlying generic setter consumes `self`, a failure from a
    /// shim-wrapped job may consume the inner job; check
    /// [`EncodeCapabilities::gain_map`](crate::EncodeCapabilities::gain_map)
    /// beforehand when the job must remain usable on refusal.
    fn try_set_gain_map_encoded(
        &mut self,
        _gain_map: crate::gainmap::GainMapSource,
    ) -> Result<(), BoxedError> {
        Err(Box::new(crate::UnsupportedOperation::GainMapEncode))
    }

    /// Access codec-specific extensions for this job.
    ///
    /// Returns a reference to a `'static` extension type stored inside the
    /// concrete job. Downcast to the codec's extension type to access
    /// codec-specific configuration or alternate encode paths.
    fn extensions(&self) -> Option<&dyn Any>;

    /// Mutable access to codec-specific extensions.
    fn extensions_mut(&mut self) -> Option<&mut dyn Any>;

    /// One-shot: encode `pixels` with this job's configuration and return the
    /// output — the common tail after `try_set_metadata_policy` / `set_limits` /
    /// `try_set_policy`. Equivalent to `self.into_encoder()?.encode(pixels)`.
    ///
    /// Provided method (adding it broke no implementor). For streaming row-push
    /// or animation, take the encoder yourself with
    /// [`into_row_encoder`](Self::into_row_encoder) /
    /// [`into_animation_frame_encoder`](Self::into_animation_frame_encoder).
    fn encode(self: Box<Self>, pixels: PixelView<'_>) -> Result<EncodeOutput, BoxedError> {
        self.into_encoder()?.encode(pixels)
    }

    /// One-shot: encode `pixels` into `out`, returning the number of bytes
    /// appended. Equivalent to `self.into_encoder()?.encode_into(pixels, out)`.
    fn encode_into(
        self: Box<Self>,
        pixels: PixelView<'_>,
        out: &mut alloc::vec::Vec<u8>,
    ) -> Result<usize, BoxedError> {
        self.into_encoder()?.encode_into(pixels, out)
    }

    /// Create the one-shot single-image encoder (consumes this job).
    fn into_encoder(self: Box<Self>) -> Result<Box<dyn DynEncoder>, BoxedError>;

    /// Start a row-level / streaming encoder for `declaration` (consumes this job).
    fn into_row_encoder(
        self: Box<Self>,
        declaration: &crate::encode::EncodeDeclaration,
    ) -> Result<Box<dyn DynRowEncoder>, BoxedError>;

    /// Start a buffered row encoder over this job's one-shot [`DynEncoder`]
    /// (consumes this job).
    ///
    /// Buffers the full raster in memory (`OutputTiming::AT_FINISH`) and
    /// encodes via [`DynEncoder::encode_in_place`] on finish. Works for any
    /// codec, including whole-frame formats without native row encoding.
    /// Shim-wrapped jobs honor [`ResourceLimits::max_memory_bytes`] set via
    /// [`set_limits`](Self::set_limits) or [`EncodeJob::resource_limits`].
    fn into_buffered_row_encoder(
        self: Box<Self>,
        declaration: &crate::encode::EncodeDeclaration,
    ) -> Result<Box<dyn DynRowEncoder>, BoxedError> {
        self.into_buffered_row_encoder_with_max_bytes(declaration, usize::MAX)
    }

    /// Like [`into_buffered_row_encoder`](Self::into_buffered_row_encoder),
    /// capping the full-raster allocation to `max_bytes` (intersected with any
    /// `ResourceLimits::max_memory_bytes` configured on the job).
    fn into_buffered_row_encoder_with_max_bytes(
        self: Box<Self>,
        declaration: &crate::encode::EncodeDeclaration,
        max_bytes: usize,
    ) -> Result<Box<dyn DynRowEncoder>, BoxedError> {
        let enc = self.into_encoder()?;
        let buffered = crate::buffered_row_encoder::BufferedRowEncoder::with_max_bytes(
            crate::buffered_row_encoder::DynOneShotAdapter(enc),
            declaration,
            max_bytes,
        )
        .map_err(|e| Box::new(e) as BoxedError)?;
        Ok(Box::new(RowEncoderShim(buffered)))
    }

    /// Create the full-frame animation encoder (consumes this job).
    ///
    /// The returned encoder is `'static` — it owns its configuration.
    fn into_animation_frame_encoder(
        self: Box<Self>,
    ) -> Result<Box<dyn DynAnimationFrameEncoder>, BoxedError>;
}

impl core::fmt::Debug for dyn DynEncodeJob + '_ {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("DynEncodeJob(..)")
    }
}

impl core::fmt::Debug for dyn DynEncodeJob + Send + '_ {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("DynEncodeJob(..)")
    }
}

pub(crate) fn erase_send_job<J>(job: J) -> Box<dyn DynEncodeJob + Send>
where
    J: EncodeJob + Send + 'static,
    J::Enc: Send,
    J::RowEnc: Send,
{
    Box::new(EncodeJobShim::new(job))
}

struct EncodeJobShim<J> {
    job: Option<J>,
    max_memory_bytes: Option<u64>,
}

impl<J> EncodeJobShim<J> {
    fn new(job: J) -> Self {
        Self {
            job: Some(job),
            max_memory_bytes: None,
        }
    }

    fn take(&mut self) -> Result<J, BoxedError> {
        self.job
            .take()
            .ok_or_else(|| "EncodeJobShim: job already consumed (double take)".into())
    }

    /// Apply `f` to the inner job if it has not been consumed.
    ///
    /// `DynEncodeJob` setters return `()` for ergonomics and backwards
    /// compatibility, so a setter call after the inner job has been
    /// consumed by an `into_*` method has no return path. We
    /// `debug_assert!` here so the misuse fires in tests and dev builds;
    /// in release the call still silently no-ops, but any subsequent
    /// `into_*` call will return the "job already consumed" error so the
    /// problem surfaces at the next observable boundary.
    fn try_apply<F: FnOnce(J) -> J>(&mut self, f: F) {
        match self.job.take() {
            Some(job) => self.job = Some(f(job)),
            None => {
                debug_assert!(
                    false,
                    "DynEncodeJob setter called after the inner job was consumed by an into_* method; the call has no effect"
                );
            }
        }
    }
}

impl<J> DynEncodeJob for EncodeJobShim<J>
where
    J: EncodeJob,
    J::Enc: Send,
    J::RowEnc: Send,
{
    fn plan_encode(
        &self,
        declaration: &crate::encode::EncodeDeclaration,
    ) -> Result<crate::encode::EncodePlan, BoxedError> {
        declaration.validate_format()?;
        declaration.validate_exact_depth()?;
        let Some(job) = self.job.as_ref() else {
            return Err("EncodeJobShim: job already consumed (double take)".into());
        };
        job.plan_encode(declaration)
    }

    fn set_pulse(&mut self, pulse: how_far::SharedPulse) {
        self.try_apply(|job| job.with_pulse(pulse));
    }

    fn set_limits(&mut self, limits: ResourceLimits) {
        self.max_memory_bytes = limits.max_memory_bytes;
        self.try_apply(|job| job.with_limits(limits));
    }

    fn try_set_policy(&mut self, policy: crate::EncodePolicy) -> Result<(), BoxedError> {
        let Some(job) = self.job.as_mut() else {
            return Err("EncodeJobShim: job already consumed (double take)".into());
        };
        job.try_set_policy(policy)
            .map_err(|error| Box::new(error) as BoxedError)
    }

    fn try_set_orientation_mode(
        &mut self,
        mode: crate::encode::EncodeOrientation,
    ) -> Result<(), BoxedError> {
        let Some(job) = self.job.as_mut() else {
            return Err("EncodeJobShim: job already consumed (double take)".into());
        };
        job.try_set_orientation_mode(mode)
            .map_err(|error| Box::new(error) as BoxedError)
    }

    fn try_set_metadata_policy(
        &mut self,
        meta: Metadata,
        policy: crate::MetadataPolicy,
    ) -> Result<(), BoxedError> {
        let Some(job) = self.job.as_mut() else {
            return Err("EncodeJobShim: job already consumed (double take)".into());
        };
        job.try_set_metadata_policy(meta, policy)
    }

    fn try_set_resolution(&mut self, resolution: crate::Resolution) -> Result<(), BoxedError> {
        let Some(job) = self.job.as_mut() else {
            return Err("EncodeJobShim: job already consumed (double take)".into());
        };
        job.try_set_resolution(resolution)
            .map_err(|error| Box::new(error) as BoxedError)
    }

    fn set_unfiltered_metadata(&mut self, meta: Metadata) {
        self.try_apply(|job| job.with_unfiltered_metadata(meta));
    }

    fn set_canvas_size(&mut self, width: u32, height: u32) {
        self.try_apply(|job| job.with_canvas_size(width, height));
    }

    fn set_loop_count(&mut self, count: Option<u32>) {
        self.try_apply(|job| job.with_loop_count(count));
    }

    fn try_set_gain_map_pixels(
        &mut self,
        gain_map: crate::gainmap::DecodedGainMap,
    ) -> Result<(), BoxedError> {
        let job = self.take()?;
        match job.with_gain_map_pixels(gain_map) {
            Ok(job) => {
                self.job = Some(job);
                Ok(())
            }
            Err(e) => Err(Box::new(e)),
        }
    }

    fn try_set_gain_map_encoded(
        &mut self,
        gain_map: crate::gainmap::GainMapSource,
    ) -> Result<(), BoxedError> {
        let job = self.take()?;
        match job.with_gain_map_encoded(gain_map) {
            Ok(job) => {
                self.job = Some(job);
                Ok(())
            }
            Err(e) => Err(Box::new(e)),
        }
    }

    fn extensions(&self) -> Option<&dyn Any> {
        self.job.as_ref().and_then(|j| j.extensions())
    }

    fn extensions_mut(&mut self) -> Option<&mut dyn Any> {
        self.job.as_mut().and_then(|j| j.extensions_mut())
    }

    fn into_encoder(mut self: Box<Self>) -> Result<Box<dyn DynEncoder>, BoxedError> {
        let job = self.take()?;
        let enc = job.encoder().map_err(|e| Box::new(e) as BoxedError)?;
        Ok(Box::new(EncoderShim(enc)))
    }

    fn into_row_encoder(
        mut self: Box<Self>,
        declaration: &crate::encode::EncodeDeclaration,
    ) -> Result<Box<dyn DynRowEncoder>, BoxedError> {
        declaration.validate_format()?;
        declaration.validate_exact_depth()?;
        let job = self.take()?;
        let enc = job
            .row_encoder(declaration)
            .map_err(|e| Box::new(e) as BoxedError)?;
        Ok(Box::new(RowEncoderShim(enc)))
    }

    fn into_buffered_row_encoder_with_max_bytes(
        mut self: Box<Self>,
        declaration: &crate::encode::EncodeDeclaration,
        max_bytes: usize,
    ) -> Result<Box<dyn DynRowEncoder>, BoxedError> {
        let job = self.take()?;
        let job_limit = self
            .max_memory_bytes
            .or_else(|| job.resource_limits().and_then(|l| l.max_memory_bytes))
            .map_or(usize::MAX, |b| usize::try_from(b).unwrap_or(usize::MAX));
        let cap = max_bytes.min(job_limit);
        let enc = job.encoder().map_err(|e| Box::new(e) as BoxedError)?;
        let buffered =
            crate::buffered_row_encoder::BufferedRowEncoder::with_max_bytes(enc, declaration, cap)
                .map_err(|e| Box::new(e) as BoxedError)?;
        Ok(Box::new(RowEncoderShim(buffered)))
    }

    fn into_animation_frame_encoder(
        mut self: Box<Self>,
    ) -> Result<Box<dyn DynAnimationFrameEncoder>, BoxedError> {
        let job = self.take()?;
        let enc = job
            .animation_frame_encoder()
            .map_err(|e| Box::new(e) as BoxedError)?;
        Ok(Box::new(AnimationFrameEncoderShim(enc)))
    }
}

// ===========================================================================
// DynEncoderConfig
// ===========================================================================

/// Object-safe encoder configuration.
///
/// Blanket-implemented for all [`EncoderConfig`] types whose encoders are `Send`.
/// Codecs without animation or row-level support set
/// `type AnimationFrameEnc = Unsupported<Self::Error>` and/or
/// `type RowEnc = Unsupported<Self::Error>`.
///
/// ```rust,ignore
/// fn save(config: &dyn DynEncoderConfig, pixels: PixelView<'_>) -> Result<Vec<u8>, BoxedError> {
///     let encoder = config.dyn_job().into_encoder()?;
///     encoder.encode(pixels).map(|o| o.into_vec())
/// }
///
/// let jpeg = JpegEncoderConfig::new().with_fidelity(Fidelity::codec_quality(85.0));
/// let webp = WebpEncoderConfig::lossy();
/// save(&jpeg, pixels)?;
/// save(&webp, pixels)?;
/// ```
pub trait DynEncoderConfig: Send + Sync {
    /// Downcast to the concrete config type.
    ///
    /// ```rust,ignore
    /// let config: &dyn DynEncoderConfig = &JpegConfig::new();
    /// let jpeg = config.as_any().downcast_ref::<JpegConfig>().unwrap();
    /// ```
    fn as_any(&self) -> &dyn Any;

    /// The image format this encoder produces.
    fn format(&self) -> ImageFormat;

    /// Pixel formats this encoder accepts natively.
    fn supported_pixel_formats(&self) -> &'static [PixelFormat];

    /// Encoder capabilities (metadata support, cancellation, etc.).
    fn capabilities(&self) -> &'static EncodeCapabilities;

    /// Predict peak memory / time / core-scaling for encoding `image` on
    /// `compute` (forwards to
    /// [`EncoderConfig::estimate_encode_resources`](crate::encode::EncoderConfig::estimate_encode_resources)).
    fn estimate_encode_resources(
        &self,
        image: &ImageCharacteristics,
        compute: &ComputeEnvironment,
    ) -> ResourceEstimate {
        // Default mirrors `EncoderConfig::estimate_encode_resources` —
        // `unknown()` (every field `None`). The blanket impl over
        // `EncoderConfig` overrides this with the codec's real estimate; the
        // default keeps adding this method semver-additive for any direct
        // implementor of the dyn trait.
        let _ = (image, compute);
        ResourceEstimate::unknown()
    }

    /// Confirm a target without encoding pixels. Direct dyn implementations
    /// default to unreported support; blanket implementations share the generic
    /// checked configuration path.
    fn check_fidelity_target(
        &self,
        target: crate::encode::Fidelity,
    ) -> Result<(), crate::encode::FidelityTargetError> {
        target.validate_target()?;
        Err(crate::encode::FidelityTargetError::Unreported)
    }

    /// Create a job configured for a confirmed target. This does not guarantee
    /// content-dependent losslessness or a measured perceptual score.
    fn try_fidelity_job(
        &self,
        target: crate::encode::Fidelity,
    ) -> Result<Box<dyn DynEncodeJob>, crate::encode::FidelityTargetError> {
        target.validate_target()?;
        Err(crate::encode::FidelityTargetError::Unreported)
    }

    /// Return the first confirmed preference and its job; never retries encoding.
    fn select_fidelity_job(
        &self,
        preferences: &[crate::encode::Fidelity],
    ) -> Result<(usize, Box<dyn DynEncodeJob>), crate::encode::FidelitySelectionError> {
        crate::fidelity::select_target(preferences, |target| self.try_fidelity_job(target))
    }

    /// Create a dyn-dispatched encode job.
    ///
    /// The job owns its config (cloned). The `'static` bound means
    /// the job can outlive the config reference — the only remaining
    /// lifetime dependency is the pulse control (set via `set_pulse`).
    fn dyn_job(&self) -> Box<dyn DynEncodeJob + 'static>;

    /// Clone this configuration with `params` atomically applied, returning a
    /// new boxed [`DynEncoderConfig`].
    ///
    /// Implemented automatically for every `C: EncoderConfig + 'static`.
    /// Handwritten `DynEncoderConfig` implementations that do not override this
    /// return `EncodeParamsError::Codec(UnsupportedOperation::EncodePolicy)`.
    fn dyn_with_params(
        &self,
        _params: &crate::encode::EncodeParams,
    ) -> Result<Box<dyn DynEncoderConfig>, crate::encode::EncodeParamsError> {
        Err(crate::encode::EncodeParamsError::Codec(Box::new(
            crate::UnsupportedOperation::EncodePolicy,
        )))
    }

    /// Discrete curated effort stops and mode capabilities supported by this
    /// current configuration.
    fn dyn_supported_efforts(&self) -> crate::encode::EffortSupport {
        crate::encode::EffortSupport::unsupported()
    }

    /// Discrete curated effort stops and mode capabilities supported after
    /// applying `params` to a clone of this config (so mode switches like
    /// `Fidelity::Lossless` shrink or swap effort steps identically to concrete
    /// configs).
    fn dyn_supported_efforts_with(
        &self,
        params: &crate::encode::EncodeParams,
    ) -> Result<crate::encode::EffortSupport, crate::encode::EncodeParamsError> {
        match self.dyn_with_params(params) {
            Ok(configured) => Ok(configured.dyn_supported_efforts()),
            Err(crate::encode::EncodeParamsError::Codec(ref e))
                if e.downcast_ref::<crate::UnsupportedOperation>()
                    == Some(&crate::UnsupportedOperation::EncodePolicy) =>
            {
                let _ = self.resolve_operating_point_with(
                    params,
                    &ImageCharacteristics::new(1, 1, zenpixels::PixelFormat::RGB8_SRGB),
                )?;
                Ok(self.dyn_supported_efforts())
            }
            Err(err) => Err(err),
        }
    }

    /// Distinct [`DecodeComplexityOption`](crate::encode::DecodeComplexityOption)
    /// entries supported by this current configuration.
    fn dyn_supported_decode_complexities(
        &self,
    ) -> alloc::borrow::Cow<'static, [crate::encode::DecodeComplexityOption]> {
        alloc::borrow::Cow::Borrowed(&crate::decode_complexity::DEFAULT_DECODE_COMPLEXITY_OPTIONS)
    }

    /// Distinct [`DecodeComplexityOption`](crate::encode::DecodeComplexityOption)
    /// entries supported after applying `params` to a clone of this config
    /// (keeps erased operating-point grids identical to concrete grids when
    /// fidelity or effort shrinks available decode tiers).
    fn dyn_supported_decode_complexities_with(
        &self,
        params: &crate::encode::EncodeParams,
    ) -> Result<
        alloc::borrow::Cow<'static, [crate::encode::DecodeComplexityOption]>,
        crate::encode::EncodeParamsError,
    > {
        match self.dyn_with_params(params) {
            Ok(configured) => Ok(configured.dyn_supported_decode_complexities()),
            Err(crate::encode::EncodeParamsError::Codec(ref e))
                if e.downcast_ref::<crate::UnsupportedOperation>()
                    == Some(&crate::UnsupportedOperation::EncodePolicy) =>
            {
                let _ = self.resolve_operating_point_with(
                    params,
                    &ImageCharacteristics::new(1, 1, zenpixels::PixelFormat::RGB8_SRGB),
                )?;
                Ok(self.dyn_supported_decode_complexities())
            }
            Err(err) => Err(err),
        }
    }

    /// Resolve the effective [`OperatingPoint`](crate::encode::OperatingPoint)
    /// (`resolved_fingerprint`, snapped axes, `decode_cost`,
    /// `relative_file_size`, `resolved_custom`, `adjustments`) after applying
    /// `params` to a clone of this config.
    ///
    /// Handwritten `DynEncoderConfig` defaults only accept the known no-op
    /// decode tiers (`Normal` / `Unconstrained`) and explicitly record ignored
    /// advisory knobs (`generic_effort`, `alpha_quality`, `prefer_streaming`).
    fn resolve_operating_point_with(
        &self,
        params: &crate::encode::EncodeParams,
        _image: &ImageCharacteristics,
    ) -> Result<crate::encode::OperatingPoint, crate::encode::EncodeParamsError> {
        let policy = params.conflict_policy();
        let mut adjustments = alloc::vec::Vec::new();

        if let Some(custom) = params.custom() {
            if matches!(
                policy,
                crate::encode::ConflictPolicy::Strict | crate::encode::ConflictPolicy::PreferCustom
            ) {
                return Err(crate::encode::EncodeParamsError::Custom(
                    crate::encode::CustomParamsError::ForeignType {
                        actual_type: custom.type_name(),
                    },
                ));
            }
            adjustments.push(crate::encode::ResolutionAdjustment::IgnoredForeignCustom {
                actual_type: custom.type_name(),
            });
        }
        if let Some(target) = params.fidelity() {
            self.check_fidelity_target(target)?;
        }
        if params.generic_effort().is_some() && params.effort().is_some() {
            if policy == crate::encode::ConflictPolicy::Strict {
                return Err(crate::encode::EncodeParamsError::Custom(
                    crate::encode::CustomParamsError::Conflict {
                        axis: crate::encode::ResolutionAxis::Effort,
                        detail: "cannot set both generic_effort and algebraic effort under Strict",
                    },
                ));
            }
            adjustments.push(crate::encode::ResolutionAdjustment::StandardOverridden {
                axis: crate::encode::ResolutionAxis::Effort,
                detail: "algebraic effort took precedence over generic_effort",
            });
        } else if params.generic_effort().is_some() {
            adjustments.push(crate::encode::ResolutionAdjustment::IgnoredUnsupported {
                axis: crate::encode::ResolutionAxis::Effort,
                detail: "default dyn encoder does not apply per-request generic effort",
            });
        }
        if let Some(effort) = params.effort() {
            effort.validate()?;
            return Err(crate::encode::EncodeParamsError::Effort(
                crate::encode::EffortError::Unsupported,
            ));
        }

        // Handwritten default can only guarantee the no-op tiers (`Normal` /
        // `Unconstrained`) without overriding `dyn_job_with`.
        let eff_dcx = crate::encode::DecodeComplexity::Unconstrained;
        if let Some(req_dcx) = params.decode_complexity()
            && !matches!(
                req_dcx,
                crate::encode::DecodeComplexity::Normal
                    | crate::encode::DecodeComplexity::Unconstrained
            )
        {
            if policy == crate::encode::ConflictPolicy::SnapToSupported {
                adjustments.push(crate::encode::ResolutionAdjustment::Snapped {
                    axis: crate::encode::ResolutionAxis::DecodeComplexity,
                    detail: "decode complexity snapped to Unconstrained",
                });
            } else {
                return Err(crate::encode::EncodeParamsError::DecodeComplexity(
                    crate::encode::DecodeComplexityError::Unsupported,
                ));
            }
        }
        if let Some(alpha_q) = params.alpha_quality() {
            if !alpha_q.is_finite() || !(0.0..=100.0).contains(&alpha_q) {
                return Err(crate::encode::EncodeParamsError::InvalidValue {
                    axis: crate::encode::ResolutionAxis::AlphaQuality,
                    detail: "alpha_quality must be finite and in 0.0..=100.0",
                });
            }
            if policy == crate::encode::ConflictPolicy::Strict {
                return Err(crate::encode::EncodeParamsError::UnsupportedKnob {
                    axis: crate::encode::ResolutionAxis::AlphaQuality,
                    detail: "default dyn encoder does not apply per-request alpha quality",
                });
            }
            adjustments.push(crate::encode::ResolutionAdjustment::IgnoredUnsupported {
                axis: crate::encode::ResolutionAxis::AlphaQuality,
                detail: "default dyn encoder does not apply per-request alpha quality",
            });
        }
        if params.prefer_streaming().is_some() {
            adjustments.push(crate::encode::ResolutionAdjustment::IgnoredUnsupported {
                axis: crate::encode::ResolutionAxis::Streaming,
                detail: "default dyn encoder does not apply per-request streaming preference",
            });
        }

        let mut point = crate::encode::OperatingPoint::new(eff_dcx).with_adjustments(adjustments);
        if let Some(req_dcx) = params.decode_complexity() {
            point = point.with_requested_decode_complexity(req_dcx);
        }
        if let Some(target) = params.fidelity() {
            point = point
                .with_requested_fidelity(target)
                .with_effective_fidelity(target);
        }
        Ok(point)
    }

    /// Create a dyn-dispatched encode job with per-request
    /// [`EncodeParams`](crate::encode::EncodeParams) applied to a clone of this
    /// config.
    fn dyn_job_with(
        &self,
        params: &crate::encode::EncodeParams,
    ) -> Result<Box<dyn DynEncodeJob + 'static>, crate::encode::EncodeParamsError> {
        let policy = params.conflict_policy();
        if let Some(custom) = params.custom()
            && matches!(
                policy,
                crate::encode::ConflictPolicy::Strict | crate::encode::ConflictPolicy::PreferCustom
            )
        {
            return Err(crate::encode::EncodeParamsError::Custom(
                crate::encode::CustomParamsError::ForeignType {
                    actual_type: custom.type_name(),
                },
            ));
        }
        if params.generic_effort().is_some()
            && params.effort().is_some()
            && policy == crate::encode::ConflictPolicy::Strict
        {
            return Err(crate::encode::EncodeParamsError::Custom(
                crate::encode::CustomParamsError::Conflict {
                    axis: crate::encode::ResolutionAxis::Effort,
                    detail: "cannot set both generic_effort and algebraic effort under Strict",
                },
            ));
        }
        if let Some(effort) = params.effort() {
            effort.validate()?;
            return Err(crate::encode::EncodeParamsError::Effort(
                crate::encode::EffortError::Unsupported,
            ));
        }
        if let Some(dcx) = params.decode_complexity()
            && !matches!(
                dcx,
                crate::encode::DecodeComplexity::Normal
                    | crate::encode::DecodeComplexity::Unconstrained
            )
            && policy != crate::encode::ConflictPolicy::SnapToSupported
        {
            return Err(crate::encode::EncodeParamsError::DecodeComplexity(
                crate::encode::DecodeComplexityError::Unsupported,
            ));
        }
        if let Some(alpha_q) = params.alpha_quality() {
            if !alpha_q.is_finite() || !(0.0..=100.0).contains(&alpha_q) {
                return Err(crate::encode::EncodeParamsError::InvalidValue {
                    axis: crate::encode::ResolutionAxis::AlphaQuality,
                    detail: "alpha_quality must be finite and in 0.0..=100.0",
                });
            }
            if policy == crate::encode::ConflictPolicy::Strict {
                return Err(crate::encode::EncodeParamsError::UnsupportedKnob {
                    axis: crate::encode::ResolutionAxis::AlphaQuality,
                    detail: "default dyn encoder does not apply per-request alpha quality",
                });
            }
        }
        match params.fidelity() {
            Some(target) => Ok(self.try_fidelity_job(target)?),
            None => Ok(self.dyn_job()),
        }
    }

    /// Predict peak memory / time / core-scaling for encoding `image` on
    /// `compute` with per-request [`EncodeParams`](crate::encode::EncodeParams)
    /// applied to a clone of this config.
    fn estimate_encode_resources_with(
        &self,
        params: &crate::encode::EncodeParams,
        image: &ImageCharacteristics,
        compute: &ComputeEnvironment,
    ) -> Result<ResourceEstimate, crate::encode::EncodeParamsError> {
        let _ = self.resolve_operating_point_with(params, image)?;
        Ok(self.estimate_encode_resources(image, compute))
    }

    /// Static schema describing codec-specific custom parameters accepted by
    /// [`dyn_parse_custom_params`](Self::dyn_parse_custom_params).
    fn dyn_custom_param_schema(&self) -> &'static [crate::params::ParamDescriptor] {
        &[]
    }

    /// Validate and parse codec-specific custom keys from `map` into an erased
    /// [`CustomCodecParams`](crate::encode::CustomCodecParams) payload.
    fn dyn_parse_custom_params(
        &self,
        map: &crate::params::ParamMap,
    ) -> Result<
        Option<alloc::sync::Arc<dyn crate::encode::CustomCodecParams>>,
        crate::params::ParamParseError,
    > {
        map.validate_against_schema(self.dyn_custom_param_schema())?;
        Ok(None)
    }

    /// Parse a dynamic [`ParamMap`](crate::params::ParamMap) into validated
    /// [`EncodeParams`](crate::encode::EncodeParams) for this encoder's format
    /// under [`NamespacePolicy::RejectForeign`](crate::params::NamespacePolicy::RejectForeign).
    fn dyn_encode_params_from_map(
        &self,
        map: &crate::params::ParamMap,
    ) -> Result<crate::encode::EncodeParams, crate::encode::EncodeParamsError> {
        self.dyn_encode_params_from_map_with_policy(
            map,
            crate::params::NamespacePolicy::RejectForeign,
        )
    }

    /// Like [`dyn_encode_params_from_map`](Self::dyn_encode_params_from_map),
    /// with an explicit [`NamespacePolicy`](crate::params::NamespacePolicy).
    fn dyn_encode_params_from_map_with_policy(
        &self,
        map: &crate::params::ParamMap,
        policy: crate::params::NamespacePolicy,
    ) -> Result<crate::encode::EncodeParams, crate::encode::EncodeParamsError> {
        let split = crate::encode::EncodeParams::split_param_map_for_schema(
            map,
            Some(self.format()),
            self.dyn_custom_param_schema(),
            policy,
        )?;
        let mut params = split.standard().clone();
        if !split.custom().is_empty()
            && let Some(custom) = self.dyn_parse_custom_params(split.custom())?
        {
            params = params.with_custom_arc(custom);
        }
        Ok(params)
    }

    /// Clone this configuration with a dynamic [`ParamMap`](crate::params::ParamMap)
    /// parsed and atomically applied, returning a new boxed [`DynEncoderConfig`].
    fn dyn_with_param_map(
        &self,
        map: &crate::params::ParamMap,
    ) -> Result<Box<dyn DynEncoderConfig>, crate::encode::EncodeParamsError> {
        self.dyn_with_param_map_policy(map, crate::params::NamespacePolicy::RejectForeign)
    }

    /// Like [`dyn_with_param_map`](Self::dyn_with_param_map), with an explicit
    /// [`NamespacePolicy`](crate::params::NamespacePolicy).
    fn dyn_with_param_map_policy(
        &self,
        map: &crate::params::ParamMap,
        policy: crate::params::NamespacePolicy,
    ) -> Result<Box<dyn DynEncoderConfig>, crate::encode::EncodeParamsError> {
        let params = self.dyn_encode_params_from_map_with_policy(map, policy)?;
        self.dyn_with_params(&params)
    }

    /// Parse `map` and resolve the effective
    /// [`OperatingPoint`](crate::encode::OperatingPoint) for `image` in one
    /// transaction.
    fn resolve_operating_point_from_map(
        &self,
        map: &crate::params::ParamMap,
        image: &ImageCharacteristics,
    ) -> Result<crate::encode::OperatingPoint, crate::encode::EncodeParamsError> {
        let params = self.dyn_encode_params_from_map(map)?;
        let mut point = self.resolve_operating_point_with(&params, image)?;
        if let Ok(split) = crate::encode::EncodeParams::split_param_map_for_schema(
            map,
            Some(self.format()),
            self.dyn_custom_param_schema(),
            crate::params::NamespacePolicy::RejectForeign,
        ) && !split.ignored_foreign_namespaces().is_empty()
        {
            point =
                point.with_adjustment(crate::encode::ResolutionAdjustment::IgnoredUnsupported {
                    axis: crate::encode::ResolutionAxis::Custom,
                    detail: "ignored foreign format-namespaced parameter(s)",
                });
        }
        Ok(point)
    }
}

impl<C> DynEncoderConfig for C
where
    C: EncoderConfig + 'static,
    <C::Job as EncodeJob>::Enc: Send,
    <C::Job as EncodeJob>::RowEnc: Send,
{
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn format(&self) -> ImageFormat {
        C::format()
    }

    fn supported_pixel_formats(&self) -> &'static [PixelFormat] {
        C::supported_pixel_formats()
    }

    fn capabilities(&self) -> &'static EncodeCapabilities {
        C::capabilities()
    }

    fn estimate_encode_resources(
        &self,
        image: &ImageCharacteristics,
        compute: &ComputeEnvironment,
    ) -> ResourceEstimate {
        EncoderConfig::estimate_encode_resources(self, image, compute)
    }

    fn check_fidelity_target(
        &self,
        target: crate::encode::Fidelity,
    ) -> Result<(), crate::encode::FidelityTargetError> {
        EncoderConfig::check_fidelity_target(self, target)
    }

    fn try_fidelity_job(
        &self,
        target: crate::encode::Fidelity,
    ) -> Result<Box<dyn DynEncodeJob>, crate::encode::FidelityTargetError> {
        Ok(Box::new(EncodeJobShim::new(
            self.clone().try_with_fidelity(target)?.job(),
        )))
    }

    fn dyn_job(&self) -> Box<dyn DynEncodeJob + 'static> {
        Box::new(EncodeJobShim::new(self.clone().job()))
    }

    fn dyn_with_params(
        &self,
        params: &crate::encode::EncodeParams,
    ) -> Result<Box<dyn DynEncoderConfig>, crate::encode::EncodeParamsError> {
        Ok(Box::new(params.apply(self.clone())?))
    }

    fn dyn_supported_efforts(&self) -> crate::encode::EffortSupport {
        EncoderConfig::supported_efforts(self)
    }

    fn dyn_supported_efforts_with(
        &self,
        params: &crate::encode::EncodeParams,
    ) -> Result<crate::encode::EffortSupport, crate::encode::EncodeParamsError> {
        let config = params.apply(self.clone())?;
        Ok(EncoderConfig::supported_efforts(&config))
    }

    fn dyn_supported_decode_complexities(
        &self,
    ) -> alloc::borrow::Cow<'static, [crate::encode::DecodeComplexityOption]> {
        EncoderConfig::supported_decode_complexities(self)
    }

    fn dyn_supported_decode_complexities_with(
        &self,
        params: &crate::encode::EncodeParams,
    ) -> Result<
        alloc::borrow::Cow<'static, [crate::encode::DecodeComplexityOption]>,
        crate::encode::EncodeParamsError,
    > {
        let config = params.apply(self.clone())?;
        Ok(EncoderConfig::supported_decode_complexities(&config))
    }

    fn resolve_operating_point_with(
        &self,
        params: &crate::encode::EncodeParams,
        image: &ImageCharacteristics,
    ) -> Result<crate::encode::OperatingPoint, crate::encode::EncodeParamsError> {
        EncoderConfig::try_resolve_operating_point_with(self, params, image)
    }

    fn dyn_job_with(
        &self,
        params: &crate::encode::EncodeParams,
    ) -> Result<Box<dyn DynEncodeJob + 'static>, crate::encode::EncodeParamsError> {
        let config = params.apply(self.clone())?;
        Ok(Box::new(EncodeJobShim::new(config.job())))
    }

    fn estimate_encode_resources_with(
        &self,
        params: &crate::encode::EncodeParams,
        image: &ImageCharacteristics,
        compute: &ComputeEnvironment,
    ) -> Result<ResourceEstimate, crate::encode::EncodeParamsError> {
        let config = params.apply(self.clone())?;
        Ok(EncoderConfig::estimate_encode_resources(
            &config, image, compute,
        ))
    }

    fn dyn_custom_param_schema(&self) -> &'static [crate::params::ParamDescriptor] {
        EncoderConfig::custom_param_schema(self)
    }

    fn dyn_parse_custom_params(
        &self,
        map: &crate::params::ParamMap,
    ) -> Result<
        Option<alloc::sync::Arc<dyn crate::encode::CustomCodecParams>>,
        crate::params::ParamParseError,
    > {
        EncoderConfig::parse_custom_params(self, map)
    }

    fn dyn_encode_params_from_map(
        &self,
        map: &crate::params::ParamMap,
    ) -> Result<crate::encode::EncodeParams, crate::encode::EncodeParamsError> {
        EncoderConfig::encode_params_from_map(self, map)
    }

    fn dyn_encode_params_from_map_with_policy(
        &self,
        map: &crate::params::ParamMap,
        policy: crate::params::NamespacePolicy,
    ) -> Result<crate::encode::EncodeParams, crate::encode::EncodeParamsError> {
        EncoderConfig::encode_params_from_map_with_policy(self, map, policy)
    }

    fn dyn_with_param_map(
        &self,
        map: &crate::params::ParamMap,
    ) -> Result<Box<dyn DynEncoderConfig>, crate::encode::EncodeParamsError> {
        Ok(Box::new(self.clone().try_with_param_map(map)?))
    }

    fn dyn_with_param_map_policy(
        &self,
        map: &crate::params::ParamMap,
        policy: crate::params::NamespacePolicy,
    ) -> Result<Box<dyn DynEncoderConfig>, crate::encode::EncodeParamsError> {
        Ok(Box::new(
            self.clone().try_with_param_map_policy(map, policy)?,
        ))
    }

    fn resolve_operating_point_from_map(
        &self,
        map: &crate::params::ParamMap,
        image: &ImageCharacteristics,
    ) -> Result<crate::encode::OperatingPoint, crate::encode::EncodeParamsError> {
        let params = EncoderConfig::encode_params_from_map(self, map)?;
        let mut point = EncoderConfig::try_resolve_operating_point_with(self, &params, image)?;
        if let Ok(split) = crate::encode::EncodeParams::split_param_map_for_schema(
            map,
            Some(C::format()),
            EncoderConfig::custom_param_schema(self),
            crate::params::NamespacePolicy::RejectForeign,
        ) && !split.ignored_foreign_namespaces().is_empty()
        {
            point =
                point.with_adjustment(crate::encode::ResolutionAdjustment::IgnoredUnsupported {
                    axis: crate::encode::ResolutionAxis::Custom,
                    detail: "ignored foreign format-namespaced parameter(s)",
                });
        }
        Ok(point)
    }
}

#[cfg(test)]
mod row_encoder_dispatch_tests {
    use super::*;
    use crate::UnsupportedOperation;
    use crate::encode::{EncodePlan, OutputTiming};
    use crate::output_patch::OutputFinish;

    struct MinimalRowEnc {
        plan: EncodePlan,
    }

    impl MinimalRowEnc {
        fn new() -> Self {
            Self {
                plan: EncodePlan::rows(OutputTiming::AT_FINISH),
            }
        }
    }

    impl RowEncoder for MinimalRowEnc {
        type Error = UnsupportedOperation;

        fn reject(op: UnsupportedOperation) -> Self::Error {
            op
        }

        fn plan(&self) -> &EncodePlan {
            &self.plan
        }

        fn finish_output(self) -> Result<OutputFinish<EncodeOutput>, Self::Error> {
            Ok(OutputFinish::forward(EncodeOutput::new(
                alloc::vec::Vec::new(),
                ImageFormat::Png,
            )))
        }
    }

    impl DynRowEncoder for MinimalRowEnc {
        fn plan(&self) -> &EncodePlan {
            RowEncoder::plan(self)
        }

        fn finish_output(self: Box<Self>) -> Result<OutputFinish<EncodeOutput>, BoxedError> {
            RowEncoder::finish_output(*self).map_err(Into::into)
        }
    }

    struct NoFill;
    impl crate::encode::EncodeRows for NoFill {
        fn fill(
            &mut self,
            _: crate::encode::RowDemand<'_>,
        ) -> Result<(), crate::encode::RowFillError> {
            panic!("unsupported pull must never call the source")
        }
    }

    #[test]
    fn default_pull_and_push_refuse_before_source_for_typed_shim_and_direct_dyn() {
        let mut typed = MinimalRowEnc::new();
        assert_eq!(
            RowEncoder::pull_rows(&mut typed, &mut NoFill, Some(&crate::how_far::NoPulse)),
            Err(UnsupportedOperation::PullEncode)
        );
        let pixels = zenpixels::PixelBuf::new(1, 1, PixelFormat::RGB8_SRGB).unwrap();
        assert_eq!(
            RowEncoder::push_rows(&mut typed, pixels.as_view()),
            Err(UnsupportedOperation::RowLevelEncode)
        );
        for mut erased in [
            Box::new(RowEncoderShim(MinimalRowEnc::new())) as Box<dyn DynRowEncoder>,
            Box::new(MinimalRowEnc::new()) as Box<dyn DynRowEncoder>,
        ] {
            let error = erased
                .pull_rows(&mut NoFill, Some(&crate::how_far::NoPulse))
                .unwrap_err();
            assert_eq!(
                error.downcast_ref::<UnsupportedOperation>(),
                Some(&UnsupportedOperation::PullEncode)
            );
            let push_err = erased.push_rows(pixels.as_view()).unwrap_err();
            assert_eq!(
                push_err.downcast_ref::<UnsupportedOperation>(),
                Some(&UnsupportedOperation::RowLevelEncode)
            );
            assert!(erased.pending_output().is_empty());
            assert!(erased.finish().is_ok());
        }
    }
}

#[cfg(test)]
mod timing_dispatch_tests {
    use super::*;
    use crate::{
        UnsupportedOperation,
        animation::{FrameDuration, TimingQuantizer},
    };

    struct Timed {
        quantizer: TimingQuantizer,
        accepted: alloc::vec::Vec<u8>,
    }
    impl Timed {
        fn new() -> Self {
            Self {
                quantizer: TimingQuantizer::new(100, 255).unwrap(),
                accepted: alloc::vec::Vec::new(),
            }
        }
    }
    impl AnimationFrameEncoder for Timed {
        type Error = UnsupportedOperation;
        fn reject(op: UnsupportedOperation) -> Self::Error {
            op
        }
        fn push_frame(
            &mut self,
            pixels: PixelView<'_>,
            duration: FrameDuration,
            pulse: Option<&dyn crate::Pulse>,
        ) -> Result<FrameDuration, Self::Error> {
            let mut next = self.quantizer.clone();
            let encoded = next
                .quantize(duration)
                .map_err(|_| UnsupportedOperation::AnimationTiming)?;
            self.push_frame_exact(pixels, encoded, pulse)?;
            self.quantizer = next;
            Ok(encoded)
        }
        fn push_frame_exact(
            &mut self,
            _: PixelView<'_>,
            duration: FrameDuration,
            _: Option<&dyn crate::Pulse>,
        ) -> Result<(), Self::Error> {
            let ticks = duration
                .ticks_at(100)
                .ok()
                .and_then(|ticks| u8::try_from(ticks).ok())
                .ok_or(UnsupportedOperation::AnimationTiming)?;
            self.accepted.push(ticks);
            Ok(())
        }
        fn finish(self, _: Option<&dyn crate::Pulse>) -> Result<EncodeOutput, Self::Error> {
            Ok(EncodeOutput::new(self.accepted, ImageFormat::Gif))
        }
    }

    #[test]
    fn shim_preserves_actual_timing_errors_and_accepted_frame_sequence() {
        let buffer = zenpixels::PixelBuf::new(1, 1, PixelFormat::RGB8_SRGB).unwrap();
        let mut generic = Timed::new();
        let mut erased: Box<dyn DynAnimationFrameEncoder> =
            Box::new(AnimationFrameEncoderShim(Timed::new()));
        for _ in 0..9 {
            let duration = FrameDuration::new(1, 30).unwrap();
            assert_eq!(
                generic.push_frame_exact(buffer.as_view(), duration, None),
                Err(UnsupportedOperation::AnimationTiming)
            );
            let error = erased
                .push_frame_exact(buffer.as_view(), duration, None)
                .unwrap_err();
            assert_eq!(
                error.downcast_ref::<UnsupportedOperation>(),
                Some(&UnsupportedOperation::AnimationTiming)
            );
            assert_eq!(
                generic
                    .push_frame(buffer.as_view(), duration, None)
                    .unwrap(),
                erased.push_frame(buffer.as_view(), duration, None).unwrap()
            );
        }
        let exact = FrameDuration::new(1, 100).unwrap();
        generic
            .push_frame_exact(buffer.as_view(), exact, None)
            .unwrap();
        erased
            .push_frame_exact(buffer.as_view(), exact, None)
            .unwrap();
        assert_eq!(
            generic.finish(None).unwrap().data(),
            erased.finish(None).unwrap().data()
        );
    }
}

#[cfg(test)]
mod negotiated_output_tests {
    use super::*;
    use crate::encode::{EncodeDeclaration, EncodePlan, OutputTiming};
    use crate::output_patch::{OutputAccess, OutputFinish, Patch};

    struct Patching {
        plan: EncodePlan,
    }

    impl Patching {
        fn start(declaration: &EncodeDeclaration) -> Result<Self, crate::UnsupportedOperation> {
            if declaration.access != OutputAccess::SeekBack {
                return Err(crate::UnsupportedOperation::RowLevelEncode);
            }
            Ok(Self {
                plan: EncodePlan::rows(OutputTiming::AT_FINISH.with_patches()),
            })
        }
    }

    impl RowEncoder for Patching {
        type Error = crate::UnsupportedOperation;
        fn reject(op: Self::Error) -> Self::Error {
            op
        }
        fn plan(&self) -> &EncodePlan {
            &self.plan
        }
        fn finish_output(self) -> Result<OutputFinish<EncodeOutput>, Self::Error> {
            Ok(OutputFinish::new(
                EncodeOutput::new(alloc::vec![0], ImageFormat::Jpeg)
                    .with_extras(7u32)
                    .with_extension("qualified"),
                alloc::vec![Patch {
                    offset: 0,
                    bytes: alloc::vec![9]
                }],
            ))
        }
    }

    #[test]
    fn erased_row_encoder_forwards_negotiation_patches_and_output_metadata() {
        let forward_decl = EncodeDeclaration::new(1, 1, PixelFormat::RGB8_SRGB);
        assert!(Patching::start(&forward_decl).is_err());

        let seek_decl = forward_decl.with_access(OutputAccess::SeekBack);
        let encoder: Box<dyn DynRowEncoder> =
            Box::new(RowEncoderShim(Patching::start(&seek_decl).unwrap()));
        assert!(encoder.plan().timing.patches_at_finish());
        let finish = encoder.finish_output().unwrap();
        assert_eq!(finish.validate(0).unwrap(), 1);
        assert_eq!(finish.tail.extras::<u32>(), Some(&7));
        assert_eq!(finish.tail.extension(), "qualified");
        assert_eq!(finish.patches[0].bytes, [9]);
    }

    #[test]
    fn finish_refuses_when_patches_are_non_empty() {
        let seek_decl = EncodeDeclaration::new(1, 1, PixelFormat::RGB8_SRGB)
            .with_access(OutputAccess::SeekBack);
        let encoder: Box<dyn DynRowEncoder> =
            Box::new(RowEncoderShim(Patching::start(&seek_decl).unwrap()));
        let err = encoder.finish().unwrap_err();
        assert_eq!(
            err.downcast_ref::<crate::UnsupportedOperation>(),
            Some(&crate::UnsupportedOperation::FinishPatches)
        );
    }
}

#[cfg(test)]
mod pull_dispatch_tests {
    use super::*;
    use crate::encode::{
        EncodePlan, EncodeRows, OutputPhase, OutputTiming, PullProgress, RowDemand, RowFillError,
        SourcePasses,
    };
    use crate::output_patch::OutputFinish;
    use crate::{At, UnsupportedOperation};

    struct Pulling {
        plan: EncodePlan,
        pixels: [u8; 18],
        done: bool,
    }
    impl RowEncoder for Pulling {
        type Error = At<UnsupportedOperation>;
        fn reject(op: UnsupportedOperation) -> Self::Error {
            At::wrap(op)
        }
        fn plan(&self) -> &EncodePlan {
            &self.plan
        }
        fn pull_rows(
            &mut self,
            rows: &mut dyn EncodeRows,
            _: Option<&dyn crate::Pulse>,
        ) -> Result<PullProgress, Self::Error> {
            if self.done {
                return Ok(PullProgress::Done);
            }
            let view = PixelViewMut::new(&mut self.pixels, 2, 2, 9, &zenpixels::formats::RGB8_SRGB)
                .unwrap();
            rows.fill(
                RowDemand::new(2, 3, view)
                    .with_final_pass(true)
                    .with_label(7),
            )
            .map_err(|_| Self::reject(UnsupportedOperation::PullEncode))?;
            assert_eq!(
                self.pixels,
                [
                    1, 2, 3, 4, 5, 6, 165, 165, 165, 7, 8, 9, 10, 11, 12, 165, 165, 165
                ]
            );
            self.done = true;
            Ok(PullProgress::Filled)
        }
        fn finish_output(self) -> Result<OutputFinish<EncodeOutput>, Self::Error> {
            Err(Self::reject(UnsupportedOperation::PullEncode))
        }
    }
    struct Fill {
        calls: usize,
        fail: bool,
    }
    impl EncodeRows for Fill {
        fn fill(&mut self, mut demand: RowDemand<'_>) -> Result<(), RowFillError> {
            self.calls += 1;
            assert_eq!(
                (demand.pass, demand.first, demand.label, demand.final_pass),
                (2, 3, 7, true)
            );
            assert_eq!((demand.rows.width(), demand.rows.height()), (2, 2));
            if self.fail {
                return Err(RowFillError);
            }
            demand.rows.row_mut(0).copy_from_slice(&[1, 2, 3, 4, 5, 6]);
            demand
                .rows
                .row_mut(1)
                .copy_from_slice(&[7, 8, 9, 10, 11, 12]);
            Ok(())
        }
    }
    fn encoder() -> Pulling {
        Pulling {
            plan: EncodePlan::replay(
                SourcePasses::new(1, Some(1)).unwrap(),
                OutputTiming::AT_FINISH,
                OutputPhase::FinalPass,
            ),
            pixels: [165; 18],
            done: false,
        }
    }

    #[test]
    fn erased_pull_preserves_native_row_loan_and_progress() {
        let mut typed = encoder();
        let mut source = Fill {
            calls: 0,
            fail: false,
        };
        assert_eq!(
            typed
                .pull_rows(&mut source, Some(&crate::how_far::NoPulse))
                .unwrap(),
            PullProgress::Filled
        );
        assert_eq!(
            typed
                .pull_rows(&mut source, Some(&crate::how_far::NoPulse))
                .unwrap(),
            PullProgress::Done
        );
        assert_eq!(source.calls, 1);
        let mut erased: Box<dyn DynRowEncoder> = Box::new(RowEncoderShim(encoder()));
        assert_eq!(
            erased
                .pull_rows(&mut source, Some(&crate::how_far::NoPulse))
                .unwrap(),
            PullProgress::Filled
        );
        assert_eq!(
            erased
                .pull_rows(&mut source, Some(&crate::how_far::NoPulse))
                .unwrap(),
            PullProgress::Done
        );
        assert_eq!(source.calls, 2);
    }

    #[test]
    fn erased_pull_preserves_the_located_native_failure() {
        let mut erased: Box<dyn DynRowEncoder> = Box::new(RowEncoderShim(encoder()));
        let mut source = Fill {
            calls: 0,
            fail: true,
        };
        let error = erased
            .pull_rows(&mut source, Some(&crate::how_far::NoPulse))
            .unwrap_err();
        assert_eq!(source.calls, 1);
        let native = error
            .downcast_ref::<At<UnsupportedOperation>>()
            .expect("original located native error");
        assert_eq!(native.error(), &UnsupportedOperation::PullEncode);
    }
}

#[cfg(test)]
mod declared_encode_tests {
    use super::*;
    use crate::encode::{ColorCarriers, EncodeDeclaration, EncodePlan, OutputTiming};
    use crate::output_patch::OutputFinish;
    use crate::traits::Unsupported;
    use crate::{Cicp, UnsupportedOperation};
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use zenpixels::ColorSpace;

    struct Job(Arc<AtomicUsize>);
    impl EncodeJob for Job {
        type Error = UnsupportedOperation;
        type Enc = Declared;
        type RowEnc = DeclaredRow;
        type AnimationFrameEnc = Unsupported<UnsupportedOperation>;
        fn with_pulse(self, _: how_far::SharedPulse) -> Self {
            self
        }
        fn with_limits(self, _: ResourceLimits) -> Self {
            self
        }
        fn with_unfiltered_metadata(self, _: Metadata) -> Self {
            self
        }
        fn plan_encode(&self, declaration: &EncodeDeclaration) -> Result<EncodePlan, BoxedError> {
            // The effective job is retained; planning never constructs its encoder.
            assert_eq!(self.0.load(Ordering::Relaxed), 0);
            native_plan(declaration).map_err(|error| Box::new(error) as BoxedError)
        }
        fn encoder(self) -> Result<Declared, Self::Error> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(Declared)
        }
        fn row_encoder(self, declaration: &EncodeDeclaration) -> Result<DeclaredRow, Self::Error> {
            let plan = native_plan(declaration)?;
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(DeclaredRow { plan })
        }
        fn animation_frame_encoder(self) -> Result<Self::AnimationFrameEnc, Self::Error> {
            Err(UnsupportedOperation::AnimationEncode)
        }
    }

    fn native_plan(declaration: &EncodeDeclaration) -> Result<EncodePlan, UnsupportedOperation> {
        let p3 = ColorSpace::DISPLAY_P3;
        if declaration.pixel_format.color() != &p3 {
            return Err(UnsupportedOperation::PixelFormat);
        }
        assert_eq!(
            declaration.access,
            crate::output_patch::OutputAccess::SeekBack
        );
        Ok(EncodePlan::rows(OutputTiming::AT_FINISH.with_patches())
            .with_carriers(ColorCarriers::new(None, Some(Cicp::DISPLAY_P3))))
    }

    struct Declared;
    impl Encoder for Declared {
        type Error = UnsupportedOperation;
        fn reject(error: Self::Error) -> Self::Error {
            error
        }
        fn encode(self, _: PixelView<'_>) -> Result<EncodeOutput, Self::Error> {
            Err(UnsupportedOperation::RowLevelEncode)
        }
    }

    struct DeclaredRow {
        plan: EncodePlan,
    }
    impl RowEncoder for DeclaredRow {
        type Error = UnsupportedOperation;
        fn reject(error: Self::Error) -> Self::Error {
            error
        }
        fn plan(&self) -> &EncodePlan {
            &self.plan
        }
        fn finish_output(self) -> Result<OutputFinish<EncodeOutput>, Self::Error> {
            Err(UnsupportedOperation::RowLevelEncode)
        }
    }

    #[test]
    fn erased_preflight_retains_job_color_access_and_native_error() {
        let starts = Arc::new(AtomicUsize::new(0));
        let job: Box<dyn DynEncodeJob> = Box::new(EncodeJobShim::new(Job(starts.clone())));
        let declaration = EncodeDeclaration::new(16, 32, PixelFormat::RGB8_SRGB)
            .with_access(crate::output_patch::OutputAccess::SeekBack);
        let error = job.plan_encode(&declaration).unwrap_err();
        assert_eq!(
            error.downcast_ref::<UnsupportedOperation>(),
            Some(&UnsupportedOperation::PixelFormat)
        );
        let context = ColorSpace::DISPLAY_P3;
        let declaration = declaration.with_color(context).unwrap();
        let planned = job.plan_encode(&declaration).unwrap();
        assert_eq!(starts.load(Ordering::Relaxed), 0);
        let encoder = job.into_row_encoder(&declaration).unwrap();
        assert_eq!(starts.load(Ordering::Relaxed), 1);
        let observed = encoder.plan();
        planned.validate(&declaration).unwrap();
        planned.validate_started(observed).unwrap();
    }

    struct LegacyJob;
    impl EncodeJob for LegacyJob {
        type Error = UnsupportedOperation;
        type Enc = Unsupported<UnsupportedOperation>;
        type RowEnc = Unsupported<UnsupportedOperation>;
        type AnimationFrameEnc = Unsupported<UnsupportedOperation>;
        fn with_pulse(self, _: how_far::SharedPulse) -> Self {
            self
        }
        fn with_limits(self, _: ResourceLimits) -> Self {
            self
        }
        fn with_unfiltered_metadata(self, _: Metadata) -> Self {
            self
        }
        fn encoder(self) -> Result<Self::Enc, Self::Error> {
            panic!("must not construct")
        }
        fn row_encoder(
            self,
            _: &EncodeDeclaration,
        ) -> Result<Unsupported<UnsupportedOperation>, Self::Error> {
            Err(UnsupportedOperation::RowLevelEncode)
        }
        fn animation_frame_encoder(self) -> Result<Self::AnimationFrameEnc, Self::Error> {
            panic!("must not construct")
        }
    }

    #[test]
    fn defaults_refuse_planning_and_row_encoder_cleanly() {
        let declaration = EncodeDeclaration::new(1, 1, PixelFormat::RGB8_SRGB);
        let error = LegacyJob.plan_encode(&declaration).unwrap_err();
        assert_eq!(
            error.downcast_ref::<UnsupportedOperation>(),
            Some(&UnsupportedOperation::EncodePlanning)
        );
        assert!(matches!(
            LegacyJob.row_encoder(&declaration),
            Err(UnsupportedOperation::RowLevelEncode)
        ));
    }
}

#[cfg(test)]
#[path = "dyn_encoding/precision_tests.rs"]
mod precision_tests;

#[cfg(test)]
#[path = "dyn_encoding/job_erasure_tests.rs"]
mod job_erasure_tests;
