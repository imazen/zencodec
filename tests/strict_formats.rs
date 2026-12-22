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
