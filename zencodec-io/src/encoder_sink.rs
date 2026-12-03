//! Transcode without an intermediate image: a sink that hands the decoder
//! its own strip buffer and pushes each finished strip into a [`RowEncoder`].

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::fmt;

use zencodec::decode::{
    BatchMeta, DecodeRowSink, OutputInfo, RowMetadata, RowStrip, SinkError, StripDimensions,
};
use zencodec::encode::{
    BufferedEncode, EncodeDeclaration, EncodeOutput, Encoder, OutputTiming, RowEncodeStart,
    RowEncoder, StartedRowEncoder,
};
use zenpixels::{
    ByteStorage, ByteStorageMut, PixelBuf, PixelFormat, PixelStorage, PixelView, PixelViewMut,
};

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
/// decoder writes straight into the bytes the encoder reads; the strip is
/// pushed on the next `provide_next_buffer` or on `finish`. No pixel is
/// copied by this handoff; the encoder may copy or retain its own input/state.
///
/// Drain encoded bytes between decode steps with
/// [`pending_output`](Self::pending_output) and
/// [`consume_output`](Self::consume_output) to keep output memory bounded.
/// That bounds queued encoded bytes only. Awaiting a slow writer can keep
/// much larger raw/intermediate allocations alive; output timing alone does
/// not establish when those allocations are released.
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
    /// The sink pushes each strip when the decoder asks for the next one,
    /// so one strip more than the encoder's
    /// [`lag_rows`](OutputTiming::lag_rows) can wait here.
    pub fn output_timing(&self) -> Option<OutputTiming> {
        self.timing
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
        let slice = PixelView::new(
            self.strip
                .as_ref()
                .expect("pending strip has storage")
                .as_bytes(),
            decl.width,
            rows,
            stride,
            &decl.pixel_format,
        )?;
        let SinkEncoder::Running(enc) = &mut self.state else {
            return Err(SinkError::from("EncoderSink: encoder not running"));
        };
        if let Err(error) = enc.push_rows(metadata.attach(slice)) {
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
        self.declaration = Some(declaration);
        self.timing = Some(timing);
        self.state = SinkEncoder::Running(enc);
        Ok(())
    }

    fn max_buffer_rows(&self) -> core::num::NonZeroU32 {
        self.row_limit
    }

    fn provide_next_buffer(
        &mut self,
        strip: RowStrip,
        descriptor: PixelFormat,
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
        descriptor: PixelFormat,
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
            || descriptor != decl.pixel_format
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
        Ok(view.with_hdr(metadata.hdr))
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
            sink.provide_next_buffer(RowStrip::new(0, 1, 1), spec.clone())
                .is_err()
        );
        DecodeRowSink::begin(&mut sink, 1, 2, spec.clone()).unwrap();
        assert!(DecodeRowSink::begin(&mut sink, 1, 2, spec.clone()).is_err());
        assert!(
            sink.provide_next_buffer(RowStrip::new(1, 1, 1), spec.clone())
                .is_err()
        );
        assert!(
            sink.provide_next_buffer(RowStrip::new(0, 1, 2), spec.clone())
                .is_err()
        );
        sink.provide_next_buffer(RowStrip::new(0, 1, 1), spec.clone())
            .unwrap()
            .row_mut(0)
            .copy_from_slice(&[1, 2, 3]);
        assert!(
            sink.provide_next_buffer(RowStrip::new(0, 1, 1), spec.clone())
                .is_err()
        );
        assert!(
            sink.provide_next_buffer(RowStrip::new(1, 1, 1), alternate)
                .is_err()
        );
        assert!(DecodeRowSink::finish(&mut sink).is_err());
        assert_eq!(sink.pending_output(), &[0xCC]);
        sink.provide_next_buffer(RowStrip::new(1, 1, 1), spec.clone())
            .unwrap()
            .row_mut(0)
            .copy_from_slice(&[4, 5, 6]);
        assert_eq!(sink.rows_pushed(), 1);
        DecodeRowSink::finish(&mut sink).unwrap();
        assert!(DecodeRowSink::finish(&mut sink).is_err());
        assert!(
            sink.provide_next_buffer(RowStrip::new(2, 1, 1), spec)
                .is_err()
        );
        assert_eq!(sink.finish().unwrap().data(), &[0xCC, 1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn native_row_refusal_remains_primary_and_keeps_confirmed_prefix() {
        let spec = PixelFormat::RGB8_SRGB;
        let mut sink = EncoderSink::new(RowEncodeFn::new(Rows::start));
        sink.begin(1, 2, spec.clone()).unwrap();
        sink.provide_next_buffer(RowStrip::new(0, 1, 1), spec.clone())
            .unwrap()
            .row_mut(0)
            .copy_from_slice(&[1, 2, 3]);
        sink.provide_next_buffer(RowStrip::new(1, 1, 1), spec)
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
        row_meta.hdr = hdr;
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
                spec.clone(),
                &row_meta,
            )
            .unwrap()
            .row_mut(0)
            .copy_from_slice(&[10, 20, 30]);
            sink.provide_buffer_with_metadata(
                BatchMeta::final_rows(1),
                StripDimensions::new(1, 1),
                spec.clone(),
                &row_meta,
            )
            .unwrap()
            .row_mut(0)
            .copy_from_slice(&[40, 50, 60]);
            DecodeRowSink::finish(&mut sink).unwrap();
            let enc = sink
                .row_encoder()
                .expect("started encoder retained until finish");
            assert_eq!(enc.observed_hdr, alloc::vec![hdr, hdr]);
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
}
