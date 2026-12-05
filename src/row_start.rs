//! Uniform entry point ([`RowEncodeStart`]) for starting a [`RowEncoder`] once
//! an image's [`EncodeDeclaration`] is known.
//!
//! Streaming sinks and transcoding pipelines (such as `zencodec-io`'s
//! `EncoderSink`, `row_encode`, and `tokio_io::transcode_async`) do not know
//! the image dimensions or pixel format until the source or decoder reaches its
//! header. [`RowEncodeStart`] lets every caller approach plug into those
//! drivers without glue code:
//!
//! - **Typed [`EncodeJob`]** — starts native streaming via [`EncodeJob::row_encoder`]
//!   with zero upfront encoder allocation.
//! - **`Box<dyn DynEncodeJob>` / `Box<dyn DynEncodeJob + Send>`** — starts
//!   type-erased native streaming via [`DynEncodeJob::into_row_encoder`].
//! - **[`BufferedEncode<E>`] / [`BufferedEncodeJob<J>`]** — adapts any one-shot
//!   [`Encoder`] or [`EncodeJob`] through [`BufferedRowEncoder`], so whole-frame
//!   codecs work seamlessly in row pipelines while honestly reporting
//!   [`OutputTiming::AT_FINISH`](crate::encode::OutputTiming::AT_FINISH).
//! - **[`StartedRowEncoder<R>`]** — wraps an already-started [`RowEncoder`].
//! - **[`RowEncodeFn<F>`]** — wraps a custom `FnOnce(&EncodeDeclaration) -> Result<R, E>`.
//! - **[`CodecSetRowStart`](crate::set::CodecSetRowStart)** — `Send + Sync + 'static`
//!   starter backed by a [`CodecSet`](crate::CodecSet), with optional transparent
//!   buffered fallback.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::fmt;

use zenpixels::{ColorError, PixelView, PixelViewMut};

use crate::buffered_row_encoder::{BufferedRowEncoder, BufferedRowError};
use crate::encode::{
    EncodeDeclaration, EncodeJob, EncodeOutput, EncodePlan, EncodePlanError, EncodeRows, Encoder,
    PullProgress, RowEncoder,
};
use crate::output_patch::OutputFinish;
use crate::sample::ExactDepthError;
use crate::traits::{DynEncodeJob, DynRowEncoder, ErasedError};
use crate::{Pulse, UnsupportedOperation};

/// Anything that can start a [`RowEncoder`] once an image's
/// [`EncodeDeclaration`] is known.
pub trait RowEncodeStart {
    /// Started row encoder produced by [`start`](Self::start).
    type RowEnc: RowEncoder;

    /// Error returned if starting fails (e.g. unsupported format, color space,
    /// access mode, or resource limits).
    type Error: core::error::Error + Send + Sync + 'static;

    /// Start the row encoder for `declaration`.
    fn start(self, declaration: &EncodeDeclaration) -> Result<Self::RowEnc, Self::Error>;
}

// ===========================================================================
// DynRowAdapter — RowEncoder wrapper around Box<dyn DynRowEncoder>
// ===========================================================================

/// Concrete [`RowEncoder`] wrapper around `Box<dyn DynRowEncoder>`.
///
/// Always `Send` (because [`DynRowEncoder: Send`]). Kept as a distinct newtype
/// rather than a direct `impl RowEncoder for Box<dyn DynRowEncoder>` so callers
/// with both `RowEncoder` and `DynRowEncoder` in scope (for example via
/// `zencodec::prelude::*`) never hit method-resolution ambiguity.
pub struct DynRowAdapter(pub Box<dyn DynRowEncoder>);

impl DynRowAdapter {
    /// Wrap a boxed [`DynRowEncoder`].
    pub fn new(inner: Box<dyn DynRowEncoder>) -> Self {
        Self(inner)
    }

    /// Borrow the underlying [`DynRowEncoder`].
    pub fn as_dyn(&self) -> &dyn DynRowEncoder {
        &*self.0
    }

    /// Mutably borrow the underlying [`DynRowEncoder`].
    pub fn as_dyn_mut(&mut self) -> &mut dyn DynRowEncoder {
        &mut *self.0
    }

    /// Unwrap the underlying boxed [`DynRowEncoder`].
    pub fn into_inner(self) -> Box<dyn DynRowEncoder> {
        self.0
    }
}

impl fmt::Debug for DynRowAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DynRowAdapter").finish_non_exhaustive()
    }
}

impl From<Box<dyn DynRowEncoder>> for DynRowAdapter {
    fn from(inner: Box<dyn DynRowEncoder>) -> Self {
        Self(inner)
    }
}

impl RowEncoder for DynRowAdapter {
    type Error = ErasedError;

    fn reject(op: UnsupportedOperation) -> Self::Error {
        ErasedError::new(Box::new(op))
    }

    fn plan(&self) -> &EncodePlan {
        self.0.plan()
    }

    fn preferred_strip_height(&self) -> u32 {
        self.0.preferred_strip_height()
    }

    fn push_rows(&mut self, rows: PixelView<'_>) -> Result<(), Self::Error> {
        self.0.push_rows(rows).map_err(ErasedError::new)
    }

    fn push_strip(&mut self, strip: zenpixels::Strip<'_>) -> Result<(), Self::Error> {
        self.0.push_strip(strip).map_err(ErasedError::new)
    }
    fn push_planar(&mut self, planes: zenpixels::PlanarView<'_>) -> Result<(), Self::Error> {
        self.0.push_planar(planes).map_err(ErasedError::new)
    }

    fn push_rows_in_place(&mut self, rows: PixelViewMut<'_>) -> Result<(), Self::Error> {
        self.0.push_rows_in_place(rows).map_err(ErasedError::new)
    }

    fn pull_rows(
        &mut self,
        rows: &mut dyn EncodeRows,
        pulse: Option<&dyn Pulse>,
    ) -> Result<PullProgress, Self::Error> {
        self.0.pull_rows(rows, pulse).map_err(ErasedError::new)
    }

    fn pending_output(&self) -> &[u8] {
        self.0.pending_output()
    }

    fn consume_output(&mut self, n: usize) {
        self.0.consume_output(n);
    }

    fn take_output(&mut self, into: &mut Vec<u8>) {
        self.0.take_output(into);
    }

    fn finish_output(self) -> Result<OutputFinish<EncodeOutput>, Self::Error> {
        self.0.finish_output().map_err(ErasedError::new)
    }

    fn finish(self) -> Result<EncodeOutput, Self::Error> {
        self.0.finish().map_err(ErasedError::new)
    }
}

// ===========================================================================
// Built-in RowEncodeStart impls for EncodeJob and DynEncodeJob
// ===========================================================================

impl<J: EncodeJob> RowEncodeStart for J {
    type RowEnc = J::RowEnc;
    type Error = J::Error;

    fn start(self, declaration: &EncodeDeclaration) -> Result<Self::RowEnc, Self::Error> {
        self.row_encoder(declaration)
    }
}

impl RowEncodeStart for Box<dyn DynEncodeJob> {
    type RowEnc = DynRowAdapter;
    type Error = ErasedError;

    fn start(self, declaration: &EncodeDeclaration) -> Result<Self::RowEnc, Self::Error> {
        self.into_row_encoder(declaration)
            .map(DynRowAdapter)
            .map_err(ErasedError::new)
    }
}

impl RowEncodeStart for Box<dyn DynEncodeJob + Send> {
    type RowEnc = DynRowAdapter;
    type Error = ErasedError;

    fn start(self, declaration: &EncodeDeclaration) -> Result<Self::RowEnc, Self::Error> {
        self.into_row_encoder(declaration)
            .map(DynRowAdapter)
            .map_err(ErasedError::new)
    }
}

// ===========================================================================
// BufferedEncode / BufferedEncodeJob — adapt whole-frame codecs for row pipelines
// ===========================================================================

/// [`RowEncodeStart`] adapter that wraps any one-shot [`Encoder`] in a
/// [`BufferedRowEncoder`].
///
/// Always `Send` whenever `E: Send`.
#[derive(Debug)]
pub struct BufferedEncode<E> {
    encoder: E,
    max_bytes: usize,
}

impl<E> BufferedEncode<E> {
    /// Wrap a one-shot encoder with no extra raster cap beyond allocation limits.
    pub const fn new(encoder: E) -> Self {
        Self {
            encoder,
            max_bytes: usize::MAX,
        }
    }

    /// Cap the full-raster buffer allocated when [`RowEncodeStart::start`] runs.
    pub const fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }
}

impl<E: Encoder> RowEncodeStart for BufferedEncode<E> {
    type RowEnc = BufferedRowEncoder<E>;
    type Error = BufferedRowError<E::Error>;

    fn start(self, declaration: &EncodeDeclaration) -> Result<Self::RowEnc, Self::Error> {
        BufferedRowEncoder::with_max_bytes(self.encoder, declaration, self.max_bytes)
    }
}

/// [`RowEncodeStart`] adapter that starts a configured [`EncodeJob`] (or
/// `Box<dyn DynEncodeJob>` / `Box<dyn DynEncodeJob + Send>`) through its
/// one-shot encoder wrapped in [`BufferedRowEncoder`].
///
/// Always `Send` whenever `J: Send`.
#[derive(Debug)]
pub struct BufferedEncodeJob<J> {
    job: J,
    max_bytes: usize,
}

impl<J> BufferedEncodeJob<J> {
    /// Wrap a configured job for buffered row encoding.
    pub const fn new(job: J) -> Self {
        Self {
            job,
            max_bytes: usize::MAX,
        }
    }

    /// Cap the full-raster buffer allocated when [`RowEncodeStart::start`] runs.
    pub const fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }
}

impl<J: EncodeJob> RowEncodeStart for BufferedEncodeJob<J> {
    type RowEnc = BufferedRowEncoder<J::Enc>;
    type Error = BufferedRowError<J::Error>;

    fn start(self, declaration: &EncodeDeclaration) -> Result<Self::RowEnc, Self::Error> {
        let job_limit = self
            .job
            .resource_limits()
            .and_then(|l| l.max_memory_bytes)
            .map_or(usize::MAX, |b| usize::try_from(b).unwrap_or(usize::MAX));
        let cap = self.max_bytes.min(job_limit);
        let enc = self.job.encoder().map_err(BufferedRowError::Encoder)?;
        BufferedRowEncoder::with_max_bytes(enc, declaration, cap)
    }
}

impl RowEncodeStart for BufferedEncodeJob<Box<dyn DynEncodeJob>> {
    type RowEnc = DynRowAdapter;
    type Error = ErasedError;

    fn start(self, declaration: &EncodeDeclaration) -> Result<Self::RowEnc, Self::Error> {
        self.job
            .into_buffered_row_encoder_with_max_bytes(declaration, self.max_bytes)
            .map(DynRowAdapter)
            .map_err(ErasedError::new)
    }
}

impl RowEncodeStart for BufferedEncodeJob<Box<dyn DynEncodeJob + Send>> {
    type RowEnc = DynRowAdapter;
    type Error = ErasedError;

    fn start(self, declaration: &EncodeDeclaration) -> Result<Self::RowEnc, Self::Error> {
        self.job
            .into_buffered_row_encoder_with_max_bytes(declaration, self.max_bytes)
            .map(DynRowAdapter)
            .map_err(ErasedError::new)
    }
}

// ===========================================================================
// StartedRowEncoder — wrap an already-started RowEncoder
// ===========================================================================

/// Validation error returned by [`StartedRowEncoder`] when the observed
/// declaration disagrees with the already-started encoder's committed plan.
#[derive(Debug)]
#[non_exhaustive]
pub enum StartedRowError {
    /// Declared pixel format / color space was invalid.
    Color(whereat::At<ColorError>),
    /// Declared exact-depth claim was invalid.
    ExactDepth(ExactDepthError),
    /// The started encoder's committed [`EncodePlan`] is incompatible with the
    /// declaration (e.g. destination lacks seek-back for finish patches).
    Plan(EncodePlanError),
}

impl fmt::Display for StartedRowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Color(e) => write!(f, "started row encoder color error: {e}"),
            Self::ExactDepth(e) => write!(f, "started row encoder exact depth error: {e}"),
            Self::Plan(e) => write!(f, "started row encoder plan mismatch: {e}"),
        }
    }
}

impl core::error::Error for StartedRowError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Color(e) => Some(e),
            Self::ExactDepth(e) => Some(e),
            Self::Plan(e) => Some(e),
        }
    }
}

/// [`RowEncodeStart`] adapter around an already-started [`RowEncoder`].
///
/// Validates `declaration` against the encoder's [`RowEncoder::plan`] before
/// handing the encoder back to the driver. Always `Send` whenever `R: Send`.
#[derive(Debug)]
pub struct StartedRowEncoder<R>(pub R);

impl<R> StartedRowEncoder<R> {
    /// Wrap an already-started row encoder.
    pub const fn new(encoder: R) -> Self {
        Self(encoder)
    }
}

impl<R: RowEncoder> RowEncodeStart for StartedRowEncoder<R> {
    type RowEnc = R;
    type Error = StartedRowError;

    fn start(self, declaration: &EncodeDeclaration) -> Result<Self::RowEnc, Self::Error> {
        declaration
            .validate_format()
            .map_err(StartedRowError::Color)?;
        declaration
            .validate_exact_depth()
            .map_err(StartedRowError::ExactDepth)?;
        self.0
            .plan()
            .validate(declaration)
            .map_err(StartedRowError::Plan)?;
        Ok(self.0)
    }
}

// ===========================================================================
// RowEncodeFn — custom FnOnce(&EncodeDeclaration) -> Result<R, E>
// ===========================================================================

/// [`RowEncodeStart`] adapter backed by a one-shot closure
/// `FnOnce(&EncodeDeclaration) -> Result<R, E>`.
///
/// Always `Send` whenever `F: Send`.
pub struct RowEncodeFn<F>(pub F);

impl<F> RowEncodeFn<F> {
    /// Wrap a closure returning a concrete [`RowEncoder`].
    pub fn new<R, E>(f: F) -> Self
    where
        F: FnOnce(&EncodeDeclaration) -> Result<R, E>,
        R: RowEncoder,
        E: core::error::Error + Send + Sync + 'static,
    {
        Self(f)
    }
}

impl<F> fmt::Debug for RowEncodeFn<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RowEncodeFn").finish_non_exhaustive()
    }
}

impl<F, R, E> RowEncodeStart for RowEncodeFn<F>
where
    F: FnOnce(&EncodeDeclaration) -> Result<R, E>,
    R: RowEncoder,
    E: core::error::Error + Send + Sync + 'static,
{
    type RowEnc = R;
    type Error = E;

    fn start(self, declaration: &EncodeDeclaration) -> Result<Self::RowEnc, Self::Error> {
        (self.0)(declaration)
    }
}
