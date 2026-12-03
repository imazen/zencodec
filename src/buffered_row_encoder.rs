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
    EncodeDeclaration, EncodeOutput, EncodePlan, Encoder, OutputTiming, RowEncoder,
};
use crate::output_patch::OutputFinish;
use crate::sample::ExactDepthError;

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
            | Self::WidthMismatch { .. }
            | Self::FormatMismatch { .. }
            | Self::RowCountMismatch { .. } => None,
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
            plan: EncodePlan::rows(OutputTiming::AT_FINISH),
            buf,
            rows_pushed: 0,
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
        let next = self
            .rows_pushed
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
        let mut dst = self.buf.as_view_mut();
        for y in 0..h {
            dst.row_mut(self.rows_pushed + y)
                .copy_from_slice(rows.row(y));
        }
        self.rows_pushed = next;
        Ok(())
    }

    fn finish_output(mut self) -> Result<OutputFinish<EncodeOutput>, Self::Error> {
        if self.rows_pushed != self.declaration.height {
            return Err(BufferedRowError::RowCountMismatch {
                expected: self.declaration.height,
                actual: self.rows_pushed,
            });
        }
        let output = self
            .encoder
            .encode_in_place(self.buf.as_view_mut())
            .map_err(BufferedRowError::Encoder)?;
        Ok(OutputFinish::forward(output))
    }
}

/// Internal adapter so `Box<dyn DynEncoder>` can also be wrapped by
/// [`BufferedRowEncoder`].
pub(crate) struct DynOneShotAdapter(pub(crate) Box<dyn crate::traits::DynEncoder>);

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
}
