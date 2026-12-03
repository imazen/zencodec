//! Caller-experience and thread-transfer verification for `RowEncoder`,
//! `BufferedRowEncoder`, `RowEncodeStart`, and `CodecSet` across both a
//! native-streaming codec (`ReferenceEncoderConfig`) and a whole-frame-only
//! codec (`StillEncoderConfig<WholeFrameStill>`).

use std::borrow::Cow;

use zencodec::advanced::{StillEncoder, StillEncoderConfig};
use zencodec::decode::{Decode, DecodeJob, DecoderConfig};
use zencodec::encode::{
    BufferedEncode, BufferedEncodeJob, BufferedRowEncoder, BufferedRowError, CodecSetRowStart,
    DynAnimationFrameEncoder, DynEncodeJob, DynEncoder, DynRowAdapter, DynRowEncoder,
    EncodeCapabilities, EncodeDeclaration, EncodeJob, EncodeOutput, EncoderConfig, OutputTiming,
    RowEncodeFn, RowEncoder,
};
use zencodec::operation::PolicySet;
use zencodec::storage::StorageBudget;
use zencodec::{
    CodecSet, CodecSetError, ImageFormat, Metadata, ResourceLimits, SharedPulse,
    UnsupportedOperation,
};
use zencodec_io::row_encode::{self, Options, Raster};
use zencodec_io::{EncoderSink, write_pending_dyn};
use zencodec_testkit::reference::{RefEnc, RefEncodeJob, RefError, RefRowEnc};
use zencodec_testkit::{ReferenceDecoderConfig, ReferenceEncoderConfig, TestImage};
use zenpixels::{PixelFormat, PixelView};

/// Minimal whole-frame-only codec authored via `StillEncoder` (declares no
/// `push_rows`; delegates wire encoding to `ReferenceEncoderConfig`).
#[derive(Clone, Debug, Default)]
struct WholeFrameStill;

static WHOLE_CAPS: EncodeCapabilities = EncodeCapabilities::new().with_native_alpha(true);
static WHOLE_FORMATS: &[PixelFormat] = &[PixelFormat::RGB8_SRGB, PixelFormat::RGBA8_SRGB];

impl StillEncoder for WholeFrameStill {
    type Error = RefError;

    fn format() -> ImageFormat {
        ImageFormat::Pnm
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        WHOLE_FORMATS
    }

    fn capabilities() -> &'static EncodeCapabilities {
        &WHOLE_CAPS
    }

    fn reject(op: UnsupportedOperation) -> RefError {
        RefError::Unsupported(op)
    }

    fn encode_still(
        self,
        pixels: PixelView<'_>,
        _metadata: Option<Metadata>,
        _limits: ResourceLimits,
        _pulse: SharedPulse,
    ) -> Result<EncodeOutput, RefError> {
        ReferenceEncoderConfig::new().encode(pixels)
    }
}

type WholeFrameConfig = StillEncoderConfig<WholeFrameStill>;

fn assert_send<T: Send>() {}
fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn compile_time_send_and_sync_bounds_have_zero_regressions() {
    assert_send_sync::<ReferenceEncoderConfig>();
    assert_send_sync::<WholeFrameConfig>();
    assert_send_sync::<CodecSet>();
    assert_send_sync::<CodecSetRowStart>();

    assert_send::<RefEncodeJob>();
    assert_send::<RefEnc>();
    assert_send::<RefRowEnc>();
    assert_send::<BufferedRowEncoder<RefEnc>>();
    assert_send::<BufferedEncode<RefEnc>>();
    assert_send::<BufferedEncodeJob<RefEncodeJob>>();
    assert_send::<BufferedEncodeJob<Box<dyn DynEncodeJob + Send>>>();
    assert_send::<DynRowAdapter>();
    assert_send::<Box<dyn DynEncoder>>();
    assert_send::<Box<dyn DynRowEncoder>>();
    assert_send::<Box<dyn DynAnimationFrameEncoder>>();
    assert_send::<Box<dyn DynEncodeJob + Send>>();

    assert_send::<EncoderSink<RefEncodeJob>>();
    assert_send::<EncoderSink<Box<dyn DynEncodeJob + Send>>>();
    assert_send::<EncoderSink<CodecSetRowStart>>();
    assert_send::<EncoderSink<BufferedEncode<RefEnc>>>();
    assert_send::<EncoderSink<BufferedEncodeJob<Box<dyn DynEncodeJob + Send>>>>();
}

fn view_bytes(view: PixelView<'_>) -> Vec<u8> {
    let mut px = Vec::new();
    for y in 0..view.height() {
        px.extend_from_slice(view.row(y));
    }
    px
}

fn decode_pixels(bytes: &[u8]) -> Vec<u8> {
    let out = ReferenceDecoderConfig
        .job()
        .decoder(Cow::Borrowed(bytes), &[])
        .unwrap()
        .decode()
        .unwrap();
    view_bytes(out.pixels())
}

#[test]
fn buffered_row_encoder_adapts_whole_frame_codec_and_enforces_max_bytes() {
    let img = TestImage::rgba8_gradient(12, 16);
    let view = img.as_slice();
    let want = view_bytes(view.clone());
    let decl = EncodeDeclaration::new(view.width(), view.height(), PixelFormat::RGBA8_SRGB);

    // Whole-frame StillEncoderConfig refuses native row_encoder.
    let err = WholeFrameConfig::default()
        .job()
        .row_encoder(&decl)
        .err()
        .expect("whole-frame codec must refuse native row_encoder");
    assert_eq!(
        zencodec::find_cause::<UnsupportedOperation>(&err),
        Some(&UnsupportedOperation::RowLevelEncode)
    );

    // BufferedRowEncoder::with_max_bytes refuses upfront before allocating.
    let enc = WholeFrameConfig::default().job().encoder().unwrap();
    let too_small = BufferedRowEncoder::with_max_bytes(enc, &decl, 32).unwrap_err();
    assert!(matches!(
        too_small,
        BufferedRowError::BufferLimitExceeded { .. }
    ));

    // job.buffered_row_encoder(&decl) adapts it cleanly and honestly reports AT_FINISH.
    let mut row_enc = WholeFrameConfig::default()
        .job()
        .buffered_row_encoder(&decl)
        .unwrap();
    assert_eq!(row_enc.output_timing(), OutputTiming::AT_FINISH);
    for y in (0..view.height()).step_by(4) {
        row_enc.push_rows(view.sub_rows(y, 4).unwrap()).unwrap();
        assert!(row_enc.pending_output().is_empty());
    }
    let encoded = row_enc.finish().unwrap();
    assert_eq!(decode_pixels(encoded.data()), want);
}

#[test]
fn codec_set_row_encoder_strict_and_or_buffered_work_for_both_codec_shapes() {
    let img = TestImage::rgba8_gradient(8, 12);
    let view = img.as_slice();
    let want = view_bytes(view.clone());
    let decl = EncodeDeclaration::new(view.width(), view.height(), PixelFormat::RGBA8_SRGB);

    let streaming_set = CodecSet::new()
        .with_decoder(ReferenceDecoderConfig)
        .with_send_encoder(ReferenceEncoderConfig::new());
    let whole_frame_set = CodecSet::new()
        .with_decoder(ReferenceDecoderConfig)
        .with_send_encoder(WholeFrameConfig::default());

    // Strict native: succeeds on streaming codec, refuses RowLevelEncode on whole-frame codec.
    let mut native = streaming_set.row_encoder(ImageFormat::Pnm, &decl).unwrap();
    assert_eq!(native.output_timing(), OutputTiming::streaming(0));
    let mut drained = Vec::new();
    write_pending_dyn(&mut *native, &mut drained).unwrap();
    assert!(!drained.is_empty(), "header streamed immediately");
    for y in (0..view.height()).step_by(4) {
        native.push_rows(view.sub_rows(y, 4).unwrap()).unwrap();
        write_pending_dyn(&mut *native, &mut drained).unwrap();
    }
    drained.extend_from_slice(native.finish().unwrap().data());
    assert_eq!(decode_pixels(&drained), want);

    let err = whole_frame_set
        .row_encoder(ImageFormat::Pnm, &decl)
        .unwrap_err();
    assert_eq!(
        zencodec::find_cause::<UnsupportedOperation>(&err),
        Some(&UnsupportedOperation::RowLevelEncode)
    );

    // Transparent fallback: streaming codec stays native streaming; whole-frame codec buffers honestly.
    let mut auto_stream = streaming_set
        .row_encoder_or_buffered(ImageFormat::Pnm, &decl)
        .unwrap();
    assert_eq!(auto_stream.output_timing(), OutputTiming::streaming(0));
    let mut auto_buf = whole_frame_set
        .row_encoder_or_buffered(ImageFormat::Pnm, &decl)
        .unwrap();
    assert_eq!(auto_buf.output_timing(), OutputTiming::AT_FINISH);

    let mut out_stream = Vec::new();
    for y in (0..view.height()).step_by(4) {
        let strip = view.sub_rows(y, 4).unwrap();
        auto_stream.push_rows(strip.clone()).unwrap();
        auto_stream.take_output(&mut out_stream);
        auto_buf.push_rows(strip).unwrap();
    }
    out_stream.extend_from_slice(auto_stream.finish().unwrap().data());
    let out_buf = auto_buf.finish().unwrap();
    assert_eq!(decode_pixels(&out_stream), want);
    assert_eq!(decode_pixels(out_buf.data()), want);

    // Non-RowLevelEncode errors are NEVER swallowed by row_encoder_or_buffered.
    let bad_decl = EncodeDeclaration::new(0, 12, PixelFormat::RGBA8_SRGB);
    assert!(
        streaming_set
            .row_encoder_or_buffered(ImageFormat::Pnm, &bad_decl)
            .is_err()
    );

    // encode_job_send refuses local-only registration, succeeds on with_send_encoder.
    let local_set = CodecSet::new().with_encoder(ReferenceEncoderConfig::new());
    assert!(matches!(
        local_set.encode_job_send(ImageFormat::Pnm),
        Err(CodecSetError::EncoderJobNotSend(ImageFormat::Pnm))
    ));
    let send_job = streaming_set.encode_job_send(ImageFormat::Pnm).unwrap();
    let enc = send_job.into_row_encoder(&decl).unwrap();
    assert_eq!(enc.output_timing(), OutputTiming::streaming(0));
}

#[test]
fn dyn_row_encoder_can_move_across_threads_mid_stream() {
    let img = TestImage::rgba8_gradient(8, 16);
    let view = img.as_slice();
    let want = view_bytes(view.clone());
    let decl = EncodeDeclaration::new(view.width(), view.height(), PixelFormat::RGBA8_SRGB);
    let set = CodecSet::new().with_send_encoder(ReferenceEncoderConfig::new());

    let mut enc = set.row_encoder(ImageFormat::Pnm, &decl).unwrap();
    let mut out = Vec::new();
    enc.take_output(&mut out);
    for y in 0..8 {
        enc.push_rows(view.sub_rows(y, 1).unwrap()).unwrap();
        enc.take_output(&mut out);
    }

    // Move the live DynRowEncoder across a real OS thread boundary mid-stream.
    let img_bytes = want.clone();
    let rest = std::thread::spawn(move || {
        let mut tail = Vec::new();
        for y in 8..16 {
            let row_bytes = 8 * 4;
            let row = PixelView::new(
                &img_bytes[y as usize * row_bytes..(y as usize + 1) * row_bytes],
                8,
                1,
                row_bytes,
                &zenpixels::formats::RGBA8_SRGB,
            )
            .unwrap();
            enc.push_rows(row).unwrap();
            enc.take_output(&mut tail);
        }
        tail.extend_from_slice(enc.finish().unwrap().data());
        tail
    })
    .join()
    .unwrap();

    out.extend_from_slice(&rest);
    assert_eq!(decode_pixels(&out), want);
}

#[test]
fn encoder_sink_and_row_encode_work_across_every_caller_approach() {
    let img = TestImage::rgba8_gradient(8, 12);
    let view = img.as_slice();
    let want = view_bytes(view.clone());
    let source_bytes = ReferenceEncoderConfig::new()
        .encode(view.clone())
        .unwrap()
        .into_vec();

    let streaming_set = CodecSet::new()
        .with_decoder(ReferenceDecoderConfig)
        .with_send_encoder(ReferenceEncoderConfig::new());
    let whole_frame_set = CodecSet::new()
        .with_decoder(ReferenceDecoderConfig)
        .with_encoder(WholeFrameConfig::default());

    // 1. EncoderSink with typed native EncodeJob
    let mut sink = EncoderSink::new(ReferenceEncoderConfig::new().job());
    ReferenceDecoderConfig
        .job()
        .push_decoder(Cow::Borrowed(&source_bytes), &mut sink, &[])
        .unwrap();
    assert_eq!(sink.output_timing(), Some(OutputTiming::streaming(0)));
    let mut out = Vec::new();
    sink.take_output(&mut out);
    out.extend_from_slice(sink.finish().unwrap().data());
    assert_eq!(decode_pixels(&out), want);

    // 2. EncoderSink::buffered over a whole-frame one-shot Encoder
    let mut sink = EncoderSink::buffered(WholeFrameConfig::default().job().encoder().unwrap());
    ReferenceDecoderConfig
        .job()
        .push_decoder(Cow::Borrowed(&source_bytes), &mut sink, &[])
        .unwrap();
    assert_eq!(sink.output_timing(), Some(OutputTiming::AT_FINISH));
    let out = sink.finish().unwrap();
    assert_eq!(decode_pixels(out.data()), want);

    // 3. EncoderSink with CodecSet::row_start_or_buffered — same call works for BOTH sets
    for (set, expected_timing) in [
        (&streaming_set, OutputTiming::streaming(0)),
        (&whole_frame_set, OutputTiming::AT_FINISH),
    ] {
        let mut sink = EncoderSink::new(set.row_start_or_buffered(ImageFormat::Pnm));
        set.decode_job(ImageFormat::Pnm)
            .unwrap()
            .push_decode(Cow::Borrowed(&source_bytes), &mut sink, &[])
            .unwrap();
        assert_eq!(sink.output_timing(), Some(expected_timing));
        let mut bytes = Vec::new();
        sink.take_output(&mut bytes);
        bytes.extend_from_slice(sink.finish().unwrap().data());
        assert_eq!(decode_pixels(&bytes), want);
    }

    // 4. row_encode::encode with typed EncodeJob, BufferedEncodeJob, CodecSetRowStart, and RowEncodeFn
    let budget = StorageBudget::new(1024 * 1024, 64);
    let mut w1 = Vec::new();
    row_encode::encode(
        ReferenceEncoderConfig::new().job(),
        Raster::new(view.clone()),
        &mut w1,
        PolicySet::new(),
        Options::new(budget.clone(), 1024 * 1024),
        None,
    )
    .unwrap();
    assert_eq!(decode_pixels(&w1), want);

    let mut w2 = Vec::new();
    row_encode::encode(
        BufferedEncodeJob::new(WholeFrameConfig::default().job()),
        Raster::new(view.clone()),
        &mut w2,
        PolicySet::new(),
        Options::new(budget.clone(), 1024 * 1024),
        None,
    )
    .unwrap();
    assert_eq!(decode_pixels(&w2), want);

    let mut w3 = Vec::new();
    row_encode::encode(
        whole_frame_set.row_start_or_buffered(ImageFormat::Pnm),
        Raster::new(view.clone()),
        &mut w3,
        PolicySet::new(),
        Options::new(budget.clone(), 1024 * 1024),
        None,
    )
    .unwrap();
    assert_eq!(decode_pixels(&w3), want);

    let mut w4 = Vec::new();
    row_encode::encode(
        RowEncodeFn::new(|decl| {
            streaming_set
                .row_encoder_or_buffered(ImageFormat::Pnm, decl)
                .map(DynRowAdapter)
        }),
        Raster::new(view),
        &mut w4,
        PolicySet::new(),
        Options::new(budget, 1024 * 1024),
        None,
    )
    .unwrap();
    assert_eq!(decode_pixels(&w4), want);
}
