//! Decode execution traits: one-shot, streaming, and animation.

use crate::output::{AnimationFrame, OwnedAnimationFrame};
use crate::sink::SinkError;
use crate::{DecodeOutput, ImageInfo, OutputInfo};

use zenpixels::PixelView;

/// Single-image decode. Returns owned pixels.
///
/// Created by [`DecodeJob::decoder()`](super::DecodeJob::decoder) with input
/// data and format preferences already bound.
pub trait Decode: Sized {
    /// The codec-specific error type.
    type Error: core::error::Error + Send + Sync + 'static;

    /// Optionally establish the configured decoder's exact output descriptor.
    ///
    /// Called before decoding when an application requires a descriptor. `None`
    /// means early facts are unavailable; decoding remains usable and its actual
    /// output must still be checked. `Some` describes this retained decoder,
    /// including bound preferences and metadata that affects sample interpretation.
    /// It is not an unconfigured header prediction or a capability advertisement.
    ///
    /// Preparation may inspect input and retain metadata, but must not allocate
    /// an output raster or perform pixel/coefficient reconstruction. This is not
    /// a whole-operation memory bound. Native errors retain their original type;
    /// retained cancellation controls apply. The default does no work.
    fn prepare_output(&mut self) -> Result<Option<zenpixels::PixelFormat>, Self::Error> {
        Ok(None)
    }

    /// Decode to owned pixels.
    ///
    /// Input data and format preferences were bound when the decoder
    /// was created via [`DecodeJob::decoder()`](super::DecodeJob::decoder).
    fn decode(self) -> Result<DecodeOutput, Self::Error>;
}

/// Streaming scanline-batch decode.
///
/// The decoder yields strips of scanlines at whatever height it prefers:
/// MCU height for JPEG, full image for simple formats, single scanline
/// for PNG, etc. The caller pulls batches until `None` is returned.
///
/// Created by [`DecodeJob::streaming_decoder()`](super::DecodeJob::streaming_decoder)
/// with input data and format preferences already bound.
///
/// # Usage
///
/// ```text
/// let job = config.job();
/// let info = job.output_info(data)?;
/// let mut dec = job.streaming_decoder(data, &[])?;
/// while let Some((y, strip)) = dec.next_batch()? {
///     // process strip.height() scanlines starting at row y
/// }
/// ```
pub trait StreamingDecode {
    /// The codec-specific error type.
    type Error: core::error::Error + Send + Sync + 'static;

    /// Pull the next batch of scanlines.
    ///
    /// Returns `Ok(Some((y, strip)))` with the row offset and pixel data,
    /// or `Ok(None)` when the image is fully decoded.
    ///
    /// Format preferences were bound at construction. The format remains
    /// consistent across all batches.
    fn next_batch(&mut self) -> Result<Option<(u32, PixelView<'_>)>, Self::Error>;

    /// Lend the next packed or native primary-planar strip. Borrowed pixels
    /// remain valid until the next mutable decoder operation. Packed codecs
    /// inherit a zero-copy adapter over `next_batch`.
    fn next_strip(&mut self) -> Result<Option<zenpixels::StripEntry<'_>>, Self::Error> {
        self.next_batch().map(|batch| {
            batch.map(|(start_y, pixels)| zenpixels::StripEntry {
                start_y,
                // A PixelView is already a validated contiguous strided fragment.
                strip: zenpixels::Strip::Packed(
                    pixels.bands().next().expect("contiguous PixelView"),
                ),
            })
        })
    }

    /// Image metadata, available after construction.
    fn info(&self) -> &ImageInfo;
}

/// Full-frame composited animation decode.
///
/// The decoder composites internally (handling disposal, blending,
/// sub-canvas positioning, reference slots, etc.) and yields
/// full-canvas frames ready for display.
///
/// Created by [`DecodeJob::animation_frame_decoder()`](super::DecodeJob::animation_frame_decoder)
/// with input data and format preferences already bound.
///
/// # Frame index
///
/// Frame indices are 0-based and count only displayed frames. Internal
/// compositing helper frames (e.g. JXL zero-duration frames) are consumed
/// internally and never yielded.
///
/// # Borrowed vs owned
///
/// [`render_next_frame()`](AnimationFrameDecoder::render_next_frame) returns a
/// [`AnimationFrame`] that borrows the decoder's internal canvas — zero-copy
/// but invalidated by the next call.
/// [`render_next_frame_owned()`](AnimationFrameDecoder::render_next_frame_owned)
/// copies to an [`OwnedAnimationFrame`] for independent ownership.
///
/// # Cooperative cancellation
///
/// Each render method takes an `Option<&dyn crate::Pulse>` token for cooperative
/// cancellation. The codec checks this token periodically during decode
/// and returns early with [`StopReason`](enough::StopReason) if
/// cancellation is requested.
///
/// Because `AnimationFrameDec: 'static`, the decoder cannot borrow the
/// job's pulse token. Instead, the caller passes a pulse token per call.
/// Codecs that also stored an owned [`SharedPulse`](crate::SharedPulse) at
/// construction time can combine the two with [`how_far::WithStop`].
/// Pass `None` when cancellation is not needed.
pub trait AnimationFrameDecoder: Sized {
    /// The codec-specific error type.
    type Error: core::error::Error + Send + Sync + 'static;

    /// Wrap a [`SinkError`] into this decoder's error type.
    ///
    /// Used by default implementations of sink-based methods. Mirrors
    /// the [`reject`](crate::encode::Encoder::reject) pattern on encoders.
    ///
    /// A typical implementation:
    ///
    /// ```rust,ignore
    /// fn wrap_sink_error(err: SinkError) -> Self::Error {
    ///     MyError::Sink(err) // or MyError::External(err.to_string())
    /// }
    /// ```
    fn wrap_sink_error(err: SinkError) -> Self::Error;

    /// Image metadata, available after construction.
    fn info(&self) -> &ImageInfo;

    /// Number of frames, if known without decoding.
    fn frame_count(&self) -> Option<u32> {
        None
    }

    /// Animation loop count from the container.
    ///
    /// - `Some(0)` = loop forever
    /// - `Some(n)` = play exactly `n` times in total, including the first play
    /// - `None` = unknown or not specified
    ///
    /// GIF's positive native repeat count must be incremented when exposed here.
    fn loop_count(&self) -> Option<u32> {
        None
    }

    /// Render the next composited full-canvas frame.
    ///
    /// Returns `Ok(Some(frame))` with the composited frame borrowing the
    /// decoder's internal canvas, or `Ok(None)` when all frames are consumed.
    ///
    /// The returned [`AnimationFrame`] borrows the decoder's canvas buffer.
    /// Calling this method again invalidates the previous frame.
    ///
    /// Pass `None` if cancellation is not needed.
    fn render_next_frame(
        &mut self,
        pulse: Option<&dyn crate::Pulse>,
    ) -> Result<Option<AnimationFrame<'_>>, Self::Error>;

    /// Render the next frame as an owned copy.
    ///
    /// Default implementation calls [`render_next_frame()`](AnimationFrameDecoder::render_next_frame)
    /// and copies the pixel data. Codecs that produce owned data natively
    /// may override for efficiency. The default consumes the frame even if the
    /// subsequent pixel copy fails.
    ///
    /// Pass `None` if cancellation is not needed.
    fn render_next_frame_owned(
        &mut self,
        pulse: Option<&dyn crate::Pulse>,
    ) -> Result<Option<OwnedAnimationFrame>, Self::Error> {
        match self.render_next_frame(pulse)? {
            Some(frame) => frame
                .try_to_owned_frame()
                .map(Some)
                .map_err(|error| Self::wrap_sink_error(alloc::boxed::Box::new(error))),
            None => Ok(None),
        }
    }

    /// Render the next frame directly into a caller-owned sink (push model).
    ///
    /// Returns `Ok(Some(info))` with frame metadata, or `Ok(None)` when
    /// all frames are consumed.
    ///
    /// Codecs with native row streaming should write directly into the sink.
    /// Codecs that render to an internal canvas should call
    /// [`zencodec::helpers::copy_frame_to_sink()`](crate::helpers::copy_frame_to_sink) as a fallback.
    ///
    /// Pass `None` if cancellation is not needed.
    fn render_next_frame_to_sink(
        &mut self,
        pulse: Option<&dyn crate::Pulse>,
        sink: &mut dyn crate::DecodeRowSink,
    ) -> Result<Option<OutputInfo>, Self::Error>;
}

/// Adapt a streaming decoder to the zenpixels lending source protocol.
/// The caller supplies the complete negotiated raster declaration before rows arrive.
/// Native-planar decoders override `StreamingDecode::next_strip`.
pub struct DecoderStrips<D> {
    decoder: D,
    declaration: zenpixels::FrameInfo<'static>,
}
impl<D: StreamingDecode> DecoderStrips<D> {
    /// Bind a decoder and its negotiated frame declaration, without pixel allocation.
    pub fn new(decoder: D, declaration: zenpixels::FrameInfo<'static>) -> Self {
        Self {
            decoder,
            declaration,
        }
    }
    /// Borrow the retained decoder.
    pub fn decoder(&self) -> &D {
        &self.decoder
    }
    /// Mutably borrow the retained decoder.
    pub fn decoder_mut(&mut self) -> &mut D {
        &mut self.decoder
    }
    /// Borrow the negotiated frame declaration.
    pub fn declaration(&self) -> &zenpixels::FrameInfo<'static> {
        &self.declaration
    }
    /// Recover the retained decoder.
    pub fn into_inner(self) -> D {
        self.decoder
    }
}
impl<D: StreamingDecode> zenpixels::StripSource for DecoderStrips<D> {
    type Error = D::Error;
    fn info(&self) -> zenpixels::FrameInfo<'_> {
        self.declaration.clone()
    }
    fn next_strip(&mut self) -> Result<Option<zenpixels::StripEntry<'_>>, Self::Error> {
        self.decoder.next_strip()
    }
}
