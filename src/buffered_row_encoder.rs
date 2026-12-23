//! Buffered [`RowEncoder`] adapter over any one-shot [`Encoder`].
//!
//! Allows callers using a row-push pipeline (`push_rows` / `EncoderSink` /
//! `transcode_async`) to drive whole-frame codecs that do not implement native
//! streaming row encoding (e.g. WebP, AV1, GIF, PNM) without every codec
//! maintaining its own private pixel accumulator.
//!
//! Honest by construction: [`RowEncoder::plan`] reports
//! [`OutputTiming::AT_FINISH`](crate::encode::OutputTiming::AT_FINISH), so
//! policy resolvers and drivers always know the full raster is buffered until
//! [`finish_output`](RowEncoder::finish_output).

use alloc::boxed::Box;
use core::fmt;

use zenpixels::{BufferError, ColorError, PixelBuf, PixelFormat, PixelView};

use crate::UnsupportedOperation;
use crate::encode::{
    EncodeDeclaration, EncodeOutput, EncodePlan, Encoder, InputRetention, OutputTiming, RowEncoder,
};
use crate::output_patch::OutputFinish;
use crate::sample::{ExactDepth, ExactDepthError};

/// Failure returned by [`BufferedRowEncoder`].
#[derive(Debug)]
#[non_exhaustive]
pub enum BufferedRowError<E> {
    /// The underlying one-shot encoder failed.
    Encoder(E),
    /// The caller invoked an unsupported operation (e.g. `pull_rows`).
    Unsupported(UnsupportedOperation),
    /// Invalid image dimensions (`width == 0` or `height == 0`) or buffer layout.
    Buffer(whereat::At<BufferError>),
    /// Invalid declared color space / pixel format.
    Color(whereat::At<ColorError>),
    /// Invalid declared exact-depth claim.
    ExactDepth(ExactDepthError),
    /// A pushed row contained samples that contradicted the declared `exact_depth`.
    ExactDepthContradiction {
        /// First row index (0-based in the image) where the contradiction was found.
        first_row: u32,
        /// The exact-depth claim that did not hold.
        claim: ExactDepth,
    },
    /// The declared raster exceeds the configured byte limit.
    BufferLimitExceeded {
        /// Bytes required for the full raster.
        required: usize,
        /// Caller-configured byte ceiling.
        max: usize,
    },
    /// Pushed strip width disagreed with the declaration.
    WidthMismatch {
        /// Declared image width.
        expected: u32,
        /// Strip width supplied to `push_rows`.
        actual: u32,
    },
    /// Pushed strip pixel format disagreed with the declaration.
    FormatMismatch {
        /// Declared pixel format.
        expected: PixelFormat,
        /// Strip pixel format supplied to `push_rows`.
        actual: PixelFormat,
    },
    /// The strip adds or changes image-wide color origin or HDR metadata.
    ProvenanceMismatch {
        /// Zero-based first row of the rejected strip.
        first_row: u32,
    },
    /// Total pushed rows did not match the declared height.
    RowCountMismatch {
        /// Declared image height.
        expected: u32,
        /// Actual rows pushed.
        actual: u32,
    },
}

impl<E: fmt::Display> fmt::Display for BufferedRowError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Encoder(e) => write!(f, "buffered row encoder: {e}"),
            Self::Unsupported(op) => op.fmt(f),
            Self::Buffer(e) => write!(f, "buffered row encoder buffer error: {e}"),
            Self::Color(e) => write!(f, "buffered row encoder color error: {e}"),
            Self::ExactDepth(e) => write!(f, "buffered row encoder exact depth error: {e}"),
            Self::ExactDepthContradiction { first_row, claim } => write!(
                f,
                "buffered row encoder row {first_row} contradicted declared exact depth {claim:?}"
            ),
            Self::BufferLimitExceeded { required, max } => write!(
                f,
                "buffered row encoder requires {required} bytes, exceeding limit of {max} bytes"
            ),
            Self::WidthMismatch { expected, actual } => {
                write!(f, "row width {actual} disagrees with declared {expected}")
            }
            Self::FormatMismatch { expected, actual } => write!(
                f,
                "row pixel format {:?} disagrees with declared {:?}",
                actual.layout(),
                expected.layout()
            ),
            Self::ProvenanceMismatch { first_row } => write!(
                f,
                "strip at row {first_row} changed image provenance or HDR"
            ),
            Self::RowCountMismatch { expected, actual } => {
                write!(
                    f,
                    "pushed {actual} rows, expected declared height {expected}"
                )
            }
        }
    }
}

impl<E: core::error::Error + 'static> core::error::Error for BufferedRowError<E> {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Encoder(e) => Some(e),
            Self::Unsupported(op) => Some(op),
            Self::Buffer(e) => Some(e),
            Self::Color(e) => Some(e),
            Self::ExactDepth(e) => Some(e),
            Self::BufferLimitExceeded { .. }
            | Self::ProvenanceMismatch { .. }
            | Self::WidthMismatch { .. }
            | Self::FormatMismatch { .. }
            | Self::RowCountMismatch { .. }
            | Self::ExactDepthContradiction { .. } => None,
        }
    }
}

/// Adapts any one-shot [`Encoder`] into a [`RowEncoder`] by accumulating pushed
/// strips into an owned [`PixelBuf`] and invoking [`Encoder::encode_in_place`]
/// on completion.
///
/// Always `Send` whenever `E: Send`.
pub struct BufferedRowEncoder<E> {
    encoder: E,
    declaration: EncodeDeclaration,
    plan: EncodePlan,
    buf: PixelBuf,
    rows_pushed: u32,
    failed: bool,
}

impl<E: fmt::Debug> fmt::Debug for BufferedRowEncoder<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BufferedRowEncoder")
            .field("width", &self.declaration.width)
            .field("height", &self.declaration.height)
            .field("rows_pushed", &self.rows_pushed)
            .finish_non_exhaustive()
    }
}

impl<E: Encoder> BufferedRowEncoder<E> {
    /// Allocate the backing raster for `declaration` and wrap `encoder`.
    ///
    /// Fails before accepting rows if the declaration is invalid or allocation
    /// fails.
    pub fn new(
        encoder: E,
        declaration: &EncodeDeclaration,
    ) -> Result<Self, BufferedRowError<E::Error>> {
        Self::with_max_bytes(encoder, declaration, usize::MAX)
    }

    /// Like [`new`](Self::new), refusing upfront if the required raster exceeds
    /// `max_bytes`.
    pub fn with_max_bytes(
        encoder: E,
        declaration: &EncodeDeclaration,
        max_bytes: usize,
    ) -> Result<Self, BufferedRowError<E::Error>> {
        declaration
            .validate_format()
            .map_err(BufferedRowError::Color)?;
        declaration
            .validate_exact_depth()
            .map_err(BufferedRowError::ExactDepth)?;
        let bpp = declaration.pixel_format.layout().bytes_per_pixel();
        let required = (declaration.width as usize)
            .checked_mul(declaration.height as usize)
            .and_then(|px| px.checked_mul(bpp))
            .ok_or(BufferedRowError::BufferLimitExceeded {
                required: usize::MAX,
                max: max_bytes,
            })?;
        if required > max_bytes {
            return Err(BufferedRowError::BufferLimitExceeded {
                required,
                max: max_bytes,
            });
        }
        let buf = PixelBuf::new(
            declaration.width,
            declaration.height,
            declaration.pixel_format.clone(),
        )
        .map_err(BufferedRowError::Buffer)?;
        Ok(Self {
            encoder,
            declaration: declaration.clone(),
            plan: EncodePlan::rows(OutputTiming::AT_FINISH)
                .with_retention(InputRetention::FullFrame),
            buf,
            rows_pushed: 0,
            failed: false,
        })
    }

    /// Number of rows accumulated so far.
    pub const fn rows_pushed(&self) -> u32 {
        self.rows_pushed
    }
}

impl<E: Encoder> RowEncoder for BufferedRowEncoder<E> {
    type Error = BufferedRowError<E::Error>;

    fn reject(op: UnsupportedOperation) -> Self::Error {
        BufferedRowError::Unsupported(op)
    }

    fn plan(&self) -> &EncodePlan {
        &self.plan
    }

    fn push_rows(&mut self, rows: PixelView<'_>) -> Result<(), Self::Error> {
        if self.failed {
            return Err(BufferedRowError::RowCountMismatch {
                expected: self.declaration.height,
                actual: self.rows_pushed,
            });
        }
        let result = (|| {
            if rows.width() != self.declaration.width {
                return Err(BufferedRowError::WidthMismatch {
                    expected: self.declaration.width,
                    actual: rows.width(),
                });
            }
            if rows.format() != &self.declaration.pixel_format {
                return Err(BufferedRowError::FormatMismatch {
                    expected: self.declaration.pixel_format.clone(),
                    actual: rows.format().clone(),
                });
            }
            let h = rows.height();
            let next =
                self.rows_pushed
                    .checked_add(h)
                    .ok_or(BufferedRowError::RowCountMismatch {
                        expected: self.declaration.height,
                        actual: u32::MAX,
                    })?;
            if next > self.declaration.height {
                return Err(BufferedRowError::RowCountMismatch {
                    expected: self.declaration.height,
                    actual: next,
                });
            }
            if !self.declaration.accepts_provenance(&rows) {
                if self.rows_pushed != 0 || self.declaration.pixel_metadata.is_some() {
                    return Err(BufferedRowError::ProvenanceMismatch {
                        first_row: self.rows_pushed,
                    });
                }
                let mut meta = crate::decode::RowMetadata::from_view(&rows);
                meta.claims = Default::default();
                self.declaration.pixel_metadata = Some(meta);
            }
            let declared = self.declaration.exact_depth;
            let local = rows
                .attached_claims()
                .depth
                .filter(|d| Some(*d) != declared);
            for exact in declared.into_iter().chain(local) {
                for y in 0..h {
                    let row_view =
                        rows.sub_rows(y, 1)
                            .map_err(|_| BufferedRowError::RowCountMismatch {
                                expected: self.declaration.height,
                                actual: self.rows_pushed.saturating_add(y),
                            })?;
                    if !exact
                        .holds_for(&row_view)
                        .map_err(BufferedRowError::ExactDepth)?
                    {
                        return Err(BufferedRowError::ExactDepthContradiction {
                            first_row: self.rows_pushed + y,
                            claim: exact,
                        });
                    }
                }
            }
            let mut dst = self.buf.as_view_mut();
            for y in 0..h {
                dst.row_mut(self.rows_pushed + y)
                    .copy_from_slice(rows.row(y));
            }
            self.rows_pushed = next;
            Ok(())
        })();
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn finish_output(self) -> Result<OutputFinish<EncodeOutput>, Self::Error> {
        if self.failed || self.rows_pushed != self.declaration.height {
            return Err(BufferedRowError::RowCountMismatch {
                expected: self.declaration.height,
                actual: self.rows_pushed,
            });
        }
        let mut buf = self.buf;
        let has_view_metadata =
            self.declaration.pixel_metadata.is_some() || self.declaration.exact_depth.is_some();
        if let Some(meta) = self.declaration.pixel_metadata {
            buf = meta.attach_owned(buf);
        }
        if let Some(exact) = self.declaration.exact_depth {
            let mut claims = buf.as_view().attached_claims();
            claims.depth = Some(exact);
            buf.assume_claims(claims);
        }
        // `PixelViewMut` clears sample claims and does not carry `ColorOrigin`,
        // so when provenance or exact-depth claims are present we dispatch via
        // `encode(buf.as_view())` to preserve them verbatim; otherwise we use
        // `encode_in_place(buf.as_view_mut())` to allow zero-copy in-place swizzles.
        let output = if has_view_metadata {
            self.encoder
                .encode(buf.as_view())
                .map_err(BufferedRowError::Encoder)?
        } else {
            self.encoder
                .encode_in_place(buf.as_view_mut())
                .map_err(BufferedRowError::Encoder)?
        };
        Ok(OutputFinish::forward(output))
    }
}

/// Concrete [`Encoder`] adapter around `Box<dyn DynEncoder>`, allowing callers
/// holding a type-erased one-shot encoder to wrap it in [`BufferedRowEncoder`]
/// or [`BufferedEncode`](crate::encode::BufferedEncode).
pub struct DynOneShotAdapter(pub Box<dyn crate::traits::DynEncoder>);

impl DynOneShotAdapter {
    /// Wrap a boxed [`DynEncoder`](crate::encode::DynEncoder).
    pub fn new(inner: Box<dyn crate::traits::DynEncoder>) -> Self {
        Self(inner)
    }

    /// Unwrap the underlying boxed [`DynEncoder`](crate::encode::DynEncoder).
    pub fn into_inner(self) -> Box<dyn crate::traits::DynEncoder> {
        self.0
    }
}

impl fmt::Debug for DynOneShotAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DynOneShotAdapter").finish_non_exhaustive()
    }
}

impl Encoder for DynOneShotAdapter {
    type Error = crate::traits::ErasedError;

    fn reject(op: UnsupportedOperation) -> Self::Error {
        crate::traits::ErasedError::new(Box::new(op))
    }

    fn encode(self, pixels: PixelView<'_>) -> Result<EncodeOutput, Self::Error> {
        self.0
            .encode(pixels)
            .map_err(crate::traits::ErasedError::new)
    }

    fn encode_in_place(
        self,
        pixels: zenpixels::PixelViewMut<'_>,
    ) -> Result<EncodeOutput, Self::Error> {
        self.0
            .encode_in_place(pixels)
            .map_err(crate::traits::ErasedError::new)
    }

    fn encode_into(
        self,
        pixels: PixelView<'_>,
        out: &mut alloc::vec::Vec<u8>,
    ) -> Result<usize, Self::Error> {
        self.0
            .encode_into(pixels, out)
            .map_err(crate::traits::ErasedError::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ImageFormat;
    use crate::decode::RowMetadata;
    use crate::encode::EncodeDeclaration;
    use alloc::{vec, vec::Vec};
    use zenpixels::{
        Cicp, ColorOrigin, ContentLightLevel, ExactDepth, HdrMetadata, PixelBuf, PixelFormat,
        PixelViewMut, SampleType, SignalRange,
    };

    #[derive(Debug)]
    struct InspectingEncoder {
        expected_origin: Option<ColorOrigin>,
        expected_cll: Option<ContentLightLevel>,
        expected_depth: Option<ExactDepth>,
    }

    impl Encoder for InspectingEncoder {
        type Error = UnsupportedOperation;

        fn reject(op: UnsupportedOperation) -> Self::Error {
            op
        }

        fn encode(self, pixels: PixelView<'_>) -> Result<EncodeOutput, Self::Error> {
            assert_eq!(pixels.origin(), self.expected_origin.as_ref());
            assert_eq!(pixels.hdr().content_light_level, self.expected_cll);
            assert_eq!(pixels.attached_claims().depth, self.expected_depth);
            Ok(EncodeOutput::new(vec![1, 2, 3], ImageFormat::Png))
        }

        fn encode_in_place(self, pixels: PixelViewMut<'_>) -> Result<EncodeOutput, Self::Error> {
            self.encode(pixels.as_view())
        }
    }

    #[test]
    fn buffered_row_encoder_attaches_metadata_and_exact_depth_and_checks_contradiction() {
        let cll = ContentLightLevel::new(1000, 400);
        let mut hdr = HdrMetadata::default();
        hdr.content_light_level = Some(cll);
        let meta = RowMetadata {
            origin: Some(ColorOrigin::from_cicp(Cicp::SRGB)),
            hdr,
            ..RowMetadata::default()
        };
        let exact = ExactDepth::new(SampleType::U16, SignalRange::Full, 8, 16).unwrap();
        let decl = EncodeDeclaration::new(2, 2, PixelFormat::RGBA16_SRGB)
            .with_pixel_metadata(meta.clone())
            .with_exact_depth(exact);

        let mut enc = BufferedRowEncoder::new(
            InspectingEncoder {
                expected_origin: meta.origin,
                expected_cll: Some(cll),
                expected_depth: Some(exact),
            },
            &decl,
        )
        .unwrap();
        assert_eq!(enc.plan().retention, InputRetention::FullFrame);

        // Valid 8-in-16 replicated values (v * 257: 0, 257, 0x8080, 0xffff)
        let row_bytes: Vec<u8> = [0u16, 257, 0x8080, 0xffff, 0x0101, 0x0202, 0x0303, 0xffff]
            .iter()
            .flat_map(|v| v.to_ne_bytes())
            .collect();
        let row = PixelBuf::from_bytes(row_bytes, 2, 1, PixelFormat::RGBA16_SRGB).unwrap();
        enc.push_rows(row.as_view()).unwrap();
        enc.push_rows(row.as_view()).unwrap();
        let output = enc.finish().unwrap();
        assert_eq!(output.data(), &[1, 2, 3]);

        // Row with non-replicated 16-bit value (1 is not on the 8-in-16 grid) must fail.
        let mut enc2 = BufferedRowEncoder::new(
            InspectingEncoder {
                expected_origin: None,
                expected_cll: None,
                expected_depth: None,
            },
            &decl,
        )
        .unwrap();
        enc2.push_rows(row.as_view()).unwrap();
        let bad_bytes: Vec<u8> = [0u16, 1, 0x8080, 0xffff, 0x0101, 0x0202, 0x0303, 0xffff]
            .iter()
            .flat_map(|v| v.to_ne_bytes())
            .collect();
        let bad_row = PixelBuf::from_bytes(bad_bytes, 2, 1, PixelFormat::RGBA16_SRGB).unwrap();
        let err = enc2.push_rows(bad_row.as_view()).unwrap_err();
        assert!(matches!(
            err,
            BufferedRowError::ExactDepthContradiction { first_row: 1, .. }
        ));
        // Fail-closed: after an error, subsequent pushes and finish must refuse.
        assert!(matches!(
            enc2.push_rows(row.as_view()),
            Err(BufferedRowError::RowCountMismatch { .. })
        ));
        assert!(matches!(
            enc2.finish(),
            Err(BufferedRowError::RowCountMismatch { .. })
        ));
    }

    #[test]
    fn whole_view_and_local_depth_assertions_are_checked_separately() {
        let depth = ExactDepth::new(SampleType::U8, SignalRange::Full, 1, 8).unwrap();
        let raw = PixelView::from_bytes(&[1, 0, 0, 255], 1, 1, PixelFormat::RGBA8_SRGB).unwrap();
        let bare = EncodeDeclaration::from_view(&raw);
        assert!(bare.pixel_metadata.is_none());
        let tagged = raw
            .reborrow()
            .with_assumed_claims(raw.attached_claims().with_depth(depth));
        let declared = EncodeDeclaration::from_view(&tagged);
        assert_eq!(declared.exact_depth, Some(depth));
        assert!(
            declared
                .pixel_metadata
                .as_ref()
                .unwrap()
                .claims
                .depth
                .is_none()
        );
        for (decl, rows) in [(&bare, tagged), (&declared, raw.reborrow())] {
            let mut enc = BufferedRowEncoder::new(
                InspectingEncoder {
                    expected_origin: None,
                    expected_cll: None,
                    expected_depth: None,
                },
                decl,
            )
            .unwrap();
            let err = enc.push_rows(rows).unwrap_err();
            assert!(
                matches!(err,BufferedRowError::ExactDepthContradiction{first_row:0,claim} if claim==depth)
            );
            assert_eq!(enc.rows_pushed(), 0);
        }
    }

    #[test]
    fn first_strip_provenance_is_retained_and_later_changes_fail() {
        let cll = ContentLightLevel::new(1000, 250);
        let origin = ColorOrigin::from_cicp(Cicp::SRGB);
        let plain = PixelView::from_bytes(&[255; 4], 1, 1, PixelFormat::RGBA8_SRGB).unwrap();
        let tagged = plain
            .reborrow()
            .with_origin(&origin)
            .with_hdr(HdrMetadata::new(Some(cll), None));
        let bare = EncodeDeclaration::new(1, 2, PixelFormat::RGBA8_SRGB);
        let declared = bare
            .clone()
            .with_pixel_metadata(RowMetadata::from_view(&tagged));
        let start = |decl| {
            BufferedRowEncoder::new(
                InspectingEncoder {
                    expected_origin: Some(origin.clone()),
                    expected_cll: Some(cll),
                    expected_depth: None,
                },
                decl,
            )
            .unwrap()
        };
        for decl in [&bare, &declared] {
            let mut enc = start(decl);
            let local = ExactDepth::new(SampleType::U8, SignalRange::Full, 1, 8).unwrap();
            enc.push_rows(
                tagged
                    .reborrow()
                    .with_assumed_claims(tagged.attached_claims().with_depth(local)),
            )
            .unwrap();
            enc.push_rows(plain.reborrow()).unwrap();
            enc.finish().unwrap();
            for changed in [
                plain
                    .reborrow()
                    .with_origin(&ColorOrigin::from_cicp(Cicp::new(9, 16, 0, true))),
                plain.reborrow().with_hdr(HdrMetadata::new(
                    Some(ContentLightLevel::new(900, 250)),
                    None,
                )),
            ] {
                let mut enc = start(decl);
                enc.push_rows(plain.reborrow()).unwrap();
                let err = enc.push_rows(changed).unwrap_err();
                assert!(matches!(
                    err,
                    BufferedRowError::ProvenanceMismatch { first_row: 1 }
                ));
                assert!(alloc::format!("{err}").contains("row 1"));
                assert_eq!(enc.rows_pushed(), 1);
                assert!(enc.finish().is_err());
            }
        }
    }

    #[test]
    fn buffered_row_encoder_enforces_max_bytes() {
        let decl = EncodeDeclaration::new(10, 10, PixelFormat::RGBA8_SRGB);
        // 10 * 10 * 4 = 400 bytes; cap at 399 bytes must fail with BufferLimitExceeded.
        let err = BufferedRowEncoder::with_max_bytes(
            InspectingEncoder {
                expected_origin: None,
                expected_cll: None,
                expected_depth: None,
            },
            &decl,
            399,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            BufferedRowError::BufferLimitExceeded {
                required: 400,
                max: 399
            }
        ));
    }
}
