//! Multi-threaded `tokio::spawn` + `transcode_async` ergonomics and thread-safety
//! regression tests covering every `RowEncodeStart` approach:
//! - typed `EncodeJob` (native streaming `RowEncoder`)
//! - `Box<dyn DynEncodeJob + Send>` (from `CodecSet::encode_job_send`)
//! - `BufferedEncode` / `BufferedEncodeJob` (whole-frame-only codec)
//! - `CodecSet::row_start` / `CodecSet::row_start_or_buffered` (including over a
//!   local-only `with_encoder` registration — `CodecSetRowStart` is `Send + Sync + 'static`!)
//! - `write_pending_async_dyn` draining `&mut dyn DynRowEncoder`

#![cfg(feature = "tokio")]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use zencodec::advanced::Unsupported;
use zencodec::decode::{
    BatchMeta, DecodeRowSink, Event, IncrementalDecode, Input, InputRequest, MetadataUpdate,
    OutputInfo, Progress, RowStrip, StepError,
};
use zencodec::encode::{
    BufferedEncode, BufferedEncodeJob, DynRowEncoder, EncodeCapabilities, EncodeDeclaration,
    EncodeJob, EncodeOutput, EncodePlan, Encoder, EncoderConfig, OutputTiming, RowEncodeStart,
    RowEncoder,
};
use zencodec::output_patch::OutputFinish;
use zencodec::{
    CodecSet, ImageFormat, ImageInfo, Metadata, ResourceLimits, SharedPulse, UnsupportedOperation,
};
use zencodec_io::DriveOptions;
use zencodec_io::tokio_io::{BytesSource, Job, transcode_async, write_pending_async_dyn};
use zenpixels::{PixelFormat, PixelView};

const DESC: PixelFormat = PixelFormat::RGBA8_SRGB;
const W: u32 = 4;
const H: u32 = 16;

#[derive(Debug)]
struct TestErr(UnsupportedOperation);
impl std::fmt::Display for TestErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl std::error::Error for TestErr {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// Minimal incremental decoder emitting H rows of W RGBA8 pixels.
struct TestDec {
    y: u32,
    started: bool,
    req: [InputRequest; 1],
}
impl TestDec {
    fn new() -> Self {
        Self {
            y: 0,
            started: false,
            req: [InputRequest::at_least(0, 1)],
        }
    }
}
impl IncrementalDecode for TestDec {
    type Error = TestErr;
    fn step(
        &mut self,
        input: Input<'_>,
        sink: &mut dyn DecodeRowSink,
        _: Option<&dyn zencodec::Pulse>,
    ) -> Result<Progress, StepError<TestErr>> {
        if !self.started {
            if input.bytes.is_empty() {
                return Ok(Progress::need(0));
            }
            sink.begin(W, H, DESC).map_err(StepError::Sink)?;
            self.started = true;
            return Ok(Progress::new(
                1,
                Event::Metadata(MetadataUpdate::HeaderReady),
            ));
        }
        if self.y == H {
            sink.finish().map_err(StepError::Sink)?;
            return Ok(Progress::new(
                0,
                Event::Done(OutputInfo::full_decode(W, H, DESC)),
            ));
        }
        let n = 4.min(H - self.y);
        let mut dst = sink
            .provide_next_buffer(RowStrip::new(self.y, W, n), &DESC)
            .map_err(StepError::Sink)?;
        for r in 0..n {
            dst.row_mut(r).fill((self.y + r) as u8);
        }
        let meta = BatchMeta::final_rows(self.y);
        self.y += n;
        Ok(Progress::new(0, Event::Rows { meta, rows: n }))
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
}

// --- Codec A: native streaming RowEncoder + one-shot Encoder ---

#[derive(Clone)]
struct StreamConfig;
static STREAM_CAPS: EncodeCapabilities = EncodeCapabilities::new()
    .with_push_rows(true)
    .with_streaming_output(true);
static SUPPORTED: &[PixelFormat] = &[DESC];

impl EncoderConfig for StreamConfig {
    type Error = TestErr;
    type Job = StreamJob;
    fn format() -> ImageFormat {
        ImageFormat::Png
    }
    fn supported_pixel_formats() -> &'static [PixelFormat] {
        SUPPORTED
    }
    fn capabilities() -> &'static EncodeCapabilities {
        &STREAM_CAPS
    }
    fn job(self) -> StreamJob {
        StreamJob
    }
}
struct StreamJob;
impl EncodeJob for StreamJob {
    type Error = TestErr;
    type Enc = WholeEnc;
    type RowEnc = StreamRowEnc;
    type AnimationFrameEnc = Unsupported<TestErr>;
    fn with_pulse(self, _: SharedPulse) -> Self {
        self
    }
    fn with_limits(self, _: ResourceLimits) -> Self {
        self
    }
    fn with_unfiltered_metadata(self, _: Metadata) -> Self {
        self
    }
    fn encoder(self) -> Result<WholeEnc, TestErr> {
        Ok(WholeEnc)
    }
    fn row_encoder(self, decl: &EncodeDeclaration) -> Result<StreamRowEnc, TestErr> {
        Ok(StreamRowEnc {
            plan: EncodePlan::rows(OutputTiming::streaming(0)),
            buf: vec![b'S', decl.width as u8, decl.height as u8],
            consumed: 0,
        })
    }
    fn animation_frame_encoder(self) -> Result<Unsupported<TestErr>, TestErr> {
        Err(TestErr(UnsupportedOperation::AnimationEncode))
    }
}
struct StreamRowEnc {
    plan: EncodePlan,
    buf: Vec<u8>,
    consumed: usize,
}
impl RowEncoder for StreamRowEnc {
    type Error = TestErr;
    fn reject(op: UnsupportedOperation) -> TestErr {
        TestErr(op)
    }
    fn plan(&self) -> &EncodePlan {
        &self.plan
    }
    fn push_rows(&mut self, rows: PixelView<'_>) -> Result<(), TestErr> {
        for y in 0..rows.height() {
            self.buf.extend_from_slice(rows.row(y));
        }
        Ok(())
    }
    fn pending_output(&self) -> &[u8] {
        &self.buf[self.consumed..]
    }
    fn consume_output(&mut self, n: usize) {
        self.consumed += n;
    }
    fn finish_output(self) -> Result<OutputFinish<EncodeOutput>, TestErr> {
        Ok(OutputFinish::forward(EncodeOutput::new(
            self.buf[self.consumed..].to_vec(),
            ImageFormat::Png,
        )))
    }
}

// --- Codec B: whole-frame-only Encoder (RowEnc = Unsupported<TestErr>) ---

#[derive(Clone)]
struct WholeConfig;
static WHOLE_CAPS: EncodeCapabilities = EncodeCapabilities::new();
impl EncoderConfig for WholeConfig {
    type Error = TestErr;
    type Job = WholeJob;
    fn format() -> ImageFormat {
        ImageFormat::WebP
    }
    fn supported_pixel_formats() -> &'static [PixelFormat] {
        SUPPORTED
    }
    fn capabilities() -> &'static EncodeCapabilities {
        &WHOLE_CAPS
    }
    fn job(self) -> WholeJob {
        WholeJob
    }
}
struct WholeJob;
impl EncodeJob for WholeJob {
    type Error = TestErr;
    type Enc = WholeEnc;
    type RowEnc = Unsupported<TestErr>;
    type AnimationFrameEnc = Unsupported<TestErr>;
    fn with_pulse(self, _: SharedPulse) -> Self {
        self
    }
    fn with_limits(self, _: ResourceLimits) -> Self {
        self
    }
    fn with_unfiltered_metadata(self, _: Metadata) -> Self {
        self
    }
    fn encoder(self) -> Result<WholeEnc, TestErr> {
        Ok(WholeEnc)
    }
    fn row_encoder(self, _: &EncodeDeclaration) -> Result<Unsupported<TestErr>, TestErr> {
        Err(TestErr(UnsupportedOperation::RowLevelEncode))
    }
    fn animation_frame_encoder(self) -> Result<Unsupported<TestErr>, TestErr> {
        Err(TestErr(UnsupportedOperation::AnimationEncode))
    }
}
struct WholeEnc;
impl Encoder for WholeEnc {
    type Error = TestErr;
    fn reject(op: UnsupportedOperation) -> TestErr {
        TestErr(op)
    }
    fn encode(self, pixels: PixelView<'_>) -> Result<EncodeOutput, TestErr> {
        let mut out = vec![b'W', pixels.width() as u8, pixels.height() as u8];
        for y in 0..pixels.height() {
            out.extend_from_slice(pixels.row(y));
        }
        Ok(EncodeOutput::new(out, ImageFormat::WebP))
    }
}

fn expected_bytes(tag: u8) -> Vec<u8> {
    let mut out = vec![tag, W as u8, H as u8];
    for y in 0..H {
        out.extend_from_slice(&[y as u8; (W * 4) as usize]);
    }
    out
}

async fn run_spawned<S>(starter: S, worker_runs: Arc<AtomicUsize>) -> Vec<u8>
where
    S: RowEncodeStart + Send + 'static,
    S::RowEnc: Send + 'static,
{
    tokio::spawn(async move {
        let mut src = BytesSource(Arc::from([1u8]));
        let mut out = Vec::new();
        let compute = move |job: Job| {
            worker_runs.fetch_add(1, Ordering::SeqCst);
            tokio::task::spawn_blocking(job);
        };
        let n = transcode_async(
            TestDec::new(),
            starter,
            &mut src,
            &mut out,
            compute,
            DriveOptions::default(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(n as usize, out.len());
        out
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tokio_spawn_transcode_async_works_for_every_caller_approach() {
    let codecs = CodecSet::new()
        .with_send_encoder(StreamConfig)
        .with_send_encoder(WholeConfig);
    // Also prove local-only with_encoder works via CodecSetRowStart across tokio::spawn!
    let local_codecs = CodecSet::new().with_encoder(WholeConfig);

    let runs = Arc::new(AtomicUsize::new(0));

    // 1. Typed EncodeJob (native streaming)
    let out1 = run_spawned(StreamConfig.job(), runs.clone()).await;
    assert_eq!(out1, expected_bytes(b'S'));

    // 2. Box<dyn DynEncodeJob + Send> from CodecSet::encode_job_send (native streaming)
    let send_job = codecs.encode_job_send(ImageFormat::Png).unwrap();
    let out2 = run_spawned(send_job, runs.clone()).await;
    assert_eq!(out2, expected_bytes(b'S'));

    // 3. BufferedEncode over a whole-frame one-shot Encoder
    let out3 = run_spawned(BufferedEncode::new(WholeEnc), runs.clone()).await;
    assert_eq!(out3, expected_bytes(b'W'));

    // 4. BufferedEncodeJob over Box<dyn DynEncodeJob + Send> for a whole-frame codec
    let whole_dyn = codecs.encode_job_send(ImageFormat::WebP).unwrap();
    let out4 = run_spawned(BufferedEncodeJob::new(whole_dyn), runs.clone()).await;
    assert_eq!(out4, expected_bytes(b'W'));

    // 5. CodecSet::row_start_or_buffered for BOTH native-streaming AND local whole-frame codecs
    let out5 = run_spawned(codecs.row_start_or_buffered(ImageFormat::Png), runs.clone()).await;
    assert_eq!(out5, expected_bytes(b'S'));

    let out6 = run_spawned(
        local_codecs.row_start_or_buffered(ImageFormat::WebP),
        runs.clone(),
    )
    .await;
    assert_eq!(out6, expected_bytes(b'W'));

    assert!(
        runs.load(Ordering::SeqCst) >= 6,
        "all compute batches actually ran on the worker pool"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_pending_async_dyn_drains_boxed_dyn_row_encoder() {
    let decl = EncodeDeclaration::new(W, H, DESC);
    let mut enc: Box<dyn DynRowEncoder> = StreamConfig.job().dyn_row_encoder(&decl).unwrap();
    let mut out = Vec::new();
    let header_n = write_pending_async_dyn(&mut *enc, &mut out).await.unwrap();
    assert_eq!(header_n, 3);
    assert_eq!(out, vec![b'S', W as u8, H as u8]);
    let row_bytes = (W * 4) as usize;
    for y in 0..H {
        let data = vec![y as u8; row_bytes];
        let view = PixelView::new(&data, W, 1, row_bytes, &zenpixels::formats::RGBA8_SRGB).unwrap();
        enc.push_rows(view).unwrap();
        write_pending_async_dyn(&mut *enc, &mut out).await.unwrap();
    }
    out.extend_from_slice(enc.finish().unwrap().data());
    assert_eq!(out, expected_bytes(b'S'));
}
