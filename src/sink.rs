//! Zero-copy row sink for streaming decode.
//!
//! [`DecodeRowSink`] lets the caller own the output buffer while the codec
//! writes decoded pixels directly into it — no intermediate allocation.
//!
//! # Usage
//!
//! ```text
//! let job = config.job();
//! let info = job.output_info(data)?;
//! let desc = info.descriptor();
//!
//! // Set up sink with known dimensions and format
//! let mut sink = MySink::new(info.width(), info.height(), desc);
//! job.push_decoder(data, &mut sink, &[])?;
//! ```
//!
//! # Lifecycle
//!
//! 1. [`begin()`](DecodeRowSink::begin) — called once with total dimensions
//!    and pixel format. The sink can pre-allocate and validate.
//! 2. [`provide_next_buffer()`](DecodeRowSink::provide_next_buffer) — called
//!    once per strip, in top-to-bottom order (`y` increases monotonically).
//!    The codec writes into the returned [`PixelViewMut`] via `row_mut()`.
//! 3. [`finish()`](DecodeRowSink::finish) — called once after the last strip
//!    has been fully written. The sink can flush or finalize.
//!
//! `begin()` and `finish()` have default no-op implementations. Minimal
//! sinks only need to implement `provide_next_buffer()`.

use alloc::boxed::Box;

use zenpixels::{ColorOrigin, HdrMetadata, PixelFormat, PixelView, PixelViewMut, SampleClaims};

/// Boxed error type for sink failures.
pub type SinkError = Box<dyn core::error::Error + Send + Sync>;

/// Physical delivery admitted by an explicit deferred-color sink lifecycle.
///
/// Samples are final; their color meaning and source provenance are unresolved.
/// This is independent of progressive sample refinement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DeferredColorDelivery {
    /// Packed rows or direct packed buffer loans.
    Packed,
    /// Native planar strips with their separately validated physical grid.
    NativePlanar,
}

/// Location and size of a horizontal strip requested from a [`DecodeRowSink`].
///
/// Using a named struct avoids swapping `width` and `height` across sink
/// implementations and call sites.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RowStrip {
    /// Starting row index (top row of this strip, 0-based).
    pub y: u32,
    /// Width of the strip in pixels.
    pub width: u32,
    /// Number of rows in this strip.
    pub height: u32,
}

impl RowStrip {
    /// Construct a strip request at row `y` with `width` pixels and `height` rows.
    #[inline]
    pub const fn new(y: u32, width: u32, height: u32) -> Self {
        Self { y, width, height }
    }

    /// Return the strip's `(width, height)` as [`StripDimensions`].
    #[inline]
    pub const fn dimensions(self) -> StripDimensions {
        StripDimensions {
            width: self.width,
            height: self.height,
        }
    }
}

/// Width and row count of a strip whose starting row `y` is carried in
/// [`BatchMeta`](crate::decode::BatchMeta).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StripDimensions {
    /// Width of the strip in pixels.
    pub width: u32,
    /// Number of rows in this strip.
    pub height: u32,
}

impl StripDimensions {
    /// Construct strip dimensions of `width` pixels by `height` rows.
    #[inline]
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    /// Combine with a starting row `y` into a [`RowStrip`].
    #[inline]
    pub const fn at_row(self, y: u32) -> RowStrip {
        RowStrip {
            y,
            width: self.width,
            height: self.height,
        }
    }
}

/// Evidence and provenance for the active samples of one decoded strip.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct RowMetadata {
    /// Properties proven for the samples being delivered.
    pub claims: SampleClaims,
    /// Source color carriers, independent of the current image spec.
    pub origin: Option<ColorOrigin>,
    /// Descriptive HDR metadata.
    pub hdr: HdrMetadata,
}

impl RowMetadata {
    /// Snapshot evidence and provenance before borrowing a sink buffer.
    pub fn from_view(view: &PixelView<'_>) -> Self {
        Self {
            claims: view.attached_claims(),
            origin: view
                .origin()
                .filter(|origin| **origin != ColorOrigin::assumed())
                .cloned(),
            hdr: view.hdr(),
        }
    }

    /// Merge evidence for distinct strips of one image.
    ///
    /// Both strips must agree on provenance and HDR. Depth selects a common
    /// grid containing both strips' grids and falls back to storage depth when
    /// no shallower common grid exists.
    pub fn merge(&mut self, other: &Self) -> Result<(), SinkError> {
        if self.origin != other.origin || self.hdr != other.hdr {
            return Err("strips disagree on provenance or HDR metadata".into());
        }
        self.claims.depth = self
            .claims
            .depth
            .zip(other.claims.depth)
            .and_then(|(a, b)| crate::sample::ExactDepth::union_disjoint_regions(a, b));
        self.claims.float = self.claims.float.intersect(other.claims.float);
        self.claims.all_opaque &= other.claims.all_opaque;
        self.claims.all_grayscale &= other.claims.all_grayscale;
        self.claims.binary_alpha &= other.claims.binary_alpha;
        Ok(())
    }

    /// Attach the metadata to the unchanged samples copied into this view.
    pub fn attach<'a>(&'a self, view: PixelView<'a>) -> PixelView<'a> {
        let view = view.with_assumed_claims(self.claims).with_hdr(self.hdr);
        match &self.origin {
            Some(origin) => view.with_origin(origin),
            None => view,
        }
    }

    /// Attach the metadata after all writes to the unchanged samples.
    pub fn attach_owned(self, mut buffer: zenpixels::PixelBuf) -> zenpixels::PixelBuf {
        buffer.assume_claims(self.claims);
        buffer = buffer.with_hdr(self.hdr);
        if let Some(origin) = self.origin {
            buffer = buffer.with_origin(origin);
        }
        buffer
    }
}

/// Receives decoded rows during streaming decode.
///
/// The codec calls [`begin`](DecodeRowSink::begin) once, then
/// [`provide_next_buffer`](DecodeRowSink::provide_next_buffer) for each strip
/// of rows. The codec writes decoded pixels directly into the returned
/// [`PixelViewMut`], then requests the next strip. After the last strip
/// is written, the codec calls [`finish`](DecodeRowSink::finish).
///
/// The sink controls the stride — it can return tightly-packed buffers
/// (stride = width × bpp) or SIMD-aligned buffers (stride padded to 64 bytes).
/// The codec respects whatever stride the `PixelViewMut` carries.
///
/// # Failure
///
/// Any method can return `Err(...)` to signal the decoder should stop (e.g.,
/// the sink has been cancelled, the format is incompatible, or the sink
/// can't accommodate this strip). The decoder propagates the error.
///
/// # Object safety
///
/// This trait is object-safe. Use `&mut dyn DecodeRowSink` in generic code.
///
/// # Example implementation
///
/// ```
/// use zencodec::decode::{DecodeRowSink, RowStrip};
/// use zenpixels::{PixelFormat, PixelViewMut, FormatCow};
///
/// struct CollectSink {
///     buf: Vec<u8>,
/// }
///
/// impl DecodeRowSink for CollectSink {
///     fn provide_next_buffer(
///         &mut self,
///         strip: RowStrip,
///         format: &PixelFormat,
///     ) -> Result<PixelViewMut<'_>, Box<dyn core::error::Error + Send + Sync>> {
///         let bpp = format.layout().bytes_per_pixel();
///         let stride = strip.width as usize * bpp;
///         let needed = strip.height as usize * stride;
///         self.buf.resize(needed, 0);
///         Ok(PixelViewMut::new_with_format_cow(
///             &mut self.buf,
///             strip.width,
///             strip.height,
///             stride,
///             FormatCow::from_owned(format.clone()),
///         )
///         .expect("buffer sized correctly"))
///     }
/// }
/// ```
pub trait DecodeRowSink {
    /// Called once before the first strip with total output dimensions
    /// and pixel format.
    ///
    /// The sink can use this to:
    /// - Pre-allocate buffers with known total dimensions
    /// - Reject incompatible formats early, before decode work is done
    /// - Initialize processing state
    ///
    /// Return `Err(...)` to abort the decode. Default: no-op.
    fn begin(&mut self, _width: u32, _height: u32, _format: PixelFormat) -> Result<(), SinkError> {
        Ok(())
    }

    /// Admit final samples whose color meaning is not yet authoritative.
    ///
    /// Called before any ordinary begin, sample delivery or output. The header
    /// snapshot is provisional: absence of a carrier does not prove final
    /// absence, completeness, or container-wide inventory. The format must
    /// describe the physical storage without asserting unresolved primaries,
    /// transfer or ICC. Native planes must retain their explicit physical grid.
    ///
    /// Ok(false) declines with no effects, including no allocation commitment,
    /// encoder startup, loan or implicit begin. Err is a terminal sink failure,
    /// never permission to retry another route. Only Ok(true) starts this
    /// lifecycle; no ordinary begin follows it.
    ///
    /// After acceptance, existing row/strip methods deliver final sample values
    /// using the unchanged provisional descriptor, without provisional source
    /// color claims in RowMetadata. Completion uses finish_deferred_color,
    /// replacing ordinary finish, before Done. Geometry, layout, packing,
    /// alpha, sampling and range cannot change at completion. Only color
    /// meaning/provenance may change; no already-delivered sample may change.
    ///
    /// Sinks and policy/transforming wrappers decline by default. Admission
    /// must never be forwarded implicitly through an uninterpreting wrapper.
    fn begin_deferred_color(
        &mut self,
        _width: u32,
        _height: u32,
        _delivery: DeferredColorDelivery,
        _provisional_format: PixelFormat,
        _header_info: &crate::ImageInfo,
    ) -> Result<bool, SinkError> {
        Ok(false)
    }

    /// Finalize an accepted deferred-color lifecycle with authoritative facts.
    ///
    /// The output format describes the delivered samples; info supplies final
    /// primary-image source metadata, which can differ from current color after
    /// an explicit conversion. Neither argument certifies complete container
    /// inventory, auxiliary images, privacy inspection or transport EOF.
    ///
    /// Validate all fixed physical facts and complete row coverage before
    /// committing completion. Finalization errors terminate the operation:
    /// no fallback after samples and no successful Done. Do not publish a
    /// retained buffer or encoder tail until the decoder/driver also succeeds.
    /// A native encoder must withhold its success/EOI tail until that boundary.
    /// The default refuses rather than discarding these final facts.
    fn finish_deferred_color(
        &mut self,
        _output: &crate::OutputInfo,
        _info: &crate::ImageInfo,
    ) -> Result<(), SinkError> {
        Err("sink does not support deferred-color completion".into())
    }

    /// Largest strip the sink can lend without growing its admitted storage.
    ///
    /// Read after `begin`, before requesting a buffer. A decoder or copying
    /// adapter divides larger native batches into strips at most this tall.
    /// This constrains sink storage, not the decoder's native workspace or
    /// the number of rows represented by one incremental progress event.
    /// The default places no additional restriction on existing sinks.
    ///
    /// Legacy decoders may still request a larger strip; bounded sinks must
    /// refuse that request rather than silently grow beyond their allowance.
    fn max_buffer_rows(&self) -> core::num::NonZeroU32 {
        core::num::NonZeroU32::MAX
    }

    /// Prefer decoding straight into sink-owned strided buffers. Codecs that
    /// support direct reconstruction can avoid their intermediate packed strip.
    /// The default retains lending delivery through `push_rows`/`push_strip`;
    /// forwarding sinks should keep it. This is a preference, not a requirement.
    fn prefers_direct_write(&self) -> bool {
        false
    }

    /// Provide a mutable pixel buffer for decoded rows `strip.y .. strip.y + strip.height`.
    ///
    /// The codec passes `strip` (`y`, `width`, `height`) and `format` (pixel
    /// format). The sink returns a [`PixelViewMut`] with its chosen stride.
    /// Its width, row count and pixel format must match the request. Respect
    /// [`max_buffer_rows`](Self::max_buffer_rows) when dividing native batches.
    ///
    /// The codec writes into the buffer via `row_mut()` for each row.
    ///
    /// When this method is called, any buffer returned by a previous call
    /// has been fully written with decoded pixel data.
    ///
    /// Return `Err(...)` to abort the decode. The error is propagated to
    /// the caller.
    fn provide_next_buffer(
        &mut self,
        strip: RowStrip,
        format: &PixelFormat,
    ) -> Result<PixelViewMut<'_>, SinkError>;

    /// Lend rows whose incoming samples carry explicit evidence or provenance.
    ///
    /// The metadata applies to the samples after the decoder fills the loan.
    /// Existing sinks can rely on its default routing to final or provisional
    /// rows. Sinks forwarding or retaining completed samples can override it.
    fn provide_buffer_with_metadata(
        &mut self,
        meta: crate::decode::BatchMeta,
        size: StripDimensions,
        format: &PixelFormat,
        metadata: &RowMetadata,
    ) -> Result<PixelViewMut<'_>, SinkError> {
        let view = if meta.is_final {
            self.provide_next_buffer(size.at_row(meta.y), format)?
        } else {
            self.provide_pass_buffer(meta, size, format)?
        };
        Ok(view.with_hdr(metadata.hdr))
    }

    /// Deliver already-decoded rows directly by reference without forcing the
    /// caller to copy them into a borrowed sink buffer first.
    ///
    /// Decoders that already hold decoded rows in an internal buffer (for
    /// example a ring buffer, a PNG previous-row filter buffer, or a sliding
    /// chroma-upsampling window) can call `push_rows` instead of borrowing via
    /// [`provide_next_buffer`](Self::provide_next_buffer) and copying.
    ///
    /// Sinks that forward rows immediately (such as `EncoderSink`) can
    /// override this to pass `rows` straight to the downstream consumer with
    /// zero intermediate strip allocation and zero pixel copy.
    ///
    /// The default implementation respects [`max_buffer_rows`](Self::max_buffer_rows)
    /// by dividing `rows` into strips, requesting buffers via
    /// [`provide_buffer_with_metadata`](Self::provide_buffer_with_metadata),
    /// and copying each row.
    fn push_rows(
        &mut self,
        meta: crate::decode::BatchMeta,
        rows: PixelView<'_>,
    ) -> Result<(), SinkError> {
        crate::helpers::copy_rows_to_sink_inner(self, meta, &rows)
    }

    /// Receive a borrowed packed or native planar strip. The default preserves
    /// existing packed sinks; planar-aware consumers override this method.
    /// No conversion or planar-to-packed allocation happens implicitly.
    fn push_strip(
        &mut self,
        meta: crate::decode::BatchMeta,
        strip: zenpixels::Strip<'_>,
    ) -> Result<(), SinkError> {
        self.push_rows(meta, strip.into_pixel_view()?)
    }

    /// Called once after the last strip has been fully written.
    ///
    /// The last buffer from `provide_next_buffer()` has been completely
    /// written when this is called. The sink can flush output, finalize
    /// processing, or release resources.
    ///
    /// Return `Err(...)` to signal finalization failure. Default: no-op.
    fn finish(&mut self) -> Result<(), SinkError> {
        Ok(())
    }

    /// Whether this sink wants provisional rows from progressive passes.
    ///
    /// Read once, when the decoder calls [`begin`](Self::begin). Final rows
    /// always arrive once each through
    /// [`provide_next_buffer`](Self::provide_next_buffer), in increasing `y`,
    /// whatever this returns. A sink that renders refinements (progressive
    /// display) returns `true` and implements
    /// [`provide_pass_buffer`](Self::provide_pass_buffer) to also receive
    /// provisional rows. Default `false`.
    fn accepts_provisional(&self) -> bool {
        false
    }

    /// Provide a buffer for provisional rows `meta.y .. meta.y + size.height` of
    /// pass `meta.pass`: an approximation a later pass replaces. Called only
    /// on sinks whose [`accepts_provisional`](Self::accepts_provisional)
    /// returned `true`, never for final rows (`meta.is_final` is `false`),
    /// and in any order relative to other provisional rows. The final rows
    /// for the same region still arrive through
    /// [`provide_next_buffer`](Self::provide_next_buffer).
    ///
    /// Default: refuses, since a sink that does not accept provisional rows
    /// is never sent any.
    fn provide_pass_buffer(
        &mut self,
        meta: crate::traits::BatchMeta,
        size: StripDimensions,
        format: &PixelFormat,
    ) -> Result<PixelViewMut<'_>, SinkError> {
        let _ = (meta, size, format);
        Err("this sink does not accept provisional rows".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;
    use alloc::string::ToString;
    use alloc::vec::Vec;

    /// Verify the full begin/provide_next_buffer/finish lifecycle.
    #[test]
    fn full_lifecycle() {
        struct TestSink {
            buf: Vec<u8>,
            began: bool,
            finished: bool,
            strips: Vec<(u32, u32)>,
        }

        impl DecodeRowSink for TestSink {
            fn begin(
                &mut self,
                _width: u32,
                _height: u32,
                _format: PixelFormat,
            ) -> Result<(), SinkError> {
                assert!(!self.began, "begin called twice");
                self.began = true;
                Ok(())
            }

            fn provide_next_buffer(
                &mut self,
                strip: RowStrip,
                format: &PixelFormat,
            ) -> Result<PixelViewMut<'_>, SinkError> {
                assert!(self.began, "provide_next_buffer before begin");
                self.strips.push((strip.y, strip.height));
                let bpp = format.layout().bytes_per_pixel();
                let stride = strip.width as usize * bpp;
                let needed = strip.height as usize * stride;
                self.buf.resize(needed, 0);
                Ok(PixelViewMut::new_with_format_cow(
                    &mut self.buf,
                    strip.width,
                    strip.height,
                    stride,
                    zenpixels::FormatCow::from_owned(format.clone()),
                )
                .expect("valid buffer"))
            }

            fn finish(&mut self) -> Result<(), SinkError> {
                assert!(self.began, "finish before begin");
                assert!(!self.finished, "finish called twice");
                self.finished = true;
                Ok(())
            }
        }

        let mut sink = TestSink {
            buf: Vec::new(),
            began: false,
            finished: false,
            strips: Vec::new(),
        };

        let width = 10u32;
        let desc = PixelFormat::RGB8_SRGB;
        let bpp = desc.layout().bytes_per_pixel();

        sink.begin(width, 24, desc.clone()).unwrap();

        for strip in 0..3u32 {
            let y = strip * 8;
            let h = 8;
            let mut ps = sink
                .provide_next_buffer(RowStrip::new(y, width, h), &desc)
                .unwrap();
            assert_eq!(ps.stride_bytes(), 30);
            for row in 0..h {
                let row_data = ps.row_mut(row);
                assert_eq!(row_data.len(), width as usize * bpp);
                row_data.fill((strip + 1) as u8);
            }
        }

        sink.finish().unwrap();

        assert!(sink.began);
        assert!(sink.finished);
        assert_eq!(sink.strips.len(), 3);
        assert_eq!(sink.strips[0], (0, 8));
        assert_eq!(sink.strips[1], (8, 8));
        assert_eq!(sink.strips[2], (16, 8));
    }

    /// Verify object safety — can use as `&mut dyn DecodeRowSink`.
    #[test]
    fn object_safe() {
        struct SimpleSink {
            buf: Vec<u8>,
        }
        impl DecodeRowSink for SimpleSink {
            fn provide_next_buffer(
                &mut self,
                strip: RowStrip,
                format: &PixelFormat,
            ) -> Result<PixelViewMut<'_>, SinkError> {
                let bpp = format.layout().bytes_per_pixel();
                let stride = strip.width as usize * bpp;
                let needed = strip.height as usize * stride;
                self.buf.resize(needed, 0);
                Ok(PixelViewMut::new_with_format_cow(
                    &mut self.buf,
                    strip.width,
                    strip.height,
                    stride,
                    zenpixels::FormatCow::from_owned(format.clone()),
                )
                .expect("valid buffer"))
            }
        }

        fn use_sink(sink: &mut dyn DecodeRowSink) {
            sink.begin(10, 8, PixelFormat::RGB8_SRGB).unwrap();
            let ps = sink
                .provide_next_buffer(RowStrip::new(0, 10, 8), &PixelFormat::RGB8_SRGB)
                .unwrap();
            assert_eq!(ps.stride_bytes(), 30);
            assert_eq!(ps.width(), 10);
            assert_eq!(ps.height(), 8);
            sink.finish().unwrap();
        }

        let mut sink = SimpleSink { buf: Vec::new() };
        use_sink(&mut sink);
    }

    /// Verify the lending pattern — each provide_next_buffer() call's borrow is independent.
    #[test]
    fn lending_borrow_pattern() {
        struct ReuseSink {
            buf: Vec<u8>,
            call_count: u32,
        }
        impl DecodeRowSink for ReuseSink {
            fn provide_next_buffer(
                &mut self,
                strip: RowStrip,
                format: &PixelFormat,
            ) -> Result<PixelViewMut<'_>, SinkError> {
                self.call_count += 1;
                let bpp = format.layout().bytes_per_pixel();
                let stride = strip.width as usize * bpp;
                let needed = strip.height as usize * stride;
                self.buf.resize(needed, 0);
                Ok(PixelViewMut::new_with_format_cow(
                    &mut self.buf,
                    strip.width,
                    strip.height,
                    stride,
                    zenpixels::FormatCow::from_owned(format.clone()),
                )
                .expect("valid buffer"))
            }
        }

        let mut sink = ReuseSink {
            buf: Vec::new(),
            call_count: 0,
        };

        let desc = PixelFormat::GRAY8_SRGB;

        // Multiple sequential borrows — each one ends before the next starts
        {
            let mut ps = sink
                .provide_next_buffer(RowStrip::new(0, 10, 4), &desc)
                .unwrap();
            for row in 0..4 {
                ps.row_mut(row).fill(1);
            }
        }
        {
            let mut ps = sink
                .provide_next_buffer(RowStrip::new(4, 10, 4), &desc)
                .unwrap();
            for row in 0..4 {
                ps.row_mut(row).fill(2);
            }
        }
        {
            let mut ps = sink
                .provide_next_buffer(RowStrip::new(8, 10, 4), &desc)
                .unwrap();
            for row in 0..4 {
                ps.row_mut(row).fill(3);
            }
        }

        assert_eq!(sink.call_count, 3);
        // Last write was 3
        assert_eq!(sink.buf[0], 3);
    }

    /// Verify sink can provide SIMD-aligned stride.
    #[test]
    fn simd_aligned_sink() {
        struct AlignedSink {
            buf: Vec<u8>,
        }
        impl DecodeRowSink for AlignedSink {
            fn provide_next_buffer(
                &mut self,
                strip: RowStrip,
                format: &PixelFormat,
            ) -> Result<PixelViewMut<'_>, SinkError> {
                let bpp = format.layout().bytes_per_pixel();
                let row_bytes = strip.width as usize * bpp;
                // Round stride up to next multiple of 64
                let stride = (row_bytes + 63) & !63;
                let needed = if strip.height > 0 {
                    (strip.height as usize - 1) * stride + row_bytes
                } else {
                    0
                };
                self.buf.resize(needed, 0);
                Ok(PixelViewMut::new_with_format_cow(
                    &mut self.buf,
                    strip.width,
                    strip.height,
                    stride,
                    zenpixels::FormatCow::from_owned(format.clone()),
                )
                .expect("valid buffer"))
            }
        }

        let mut sink = AlignedSink { buf: Vec::new() };

        // RGBA8: width=10, bpp=4 → row_bytes=40, stride=64
        let ps = sink
            .provide_next_buffer(RowStrip::new(0, 10, 4), &PixelFormat::RGBA8_SRGB)
            .unwrap();
        assert_eq!(ps.stride_bytes(), 64);
        assert_eq!(ps.width(), 10);
        assert_eq!(ps.height(), 4);
        assert_eq!(ps.format().clone(), PixelFormat::RGBA8_SRGB);
    }

    /// Verify sink error propagation from provide_next_buffer.
    #[test]
    fn provide_next_buffer_error() {
        struct FailSink;
        impl DecodeRowSink for FailSink {
            fn provide_next_buffer(
                &mut self,
                _strip: RowStrip,
                _format: &PixelFormat,
            ) -> Result<PixelViewMut<'_>, SinkError> {
                Err("sink cancelled".into())
            }
        }

        let mut sink = FailSink;
        let result = sink.provide_next_buffer(RowStrip::new(0, 10, 8), &PixelFormat::RGB8_SRGB);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().to_string(), "sink cancelled");
    }

    /// Verify begin() can reject incompatible formats.
    #[test]
    fn begin_rejects_format() {
        struct Rgba8OnlySink {
            buf: Vec<u8>,
        }
        impl DecodeRowSink for Rgba8OnlySink {
            fn begin(
                &mut self,
                _width: u32,
                _height: u32,
                format: PixelFormat,
            ) -> Result<(), SinkError> {
                if format != PixelFormat::RGBA8_SRGB {
                    return Err(format!("sink requires RGBA8, got {format:?}").into());
                }
                Ok(())
            }

            fn provide_next_buffer(
                &mut self,
                strip: RowStrip,
                format: &PixelFormat,
            ) -> Result<PixelViewMut<'_>, SinkError> {
                let bpp = format.layout().bytes_per_pixel();
                let stride = strip.width as usize * bpp;
                let needed = strip.height as usize * stride;
                self.buf.resize(needed, 0);
                Ok(PixelViewMut::new_with_format_cow(
                    &mut self.buf,
                    strip.width,
                    strip.height,
                    stride,
                    zenpixels::FormatCow::from_owned(format.clone()),
                )
                .expect("valid buffer"))
            }
        }

        let mut sink = Rgba8OnlySink { buf: Vec::new() };

        // RGB8 → rejected at begin()
        let result = sink.begin(10, 8, PixelFormat::RGB8_SRGB);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("RGBA8"));

        // RGBA8 → accepted
        let mut sink2 = Rgba8OnlySink { buf: Vec::new() };
        sink2.begin(10, 8, PixelFormat::RGBA8_SRGB).unwrap();
    }

    /// Verify finish() is called and can report errors.
    #[test]
    fn finish_error() {
        struct FinishFailSink;
        impl DecodeRowSink for FinishFailSink {
            fn provide_next_buffer(
                &mut self,
                _strip: RowStrip,
                _format: &PixelFormat,
            ) -> Result<PixelViewMut<'_>, SinkError> {
                unreachable!("not called in this test")
            }

            fn finish(&mut self) -> Result<(), SinkError> {
                Err("flush failed".into())
            }
        }

        let mut sink = FinishFailSink;
        let result = sink.finish();
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().to_string(), "flush failed");
    }

    #[test]
    fn push_rows_default_splits_by_max_buffer_rows_and_preserves_metadata() {
        use core::num::NonZeroU32;
        use zenpixels::{ColorOrigin, ContentLightLevel, HdrMetadata};

        struct RecordingSink {
            buf: Vec<u8>,
            strips: Vec<(u32, u32)>,
            seen_meta: Vec<RowMetadata>,
            cap: NonZeroU32,
        }

        impl DecodeRowSink for RecordingSink {
            fn max_buffer_rows(&self) -> NonZeroU32 {
                self.cap
            }

            fn provide_next_buffer(
                &mut self,
                strip: RowStrip,
                format: &PixelFormat,
            ) -> Result<PixelViewMut<'_>, SinkError> {
                let stride = strip.width as usize * format.layout().bytes_per_pixel();
                self.buf.resize(strip.height as usize * stride, 0);
                Ok(PixelViewMut::new_with_format_cow(
                    &mut self.buf,
                    strip.width,
                    strip.height,
                    stride,
                    zenpixels::FormatCow::from_owned(format.clone()),
                )
                .expect("valid buffer"))
            }

            fn provide_buffer_with_metadata(
                &mut self,
                meta: crate::decode::BatchMeta,
                size: StripDimensions,
                format: &PixelFormat,
                metadata: &RowMetadata,
            ) -> Result<PixelViewMut<'_>, SinkError> {
                self.strips.push((meta.y, size.height));
                self.seen_meta.push(metadata.clone());
                self.provide_next_buffer(size.at_row(meta.y), format)
            }
        }

        let raw: Vec<u8> = (0..15).collect();
        let origin = ColorOrigin::from_cicp(crate::Cicp::DISPLAY_P3);
        let hdr = HdrMetadata::new(Some(ContentLightLevel::new(800, 200)), None);
        let format = PixelFormat::RGB8_SRGB;
        let view = PixelView::new(&raw, 1, 5, 3, &format)
            .unwrap()
            .with_origin(&origin)
            .with_hdr(hdr);

        let mut sink = RecordingSink {
            buf: Vec::new(),
            strips: Vec::new(),
            seen_meta: Vec::new(),
            cap: NonZeroU32::new(2).unwrap(),
        };
        let dyn_sink: &mut dyn DecodeRowSink = &mut sink;
        dyn_sink
            .push_rows(crate::decode::BatchMeta::final_rows(3), view)
            .unwrap();

        assert_eq!(sink.strips, alloc::vec![(3, 2), (5, 2), (7, 1)]);
        assert_eq!(sink.seen_meta.len(), 3);
        for m in &sink.seen_meta {
            assert_eq!(m.hdr, hdr);
            assert_eq!(m.origin.as_ref(), Some(&origin));
        }
        assert_eq!(sink.buf, &[12, 13, 14]);
    }
}
