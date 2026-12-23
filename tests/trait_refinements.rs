//! End-to-end tests for 0.3 trait refinements:
//! - `EncodeParams` / `DecodeParams` through `DynEncoderConfig`, `DynDecoderConfig`, `CodecSet`, `CodecSetRowStart`
//! - Quality-preserving `DecoderConfig::with_prefer_streaming`
//! - `IncrementalDecode::streams_before_eof` through `erase_incremental`, `FusedIncrementalDecoder`,
//!   `CodecSetIncrementalDecoder`, and `WholeFileIncremental`
//! - `Encoder::encode_into` / `DynEncoder::encode_into` / `EncodeJob::encode_into` / `DynEncodeJob::encode_into`
//! - `RowEncoder::push_rows_in_place` / `DynRowEncoder::push_rows_in_place` / `DynRowAdapter`

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use zencodec::decode::{
    Decode, DecodeCapabilities, DecodeJob, DecodeOutput, DecodeParams, DecodeRowSink,
    DecoderConfig, DynDecoderConfig, Event, GainMapRender, IncrementalDecode, Input, InputRequest,
    MetadataUpdate, OutputInfo, Progress, RowStrip, SinkError, StepError, erase_incremental,
};
use zencodec::encode::{
    CodecSetRowStart, DynEncodeJob, DynEncoderConfig, EncodeCapabilities, EncodeDeclaration,
    EncodeJob, EncodeOutput, EncodeParams, EncodePlan, Encoder, EncoderConfig, Fidelity,
    InputRetention, OutputTiming, RowEncodeStart, RowEncoder, Unsupported,
};
use zencodec::estimate::{ComputeEnvironment, ImageCharacteristics, ResourceEstimate};
use zencodec::helpers::WholeFileIncremental;
use zencodec::output_patch::OutputFinish;
use zencodec::{
    CodecSet, ImageFormat, ImageInfo, Metadata, OrientationHint, PixelRect, ResourceLimits,
    SharedPulse, UnsupportedOperation,
};
use zenpixels::{PixelBuf, PixelFormat, PixelView, PixelViewMut};

const FMT_RGB8: PixelFormat = PixelFormat::RGB8_SRGB;
static SUPPORTED_RGB8: &[PixelFormat] = &[FMT_RGB8];

#[derive(Clone, Debug)]
struct TestEncConfig {
    fidelity: Fidelity,
    effort: i32,
    alpha_quality: f32,
    prefer_streaming: bool,
    in_place_hits: Arc<AtomicUsize>,
    encode_into_hits: Arc<AtomicUsize>,
    observed_pulses: Arc<AtomicUsize>,
}

impl TestEncConfig {
    fn new() -> Self {
        Self {
            fidelity: Fidelity::codec_quality(75.0),
            effort: 4,
            alpha_quality: 80.0,
            prefer_streaming: false,
            in_place_hits: Arc::new(AtomicUsize::new(0)),
            encode_into_hits: Arc::new(AtomicUsize::new(0)),
            observed_pulses: Arc::new(AtomicUsize::new(0)),
        }
    }
}

static ENC_CAPS: EncodeCapabilities = EncodeCapabilities::new()
    .with_push_rows(true)
    .with_streaming_output(true)
    .with_effort_range(0, 10)
    .with_quality_range(0.0, 100.0);

impl EncoderConfig for TestEncConfig {
    type Error = UnsupportedOperation;
    type Job = TestEncJob;

    fn format() -> ImageFormat {
        ImageFormat::Pnm
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        SUPPORTED_RGB8
    }

    fn capabilities() -> &'static EncodeCapabilities {
        &ENC_CAPS
    }

    fn with_fidelity(mut self, fidelity: Fidelity) -> Self {
        self.fidelity = fidelity;
        self
    }

    fn resolved_target_fidelity(&self) -> Option<Fidelity> {
        Some(self.fidelity)
    }

    fn with_generic_effort(mut self, effort: i32) -> Self {
        self.effort = effort;
        self
    }

    fn generic_effort(&self) -> Option<i32> {
        Some(self.effort)
    }

    fn with_alpha_quality(mut self, quality: f32) -> Self {
        self.alpha_quality = quality;
        self
    }

    fn alpha_quality(&self) -> Option<f32> {
        Some(self.alpha_quality)
    }

    fn with_prefer_streaming(mut self, prefer: bool) -> Self {
        self.prefer_streaming = prefer;
        self
    }

    fn prefers_streaming(&self) -> Option<bool> {
        Some(self.prefer_streaming)
    }

    fn estimate_encode_resources(
        &self,
        _image: &ImageCharacteristics,
        _compute: &ComputeEnvironment,
    ) -> ResourceEstimate {
        // Encode effort & streaming preference into wall time so tests can verify
        // `estimate_encode_resources_with` ran on the configured clone.
        let ms = (self.effort as u64) * 10 + u64::from(self.prefer_streaming);
        ResourceEstimate::unknown().with_wall_ms(ms)
    }

    fn job(self) -> Self::Job {
        TestEncJob {
            cfg: self,
            pulse: None,
        }
    }
}

struct TestEncJob {
    cfg: TestEncConfig,
    pulse: Option<SharedPulse>,
}

impl EncodeJob for TestEncJob {
    type Error = UnsupportedOperation;
    type Enc = TestEncoder;
    type RowEnc = TestRowEncoder;
    type AnimationFrameEnc = Unsupported<UnsupportedOperation>;

    fn with_pulse(mut self, pulse: SharedPulse) -> Self {
        self.cfg.observed_pulses.fetch_add(1, Ordering::SeqCst);
        self.pulse = Some(pulse);
        self
    }

    fn with_limits(self, _limits: ResourceLimits) -> Self {
        self
    }

    fn with_unfiltered_metadata(self, _meta: Metadata) -> Self {
        self
    }

    fn try_set_policy(
        &mut self,
        _policy: zencodec::encode::EncodePolicy,
    ) -> Result<(), Self::Error> {
        Ok(())
    }

    fn try_set_metadata_policy(
        &mut self,
        _meta: Metadata,
        _policy: zencodec::MetadataPolicy,
    ) -> Result<(), zencodec::encode::BoxedError> {
        Ok(())
    }

    fn encoder(self) -> Result<Self::Enc, Self::Error> {
        Ok(TestEncoder { cfg: self.cfg })
    }

    fn row_encoder(self, _declaration: &EncodeDeclaration) -> Result<Self::RowEnc, Self::Error> {
        let plan = if self.cfg.prefer_streaming {
            EncodePlan::rows(OutputTiming::streaming(0))
                .with_retention(InputRetention::bounded_strip(1))
        } else {
            EncodePlan::rows(OutputTiming::AT_FINISH).with_retention(InputRetention::FullFrame)
        };
        Ok(TestRowEncoder {
            cfg: self.cfg,
            plan,
            bytes: Vec::new(),
        })
    }

    fn animation_frame_encoder(self) -> Result<Self::AnimationFrameEnc, Self::Error> {
        Err(UnsupportedOperation::AnimationEncode)
    }
}

struct TestEncoder {
    cfg: TestEncConfig,
}

impl TestEncoder {
    fn tag_bytes(&self) -> [u8; 4] {
        let q = match self.cfg.fidelity {
            Fidelity::Lossy(zencodec::encode::LossyTarget::CodecSpecificQuality(v)) => v as u8,
            Fidelity::Lossless => 255,
            _ => 0,
        };
        [
            q,
            self.cfg.effort as u8,
            self.cfg.alpha_quality as u8,
            u8::from(self.cfg.prefer_streaming),
        ]
    }
}

impl Encoder for TestEncoder {
    type Error = UnsupportedOperation;

    fn reject(op: UnsupportedOperation) -> Self::Error {
        op
    }

    fn encode(self, pixels: PixelView<'_>) -> Result<EncodeOutput, Self::Error> {
        let mut out = self.tag_bytes().to_vec();
        for y in 0..pixels.height() {
            out.extend_from_slice(pixels.row(y));
        }
        Ok(EncodeOutput::new(out, ImageFormat::Pnm))
    }

    fn encode_into(self, pixels: PixelView<'_>, out: &mut Vec<u8>) -> Result<usize, Self::Error> {
        self.cfg.encode_into_hits.fetch_add(1, Ordering::SeqCst);
        let before = out.len();
        out.extend_from_slice(&self.tag_bytes());
        for y in 0..pixels.height() {
            out.extend_from_slice(pixels.row(y));
        }
        Ok(out.len() - before)
    }
}

struct TestRowEncoder {
    cfg: TestEncConfig,
    plan: EncodePlan,
    bytes: Vec<u8>,
}

impl RowEncoder for TestRowEncoder {
    type Error = UnsupportedOperation;

    fn reject(op: UnsupportedOperation) -> Self::Error {
        op
    }

    fn plan(&self) -> &EncodePlan {
        &self.plan
    }

    fn push_rows(&mut self, rows: PixelView<'_>) -> Result<(), Self::Error> {
        for y in 0..rows.height() {
            self.bytes.extend_from_slice(rows.row(y));
        }
        Ok(())
    }

    fn push_rows_in_place(&mut self, mut rows: PixelViewMut<'_>) -> Result<(), Self::Error> {
        self.cfg.in_place_hits.fetch_add(1, Ordering::SeqCst);
        // Mutate strip in place (invert bytes) before recording so the test proves
        // `push_rows_in_place` was dispatched instead of `push_rows`.
        for y in 0..rows.height() {
            for b in rows.row_mut(y) {
                *b ^= 0xFF;
            }
        }
        self.push_rows(rows.as_view())
    }

    fn finish_output(self) -> Result<OutputFinish<EncodeOutput>, Self::Error> {
        let mut out = Vec::with_capacity(4 + self.bytes.len());
        out.extend_from_slice(&TestEncoder { cfg: self.cfg }.tag_bytes());
        out.extend_from_slice(&self.bytes);
        Ok(OutputFinish::forward(EncodeOutput::new(
            out,
            ImageFormat::Pnm,
        )))
    }
}

type RecordedDecCall = (bool, OrientationHint, Option<PixelRect>, GainMapRender, u32);

#[derive(Clone, Debug)]
struct TestDecConfig {
    honor_bgr: bool,
    predicted: Option<PixelFormat>,
    cancel_after_probe: Option<Arc<AtomicBool>>,
    offers: Arc<std::sync::Mutex<Vec<PixelFormat>>>,
    prefer_streaming: bool,
    recorded: Arc<std::sync::Mutex<Vec<RecordedDecCall>>>,
}

impl TestDecConfig {
    fn new() -> Self {
        Self {
            honor_bgr: false,
            predicted: Some(FMT_RGB8),
            cancel_after_probe: None,
            offers: Default::default(),
            prefer_streaming: false,
            recorded: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }
}

static DEC_CAPS: DecodeCapabilities = DecodeCapabilities::new();

impl DecoderConfig for TestDecConfig {
    type Error = UnsupportedOperation;
    type Job<'a> = TestDecJob;

    fn formats() -> &'static [ImageFormat] {
        &[ImageFormat::Pnm]
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        SUPPORTED_RGB8
    }

    fn capabilities() -> &'static DecodeCapabilities {
        &DEC_CAPS
    }

    fn with_prefer_streaming(mut self, prefer: bool) -> Self {
        self.prefer_streaming = prefer;
        self
    }

    fn prefers_streaming(&self) -> Option<bool> {
        Some(self.prefer_streaming)
    }

    fn job<'a>(self) -> Self::Job<'a> {
        TestDecJob {
            cfg: self,
            orientation: OrientationHint::Preserve,
            crop: None,
            gain_map_render: GainMapRender::BaseOnly,
            start_frame: 0,
        }
    }
}

struct TestDecJob {
    cfg: TestDecConfig,
    orientation: OrientationHint,
    crop: Option<PixelRect>,
    gain_map_render: GainMapRender,
    start_frame: u32,
}

impl<'a> DecodeJob<'a> for TestDecJob {
    type Error = UnsupportedOperation;
    type Dec = TestDec;
    type StreamDec = Unsupported<UnsupportedOperation>;
    type AnimationFrameDec = Unsupported<UnsupportedOperation>;

    fn with_pulse(self, _pulse: SharedPulse) -> Self {
        self
    }

    fn with_limits(self, _limits: ResourceLimits) -> Self {
        self
    }

    fn with_crop_hint(mut self, crop: PixelRect) -> Self {
        self.crop = Some(crop);
        self
    }

    fn with_orientation(mut self, hint: OrientationHint) -> Self {
        self.orientation = hint;
        self
    }

    fn with_start_frame_index(mut self, index: u32) -> Self {
        self.start_frame = index;
        self
    }

    fn with_gain_map_render(mut self, render: GainMapRender) -> Self {
        self.gain_map_render = render;
        self
    }

    fn probe(&self, _data: &[u8]) -> Result<ImageInfo, Self::Error> {
        Ok(ImageInfo::new(1, 1, ImageFormat::Pnm))
    }

    fn output_info(&self, _data: &[u8]) -> Result<OutputInfo, Self::Error> {
        if let Some(flag) = &self.cfg.cancel_after_probe {
            flag.store(true, Ordering::SeqCst);
        }
        let native = self
            .cfg
            .predicted
            .clone()
            .ok_or(UnsupportedOperation::RowLevelDecode)?;
        Ok(OutputInfo::full_decode(1, 1, native))
    }

    fn decoder(
        self,
        _data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<Self::Dec, Self::Error> {
        self.cfg
            .offers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend_from_slice(preferred);
        self.record();
        Ok(TestDec {
            bgr: self.cfg.honor_bgr && preferred.first() == Some(&PixelFormat::BGR8_SRGB),
        })
    }

    fn wrap_sink_error(_err: SinkError) -> Self::Error {
        UnsupportedOperation::RowLevelDecode
    }

    fn streaming_decoder(
        self,
        _data: Cow<'a, [u8]>,
        _preferred: &[PixelFormat],
    ) -> Result<Self::StreamDec, Self::Error> {
        Err(UnsupportedOperation::RowLevelDecode)
    }

    fn animation_frame_decoder(
        self,
        _data: Cow<'a, [u8]>,
        _preferred: &[PixelFormat],
    ) -> Result<Self::AnimationFrameDec, Self::Error> {
        Err(UnsupportedOperation::AnimationDecode)
    }

    fn dyn_controlled_decoder(
        self,
        preferred: &[PixelFormat],
        _storage: zencodec::storage::StorageBudget,
    ) -> Result<Box<zencodec::decode::DynControlledDecoder>, zencodec::decode::BoxedError> {
        self.cfg
            .offers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend_from_slice(preferred);
        Err(Box::new(zencodec::decode::ControlError::NotControlled))
    }

    fn dyn_incremental_decoder(
        self,
        _preferred: &[PixelFormat],
    ) -> Result<Box<zencodec::decode::DynIncrementalDecoder>, zencodec::decode::BoxedError> {
        self.record();
        Ok(erase_incremental(TestIncDec {
            header_parsed: false,
            streams: self.cfg.prefer_streaming,
            info: ImageInfo::new(1, 1, ImageFormat::Pnm),
            req: [InputRequest::at_least(0, 2)],
        }))
    }
}

impl TestDecJob {
    fn record(&self) {
        self.cfg
            .recorded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((
                self.cfg.prefer_streaming,
                self.orientation,
                self.crop,
                self.gain_map_render,
                self.start_frame,
            ));
    }
}

struct TestDec {
    bgr: bool,
}
impl Decode for TestDec {
    type Error = UnsupportedOperation;
    fn decode(self) -> Result<DecodeOutput, Self::Error> {
        let (bytes, format) = if self.bgr {
            (vec![30, 20, 10], PixelFormat::BGR8_SRGB)
        } else {
            (vec![10, 20, 30], FMT_RGB8)
        };
        Ok(DecodeOutput::new(
            PixelBuf::from_bytes(bytes, 1, 1, format).unwrap(),
            ImageInfo::new(1, 1, ImageFormat::Pnm),
        ))
    }
}

struct TestIncDec {
    header_parsed: bool,
    streams: bool,
    info: ImageInfo,
    req: [InputRequest; 1],
}

impl IncrementalDecode for TestIncDec {
    type Error = UnsupportedOperation;

    fn step(
        &mut self,
        input: Input<'_>,
        sink: &mut dyn DecodeRowSink,
        _pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Progress, StepError<Self::Error>> {
        if !self.header_parsed {
            if input.bytes.len() < 2 {
                return Ok(Progress::need(0));
            }
            self.header_parsed = true;
            sink.begin(1, 1, FMT_RGB8).map_err(StepError::Sink)?;
            return Ok(Progress::new(
                2,
                Event::Metadata(MetadataUpdate::HeaderReady),
            ));
        }
        sink.provide_next_buffer(RowStrip::new(0, 1, 1), &FMT_RGB8)
            .map_err(StepError::Sink)?
            .row_mut(0)
            .copy_from_slice(&[7, 8, 9]);
        sink.finish().map_err(StepError::Sink)?;
        Ok(Progress::new(
            0,
            Event::Done(OutputInfo::full_decode(1, 1, FMT_RGB8)),
        ))
    }

    fn requested(&self) -> &[InputRequest] {
        &self.req
    }

    fn info(&self) -> Option<&ImageInfo> {
        self.header_parsed.then_some(&self.info)
    }

    fn streams_before_eof(&self) -> Option<bool> {
        self.header_parsed.then_some(self.streams)
    }
}

struct DummySink {
    buf: Vec<u8>,
}

impl DecodeRowSink for DummySink {
    fn provide_next_buffer(
        &mut self,
        strip: RowStrip,
        format: &PixelFormat,
    ) -> Result<PixelViewMut<'_>, SinkError> {
        let stride = strip.width as usize * format.layout().bytes_per_pixel();
        self.buf.resize(strip.height as usize * stride, 0);
        Ok(PixelViewMut::new(
            &mut self.buf,
            strip.width,
            strip.height,
            stride,
            format.clone(),
        )?)
    }
}

#[test]
fn encode_params_apply_through_dyn_codec_set_and_row_start() {
    fn assert_send_sync_static<T: Send + Sync + 'static>() {}
    assert_send_sync_static::<CodecSetRowStart>();
    assert_send_sync_static::<EncodeParams>();
    assert_send_sync_static::<DecodeParams>();

    let cfg = TestEncConfig::new();
    let in_place_hits = cfg.in_place_hits.clone();
    let observed_pulses = cfg.observed_pulses.clone();

    let codecs = CodecSet::new().with_send_encoder(cfg.clone());
    let params = EncodeParams::new()
        .with_fidelity(Fidelity::codec_quality(92.0))
        .with_generic_effort(7)
        .with_alpha_quality(88.0)
        .with_prefer_streaming(true);
    assert!(!params.is_empty());

    let pixels = PixelBuf::from_bytes(vec![1, 2, 3], 1, 1, FMT_RGB8).unwrap();

    // 1. CodecSet::encode_with_params
    let out = codecs
        .encode_with_params(ImageFormat::Pnm, &params, pixels.as_view())
        .unwrap();
    assert_eq!(out.data(), &[92, 7, 88, 1, 1, 2, 3]);

    // 2. CodecSet::encode_job_send_with_params
    let send_job: Box<dyn DynEncodeJob + Send> = codecs
        .encode_job_send_with_params(ImageFormat::Pnm, &params)
        .unwrap();
    let out2 = send_job.encode(pixels.as_view()).unwrap();
    assert_eq!(out2.data(), &[92, 7, 88, 1, 1, 2, 3]);

    // 3. CodecSet::estimate_encode_with_params reflects effort & streaming
    let est = codecs
        .estimate_encode_with_params(
            ImageFormat::Pnm,
            &params,
            &ImageCharacteristics::new(16, 16, FMT_RGB8),
            &ComputeEnvironment::default(),
        )
        .unwrap();
    assert_eq!(est.wall_ms(), Some(71));

    // 4. CodecSetRowStart with params + per-request pulse + push_rows_in_place
    let cancelled = Arc::new(AtomicBool::new(false));
    struct FlagStop(Arc<AtomicBool>);
    impl enough::Stop for FlagStop {
        fn check(&self) -> Result<(), enough::StopReason> {
            if self.0.load(Ordering::SeqCst) {
                Err(enough::StopReason::Cancelled)
            } else {
                Ok(())
            }
        }
    }
    let pulse = SharedPulse::new(zencodec::how_far::StopOnly::new(FlagStop(cancelled)));
    let starter = codecs
        .row_start(ImageFormat::Pnm)
        .with_fidelity(Fidelity::codec_quality(85.0))
        .with_generic_effort(3)
        .with_alpha_quality(60.0)
        .with_prefer_streaming(true)
        .with_pulse(pulse);
    let decl = EncodeDeclaration::new(1, 1, FMT_RGB8);
    let mut row_enc = starter.start(&decl).unwrap();
    assert_eq!(row_enc.plan().retention, InputRetention::bounded_strip(1));
    assert!(row_enc.plan().timing.streams());
    assert_eq!(observed_pulses.load(Ordering::SeqCst), 1);

    let mut mut_buf = PixelBuf::from_bytes(vec![0xAA, 0x55, 0x0F], 1, 1, FMT_RGB8).unwrap();
    row_enc.push_rows_in_place(mut_buf.as_view_mut()).unwrap();
    assert_eq!(in_place_hits.load(Ordering::SeqCst), 1);
    let row_out = row_enc.finish().unwrap();
    assert_eq!(row_out.data(), &[85, 3, 60, 1, 0x55, 0xAA, 0xF0]);
}

#[test]
fn encode_into_appends_to_reusable_vec_through_typed_and_dyn_paths() {
    let cfg = TestEncConfig::new();
    let hits = cfg.encode_into_hits.clone();
    let pixels = PixelBuf::from_bytes(vec![10, 20, 30], 1, 1, FMT_RGB8).unwrap();

    // Preserves existing prefix and returns appended byte count.
    let mut buf = Vec::with_capacity(64);
    buf.extend_from_slice(b"HDR");
    let cap_before = buf.capacity();
    let n = cfg
        .clone()
        .job()
        .encode_into(pixels.as_view(), &mut buf)
        .unwrap();
    assert_eq!(n, 7);
    assert_eq!(&buf[..3], b"HDR");
    assert_eq!(&buf[3..], &[75, 4, 80, 0, 10, 20, 30]);
    assert_eq!(buf.capacity(), cap_before);

    // Through DynEncoderConfig -> DynEncodeJob::encode_into
    buf.clear();
    let dyn_cfg: &dyn DynEncoderConfig = &cfg;
    let n2 = dyn_cfg
        .dyn_job()
        .encode_into(pixels.as_view(), &mut buf)
        .unwrap();
    assert_eq!(n2, 7);
    assert_eq!(buf, &[75, 4, 80, 0, 10, 20, 30]);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[test]
fn decode_params_and_streams_before_eof_flow_through_codec_set_and_wrappers() {
    let dec_cfg = TestDecConfig::new();
    assert_eq!(dec_cfg.prefers_streaming(), Some(false));
    assert_eq!(
        dec_cfg
            .clone()
            .with_prefer_streaming(true)
            .prefers_streaming(),
        Some(true)
    );

    let recorded = dec_cfg.recorded.clone();
    let codecs = CodecSet::new().with_decoder(dec_cfg.clone());
    let params = DecodeParams::new()
        .with_prefer_streaming(true)
        .with_orientation(OrientationHint::Correct)
        .with_crop_hint(PixelRect::new(1, 2, 3, 4))
        .with_gain_map_render(GainMapRender::Components)
        .with_start_frame_index(5);
    assert!(!params.is_empty());

    // Direct DynDecoderConfig::dyn_job_with
    let dyn_cfg: &dyn DynDecoderConfig = &dec_cfg;
    let _ = dyn_cfg
        .dyn_job_with(&params)
        .into_decoder(Cow::Borrowed(b"P6\n"), &[])
        .unwrap()
        .decode()
        .unwrap();

    // CodecSet::incremental_decoder_with (format detection + params + streams_before_eof)
    let mut inc = codecs.incremental_decoder_with(&[], params.clone());
    assert_eq!(inc.streams_before_eof(), None);
    let mut sink = DummySink { buf: Vec::new() };
    let data = b"P6\n1 1\n255\n\x01\x02\x03";
    let p1 = inc
        .step(
            Input::new(0, data).with_total_len(data.len() as u64),
            &mut sink,
            None,
        )
        .unwrap();
    assert_eq!(p1.event, Event::Metadata(MetadataUpdate::HeaderReady));
    assert_eq!(inc.streams_before_eof(), Some(true));

    let calls = recorded
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(calls.len(), 2);
    for entry in calls.iter() {
        assert_eq!(
            *entry,
            (
                true,
                OrientationHint::Correct,
                Some(PixelRect::new(1, 2, 3, 4)),
                GainMapRender::Components,
                5,
            )
        );
    }

    // WholeFileIncremental honestly reports `Some(false)` even before stepping.
    let whole = erase_incremental(WholeFileIncremental::new(dec_cfg.job(), &[]));
    assert_eq!(whole.streams_before_eof(), Some(false));

    // CodecSet::transcode_with_params forwards full EncodeParams (quality, effort,
    // alpha_quality, prefer_streaming) alongside metadata and color policies.
    let tc_codecs = CodecSet::new()
        .with_decoder(TestDecConfig::new())
        .with_send_encoder(TestEncConfig::new());
    let tc_params = EncodeParams::new()
        .with_fidelity(Fidelity::codec_quality(82.0))
        .with_generic_effort(6)
        .with_alpha_quality(77.0)
        .with_prefer_streaming(true);
    let tc_out = tc_codecs
        .transcode_with_params(
            data,
            ImageFormat::Pnm,
            &tc_params,
            zencodec::MetadataPolicy::Preserve,
            zencodec::ColorEmitPolicy::Balanced,
        )
        .unwrap();
    assert_eq!(&tc_out.data()[..4], &[82, 6, 77, 1]);
}

#[test]
fn controlled_start_keeps_layout_hints_native_and_forwards_explicit_requests() {
    use zencodec::{operation::DecodeOptions, storage::StorageBudget};
    let cfg = TestDecConfig::new();
    let codecs = CodecSet::new().with_decoder(cfg.clone());
    let options = DecodeOptions::new().with_format(ImageFormat::Pnm);
    for request in [
        options
            .clone()
            .prefer_layouts([zenpixels::SampleLayout::RGBA8]),
        options
            .clone()
            .prefer_pixel_formats([PixelFormat::RGBA8_SRGB]),
        options.require_pixel_format(PixelFormat::BGR8_SRGB),
    ] {
        assert!(
            request
                .start_controlled(&codecs, StorageBudget::new(4096, 4))
                .is_err()
        );
    }
    assert_eq!(
        *cfg.offers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        [PixelFormat::RGBA8_SRGB, PixelFormat::BGR8_SRGB]
    );
}

#[test]
fn layout_requests_probe_the_job_and_validate_the_real_output() {
    use zencodec::operation::{DecodeOptions, OperationError};
    use zenpixels::SampleLayout;
    let options = DecodeOptions::new()
        .with_format(ImageFormat::Pnm)
        .prefer_layouts([SampleLayout::BGR8, SampleLayout::RGB8, SampleLayout::RGBA8]);
    let run = |cfg: &TestDecConfig| options.decode(&CodecSet::new().with_decoder(cfg.clone()), b"");
    let cfg = TestDecConfig::new();
    let out = run(&cfg).unwrap();
    assert_eq!(out.pixels().row(0), &[10, 20, 30]);
    assert_eq!(
        *cfg.offers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        [PixelFormat::BGR8_SRGB]
    );

    let mut honoring = TestDecConfig::new();
    honoring.honor_bgr = true;
    let bgr = run(&honoring).unwrap();
    assert_eq!(bgr.pixels().format(), &PixelFormat::BGR8_SRGB);
    assert_eq!(bgr.pixels().row(0), &[30, 20, 10]);
    // Empty preferences select native without even requesting a prediction.
    honoring.predicted = None;
    let native = options
        .clone()
        .prefer_layouts([])
        .decode(&CodecSet::new().with_decoder(honoring), b"")
        .unwrap();
    assert_eq!(native.pixels().row(0), &[10, 20, 30]);

    let mut late = TestDecConfig::new();
    late.predicted = Some(zencodec::helpers::codec_spec(SampleLayout::RGB8));
    assert_eq!(run(&late).unwrap().pixels().format(), &FMT_RGB8);
    assert!(
        late.offers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    );

    for wrong in [
        PixelFormat::RGB16_SRGB,
        PixelFormat::RGB8_DISPLAY_P3,
        PixelFormat::RGBA8_SRGB,
    ] {
        let mut cfg = TestDecConfig::new();
        cfg.predicted = Some(wrong);
        assert!(matches!(
            run(&cfg).unwrap_err().error(),
            OperationError::OutputPixelFormat { .. }
        ));
    }
    let mut failed = TestDecConfig::new();
    failed.predicted = None;
    assert!(matches!(
        run(&failed).unwrap_err().error(),
        OperationError::Codec(_)
    ));
    assert!(
        failed
            .recorded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    );

    struct Cancel(Arc<AtomicBool>);
    impl enough::Stop for Cancel {
        fn check(&self) -> Result<(), enough::StopReason> {
            if self.0.load(Ordering::SeqCst) {
                Err(enough::StopReason::Cancelled)
            } else {
                Ok(())
            }
        }
    }
    let flag = Arc::new(AtomicBool::new(false));
    let mut stopped = TestDecConfig::new();
    stopped.cancel_after_probe = Some(flag.clone());
    let set = CodecSet::new()
        .with_decoder(stopped.clone())
        .with_pulse(SharedPulse::new(zencodec::how_far::StopOnly::new(Cancel(
            flag,
        ))));
    assert!(matches!(
        options.decode(&set, b"").unwrap_err().error(),
        OperationError::Stopped(_)
    ));
    assert!(
        stopped
            .recorded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    );
}
