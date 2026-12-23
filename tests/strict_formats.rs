use zencodec::decode::{
    DecodeNegotiationPolicy, can_represent_losslessly, negotiate_pixel_format_from_source_with,
};
use zencodec::encode::negotiate_encode_format_lossless;
use zenpixels::{
    AlphaMode, ChannelOrder, ColorSpace, PixelFormat, SampleClaims, SampleLayout, SampleType,
};

fn data(sample: SampleType, channels: u8) -> PixelFormat {
    PixelFormat::new(
        SampleLayout::new(sample, ChannelOrder::Generic(channels)),
        ColorSpace::untagged(channels, AlphaMode::None),
    )
    .unwrap()
}

#[test]
fn strict_routes_agree_without_color_or_value_mapping() {
    let rgba = PixelFormat::RGBA8_SRGB;
    for (source, target) in [
        (
            rgba.clone(),
            rgba.clone().with_alpha(AlphaMode::Opaque).unwrap(),
        ),
        (
            rgba.clone(),
            rgba.clone().with_alpha(AlphaMode::Premultiplied).unwrap(),
        ),
        (PixelFormat::RGB16_BT2100_PQ, PixelFormat::RGB16_SRGB),
        (PixelFormat::RGB8_DISPLAY_P3, PixelFormat::RGB8_SRGB),
        (data(SampleType::U16, 1), data(SampleType::I16, 1)),
        (data(SampleType::I16, 1), data(SampleType::U16, 1)),
        (data(SampleType::U8, 1), data(SampleType::I16, 1)),
        (data(SampleType::U8, 4), data(SampleType::U8, 1)),
        (data(SampleType::U8, 3), PixelFormat::RGB8_SRGB),
        (PixelFormat::cmyk8(None).unwrap(), PixelFormat::RGBA8_SRGB),
    ] {
        let candidates = core::slice::from_ref(&target);
        let claims = SampleClaims::NONE;
        assert!(
            !can_represent_losslessly(&source, &target, claims),
            "{source:?} -> {target:?}"
        );
        assert!(negotiate_encode_format_lossless(&source, candidates, claims).is_none());
        for pref in [candidates, &[]] {
            assert!(
                negotiate_pixel_format_from_source_with(
                    &source,
                    pref,
                    candidates,
                    claims,
                    DecodeNegotiationPolicy::LosslessOnly
                )
                .is_none()
            );
        }
        assert!(can_represent_losslessly(&source, &source, claims));
    }
}

#[test]
fn reject_an_opaque_same_layout_before_ranking_a_swizzle() {
    let src = PixelFormat::RGBA8_SRGB;
    let candidates = [
        src.clone().with_alpha(AlphaMode::Opaque).unwrap(),
        PixelFormat::BGRA8_SRGB,
    ];
    assert_eq!(
        negotiate_encode_format_lossless(&src, &candidates, SampleClaims::NONE)
            .unwrap()
            .index,
        1
    );
    let decoded = negotiate_pixel_format_from_source_with(
        &src,
        &candidates,
        &candidates,
        SampleClaims::NONE,
        DecodeNegotiationPolicy::LosslessOnly,
    )
    .unwrap();
    assert_eq!(decoded.spec, &candidates[1]);
    assert!(decoded.lossless);
    assert_eq!(
        negotiate_encode_format_lossless(
            &src,
            &candidates,
            SampleClaims::NONE.with_all_opaque(true)
        )
        .unwrap()
        .index,
        0
    );
}

#[test]
fn templates_carry_the_real_source_color_in_both_directions() {
    use zencodec::decode::negotiate_decode_target;
    use zencodec::encode::negotiate_encode_layout_lossless;
    let table = [PixelFormat::RGB8_SRGB, PixelFormat::BGR8_SRGB];
    for src in [
        PixelFormat::RGB8_DISPLAY_P3,
        zencodec::helpers::codec_spec(SampleLayout::RGB8),
    ] {
        let claims = SampleClaims::NONE;
        let decode = |wanted: &[PixelFormat]| {
            negotiate_decode_target(
                &src,
                wanted,
                &table,
                claims,
                DecodeNegotiationPolicy::LosslessOnly,
            )
        };
        assert_eq!(decode(&table), None);
        let bgr = decode(&table[1..]).unwrap();
        assert_eq!(bgr.layout(), SampleLayout::BGR8);
        assert_eq!(bgr.color(), src.color());
        assert_eq!(
            negotiate_encode_layout_lossless(&src, &[SampleLayout::BGR8], claims),
            Some(bgr)
        );
        assert_eq!(
            negotiate_encode_layout_lossless(
                &src,
                &[SampleLayout::BGR8, SampleLayout::RGB8],
                claims
            ),
            Some(src.clone())
        );
        assert!(negotiate_encode_format_lossless(&src, &table, claims).is_none());
    }
}

#[test]
fn neutral_replication_needs_compatible_color() {
    let gray = PixelFormat::GRAY8_SRGB;
    assert!(can_represent_losslessly(
        &gray,
        &PixelFormat::RGB8_SRGB,
        SampleClaims::NONE
    ));
    assert!(!can_represent_losslessly(
        &gray,
        &PixelFormat::RGB8_DISPLAY_P3,
        SampleClaims::NONE
    ));
    assert!(!can_represent_losslessly(
        &PixelFormat::RGB8_SRGB,
        &gray,
        SampleClaims::NONE
    ));
    assert!(can_represent_losslessly(
        &PixelFormat::RGB8_SRGB,
        &gray,
        SampleClaims::NONE.with_all_grayscale(true)
    ));
}

#[test]
fn layout_only_reduction_reports_loss_and_gray_expansion_uses_real_color() {
    use zencodec::decode::{FormatMatch, negotiate_decode_target};
    let table = [PixelFormat::RGB8_SRGB];
    let prefs = [zencodec::helpers::codec_spec(SampleLayout::RGB8)];
    let selected = negotiate_pixel_format_from_source_with(
        &PixelFormat::RGB16_SRGB,
        &prefs,
        &table,
        SampleClaims::NONE,
        DecodeNegotiationPolicy::PreferLosslessThenRequested,
    )
    .unwrap();
    assert_eq!(selected.kind, FormatMatch::Layout);
    assert!(!selected.lossless);
    assert_eq!(
        negotiate_decode_target(
            &PixelFormat::GRAY8_SRGB,
            &prefs,
            &table,
            SampleClaims::NONE,
            DecodeNegotiationPolicy::LosslessOnly
        ),
        Some(PixelFormat::RGB8_SRGB)
    );
}

#[test]
fn requested_hdr_reduction_checks_each_logical_color_channel() {
    use zencodec::decode::{negotiate_decode_target, negotiate_pixel_format_from_source};
    use zenpixels::BitPacking;
    let pq = PixelFormat::RGB16_BT2100_PQ.color().clone();
    let rgb8 = PixelFormat::new(SampleLayout::RGB8, pq.clone()).unwrap();
    let packed = |order, bits| {
        let layout = SampleLayout::new(SampleType::U32, order)
            .try_with_packing(BitPacking::Bitfields {
                bits,
                shifts: [0, 10, 20, 0],
            })
            .unwrap();
        PixelFormat::new(layout, pq.clone()).unwrap()
    };
    for bits in [[10, 10, 8, 0], [8, 10, 10, 0], [10, 8, 10, 0]] {
        let src = packed(ChannelOrder::Rgb, bits);
        let preferred = core::slice::from_ref(&rgb8);
        let available = [rgb8.clone(), src.clone()];
        let selected = negotiate_pixel_format_from_source(&src, preferred, &available).unwrap();
        assert_eq!(selected.spec, &src);
        assert!(!selected.matched_preference);
        assert!(selected.lossless);
        assert!(
            negotiate_decode_target(
                &src,
                preferred,
                &available,
                SampleClaims::NONE,
                DecodeNegotiationPolicy::PreferLosslessThenRequested,
            )
            .is_none()
        );
    }
    // The eight-bit channel is already eight bits. Only green narrows, to nine.
    let src = packed(ChannelOrder::Rgb, [10, 10, 8, 0]);
    let bgr = [packed(ChannelOrder::Bgr, [8, 9, 10, 0])];
    let selected = negotiate_pixel_format_from_source(&src, &bgr, &bgr).unwrap();
    assert!(selected.matched_preference);
    assert!(!selected.lossless);
}

fn template_decode(
    source: &PixelFormat,
    preference: PixelFormat,
    template: PixelFormat,
) -> Option<PixelFormat> {
    zencodec::decode::negotiate_decode_target(
        source,
        &[preference],
        &[template],
        SampleClaims::NONE,
        DecodeNegotiationPolicy::LosslessOnly,
    )
}

#[test]
fn neutral_layouts_derive_color_from_source_and_require_evidence_for_collapse() {
    use zencodec::encode::negotiate_encode_layout_lossless as encode;
    use zenpixels::{DiffuseWhite, SignalRange, Transfer};
    let gray = PixelFormat::GRAY8_SRGB
        .with_transfer(Transfer::Linear)
        .unwrap()
        .with_range(SignalRange::Narrow)
        .unwrap()
        .with_diffuse_white(DiffuseWhite::BT2408);
    let rgb = PixelFormat::RGB8_SRGB
        .with_transfer(Transfer::Linear)
        .unwrap()
        .with_range(SignalRange::Narrow)
        .unwrap()
        .with_diffuse_white(DiffuseWhite::BT2408);
    let unknown = zencodec::helpers::codec_spec(SampleLayout::RGB8);
    for table in [unknown, PixelFormat::RGB8_SRGB] {
        assert_eq!(
            template_decode(&gray, PixelFormat::RGB8_SRGB, table).as_ref(),
            Some(&rgb)
        );
    }
    let mono = SampleClaims::NONE.with_all_grayscale(true);
    assert_eq!(
        encode(&gray, &[SampleLayout::RGB8], SampleClaims::NONE).as_ref(),
        Some(&rgb)
    );
    assert_eq!(
        encode(&rgb, &[SampleLayout::GRAY8], mono).as_ref(),
        Some(&gray)
    );
    assert!(encode(&rgb, &[SampleLayout::GRAY8], SampleClaims::NONE).is_none());
    assert!(encode(&PixelFormat::RGB8_DISPLAY_P3, &[SampleLayout::GRAY8], mono).is_none());
    let ga = PixelFormat::GRAYA8_SRGB;
    assert!(encode(&ga, &[SampleLayout::RGB8], SampleClaims::NONE).is_none());
    assert_eq!(
        encode(&ga, &[SampleLayout::BGRA8], SampleClaims::NONE),
        Some(PixelFormat::BGRA8_SRGB)
    );
    assert_eq!(
        encode(
            &PixelFormat::GRAY8_SRGB,
            &[SampleLayout::RGBX8],
            SampleClaims::NONE
        ),
        Some(PixelFormat::RGBX8_SRGB)
    );
}

#[test]
fn added_alpha_uses_advertised_mode_independently_of_template_primaries() {
    let p3 = PixelFormat::RGB8_DISPLAY_P3;
    for template in [
        PixelFormat::RGBA8_SRGB,
        zencodec::helpers::codec_spec(SampleLayout::RGBA8),
    ] {
        assert_eq!(
            template_decode(&p3, PixelFormat::RGBA8_DISPLAY_P3, template),
            Some(PixelFormat::RGBA8_DISPLAY_P3)
        );
    }
    let opaque = PixelFormat::RGBA8_SRGB
        .with_alpha(AlphaMode::Opaque)
        .unwrap();
    let actual = template_decode(&p3, PixelFormat::RGBA8_DISPLAY_P3, opaque.clone()).unwrap();
    let premul = PixelFormat::RGBA8_DISPLAY_P3
        .with_alpha(AlphaMode::Premultiplied)
        .unwrap();
    assert_eq!(
        template_decode(&p3, premul, PixelFormat::RGBA8_SRGB).as_ref(),
        Some(&actual)
    );
    assert_eq!(
        actual,
        PixelFormat::RGBA8_DISPLAY_P3
            .with_alpha(AlphaMode::Opaque)
            .unwrap()
    );
    // Native already wins. A layout hint cannot promise an association change.
    assert_eq!(
        template_decode(&opaque, PixelFormat::RGBA8_SRGB, PixelFormat::RGBA8_SRGB),
        None
    );
}

#[test]
fn alpha_changes_preserve_ink_polarity_and_perceptual_space() {
    use zencodec::encode::negotiate_encode_layout_lossless as encode;
    use zenpixels::PerceptualSpace::{CieLab, Oklch};
    let perceptual = |space| {
        PixelFormat::new(
            SampleLayout::new(SampleType::F32, ChannelOrder::Perceptual3),
            ColorSpace::perceptual(space, AlphaMode::None),
        )
        .unwrap()
    };
    let cmyk = PixelFormat::cmyk8(None).unwrap();
    let inv = PixelFormat::new(
        SampleLayout::CMYK8_INVERTED,
        ColorSpace::cmyk(true, AlphaMode::None, None),
    )
    .unwrap();
    // An ICC color alone does not distinguish ink polarity.
    let mut icc = [0u8; 132];
    icc[..4].copy_from_slice(&132u32.to_be_bytes());
    icc[12..24].copy_from_slice(b"prtrCMYKXYZ ");
    icc[36..40].copy_from_slice(b"acsp");
    let profiled = |format: &PixelFormat| {
        format
            .with_icc(
                icc.as_slice().into(),
                zenpixels::RenderingIntent::RelativeColorimetric,
            )
            .unwrap()
    };
    for (source, layout, other) in [
        (profiled(&cmyk), SampleLayout::CMYKA8, profiled(&inv)),
        (cmyk.clone(), SampleLayout::CMYKA8, inv.clone()),
        (inv, SampleLayout::CMYKA8_INVERTED, cmyk),
        (
            perceptual(Oklch),
            SampleLayout::new(SampleType::F32, ChannelOrder::Perceptual4),
            perceptual(CieLab),
        ),
    ] {
        let opaque = source
            .with_layout_adapting_alpha(layout, AlphaMode::Opaque)
            .unwrap();
        let live = opaque.clone().with_alpha(AlphaMode::Straight).unwrap();
        assert_eq!(
            encode(&source, &[layout], SampleClaims::NONE),
            Some(opaque.clone())
        );
        assert!(!can_represent_losslessly(
            &other,
            &opaque,
            SampleClaims::NONE
        ));
        assert!(!can_represent_losslessly(
            &live,
            &source,
            SampleClaims::NONE
        ));
        assert!(can_represent_losslessly(
            &live,
            &source,
            SampleClaims::NONE.with_all_opaque(true)
        ));
    }
}

#[test]
fn icc_hdr_transfer_blocks_requested_eight_bit_output_but_sdr_still_allows_it() {
    use zenpixels::RenderingIntent;
    // ICC v4 display profile with one 12-byte cicp tag.
    for (transfer, hdr) in [(16, true), (18, true), (13, false)] {
        let mut bytes = [0u8; 156];
        bytes[..4].copy_from_slice(&156u32.to_be_bytes());
        bytes[8] = 4;
        bytes[12..24].copy_from_slice(b"mntrRGB XYZ ");
        bytes[36..40].copy_from_slice(b"acsp");
        bytes[131] = 1;
        bytes[132..136].copy_from_slice(b"cicp");
        bytes[139] = 144;
        bytes[143] = 12;
        bytes[144..148].copy_from_slice(b"cicp");
        bytes[152..].copy_from_slice(&[9, transfer, 0, 1]);
        let src = PixelFormat::RGB16_SRGB
            .with_icc(
                bytes.as_slice().into(),
                RenderingIntent::RelativeColorimetric,
            )
            .unwrap();
        assert_eq!(src.can_represent_hdr(), hdr);
        let rgb8 = src
            .with_layout_adapting_alpha(SampleLayout::RGB8, AlphaMode::None)
            .unwrap();
        let pref = [PixelFormat::RGB8_SRGB];
        let table = [rgb8.clone(), src.clone()];
        let policy = DecodeNegotiationPolicy::PreferLosslessThenRequested;
        let selected = negotiate_pixel_format_from_source_with(
            &src,
            &pref,
            &table,
            SampleClaims::NONE,
            policy,
        )
        .unwrap();
        assert_eq!(selected.spec, if hdr { &src } else { &rgb8 });
        let target = zencodec::decode::negotiate_decode_target(
            &src,
            &pref,
            &pref,
            SampleClaims::NONE,
            policy,
        );
        assert_eq!(target, (!hdr).then_some(rgb8));
    }
}
