use zencodec_testkit::check_lossless_rgb_samples as check;
use zenpixels::{AlphaMode, PixelFormat, PixelView};

fn view(bytes: &[u8], format: PixelFormat) -> PixelView<'_> {
    PixelView::from_bytes(bytes, 1, 1, format).unwrap()
}

#[test]
fn adding_alpha_checks_every_active_sample_in_any_valid_mode() {
    let rgb = PixelFormat::RGB8_SRGB;
    let src = PixelView::new(&[1, 2, 3, 99, 4, 5, 6], 1, 2, 4, &rgb).unwrap();
    for mode in [
        AlphaMode::Opaque,
        AlphaMode::Straight,
        AlphaMode::Premultiplied,
    ] {
        let fmt = PixelFormat::BGRA8_SRGB.with_alpha(mode).unwrap();
        let good = PixelView::from_bytes(&[3, 2, 1, 255, 6, 5, 4, 255], 1, 2, fmt.clone()).unwrap();
        check(src.clone(), good.clone()).unwrap();
        check(good, src.clone()).unwrap();
        let bad = PixelView::from_bytes(&[3, 2, 1, 255, 6, 5, 4, 0], 1, 2, fmt).unwrap();
        assert!(check(src.clone(), bad).is_err());
    }
}

#[test]
fn live_alpha_and_all_color_codes_survive_swizzling_and_widening() {
    let src = view(&[3, 2, 1, 128], PixelFormat::BGRA8_SRGB);
    let mut wide = [257u16, 514, 771, 32896];
    fn rgba(samples: &[u16]) -> PixelView<'_> {
        PixelView::from_samples(samples, 1, 1, PixelFormat::RGBA16_SRGB).unwrap()
    }
    check(src.clone(), rgba(&wide)).unwrap();
    assert!(check(rgba(&wide), src.clone()).is_err());
    for i in 0..4 {
        wide[i] -= 1;
        assert!(check(src.clone(), rgba(&wide)).is_err());
        wide[i] += 1;
    }
    assert!(check(src.clone(), view(&[1, 2, 3], PixelFormat::RGB8_SRGB)).is_err());
    for mode in [AlphaMode::Premultiplied, AlphaMode::Opaque] {
        let fmt = PixelFormat::RGBA8_SRGB.with_alpha(mode).unwrap();
        assert!(check(src.clone(), view(&[1, 2, 3, 128], fmt)).is_err());
    }
}

#[test]
fn equal_bytes_cannot_hide_color_or_geometry_changes() {
    let src = view(&[1, 2, 3], PixelFormat::RGB8_SRGB);
    let p3 = view(&[1, 2, 3], PixelFormat::RGB8_DISPLAY_P3);
    assert!(check(src.clone(), p3).is_err());
    let gray = view(&[1], PixelFormat::GRAY8_SRGB);
    assert!(check(src.clone(), gray).is_err());
    let two = PixelView::from_bytes(&[1, 2, 3, 1, 2, 3], 2, 1, PixelFormat::RGB8_SRGB).unwrap();
    assert!(check(src, two).is_err());
}

#[test]
fn narrow_color_shifts_but_alpha_remains_full_range() {
    use zenpixels::SignalRange::Narrow;
    let src = view(
        &[16, 128, 235, 128],
        PixelFormat::RGBA8_SRGB.with_range(Narrow).unwrap(),
    );
    let fmt = PixelFormat::RGBA16_SRGB.with_range(Narrow).unwrap();
    for (samples, valid) in [
        ([4096u16, 32768, 60160, 32896], true),
        ([4112, 32896, 60395, 32896], false),
        ([4096, 32768, 60160, 32768], false),
    ] {
        let out = PixelView::from_samples(&samples, 1, 1, fmt.clone()).unwrap();
        assert_eq!(check(src.clone(), out).is_ok(), valid);
    }
}

mod decode_preference_invariants {
    use std::borrow::Cow;
    use std::sync::Arc;

    use zencodec::decode::{
        BatchMeta, Decode, DecodeCapabilities, DecodeJob, DecodeNegotiationPolicy, DecodeOutput,
        DecodeRowSink, DecoderConfig, OutputInfo, SinkError, StreamingDecode,
        negotiate_decode_target_with,
    };
    use zencodec::{ImageFormat, ImageInfo, ResourceLimits, SharedPulse, UnsupportedOperation};
    use zencodec_testkit::{
        PreferencePolicy, ReferenceDecoderConfig, ReferenceEncoderConfig, TestImage, ZCR_FORMAT,
        check_decode_preference_invariants,
    };
    use zenpixels::{
        AlphaMode, ColorSpace, DiffuseWhite, PixelBuf, PixelFormat, PixelView, Primaries,
        RenderingIntent, SampleClaims, SampleLayout, SignalRange, Transfer,
    };
    use zenpixels_convert::{ConvertPolicy, RowPlan};

    const FORMAT: ImageFormat = ImageFormat::Custom(&ZCR_FORMAT);
    static FORMATS: [ImageFormat; 1] = [FORMAT];
    static CAPS: DecodeCapabilities = DecodeCapabilities::EMPTY.with_streaming(true);
    static SUPPORTED: [PixelFormat; 9] = [
        PixelFormat::RGB8_SRGB,
        PixelFormat::BGR8_SRGB,
        PixelFormat::RGBA8_SRGB,
        PixelFormat::BGRA8_SRGB,
        PixelFormat::GRAY8_SRGB,
        PixelFormat::RGB16_SRGB,
        PixelFormat::RGBA16_SRGB,
        PixelFormat::GRAY16_SRGB,
        PixelFormat::RGBAF32_LINEAR,
    ];

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Bug {
        None,
        SkipColorMismatchFallback,
        ExactLowerRankOverridesLayout,
        RelabelToSrgb,
        DropLiveAlpha,
        FlipAlphaMode,
        NarrowUnderLosslessOnly,
        NarrowBeforeLossless,
        NarrowProtectedTo8Bit,
        RelabelColorOnSdrNarrow,
        PushPathDiverges,
        StreamingPathDiverges,
    }

    #[derive(Debug)]
    struct TestErr(String);
    impl std::fmt::Display for TestErr {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.0)
        }
    }
    impl std::error::Error for TestErr {}

    #[derive(Clone)]
    struct SyntheticDecoder {
        native: Arc<PixelBuf>,
        policy: DecodeNegotiationPolicy,
        opaque_templates: bool,
        bug: Bug,
    }

    impl SyntheticDecoder {
        fn new(native: PixelBuf, policy: DecodeNegotiationPolicy) -> Self {
            Self {
                native: Arc::new(native),
                policy,
                opaque_templates: false,
                bug: Bug::None,
            }
        }

        fn with_bug(mut self, bug: Bug) -> Self {
            self.bug = bug;
            self
        }

        fn with_opaque_templates(mut self) -> Self {
            self.opaque_templates = true;
            self
        }

        fn select_plan(&self, preferred: &[PixelFormat]) -> Option<RowPlan> {
            let source = self.native.format();
            let templates: Vec<PixelFormat> = if self.opaque_templates {
                SUPPORTED
                    .iter()
                    .map(|f| {
                        if f.order().has_alpha_slot() {
                            f.clone().with_alpha(AlphaMode::Opaque).unwrap()
                        } else {
                            f.clone()
                        }
                    })
                    .collect()
            } else {
                SUPPORTED.to_vec()
            };

            match self.bug {
                Bug::SkipColorMismatchFallback => {
                    let mut fallback: Option<RowPlan> = None;
                    for pref in preferred {
                        if pref.layout() == source.layout() {
                            if pref.color() == source.color() {
                                return None;
                            }
                            continue;
                        }
                        if let Some(plan) = negotiate_decode_target_with(
                            source,
                            core::slice::from_ref(pref),
                            &templates,
                            SampleClaims::NONE,
                            self.policy,
                            |target| {
                                RowPlan::build(source, target, &ConvertPolicy::codec_fit(), None)
                                    .ok()
                            },
                        ) {
                            fallback.get_or_insert(plan);
                        }
                    }
                    return fallback;
                }
                Bug::ExactLowerRankOverridesLayout => {
                    let mut fallback: Option<Option<RowPlan>> = None;
                    for pref in preferred {
                        if pref.layout() == source.layout() {
                            if pref.color() == source.color() {
                                return None;
                            }
                            fallback.get_or_insert(None);
                            continue;
                        }
                        if let Some(plan) = negotiate_decode_target_with(
                            source,
                            core::slice::from_ref(pref),
                            &templates,
                            SampleClaims::NONE,
                            self.policy,
                            |target| {
                                RowPlan::build(source, target, &ConvertPolicy::codec_fit(), None)
                                    .ok()
                            },
                        ) {
                            if pref.color() == plan.destination_format().color() {
                                return Some(plan);
                            }
                            if fallback.is_none() {
                                fallback = Some(Some(plan));
                            }
                        }
                    }
                    return fallback.flatten();
                }
                Bug::FlipAlphaMode => {
                    if let Some(pref) = preferred.first()
                        && pref.layout() != source.layout()
                        && pref.order().has_alpha_slot()
                        && pref.alpha() != source.alpha()
                    {
                        let dst = PixelFormat::new(
                            pref.layout(),
                            source.color().clone().with_alpha(pref.alpha()),
                        )
                        .ok()?;
                        return RowPlan::build(source, dst, &ConvertPolicy::codec_fit(), None).ok();
                    }
                }
                Bug::NarrowUnderLosslessOnly | Bug::NarrowProtectedTo8Bit => {
                    if preferred.len() == 1
                        && preferred[0].layout().sample() == zenpixels::SampleType::U8
                        && source.layout().sample() == zenpixels::SampleType::U16
                    {
                        let dst = source
                            .with_layout_adapting_alpha(preferred[0].layout(), AlphaMode::Opaque)
                            .ok()?;
                        return RowPlan::build(source, dst, &ConvertPolicy::codec_fit(), None).ok();
                    }
                }
                Bug::NarrowBeforeLossless => {
                    if let Some(pref) = preferred.first()
                        && pref.layout().sample() == zenpixels::SampleType::U8
                        && source.layout().sample() == zenpixels::SampleType::U16
                    {
                        let dst = source
                            .with_layout_adapting_alpha(pref.layout(), AlphaMode::Opaque)
                            .ok()?;
                        return RowPlan::build(source, dst, &ConvertPolicy::codec_fit(), None).ok();
                    }
                }
                _ => {}
            }

            negotiate_decode_target_with(
                source,
                preferred,
                &templates,
                SampleClaims::NONE,
                self.policy,
                |target| RowPlan::build(source, target, &ConvertPolicy::codec_fit(), None).ok(),
            )
        }

        fn materialize(&self, preferred: &[PixelFormat]) -> Result<PixelBuf, TestErr> {
            if self.bug == Bug::DropLiveAlpha
                && let Some(pref) = preferred.first()
                && !pref.order().has_alpha_slot()
                && self.native.format().layout() == SampleLayout::RGBA8
                && pref.layout() == SampleLayout::RGB8
            {
                let dst_fmt = self
                    .native
                    .format()
                    .with_layout_adapting_alpha(SampleLayout::RGB8, AlphaMode::None)
                    .map_err(|e| TestErr(e.to_string()))?;
                let view = self.native.as_view();
                let mut rgb = Vec::new();
                for y in 0..self.native.height() {
                    for px in view.row(y)[..self.native.width() as usize * 4]
                        .as_chunks::<4>()
                        .0
                    {
                        rgb.extend_from_slice(&px[..3]);
                    }
                }
                return PixelBuf::from_bytes(
                    rgb,
                    self.native.width(),
                    self.native.height(),
                    dst_fmt,
                )
                .map_err(|e| TestErr(e.to_string()));
            }
            let Some(plan) = self.select_plan(preferred) else {
                return Ok((*self.native).clone());
            };
            let dst_fmt = plan.destination_format().clone();
            let mut out = PixelBuf::new(self.native.width(), self.native.height(), dst_fmt.clone())
                .map_err(|e| TestErr(e.to_string()))?;
            let src_view = self.native.as_view();
            {
                let mut dst_view = out.as_view_mut();
                for y in 0..self.native.height() {
                    plan.convert_row_at(
                        y,
                        src_view.row(y),
                        dst_view.row_mut(y),
                        self.native.width(),
                    )
                    .map_err(|e| TestErr(e.to_string()))?;
                }
            }
            if self.bug == Bug::RelabelToSrgb
                || (self.bug == Bug::RelabelColorOnSdrNarrow
                    && dst_fmt.layout().sample() == zenpixels::SampleType::U8
                    && self.native.format().layout().sample() == zenpixels::SampleType::U16)
            {
                let srgb_color = ColorSpace::rgb(
                    Primaries::Bt709,
                    Transfer::Srgb,
                    SignalRange::Full,
                    dst_fmt.alpha(),
                    None,
                );
                let bad_fmt = PixelFormat::new(dst_fmt.layout(), srgb_color)
                    .map_err(|e| TestErr(e.to_string()))?;
                let view = out.as_view();
                let rb = out.width() as usize * dst_fmt.layout().bytes_per_pixel();
                let mut packed = Vec::with_capacity(rb * out.height() as usize);
                for y in 0..out.height() {
                    packed.extend_from_slice(&view.row(y)[..rb]);
                }
                return PixelBuf::from_bytes(packed, out.width(), out.height(), bad_fmt)
                    .map_err(|e| TestErr(e.to_string()));
            }
            Ok(out)
        }
    }

    struct SyntheticJob(SyntheticDecoder);
    struct SyntheticOneShot {
        dec: SyntheticDecoder,
        preferred: Vec<PixelFormat>,
    }
    struct SyntheticStream {
        buf: PixelBuf,
        next_y: u32,
    }

    impl DecoderConfig for SyntheticDecoder {
        type Error = TestErr;
        type Job<'a> = SyntheticJob;

        fn formats() -> &'static [ImageFormat] {
            &FORMATS
        }
        fn supported_pixel_formats() -> &'static [PixelFormat] {
            &SUPPORTED
        }
        fn capabilities() -> &'static DecodeCapabilities {
            &CAPS
        }
        fn job<'a>(self) -> Self::Job<'a> {
            SyntheticJob(self)
        }
    }

    impl<'a> DecodeJob<'a> for SyntheticJob {
        type Error = TestErr;
        type Dec = SyntheticOneShot;
        type StreamDec = SyntheticStream;
        type AnimationFrameDec = zencodec::decode::Unsupported<TestErr>;

        fn with_pulse(self, _pulse: SharedPulse) -> Self {
            self
        }
        fn with_limits(self, _limits: ResourceLimits) -> Self {
            self
        }
        fn probe(&self, _data: &[u8]) -> Result<ImageInfo, Self::Error> {
            Ok(ImageInfo::new(
                self.0.native.width(),
                self.0.native.height(),
                FORMAT,
            ))
        }
        fn output_info(&self, _data: &[u8]) -> Result<OutputInfo, Self::Error> {
            Ok(OutputInfo::full_decode(
                self.0.native.width(),
                self.0.native.height(),
                self.0.native.format().clone(),
            ))
        }
        fn decoder(
            self,
            _data: Cow<'a, [u8]>,
            preferred: &[PixelFormat],
        ) -> Result<Self::Dec, Self::Error> {
            Ok(SyntheticOneShot {
                dec: self.0,
                preferred: preferred.to_vec(),
            })
        }
        fn push_decoder(
            self,
            _data: Cow<'a, [u8]>,
            sink: &mut dyn DecodeRowSink,
            preferred: &[PixelFormat],
        ) -> Result<OutputInfo, Self::Error> {
            let effective = if self.0.bug == Bug::PushPathDiverges {
                &[][..]
            } else {
                preferred
            };
            let buf = self.0.materialize(effective)?;
            sink.begin(buf.width(), buf.height(), buf.format().clone())
                .map_err(|e| TestErr(e.to_string()))?;
            sink.push_rows(BatchMeta::final_rows(0), buf.as_view())
                .map_err(|e| TestErr(e.to_string()))?;
            sink.finish().map_err(|e| TestErr(e.to_string()))?;
            Ok(OutputInfo::full_decode(
                buf.width(),
                buf.height(),
                buf.format().clone(),
            ))
        }
        fn streaming_decoder(
            self,
            _data: Cow<'a, [u8]>,
            preferred: &[PixelFormat],
        ) -> Result<Self::StreamDec, Self::Error> {
            let effective = if self.0.bug == Bug::StreamingPathDiverges {
                &[][..]
            } else {
                preferred
            };
            let buf = self.0.materialize(effective)?;
            Ok(SyntheticStream { buf, next_y: 0 })
        }
        fn animation_frame_decoder(
            self,
            _data: Cow<'a, [u8]>,
            _preferred: &[PixelFormat],
        ) -> Result<Self::AnimationFrameDec, Self::Error> {
            Err(TestErr(UnsupportedOperation::AnimationDecode.to_string()))
        }
        fn wrap_sink_error(err: SinkError) -> Self::Error {
            TestErr(err.to_string())
        }
    }

    impl Decode for SyntheticOneShot {
        type Error = TestErr;
        fn decode(self) -> Result<DecodeOutput, Self::Error> {
            let buf = self.dec.materialize(&self.preferred)?;
            let info = ImageInfo::new(buf.width(), buf.height(), FORMAT);
            Ok(DecodeOutput::new(buf, info))
        }
    }

    impl StreamingDecode for SyntheticStream {
        type Error = TestErr;
        fn next_batch(&mut self) -> Result<Option<(u32, PixelView<'_>)>, Self::Error> {
            if self.next_y >= self.buf.height() {
                return Ok(None);
            }
            let y = self.next_y;
            self.next_y += 1;
            let row = self
                .buf
                .as_view()
                .sub_rows(y, 1)
                .map_err(|e| TestErr(e.to_string()))?;
            Ok(Some((y, row)))
        }
        fn info(&self) -> &ImageInfo {
            static INFO: std::sync::OnceLock<ImageInfo> = std::sync::OnceLock::new();
            INFO.get_or_init(|| ImageInfo::new(2, 2, FORMAT))
        }
    }

    fn buf_u8(fmt: PixelFormat, bytes: Vec<u8>) -> PixelBuf {
        PixelBuf::from_bytes(bytes, 2, 2, fmt).unwrap()
    }

    fn buf_u16(fmt: PixelFormat, samples: &[u16]) -> PixelBuf {
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_ne_bytes()).collect();
        PixelBuf::from_bytes(bytes, 2, 2, fmt).unwrap()
    }

    fn p3_rgba8_buf(alpha: AlphaMode) -> PixelBuf {
        let fmt = PixelFormat::RGBA8_DISPLAY_P3.with_alpha(alpha).unwrap();
        buf_u8(
            fmt,
            vec![
                10, 20, 30, 64, 40, 50, 60, 128, 70, 80, 90, 200, 100, 110, 120, 255,
            ],
        )
    }

    fn p3_rgb16_buf(transfer: Transfer) -> PixelBuf {
        let fmt = PixelFormat::RGB16_SRGB
            .with_primaries(Primaries::DisplayP3)
            .unwrap()
            .with_transfer(transfer)
            .unwrap();
        buf_u16(
            fmt,
            &[
                256, 257, 1024, 4096, 8192, 12288, 20000, 30000, 40000, 50000, 60000, 65535,
            ],
        )
    }

    #[test]
    fn reference_decoder_passes_preference_invariants() {
        use zencodec::encode::{EncodeJob, EncoderConfig};
        let bytes = ReferenceEncoderConfig::new()
            .job()
            .encode(TestImage::rgba8_gradient(4, 3).as_slice())
            .unwrap();
        for policy in [
            PreferencePolicy::LosslessOnly,
            PreferencePolicy::AllowSdrReduction,
        ] {
            check_decode_preference_invariants(ReferenceDecoderConfig, bytes.data(), policy)
                .unwrap();
        }
    }

    #[test]
    fn conformant_negotiating_decoder_passes_across_colors_depths_and_policies() {
        let mut icc = vec![0u8; 132];
        icc[..4].copy_from_slice(&132u32.to_be_bytes());
        icc[12..24].copy_from_slice(b"mntrRGB XYZ ");
        icc[36..40].copy_from_slice(b"acsp");

        let fixtures = [
            p3_rgba8_buf(AlphaMode::Straight),
            p3_rgba8_buf(AlphaMode::Premultiplied),
            buf_u8(
                PixelFormat::RGB8_SRGB,
                vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
            ),
            buf_u8(
                PixelFormat::RGB8_SRGB
                    .with_icc(icc.as_slice().into(), RenderingIntent::RelativeColorimetric)
                    .unwrap(),
                vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
            ),
            buf_u8(
                zencodec::helpers::codec_spec(SampleLayout::RGB8),
                vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
            ),
            buf_u8(
                PixelFormat::new(SampleLayout::RGB8, ColorSpace::untagged(3, AlphaMode::None))
                    .unwrap(),
                vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
            ),
            buf_u8(
                PixelFormat::GRAY8_SRGB
                    .with_transfer(Transfer::Linear)
                    .unwrap()
                    .with_diffuse_white(DiffuseWhite::BT2408),
                vec![10, 80, 160, 240],
            ),
            p3_rgb16_buf(Transfer::Srgb),
            p3_rgb16_buf(Transfer::Linear),
            buf_u16(
                PixelFormat::RGB16_BT2100_PQ,
                &[
                    100, 200, 300, 4000, 8000, 12000, 20000, 30000, 40000, 50000, 60000, 65535,
                ],
            ),
        ];

        for buf in fixtures {
            for (dec_policy, test_policy) in [
                (
                    DecodeNegotiationPolicy::LosslessOnly,
                    PreferencePolicy::LosslessOnly,
                ),
                (
                    DecodeNegotiationPolicy::PreferLosslessThenRequested,
                    PreferencePolicy::AllowSdrReduction,
                ),
            ] {
                let dec = SyntheticDecoder::new(buf.clone(), dec_policy);
                check_decode_preference_invariants(dec.clone(), b"stub", test_policy)
                    .unwrap_or_else(|e| {
                        panic!("failed on {:?} ({dec_policy:?}): {e}", buf.format())
                    });
                check_decode_preference_invariants(
                    dec.with_opaque_templates(),
                    b"stub",
                    test_policy,
                )
                .unwrap_or_else(|e| {
                    panic!(
                        "opaque templates failed on {:?} ({dec_policy:?}): {e}",
                        buf.format()
                    )
                });
            }
        }
    }

    #[test]
    fn invariant_checker_catches_every_preference_bug_class() {
        let lossless = DecodeNegotiationPolicy::LosslessOnly;
        let allow_sdr = DecodeNegotiationPolicy::PreferLosslessThenRequested;

        let cases: Vec<(&str, &str, SyntheticDecoder, PreferencePolicy)> = vec![
            (
                "PR #102 color-mismatch fallback",
                "wrong_color_same, wrong_color_alt",
                SyntheticDecoder::new(p3_rgba8_buf(AlphaMode::Straight), lossless)
                    .with_bug(Bug::SkipColorMismatchFallback),
                PreferencePolicy::LosslessOnly,
            ),
            (
                "lower-rank exact color overrides rank-0 layout",
                "wrong_color_same, native_color_alt",
                SyntheticDecoder::new(p3_rgba8_buf(AlphaMode::Straight), lossless)
                    .with_bug(Bug::ExactLowerRankOverridesLayout),
                PreferencePolicy::LosslessOnly,
            ),
            (
                "silent relabel to sRGB on layout conversion",
                "not a lossless representation",
                SyntheticDecoder::new(p3_rgba8_buf(AlphaMode::Straight), lossless)
                    .with_bug(Bug::RelabelToSrgb),
                PreferencePolicy::LosslessOnly,
            ),
            (
                "drop live alpha",
                "dropped or altered live alpha",
                SyntheticDecoder::new(p3_rgba8_buf(AlphaMode::Straight), lossless)
                    .with_bug(Bug::DropLiveAlpha),
                PreferencePolicy::LosslessOnly,
            ),
            (
                "flip Premultiplied to Straight",
                "flipped live alpha mode",
                SyntheticDecoder::new(p3_rgba8_buf(AlphaMode::Premultiplied), lossless)
                    .with_bug(Bug::FlipAlphaMode),
                PreferencePolicy::LosslessOnly,
            ),
            (
                "narrow 16-bit under LosslessOnly",
                "narrowed protected source",
                SyntheticDecoder::new(p3_rgb16_buf(Transfer::Srgb), lossless)
                    .with_bug(Bug::NarrowUnderLosslessOnly),
                PreferencePolicy::LosslessOnly,
            ),
            (
                "narrow before lossless entry under AllowSdrReduction",
                "narrowed or lost fidelity",
                SyntheticDecoder::new(p3_rgb16_buf(Transfer::Srgb), allow_sdr)
                    .with_bug(Bug::NarrowBeforeLossless),
                PreferencePolicy::AllowSdrReduction,
            ),
            (
                "narrow PQ HDR to 8-bit under AllowSdrReduction",
                "narrowed protected source",
                SyntheticDecoder::new(
                    buf_u16(
                        PixelFormat::RGB16_BT2100_PQ,
                        &[
                            100, 200, 300, 4000, 8000, 12000, 20000, 30000, 40000, 50000, 60000,
                            65535,
                        ],
                    ),
                    allow_sdr,
                )
                .with_bug(Bug::NarrowProtectedTo8Bit),
                PreferencePolicy::AllowSdrReduction,
            ),
            (
                "narrow linear U16 to 8-bit under AllowSdrReduction",
                "narrowed protected source",
                SyntheticDecoder::new(p3_rgb16_buf(Transfer::Linear), allow_sdr)
                    .with_bug(Bug::NarrowProtectedTo8Bit),
                PreferencePolicy::AllowSdrReduction,
            ),
            (
                "relabel Display P3 to sRGB on SDR narrowing",
                "silently changed color space",
                SyntheticDecoder::new(p3_rgb16_buf(Transfer::Srgb), allow_sdr)
                    .with_bug(Bug::RelabelColorOnSdrNarrow),
                PreferencePolicy::AllowSdrReduction,
            ),
            (
                "push_decoder diverges from one-shot",
                "push_decoder",
                SyntheticDecoder::new(p3_rgba8_buf(AlphaMode::Straight), lossless)
                    .with_bug(Bug::PushPathDiverges),
                PreferencePolicy::LosslessOnly,
            ),
            (
                "streaming_decoder diverges from one-shot",
                "streaming_decoder",
                SyntheticDecoder::new(p3_rgba8_buf(AlphaMode::Straight), lossless)
                    .with_bug(Bug::StreamingPathDiverges),
                PreferencePolicy::LosslessOnly,
            ),
        ];

        for (name, expected_msg, dec, policy) in cases {
            let err = check_decode_preference_invariants(dec, b"stub", policy).expect_err(
                &format!("expected check_decode_preference_invariants to catch: {name}"),
            );
            assert!(
                err.detail.contains(expected_msg),
                "bug `{name}` failed for unexpected reason: {err}"
            );
        }
    }
}
