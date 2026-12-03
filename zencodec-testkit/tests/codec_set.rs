//! Behavior tests for `zencodec::CodecSet`, driven by the reference codec.
//!
//! The reference codec registers under `ImageFormat::Pnm` but uses its own
//! `ZCR1` wire format, so magic-byte *detection* tests either use real PNM
//! magic (detection only — the bytes aren't decodable) or
//! `ReferenceZcrDecoderConfig` (from the testkit), which registers the decoder
//! under a format whose `detect` matches the actual wire format — exercising
//! the full detect → decode path end to end.

use std::sync::LazyLock;

use zencodec::decode::DecodePolicy;
use zencodec::encode::EncodePolicy;
use zencodec::estimate::{ComputeEnvironment, ImageCharacteristics};
use zencodec::prelude::*;
use zencodec::{
    CodecSet, CodecSetError, ColorEmitPolicy, ImageFormat, Metadata, MetadataPolicy,
    ResourceLimits, TranscodeBarrier, UnsupportedOperation,
};
use zencodec_testkit::reference::RefEncodeJob;
use zencodec_testkit::{
    RefError, ReferenceDecoderConfig, ReferenceEncoderConfig, ReferenceZcrDecoderConfig, ZCR_FORMAT,
};
use zenpixels::{PixelFormat, PixelView};

// ===========================================================================
// Helpers
// ===========================================================================

fn rgb_pixels(bytes: &[u8], width: u32, height: u32) -> PixelView<'_> {
    PixelView::new(
        bytes,
        width,
        height,
        width as usize * 3,
        &zenpixels::formats::RGB8_SRGB,
    )
    .expect("valid pixel slice")
}

const W: u32 = 2;
const H: u32 = 2;
const PIXELS: [u8; 12] = [10, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120];

fn reference_set() -> CodecSet {
    CodecSet::new()
        .with_decoder(ReferenceDecoderConfig)
        .with_encoder(ReferenceEncoderConfig::new())
}

// ===========================================================================
// Tests
// ===========================================================================

#[test]
fn encode_then_decode_as_roundtrips_pixels() {
    let set = reference_set();

    let encoded = set
        .encode(ImageFormat::Pnm, rgb_pixels(&PIXELS, W, H))
        .expect("encode");
    assert_eq!(encoded.format(), ImageFormat::Pnm);

    let decoded = set
        .decode_with_format(ImageFormat::Pnm, encoded.data(), &[])
        .expect("decode_as");
    assert_eq!(decoded.width(), W);
    assert_eq!(decoded.height(), H);
    let out = decoded.pixels();
    let mut round = Vec::new();
    for y in 0..out.height() {
        round.extend_from_slice(out.row(y));
    }
    assert_eq!(round, PIXELS);
}

#[test]
fn job_level_encode_matches_the_two_step_form() {
    // The provided `EncodeJob::encode` / `DynEncodeJob::encode` one-shots must
    // equal configuring the job then taking the encoder by hand — they are the
    // common tail, folded into one call.

    // Typed job: `.job().encode()` == `.job().encoder()?.encode()`.
    let direct = ReferenceEncoderConfig::new()
        .job()
        .encode(rgb_pixels(&PIXELS, W, H))
        .expect("typed job encode");
    let two_step = ReferenceEncoderConfig::new()
        .job()
        .encoder()
        .expect("encoder")
        .encode(rgb_pixels(&PIXELS, W, H))
        .expect("encode");
    assert_eq!(direct.data(), two_step.data());

    // Dyn job (what CodecSet hands back): `.encode()` == `.into_encoder()?.encode()`.
    let set = reference_set();
    let dyn_direct = set
        .encode_job(ImageFormat::Pnm)
        .expect("job")
        .encode(rgb_pixels(&PIXELS, W, H))
        .expect("dyn job encode");
    let dyn_two_step = set
        .encode_job(ImageFormat::Pnm)
        .expect("job")
        .into_encoder()
        .expect("into_encoder")
        .encode(rgb_pixels(&PIXELS, W, H))
        .expect("encode");
    assert_eq!(dyn_direct.data(), dyn_two_step.data());
}

#[test]
fn detect_consults_only_registered_formats() {
    let set = reference_set();

    // Real PNM magic → detected (reference registers under Pnm).
    assert_eq!(set.detect(b"P6\n2 2\n255\n"), Some(ImageFormat::Pnm));
    // JPEG magic is recognizable in general, but no JPEG decoder is registered.
    assert_eq!(set.detect(&[0xFF, 0xD8, 0xFF, 0xE0]), None);

    assert!(set.can_decode(ImageFormat::Pnm));
    assert!(set.can_encode(ImageFormat::Pnm));
    assert!(!set.can_decode(ImageFormat::Jpeg));
    assert!(set.decoder_for(ImageFormat::Pnm).is_some());
    assert!(set.encoder_for(ImageFormat::Pnm).is_some());
}

#[test]
fn custom_format_detect_and_decode_end_to_end() {
    // Encoder emits ZCR1 bytes; the Zcr wrapper's custom format detects them.
    let set = CodecSet::new()
        .with_decoder(ReferenceZcrDecoderConfig)
        .with_encoder(ReferenceEncoderConfig::new());

    let encoded = set
        .encode(ImageFormat::Pnm, rgb_pixels(&PIXELS, W, H))
        .expect("encode");

    let detected = set.detect(encoded.data()).expect("detected");
    assert_eq!(detected, ImageFormat::Custom(&ZCR_FORMAT));

    // Full detect → decode path, no format named by the caller.
    let decoded = set.decode(encoded.data()).expect("decode");
    assert_eq!((decoded.width(), decoded.height()), (W, H));

    // probe() goes through the same detection.
    let info = set.probe(encoded.data()).expect("probe");
    assert_eq!((info.width, info.height), (W, H));
}

#[test]
fn shared_static_set_decodes_from_many_threads() {
    static CODECS: LazyLock<CodecSet> = LazyLock::new(|| {
        CodecSet::new()
            .with_decoder(ReferenceZcrDecoderConfig)
            .with_encoder(ReferenceEncoderConfig::new())
            .with_limits(ResourceLimits::default())
    });

    let encoded = CODECS
        .encode(ImageFormat::Pnm, rgb_pixels(&PIXELS, W, H))
        .expect("encode");
    let data = encoded.data().to_vec();

    std::thread::scope(|scope| {
        for _ in 0..4 {
            let data = &data;
            scope.spawn(move || {
                let decoded = CODECS.decode(data).expect("decode on worker thread");
                assert_eq!((decoded.width(), decoded.height()), (W, H));
            });
        }
    });
}

#[test]
fn encode_with_fidelity_clones_the_template() {
    use zencodec::encode::Fidelity;

    let set = reference_set();

    // Per-call lossless override; the reference codec records it.
    let out = set
        .encode_with(
            ImageFormat::Pnm,
            Fidelity::Lossless,
            rgb_pixels(&PIXELS, W, H),
        )
        .expect("encode_with");
    let decoded = set
        .decode_with_format(ImageFormat::Pnm, out.data(), &[])
        .expect("decode");
    assert_eq!((decoded.width(), decoded.height()), (W, H));

    // The registered template is untouched — plain encode still works.
    set.encode(ImageFormat::Pnm, rgb_pixels(&PIXELS, W, H))
        .expect("template encode after encode_with");
}

#[test]
fn encode_job_carries_metadata() {
    let set = reference_set();

    let meta = Metadata::none().with_icc(vec![1, 2, 3, 4]);
    let mut job = set.encode_job(ImageFormat::Pnm).expect("encode_job");
    job.try_set_metadata_policy(meta, MetadataPolicy::PreserveExact)
        .expect("metadata policy");
    let encoder = job.into_encoder().expect("encoder");
    let out = encoder.encode(rgb_pixels(&PIXELS, W, H)).expect("encode");

    let decoded = set
        .decode_with_format(ImageFormat::Pnm, out.data(), &[])
        .expect("decode");
    assert_eq!(
        decoded.info().source_color.icc_profile.as_deref(),
        Some(&[1u8, 2, 3, 4][..])
    );
}

#[test]
fn transcode_roundtrips_pixels_and_carries_metadata() {
    use zencodec::encode::Fidelity;

    let set = CodecSet::new()
        .with_decoder(ReferenceZcrDecoderConfig)
        .with_encoder(ReferenceEncoderConfig::new());

    // A source bitstream that carries an ICC profile.
    let mut job = set.encode_job(ImageFormat::Pnm).expect("encode_job");
    job.try_set_metadata_policy(
        Metadata::none().with_icc(vec![9, 8, 7, 6]),
        MetadataPolicy::PreserveExact,
    )
    .expect("metadata policy");
    let source = job
        .encode(rgb_pixels(&PIXELS, W, H))
        .expect("encode source");

    // One call: decode → carry source metadata → re-encode.
    let out = set
        .transcode(
            source.data(),
            ImageFormat::Pnm,
            Fidelity::Lossless,
            MetadataPolicy::PreserveExact,
            ColorEmitPolicy::Verbatim,
        )
        .expect("transcode");

    // Pixels survive the round trip.
    let decoded = set.decode(out.data()).expect("decode transcoded");
    assert_eq!((decoded.width(), decoded.height()), (W, H));
    let mut round = Vec::new();
    let px = decoded.pixels();
    for y in 0..px.height() {
        round.extend_from_slice(px.row(y));
    }
    assert_eq!(round, PIXELS);

    // The ICC rode through under PreserveExact.
    assert_eq!(
        decoded.info().source_color.icc_profile.as_deref(),
        Some(&[9u8, 8, 7, 6][..])
    );
}

#[derive(Clone)]
struct Rgb8OnlyEncoder;

impl EncoderConfig for Rgb8OnlyEncoder {
    type Error = RefError;
    type Job = RefEncodeJob;

    fn format() -> ImageFormat {
        ImageFormat::Pnm
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        static SUPPORTED: &[PixelFormat] = &[PixelFormat::RGB8_SRGB];
        SUPPORTED
    }

    fn job(self) -> Self::Job {
        ReferenceEncoderConfig::new().job()
    }
}

#[test]
fn transcode_refuses_implicit_precision_loss() {
    let samples = [0u8; 24];
    let pixels =
        PixelView::new(&samples, W, H, 12, &zenpixels::formats::RGB16_SRGB).expect("16-bit pixels");
    let source = ReferenceEncoderConfig::new()
        .encode(pixels)
        .expect("encode 16-bit source");
    let set = CodecSet::new()
        .with_decoder(ReferenceZcrDecoderConfig)
        .with_encoder(Rgb8OnlyEncoder);

    assert!(matches!(
        set.transcode(
            source.data(),
            ImageFormat::Pnm,
            zencodec::encode::Fidelity::Lossless,
            MetadataPolicy::Web,
            ColorEmitPolicy::Verbatim,
        ),
        Err(CodecSetError::TranscodeRequiresExplicitHandling(
            TranscodeBarrier::PixelFormat
        ))
    ));
}

#[test]
fn checked_policy_admission_matches_generic_and_erased_jobs() {
    let metadata = Metadata::none().with_xmp(b"private note".as_slice());
    let verbatim = EncodePolicy::none().with_color(ColorEmitPolicy::Verbatim);

    let typed = ReferenceEncoderConfig::new()
        .job()
        .try_with_metadata_policy(metadata.clone(), MetadataPolicy::PreserveExact)
        .expect("metadata policy")
        .try_with_policy(verbatim)
        .expect("reference admits verbatim color policy")
        .encode(rgb_pixels(&PIXELS, W, H))
        .expect("typed encode");

    let set = CodecSet::new()
        .with_decoder(ReferenceZcrDecoderConfig)
        .with_encoder(ReferenceEncoderConfig::new());
    let mut erased = set.encode_job(ImageFormat::Pnm).expect("erased job");
    erased
        .try_set_metadata_policy(metadata, MetadataPolicy::PreserveExact)
        .expect("metadata policy");
    erased
        .try_set_policy(verbatim)
        .expect("erased verbatim color policy");
    let erased = erased
        .encode(rgb_pixels(&PIXELS, W, H))
        .expect("erased encode");
    assert_eq!(typed.data(), erased.data());
    assert!(
        set.decode(typed.data())
            .expect("decode")
            .info()
            .embedded_metadata
            .xmp
            .is_some()
    );

    // Reject a mixed supported/unsupported request atomically. The earlier
    // policy must remain effective through both dispatch paths.
    let mixed = EncodePolicy::none()
        .with_color(ColorEmitPolicy::Verbatim)
        .with_strict(true);
    let metadata = Metadata::none().with_xmp(b"private note".as_slice());
    let mut generic = ReferenceEncoderConfig::new()
        .job()
        .try_with_metadata_policy(metadata.clone(), MetadataPolicy::PreserveExact)
        .expect("metadata policy")
        .try_with_policy(verbatim)
        .expect("initial policy");
    assert_eq!(
        generic.try_set_policy(mixed),
        Err(UnsupportedOperation::EncodePolicy)
    );
    let mut dynamic = set.encode_job(ImageFormat::Pnm).expect("erased job");
    dynamic
        .try_set_metadata_policy(metadata, MetadataPolicy::PreserveExact)
        .expect("metadata policy");
    dynamic.try_set_policy(verbatim).expect("initial policy");
    let error = dynamic
        .try_set_policy(mixed)
        .expect_err("unsupported strict");
    assert_eq!(
        error.downcast_ref::<UnsupportedOperation>(),
        Some(&UnsupportedOperation::EncodePolicy)
    );
    let generic = generic
        .encode(rgb_pixels(&PIXELS, W, H))
        .expect("unchanged generic job");
    let dynamic = dynamic
        .encode(rgb_pixels(&PIXELS, W, H))
        .expect("unchanged erased job");
    assert_eq!(generic.data(), typed.data());
    assert_eq!(dynamic.data(), typed.data());

    let color = EncodePolicy::none().with_color(ColorEmitPolicy::Compact);
    assert_eq!(
        ReferenceEncoderConfig::new()
            .job()
            .try_with_policy(color)
            .err(),
        Some(UnsupportedOperation::EncodePolicy)
    );
    let mut erased = set.encode_job(ImageFormat::Pnm).expect("erased job");
    assert!(erased.try_set_policy(color).is_err());
    erased.try_set_policy(verbatim).expect("recovered job");

    assert_eq!(
        ReferenceZcrDecoderConfig
            .job()
            .try_with_policy(DecodePolicy::untrusted_minimal())
            .err(),
        Some(UnsupportedOperation::DecodePolicy)
    );
    let mut decode = set
        .decode_job(ImageFormat::Custom(&ZCR_FORMAT))
        .expect("decode job");
    assert!(
        decode
            .try_set_policy(DecodePolicy::untrusted_minimal())
            .is_err()
    );
    decode
        .try_set_policy(DecodePolicy::none())
        .expect("empty policy");
}

#[test]
fn animation_roundtrip_through_set() {
    let set = CodecSet::new()
        .with_decoder(ReferenceZcrDecoderConfig)
        .with_encoder(ReferenceEncoderConfig::new());

    let frame_a = [255u8; 12];
    let frame_b = [0u8; 12];

    let mut job = set.encode_job(ImageFormat::Pnm).expect("encode_job");
    job.set_loop_count(Some(0));
    let mut enc = job
        .into_animation_frame_encoder()
        .expect("animation encoder");
    enc.push_frame(
        rgb_pixels(&frame_a, W, H),
        zencodec::animation::FrameDuration::from_millis(100),
        None,
    )
    .expect("frame a");
    enc.push_frame(
        rgb_pixels(&frame_b, W, H),
        zencodec::animation::FrameDuration::from_millis(200),
        None,
    )
    .expect("frame b");
    let out = enc.finish(None).expect("finish");

    assert!(matches!(
        set.transcode(
            out.data(),
            ImageFormat::Pnm,
            zencodec::encode::Fidelity::Lossless,
            MetadataPolicy::Web,
            ColorEmitPolicy::Verbatim,
        ),
        Err(CodecSetError::TranscodeRequiresExplicitHandling(
            TranscodeBarrier::Sequence
        ))
    ));

    let mut dec = set
        .animation_decoder(out.data(), &[])
        .expect("animation decoder");
    assert_eq!(dec.frame_count(), Some(2));
    let first = dec
        .render_next_frame_owned(None)
        .expect("render")
        .expect("frame 0");
    assert_eq!(
        first.duration(),
        zencodec::animation::FrameDuration::from_millis(100)
    );
    let second = dec
        .render_next_frame_owned(None)
        .expect("render")
        .expect("frame 1");
    assert_eq!(
        second.duration(),
        zencodec::animation::FrameDuration::from_millis(200)
    );
    assert!(dec.render_next_frame_owned(None).expect("render").is_none());
}

#[test]
fn streaming_decoder_borrowing_the_set() {
    let set = CodecSet::new()
        .with_decoder(ReferenceZcrDecoderConfig)
        .with_encoder(ReferenceEncoderConfig::new());

    let encoded = set
        .encode(ImageFormat::Pnm, rgb_pixels(&PIXELS, W, H))
        .expect("encode");

    let mut dec = set
        .streaming_decoder(encoded.data(), &[])
        .expect("streaming decoder");
    let mut rows_seen = 0;
    while let Some((y, strip)) = dec.next_batch().expect("batch") {
        assert_eq!(y, rows_seen);
        rows_seen += strip.height();
    }
    assert_eq!(rows_seen, H);
}

#[test]
fn missing_codecs_report_typed_errors() {
    let set = CodecSet::new().with_decoder(ReferenceDecoderConfig);

    match set.encode(ImageFormat::Pnm, rgb_pixels(&PIXELS, W, H)) {
        Err(CodecSetError::NoEncoder(ImageFormat::Pnm)) => {}
        other => panic!("expected NoEncoder(Pnm), got {other:?}"),
    }
    match set.decode_with_format(ImageFormat::Jpeg, b"\xFF\xD8\xFF", &[]) {
        Err(CodecSetError::NoDecoder(ImageFormat::Jpeg)) => {}
        other => panic!("expected NoDecoder(Jpeg), got {other:?}"),
    }

    // A codec failure passes through with the codec's error in the chain.
    match set.decode_with_format(ImageFormat::Pnm, b"not zcr bytes at all", &[]) {
        Err(CodecSetError::Codec(e)) => {
            let msg = format!("{e}");
            assert!(msg.contains("invalid"), "unexpected codec error: {msg}");
        }
        other => panic!("expected Codec error, got {other:?}"),
    }
}

#[test]
fn cloned_set_is_independent() {
    let base = CodecSet::new().with_decoder(ReferenceDecoderConfig);
    let extended = base.clone().with_encoder(ReferenceEncoderConfig::new());

    assert!(!base.can_encode(ImageFormat::Pnm));
    assert!(extended.can_encode(ImageFormat::Pnm));
    assert!(extended.can_decode(ImageFormat::Pnm));
}

#[test]
fn one_shot_trait_methods_work_directly() {
    // The provided DecoderConfig::decode / probe and EncoderConfig::encode
    // one-shots — no CodecSet, no job plumbing.
    let out = ReferenceEncoderConfig::new()
        .encode(rgb_pixels(&PIXELS, W, H))
        .expect("one-shot encode");

    let info = ReferenceDecoderConfig
        .probe(out.data())
        .expect("one-shot probe");
    assert_eq!((info.width, info.height), (W, H));

    let decoded = ReferenceDecoderConfig
        .decode(out.data())
        .expect("one-shot decode");
    assert_eq!((decoded.width(), decoded.height()), (W, H));
}

#[test]
fn estimate_dispatches_to_the_registered_codec() {
    let set = reference_set();
    let image = ImageCharacteristics::new(W, H, PixelFormat::RGB8_SRGB);
    let compute = ComputeEnvironment::conservative();

    // Registered format → forwards to the codec's estimator and succeeds
    // (even when the codec reports `unknown()`).
    assert!(
        set.estimate_encode(ImageFormat::Pnm, &image, &compute)
            .is_ok()
    );
    assert!(
        set.estimate_decode(ImageFormat::Pnm, &image, &compute)
            .is_ok()
    );

    // Unregistered format → typed error, mirroring encode/decode dispatch.
    let decode_only = CodecSet::new().with_decoder(ReferenceDecoderConfig);
    match decode_only.estimate_encode(ImageFormat::Pnm, &image, &compute) {
        Err(CodecSetError::NoEncoder(ImageFormat::Pnm)) => {}
        other => panic!("expected NoEncoder(Pnm), got {other:?}"),
    }
    match set.estimate_decode(ImageFormat::Jpeg, &image, &compute) {
        Err(CodecSetError::NoDecoder(ImageFormat::Jpeg)) => {}
        other => panic!("expected NoDecoder(Jpeg), got {other:?}"),
    }
}

#[test]
fn estimate_decode_of_probes_then_estimates() {
    // Zcr set so probe (detect + header parse) succeeds on the encoded bytes.
    let set = CodecSet::new()
        .with_decoder(ReferenceZcrDecoderConfig)
        .with_encoder(ReferenceEncoderConfig::new());
    let compute = ComputeEnvironment::conservative();

    let encoded = set
        .encode(ImageFormat::Pnm, rgb_pixels(&PIXELS, W, H))
        .expect("encode");

    // Bytes-based path == the explicit path built from the same probe, in the
    // decoder's native output descriptor.
    let est = set
        .estimate_decode_of(encoded.data(), &compute)
        .expect("estimate_decode_of");
    // Mirror it explicitly: detected (registration) format + native descriptor.
    let format = set.detect(encoded.data()).expect("detect");
    let info = set.probe(encoded.data()).expect("probe");
    let descriptor = set
        .decoder_for(format)
        .and_then(|d| d.supported_pixel_formats().first().cloned())
        .expect("native descriptor");
    let explicit = set
        .estimate_decode(
            format,
            &ImageCharacteristics::new(info.width, info.height, descriptor),
            &compute,
        )
        .expect("estimate_decode");
    assert_eq!(est, explicit);

    // Unrecognized input → the same error probe() would raise.
    match set.estimate_decode_of(b"not a known image at all", &compute) {
        Err(CodecSetError::UnrecognizedFormat) => {}
        other => panic!("expected UnrecognizedFormat, got {other:?}"),
    }
}

#[test]
fn registered_custom_formats_survive_exact_allowlists_and_decode_pixels() {
    let set = CodecSet::new()
        .with_decoder(ReferenceDecoderConfig)
        .with_decoder(ReferenceZcrDecoderConfig)
        .with_encoder(ReferenceEncoderConfig::new());
    let custom = ImageFormat::Custom(&ZCR_FORMAT);
    let candidates = |allowed: Option<&[ImageFormat]>| {
        set.decodable_formats()
            .filter(|format| allowed.is_none_or(|list| list.contains(format)))
            .collect::<Vec<_>>()
    };
    assert_eq!(candidates(None), vec![ImageFormat::Pnm, custom]);
    assert!(candidates(Some(&[])).is_empty());
    assert_eq!(candidates(Some(&[custom])), vec![custom]);
    assert_eq!(candidates(Some(&[ImageFormat::Jpeg])), vec![]);

    let encoded = set
        .encode(ImageFormat::Pnm, rgb_pixels(&PIXELS, W, H))
        .unwrap();
    let detected = set.detect(encoded.data()).unwrap();
    assert!(candidates(Some(&[custom])).contains(&detected));
    let decoded = set
        .decode_with_format(detected, encoded.data(), &[])
        .unwrap();
    let pixels = decoded.pixels();
    let actual: Vec<_> = (0..pixels.height())
        .flat_map(|y| pixels.row(y).iter().copied())
        .collect();
    assert_eq!(actual, PIXELS);
}

#[test]
fn named_ranked_send_encoder_retains_send_on_second_provider_and_unifies_role_queries() {
    use std::sync::Arc;
    use zencodec::advanced::{ImageDecodeRole, ImageEncodeRole, NamedFactory, RegistrationId};
    use zencodec::encode::{EncodeCapabilities, Fidelity, FidelityTargetError};

    #[derive(Clone)]
    struct TaggedEncoder {
        tag: &'static str,
        inner: ReferenceEncoderConfig,
    }
    impl EncoderConfig for TaggedEncoder {
        type Error = RefError;
        type Job = RefEncodeJob;
        fn format() -> ImageFormat {
            ImageFormat::Pnm
        }
        fn supported_pixel_formats() -> &'static [PixelFormat] {
            <ReferenceEncoderConfig as EncoderConfig>::supported_pixel_formats()
        }
        fn capabilities() -> &'static EncodeCapabilities {
            <ReferenceEncoderConfig as EncoderConfig>::capabilities()
        }
        fn job(self) -> Self::Job {
            self.inner.job()
        }
        fn try_with_fidelity(self, target: Fidelity) -> Result<Self, FidelityTargetError> {
            Ok(Self {
                tag: self.tag,
                inner: self.inner.try_with_fidelity(target)?,
            })
        }
    }

    // 1. Raw `with_role::<ImageDecodeRole>` must populate legacy `can_decode`, `detect`,
    //    and `decodable_formats` so there is no split-brain between named and legacy tables.
    let raw_dec_entry = NamedFactory::<ImageDecodeRole>::try_new(
        "org.imazen.zcr.raw_role",
        "1.0.0",
        Arc::new(ReferenceZcrDecoderConfig),
    )
    .unwrap();
    let custom = ImageFormat::Custom(&ZCR_FORMAT);
    let raw_set = CodecSet::new()
        .with_role::<ImageDecodeRole>([custom], raw_dec_entry)
        .unwrap();
    assert!(raw_set.can_decode(custom));
    assert_eq!(
        raw_set.decodable_formats().collect::<Vec<_>>(),
        vec![custom]
    );

    // 2. Mixed anonymous + named local (1st named) + named Send (2nd named) for ImageFormat::Pnm:
    //    - Legacy `encoder_for` / `encode` picks the 1st provider ("anon-first").
    //    - Ranked `factories::<ImageEncodeRole>(&ImageFormat::Pnm)` returns named #1 (local,
    //      refuses `send_job`) and named #2 (`Send`, constructs a real `Send` job that encodes!).
    let set = CodecSet::new()
        .with_encoder(TaggedEncoder {
            tag: "anon-first",
            inner: ReferenceEncoderConfig::new(),
        })
        .with_named_encoder(
            RegistrationId::new("org.imazen.pnm.local_first").unwrap(),
            "1.0.0",
            TaggedEncoder {
                tag: "named-local",
                inner: ReferenceEncoderConfig::new(),
            },
        )
        .unwrap()
        .with_named_send_encoder(
            RegistrationId::new("org.imazen.pnm.send_second").unwrap(),
            "2.0.0",
            TaggedEncoder {
                tag: "named-send",
                inner: ReferenceEncoderConfig::new(),
            },
        )
        .unwrap();

    // Legacy first-wins still picks the anonymous first registration ("anon-first").
    let legacy_first = set
        .encoder_for(ImageFormat::Pnm)
        .unwrap()
        .as_any()
        .downcast_ref::<TaggedEncoder>()
        .unwrap();
    assert_eq!(legacy_first.tag, "anon-first");
    assert_eq!(set.encoders_for(ImageFormat::Pnm).count(), 3);

    // Ranked role table exposes named providers in order with per-provider Send capability!
    let ranked: Vec<_> = set
        .factories::<ImageEncodeRole>(&ImageFormat::Pnm)
        .collect();
    assert_eq!(ranked.len(), 2);
    assert_eq!(ranked[0].id.as_str(), "org.imazen.pnm.local_first");
    assert_eq!(
        ranked[0]
            .factory
            .config()
            .as_any()
            .downcast_ref::<TaggedEncoder>()
            .unwrap()
            .tag,
        "named-local"
    );
    assert!(!ranked[0].factory.supports_send_job());
    assert!(matches!(
        ranked[0].factory.send_job(None),
        Err(CodecSetError::EncoderJobNotSend(ImageFormat::Pnm))
    ));

    assert_eq!(ranked[1].id.as_str(), "org.imazen.pnm.send_second");
    assert_eq!(
        ranked[1]
            .factory
            .config()
            .as_any()
            .downcast_ref::<TaggedEncoder>()
            .unwrap()
            .tag,
        "named-send"
    );
    assert!(ranked[1].factory.supports_send_job());
    let send_job = ranked[1].factory.send_job(None).unwrap();
    // Prove the returned job is actually Send by moving it to another thread and encoding!
    let encoded = std::thread::spawn(move || send_job.encode(rgb_pixels(&PIXELS, W, H)))
        .join()
        .unwrap()
        .unwrap();
    assert_eq!(encoded.format(), ImageFormat::Pnm);
    assert!(!encoded.data().is_empty());
    assert!(raw_set.detect(encoded.data()).is_some());
}

#[test]
fn raw_image_role_validates_keys_and_enforces_admitted_format_subset_uniformly() {
    use std::sync::Arc;
    use zencodec::advanced::{
        ImageDecodeRole, ImageEncodeFactory, ImageEncodeRole, NamedFactory, RegistrationError,
    };
    use zencodec::decode::DecodeCapabilities;
    use zencodec::encode::DynEncoderConfig;
    use zencodec_testkit::reference::RefDecodeJob;

    struct LocalEnc(ReferenceEncoderConfig);
    impl ImageEncodeFactory for LocalEnc {
        fn config(&self) -> &dyn DynEncoderConfig {
            &self.0
        }
    }

    #[derive(Clone)]
    struct MultiFormatDecoder;
    impl DecoderConfig for MultiFormatDecoder {
        type Error = RefError;
        type Job<'a> = RefDecodeJob;
        fn formats() -> &'static [ImageFormat] {
            static FORMATS: [ImageFormat; 2] = [ImageFormat::Pnm, ImageFormat::Custom(&ZCR_FORMAT)];
            &FORMATS
        }
        fn supported_pixel_formats() -> &'static [PixelFormat] {
            <ReferenceZcrDecoderConfig as DecoderConfig>::supported_pixel_formats()
        }
        fn capabilities() -> &'static DecodeCapabilities {
            <ReferenceZcrDecoderConfig as DecoderConfig>::capabilities()
        }
        fn job<'a>(self) -> Self::Job<'a> {
            ReferenceZcrDecoderConfig.job()
        }
    }

    // 1. Registering a decoder or encoder under an unsupported format key MUST be rejected.
    let bad_dec = NamedFactory::<ImageDecodeRole>::try_new(
        "org.imazen.bad.dec",
        "1.0.0",
        Arc::new(ReferenceDecoderConfig),
    )
    .unwrap();
    assert!(matches!(
        CodecSet::new().with_role::<ImageDecodeRole>([ImageFormat::Jpeg], bad_dec),
        Err(RegistrationError::UnsupportedKey)
    ));

    let bad_enc = NamedFactory::<ImageEncodeRole>::try_new(
        "org.imazen.bad.enc",
        "1.0.0",
        Arc::new(LocalEnc(ReferenceEncoderConfig::new())),
    )
    .unwrap();
    assert!(matches!(
        CodecSet::new().with_role::<ImageEncodeRole>([ImageFormat::Png], bad_enc),
        Err(RegistrationError::UnsupportedKey)
    ));

    // 2. Registering a multi-format decoder (`[Pnm, ZCR]`) under the subset `[Pnm]` MUST
    //    expose ONLY `Pnm` through BOTH ranked `factories::<ImageDecodeRole>` AND legacy
    //    `can_decode`, `detect`, `decodable_formats`, and `decoders_for`.
    let custom = ImageFormat::Custom(&ZCR_FORMAT);
    let subset_entry = NamedFactory::<ImageDecodeRole>::try_new(
        "org.imazen.multi.pnm_only",
        "1.0.0",
        Arc::new(MultiFormatDecoder),
    )
    .unwrap();
    let set = CodecSet::new()
        .with_role::<ImageDecodeRole>([ImageFormat::Pnm], subset_entry)
        .unwrap();

    assert!(set.can_decode(ImageFormat::Pnm));
    assert!(!set.can_decode(custom));
    assert_eq!(
        set.decodable_formats().collect::<Vec<_>>(),
        vec![ImageFormat::Pnm]
    );
    assert_eq!(set.decoders_for(ImageFormat::Pnm).count(), 1);
    assert_eq!(set.decoders_for(custom).count(), 0);
    assert_eq!(
        set.factories::<ImageDecodeRole>(&ImageFormat::Pnm).count(),
        1
    );
    assert_eq!(set.factories::<ImageDecodeRole>(&custom).count(), 0);

    // PNM magic matches, while ZCR1 magic is NOT advertised by legacy detect!
    assert_eq!(set.detect(b"P6\n2 2\n255\n"), Some(ImageFormat::Pnm));
    let zcr_bytes = ReferenceEncoderConfig::new()
        .encode(rgb_pixels(&PIXELS, W, H))
        .unwrap();
    assert_eq!(set.detect(zcr_bytes.data()), None);
}
