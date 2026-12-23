//! Type-erased single-image, streaming row, and animation encoder traits.

use crate::EncodeOutput;
use alloc::vec::Vec;

use zenpixels::{PixelFormat, PixelView, PixelViewMut};

/// Type-erased one-shot single-image encoder.
///
/// Accepts any pixel format at runtime via [`PixelView`] (type-erased).
/// The encoder dispatches internally based on the pixel format.
///
/// For streaming strip-by-strip or encoder-driven replay encoding, see
/// [`RowEncoder`] (created via [`EncodeJob::row_encoder`](crate::encode::EncodeJob::row_encoder))
/// or wrap any one-shot `Encoder` with [`BufferedRowEncoder`](crate::encode::BufferedRowEncoder).
pub trait Encoder: Sized {
    /// The codec-specific error type.
    type Error: core::error::Error + Send + Sync + 'static;

    /// Convert an [`UnsupportedOperation`](crate::UnsupportedOperation) into this
    /// encoder's error type.
    ///
    /// Used by default method implementations to report unsupported paths.
    fn reject(op: crate::UnsupportedOperation) -> Self::Error;

    /// Encode a complete image at once (consumes self).
    fn encode(self, pixels: PixelView<'_>) -> Result<EncodeOutput, Self::Error>;

    /// Encode a complete image at once, permitting destructive in-place
    /// modification of the caller's pixel buffer (consumes self).
    ///
    /// Hot-path entry point for callers that already own a mutable buffer
    /// (for example RGBA8/RGBX8/BGRA8 from an image pipeline) and will discard
    /// it after encoding. The encoder may mutate pixel bytes in-place for
    /// zero-allocation format adaptation (e.g. channel swizzle, alpha
    /// premultiplication, or filling opaque padding channels). Callers must
    /// not rely on the buffer contents after this call returns.
    ///
    /// The default delegates to [`encode()`](Encoder::encode) without mutating
    /// the buffer.
    fn encode_in_place(self, pixels: PixelViewMut<'_>) -> Result<EncodeOutput, Self::Error> {
        self.encode(pixels.as_view())
    }

    /// Encode a complete image, appending the encoded bytes into `out` and
    /// returning the number of bytes appended (consumes self).
    ///
    /// Existing bytes in `out` are preserved; clear `out` beforehand to reuse
    /// a pooled buffer across requests. Unlike [`encode`](Self::encode), `out`
    /// remains owned by the caller even on error (truncate `out` back to its
    /// prior length before reusing after a failure).
    ///
    /// Codecs that write straight into a caller-supplied `Vec<u8>` override
    /// this to avoid allocating a fresh output buffer per request. The default
    /// delegates to [`encode`](Self::encode) and copies into `out`.
    fn encode_into(self, pixels: PixelView<'_>, out: &mut Vec<u8>) -> Result<usize, Self::Error> {
        let output = self.encode(pixels)?;
        let bytes = output.data();
        out.extend_from_slice(bytes);
        Ok(bytes.len())
    }
}

/// Started row-level / streaming single-image encoder.
///
/// Created by [`EncodeJob::row_encoder`](crate::encode::EncodeJob::row_encoder)
/// with a complete [`EncodeDeclaration`](crate::encode::EncodeDeclaration)
/// upfront (width, height, pixel format, color space, exact depth, and
/// destination [`OutputAccess`](crate::output_patch::OutputAccess)).
///
/// Because declaration and validation happen at construction, every `RowEncoder`
/// is already started and exposes its committed [`EncodePlan`](crate::encode::EncodePlan)
/// through [`plan()`](Self::plan):
///
/// - When `plan().input` is [`InputRequirement::Rows`](crate::encode::InputRequirement::Rows),
///   push scanline strips via [`push_rows`](Self::push_rows) and drain encoded
///   bytes via [`pending_output`](Self::pending_output) /
///   [`consume_output`](Self::consume_output) / [`take_output`](Self::take_output),
///   then complete with [`finish_output`](Self::finish_output) (or [`finish`](Self::finish)).
/// - When `plan().input` is [`InputRequirement::Replay`](crate::encode::InputRequirement::Replay),
///   drive encoder-selected row passes via [`pull_rows`](Self::pull_rows) until
///   [`PullProgress::Done`](crate::encode::PullProgress::Done), draining pending
///   bytes between steps and completing with [`finish_output`](Self::finish_output).
///
/// After any error from `push_rows`, `pull_rows`, or `finish_output`, the encode
/// cannot complete: bytes already drained are a prefix of an incomplete stream,
/// so the caller must abort its transport.
///
/// Codecs that only support whole-frame encoding set `type RowEnc = Unsupported<Self::Error>`.
/// Callers that still want to push rows to any one-shot codec can wrap it with
/// [`BufferedRowEncoder`](crate::encode::BufferedRowEncoder).
pub trait RowEncoder: Sized {
    /// The codec-specific error type.
    type Error: core::error::Error + Send + Sync + 'static;

    /// Convert an [`UnsupportedOperation`](crate::UnsupportedOperation) into this
    /// encoder's error type.
    fn reject(op: crate::UnsupportedOperation) -> Self::Error;

    /// The effective [`EncodePlan`](crate::encode::EncodePlan) committed when
    /// this row encoder was constructed.
    ///
    /// Drivers compare this against any prior [`EncodeJob::plan_encode`](crate::encode::EncodeJob::plan_encode)
    /// result via [`EncodePlan::validate_started`](crate::encode::EncodePlan::validate_started)
    /// before reading source rows or publishing bytes.
    fn plan(&self) -> &crate::encode::EncodePlan;

    /// Suggested strip height for optimal row-level encoding.
    ///
    /// For JPEG, typically the MCU height (8 or 16 rows).
    /// For PNG, typically 1 (row-at-a-time filtering).
    ///
    /// Returns 0 if the codec has no preference.
    fn preferred_strip_height(&self) -> u32 {
        0
    }

    /// Push scanline rows incrementally (when `plan().input` is `InputRequirement::Rows`).
    ///
    /// Strips inherit the declaration's origin and HDR. Attached values must
    /// agree with it. See [`EncodeDeclaration::accepts_provenance`](crate::encode::EncodeDeclaration::accepts_provenance).
    /// A fully buffered encoder may also adopt both from the first nonempty
    /// strip if pixel metadata was omitted and no header or mode depends on it
    /// yet. Later additions or changes must fail before accepting any strip
    /// bytes. Local sample claims never establish facts about the whole image.
    ///
    /// Default returns [`UnsupportedOperation::RowLevelEncode`](crate::UnsupportedOperation::RowLevelEncode).
    fn push_rows(&mut self, _rows: PixelView<'_>) -> Result<(), Self::Error> {
        Err(Self::reject(crate::UnsupportedOperation::RowLevelEncode))
    }

    /// Push a borrowed packed or native primary-planar strip without materializing RGB.
    /// Packed-only encoders automatically route packed strips to `push_rows` and
    /// refuse primary planes before changing state. No color conversion is implicit.
    fn push_strip(&mut self, strip: zenpixels::Strip<'_>) -> Result<(), Self::Error> {
        match strip {
            zenpixels::Strip::Planar(planar) => self.push_planar(planar),
            packed => self.push_rows(
                packed
                    .into_pixel_view()
                    .ok_or_else(|| Self::reject(crate::UnsupportedOperation::PixelFormat))?,
            ),
        }
    }

    /// Push native primary planes, retaining sampling, strides and color interpretation.
    /// Default refuses; codecs supporting native planes override this method.
    fn push_planar(&mut self, _planes: zenpixels::PlanarView<'_>) -> Result<(), Self::Error> {
        Err(Self::reject(crate::UnsupportedOperation::PixelFormat))
    }

    /// Push scanline rows incrementally, permitting destructive in-place
    /// modification of the caller's strip buffer.
    ///
    /// Hot-path entry point for callers and sinks that own a mutable strip
    /// buffer and will overwrite or discard it after this call returns (for
    /// example in-place channel swizzle, alpha premultiplication, or opaque
    /// padding fill). Callers must not rely on the buffer contents after this
    /// call returns.
    ///
    /// Default delegates to [`push_rows`](Self::push_rows) without mutating
    /// the buffer.
    fn push_rows_in_place(&mut self, rows: PixelViewMut<'_>) -> Result<(), Self::Error> {
        self.push_rows(rows.as_view())
    }

    /// Advance an admitted encoder-driven row plan by at most one source fill
    /// (when `plan().input` is `InputRequirement::Replay`).
    ///
    /// `Filled` requires exactly one successful fill; `Done` requires none and
    /// complete pass coverage. Do not mix this protocol with `push_rows`.
    /// `None` adds no per-call control; the encoder must still honor retained
    /// job cancellation, including when `Some(NoPulse)` is supplied.
    ///
    /// Default refuses without calling the source or changing encoder state.
    fn pull_rows(
        &mut self,
        _rows: &mut dyn crate::encode::EncodeRows,
        _pulse: Option<&dyn crate::Pulse>,
    ) -> Result<crate::encode::PullProgress, Self::Error> {
        Err(Self::reject(crate::UnsupportedOperation::PullEncode))
    }

    /// Encoded bytes ready to send, not yet consumed.
    ///
    /// Encoders whose [`plan`](Self::plan) reports a streaming
    /// [`OutputTiming`](crate::encode::OutputTiming) fill this as rows arrive;
    /// a driver writes it out and calls [`consume_output`](Self::consume_output),
    /// keeping output memory bounded. [`finish_output`](Self::finish_output)
    /// returns only the bytes not consumed. Default: empty.
    fn pending_output(&self) -> &[u8] {
        &[]
    }

    /// Mark the first `n` bytes of [`pending_output`](Self::pending_output)
    /// as sent. An `n` larger than the pending length marks all of it.
    /// Default: no-op.
    fn consume_output(&mut self, n: usize) {
        let _ = n;
    }

    /// Append every pending byte to `into` and consume it: the same as
    /// copying [`pending_output`](Self::pending_output) and calling
    /// [`consume_output`](Self::consume_output) with its length.
    ///
    /// An encoder that keeps its output in an
    /// [`OutputBuffer`](crate::encode::OutputBuffer) overrides this with
    /// [`OutputBuffer::take_into`](crate::encode::OutputBuffer::take_into),
    /// so a driver that passes an empty vector receives the encoder's
    /// allocation without a copy. Default: copies.
    fn take_output(&mut self, into: &mut Vec<u8>) {
        let pending = self.pending_output();
        let n = pending.len();
        into.extend_from_slice(pending);
        self.consume_output(n);
    }

    /// Complete encoding, returning remaining tail bytes and any ordered finish
    /// patches for seek-back destinations.
    ///
    /// Forward-only encoders return `Ok(OutputFinish::forward(output))`.
    fn finish_output(self) -> Result<crate::output_patch::OutputFinish<EncodeOutput>, Self::Error>;

    /// Complete a forward-only row encode, refusing if finish patches would be
    /// discarded.
    fn finish(self) -> Result<EncodeOutput, Self::Error> {
        let finished = self.finish_output()?;
        if !finished.patches.is_empty() {
            return Err(Self::reject(crate::UnsupportedOperation::FinishPatches));
        }
        Ok(finished.tail)
    }
}

/// Full-frame animation encoder.
///
/// Accepts composited full-canvas frames and handles format-specific
/// optimization (disposal, blending, sub-canvas extraction) internally.
///
/// The encoder accepts [`PixelView`] frames at runtime — the pixel
/// descriptor must be consistent across all frames.
///
/// Loop count is set on the [`EncodeJob`](super::EncodeJob) before
/// creating this encoder, because formats write the loop count before
/// frame data.
///
/// # Cooperative cancellation
///
/// Each method takes an `Option<&dyn crate::Pulse>` token for cooperative
/// cancellation. Because `AnimationFrameEnc: 'static`, the encoder cannot
/// borrow the job's pulse token. Instead, the caller passes a pulse
/// token per call. Codecs that also stored an owned pulse at
/// construction time can combine the two with [`how_far::WithStop`].
/// Pass `None` when cancellation is not needed.
pub trait AnimationFrameEncoder: Sized {
    /// The codec-specific error type.
    type Error: core::error::Error + Send + Sync + 'static;

    /// Convert an [`UnsupportedOperation`](crate::UnsupportedOperation) into this
    /// encoder's error type. Used by default method implementations.
    fn reject(op: crate::UnsupportedOperation) -> Self::Error;

    /// Declare the animation before the first frame: its canvas, the
    /// descriptor frames will arrive in, and how many frames will follow
    /// when the caller knows. Returns when this encoder's bytes will become
    /// available.
    ///
    /// The animation counterpart of [`EncodeJob::row_encoder`](crate::encode::EncodeJob::row_encoder), with the same rules
    /// counted in frames:
    ///
    /// - **Declaration.** A canvas the encoder would refuse, `begin`
    ///   refuses, before any frame moves. A second `begin` is an error, and a
    ///   failed `begin` leaves the encoder unchanged. With `frame_count`
    ///   given, finishing after a different number of frames is an error.
    ///   Some formats write the frame count first (APNG's `acTL`) and can
    ///   stream only when it is given.
    /// - **Lag.** A streaming lag counts pushed frames, and a frame is done
    ///   once its bytes are in [`pending_output`](Self::pending_output).
    ///   With `frame_count` given, the lag is below it.
    /// - **Bytes.** Draining changes memory, never output. `begin` may change
    ///   framing (where chunks break), never pixels, timing, or quality
    ///   configuration.
    /// - **Errors.** After an error from `begin`, a push or `finish`, the
    ///   animation cannot complete; a driver that has sent bytes aborts its
    ///   transport.
    ///
    /// Calling `begin` is optional; without it, encoders behave as before.
    ///
    /// Default: accepts the declaration and reports
    /// [`AnimationOutputTiming::AT_FINISH`](crate::encode::AnimationOutputTiming::AT_FINISH).
    fn begin(
        &mut self,
        width: u32,
        height: u32,
        descriptor: PixelFormat,
        frame_count: Option<u32>,
    ) -> Result<crate::encode::AnimationOutputTiming, Self::Error> {
        let _ = (width, height, descriptor, frame_count);
        Ok(crate::encode::AnimationOutputTiming::AT_FINISH)
    }

    /// Encoded bytes ready to send, not yet consumed; see
    /// [`RowEncoder::pending_output`]. Default: empty.
    fn pending_output(&self) -> &[u8] {
        &[]
    }

    /// Mark the first `n` bytes of [`pending_output`](Self::pending_output)
    /// as sent, clamped to its length. Default: no-op.
    fn consume_output(&mut self, n: usize) {
        let _ = n;
    }

    /// Append every pending byte to `into` and consume it; see
    /// [`RowEncoder::take_output`]. Default: copies.
    fn take_output(&mut self, into: &mut Vec<u8>) {
        let pending = self.pending_output();
        let n = pending.len();
        into.extend_from_slice(pending);
        self.consume_output(n);
    }

    /// Push a complete full-canvas frame using the destination's timing resolution.
    ///
    /// Returns the actual encoded [`FrameDuration`](crate::animation::FrameDuration)
    /// so rounding is observable. Codecs retain cumulative rounding error rather
    /// than rounding each frame in isolation. Zero is not clamped to a player
    /// minimum. Field overflow and unsupported zero-duration frames remain
    /// errors. A failure must not advance timing state.
    ///
    /// Use [`FrameDuration::from_millis`](crate::animation::FrameDuration::from_millis)
    /// for whole-millisecond durations, or [`Self::push_frame_exact`] to forbid
    /// rounding. Pass `None` if cancellation is not needed.
    fn push_frame(
        &mut self,
        pixels: PixelView<'_>,
        duration: crate::animation::FrameDuration,
        pulse: Option<&dyn crate::Pulse>,
    ) -> Result<crate::animation::FrameDuration, Self::Error>;

    /// Push a frame with its exact encoded source duration.
    ///
    /// Implementations must represent this duration exactly or reject it before
    /// accepting the frame. They must not round, clamp a minimum, saturate, or
    /// wrap the format's timing field. Zero remains zero when supported by the
    /// format; JXL display helpers and codecs requiring positive durations can
    /// reject it. The default rejects rather than silently quantizing.
    fn push_frame_exact(
        &mut self,
        _pixels: PixelView<'_>,
        _duration: crate::animation::FrameDuration,
        _pulse: Option<&dyn crate::Pulse>,
    ) -> Result<(), Self::Error> {
        Err(Self::reject(crate::UnsupportedOperation::AnimationTiming))
    }

    /// Finalize animation. Returns the encoded bytes not already consumed
    /// through [`pending_output`](Self::pending_output).
    ///
    /// Pass `None` if cancellation is not needed.
    fn finish(self, pulse: Option<&dyn crate::Pulse>) -> Result<EncodeOutput, Self::Error>;
}
