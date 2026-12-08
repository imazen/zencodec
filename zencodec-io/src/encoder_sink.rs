//! Transcode without an intermediate image: a sink that hands the decoder
//! its own strip buffer and pushes each finished strip into a [`RowEncoder`].

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::fmt;

use zencodec::decode::{
    BatchMeta, DecodeRowSink, OutputInfo, RowMetadata, RowStrip, SinkError, StripDimensions,
};
use zencodec::encode::{
    BufferedEncode, EncodeDeclaration, EncodeOutput, Encoder, InputRetention, OutputTiming,
    RowEncodeStart, RowEncoder, StartedRowEncoder,
};
use zenpixels::{ByteStorageMut, PixelBuf, PixelFormat, PixelStorage, PixelView, PixelViewMut};

/// A [`DecodeRowSink`] that also produces encoded output bytes incrementally.
///
/// Implemented by [`EncoderSink`] and available for custom streaming sinks
/// (for example a row-transforming pipeline such as `zenpipe` feeding a
/// [`RowEncoder`]). Drivers such as [`StillStreamPump`](crate::StillStreamPump)
/// and `tokio_io::transcode_async_with_sink` drain [`pending_output`](Self::pending_output)
/// between decode steps and finalize via [`finish_output`](Self::finish_output).
pub trait OutputSink: DecodeRowSink {
    /// Failure returned when finalizing encoded output.
    type FinishError: core::error::Error + Send + Sync + 'static;

    /// Output timing reported by the underlying encoder once declared, or
    /// `None` before [`DecodeRowSink::begin`] succeeds.
    fn output_timing(&self) -> Option<OutputTiming> {
        None
    }

    /// Input-retention policy reported by the underlying encoder once declared,
    /// or `None` before [`DecodeRowSink::begin`] succeeds.
    fn input_retention(&self) -> Option<InputRetention> {
        None
    }

    /// Push any completed strip buffered from the previous
    /// [`DecodeRowSink::provide_next_buffer`] loan into the downstream encoder.
    ///
    /// Drivers invoke this immediately after an incremental decoder emits
    /// [`Event::Rows`](zencodec::decode::Event::Rows) — at which point the
    /// borrowed `PixelViewMut` has been dropped and filled — eliminating the
    /// one-strip latency lag before encoded bytes appear in
    /// [`pending_output`](Self::pending_output).
    ///
    /// Default is a no-op.
    fn flush_pending_rows(&mut self) -> Result<(), SinkError> {
        Ok(())
    }

    /// Encoded bytes ready to send or flush downstream.
    fn pending_output(&self) -> &[u8];

    /// Mark the first `n` pending bytes as sent.
    fn consume_output(&mut self, n: usize);

    /// Append every pending byte to `into` and consume it.
    fn take_output(&mut self, into: &mut Vec<u8>) {
        let pending = self.pending_output();
        if !pending.is_empty() {
            into.extend_from_slice(pending);
            let n = pending.len();
            self.consume_output(n);
        }
    }

    /// Validate that the decoder's completion metadata agrees with the rows
    /// received by this sink. Default accepts any completed decode.
    fn validate_completion(&self, _info: &OutputInfo) -> Result<(), SinkError> {
        Ok(())
    }

    /// Push any pending buffered strip and finalize encoded output, returning
    /// any bytes not already consumed via [`consume_output`](Self::consume_output).
    fn finish_output(self) -> Result<EncodeOutput, Self::FinishError>;
}

/// Failure of [`EncoderSink::finish`].
#[derive(Debug)]
#[non_exhaustive]
pub enum EncoderSinkError<E> {
    /// The sink failed before the encoder could finish.
    Sink(SinkError),
    /// The encoder failed.
    Encoder(E),
}

impl<E: fmt::Display> fmt::Display for EncoderSinkError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sink(e) => write!(f, "encoder sink: {e}"),
            Self::Encoder(e) => write!(f, "encoder: {e}"),
        }
    }
}

impl<E: core::error::Error + 'static> core::error::Error for EncoderSinkError<E> {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Sink(e) => Some(e.as_ref()),
            Self::Encoder(e) => Some(e),
        }
    }
}

enum SinkEncoder<S: RowEncodeStart> {
    Pending(S),
    Running(S::RowEnc),
    Done,
}

/// [`DecodeRowSink`] that feeds a [`RowEncoder`] started from any [`RowEncodeStart`].
///
/// `begin` starts the row encoder with an [`EncodeDeclaration`] built from the
/// decoded image geometry and pixel format (`start(&declaration)`); no encoder
/// state is allocated until the decoder reaches its header. An encoder whose
/// committed [`EncodePlan`](zencodec::encode::EncodePlan) reports a streaming
/// [`OutputTiming`] writes its header at once and makes bytes available as rows
/// arrive. [`output_timing`](Self::output_timing) reports that answer.
///
/// Works seamlessly with every caller approach:
/// - Typed `EncodeJob` (native streaming `RowEncoder`)
/// - `Box<dyn DynEncodeJob>` / `Box<dyn DynEncodeJob + Send>`
/// - `CodecSet::row_start(fmt)` / `CodecSet::row_start_or_buffered(fmt)`
/// - [`EncoderSink::buffered`] / [`BufferedEncode`] over any one-shot [`Encoder`]
/// - [`EncoderSink::from_row_encoder`] / [`StartedRowEncoder`] over an already-started [`RowEncoder`]
/// - [`RowEncodeFn`](zencodec::encode::RowEncodeFn) custom factory
///
/// `provide_next_buffer` returns the sink's own strip buffer, so the
/// decoder writes straight into the bytes the encoder reads; drivers flush each
/// finished strip right after [`Event::Rows`](zencodec::decode::Event::Rows)
/// via [`flush_pending_rows`](Self::flush_pending_rows) (or on the next
/// `provide_next_buffer` / `finish`), dispatching through
/// [`RowEncoder::push_rows_in_place`] when no provenance/claims require an
/// immutable view. Decoders that already hold rows in an internal buffer can
/// also call [`DecodeRowSink::push_rows`] to forward directly to
/// [`RowEncoder::push_rows`] with zero strip allocation and zero pixel copy.
///
/// Drain encoded bytes between decode steps with
/// [`pending_output`](Self::pending_output) and
/// [`consume_output`](Self::consume_output) to keep output memory bounded.
/// That bounds queued encoded bytes only. Awaiting a slow writer can keep
/// much larger raw/intermediate allocations alive; check
/// [`input_retention`](Self::input_retention) alongside
/// [`output_timing`](Self::output_timing) to select an appropriate draining and
/// finalization schedule.
/// Encoder errors reach the decoder's caller as the sink error, typed, so
/// they can be told apart from malformed input.
pub struct EncoderSink<S: RowEncodeStart> {
    state: SinkEncoder<S>,
    strip: Option<PixelStorage>,
    pending: Option<(u32, RowMetadata)>,
    declaration: Option<EncodeDeclaration>,
    row_limit: core::num::NonZeroU32,
    finished: bool,
    failed: bool,
    rows_pushed: u64,
    timing: Option<OutputTiming>,
    retention: Option<InputRetention>,
}

impl<E: Encoder> EncoderSink<BufferedEncode<E>> {
    /// Wrap a one-shot [`Encoder`] in a [`BufferedRowEncoder`](zencodec::encode::BufferedRowEncoder)
    /// so any whole-frame codec works in a row-push pipeline.
    ///
    /// Honestly reports [`OutputTiming::AT_FINISH`].
    pub fn buffered(encoder: E) -> Self {
        Self::new(BufferedEncode::new(encoder))
    }
}

impl<R: RowEncoder> EncoderSink<StartedRowEncoder<R>> {
    /// Wrap an already-started [`RowEncoder`].
    pub fn from_row_encoder(encoder: R) -> Self {
        Self::new(StartedRowEncoder::new(encoder))
    }
}

impl<S: RowEncodeStart> EncoderSink<S> {
    /// Wrap `start`; [`begin`](DecodeRowSink::begin) starts the [`RowEncoder`]
    /// and subsequent rows go to [`RowEncoder::push_rows`].
    pub fn new(start: S) -> Self {
        Self {
            state: SinkEncoder::Pending(start),
            strip: None,
            pending: None,
            declaration: None,
            row_limit: core::num::NonZeroU32::new(64).unwrap(),
            finished: false,
            failed: false,
            rows_pushed: 0,
            timing: None,
            retention: None,
        }
    }

    /// Set the largest strip that the producer may request.
    pub fn with_max_buffer_rows(mut self, limit: core::num::NonZeroU32) -> Self {
        self.row_limit = limit;
        self
    }

    /// Allow strips of any height up to the image height (`NonZeroU32::MAX`).
    ///
    /// Useful for whole-frame push decoders or tests that deliver an entire
    /// image in one strip instead of bounded MCU/scanline bands.
    pub fn with_unbounded_buffer_rows(mut self) -> Self {
        self.row_limit = core::num::NonZeroU32::MAX;
        self
    }

    /// What the started row encoder's [`plan`](RowEncoder::plan) reported:
    /// whether its bytes stream and how many rows it holds back. `None` until
    /// the decoder has declared the image.
    ///
    /// Drivers that call [`flush_pending_rows`](Self::flush_pending_rows) after
    /// each [`Event::Rows`](zencodec::decode::Event::Rows) push every strip
    /// immediately; callers driving [`DecodeRowSink`] manually push each strip
    /// on the next `provide_next_buffer` or on `finish`.
    pub fn output_timing(&self) -> Option<OutputTiming> {
        self.timing
    }

    /// Input-retention policy reported by the started row encoder's
    /// [`plan`](RowEncoder::plan), or `None` before [`DecodeRowSink::begin`].
    pub fn input_retention(&self) -> Option<InputRetention> {
        self.retention
    }

    /// Push any completed strip buffered from the previous
    /// [`DecodeRowSink::provide_next_buffer`] loan into the row encoder
    /// immediately, eliminating the one-strip latency lag.
    pub fn flush_pending_rows(&mut self) -> Result<(), SinkError> {
        self.push_pending()
    }

    /// Rows pushed into the encoder so far.
    pub fn rows_pushed(&self) -> u64 {
        self.rows_pushed
    }

    /// The started row encoder, if [`begin`](DecodeRowSink::begin) has succeeded
    /// and [`finish`](Self::finish) has not yet consumed it.
    pub fn row_encoder(&self) -> Option<&S::RowEnc> {
        match &self.state {
            SinkEncoder::Running(enc) => Some(enc),
            SinkEncoder::Pending(_) | SinkEncoder::Done => None,
        }
    }

    /// Encoded bytes ready to send; see [`RowEncoder::pending_output`].
    pub fn pending_output(&self) -> &[u8] {
        match &self.state {
            SinkEncoder::Running(enc) => enc.pending_output(),
            SinkEncoder::Pending(_) | SinkEncoder::Done => &[],
        }
    }

    /// Mark the first `n` pending bytes as sent.
    pub fn consume_output(&mut self, n: usize) {
        if let SinkEncoder::Running(enc) = &mut self.state {
            enc.consume_output(n);
        }
    }

    /// Append every pending byte to `into` and consume it; see
    /// [`RowEncoder::take_output`].
    pub fn take_output(&mut self, into: &mut Vec<u8>) {
        if let SinkEncoder::Running(enc) = &mut self.state {
            enc.take_output(into);
        }
    }

    /// Write every pending byte to `w`. Returns how many were written.
    #[cfg(feature = "std")]
    pub fn write_pending(&mut self, w: &mut impl std::io::Write) -> std::io::Result<usize> {
        let n = self.pending_output().len();
        if n > 0 {
            w.write_all(self.pending_output())?;
            self.consume_output(n);
        }
        Ok(n)
    }

    fn push_pending(&mut self) -> Result<(), SinkError> {
        let Some((rows, metadata)) = self.pending.take() else {
            return Ok(());
        };
        let decl = self
            .declaration
            .as_ref()
            .expect("pending strip was declared");
        let stride = decl.width as usize * decl.pixel_format.layout().bytes_per_pixel();
        let len = stride * rows as usize;
        // `PixelViewMut` does not carry `ColorOrigin` or `SampleClaims`, so
        // preserve them via `push_rows` when present; otherwise pass a mutable
        // view through `push_rows_in_place` so encoders can swizzle in place.
        let has_view_only_metadata =
            metadata.claims != zenpixels::SampleClaims::NONE || metadata.origin.is_some();
        let result = if has_view_only_metadata {
            let slice = PixelView::new(
                &self
                    .strip
                    .as_ref()
                    .expect("pending strip has storage")
                    .as_bytes()[..len],
                decl.width,
                rows,
                stride,
                &decl.pixel_format,
            )?;
            let SinkEncoder::Running(enc) = &mut self.state else {
                return Err(SinkError::from("EncoderSink: encoder not running"));
            };
            enc.push_rows(metadata.attach(slice))
        } else {
            let slice = PixelViewMut::new(
                &mut self
                    .strip
                    .as_mut()
                    .expect("pending strip has storage")
                    .as_bytes_mut()[..len],
                decl.width,
                rows,
                stride,
                &decl.pixel_format,
            )?
            .with_hdr(metadata.hdr);
            let SinkEncoder::Running(enc) = &mut self.state else {
                return Err(SinkError::from("EncoderSink: encoder not running"));
            };
            enc.push_rows_in_place(slice)
        };
        if let Err(error) = result {
            self.failed = true;
            return Err(Box::new(error));
        }
        self.rows_pushed += rows as u64;
        Ok(())
    }

    pub(crate) fn validate_completion(&self, info: &OutputInfo) -> Result<(), SinkError> {
        if self.finished
            && !self.failed
            && self.declaration.as_ref().is_some_and(|decl| {
                (decl.width, decl.height, &decl.pixel_format)
                    == (info.width, info.height, &info.native_format)
            })
        {
            Ok(())
        } else {
            Err("EncoderSink: decoder completion disagrees with finished rows".into())
        }
    }

    /// Push any pending strip and finish the encoder. Returns the bytes not
    /// already taken through [`consume_output`](Self::consume_output).
    pub fn finish(
        mut self,
    ) -> Result<EncodeOutput, EncoderSinkError<<S::RowEnc as RowEncoder>::Error>> {
        if !self.finished {
            DecodeRowSink::finish(&mut self).map_err(EncoderSinkError::Sink)?;
        }
        let SinkEncoder::Running(enc) = core::mem::replace(&mut self.state, SinkEncoder::Done)
        else {
            return Err(EncoderSinkError::Sink(
                "EncoderSink: encoder not running at finish".into(),
            ));
        };
        enc.finish().map_err(EncoderSinkError::Encoder)
    }
}

impl<S: RowEncodeStart> fmt::Debug for EncoderSink<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EncoderSink")
            .field("rows_pushed", &self.rows_pushed)
            .field("pending", &self.pending.is_some())
            .finish_non_exhaustive()
    }
}

impl<S: RowEncodeStart> DecodeRowSink for EncoderSink<S> {
    fn begin(&mut self, width: u32, height: u32, descriptor: PixelFormat) -> Result<(), SinkError> {
        if self.declaration.is_some() || self.failed {
            return Err("EncoderSink: begin called twice or after failure".into());
        }
        descriptor.validate()?;
        let declaration = EncodeDeclaration::new(width, height, descriptor);
        let SinkEncoder::Pending(starter) = core::mem::replace(&mut self.state, SinkEncoder::Done)
        else {
            self.failed = true;
            return Err("EncoderSink: begin called twice or after failure".into());
        };
        let enc = match starter.start(&declaration) {
            Ok(enc) => enc,
            Err(e) => {
                self.failed = true;
                return Err(Box::new(e));
            }
        };
        let timing = enc.plan().timing;
        let retention = enc.plan().retention;
        self.declaration = Some(declaration);
        self.timing = Some(timing);
        self.retention = Some(retention);
        self.state = SinkEncoder::Running(enc);
        Ok(())
    }

    fn max_buffer_rows(&self) -> core::num::NonZeroU32 {
        self.row_limit
    }

    fn provide_next_buffer(
        &mut self,
        strip: RowStrip,
        descriptor: &PixelFormat,
    ) -> Result<PixelViewMut<'_>, SinkError> {
        self.provide_buffer_with_metadata(
            BatchMeta::final_rows(strip.y),
            StripDimensions::new(strip.width, strip.height),
            descriptor,
            &RowMetadata::default(),
        )
    }

    fn provide_buffer_with_metadata(
        &mut self,
        meta: BatchMeta,
        size: StripDimensions,
        descriptor: &PixelFormat,
        metadata: &RowMetadata,
    ) -> Result<PixelViewMut<'_>, SinkError> {
        let StripDimensions { width, height } = size;
        let Some(decl) = &self.declaration else {
            return Err("EncoderSink: rows before begin".into());
        };
        if self.finished || self.failed {
            return Err("EncoderSink: rows after termination".into());
        }
        let next = self.rows_pushed + self.pending.as_ref().map_or(0, |(n, _)| u64::from(*n));
        if !meta.is_final
            || u64::from(meta.y) != next
            || width != decl.width
            || descriptor != &decl.pixel_format
            || height == 0
            || height > self.row_limit.get()
            || next + u64::from(height) > u64::from(decl.height)
        {
            return Err(
                "EncoderSink: strip disagrees with the declared raster order or spec".into(),
            );
        }
        self.push_pending()?;
        let stride = (width as usize)
            .checked_mul(descriptor.layout().bytes_per_pixel())
            .ok_or("EncoderSink: row too large")?;
        let len = stride
            .checked_mul(height as usize)
            .ok_or("EncoderSink: strip too large")?;
        let alignment = descriptor.layout().min_alignment();
        if self.strip.as_ref().is_none_or(|storage| {
            storage.byte_len() < len || storage.allocation_alignment() < alignment
        }) {
            self.strip = Some(
                PixelBuf::new(width, height, descriptor.clone())?
                    .into_parts()
                    .storage,
            );
        }
        self.pending = Some((height, metadata.clone()));
        let declared_spec = &self
            .declaration
            .as_ref()
            .expect("declaration verified above")
            .pixel_format;
        let storage = self.strip.as_mut().expect("strip storage installed");
        let view = PixelViewMut::new(
            &mut storage.as_bytes_mut()[..len],
            width,
            height,
            stride,
            declared_spec,
        )?;
        Ok(view.with_hdr(metadata.hdr.clone()))
    }

    fn push_rows(&mut self, meta: BatchMeta, rows: PixelView<'_>) -> Result<(), SinkError> {
        let Some(decl) = &self.declaration else {
            return Err("EncoderSink: rows before begin".into());
        };
        if self.finished || self.failed {
            return Err("EncoderSink: rows after termination".into());
        }
        let width = rows.width();
        let height = rows.height();
        let next = self.rows_pushed + self.pending.as_ref().map_or(0, |(n, _)| u64::from(*n));
        if !meta.is_final
            || u64::from(meta.y) != next
            || width != decl.width
            || rows.format() != &decl.pixel_format
            || height == 0
            || next + u64::from(height) > u64::from(decl.height)
        {
            return Err(
                "EncoderSink: strip disagrees with the declared raster order or spec".into(),
            );
        }
        self.push_pending()?;
        let SinkEncoder::Running(enc) = &mut self.state else {
            return Err(SinkError::from("EncoderSink: encoder not running"));
        };
        if let Err(error) = enc.push_rows(rows) {
            self.failed = true;
            return Err(Box::new(error));
        }
        self.rows_pushed += u64::from(height);
        Ok(())
    }

    fn push_strip(
        &mut self,
        meta: BatchMeta,
        strip: zenpixels::Strip<'_>,
    ) -> Result<(), SinkError> {
        let planar = match strip {
            zenpixels::Strip::Planar(p) => p,
            packed => {
                let rows = packed.into_pixel_view().ok_or_else(|| {
                    Box::new(zencodec::UnsupportedOperation::PixelFormat) as SinkError
                })?;
                return self.push_rows(meta, rows);
            }
        };
        let Some(decl) = &self.declaration else {
            return Err("EncoderSink: strip before begin".into());
        };
        let height = planar.height();
        let next = self.rows_pushed + self.pending.as_ref().map_or(0, |(n, _)| u64::from(*n));
        if self.finished
            || self.failed
            || !meta.is_final
            || u64::from(meta.y) != next
            || planar.width() != decl.width
            || height == 0
            || next + u64::from(height) > u64::from(decl.height)
            || planar.color() != Some(decl.pixel_format.color())
        {
            return Err("EncoderSink: native strip disagrees with declaration/order".into());
        }
        self.push_pending()?;
        let SinkEncoder::Running(enc) = &mut self.state else {
            return Err("EncoderSink: encoder not running".into());
        };
        if let Err(error) = enc.push_strip(zenpixels::Strip::Planar(planar)) {
            self.failed = true;
            return Err(Box::new(error));
        }
        self.rows_pushed += u64::from(height);
        Ok(())
    }

    fn finish(&mut self) -> Result<(), SinkError> {
        let Some(decl) = &self.declaration else {
            return Err("EncoderSink: finish before begin".into());
        };
        if self.finished || self.failed {
            return Err("EncoderSink: finish after termination".into());
        }
        let supplied = self.rows_pushed + self.pending.as_ref().map_or(0, |(n, _)| u64::from(*n));
        if supplied != u64::from(decl.height) {
            return Err("EncoderSink: finish before complete row coverage".into());
        }
        self.push_pending()?;
        self.finished = true;
        Ok(())
    }
}

impl<S: RowEncodeStart> OutputSink for EncoderSink<S> {
    type FinishError = EncoderSinkError<<S::RowEnc as RowEncoder>::Error>;

    fn output_timing(&self) -> Option<OutputTiming> {
        EncoderSink::output_timing(self)
    }

    fn input_retention(&self) -> Option<InputRetention> {
        EncoderSink::input_retention(self)
    }

    fn flush_pending_rows(&mut self) -> Result<(), SinkError> {
        EncoderSink::flush_pending_rows(self)
    }

    fn pending_output(&self) -> &[u8] {
        EncoderSink::pending_output(self)
    }

    fn consume_output(&mut self, n: usize) {
        EncoderSink::consume_output(self, n)
    }

    fn take_output(&mut self, into: &mut Vec<u8>) {
        EncoderSink::take_output(self, into)
    }

    fn validate_completion(&self, info: &OutputInfo) -> Result<(), SinkError> {
        EncoderSink::validate_completion(self, info)
    }

    fn finish_output(self) -> Result<EncodeOutput, Self::FinishError> {
        EncoderSink::finish(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zencodec::encode::{EncodePlan, RowEncodeFn};
    use zencodec::output_patch::OutputFinish;
    use zencodec::{ImageFormat, UnsupportedOperation};

    struct Rows {
        plan: EncodePlan,
        bytes: Vec<u8>,
    }
    impl Rows {
        fn start(_decl: &EncodeDeclaration) -> Result<Self, UnsupportedOperation> {
            Ok(Self {
                plan: EncodePlan::rows(OutputTiming::streaming(0)),
                bytes: alloc::vec![0xCC],
            })
        }
    }
    impl RowEncoder for Rows {
        type Error = UnsupportedOperation;
        fn reject(error: UnsupportedOperation) -> Self::Error {
            error
        }
        fn plan(&self) -> &EncodePlan {
            &self.plan
        }
        fn push_rows(&mut self, rows: PixelView<'_>) -> Result<(), Self::Error> {
            if rows.row(0)[0] == 0xFF {
                return Err(UnsupportedOperation::PixelFormat);
            }
            self.bytes.extend_from_slice(rows.row(0));
            Ok(())
        }
        fn pending_output(&self) -> &[u8] {
            &self.bytes
        }
        fn finish_output(self) -> Result<OutputFinish<EncodeOutput>, Self::Error> {
            Ok(OutputFinish::forward(EncodeOutput::new(
                self.bytes,
                ImageFormat::Png,
            )))
        }
    }

    #[test]
    fn checked_strip_order_mismatch_and_terminal_calls_preserve_accepted_bytes() {
        let spec = PixelFormat::RGB8_SRGB;
        let alternate = PixelFormat::RGB8_DISPLAY_P3;
        let mut sink = EncoderSink::new(RowEncodeFn::new(Rows::start))
            .with_max_buffer_rows(core::num::NonZeroU32::MIN);
        assert!(
            sink.provide_next_buffer(RowStrip::new(0, 1, 1), &spec)
                .is_err()
        );
        DecodeRowSink::begin(&mut sink, 1, 2, spec.clone()).unwrap();
        assert!(DecodeRowSink::begin(&mut sink, 1, 2, spec.clone()).is_err());
        assert!(
            sink.provide_next_buffer(RowStrip::new(1, 1, 1), &spec)
                .is_err()
        );
        assert!(
            sink.provide_next_buffer(RowStrip::new(0, 1, 2), &spec)
                .is_err()
        );
        sink.provide_next_buffer(RowStrip::new(0, 1, 1), &spec)
            .unwrap()
            .row_mut(0)
            .copy_from_slice(&[1, 2, 3]);
        assert!(
            sink.provide_next_buffer(RowStrip::new(0, 1, 1), &spec)
                .is_err()
        );
        assert!(
            sink.provide_next_buffer(RowStrip::new(1, 1, 1), &alternate)
                .is_err()
        );
        assert!(DecodeRowSink::finish(&mut sink).is_err());
        assert_eq!(sink.pending_output(), &[0xCC]);
        sink.provide_next_buffer(RowStrip::new(1, 1, 1), &spec)
            .unwrap()
            .row_mut(0)
            .copy_from_slice(&[4, 5, 6]);
        assert_eq!(sink.rows_pushed(), 1);
        DecodeRowSink::finish(&mut sink).unwrap();
        assert!(DecodeRowSink::finish(&mut sink).is_err());
        assert!(
            sink.provide_next_buffer(RowStrip::new(2, 1, 1), &spec)
                .is_err()
        );
        assert_eq!(sink.finish().unwrap().data(), &[0xCC, 1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn native_row_refusal_remains_primary_and_keeps_confirmed_prefix() {
        let spec = PixelFormat::RGB8_SRGB;
        let mut sink = EncoderSink::new(RowEncodeFn::new(Rows::start));
        sink.begin(1, 2, spec.clone()).unwrap();
        sink.provide_next_buffer(RowStrip::new(0, 1, 1), &spec)
            .unwrap()
            .row_mut(0)
            .copy_from_slice(&[1, 2, 3]);
        sink.provide_next_buffer(RowStrip::new(1, 1, 1), &spec)
            .unwrap()
            .row_mut(0)
            .fill(0xFF);
        let error = DecodeRowSink::finish(&mut sink).unwrap_err();
        assert_eq!(
            zencodec::find_cause::<UnsupportedOperation>(error.as_ref()),
            Some(&UnsupportedOperation::PixelFormat)
        );
        assert_eq!(sink.pending_output(), &[0xCC, 1, 2, 3]);
        assert_eq!(sink.rows_pushed(), 1);
    }

    #[test]
    fn encoder_sink_preserves_display_p3_icc_color_and_row_metadata_handoff() {
        use alloc::sync::Arc;
        use zenpixels::{
            AlphaMode, ColorOrigin, ColorSpace, ContentLightLevel, HdrMetadata, RenderingIntent,
            SampleLayout,
        };

        let mut raw_icc = alloc::vec![0u8; 132];
        raw_icc[0..4].copy_from_slice(&132u32.to_be_bytes());
        raw_icc[12..16].copy_from_slice(b"mntr");
        raw_icc[16..20].copy_from_slice(b"RGB ");
        raw_icc[20..24].copy_from_slice(b"XYZ ");
        raw_icc[36..40].copy_from_slice(b"acsp");
        let icc_bytes: Arc<[u8]> = Arc::from(raw_icc);
        let color = ColorSpace::from_icc(
            Arc::clone(&icc_bytes),
            AlphaMode::None,
            RenderingIntent::Perceptual,
        )
        .unwrap();
        let icc_spec = PixelFormat::new(SampleLayout::RGB8, color).unwrap();
        let mut hdr = HdrMetadata::default();
        hdr.content_light_level = Some(ContentLightLevel::new(1000, 400));
        let mut row_meta = RowMetadata::default();
        row_meta.hdr = hdr.clone();
        row_meta.origin = Some(ColorOrigin::from_icc(Arc::clone(&icc_bytes)));

        struct InspectRows {
            plan: EncodePlan,
            declared_format: PixelFormat,
            observed_formats: Vec<PixelFormat>,
            observed_hdr: Vec<HdrMetadata>,
            observed_origins: Vec<Option<ColorOrigin>>,
            bytes: Vec<u8>,
        }
        impl RowEncoder for InspectRows {
            type Error = UnsupportedOperation;
            fn reject(error: UnsupportedOperation) -> Self::Error {
                error
            }
            fn plan(&self) -> &EncodePlan {
                &self.plan
            }
            fn push_rows(&mut self, rows: PixelView<'_>) -> Result<(), Self::Error> {
                self.observed_formats.push(rows.format().clone());
                self.observed_hdr.push(rows.hdr());
                self.observed_origins.push(rows.origin().cloned());
                self.bytes.extend_from_slice(rows.row(0));
                Ok(())
            }
            fn pending_output(&self) -> &[u8] {
                &self.bytes
            }
            fn finish_output(self) -> Result<OutputFinish<EncodeOutput>, Self::Error> {
                assert_eq!(self.observed_formats.len(), 2);
                assert!(
                    self.observed_formats
                        .iter()
                        .all(|f| f == &self.declared_format)
                );
                Ok(OutputFinish::forward(EncodeOutput::new(
                    self.bytes,
                    ImageFormat::Png,
                )))
            }
        }

        // Verify both Display P3 and ICC-carrying PixelFormats plus HDR/origin RowMetadata.
        for spec in [PixelFormat::RGB8_DISPLAY_P3, icc_spec] {
            let expected_spec = spec.clone();
            let mut sink = EncoderSink::new(RowEncodeFn::new(
                move |decl: &EncodeDeclaration| -> Result<InspectRows, UnsupportedOperation> {
                    assert_eq!(decl.pixel_format, expected_spec);
                    Ok(InspectRows {
                        plan: EncodePlan::rows(OutputTiming::streaming(0)),
                        declared_format: decl.pixel_format.clone(),
                        observed_formats: Vec::new(),
                        observed_hdr: Vec::new(),
                        observed_origins: Vec::new(),
                        bytes: Vec::new(),
                    })
                },
            ));
            sink.begin(1, 2, spec.clone()).unwrap();
            sink.provide_buffer_with_metadata(
                BatchMeta::final_rows(0),
                StripDimensions::new(1, 1),
                &spec,
                &row_meta,
            )
            .unwrap()
            .row_mut(0)
            .copy_from_slice(&[10, 20, 30]);
            sink.provide_buffer_with_metadata(
                BatchMeta::final_rows(1),
                StripDimensions::new(1, 1),
                &spec,
                &row_meta,
            )
            .unwrap()
            .row_mut(0)
            .copy_from_slice(&[40, 50, 60]);
            DecodeRowSink::finish(&mut sink).unwrap();
            let enc = sink
                .row_encoder()
                .expect("started encoder retained until finish");
            assert_eq!(enc.observed_hdr, alloc::vec![hdr.clone(), hdr.clone()]);
            assert_eq!(
                enc.observed_origins,
                alloc::vec![
                    Some(ColorOrigin::from_icc(Arc::clone(&icc_bytes))),
                    Some(ColorOrigin::from_icc(Arc::clone(&icc_bytes))),
                ]
            );
            assert_eq!(sink.finish().unwrap().data(), &[10, 20, 30, 40, 50, 60]);
        }
    }

    #[test]
    fn planar_bounds_refusal_preserves_pending_caller_loan() {
        struct Accept {
            plan: EncodePlan,
            bytes: Vec<u8>,
            rows: u32,
        }
        impl RowEncoder for Accept {
            type Error = UnsupportedOperation;
            fn reject(e: Self::Error) -> Self::Error {
                e
            }
            fn plan(&self) -> &EncodePlan {
                &self.plan
            }
            fn pending_output(&self) -> &[u8] {
                &self.bytes
            }
            fn push_rows(&mut self, p: PixelView<'_>) -> Result<(), Self::Error> {
                self.rows += p.height();
                self.bytes.push(1);
                Ok(())
            }
            fn push_planar(&mut self, p: zenpixels::PlanarView<'_>) -> Result<(), Self::Error> {
                self.rows += p.height();
                self.bytes.push(2);
                Ok(())
            }
            fn finish_output(self) -> Result<OutputFinish<EncodeOutput>, Self::Error> {
                Ok(OutputFinish::forward(EncodeOutput::new(
                    self.bytes,
                    ImageFormat::Pnm,
                )))
            }
        }
        let mut sink = EncoderSink::new(RowEncodeFn::new(|_: &EncodeDeclaration| {
            Ok::<_, UnsupportedOperation>(Accept {
                plan: EncodePlan::rows(OutputTiming::streaming(0)),
                bytes: alloc::vec![77],
                rows: 0,
            })
        }));
        sink.begin(2, 16, PixelFormat::GRAY8_SRGB).unwrap();
        sink.provide_next_buffer(
            zencodec::decode::RowStrip::new(0, 2, 16),
            &PixelFormat::GRAY8_SRGB,
        )
        .unwrap()
        .row_mut(0)
        .fill(9);
        let bytes = [0u8; 32];
        let plane = zenpixels::PlaneView::from_samples(
            &bytes,
            2,
            16,
            zenpixels::PlaneFormat::new(zenpixels::PlaneRole::Y, zenpixels::SampleType::U8),
        )
        .unwrap();
        let p = zenpixels::PlanarView::new(2, 16, &[plane])
            .unwrap()
            .with_color(zenpixels::ColorSpace::GRAY_SRGB);
        assert!(
            sink.push_strip(BatchMeta::final_rows(16), zenpixels::Strip::Planar(p))
                .is_err()
        );
        assert_eq!(sink.rows_pushed, 0);
        assert_eq!(sink.pending.as_ref().map(|p| p.0), Some(16));
        let enc = sink.row_encoder().unwrap();
        assert_eq!(enc.rows, 0);
        assert_eq!(enc.pending_output(), &[77]);
        assert!(!sink.failed);
    }

    #[test]
    fn encoder_sink_forwards_native_plane_pointers_without_packed_storage() {
        struct Native {
            plan: EncodePlan,
            ptr: usize,
            rows: u32,
        }
        impl RowEncoder for Native {
            type Error = UnsupportedOperation;
            fn reject(e: Self::Error) -> Self::Error {
                e
            }
            fn plan(&self) -> &EncodePlan {
                &self.plan
            }
            fn push_planar(&mut self, p: zenpixels::PlanarView<'_>) -> Result<(), Self::Error> {
                assert_eq!(p.planes()[0].row(0).as_ptr() as usize, self.ptr);
                self.rows += p.height();
                Ok(())
            }
            fn finish_output(self) -> Result<OutputFinish<EncodeOutput>, Self::Error> {
                Ok(OutputFinish::forward(EncodeOutput::new(
                    alloc::vec![self.rows as u8],
                    ImageFormat::Pnm,
                )))
            }
        }
        let bytes = [10u8, 20, 30, 40];
        let ptr = bytes.as_ptr() as usize;
        let mut sink = EncoderSink::new(RowEncodeFn::new(move |_: &EncodeDeclaration| {
            Ok::<_, UnsupportedOperation>(Native {
                plan: EncodePlan::rows(OutputTiming::streaming(0)),
                ptr,
                rows: 0,
            })
        }));
        sink.begin(2, 2, PixelFormat::GRAY8_SRGB).unwrap();
        let p = zenpixels::PlaneView::from_samples(
            &bytes,
            2,
            2,
            zenpixels::PlaneFormat::new(zenpixels::PlaneRole::Y, zenpixels::SampleType::U8),
        )
        .unwrap();
        let p = zenpixels::PlanarView::new(2, 2, &[p])
            .unwrap()
            .with_color(zenpixels::ColorSpace::GRAY_SRGB);
        sink.push_strip(BatchMeta::final_rows(0), zenpixels::Strip::Planar(p))
            .unwrap();
        assert!(sink.strip.is_none());
        DecodeRowSink::finish(&mut sink).unwrap();
        assert_eq!(sink.finish().unwrap().data(), &[2]);
    }

    #[test]
    fn encoder_sink_push_rows_forwards_zero_copy_without_strip_allocation() {
        use zenpixels::{ColorOrigin, ContentLightLevel, HdrMetadata};

        struct DirectEnc {
            plan: EncodePlan,
            seen_origins: Vec<Option<ColorOrigin>>,
            seen_hdr: Vec<HdrMetadata>,
            bytes: Vec<u8>,
        }
        impl RowEncoder for DirectEnc {
            type Error = UnsupportedOperation;
            fn reject(op: UnsupportedOperation) -> Self::Error {
                op
            }
            fn plan(&self) -> &EncodePlan {
                &self.plan
            }
            fn push_rows(&mut self, rows: PixelView<'_>) -> Result<(), Self::Error> {
                self.seen_origins.push(rows.origin().cloned());
                self.seen_hdr.push(rows.hdr());
                for y in 0..rows.height() {
                    self.bytes.extend_from_slice(rows.row(y));
                }
                Ok(())
            }
            fn finish_output(self) -> Result<OutputFinish<EncodeOutput>, Self::Error> {
                Ok(OutputFinish::forward(EncodeOutput::new(
                    self.bytes,
                    ImageFormat::Pnm,
                )))
            }
        }

        let spec = PixelFormat::RGB8_SRGB;
        let origin = ColorOrigin::from_cicp(zencodec::Cicp::DISPLAY_P3);
        let hdr = HdrMetadata::new(Some(ContentLightLevel::new(900, 300)), None);
        // Set max_buffer_rows(1) to verify `push_rows` accepts multi-row views
        // without lending or allocating `self.strip`.
        let mut sink = EncoderSink::new(RowEncodeFn::new(|_decl: &EncodeDeclaration| {
            Ok::<_, UnsupportedOperation>(DirectEnc {
                plan: EncodePlan::rows(OutputTiming::streaming(0))
                    .with_retention(InputRetention::bounded_strip(2)),
                seen_origins: Vec::new(),
                seen_hdr: Vec::new(),
                bytes: Vec::new(),
            })
        }))
        .with_max_buffer_rows(core::num::NonZeroU32::MIN);

        sink.begin(2, 4, spec.clone()).unwrap();
        assert_eq!(
            sink.input_retention(),
            Some(InputRetention::bounded_strip(2))
        );

        let raw: Vec<u8> = (0..24).collect();
        let view = PixelView::new(&raw, 2, 4, 6, &spec)
            .unwrap()
            .with_origin(&origin)
            .with_hdr(hdr.clone());
        // Wrong y rejected before pushing.
        assert!(
            sink.push_rows(BatchMeta::final_rows(1), view.clone())
                .is_err()
        );
        // Provisional rejected.
        assert!(
            sink.push_rows(BatchMeta::new(0, false), view.clone())
                .is_err()
        );
        // Valid 4-row direct push succeeds immediately with zero `self.strip` allocation.
        sink.push_rows(BatchMeta::final_rows(0), view).unwrap();
        assert!(sink.strip.is_none());
        assert_eq!(sink.rows_pushed(), 4);
        assert_eq!(
            sink.row_encoder().unwrap().seen_origins,
            alloc::vec![Some(origin)]
        );
        assert_eq!(sink.row_encoder().unwrap().seen_hdr, alloc::vec![hdr]);

        DecodeRowSink::finish(&mut sink).unwrap();
        assert_eq!(sink.finish().unwrap().data(), raw.as_slice());
    }

    #[test]
    fn encoder_sink_dispatches_push_rows_in_place_when_no_origin_or_claims() {
        use zenpixels::{ColorOrigin, ContentLightLevel, HdrMetadata};

        struct InPlaceEnc {
            plan: EncodePlan,
            in_place_calls: usize,
            immutable_calls: usize,
            seen_hdr: Vec<HdrMetadata>,
            bytes: Vec<u8>,
        }
        impl RowEncoder for InPlaceEnc {
            type Error = UnsupportedOperation;
            fn reject(op: UnsupportedOperation) -> Self::Error {
                op
            }
            fn plan(&self) -> &EncodePlan {
                &self.plan
            }
            fn push_rows(&mut self, rows: PixelView<'_>) -> Result<(), Self::Error> {
                self.immutable_calls += 1;
                self.seen_hdr.push(rows.hdr());
                for y in 0..rows.height() {
                    self.bytes.extend_from_slice(rows.row(y));
                }
                Ok(())
            }
            fn push_rows_in_place(
                &mut self,
                mut rows: PixelViewMut<'_>,
            ) -> Result<(), Self::Error> {
                self.in_place_calls += 1;
                self.seen_hdr.push(rows.hdr());
                for y in 0..rows.height() {
                    for b in rows.row_mut(y) {
                        *b ^= 0xFF;
                    }
                    self.bytes.extend_from_slice(rows.as_view().row(y));
                }
                Ok(())
            }
            fn finish_output(self) -> Result<OutputFinish<EncodeOutput>, Self::Error> {
                Ok(OutputFinish::forward(EncodeOutput::new(
                    self.bytes,
                    ImageFormat::Pnm,
                )))
            }
        }

        let spec = PixelFormat::RGB8_SRGB;
        let hdr = HdrMetadata::new(Some(ContentLightLevel::new(1000, 400)), None);
        let mut hdr_only_meta = RowMetadata::default();
        hdr_only_meta.hdr = hdr.clone();
        let mut origin_meta = RowMetadata::default();
        origin_meta.hdr = hdr.clone();
        origin_meta.origin = Some(ColorOrigin::from_cicp(zencodec::Cicp::SRGB));

        let mut sink = EncoderSink::new(RowEncodeFn::new(|_decl: &EncodeDeclaration| {
            Ok::<_, UnsupportedOperation>(InPlaceEnc {
                plan: EncodePlan::rows(OutputTiming::streaming(0)),
                in_place_calls: 0,
                immutable_calls: 0,
                seen_hdr: Vec::new(),
                bytes: Vec::new(),
            })
        }));
        sink.begin(1, 2, spec.clone()).unwrap();
        // Row 0: HDR-only metadata -> uses push_rows_in_place (XORs [1, 2, 3]).
        sink.provide_buffer_with_metadata(
            BatchMeta::final_rows(0),
            StripDimensions::new(1, 1),
            &spec,
            &hdr_only_meta,
        )
        .unwrap()
        .row_mut(0)
        .copy_from_slice(&[1, 2, 3]);
        sink.flush_pending_rows().unwrap();
        assert_eq!(sink.rows_pushed(), 1);
        assert_eq!(sink.row_encoder().unwrap().in_place_calls, 1);
        assert_eq!(sink.row_encoder().unwrap().immutable_calls, 0);

        // Row 1: has ColorOrigin -> falls back to immutable push_rows preserving origin.
        sink.provide_buffer_with_metadata(
            BatchMeta::final_rows(1),
            StripDimensions::new(1, 1),
            &spec,
            &origin_meta,
        )
        .unwrap()
        .row_mut(0)
        .copy_from_slice(&[4, 5, 6]);
        DecodeRowSink::finish(&mut sink).unwrap();
        let enc = sink.row_encoder().unwrap();
        assert_eq!(enc.in_place_calls, 1);
        assert_eq!(enc.immutable_calls, 1);
        assert_eq!(enc.seen_hdr, alloc::vec![hdr.clone(), hdr]);
        assert_eq!(sink.finish().unwrap().data(), &[!1, !2, !3, 4, 5, 6]);
    }
    #[test]
    fn deferred_color_declines_without_starting_a_generic_encoder() {
        let mut sink = EncoderSink::new(RowEncodeFn::new(
            |_: &EncodeDeclaration| -> Result<Rows, UnsupportedOperation> {
                panic!("declined admission must not start an encoder")
            },
        ));
        let header = zencodec::ImageInfo::new(1, 1, ImageFormat::Jpeg);
        assert!(
            !sink
                .begin_deferred_color(
                    1,
                    1,
                    zencodec::decode::DeferredColorDelivery::Packed,
                    PixelFormat::RGB8_SRGB,
                    &header
                )
                .unwrap()
        );
        assert!(sink.pending_output().is_empty());
        assert_eq!(sink.rows_pushed(), 0);
        assert!(
            sink.finish_deferred_color(
                &zencodec::decode::OutputInfo::full_decode(1, 1, PixelFormat::RGB8_SRGB),
                &header
            )
            .is_err()
        );
        assert!(sink.pending_output().is_empty());
    }
}
