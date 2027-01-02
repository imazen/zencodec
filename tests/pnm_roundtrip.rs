//! Integration test exercising the full zencodec API via a PNM codec.
//!
//! Tests both concrete (generic) and dyn-dispatch (object-safe) paths.
//! The PNM codec uses `whereat::At<PnmError>` as its error type to validate
//! that location traces survive dyn dispatch and error chain inspection.

mod pnm;

use std::borrow::Cow;

use pnm::{PnmDecoderConfig, PnmEncoderConfig};

use zencodec::decode::{Decode, DecodeJob, DecoderConfig, DynDecoderConfig};
use zencodec::encode::{DynEncoderConfig, EncodeJob, Encoder, EncoderConfig};
use zencodec::{ImageFormat, ResourceLimits, UnsupportedOperation};
use zenpixels::{ByteStorageMut, PixelBuf, PixelBufParts, PixelFormat, PixelView};

// =========================================================================
// Test data helpers
// =========================================================================

/// Create a 4x2 RGB8 test image with known pixel values.
fn test_rgb8_pixels() -> PixelBuf {
    #[rustfmt::skip]
    let data: Vec<u8> = vec![
        // Row 0: red, green, blue, white
        255,   0,   0,
          0, 255,   0,
          0,   0, 255,
        255, 255, 255,
        // Row 1: black, yellow, cyan, magenta
          0,   0,   0,
        255, 255,   0,
          0, 255, 255,
        255,   0, 255,
    ];
    PixelBuf::from_bytes(data, 4, 2, PixelFormat::RGB8_SRGB).expect("valid test buffer")
}

/// Create a 3x2 Gray8 test image.
fn test_gray8_pixels() -> PixelBuf {
    let data: Vec<u8> = vec![0, 128, 255, 64, 192, 32];
    PixelBuf::from_bytes(data, 3, 2, PixelFormat::GRAY8_SRGB).expect("valid test buffer")
}

// =========================================================================
// Concrete API tests (generic, no type erasure)
// =========================================================================

#[test]
fn concrete_encode_decode_rgb8_roundtrip() {
    let pixels = test_rgb8_pixels();

    // Encode: Config → Job → Encoder → encode()
    let config = PnmEncoderConfig::new();
    let job = config.job();
    let encoder = job.encoder().expect("encoder creation");
    let output = encoder.encode(pixels.as_view()).expect("encode");

    assert_eq!(output.format(), ImageFormat::Pnm);
    assert!(!output.is_empty());

    assert_eq!(output.mime_type(), "image/x-portable-anymap");
    assert_eq!(output.extension(), "pnm");

    // Verify PPM header
    let encoded = output.data();
    assert!(encoded.starts_with(b"P6\n4 2\n255\n"));

    // Decode: Config → Job → probe + decoder → decode()
    let dec_config = PnmDecoderConfig::new();
    let dec_job = dec_config.job();

    // Probe first
    let info = dec_job.probe(encoded).expect("probe");
    assert_eq!(info.width, 4);
    assert_eq!(info.height, 2);
    assert_eq!(info.format, ImageFormat::Pnm);

    // Full decode
    let decoder = dec_job
        .decoder(Cow::Borrowed(encoded), &[])
        .expect("decoder creation");
    let decoded = decoder.decode().expect("decode");

    // Verify roundtrip
    let orig = pixels.as_view();
    let result = decoded.pixels();
    assert_eq!(orig.width(), result.width());
    assert_eq!(orig.height(), result.height());
    assert_eq!(orig.format().clone(), result.format().clone());
    for y in 0..orig.height() {
        assert_eq!(orig.row(y), result.row(y), "row {y} mismatch");
    }
}

#[test]
fn concrete_encode_decode_gray8_roundtrip() {
    let pixels = test_gray8_pixels();

    let config = PnmEncoderConfig::new();
    let encoder = config.job().encoder().expect("encoder");
    let output = encoder.encode(pixels.as_view()).expect("encode");

    // Verify PGM header
    let encoded = output.data();
    assert!(encoded.starts_with(b"P5\n3 2\n255\n"));

    let dec_config = PnmDecoderConfig::new();
    let decoder = dec_config
        .job()
        .decoder(Cow::Borrowed(encoded), &[])
        .expect("decoder");
    let decoded = decoder.decode().expect("decode");

    let orig = pixels.as_view();
    let result = decoded.pixels();
    assert_eq!(orig.format().clone(), result.format().clone());
    for y in 0..orig.height() {
        assert_eq!(orig.row(y), result.row(y), "row {y} mismatch");
    }
}

// =========================================================================
// Dyn-dispatch API tests (object-safe, no generics)
// =========================================================================

#[test]
fn dyn_encode_decode_rgb8_roundtrip() {
    let pixels = test_rgb8_pixels();

    // Encode via DynEncoderConfig
    let config = PnmEncoderConfig::new();
    let enc_config: &dyn DynEncoderConfig = &config;

    assert_eq!(enc_config.format(), ImageFormat::Pnm);
    assert!(!enc_config.supported_pixel_formats().is_empty());

    let enc_job = enc_config.dyn_job();
    let encoder = enc_job.into_encoder().expect("dyn encoder");
    let output = encoder.encode(pixels.as_view()).expect("dyn encode");

    let encoded = output.into_vec();

    // Decode via DynDecoderConfig
    let dec_config = PnmDecoderConfig::new();
    let dyn_dec: &dyn DynDecoderConfig = &dec_config;

    assert_eq!(dyn_dec.formats(), &[ImageFormat::Pnm]);

    let dec_job = dyn_dec.dyn_job();

    // Probe via dyn job
    let info = dec_job.probe(&encoded).expect("dyn probe");
    assert_eq!(info.width, 4);
    assert_eq!(info.height, 2);

    // Decode via dyn decoder
    let decoder = dec_job
        .into_decoder(Cow::Borrowed(&encoded), &[])
        .expect("dyn decoder");
    let decoded = decoder.decode().expect("dyn decode");

    let orig = test_rgb8_pixels();
    let result = decoded.pixels();
    assert_eq!(orig.as_view().width(), result.width());
    assert_eq!(orig.as_view().height(), result.height());
    for y in 0..result.height() {
        assert_eq!(orig.as_view().row(y), result.row(y), "row {y} mismatch");
    }
}

#[test]
fn dyn_encode_decode_gray8_roundtrip() {
    let pixels = test_gray8_pixels();

    let enc_config = PnmEncoderConfig::new();
    let enc: &dyn DynEncoderConfig = &enc_config;
    let output = enc
        .dyn_job()
        .into_encoder()
        .expect("dyn encoder")
        .encode(pixels.as_view())
        .expect("dyn encode");

    let encoded = output.into_vec();

    let dec_config = PnmDecoderConfig::new();
    let dec: &dyn DynDecoderConfig = &dec_config;
    let decoded = dec
        .dyn_job()
        .into_decoder(Cow::Borrowed(&encoded), &[])
        .expect("dyn decoder")
        .decode()
        .expect("dyn decode");

    let orig = pixels.as_view();
    let result = decoded.pixels();
    assert_eq!(orig.format().clone(), result.format().clone());
    for y in 0..orig.height() {
        assert_eq!(orig.row(y), result.row(y), "row {y} mismatch");
    }
}

// =========================================================================
// Codec-agnostic helper function (demonstrates the dispatch pattern)
// =========================================================================

fn encode_with_any_codec(
    config: &dyn DynEncoderConfig,
    pixels: PixelView<'_>,
) -> Result<Vec<u8>, zencodec::encode::BoxedError> {
    let job = config.dyn_job();
    let encoder = job.into_encoder()?;
    Ok(encoder.encode(pixels)?.into_vec())
}

fn decode_with_any_codec(
    config: &dyn DynDecoderConfig,
    data: &[u8],
) -> Result<PixelBuf, zencodec::decode::BoxedError> {
    let job = config.dyn_job();
    let decoder = job.into_decoder(Cow::Borrowed(data), &[])?;
    Ok(decoder.decode()?.into_buffer())
}

#[test]
fn codec_agnostic_roundtrip() {
    let pixels = test_rgb8_pixels();

    let enc_config = PnmEncoderConfig::new();
    let encoded =
        encode_with_any_codec(&enc_config, pixels.as_view()).expect("codec-agnostic encode");

    let dec_config = PnmDecoderConfig::new();
    let decoded = decode_with_any_codec(&dec_config, &encoded).expect("codec-agnostic decode");

    let orig = pixels.as_view();
    let result = decoded.as_view();
    for y in 0..orig.height() {
        assert_eq!(orig.row(y), result.row(y), "row {y} mismatch");
    }
}

// =========================================================================
// Config trait static methods
// =========================================================================

#[test]
fn encoder_config_static_methods() {
    assert_eq!(
        <PnmEncoderConfig as EncoderConfig>::format(),
        ImageFormat::Pnm
    );

    let descs = <PnmEncoderConfig as EncoderConfig>::supported_pixel_formats();
    assert!(descs.contains(&PixelFormat::RGB8_SRGB));
    assert!(descs.contains(&PixelFormat::GRAY8_SRGB));

    let caps = <PnmEncoderConfig as EncoderConfig>::capabilities();
    assert!(caps.lossless());
}

#[test]
fn decoder_config_static_methods() {
    assert_eq!(
        <PnmDecoderConfig as DecoderConfig>::formats(),
        &[ImageFormat::Pnm]
    );

    let descs = <PnmDecoderConfig as DecoderConfig>::supported_pixel_formats();
    assert!(descs.contains(&PixelFormat::RGB8_SRGB));
    assert!(descs.contains(&PixelFormat::GRAY8_SRGB));

    let caps = <PnmDecoderConfig as DecoderConfig>::capabilities();
    assert!(caps.cheap_probe());
}

// =========================================================================
// Probing and output_info
// =========================================================================

#[test]
fn probe_and_output_info() {
    let pixels = test_rgb8_pixels();
    let config = PnmEncoderConfig::new();
    let encoded = config
        .job()
        .encoder()
        .unwrap()
        .encode(pixels.as_view())
        .unwrap()
        .into_vec();

    let dec_config = PnmDecoderConfig::new();
    let job = dec_config.job();

    let info = job.probe(&encoded).unwrap();
    assert_eq!(info.width, 4);
    assert_eq!(info.height, 2);

    let out_info = job.output_info(&encoded).unwrap();
    assert_eq!(out_info.width, 4);
    assert_eq!(out_info.height, 2);
    assert_eq!(out_info.native_format, PixelFormat::RGB8_SRGB);
}

// =========================================================================
// Resource limits
// =========================================================================

#[test]
fn decode_respects_dimension_limits() {
    let pixels = test_rgb8_pixels();
    let config = PnmEncoderConfig::new();
    let encoded = config
        .job()
        .encoder()
        .unwrap()
        .encode(pixels.as_view())
        .unwrap()
        .into_vec();

    // Set limits that reject 4x2 images
    let limits = ResourceLimits::none().with_max_width(2);
    let dec_config = PnmDecoderConfig::new();
    let job = dec_config.job().with_limits(limits);
    let result = job.decoder(Cow::Borrowed(&encoded), &[]);

    assert!(result.is_err(), "should reject image exceeding width limit");
}

// =========================================================================
// Error cases
// =========================================================================

#[test]
fn decode_invalid_data() {
    let dec_config = PnmDecoderConfig::new();
    let job = dec_config.job();
    let result = job.probe(b"not a pnm file");
    assert!(result.is_err());
}

#[test]
fn decode_truncated() {
    let dec_config = PnmDecoderConfig::new();
    let result = dec_config.job().probe(b"P6");
    assert!(result.is_err());
}

#[test]
fn unsupported_animation_encode() {
    let config = PnmEncoderConfig::new();
    let job = config.job();
    let result = job.animation_frame_encoder();
    assert!(result.is_err(), "PNM has no animation support");
}

#[test]
fn unsupported_streaming_decode() {
    let pixels = test_rgb8_pixels();
    let config = PnmEncoderConfig::new();
    let encoded = config
        .job()
        .encoder()
        .unwrap()
        .encode(pixels.as_view())
        .unwrap()
        .into_vec();

    let dec_config = PnmDecoderConfig::new();
    let job = dec_config.job();
    let result = job.streaming_decoder(Cow::Borrowed(&encoded), &[]);
    assert!(result.is_err(), "PNM has no streaming decode");
}

#[test]
fn unsupported_animation_decode() {
    let pixels = test_rgb8_pixels();
    let config = PnmEncoderConfig::new();
    let encoded = config
        .job()
        .encoder()
        .unwrap()
        .encode(pixels.as_view())
        .unwrap()
        .into_vec();

    let dec_config = PnmDecoderConfig::new();
    let job = dec_config.job();
    let result = job.animation_frame_decoder(Cow::Borrowed(&encoded), &[]);
    assert!(result.is_err(), "PNM has no animation decode");
}

// =========================================================================
// Error ergonomics: find_cause through dyn dispatch
// =========================================================================

#[test]
fn find_cause_limit_exceeded_through_dyn_decode() {
    let pixels = test_rgb8_pixels();
    let config = PnmEncoderConfig::new();
    let encoded = config
        .job()
        .encoder()
        .unwrap()
        .encode(pixels.as_view())
        .unwrap()
        .into_vec();

    // Decode with limits that reject this image — through dyn dispatch
    let limits = ResourceLimits::none().with_max_width(2);
    let dec_config = PnmDecoderConfig::new();
    let dyn_dec: &dyn DynDecoderConfig = &dec_config;

    let mut job = dyn_dec.dyn_job();
    job.set_limits(limits);
    let result = job.into_decoder(Cow::Borrowed(&encoded), &[]);

    let err = match result {
        Err(e) => e,
        Ok(_) => panic!("should fail with limit exceeded"),
    };

    // The error is BoxedError containing At<PnmError>.
    // At<PnmError>::source() delegates to PnmError::source(),
    // which for #[from] LimitExceeded returns Some(&LimitExceeded).
    // find_cause walks: At<PnmError> → PnmError::source() → LimitExceeded
    let limit = zencodec::find_cause::<zencodec::LimitExceeded>(&*err);
    assert!(
        limit.is_some(),
        "find_cause should find LimitExceeded through BoxedError → At<PnmError> chain"
    );
}

#[test]
fn find_cause_unsupported_through_dyn_decode() {
    let pixels = test_rgb8_pixels();
    let config = PnmEncoderConfig::new();
    let encoded = config
        .job()
        .encoder()
        .unwrap()
        .encode(pixels.as_view())
        .unwrap()
        .into_vec();

    // Try streaming decode (unsupported) through dyn dispatch
    let dec_config = PnmDecoderConfig::new();
    let dyn_dec: &dyn DynDecoderConfig = &dec_config;

    let job = dyn_dec.dyn_job();
    let result = job.into_streaming_decoder(Cow::Borrowed(&encoded), &[]);

    let err = match result {
        Err(e) => e,
        Ok(_) => panic!("streaming decode should fail"),
    };

    let op = zencodec::find_cause::<UnsupportedOperation>(&*err);
    assert!(
        op.is_some(),
        "find_cause should find UnsupportedOperation through BoxedError → At<PnmError>"
    );
    assert_eq!(op.unwrap(), &UnsupportedOperation::RowLevelDecode);
}

#[test]
fn find_cause_unsupported_through_dyn_encode() {
    let enc_config = PnmEncoderConfig::new();
    let dyn_enc: &dyn DynEncoderConfig = &enc_config;

    let job = dyn_enc.dyn_job();
    let result = job.into_animation_frame_encoder();

    let err = match result {
        Err(e) => e,
        Ok(_) => panic!("animation encode should fail"),
    };

    let op = zencodec::find_cause::<UnsupportedOperation>(&*err);
    assert!(
        op.is_some(),
        "find_cause should find UnsupportedOperation through BoxedError → At<PnmError>"
    );
    assert_eq!(op.unwrap(), &UnsupportedOperation::AnimationEncode);
}

#[test]
fn concrete_error_preserves_at_wrapper() {
    // Verify that At<PnmError> is accessible through BoxedError via downcast
    let pixels = test_rgb8_pixels();
    let config = PnmEncoderConfig::new();
    let encoded = config
        .job()
        .encoder()
        .unwrap()
        .encode(pixels.as_view())
        .unwrap()
        .into_vec();

    // Trigger a LimitExceeded through dyn dispatch
    let limits = ResourceLimits::none().with_max_height(1);
    let dec_config = PnmDecoderConfig::new();
    let dyn_dec: &dyn DynDecoderConfig = &dec_config;

    let mut job = dyn_dec.dyn_job();
    job.set_limits(limits);
    let err = match job.into_decoder(Cow::Borrowed(&encoded), &[]) {
        Err(e) => e,
        Ok(_) => panic!("should fail with limit exceeded"),
    };

    // BoxedError contains At<PnmError> — downcast to access it
    let at_err = err.downcast_ref::<whereat::At<pnm::PnmError>>();
    assert!(
        at_err.is_some(),
        "BoxedError should be downcastable to At<PnmError>"
    );

    // Access the inner PnmError through At::error()
    let pnm_err = at_err.unwrap().error();
    assert!(
        matches!(pnm_err, pnm::PnmError::LimitExceeded(_)),
        "inner error should be the LimitExceeded variant"
    );
}

#[test]
fn whereat_trace_has_location() {
    // Verify that At<PnmError> captures source location via start_at()
    let dec_config = PnmDecoderConfig::new();
    let job = dec_config.job();
    let err = job.probe(b"not a pnm").expect_err("should fail");

    // The error is At<PnmError> with at least one location frame
    assert!(
        err.frame_count() > 0,
        "At<PnmError> from start_at() should have at least one location frame"
    );

    // Check that the trace includes a file path (from #[track_caller])
    let debug_str = format!("{:?}", err);
    assert!(
        debug_str.contains("pnm"),
        "Debug output should contain source file reference: {debug_str}"
    );
}

#[test]
fn find_cause_returns_none_for_absent_type() {
    let dec_config = PnmDecoderConfig::new();
    let dyn_dec: &dyn DynDecoderConfig = &dec_config;

    let job = dyn_dec.dyn_job();
    let err = job.probe(b"not a pnm").expect_err("should fail");

    // InvalidData doesn't have LimitExceeded in its source chain
    assert!(
        zencodec::find_cause::<zencodec::LimitExceeded>(&*err).is_none(),
        "find_cause should return None when cause type is absent"
    );
}

// =========================================================================
// Sink exploration tests
//
// These tests exercise DecodeRowSink in various use cases to surface
// design constraints and gaps in the current trait.
// =========================================================================

use zencodec::decode::{DecodeRowSink, SinkError};
use zenpixels::PixelViewMut;

fn gcd(mut a: usize, mut b: usize) -> usize {
    while b != 0 {
        let t = b;
        b = a % b;
        a = t;
    }
    a
}

fn lcm(a: usize, b: usize) -> usize {
    a / gcd(a, b) * b
}

/// Use case: decode_into alternative.
///
/// A pre-allocated buffer sink knows its dimensions and format upfront.
/// The caller allocates the buffer before decode starts, and the sink
/// just hands out slices into it.
///
/// This works well with the current trait — the sink validates that the
/// codec's descriptor matches what was pre-allocated.
#[test]
fn sink_preallocated_buffer() {
    // Encode a test image
    let pixels = test_rgb8_pixels(); // 4x2 RGB8
    let config = PnmEncoderConfig::new();
    let encoded = config
        .job()
        .encoder()
        .unwrap()
        .encode(pixels.as_view())
        .unwrap();

    // Pre-allocate a buffer for decode output
    let width = 4u32;
    let height = 2u32;
    let desc = PixelFormat::RGB8_SRGB;
    let bpp = desc.layout().bytes_per_pixel();
    let stride = width as usize * bpp;
    let mut buffer = vec![0u8; stride * height as usize];

    struct PreallocSink<'a> {
        buf: &'a mut [u8],
        expected_desc: PixelFormat,
        expected_width: u32,
        total_height: u32,
        stride: usize,
    }

    impl DecodeRowSink for PreallocSink<'_> {
        fn provide_next_buffer(
            &mut self,
            strip: zencodec::decode::RowStrip,
            descriptor: &PixelFormat,
        ) -> Result<PixelViewMut<'_>, SinkError> {
            let (y, height, width) = (strip.y, strip.height, strip.width);
            // Validate format matches what we pre-allocated for
            if descriptor != &self.expected_desc {
                return Err(format!(
                    "format mismatch: expected {:?}, got {:?}",
                    self.expected_desc, descriptor
                )
                .into());
            }
            if width != self.expected_width {
                return Err(format!(
                    "width mismatch: expected {}, got {}",
                    self.expected_width, width
                )
                .into());
            }
            if y + height > self.total_height {
                return Err("strip exceeds buffer bounds".into());
            }

            let start = y as usize * self.stride;
            let bpp = descriptor.layout().bytes_per_pixel();
            let row_bytes = width as usize * bpp;
            let end = start + (height as usize - 1) * self.stride + row_bytes;
            Ok(PixelViewMut::new(
                &mut self.buf[start..end],
                width,
                height,
                self.stride,
                descriptor.clone(),
            )
            .expect("valid slice"))
        }
    }

    let mut sink = PreallocSink {
        buf: &mut buffer,
        expected_desc: desc,
        expected_width: width,
        total_height: height,
        stride,
    };

    // Decode via push_decoder
    let dec_config = PnmDecoderConfig::new();
    let job = dec_config.job();
    let info = job
        .push_decoder(Cow::Borrowed(encoded.data()), &mut sink, &[])
        .expect("push_decoder");

    assert_eq!(info.width, 4);
    assert_eq!(info.height, 2);
    assert_eq!(info.native_format, PixelFormat::RGB8_SRGB);

    // Verify pixel data matches original
    let orig = pixels.as_view();
    for y in 0..height {
        let orig_row = orig.row(y);
        let start = y as usize * stride;
        let end = start + stride;
        assert_eq!(&buffer[start..end], orig_row, "row {y} mismatch");
    }
}

/// Use case: format-constrained sink.
///
/// The sink only accepts RGBA8 but the codec produces RGB8. With begin(),
/// the sink rejects the format upfront — before any strips are pushed.
/// This is much better than discovering the mismatch at provide_next_buffer()
/// time after decode work has already been done.
#[test]
fn sink_format_mismatch_rejected_at_begin() {
    struct Rgba8OnlySink {
        buf: Vec<u8>,
    }

    impl DecodeRowSink for Rgba8OnlySink {
        fn begin(
            &mut self,
            _width: u32,
            _height: u32,
            descriptor: PixelFormat,
        ) -> Result<(), SinkError> {
            if descriptor != PixelFormat::RGBA8_SRGB {
                return Err(format!("sink requires RGBA8, got {:?}", descriptor).into());
            }
            Ok(())
        }

        fn provide_next_buffer(
            &mut self,
            strip: zencodec::decode::RowStrip,
            descriptor: &PixelFormat,
        ) -> Result<PixelViewMut<'_>, SinkError> {
            let (height, width) = (strip.height, strip.width);
            let bpp = descriptor.layout().bytes_per_pixel();
            let stride = width as usize * bpp;
            let needed = height as usize * stride;
            self.buf.resize(needed, 0);
            Ok(
                PixelViewMut::new(&mut self.buf, width, height, stride, descriptor.clone())
                    .expect("valid slice"),
            )
        }
    }

    let mut sink = Rgba8OnlySink { buf: Vec::new() };

    // RGB8 → rejected at begin(), before any strips are pushed
    let result = sink.begin(4, 2, PixelFormat::RGB8_SRGB);
    assert!(result.is_err());
    let err_msg = result.unwrap_err().to_string();
    assert!(err_msg.contains("RGBA8"), "{err_msg}");

    // RGBA8 → accepted
    let mut sink2 = Rgba8OnlySink { buf: Vec::new() };
    sink2.begin(4, 2, PixelFormat::RGBA8_SRGB).unwrap();
}

/// Use case: row-processing pipeline sink.
///
/// The sink processes each strip as it arrives (e.g., color conversion,
/// downsampling, or writing to a file). The previous strip is processed
/// when provide_next_buffer() is called for the next one, and the last
/// strip is processed in finish().
#[test]
fn sink_row_processing_pipeline() {
    let pixels = test_rgb8_pixels(); // 4x2 RGB8
    let config = PnmEncoderConfig::new();
    let encoded = config
        .job()
        .encoder()
        .unwrap()
        .encode(pixels.as_view())
        .unwrap();

    struct ProcessingSink {
        strip_buf: Vec<u8>,
        row_sums: Vec<u32>,
        pending_strip: Option<(u32, u32, u32)>, // (y, height, width) of previous strip
    }

    impl ProcessingSink {
        fn process_pending(&mut self) {
            if let Some((y, height, width)) = self.pending_strip.take() {
                let bpp = 3; // RGB8
                let stride = width as usize * bpp;
                for row_idx in 0..height {
                    let row_start = row_idx as usize * stride;
                    let mut sum = 0u32;
                    for x in 0..width as usize {
                        sum += self.strip_buf[row_start + x * bpp] as u32;
                    }
                    self.row_sums.push(sum);
                    let _ = y;
                }
            }
        }
    }

    impl DecodeRowSink for ProcessingSink {
        fn provide_next_buffer(
            &mut self,
            strip: zencodec::decode::RowStrip,
            descriptor: &PixelFormat,
        ) -> Result<PixelViewMut<'_>, SinkError> {
            let (y, height, width) = (strip.y, strip.height, strip.width);
            // Process the *previous* strip before handing out the next buffer
            self.process_pending();

            self.pending_strip = Some((y, height, width));
            let bpp = descriptor.layout().bytes_per_pixel();
            let stride = width as usize * bpp;
            let needed = height as usize * stride;
            self.strip_buf.resize(needed, 0);
            Ok(PixelViewMut::new(
                &mut self.strip_buf,
                width,
                height,
                stride,
                descriptor.clone(),
            )
            .expect("valid slice"))
        }

        fn finish(&mut self) -> Result<(), SinkError> {
            // Process the last strip
            self.process_pending();
            Ok(())
        }
    }
    let mut sink = ProcessingSink {
        strip_buf: Vec::new(),
        row_sums: Vec::new(),
        pending_strip: None,
    };

    let dec_config = PnmDecoderConfig::new();
    dec_config
        .job()
        .push_decoder(Cow::Borrowed(encoded.data()), &mut sink, &[])
        .expect("push_decoder");

    // finish() was called by push_decoder — no manual cleanup needed
    assert_eq!(sink.row_sums.len(), 2, "should have processed 2 rows");

    // Row 0: R values are 255, 0, 0, 255 → sum = 510
    assert_eq!(sink.row_sums[0], 510);
    // Row 1: R values are 0, 255, 0, 255 → sum = 510
    assert_eq!(sink.row_sums[1], 510);
}

fn borrow_rows<'a>(
    parts: &'a mut PixelBufParts,
    y: u32,
    height: u32,
    spec: &PixelFormat,
) -> Result<PixelViewMut<'a>, SinkError> {
    let offset = parts.byte_offset + y as usize * parts.stride_bytes;
    Ok(PixelViewMut::new(
        &mut parts.storage.as_bytes_mut()[offset..],
        parts.width,
        height,
        parts.stride_bytes,
        spec.clone(),
    )?)
}

fn pixels_from_parts(parts: &PixelBufParts) -> PixelView<'_> {
    PixelView::new(
        &parts.storage.as_bytes()[parts.byte_offset..],
        parts.width,
        parts.height,
        parts.stride_bytes,
        parts.format.clone(),
    )
    .unwrap()
}

/// Use case: completion-aware sink with begin/finish lifecycle.
///
/// The sink allocates in begin() and finalizes in finish(). The codec
/// calls the full lifecycle: begin → provide_next_buffer × N → finish.
#[test]
fn sink_completion_aware() {
    let pixels = test_gray8_pixels(); // 3x2 Gray8
    let config = PnmEncoderConfig::new();
    let encoded = config
        .job()
        .encoder()
        .unwrap()
        .encode(pixels.as_view())
        .unwrap();

    struct AccumulatingSink {
        output: Option<PixelBufParts>,
        rows_received: u32,
        finished: bool,
    }

    impl DecodeRowSink for AccumulatingSink {
        fn begin(
            &mut self,
            width: u32,
            height: u32,
            descriptor: PixelFormat,
        ) -> Result<(), SinkError> {
            // Pre-allocate with known total dimensions from begin()
            self.output = Some(PixelBuf::new(width, height, descriptor)?.into_parts());
            Ok(())
        }

        fn provide_next_buffer(
            &mut self,
            strip: zencodec::decode::RowStrip,
            descriptor: &PixelFormat,
        ) -> Result<PixelViewMut<'_>, SinkError> {
            let (y, height, width) = (strip.y, strip.height, strip.width);
            let output = self.output.as_mut().ok_or("begin() not called")?;
            if descriptor != &output.format {
                return Err("format mismatch".into());
            }
            if width != output.width {
                return Err("width mismatch".into());
            }
            self.rows_received = y + height;
            borrow_rows(output, y, height, descriptor)
        }

        fn finish(&mut self) -> Result<(), SinkError> {
            self.finished = true;
            Ok(())
        }
    }

    let mut sink = AccumulatingSink {
        output: None,
        rows_received: 0,
        finished: false,
    };

    let dec_config = PnmDecoderConfig::new();
    dec_config
        .job()
        .push_decoder(Cow::Borrowed(encoded.data()), &mut sink, &[])
        .expect("push_decoder");

    // push_decoder called begin(), provide_next_buffer(), finish()
    assert!(sink.finished, "finish() should have been called");
    assert_eq!(sink.rows_received, 2);

    // Verify the accumulated output matches original
    let output = sink.output.expect("begin() should have allocated");
    let orig = pixels.as_view();
    let result = pixels_from_parts(&output);
    for y in 0..orig.height() {
        assert_eq!(orig.row(y), result.row(y), "row {y} mismatch");
    }
}

/// Use case: SIMD-aligned decode_into with stride padding.
///
/// A real imaging pipeline often needs SIMD-aligned rows. The sink
/// can provide buffers with padded stride, and the codec writes only
/// the pixel data portion via row_mut(). Padding bytes are untouched.
#[test]
fn sink_simd_aligned_decode_into() {
    let pixels = test_rgb8_pixels(); // 4x2 RGB8
    let config = PnmEncoderConfig::new();
    let encoded = config
        .job()
        .encoder()
        .unwrap()
        .encode(pixels.as_view())
        .unwrap();

    struct AlignedDecodeIntoSink {
        buf: Vec<u8>,
        width: u32,
        height: u32,
        stride: usize,
        desc: PixelFormat,
    }

    impl AlignedDecodeIntoSink {
        fn new(width: u32, height: u32, desc: PixelFormat) -> Self {
            let bpp = desc.layout().bytes_per_pixel();
            let row_bytes = width as usize * bpp;
            // Align to next multiple of 64 that is also a multiple of bpp
            // (PixelViewMut requires stride to be pixel-aligned)
            let align = lcm(64, bpp);
            let stride = row_bytes.div_ceil(align) * align;
            let total = if height > 0 {
                (height as usize - 1) * stride + row_bytes
            } else {
                0
            };
            Self {
                buf: vec![0xAA; total], // fill with sentinel
                width,
                height,
                stride,
                desc,
            }
        }
    }

    impl DecodeRowSink for AlignedDecodeIntoSink {
        fn provide_next_buffer(
            &mut self,
            strip: zencodec::decode::RowStrip,
            descriptor: &PixelFormat,
        ) -> Result<PixelViewMut<'_>, SinkError> {
            let (y, height, width) = (strip.y, strip.height, strip.width);
            if descriptor != &self.desc || width != self.width {
                return Err("format/width mismatch".into());
            }
            if y + height > self.height {
                return Err("out of bounds".into());
            }

            let bpp = descriptor.layout().bytes_per_pixel();
            let row_bytes = width as usize * bpp;
            let start = y as usize * self.stride;
            let end = start + (height as usize - 1) * self.stride + row_bytes;

            Ok(PixelViewMut::new(
                &mut self.buf[start..end],
                width,
                height,
                self.stride,
                descriptor.clone(),
            )
            .expect("valid"))
        }
    }

    let dec_config = PnmDecoderConfig::new();
    let job = dec_config.job();
    let out_info = job.output_info(encoded.data()).unwrap();

    let mut sink =
        AlignedDecodeIntoSink::new(out_info.width, out_info.height, out_info.native_format);
    let dec_config2 = PnmDecoderConfig::new();
    dec_config2
        .job()
        .push_decoder(Cow::Borrowed(encoded.data()), &mut sink, &[])
        .expect("push_decoder");

    // Verify stride is 64-byte aligned AND pixel-aligned
    // For RGB8 (bpp=3), lcm(64,3)=192
    assert_eq!(sink.stride % 64, 0, "stride should be 64-byte aligned");
    assert_eq!(
        sink.stride % 3,
        0,
        "stride should be pixel-aligned for RGB8"
    );
    assert_eq!(sink.stride, 192);
    // Verify row bytes are 12 (4 pixels × 3 bytes)
    let row_bytes = 4 * 3;
    assert_eq!(row_bytes, 12);

    // Verify pixel data matches, reading with stride
    let orig = pixels.as_view();
    for y in 0..2u32 {
        let start = y as usize * sink.stride;
        let orig_row = orig.row(y);
        assert_eq!(
            &sink.buf[start..start + row_bytes],
            orig_row,
            "row {y} pixel data mismatch"
        );
    }
}

/// Use case: dyn dispatch with push_decoder.
///
/// The sink is used through &mut dyn DecodeRowSink, and the decoder
/// is created through the dyn dispatch path. This validates that
/// the sink works correctly across type erasure boundaries.
#[test]
fn sink_through_dyn_dispatch() {
    let pixels = test_rgb8_pixels();
    let config = PnmEncoderConfig::new();
    let encoded = config
        .job()
        .encoder()
        .unwrap()
        .encode(pixels.as_view())
        .unwrap();

    struct CollectSink {
        buf: Vec<u8>,
        desc: Option<PixelFormat>,
        dimensions: Option<(u32, u32)>,
    }

    impl DecodeRowSink for CollectSink {
        fn provide_next_buffer(
            &mut self,
            strip: zencodec::decode::RowStrip,
            descriptor: &PixelFormat,
        ) -> Result<PixelViewMut<'_>, SinkError> {
            let (y, height, width) = (strip.y, strip.height, strip.width);
            // Record what the codec told us (first call)
            if self.desc.is_none() {
                self.desc = Some(descriptor.clone());
            }
            // Track total dimensions
            self.dimensions = Some((width, y + height));

            let bpp = descriptor.layout().bytes_per_pixel();
            let stride = width as usize * bpp;
            let needed = height as usize * stride;
            self.buf.resize(needed, 0);
            Ok(
                PixelViewMut::new(&mut self.buf, width, height, stride, descriptor.clone())
                    .expect("valid"),
            )
        }
    }

    let mut sink = CollectSink {
        buf: Vec::new(),
        desc: None,
        dimensions: None,
    };

    // Use the concrete push_decoder path (since DynDecodeJob doesn't
    // have push_decoder yet — that's another gap to note)
    let dec_config = PnmDecoderConfig::new();
    dec_config
        .job()
        .push_decoder(
            Cow::Borrowed(encoded.data()),
            &mut sink as &mut dyn DecodeRowSink,
            &[],
        )
        .expect("push_decoder");

    assert_eq!(sink.desc, Some(PixelFormat::RGB8_SRGB));
    assert_eq!(sink.dimensions, Some((4, 2)));
}

/// Use case: sink that allocates in begin().
///
/// When the caller doesn't know the output format upfront (e.g., the
/// codec might produce RGB8 or Gray8 depending on the input), the
/// sink can allocate in begin() when it learns the format AND total
/// dimensions. Previously this required the caller to probe separately.
#[test]
fn sink_deferred_allocation() {
    let pixels = test_gray8_pixels(); // Gray8 — sink doesn't know this in advance
    let config = PnmEncoderConfig::new();
    let encoded = config
        .job()
        .encoder()
        .unwrap()
        .encode(pixels.as_view())
        .unwrap();

    struct DeferredSink {
        buf: Option<PixelBufParts>,
    }

    impl DecodeRowSink for DeferredSink {
        fn begin(
            &mut self,
            width: u32,
            height: u32,
            descriptor: PixelFormat,
        ) -> Result<(), SinkError> {
            // Allocate with known total dimensions — no guessing needed
            self.buf = Some(PixelBuf::new(width, height, descriptor)?.into_parts());
            Ok(())
        }

        fn provide_next_buffer(
            &mut self,
            strip: zencodec::decode::RowStrip,
            descriptor: &PixelFormat,
        ) -> Result<PixelViewMut<'_>, SinkError> {
            let buf = self.buf.as_mut().ok_or("begin() not called")?;
            borrow_rows(buf, strip.y, strip.height, descriptor)
        }
    }

    let mut sink = DeferredSink { buf: None };

    let dec_config = PnmDecoderConfig::new();
    dec_config
        .job()
        .push_decoder(Cow::Borrowed(encoded.data()), &mut sink, &[])
        .expect("push_decoder");

    let buf = sink.buf.expect("begin() should have allocated");
    assert_eq!(buf.width, 3);
    assert_eq!(buf.height, 2);
    assert_eq!(buf.format, PixelFormat::GRAY8_SRGB);

    // Verify data
    let orig = pixels.as_view();
    let result = pixels_from_parts(&buf);
    for y in 0..orig.height() {
        assert_eq!(orig.row(y), result.row(y), "row {y} mismatch");
    }
}

/// Use case: multi-strip streaming sink.
///
/// Simulates what a real streaming codec (like JPEG with MCU strips)
/// would do: multiple provide_next_buffer() calls, each for a subset of rows.
/// Tests that the sink correctly handles incremental strips being
/// written into a pre-allocated buffer.
#[test]
fn sink_multi_strip_simulation() {
    // Create a larger test image to exercise multi-strip
    let width = 8u32;
    let height = 24u32;
    let desc = PixelFormat::RGB8_SRGB;
    let bpp = desc.layout().bytes_per_pixel();
    let mut data = vec![0u8; width as usize * height as usize * bpp];
    // Fill with row-dependent pattern
    for y in 0..height {
        for x in 0..width {
            let idx = (y as usize * width as usize + x as usize) * bpp;
            data[idx] = y as u8; // R = row index
            data[idx + 1] = x as u8; // G = col index
            data[idx + 2] = 128; // B = constant
        }
    }
    let source = PixelBuf::from_bytes(data, width, height, desc.clone()).unwrap();

    struct MultiStripSink {
        output: PixelBufParts,
        strips_received: Vec<(u32, u32)>, // (y, height) of each strip
    }

    impl DecodeRowSink for MultiStripSink {
        fn provide_next_buffer(
            &mut self,
            strip: zencodec::decode::RowStrip,
            descriptor: &PixelFormat,
        ) -> Result<PixelViewMut<'_>, SinkError> {
            let (y, height, width) = (strip.y, strip.height, strip.width);
            if width != self.output.width || descriptor != &self.output.format {
                return Err("mismatch".into());
            }
            self.strips_received.push((y, height));
            borrow_rows(&mut self.output, y, height, descriptor)
        }
    }

    let mut sink = MultiStripSink {
        output: PixelBuf::new(width, height, desc.clone())
            .unwrap()
            .into_parts(),
        strips_received: Vec::new(),
    };

    // Simulate a codec pushing 8-row strips (like JPEG MCU height)
    let strip_height = 8u32;
    let src = source.as_view();
    for strip_y in (0..height).step_by(strip_height as usize) {
        let h = strip_height.min(height - strip_y);
        let mut dst = sink
            .provide_next_buffer(zencodec::decode::RowStrip::new(strip_y, width, h), &desc)
            .unwrap();
        for row in 0..h {
            dst.row_mut(row).copy_from_slice(src.row(strip_y + row));
        }
    }

    assert_eq!(sink.strips_received.len(), 3);
    assert_eq!(sink.strips_received[0], (0, 8));
    assert_eq!(sink.strips_received[1], (8, 8));
    assert_eq!(sink.strips_received[2], (16, 8));

    // Verify all data
    let result = pixels_from_parts(&sink.output);
    for y in 0..height {
        assert_eq!(src.row(y), result.row(y), "row {y} mismatch");
    }
}

/// Use case: early abort from sink.
///
/// The sink processes rows and decides to abort partway through
/// (e.g., a cancelled request, or the sink detects the image
/// isn't what it expected). The codec should stop and propagate.
#[test]
fn sink_early_abort() {
    // Build a test image
    let width = 4u32;
    let height = 16u32;
    let desc = PixelFormat::RGB8_SRGB;
    let data = vec![128u8; width as usize * height as usize * 3];
    let source = PixelBuf::from_bytes(data, width, height, desc.clone()).unwrap();

    struct AbortAfterNSink {
        buf: Vec<u8>,
        strips_before_abort: u32,
        strips_seen: u32,
    }

    impl DecodeRowSink for AbortAfterNSink {
        fn provide_next_buffer(
            &mut self,
            strip: zencodec::decode::RowStrip,
            descriptor: &PixelFormat,
        ) -> Result<PixelViewMut<'_>, SinkError> {
            let (height, width) = (strip.height, strip.width);
            self.strips_seen += 1;
            if self.strips_seen > self.strips_before_abort {
                return Err("abort: seen enough".into());
            }
            let bpp = descriptor.layout().bytes_per_pixel();
            let stride = width as usize * bpp;
            let needed = height as usize * stride;
            self.buf.resize(needed, 0);
            Ok(
                PixelViewMut::new(&mut self.buf, width, height, stride, descriptor.clone())
                    .expect("valid"),
            )
        }
    }

    let mut sink = AbortAfterNSink {
        buf: Vec::new(),
        strips_before_abort: 1,
        strips_seen: 0,
    };

    // Simulate codec pushing strips — should abort on second provide_next_buffer()
    let strip_h = 8u32;
    let src = source.as_view();
    let mut aborted = false;
    for strip_y in (0..height).step_by(strip_h as usize) {
        let h = strip_h.min(height - strip_y);
        match sink.provide_next_buffer(zencodec::decode::RowStrip::new(strip_y, width, h), &desc) {
            Ok(mut dst) => {
                for row in 0..h {
                    dst.row_mut(row).copy_from_slice(src.row(strip_y + row));
                }
            }
            Err(_) => {
                aborted = true;
                break;
            }
        }
    }

    assert!(aborted, "sink should have aborted");
    assert_eq!(sink.strips_seen, 2); // first succeeds, second aborts
}

#[test]
fn codec_set_with_intersect_stop_and_decode_into() {
    use zencodec::advanced::RegistrationId;
    use zencodec::decode::DecodePolicy;
    use zencodec::operation::OperationError;
    use zencodec::{CodecSet, CodecSetError, MergeConflict, OutputRequest, ThreadingPolicy};
    use zenpixels::SampleLayout;

    // 1. ResourceLimits::intersect tightens every field and never loosens.
    let a = ResourceLimits::none()
        .with_max_pixels(1_000_000)
        .with_max_width(4096)
        .with_max_memory(64 * 1024 * 1024)
        .with_threading(ThreadingPolicy::Parallel);
    let b = ResourceLimits::none()
        .with_max_pixels(500_000)
        .with_max_height(2048)
        .with_max_memory(128 * 1024 * 1024)
        .with_threading(ThreadingPolicy::Sequential);
    let tightened = a.intersect(b);
    assert_eq!(tightened.max_pixels, Some(500_000));
    assert_eq!(tightened.max_width, Some(4096));
    assert_eq!(tightened.max_height, Some(2048));
    assert_eq!(tightened.max_memory_bytes, Some(64 * 1024 * 1024));
    assert_eq!(tightened.threading, ThreadingPolicy::Sequential);
    assert_eq!(tightened, b.intersect(a));

    // 2. CodecSet::with merges decoders/encoders/roles and intersects limits.
    let dec_set = CodecSet::new()
        .with_named_decoder(
            RegistrationId::new("org.imazen.pnm.dec").unwrap(),
            "0.1.0",
            PnmDecoderConfig::new(),
        )
        .unwrap()
        .with_limits(ResourceLimits::for_untrusted_input());
    let enc_set = CodecSet::new()
        .with_named_encoder(
            RegistrationId::new("org.imazen.pnm.enc").unwrap(),
            "0.1.0",
            PnmEncoderConfig::new(),
        )
        .unwrap()
        .with_limits(ResourceLimits::none().with_max_width(512));

    let codecs = CodecSet::new()
        .try_with(dec_set.clone())
        .unwrap()
        .try_with(enc_set)
        .unwrap();
    assert!(codecs.can_decode(ImageFormat::Pnm));
    assert!(codecs.can_encode(ImageFormat::Pnm));
    assert_eq!(codecs.limits().unwrap().max_width, Some(512));
    assert_eq!(
        codecs.limits().unwrap().max_pixels,
        ResourceLimits::for_untrusted_input().max_pixels
    );

    // 2b. AllocPreference lattice: Fallible > CodecDefault > Infallible (all 9 pairs).
    use zencodec::resources::AllocPreference;
    for (a, b, want) in [
        (
            AllocPreference::Fallible,
            AllocPreference::Fallible,
            AllocPreference::Fallible,
        ),
        (
            AllocPreference::Fallible,
            AllocPreference::CodecDefault,
            AllocPreference::Fallible,
        ),
        (
            AllocPreference::Fallible,
            AllocPreference::Infallible,
            AllocPreference::Fallible,
        ),
        (
            AllocPreference::CodecDefault,
            AllocPreference::Fallible,
            AllocPreference::Fallible,
        ),
        (
            AllocPreference::CodecDefault,
            AllocPreference::CodecDefault,
            AllocPreference::CodecDefault,
        ),
        (
            AllocPreference::CodecDefault,
            AllocPreference::Infallible,
            AllocPreference::CodecDefault,
        ),
        (
            AllocPreference::Infallible,
            AllocPreference::Fallible,
            AllocPreference::Fallible,
        ),
        (
            AllocPreference::Infallible,
            AllocPreference::CodecDefault,
            AllocPreference::CodecDefault,
        ),
        (
            AllocPreference::Infallible,
            AllocPreference::Infallible,
            AllocPreference::Infallible,
        ),
    ] {
        let mut la = ResourceLimits::none();
        la.prefer_fallible_allocations = a;
        let mut lb = ResourceLimits::none();
        lb.prefer_fallible_allocations = b;
        assert_eq!(
            la.intersect(lb).prefer_fallible_allocations,
            want,
            "{a:?} ∩ {b:?}"
        );
    }

    // 3. Shared identical registrations deduplicate; mismatched revisions or one-sided policies conflict.
    let deduped = codecs
        .clone()
        .try_with(dec_set)
        .expect("identical bundle deduplicates");
    assert_eq!(deduped.decoders_for(ImageFormat::Pnm).count(), 1);

    let conflicting_rev = CodecSet::new()
        .with_named_decoder(
            RegistrationId::new("org.imazen.pnm.dec").unwrap(),
            "0.2.0",
            PnmDecoderConfig::new(),
        )
        .unwrap();
    let dup = codecs.clone().try_with(conflicting_rev);
    assert!(matches!(
        dup,
        Err(CodecSetError::MergeConflict(
            MergeConflict::DuplicateRegistration(ref id)
        )) if id.as_str() == "org.imazen.pnm.dec"
    ));

    // One-sided DecodePolicy conflicts when the other set registers decoders,
    // but merges cleanly when the other side has no decoders.
    let dec_with_pol = CodecSet::new()
        .with_decoder(PnmDecoderConfig::new())
        .with_decode_policy(DecodePolicy::untrusted_minimal());
    let dec_no_pol = CodecSet::new().with_decoder(PnmDecoderConfig::new());
    assert!(matches!(
        dec_with_pol.clone().try_with(dec_no_pol),
        Err(CodecSetError::MergeConflict(
            MergeConflict::ConflictingDecodePolicy
        ))
    ));
    let enc_only = CodecSet::new().with_encoder(PnmEncoderConfig::new());
    assert!(dec_with_pol.try_with(enc_only).is_ok());

    let pol_a = CodecSet::new().with_decode_policy(DecodePolicy::untrusted_minimal());
    let pol_b = CodecSet::new().with_decode_policy(DecodePolicy::permissive());
    assert!(matches!(
        pol_a.try_with(pol_b),
        Err(CodecSetError::MergeConflict(
            MergeConflict::ConflictingDecodePolicy
        ))
    ));

    let stop_a = CodecSet::new().with_stop(almost_enough::Stopper::new());
    let stop_b = CodecSet::new().with_stop(almost_enough::Stopper::new());
    assert!(matches!(
        stop_a.try_with(stop_b),
        Err(CodecSetError::MergeConflict(
            MergeConflict::ConflictingCancellation
        ))
    ));

    // 4. CodecSet::decode_with_output & decode_into roundtrip + mismatch errors.
    let orig = test_rgb8_pixels();
    let encoded = codecs
        .encode(ImageFormat::Pnm, orig.as_view())
        .expect("encode pnm");

    let decoded_native = codecs
        .decode_with_output(encoded.data(), OutputRequest::Native)
        .expect("decode native");
    assert_eq!(decoded_native.pixels().format(), &PixelFormat::RGB8_SRGB);

    let decoded_layouts = codecs
        .decode_with_output(
            encoded.data(),
            OutputRequest::layouts(&[SampleLayout::RGB8, SampleLayout::BGRA8]),
        )
        .expect("decode layouts");
    assert_eq!(decoded_layouts.pixels().format(), &PixelFormat::RGB8_SRGB);

    let predicted = codecs
        .output_info(encoded.data())
        .expect("CodecSet::output_info");
    assert_eq!((predicted.width, predicted.height), (4, 2));
    assert_eq!(predicted.native_format, PixelFormat::RGB8_SRGB);

    let mut dst_buf =
        PixelBuf::new(predicted.width, predicted.height, predicted.native_format).unwrap();
    let into_out = codecs
        .decode_into(encoded.data(), dst_buf.as_view_mut())
        .expect("decode_into exact");
    assert_eq!((into_out.info.width, into_out.info.height), (4, 2));
    assert_eq!((into_out.output.width, into_out.output.height), (4, 2));
    for y in 0..2 {
        assert_eq!(dst_buf.row(y), orig.row(y));
    }

    // Conflicting OutputRequest on DecodeOptions::decode_into -> OutputRequestConflict.
    use zencodec::operation::DecodeOptions;
    let conflict_err = DecodeOptions::new()
        .with_output(OutputRequest::layouts(&[SampleLayout::BGRA8]))
        .decode_into(&codecs, encoded.data(), dst_buf.as_view_mut())
        .unwrap_err();
    assert!(matches!(
        conflict_err.error(),
        OperationError::OutputRequestConflict
    ));

    // Wrong dimensions -> OperationError::OutputDimensions.
    let mut bad_dim = PixelBuf::new(3, 2, PixelFormat::RGB8_SRGB).unwrap();
    let dim_err = codecs
        .decode_into(encoded.data(), bad_dim.as_view_mut())
        .unwrap_err();
    assert!(matches!(
        dim_err.error(),
        OperationError::OutputDimensions {
            expected: (3, 2),
            actual: (4, 2),
        }
    ));

    // Wrong required format -> OperationError::OutputPixelFormat.
    let mut bad_fmt = PixelBuf::new(4, 2, PixelFormat::RGBA16_SRGB).unwrap();
    let fmt_err = codecs
        .decode_into(encoded.data(), bad_fmt.as_view_mut())
        .unwrap_err();
    assert!(matches!(
        fmt_err.error(),
        OperationError::OutputPixelFormat { .. }
    ));

    // 5. CodecSet::with_stop cancels immediately when triggered.
    let stopper = almost_enough::Stopper::new();
    stopper.cancel();
    let cancelled = codecs.clone().with_stop(stopper);
    let stop_err = cancelled
        .decode_with_output(encoded.data(), OutputRequest::Native)
        .unwrap_err();
    assert!(matches!(stop_err.error(), OperationError::Stopped(_)));

    // 6. Decision 1 end-to-end: decoder emitting Opaque (without all_opaque claim,
    //    dirty byte 3) satisfies Require(BGRA8_SRGB Straight) and decode_into(BGRA8_SRGB)
    //    by filling alpha = 255 in place and relabeling to Straight.
    use pnm::PnmError;
    use whereat::ErrorAtExt;
    use zencodec::ImageInfo;
    use zencodec::advanced::Unsupported;
    use zencodec::decode::{DecodeOutput, DecodeRowSink, OutputInfo};

    #[derive(Clone)]
    struct OpaqueBgraDec;
    struct OpaqueBgraJob;
    struct OpaqueBgraRunner;

    impl DecoderConfig for OpaqueBgraDec {
        type Error = whereat::At<PnmError>;
        type Job<'a> = OpaqueBgraJob;
        fn formats() -> &'static [ImageFormat] {
            &[ImageFormat::Pnm]
        }
        fn supported_pixel_formats() -> &'static [PixelFormat] {
            static FMT: &[PixelFormat] = &[PixelFormat::BGRA8_SRGB];
            FMT
        }
        fn job<'a>(self) -> Self::Job<'a> {
            OpaqueBgraJob
        }
    }
    impl<'a> DecodeJob<'a> for OpaqueBgraJob {
        type Error = whereat::At<PnmError>;
        type Dec = OpaqueBgraRunner;
        type StreamDec = Unsupported<whereat::At<PnmError>>;
        type AnimationFrameDec = Unsupported<whereat::At<PnmError>>;
        fn with_pulse(self, _: zencodec::SharedPulse) -> Self {
            self
        }
        fn with_limits(self, _: ResourceLimits) -> Self {
            self
        }
        fn probe(&self, _: &[u8]) -> Result<ImageInfo, whereat::At<PnmError>> {
            Ok(ImageInfo::new(2, 1, ImageFormat::Pnm).with_alpha(false))
        }
        fn output_info(&self, _: &[u8]) -> Result<OutputInfo, whereat::At<PnmError>> {
            let opaque_bgra = PixelFormat::new(
                SampleLayout::BGRA8,
                zenpixels::ColorSpace::SRGB.with_alpha(zenpixels::AlphaMode::Opaque),
            )
            .unwrap();
            Ok(OutputInfo::full_decode(2, 1, opaque_bgra))
        }
        fn wrap_sink_error(err: zencodec::decode::SinkError) -> whereat::At<PnmError> {
            PnmError::InvalidData(err.to_string()).start_at()
        }
        fn decoder(
            self,
            _: Cow<'a, [u8]>,
            _: &[PixelFormat],
        ) -> Result<OpaqueBgraRunner, whereat::At<PnmError>> {
            Ok(OpaqueBgraRunner)
        }
        fn push_decoder(
            self,
            _: Cow<'a, [u8]>,
            sink: &mut dyn DecodeRowSink,
            _: &[PixelFormat],
        ) -> Result<OutputInfo, whereat::At<PnmError>> {
            let opaque_bgra = PixelFormat::new(
                SampleLayout::BGRA8,
                zenpixels::ColorSpace::SRGB.with_alpha(zenpixels::AlphaMode::Opaque),
            )
            .unwrap();
            sink.begin(2, 1, opaque_bgra.clone())
                .map_err(|e| PnmError::InvalidData(e.to_string()).start_at())?;
            let mut view = sink
                .provide_next_buffer(zencodec::decode::RowStrip::new(0, 2, 1), &opaque_bgra)
                .map_err(|e| PnmError::InvalidData(e.to_string()).start_at())?;
            // Deliberately write dirty alpha bytes (42, 77) without all_opaque claim!
            view.row_mut(0)
                .copy_from_slice(&[30, 20, 10, 42, 60, 50, 40, 77]);
            sink.finish()
                .map_err(|e| PnmError::InvalidData(e.to_string()).start_at())?;
            Ok(OutputInfo::full_decode(2, 1, opaque_bgra))
        }
        fn streaming_decoder(
            self,
            _: Cow<'a, [u8]>,
            _: &[PixelFormat],
        ) -> Result<Unsupported<whereat::At<PnmError>>, whereat::At<PnmError>> {
            Err(PnmError::from(UnsupportedOperation::RowLevelDecode).start_at())
        }
        fn animation_frame_decoder(
            self,
            _: Cow<'a, [u8]>,
            _: &[PixelFormat],
        ) -> Result<Unsupported<whereat::At<PnmError>>, whereat::At<PnmError>> {
            Err(PnmError::from(UnsupportedOperation::AnimationDecode).start_at())
        }
    }
    impl Decode for OpaqueBgraRunner {
        type Error = whereat::At<PnmError>;
        fn decode(self) -> Result<DecodeOutput, whereat::At<PnmError>> {
            let opaque_bgra = PixelFormat::new(
                SampleLayout::BGRA8,
                zenpixels::ColorSpace::SRGB.with_alpha(zenpixels::AlphaMode::Opaque),
            )
            .unwrap();
            let buf = PixelBuf::from_bytes(vec![30, 20, 10, 42, 60, 50, 40, 77], 2, 1, opaque_bgra)
                .unwrap();
            Ok(DecodeOutput::new(
                buf,
                ImageInfo::new(2, 1, ImageFormat::Pnm),
            ))
        }
    }

    let opaque_set = CodecSet::new().with_decoder(OpaqueBgraDec);
    let req_out = DecodeOptions::new()
        .with_format(ImageFormat::Pnm)
        .with_output(OutputRequest::require(PixelFormat::BGRA8_SRGB))
        .decode(&opaque_set, b"P6\n")
        .expect("Opaque satisfies Require(BGRA8_SRGB)");
    assert_eq!(req_out.pixels().format(), &PixelFormat::BGRA8_SRGB);
    assert_eq!(req_out.pixels().row(0), &[30, 20, 10, 255, 60, 50, 40, 255]);

    let mut into_bgra = PixelBuf::new(2, 1, PixelFormat::BGRA8_SRGB).unwrap();
    let into_meta = DecodeOptions::new()
        .with_format(ImageFormat::Pnm)
        .decode_into(&opaque_set, b"P6\n", into_bgra.as_view_mut())
        .expect("Opaque satisfies decode_into(BGRA8_SRGB)");
    assert!(into_meta.metadata.claims.all_opaque);
    assert_eq!(into_bgra.row(0), &[30, 20, 10, 255, 60, 50, 40, 255]);
}
