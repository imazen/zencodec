//! Executes zenjpeg's shared planning hooks (`EncodeJob::plan_encode`,
//! `Encoder::begin_declared`), not a model of JPEG's output schedule. These
//! scenarios first ran against a native patch experiment; the pinned zenjpeg
//! now implements them natively.
use zencodec::encode::{EncodeDeclaration, EncodeJob, Encoder, EncoderConfig, RowEncoder};
use zencodec::output_patch::OutputAccess;
use zenjpeg::JpegEncoderConfig;
use zenjpeg::encoder::{ChromaSubsampling, EncoderConfig as NativeConfig, XybSubsampling};
use zenpixels::{PixelFormat, PixelView};

fn configurations() -> Vec<JpegEncoderConfig> {
    let mut configs = vec![JpegEncoderConfig::new()];
    for subsampling in [
        ChromaSubsampling::None,
        ChromaSubsampling::HalfHorizontal,
        ChromaSubsampling::Quarter,
    ] {
        for progressive in [false, true] {
            for optimized in [false, true] {
                configs.push(
                    JpegEncoderConfig::ycbcr(83.0, subsampling)
                        .with_progressive(progressive)
                        .with_huffman(optimized),
                );
            }
        }
    }
    configs.push(JpegEncoderConfig::new().with_prefer_streaming(true));
    configs.push(
        JpegEncoderConfig::new()
            .with_progressive(true)
            .with_prefer_streaming(true),
    );
    for native in [
        NativeConfig::rgb(83.0),
        NativeConfig::xyb(83.0, XybSubsampling::BQuarter),
    ] {
        let mut config = JpegEncoderConfig::new();
        *config.inner_mut() = native;
        configs.push(config.with_prefer_streaming(true));
    }
    configs
}

#[test]
fn effective_plan_matches_native_startup_across_modes_and_geometry() {
    let mut cells = 0;
    for config in configurations() {
        for width in [1, 17] {
            for height in [1, 15, 16, 31, 32, 33, 65] {
                for descriptor in [PixelFormat::RGB8_SRGB, PixelFormat::GRAY8_SRGB] {
                    for access in [OutputAccess::Forward, OutputAccess::SeekBack] {
                        let job = config.clone().job();
                        let declaration = EncodeDeclaration::new(width, height, descriptor.clone())
                            .with_access(access);
                        let planned = job.plan_encode(&declaration);
                        let started = job.row_encoder(&declaration).map(|enc| enc.plan().clone());
                        match (planned, started) {
                            (Ok(planned), Ok(started)) => {
                                assert_eq!(
                                    planned, started,
                                    "{width}x{height} {descriptor:?} {config:?}"
                                );
                            }
                            (Err(_), Err(_)) => {}
                            (planned, started) => panic!(
                                "planning/startup disagreement: {planned:?} / {started:?}; {config:?}"
                            ),
                        }
                        cells += 1;
                    }
                }
            }
        }
    }
    assert_eq!(cells, 952);
}

#[test]
fn planning_is_repeatable_and_does_not_change_strided_encode_bytes() {
    let stride = 17 * 3 + 15;
    let mut data = vec![0xa5; stride * 33];
    for y in 0..33 {
        for x in 0..17 * 3 {
            data[y * stride + x] = ((x * 31 + y * 17) % 256) as u8;
        }
    }
    let pixels = || PixelView::new(&data, 17, 33, stride, &zenpixels::formats::RGB8_SRGB).unwrap();
    for config in configurations() {
        let expected = config
            .clone()
            .job()
            .encoder()
            .unwrap()
            .encode(pixels())
            .unwrap();
        let job = config.clone().job();
        let declaration = EncodeDeclaration::new(17, 33, PixelFormat::RGB8_SRGB)
            .with_access(OutputAccess::Forward);
        let first = job.plan_encode(&declaration).unwrap();
        let second = job.plan_encode(&declaration).unwrap();
        assert_eq!(first, second);
        let actual = job.encoder().unwrap().encode(pixels()).unwrap();
        assert_eq!(expected.data(), actual.data());
    }
}

#[test]
fn invalid_input_limits_canvas_and_metadata_refuse_during_planning() {
    let config = JpegEncoderConfig::new();
    let declaration = |width, height| {
        EncodeDeclaration::new(width, height, PixelFormat::RGB8_SRGB)
            .with_access(OutputAccess::Forward)
    };
    for (width, height) in [(0, 32), (32, 0), (u32::MAX, 2)] {
        assert!(
            config
                .clone()
                .job()
                .plan_encode(&declaration(width, height))
                .is_err()
        );
    }
    for job in [
        config.clone().job().with_canvas_size(16, 16),
        config
            .clone()
            .job()
            .with_limits(zencodec::ResourceLimits::none().with_max_pixels(1)),
        config
            .clone()
            .job()
            .with_limits(zencodec::ResourceLimits::none().with_max_memory(1)),
    ] {
        assert!(job.plan_encode(&declaration(32, 32)).is_err());
    }
    let meta = zencodec::Metadata::default().with_exif(vec![0; 70_000]);
    let job = config
        .clone()
        .job()
        .with_unfiltered_metadata(zenmeta::metadata::filter(
            &meta,
            &zencodec::MetadataPolicy::PreserveExact,
        ));
    assert!(job.plan_encode(&declaration(32, 32)).is_err());
}

#[test]
fn current_color_context_is_checked_before_startup() {
    use zenpixels::{AlphaMode, ColorSpace, RenderingIntent, SampleLayout, Transfer};
    use zenpixels_convert::icc_profiles::SynthesizedIcc;
    let profile = crate::fixtures::profile();
    let job = JpegEncoderConfig::new()
        .job()
        .with_unfiltered_metadata(zenmeta::metadata::filter(
            &zencodec::Metadata::default().with_icc(profile.clone()),
            &zencodec::MetadataPolicy::PreserveExact,
        ));
    let matching = PixelFormat::new(
        SampleLayout::RGB8,
        ColorSpace::Icc {
            profile: profile.into(),
            color_channels: 3,
            alpha: AlphaMode::None,
            intent: RenderingIntent::default(),
        },
    )
    .unwrap();
    let bt2020_profile = match SynthesizedIcc::for_cicp(zencodec::Cicp::new(9, 13, 0, true)) {
        SynthesizedIcc::Profile(bytes) => bytes.into_owned(),
        other => panic!("expected an actual BT.2020 profile: {other:?}"),
    };
    let bt2020_icc = PixelFormat::new(
        SampleLayout::RGB8,
        ColorSpace::Icc {
            profile: bt2020_profile.into(),
            color_channels: 3,
            alpha: AlphaMode::None,
            intent: RenderingIntent::default(),
        },
    )
    .unwrap();
    let linear_p3 = PixelFormat::RGB8_DISPLAY_P3
        .with_transfer(Transfer::Linear)
        .unwrap();
    let declaration = |format: PixelFormat| {
        EncodeDeclaration::new(32, 32, format).with_access(OutputAccess::Forward)
    };
    assert!(job.plan_encode(&declaration(matching)).is_ok());
    for format in [bt2020_icc, linear_p3] {
        assert!(job.plan_encode(&declaration(format)).is_err());
    }
}

#[test]
fn cancelled_planning_refuses_before_begin() {
    #[derive(Clone)]
    struct Cancel;
    impl zencodec::enough::Stop for Cancel {
        fn check(&self) -> Result<(), zencodec::enough::StopReason> {
            Err(zencodec::enough::StopReason::TimedOut)
        }
    }
    let job = JpegEncoderConfig::new()
        .job()
        .with_pulse(zencodec::SharedPulse::new(
            zencodec::how_far::StopOnly::new(Cancel),
        ));
    let declaration =
        EncodeDeclaration::new(32, 32, PixelFormat::RGB8_SRGB).with_access(OutputAccess::Forward);
    assert!(job.plan_encode(&declaration).is_err());
}
