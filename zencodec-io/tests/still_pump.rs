//! Integration tests for `StillStreamPump`, `OutputSink`, `IoScratch`,
//! `DriveOptions::with_output_flush_bytes`, and `AsyncSource::as_shared_bytes`.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

use zencodec::decode::{
    BatchMeta, DecodeRowSink, Event, IncrementalDecode, Input, InputRequest, OutputInfo, Progress,
    RowStrip, SinkError, StepError,
};
use zencodec::encode::{
    EncodeDeclaration, EncodeOutput, EncodePlan, OutputBuffer, OutputTiming, RowEncodeStart,
    RowEncoder,
};
use zencodec::output_patch::OutputFinish;
use zencodec::source::{AccessPattern, ReadAt};
use zencodec::{ImageFormat, ImageInfo, UnsupportedOperation};
use zencodec_io::{
    CollectSink, DriveOptions, EncoderSink, IoLimits, IoScratch, OutputSink, StillPumpEvent,
    StillStreamPump, drive_from_read_at_with_scratch,
};
use zenpixels::{PixelFormat, PixelView, PixelViewMut};

const DESC: PixelFormat = PixelFormat::RGBA8_SRGB;

#[derive(Debug)]
struct TestErr(&'static str);

impl fmt::Display for TestErr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl core::error::Error for TestErr {}

/// Simple synthetic sequential stream: 8-byte header `[w: u32 LE, h: u32 LE]`
/// followed by `h` rows of `w * 4` RGBA8 bytes.
fn make_seq_file(w: u32, h: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + (w * h * 4) as usize);
    out.extend_from_slice(&w.to_le_bytes());
    out.extend_from_slice(&h.to_le_bytes());
    for y in 0..h {
        for x in 0..w {
            out.extend_from_slice(&[x as u8, y as u8, (x ^ y) as u8, 0xFF]);
        }
    }
    out
}

struct SeqDecoder {
    w: u32,
    h: u32,
    y: u32,
    header_done: bool,
    info: Option<ImageInfo>,
    req: [InputRequest; 1],
}

impl SeqDecoder {
    fn new() -> Self {
        Self {
            w: 0,
            h: 0,
            y: 0,
            header_done: false,
            info: None,
            req: [InputRequest::at_least(0, 8)],
        }
    }
}

impl IncrementalDecode for SeqDecoder {
    type Error = TestErr;

    fn step(
        &mut self,
        input: Input<'_>,
        sink: &mut dyn DecodeRowSink,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Progress, StepError<Self::Error>> {
        if let Some(p) = pulse {
            p.check().map_err(StepError::Cancelled)?;
        }
        if !self.header_done {
            if input.bytes.len() < 8 {
                self.req[0] = InputRequest::at_least(input.offset, 8);
                return Ok(Progress::need(0));
            }
            self.w = u32::from_le_bytes(input.bytes[0..4].try_into().unwrap());
            self.h = u32::from_le_bytes(input.bytes[4..8].try_into().unwrap());
            sink.begin(self.w, self.h, DESC).map_err(StepError::Sink)?;
            self.header_done = true;
            self.info = Some(ImageInfo::new(self.w, self.h, ImageFormat::Pnm));
            return Ok(Progress::new(
                8,
                Event::Metadata(zencodec::decode::MetadataUpdate::HeaderReady),
            ));
        }
        if self.y == self.h {
            sink.finish().map_err(StepError::Sink)?;
            return Ok(Progress::new(
                0,
                Event::Done(OutputInfo::full_decode(self.w, self.h, DESC)),
            ));
        }
        let row_bytes = (self.w * 4) as usize;
        if input.bytes.len() < row_bytes {
            self.req[0] = InputRequest::at_least(input.offset, row_bytes);
            return Ok(Progress::need(0));
        }
        let mut dst = sink
            .provide_next_buffer(RowStrip::new(self.y, self.w, 1), &DESC)
            .map_err(StepError::Sink)?;
        dst.row_mut(0).copy_from_slice(&input.bytes[..row_bytes]);
        let meta = BatchMeta::final_rows(self.y);
        self.y += 1;
        Ok(Progress::new(row_bytes, Event::Rows { meta, rows: 1 }))
    }

    fn requested(&self) -> &[InputRequest] {
        &self.req
    }

    fn info(&self) -> Option<&ImageInfo> {
        self.info.as_ref()
    }

    fn output_pixel_format(&self) -> Option<PixelFormat> {
        Some(DESC)
    }

    fn access_pattern(&self) -> AccessPattern {
        AccessPattern::Sequential
    }

    fn streams_before_eof(&self) -> Option<bool> {
        self.info.as_ref().map(|_| true)
    }
}

/// One-byte-expansion decoder: consumes 1 byte and emits `h` rows of `w` pixels.
struct BurstDecoder {
    w: u32,
    h: u32,
    y: u32,
    started: bool,
    req: [InputRequest; 1],
}

impl BurstDecoder {
    fn new(w: u32, h: u32) -> Self {
        Self {
            w,
            h,
            y: 0,
            started: false,
            req: [InputRequest::at_least(0, 1)],
        }
    }
}

impl IncrementalDecode for BurstDecoder {
    type Error = TestErr;

    fn step(
        &mut self,
        input: Input<'_>,
        sink: &mut dyn DecodeRowSink,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Progress, StepError<Self::Error>> {
        if let Some(p) = pulse {
            p.check().map_err(StepError::Cancelled)?;
        }
        if !self.started {
            if input.bytes.is_empty() {
                return Ok(Progress::need(0));
            }
            sink.begin(self.w, self.h, DESC).map_err(StepError::Sink)?;
            self.started = true;
            return Ok(Progress::new(
                1,
                Event::Metadata(zencodec::decode::MetadataUpdate::HeaderReady),
            ));
        }
        if self.y == self.h {
            sink.finish().map_err(StepError::Sink)?;
            return Ok(Progress::new(
                0,
                Event::Done(OutputInfo::full_decode(self.w, self.h, DESC)),
            ));
        }
        let mut dst = sink
            .provide_next_buffer(RowStrip::new(self.y, self.w, 1), &DESC)
            .map_err(StepError::Sink)?;
        dst.row_mut(0).fill(self.y as u8);
        let meta = BatchMeta::final_rows(self.y);
        self.y += 1;
        Ok(Progress::new(0, Event::Rows { meta, rows: 1 }))
    }

    fn requested(&self) -> &[InputRequest] {
        &self.req
    }

    fn info(&self) -> Option<&ImageInfo> {
        None
    }

    fn output_pixel_format(&self) -> Option<PixelFormat> {
        Some(DESC)
    }

    fn access_pattern(&self) -> AccessPattern {
        AccessPattern::Sequential
    }

    fn streams_before_eof(&self) -> Option<bool> {
        self.started.then_some(true)
    }
}

struct StreamingRawStart {
    peak_pending: Arc<AtomicUsize>,
}

struct StreamingRawEnc {
    plan: EncodePlan,
    out: OutputBuffer,
    peak_pending: Arc<AtomicUsize>,
}

impl RowEncodeStart for StreamingRawStart {
    type RowEnc = StreamingRawEnc;
    type Error = UnsupportedOperation;

    fn start(self, decl: &EncodeDeclaration) -> Result<StreamingRawEnc, Self::Error> {
        let mut out = OutputBuffer::new();
        out.push(&decl.width.to_le_bytes());
        out.push(&decl.height.to_le_bytes());
        self.peak_pending.fetch_max(out.pending().len(), SeqCst);
        Ok(StreamingRawEnc {
            plan: EncodePlan::rows(OutputTiming::streaming(0)),
            out,
            peak_pending: self.peak_pending,
        })
    }
}

impl RowEncoder for StreamingRawEnc {
    type Error = UnsupportedOperation;

    fn reject(op: UnsupportedOperation) -> Self::Error {
        op
    }

    fn plan(&self) -> &EncodePlan {
        &self.plan
    }

    fn push_rows(&mut self, rows: PixelView<'_>) -> Result<(), Self::Error> {
        for y in 0..rows.height() {
            self.out.push(rows.row(y));
        }
        self.peak_pending
            .fetch_max(self.out.pending().len(), SeqCst);
        Ok(())
    }

    fn pending_output(&self) -> &[u8] {
        self.out.pending()
    }

    fn consume_output(&mut self, n: usize) {
        self.out.consume(n);
    }

    fn finish_output(self) -> Result<OutputFinish<EncodeOutput>, Self::Error> {
        Ok(OutputFinish::forward(EncodeOutput::new(
            self.out.into_remaining(),
            ImageFormat::Pnm,
        )))
    }
}

#[test]
fn still_stream_pump_emits_output_before_eof_on_open_pipe_chunks() {
    let file = make_seq_file(16, 64); // 8 + 4096 bytes
    let peak = Arc::new(AtomicUsize::new(0));
    let sink = EncoderSink::new(StreamingRawStart {
        peak_pending: peak.clone(),
    });
    let opts = DriveOptions::new(0, 256).with_output_flush_bytes(256);
    let mut pump = StillStreamPump::new(SeqDecoder::new(), sink, opts);

    let mut pos = 0usize;
    let mut encoded = Vec::new();
    let mut first_output_input_pos = None;
    let mut output_ready_events = 0usize;

    loop {
        match pump.step(None).unwrap() {
            StillPumpEvent::NeedInput => {
                if !pump.pending_output().is_empty() {
                    if first_output_input_pos.is_none() {
                        first_output_input_pos = Some(pos);
                    }
                    pump.take_output(&mut encoded);
                }
                let chunk_len = 128.min(file.len() - pos);
                let is_eof = pos + chunk_len == file.len();
                pump.supply_input(pos as u64, &file[pos..pos + chunk_len], is_eof)
                    .unwrap();
                pos += chunk_len;
            }
            StillPumpEvent::OutputReady => {
                output_ready_events += 1;
                if first_output_input_pos.is_none() {
                    first_output_input_pos = Some(pos);
                }
                pump.take_output(&mut encoded);
            }
            StillPumpEvent::Yield => {}
            StillPumpEvent::Done(_) => {
                pump.take_output(&mut encoded);
                break;
            }
            _ => unreachable!(),
        }
    }

    let (tail, info, stats, scratch) = pump.finish().unwrap();
    encoded.extend_from_slice(tail.data());
    assert_eq!(info.width, 16);
    assert_eq!(info.height, 64);
    assert_eq!(stats.rows, 64);
    assert_eq!(encoded, file);
    // First output byte must arrive well before EOF (header + first strip).
    let first_at = first_output_input_pos.expect("output arrived before done");
    assert!(
        first_at < file.len() / 10,
        "first output arrived too late: {first_at} / {}",
        file.len()
    );
    assert!(output_ready_events == 0 || peak.load(SeqCst) <= 512);
    assert!(scratch.retained_bytes() > 0);
}

#[test]
fn still_stream_pump_output_flush_bytes_bounds_burst_expansion() {
    // 1 input byte expands to 128 * 64 * 4 = 32 KiB of output.
    let peak = Arc::new(AtomicUsize::new(0));
    let sink = EncoderSink::new(StreamingRawStart {
        peak_pending: peak.clone(),
    });
    let opts = DriveOptions::default().with_output_flush_bytes(1024);
    let mut pump = StillStreamPump::new(BurstDecoder::new(64, 128), sink, opts);

    let mut encoded = Vec::new();
    let mut flushes = 0usize;
    let mut fed = false;
    loop {
        match pump.step(None).unwrap() {
            StillPumpEvent::NeedInput => {
                assert!(!fed);
                pump.supply_input(0, &[1u8], true).unwrap();
                fed = true;
            }
            StillPumpEvent::OutputReady => {
                flushes += 1;
                assert!(pump.pending_output().len() >= 1024);
                pump.take_output(&mut encoded);
            }
            StillPumpEvent::Yield => {}
            StillPumpEvent::Done(_) => {
                pump.take_output(&mut encoded);
                break;
            }
            _ => unreachable!(),
        }
    }
    let (tail, _, _, _) = pump.finish().unwrap();
    encoded.extend_from_slice(tail.data());
    assert_eq!(encoded.len(), 8 + 64 * 128 * 4);
    assert!(
        flushes >= 16,
        "expected frequent bounded flushes, got {flushes}"
    );
    assert!(
        peak.load(SeqCst) <= 2048,
        "peak pending output exceeded flush cap: {}",
        peak.load(SeqCst)
    );
}

#[test]
fn still_stream_pump_step_slice_is_zero_alloc_under_zero_io_limits() {
    let file = make_seq_file(16, 32);
    let peak = Arc::new(AtomicUsize::new(0));
    let sink = EncoderSink::new(StreamingRawStart {
        peak_pending: peak.clone(),
    });
    let opts = DriveOptions::new(0, 128)
        .with_limits(IoLimits::new(0, 0, 0))
        .with_output_flush_bytes(512);
    let mut pump = StillStreamPump::new(SeqDecoder::new(), sink, opts);

    let mut encoded = Vec::new();
    let mut flushes = 0usize;
    loop {
        match pump.step_slice(&file, None).unwrap() {
            StillPumpEvent::OutputReady => {
                flushes += 1;
                pump.take_output(&mut encoded);
            }
            StillPumpEvent::Yield => {}
            StillPumpEvent::Done(_) => {
                pump.take_output(&mut encoded);
                break;
            }
            StillPumpEvent::NeedInput => panic!("step_slice never returns NeedInput"),
            _ => unreachable!(),
        }
    }
    assert_eq!(pump.retained_input_capacity(), 0);
    assert!(flushes > 0);
    let (tail, info, _, scratch) = pump.finish().unwrap();
    encoded.extend_from_slice(tail.data());
    assert_eq!(info.height, 32);
    assert_eq!(encoded, file);
    assert_eq!(scratch.retained_bytes(), 0);
}

#[test]
fn io_scratch_reuses_allocation_across_read_at_and_still_pump() {
    struct ChunkedReadAt(Vec<u8>);
    impl ReadAt for ChunkedReadAt {
        type Error = std::io::Error;
        fn len(&mut self) -> Result<u64, Self::Error> {
            Ok(self.0.len() as u64)
        }
        fn len_hint(&self) -> Option<u64> {
            Some(self.0.len() as u64)
        }
        fn read_at(&mut self, offset: u64, out: &mut [u8]) -> Result<usize, Self::Error> {
            let start = (offset as usize).min(self.0.len());
            let n = (self.0.len() - start).min(out.len());
            out[..n].copy_from_slice(&self.0[start..start + n]);
            Ok(n)
        }
        fn read_exact_at(&mut self, offset: u64, out: &mut [u8]) -> Result<(), Self::Error> {
            let start = (offset as usize).min(self.0.len());
            if self.0.len() - start < out.len() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "short",
                ));
            }
            out.copy_from_slice(&self.0[start..start + out.len()]);
            Ok(())
        }
    }

    let file = make_seq_file(16, 32);
    let mut scratch = IoScratch::new();
    let mut sink = CollectSink::new();
    let mut src = ChunkedReadAt(file.clone());
    let (info, _, s1) = drive_from_read_at_with_scratch(
        &mut SeqDecoder::new(),
        &mut src,
        &mut sink,
        None,
        DriveOptions::new(0, 512),
        scratch,
    )
    .unwrap();
    assert_eq!(info.height, 32);
    assert!(s1.retained_bytes() >= 512);
    let cap1 = s1.retained_bytes();
    scratch = s1;

    // Reuse the same IoScratch in StillStreamPump without growing.
    let enc_sink = EncoderSink::new(StreamingRawStart {
        peak_pending: Arc::new(AtomicUsize::new(0)),
    });
    let mut pump = StillStreamPump::with_scratch(
        SeqDecoder::new(),
        enc_sink,
        DriveOptions::new(0, 512),
        scratch,
    );
    pump.set_total_len(file.len() as u64);
    let mut pos = 0usize;
    let mut out = Vec::new();
    loop {
        match pump.step(None).unwrap() {
            StillPumpEvent::NeedInput => {
                pump.take_output(&mut out);
                let n = 256.min(file.len() - pos);
                pump.supply_input(pos as u64, &file[pos..pos + n], pos + n == file.len())
                    .unwrap();
                pos += n;
            }
            StillPumpEvent::Done(_) => {
                pump.take_output(&mut out);
                break;
            }
            _ => {}
        }
    }
    let (tail, _, _, mut s2) = pump.finish().unwrap();
    out.extend_from_slice(tail.data());
    assert_eq!(out, file);
    assert_eq!(s2.retained_bytes(), cap1);
    s2.clear_and_shrink(0);
    assert_eq!(s2.retained_bytes(), 0);
}

#[cfg(feature = "tokio")]
mod async_tests {
    use super::*;
    use zencodec_io::tokio_io::{
        AsyncReadSource, BytesSource, Inline, decode_async_with_scratch, transcode_async_with_sink,
        transcode_async_with_sink_and_scratch,
    };

    /// Custom OutputSink wrapping EncoderSink that XOR-inverts every output byte
    /// in a custom prefix/suffix check, proving `OutputSink` extensibility.
    struct PrefixOutputSink<S: zencodec::encode::RowEncodeStart> {
        inner: EncoderSink<S>,
        pending: Vec<u8>,
        emitted_magic: bool,
    }

    impl<S: zencodec::encode::RowEncodeStart> PrefixOutputSink<S> {
        fn new(start: S) -> Self {
            Self {
                inner: EncoderSink::new(start).with_unbounded_buffer_rows(),
                pending: Vec::new(),
                emitted_magic: false,
            }
        }

        fn pull_inner(&mut self) {
            if !self.emitted_magic && !self.inner.pending_output().is_empty() {
                self.pending.extend_from_slice(b"WRAP");
                self.emitted_magic = true;
            }
            self.inner.take_output(&mut self.pending);
        }
    }

    impl<S: zencodec::encode::RowEncodeStart> DecodeRowSink for PrefixOutputSink<S> {
        fn begin(&mut self, w: u32, h: u32, d: PixelFormat) -> Result<(), SinkError> {
            self.inner.begin(w, h, d)?;
            self.pull_inner();
            Ok(())
        }
        fn provide_next_buffer(
            &mut self,
            strip: RowStrip,
            descriptor: &PixelFormat,
        ) -> Result<PixelViewMut<'_>, SinkError> {
            self.pull_inner();
            self.inner.provide_next_buffer(strip, descriptor)
        }
        fn finish(&mut self) -> Result<(), SinkError> {
            DecodeRowSink::finish(&mut self.inner)?;
            self.pull_inner();
            Ok(())
        }
    }

    impl<S: zencodec::encode::RowEncodeStart> OutputSink for PrefixOutputSink<S> {
        type FinishError = zencodec_io::EncoderSinkError<<S::RowEnc as RowEncoder>::Error>;

        fn output_timing(&self) -> Option<OutputTiming> {
            self.inner.output_timing()
        }
        fn pending_output(&self) -> &[u8] {
            &self.pending
        }
        fn consume_output(&mut self, n: usize) {
            self.pending.drain(..n.min(self.pending.len()));
        }
        fn finish_output(self) -> Result<EncodeOutput, Self::FinishError> {
            let mut rest = self.pending;
            let tail = self.inner.finish()?;
            rest.extend_from_slice(tail.data());
            Ok(EncodeOutput::new(rest, ImageFormat::Pnm))
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bytes_source_zero_copy_matches_async_read_source_and_recycles_scratch() {
        let file = make_seq_file(16, 48);

        // 1. decode_async_with_scratch: BytesSource (zero-copy) vs AsyncReadSource (window)
        let mut bytes_src = BytesSource(Arc::from(file.as_slice()));
        let (info_b, sink_b, scratch_b) = decode_async_with_scratch(
            SeqDecoder::new(),
            CollectSink::new(),
            &mut bytes_src,
            Inline,
            DriveOptions::new(0, 256),
            None,
            IoScratch::new(),
        )
        .await
        .unwrap();
        // Zero-copy BytesSource leaves IoScratch untouched (0 capacity).
        assert_eq!(scratch_b.retained_bytes(), 0);

        let mut read_src = AsyncReadSource::new(std::io::Cursor::new(file.clone()));
        let (info_r, sink_r, scratch_r) = decode_async_with_scratch(
            SeqDecoder::new(),
            CollectSink::new(),
            &mut read_src,
            Inline,
            DriveOptions::new(0, 256),
            None,
            scratch_b,
        )
        .await
        .unwrap();
        assert_eq!(info_b.height, info_r.height);
        assert_eq!(sink_b.bytes(), sink_r.bytes());
        assert!(scratch_r.retained_bytes() >= 256);

        // 2. transcode_async_with_sink_and_scratch: custom OutputSink + scratch reuse
        let mut read_src2 = AsyncReadSource::new(std::io::Cursor::new(file.clone()));
        let mut out_read = Vec::new();
        let cap_before = scratch_r.retained_bytes();
        let (n_read, scratch_after) = transcode_async_with_sink_and_scratch(
            SeqDecoder::new(),
            PrefixOutputSink::new(StreamingRawStart {
                peak_pending: Arc::new(AtomicUsize::new(0)),
            }),
            &mut read_src2,
            &mut out_read,
            Inline,
            DriveOptions::new(0, 256).with_output_flush_bytes(512),
            None,
            scratch_r,
        )
        .await
        .unwrap();
        assert_eq!(n_read as usize, out_read.len());
        assert_eq!(&out_read[..4], b"WRAP");
        assert_eq!(&out_read[4..], file.as_slice());
        assert_eq!(scratch_after.retained_bytes(), cap_before);

        // Same custom sink over BytesSource matches byte-for-byte.
        let mut bytes_src2 = BytesSource(Arc::from(file.as_slice()));
        let mut out_bytes = Vec::new();
        let n_bytes = transcode_async_with_sink(
            SeqDecoder::new(),
            PrefixOutputSink::new(StreamingRawStart {
                peak_pending: Arc::new(AtomicUsize::new(0)),
            }),
            &mut bytes_src2,
            &mut out_bytes,
            Inline,
            DriveOptions::new(0, 256).with_output_flush_bytes(512),
            None,
        )
        .await
        .unwrap();
        assert_eq!(n_bytes, n_read);
        assert_eq!(out_bytes, out_read);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn async_transcode_output_flush_bytes_bounds_burst_pending_output() {
        let peak = Arc::new(AtomicUsize::new(0));
        let sink = EncoderSink::new(StreamingRawStart {
            peak_pending: peak.clone(),
        });
        let mut src = BytesSource(Arc::from([1u8].as_slice()));
        let mut out = Vec::new();
        let written = transcode_async_with_sink(
            BurstDecoder::new(64, 128),
            sink,
            &mut src,
            &mut out,
            Inline,
            DriveOptions::default().with_output_flush_bytes(1024),
            None,
        )
        .await
        .unwrap();
        assert_eq!(written as usize, 8 + 64 * 128 * 4);
        assert_eq!(out.len(), written as usize);
        assert!(
            peak.load(SeqCst) <= 2048,
            "async burst pending output exceeded flush cap: {}",
            peak.load(SeqCst)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn full_frame_retention_finalizes_and_drops_encoder_before_first_write() {
        use std::pin::Pin;
        use std::sync::atomic::AtomicBool;
        use std::task::{Context, Poll};
        use zencodec::encode::{BufferedEncode, Encoder, InputRetention, RowEncodeFn};

        struct RetainingFullFrameEnc {
            plan: EncodePlan,
            raw_dropped: Arc<AtomicBool>,
            pending: Vec<u8>,
            rows: Vec<u8>,
        }
        impl Drop for RetainingFullFrameEnc {
            fn drop(&mut self) {
                self.raw_dropped.store(true, SeqCst);
            }
        }
        impl RowEncoder for RetainingFullFrameEnc {
            type Error = UnsupportedOperation;
            fn reject(op: UnsupportedOperation) -> Self::Error {
                op
            }
            fn plan(&self) -> &EncodePlan {
                &self.plan
            }
            fn push_rows(&mut self, rows: PixelView<'_>) -> Result<(), Self::Error> {
                for y in 0..rows.height() {
                    self.rows.extend_from_slice(rows.row(y));
                }
                Ok(())
            }
            fn pending_output(&self) -> &[u8] {
                &self.pending
            }
            fn consume_output(&mut self, n: usize) {
                self.pending.drain(..n.min(self.pending.len()));
            }
            fn finish_output(mut self) -> Result<OutputFinish<EncodeOutput>, Self::Error> {
                let mut tail = Vec::new();
                core::mem::swap(&mut tail, &mut self.rows);
                Ok(OutputFinish::forward(EncodeOutput::new(
                    tail,
                    ImageFormat::Pnm,
                )))
            }
        }

        struct AssertDroppedBeforeWrite {
            raw_dropped: Arc<AtomicBool>,
            saw_dropped_at_first_write: bool,
            writes: usize,
            bytes: Vec<u8>,
        }
        impl tokio::io::AsyncWrite for AssertDroppedBeforeWrite {
            fn poll_write(
                mut self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                if self.writes == 0 {
                    self.saw_dropped_at_first_write = self.raw_dropped.load(SeqCst);
                }
                self.writes += 1;
                self.bytes.extend_from_slice(buf);
                Poll::Ready(Ok(buf.len()))
            }
            fn poll_flush(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        // Case 1: FullFrame row encoder with pending prefix at Done.
        let file = make_seq_file(4, 4);
        let raw_dropped = Arc::new(AtomicBool::new(false));
        let flag = raw_dropped.clone();
        let sink = EncoderSink::new(RowEncodeFn::new(move |_decl: &EncodeDeclaration| {
            Ok::<_, UnsupportedOperation>(RetainingFullFrameEnc {
                plan: EncodePlan::rows(OutputTiming::AT_FINISH)
                    .with_retention(InputRetention::FullFrame),
                raw_dropped: flag,
                pending: b"PFX!".to_vec(),
                rows: Vec::new(),
            })
        }));
        let mut src = BytesSource(Arc::from(file.as_slice()));
        let mut writer = AssertDroppedBeforeWrite {
            raw_dropped: raw_dropped.clone(),
            saw_dropped_at_first_write: false,
            writes: 0,
            bytes: Vec::new(),
        };
        let written = transcode_async_with_sink(
            SeqDecoder::new(),
            sink,
            &mut src,
            &mut writer,
            Inline,
            DriveOptions::new(0, 64 * 1024),
            None,
        )
        .await
        .unwrap();
        assert!(
            writer.saw_dropped_at_first_write,
            "FullFrame encoder must finalize & drop before awaiting first write"
        );
        assert_eq!(written as usize, writer.bytes.len());
        assert_eq!(&writer.bytes[..4], b"PFX!");
        assert_eq!(&writer.bytes[4..], &file[8..]);

        // Case 2: BufferedEncode automatically reports InputRetention::FullFrame.
        struct OneShotTracked {
            raw_dropped: Arc<AtomicBool>,
        }
        impl Drop for OneShotTracked {
            fn drop(&mut self) {
                self.raw_dropped.store(true, SeqCst);
            }
        }
        impl Encoder for OneShotTracked {
            type Error = UnsupportedOperation;
            fn reject(op: UnsupportedOperation) -> Self::Error {
                op
            }
            fn encode(self, pixels: PixelView<'_>) -> Result<EncodeOutput, Self::Error> {
                let mut out = Vec::new();
                for y in 0..pixels.height() {
                    out.extend_from_slice(pixels.row(y));
                }
                Ok(EncodeOutput::new(out, ImageFormat::Pnm))
            }
        }
        let raw_dropped2 = Arc::new(AtomicBool::new(false));
        let sink2 = EncoderSink::new(BufferedEncode::new(OneShotTracked {
            raw_dropped: raw_dropped2.clone(),
        }));
        let mut src2 = BytesSource(Arc::from(file.as_slice()));
        let mut writer2 = AssertDroppedBeforeWrite {
            raw_dropped: raw_dropped2,
            saw_dropped_at_first_write: false,
            writes: 0,
            bytes: Vec::new(),
        };
        let written2 = transcode_async_with_sink(
            SeqDecoder::new(),
            sink2,
            &mut src2,
            &mut writer2,
            Inline,
            DriveOptions::new(0, 64 * 1024),
            None,
        )
        .await
        .unwrap();
        assert!(writer2.saw_dropped_at_first_write);
        assert_eq!(written2 as usize, writer2.bytes.len());
        assert_eq!(writer2.bytes, &file[8..]);
    }
}

#[test]
fn still_stream_pump_flushes_each_strip_immediately_with_zero_strip_lag() {
    use zencodec::encode::InputRetention;
    use zencodec_io::WorkQuota;

    let file = make_seq_file(4, 4); // 8-byte header + 4 rows of 16 bytes each
    let sink = EncoderSink::new(StreamingRawStart {
        peak_pending: Arc::new(AtomicUsize::new(0)),
    });
    // Step 1 event at a time so we can inspect pending_output right after row 0.
    let opts = DriveOptions::new(0, 256).with_work_quota(WorkQuota::new(1).unwrap());
    let mut pump = StillStreamPump::new(SeqDecoder::new(), sink, opts);
    assert_eq!(pump.streams_before_eof(), None);
    assert_eq!(pump.input_retention(), None);

    // Feed header + row 0 only (not row 1!).
    pump.supply_input(0, &file[..8 + 16], false).unwrap();

    // Step 1: HeaderReady (writes 8-byte encoder header).
    assert_eq!(pump.step(None).unwrap(), StillPumpEvent::Yield);
    assert_eq!(pump.streams_before_eof(), Some(true));
    assert_eq!(pump.input_retention(), Some(InputRetention::Unknown));
    assert_eq!(pump.pending_output().len(), 8);

    // Step 2: Row 0 emitted -> flush_pending_rows pushes row 0 IMMEDIATELY
    // without waiting for row 1!
    assert_eq!(pump.step(None).unwrap(), StillPumpEvent::Yield);
    assert_eq!(pump.stats().rows, 1);
    assert_eq!(
        pump.pending_output().len(),
        8 + 16,
        "row 0 must be encoded immediately without 1-strip lag"
    );

    // Same zero-lag guarantee for `step_slice`.
    let sink2 = EncoderSink::new(StreamingRawStart {
        peak_pending: Arc::new(AtomicUsize::new(0)),
    });
    let mut pump2 = StillStreamPump::new(SeqDecoder::new(), sink2, opts);
    // Need -> fills slice window -> HeaderReady -> Row 0.
    loop {
        match pump2.step_slice(&file, None).unwrap() {
            StillPumpEvent::Yield if pump2.stats().rows == 1 => break,
            StillPumpEvent::Yield => continue,
            other => panic!("unexpected event before row 0: {other:?}"),
        }
    }
    assert_eq!(pump2.pending_output().len(), 8 + 16);
}
