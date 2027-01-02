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

fn minimal_icc_profile(color_space: &[u8; 4], cicp_transfer: Option<u8>) -> Vec<u8> {
    if let Some(transfer) = cicp_transfer {
        let mut bytes = vec![0u8; 156];
        bytes[..4].copy_from_slice(&156u32.to_be_bytes());
        bytes[8] = 4;
        bytes[12..16].copy_from_slice(b"mntr");
        bytes[16..20].copy_from_slice(color_space);
        bytes[20..24].copy_from_slice(b"XYZ ");
        bytes[36..40].copy_from_slice(b"acsp");
        bytes[131] = 1;
        bytes[132..136].copy_from_slice(b"cicp");
        bytes[139] = 144;
        bytes[143] = 12;
        bytes[144..148].copy_from_slice(b"cicp");
        bytes[152..].copy_from_slice(&[1, transfer, 0, 1]);
        bytes
    } else {
        let mut bytes = vec![0u8; 132];
        bytes[..4].copy_from_slice(&132u32.to_be_bytes());
        bytes[12..16].copy_from_slice(b"mntr");
        bytes[16..20].copy_from_slice(color_space);
        bytes[20..24].copy_from_slice(b"XYZ ");
        bytes[36..40].copy_from_slice(b"acsp");
        bytes
    }
}

#[test]
fn linear_light_deep_sources_refuse_eight_bit_reduction() {
    use zencodec::decode::negotiate_decode_target;
    use zenpixels::{FloatClaims, RenderingIntent, Transfer};

    let policy = DecodeNegotiationPolicy::PreferLosslessThenRequested;
    let rgb16_linear = PixelFormat::RGB16_SRGB
        .with_transfer(Transfer::Linear)
        .unwrap();
    let rgb8_linear = PixelFormat::RGB8_SRGB
        .with_transfer(Transfer::Linear)
        .unwrap();
    let p3_16_linear = PixelFormat::RGB16_SRGB
        .with_primaries(zenpixels::Primaries::DisplayP3)
        .unwrap()
        .with_transfer(Transfer::Linear)
        .unwrap();
    let p3_8_linear = PixelFormat::RGB8_DISPLAY_P3
        .with_transfer(Transfer::Linear)
        .unwrap();
    let gray16_linear = PixelFormat::GRAY16_SRGB
        .with_transfer(Transfer::Linear)
        .unwrap();
    let gray8_linear = PixelFormat::GRAY8_SRGB
        .with_transfer(Transfer::Linear)
        .unwrap();
    let icc_linear_bytes = minimal_icc_profile(b"RGB ", Some(8));
    let icc_linear16 = PixelFormat::RGB16_SRGB
        .with_icc(
            icc_linear_bytes.as_slice().into(),
            RenderingIntent::RelativeColorimetric,
        )
        .unwrap();
    let icc_linear8 = icc_linear16
        .with_layout_adapting_alpha(SampleLayout::RGB8, AlphaMode::None)
        .unwrap();

    for (src, narrow, pref) in [
        (&rgb16_linear, &rgb8_linear, PixelFormat::RGB8_SRGB),
        (&rgb16_linear, &rgb8_linear, rgb8_linear.clone()),
        (&p3_16_linear, &p3_8_linear, PixelFormat::RGB8_SRGB),
        (&gray16_linear, &gray8_linear, PixelFormat::GRAY8_SRGB),
        (&icc_linear16, &icc_linear8, PixelFormat::RGB8_SRGB),
    ] {
        let table = [narrow.clone(), src.clone()];
        let sel = negotiate_pixel_format_from_source_with(
            src,
            core::slice::from_ref(&pref),
            &table,
            SampleClaims::NONE,
            policy,
        )
        .unwrap();
        assert_eq!(sel.spec, src, "{src:?} must not narrow to {narrow:?}");
        assert!(!sel.matched_preference);
        assert_eq!(
            negotiate_decode_target(
                src,
                core::slice::from_ref(&pref),
                &table,
                SampleClaims::NONE,
                policy,
            ),
            None,
            "{src:?} template must not narrow to {narrow:?}"
        );
    }

    // Gamma-encoded SDR 16-bit Display P3 still allows requested 8-bit narrowing
    // while preserving Display P3 primaries.
    let p3_16_srgb = PixelFormat::RGB16_SRGB
        .with_primaries(zenpixels::Primaries::DisplayP3)
        .unwrap();
    assert_eq!(
        negotiate_decode_target(
            &p3_16_srgb,
            &[PixelFormat::RGB8_SRGB],
            &[PixelFormat::RGB8_SRGB],
            SampleClaims::NONE,
            policy,
        ),
        Some(PixelFormat::RGB8_DISPLAY_P3)
    );

    // 10-bit linear narrowing and 8-bit linear swizzles stay allowed.
    let rgb10a2_linear = PixelFormat::new(
        SampleLayout::RGB10A2,
        rgb16_linear.color().clone().with_alpha(AlphaMode::Opaque),
    )
    .unwrap();
    assert_eq!(
        negotiate_decode_target(
            &rgb16_linear,
            core::slice::from_ref(&rgb10a2_linear),
            core::slice::from_ref(&rgb10a2_linear),
            SampleClaims::NONE,
            policy,
        ),
        Some(rgb10a2_linear)
    );
    let bgr8_linear = PixelFormat::BGR8_SRGB
        .with_transfer(Transfer::Linear)
        .unwrap();
    assert_eq!(
        negotiate_decode_target(
            &rgb8_linear,
            &[PixelFormat::BGR8_SRGB],
            &[PixelFormat::BGR8_SRGB],
            SampleClaims::NONE,
            DecodeNegotiationPolicy::LosslessOnly,
        ),
        Some(bgr8_linear)
    );

    // Unit-interval linear F32 may narrow to U16 linear, never to U8 linear.
    let unit = SampleClaims::NONE.with_float(FloatClaims::UNIT_INTERVAL);
    let f32_avail = [PixelFormat::RGB8_SRGB, PixelFormat::RGB16_SRGB];
    assert_eq!(
        negotiate_decode_target(
            &PixelFormat::RGBF32_LINEAR,
            &[PixelFormat::RGB8_SRGB],
            &f32_avail,
            unit,
            policy,
        ),
        None
    );
    assert_eq!(
        negotiate_decode_target(
            &PixelFormat::RGBF32_LINEAR,
            &[PixelFormat::RGB8_SRGB, PixelFormat::RGB16_SRGB],
            &f32_avail,
            unit,
            policy,
        ),
        Some(rgb16_linear)
    );
}

#[test]
fn negotiate_decode_target_with_falls_through_and_preserves_two_pass_order() {
    use zencodec::decode::negotiate_decode_target_with;

    let avail = [
        PixelFormat::RGB8_SRGB,
        PixelFormat::BGR8_SRGB,
        PixelFormat::BGRA8_SRGB,
        PixelFormat::RGB16_SRGB,
        PixelFormat::RGBA16_SRGB,
        PixelFormat::RGBAF32_LINEAR,
    ];

    // Two-pass order: Pass 1 tries lossless RGBA16 before Pass 2 reduction RGB8.
    // When accept rejects RGBA16 in Pass 1, Pass 2 does NOT retry RGBA16 and
    // falls through cleanly to RGB8.
    let mut seen = Vec::new();
    let picked = negotiate_decode_target_with(
        &PixelFormat::RGB16_SRGB,
        &[PixelFormat::RGB8_SRGB, PixelFormat::RGBA16_SRGB],
        &avail,
        SampleClaims::NONE,
        DecodeNegotiationPolicy::PreferLosslessThenRequested,
        |target| {
            seen.push(target.clone());
            (target.layout() == SampleLayout::RGB8).then_some(target)
        },
    );
    assert_eq!(picked, Some(PixelFormat::RGB8_SRGB));
    // Exact straight RGBA16_SRGB then layout_target opaque RGBA16_SRGB in Pass 1,
    // then RGB8_SRGB in Pass 2 — RGBA16 is never retried in Pass 2.
    assert_eq!(
        seen,
        vec![
            PixelFormat::RGBA16_SRGB,
            PixelFormat::RGBA16_SRGB
                .with_alpha(AlphaMode::Opaque)
                .unwrap(),
            PixelFormat::RGB8_SRGB,
        ]
    );

    let bgra8_p3 = PixelFormat::RGBA8_DISPLAY_P3
        .with_layout_adapting_alpha(SampleLayout::BGRA8, AlphaMode::Straight)
        .unwrap();

    // If accept rejects an exact Straight target, layout_target's Opaque fallback
    // is offered once; if the two formats are identical, accept is called only once.
    let mut exact_seen = Vec::new();
    let picked_opaque = negotiate_decode_target_with(
        &PixelFormat::RGB8_DISPLAY_P3,
        core::slice::from_ref(&bgra8_p3),
        &avail,
        SampleClaims::NONE,
        DecodeNegotiationPolicy::LosslessOnly,
        |target| {
            exact_seen.push(target.clone());
            (target.alpha() == AlphaMode::Opaque).then_some(target)
        },
    );
    assert_eq!(
        picked_opaque,
        Some(bgra8_p3.clone().with_alpha(AlphaMode::Opaque).unwrap())
    );
    assert_eq!(exact_seen.len(), 2);

    let mut same_seen = 0usize;
    let none = negotiate_decode_target_with(
        &PixelFormat::RGB8_SRGB,
        &[PixelFormat::BGR8_SRGB],
        &avail,
        SampleClaims::NONE,
        DecodeNegotiationPolicy::LosslessOnly,
        |_| {
            same_seen += 1;
            None::<PixelFormat>
        },
    );
    assert_eq!(none, None);
    assert_eq!(same_seen, 1, "identical exact and layout target tried once");

    // Native layout stops immediately without trying lower-ranked entries.
    let mut called = false;
    let native = negotiate_decode_target_with(
        &PixelFormat::RGBA8_DISPLAY_P3,
        &[PixelFormat::RGBA8_SRGB, bgra8_p3],
        &avail,
        SampleClaims::NONE,
        DecodeNegotiationPolicy::LosslessOnly,
        |target| {
            called = true;
            Some(target)
        },
    );
    assert_eq!(native, None);
    assert!(!called);
}

#[test]
fn negotiate_decode_target_with_real_row_plan_edge_cases() {
    use zencodec::decode::negotiate_decode_target_with;
    use zenpixels::{DiffuseWhite, RenderingIntent, SignalRange, Transfer};
    use zenpixels_convert::{ConvertPolicy, RowPlan};

    let templates = [
        PixelFormat::RGB8_SRGB,
        PixelFormat::BGR8_SRGB,
        PixelFormat::RGBA8_SRGB,
        PixelFormat::BGRA8_SRGB,
        PixelFormat::RGB16_SRGB,
        PixelFormat::RGBA16_SRGB,
        PixelFormat::RGBAF32_LINEAR,
    ];
    let build_plan = |source: &PixelFormat, preferred: &[PixelFormat]| {
        negotiate_decode_target_with(
            source,
            preferred,
            &templates,
            SampleClaims::NONE,
            DecodeNegotiationPolicy::LosslessOnly,
            |target| RowPlan::build(source, target, &ConvertPolicy::codec_fit(), None).ok(),
        )
    };

    // 1. ColorSpace::Untagged supports pure same-sample-type byte-layout swizzles
    // (RGB8 -> BGRA8 preserves Untagged), while depth/float rescaling (RGB16 / RGBAF32)
    // is rejected so negotiate_decode_target_with falls through cleanly to None.
    let untagged_rgb =
        PixelFormat::new(SampleLayout::RGB8, ColorSpace::untagged(3, AlphaMode::None)).unwrap();
    let untagged_plan = build_plan(&untagged_rgb, &[PixelFormat::BGRA8_SRGB])
        .expect("same-sample-type Untagged byte-layout swizzle succeeds");
    assert_eq!(
        untagged_plan.destination_format().layout(),
        SampleLayout::BGRA8
    );
    assert_eq!(
        untagged_plan.destination_format().color(),
        &ColorSpace::untagged(4, AlphaMode::Opaque)
    );
    assert!(
        build_plan(
            &untagged_rgb,
            &[PixelFormat::RGB16_SRGB, PixelFormat::RGBAF32_LINEAR]
        )
        .is_none()
    );

    // 2. ColorSpace::Icc: F32 fails RowPlan::build without CMS, so negotiation falls
    // through from rank-0 RGBAF32 to rank-1 BGRA8 (same-ICC byte fast path succeeds!).
    let rgb_icc_bytes = minimal_icc_profile(b"RGB ", None);
    let icc_rgb8 = PixelFormat::RGB8_SRGB
        .with_icc(
            rgb_icc_bytes.as_slice().into(),
            RenderingIntent::RelativeColorimetric,
        )
        .unwrap();
    let icc_plan = build_plan(
        &icc_rgb8,
        &[PixelFormat::RGBAF32_LINEAR, PixelFormat::BGRA8_SRGB],
    )
    .expect("same-ICC U8 byte fast path should succeed after F32 fallthrough");
    assert_eq!(icc_plan.destination_format().layout(), SampleLayout::BGRA8);
    assert_eq!(
        icc_plan.destination_format().color(),
        &icc_rgb8.color().clone().with_alpha(AlphaMode::Opaque)
    );

    // 3. Gray with ICC profile never blindly copies a 1-channel Gray ICC onto RGB.
    let gray_icc_bytes = minimal_icc_profile(b"GRAY", None);
    let icc_gray8 = PixelFormat::GRAY8_SRGB
        .with_icc(
            gray_icc_bytes.as_slice().into(),
            RenderingIntent::RelativeColorimetric,
        )
        .unwrap();
    assert!(build_plan(&icc_gray8, &[PixelFormat::RGB8_SRGB]).is_none());

    // 4. Gray -> RGB preserves diffuse_white, transfer, and range through RowPlan.
    let gray_dw = PixelFormat::GRAY8_SRGB
        .with_transfer(Transfer::Linear)
        .unwrap()
        .with_range(SignalRange::Narrow)
        .unwrap()
        .with_diffuse_white(DiffuseWhite::BT2408);
    let gray_plan =
        build_plan(&gray_dw, &[PixelFormat::RGB8_SRGB]).expect("gray -> rgb preserves color");
    assert_eq!(
        gray_plan.destination_format().color().diffuse_white(),
        Some(DiffuseWhite::BT2408)
    );
    assert_eq!(
        gray_plan.destination_format().transfer(),
        Some(Transfer::Linear)
    );
    assert_eq!(
        gray_plan.destination_format().range(),
        Some(SignalRange::Narrow)
    );

    // 5. Transfer::Unknown (codec_spec) executes as a same-transfer byte swizzle
    // under raw negotiate_decode_target_with.
    let unknown_rgb = zencodec::helpers::codec_spec(SampleLayout::RGB8);
    let unknown_plan = build_plan(&unknown_rgb, &[PixelFormat::BGRA8_SRGB])
        .expect("unknown transfer byte swizzle builds a RowPlan");
    assert_eq!(
        unknown_plan.destination_format().layout(),
        SampleLayout::BGRA8
    );
    assert_eq!(
        unknown_plan.destination_format().transfer(),
        Some(Transfer::Unknown)
    );
    assert_eq!(unknown_plan.destination_format().alpha(), AlphaMode::Opaque);

    // 6. Opaque-only advertised template constrains synthesized alpha on RGB sources
    // while still permitting live-alpha swizzles on RGBA sources.
    let bgra8_p3 = PixelFormat::RGBA8_DISPLAY_P3
        .with_layout_adapting_alpha(SampleLayout::BGRA8, AlphaMode::Straight)
        .unwrap();
    let opaque_only = [
        PixelFormat::RGB8_SRGB,
        PixelFormat::BGRA8_SRGB
            .with_alpha(AlphaMode::Opaque)
            .unwrap(),
    ];
    assert_eq!(
        zencodec::decode::negotiate_decode_target(
            &PixelFormat::RGB8_DISPLAY_P3,
            core::slice::from_ref(&bgra8_p3),
            &opaque_only,
            SampleClaims::NONE,
            DecodeNegotiationPolicy::LosslessOnly,
        ),
        Some(bgra8_p3.clone().with_alpha(AlphaMode::Opaque).unwrap())
    );
    assert_eq!(
        zencodec::decode::negotiate_decode_target(
            &PixelFormat::RGBA8_DISPLAY_P3,
            core::slice::from_ref(&bgra8_p3),
            &opaque_only,
            SampleClaims::NONE,
            DecodeNegotiationPolicy::LosslessOnly,
        ),
        Some(bgra8_p3)
    );

    // 7. Native layout short-circuit preserves live alpha mode rather than
    // jumping to a lower-ranked layout.
    let premul_same = PixelFormat::RGBA8_SRGB
        .with_alpha(AlphaMode::Premultiplied)
        .unwrap();
    assert_eq!(
        zencodec::decode::negotiate_decode_target(
            &PixelFormat::RGBA8_SRGB,
            &[premul_same, PixelFormat::BGRA8_SRGB],
            &templates,
            SampleClaims::NONE,
            DecodeNegotiationPolicy::LosslessOnly,
        ),
        None
    );
}

#[test]
fn output_request_and_central_resolver_preserve_per_image_native_fidelity() {
    use zencodec::decode::{OutputRequest, resolve_output_request};
    use zencodec::operation::DecodeOptions;
    use zencodec::{Cicp, ColorState, ImageFormat, ImageInfo};
    use zenpixels::{ChannelOrder, ColorSpace, Primaries, SampleType, Transfer};

    let bgra16 = SampleLayout::new(SampleType::U16, ChannelOrder::Bgra);
    let available = [
        SampleLayout::RGB8,
        SampleLayout::RGBA8,
        SampleLayout::BGRA8,
        SampleLayout::BGRX8,
        SampleLayout::RGB16,
        bgra16,
    ];
    let layouts = [SampleLayout::BGRA8, bgra16];

    // 1. 8-bit sRGB RGB8 -> BGRA8_SRGB (Opaque).
    let got_8 = resolve_output_request(
        &PixelFormat::RGB8_SRGB,
        &OutputRequest::layouts(&layouts),
        &available,
        SampleClaims::NONE,
    )
    .unwrap();
    assert_eq!(got_8.layout(), SampleLayout::BGRA8);
    assert_eq!(got_8.alpha(), AlphaMode::Opaque);
    assert_eq!(got_8.primaries(), Some(Primaries::Bt709));

    // 2. 16-bit Display P3 RGB16 -> BGRA16 (Display P3, Opaque); never narrows to BGRA8!
    let p3_rgb16 = PixelFormat::new(
        SampleLayout::RGB16,
        ColorSpace::rgb_full(Primaries::DisplayP3, Transfer::Srgb),
    )
    .unwrap();
    let got_16 = resolve_output_request(
        &p3_rgb16,
        &OutputRequest::layouts(&layouts),
        &available,
        SampleClaims::NONE,
    )
    .unwrap();
    assert_eq!(got_16.layout(), bgra16);
    assert_eq!(got_16.primaries(), Some(Primaries::DisplayP3));
    assert_eq!(got_16.alpha(), AlphaMode::Opaque);

    // 3. Float image -> falls back to native RGBAF32 when only 8/16-bit layouts offered.
    let f32_src = PixelFormat::new(SampleLayout::RGBAF32, ColorSpace::SRGB_ALPHA).unwrap();
    let got_f32 = resolve_output_request(
        &f32_src,
        &OutputRequest::layouts(&layouts),
        &available,
        SampleClaims::NONE,
    )
    .unwrap();
    assert_eq!(got_f32, f32_src);

    // 4. Native layout earlier in Layouts stops traversal (never displaced by later layout).
    let stop_at_native = resolve_output_request(
        &PixelFormat::RGB8_SRGB,
        &OutputRequest::layouts(&[SampleLayout::RGB8, SampleLayout::BGRA8]),
        &available,
        SampleClaims::NONE,
    )
    .unwrap();
    assert_eq!(stop_at_native, PixelFormat::RGB8_SRGB);

    // 5. Live alpha is never dropped unless all_opaque is proven.
    let straight = PixelFormat::RGBA8_SRGB;
    assert_eq!(
        resolve_output_request(
            &straight,
            &OutputRequest::layouts(&[SampleLayout::RGB8]),
            &available,
            SampleClaims::NONE,
        )
        .unwrap(),
        straight
    );
    let dropped_when_opaque = resolve_output_request(
        &straight,
        &OutputRequest::layouts(&[SampleLayout::RGB8]),
        &available,
        SampleClaims::NONE.with_all_opaque(true),
    )
    .unwrap();
    assert_eq!(dropped_when_opaque, PixelFormat::RGB8_SRGB);

    // 6. Untagged (withheld color): pure same-sample-type byte-order swizzle works,
    //    depth/float rescaling and relabelling as sRGB both fail!
    let u_rgb =
        PixelFormat::new(SampleLayout::RGB8, ColorSpace::untagged(3, AlphaMode::None)).unwrap();
    let u_bgra = resolve_output_request(
        &u_rgb,
        &OutputRequest::layouts(&[SampleLayout::BGRA8]),
        &available,
        SampleClaims::NONE,
    )
    .unwrap();
    assert_eq!(u_bgra.layout(), SampleLayout::BGRA8);
    assert_eq!(u_bgra.color(), &ColorSpace::untagged(4, AlphaMode::Opaque));

    // N1: Untagged depth or sample-type changes are never lossless.
    let u_rgb16 = PixelFormat::new(
        SampleLayout::RGB16,
        ColorSpace::untagged(3, AlphaMode::None),
    )
    .unwrap();
    let u_rgbf32 = PixelFormat::new(
        SampleLayout::RGBF32,
        ColorSpace::untagged(3, AlphaMode::None),
    )
    .unwrap();
    assert!(!zencodec::decode::can_represent_losslessly(
        &u_rgb,
        &u_rgb16,
        SampleClaims::NONE
    ));
    assert!(!zencodec::decode::can_represent_losslessly(
        &u_rgb,
        &u_rgbf32,
        SampleClaims::NONE
    ));
    let avail_wide = [
        SampleLayout::RGB8,
        SampleLayout::BGRA8,
        SampleLayout::RGB16,
        SampleLayout::RGBF32,
    ];
    assert_eq!(
        resolve_output_request(
            &u_rgb,
            &OutputRequest::layouts(&[SampleLayout::RGBF32, SampleLayout::RGB16]),
            &avail_wide,
            SampleClaims::NONE,
        )
        .unwrap(),
        u_rgb
    );
    assert!(
        resolve_output_request(
            &u_rgb,
            &OutputRequest::require(u_rgbf32),
            &avail_wide,
            SampleClaims::NONE,
        )
        .is_err()
    );

    assert!(
        resolve_output_request(
            &u_rgb,
            &OutputRequest::require(PixelFormat::BGRA8_SRGB),
            &available,
            SampleClaims::NONE,
        )
        .is_err()
    );
    assert_eq!(
        resolve_output_request(
            &u_rgb,
            &OutputRequest::require(u_bgra.clone()),
            &available,
            SampleClaims::NONE,
        )
        .unwrap(),
        u_bgra
    );

    // 7. Require: asymmetric opaque/straight alpha rule + exact/narrowing checks.
    let bgra_opaque = PixelFormat::new(
        SampleLayout::BGRA8,
        ColorSpace::SRGB.with_alpha(AlphaMode::Opaque),
    )
    .unwrap();
    let bgra_premul = PixelFormat::new(
        SampleLayout::BGRA8,
        ColorSpace::SRGB.with_alpha(AlphaMode::Premultiplied),
    )
    .unwrap();
    assert_eq!(
        resolve_output_request(
            &bgra_opaque,
            &OutputRequest::require(PixelFormat::BGRA8_SRGB),
            &[],
            SampleClaims::NONE,
        )
        .unwrap(),
        PixelFormat::BGRA8_SRGB
    );
    assert_eq!(
        resolve_output_request(
            &bgra_opaque,
            &OutputRequest::require(bgra_premul.clone()),
            &[],
            SampleClaims::NONE,
        )
        .unwrap(),
        bgra_premul
    );
    assert!(
        resolve_output_request(
            &PixelFormat::BGRA8_SRGB,
            &OutputRequest::require(bgra_opaque.clone()),
            &[],
            SampleClaims::NONE,
        )
        .is_err()
    );
    assert_eq!(
        resolve_output_request(
            &PixelFormat::BGRA8_SRGB,
            &OutputRequest::require(bgra_opaque.clone()),
            &[],
            SampleClaims::NONE.with_all_opaque(true),
        )
        .unwrap(),
        bgra_opaque
    );
    assert!(
        resolve_output_request(
            &PixelFormat::BGRA8_SRGB,
            &OutputRequest::require(bgra_premul.clone()),
            &available,
            SampleClaims::NONE,
        )
        .is_err()
    );
    assert!(
        resolve_output_request(
            &bgra_premul,
            &OutputRequest::require(PixelFormat::BGRA8_SRGB),
            &available,
            SampleClaims::NONE,
        )
        .is_err()
    );

    assert_eq!(
        resolve_output_request(
            &PixelFormat::RGB8_SRGB,
            &OutputRequest::require(got_8.clone()),
            &available,
            SampleClaims::NONE,
        )
        .unwrap(),
        got_8
    );
    assert!(
        resolve_output_request(
            &p3_rgb16,
            &OutputRequest::require(PixelFormat::RGBA8_SRGB),
            &available,
            SampleClaims::NONE,
        )
        .is_err()
    );
    assert!(
        resolve_output_request(
            &PixelFormat::RGB8_SRGB,
            &OutputRequest::require(PixelFormat::BGR8_SRGB),
            &available,
            SampleClaims::NONE,
        )
        .is_err()
    );

    // 8. DecodeOptions::with_output round-trips output_request().
    let opts = DecodeOptions::new().with_output(OutputRequest::layouts(&layouts));
    assert_eq!(
        opts.output_request(),
        Some(OutputRequest::Layouts(&layouts))
    );
    let req_opts = DecodeOptions::new().with_output(OutputRequest::require(PixelFormat::RGB8_SRGB));
    assert_eq!(
        req_opts.output_request(),
        Some(OutputRequest::Require(PixelFormat::RGB8_SRGB))
    );
    let legacy = DecodeOptions::new().prefer_pixel_formats([PixelFormat::RGB8_SRGB]);
    assert_eq!(legacy.output_request(), None);

    // 9. ImageInfo & OutputInfo derived ColorState + withhold_icc().
    let absent = ImageInfo::new(10, 10, ImageFormat::Png);
    assert_eq!(absent.color_state(), ColorState::Absent);

    // Direct field mutation never causes stale Described/Absent contradictions.
    let mut direct = absent.clone().with_icc_profile(vec![1, 2, 3, 4]);
    assert_eq!(direct.color_state(), ColorState::Described);
    direct.source_color.icc_profile = None;
    assert_eq!(direct.color_state(), ColorState::Absent);

    // withhold_icc() clears ICC and records Withheld when ICC is authoritative.
    let mut withheld = absent.clone().with_icc_profile(vec![1, 2, 3, 4]);
    withheld.withhold_icc();
    assert!(withheld.source_color.icc_profile.is_none());
    assert_eq!(withheld.color_state(), ColorState::Withheld);
    assert_ne!(absent, withheld);

    // When CICP is authoritative, withholding ICC keeps ColorState::Described.
    let mut cicp_auth = absent
        .clone()
        .with_cicp(Cicp::SRGB)
        .with_icc_profile(vec![1, 2, 3, 4])
        .with_color_authority(zencodec::decode::ColorAuthority::Cicp);
    cicp_auth.withhold_icc();
    assert!(cicp_auth.source_color.icc_profile.is_none());
    assert_eq!(cicp_auth.color_state(), ColorState::Described);

    // OutputInfo::color_state() + with_color_withheld().
    let out_desc = zencodec::decode::OutputInfo::full_decode(10, 10, PixelFormat::RGB8_SRGB);
    assert_eq!(out_desc.color_state(), ColorState::Described);
    let out_abs = zencodec::decode::OutputInfo::full_decode(10, 10, u_rgb);
    assert_eq!(out_abs.color_state(), ColorState::Absent);
    let out_wh = out_abs.with_color_withheld(true);
    assert_eq!(out_wh.color_state(), ColorState::Withheld);
}

#[test]
fn output_request_resolve_for_alpha_symmetry_and_coupled_linear_float() {
    use zencodec::decode::OutputRequest;
    use zenpixels::{
        AlphaMask, AlphaMode, ColorRule, ColorSpace, FormatClause, FormatSpec, Primaries,
        PrimariesMask, SampleLayout, Transfer, TransferMask,
    };

    // JPEG-like decoder spec: opaque-only U8 layouts (RGB8, BGRA8, BGRX8) + linear F32 RGB.
    const JPEG_U8_LAYOUTS: &[SampleLayout] =
        &[SampleLayout::RGB8, SampleLayout::BGRA8, SampleLayout::BGRX8];
    const JPEG_F32_LAYOUTS: &[SampleLayout] = &[SampleLayout::RGBF32, SampleLayout::RGBAF32];
    const JPEG_CLAUSES: &[FormatClause] = &[
        FormatClause::new(
            JPEG_U8_LAYOUTS,
            ColorRule::rgb(PrimariesMask::CICP_RGB, TransferMask::SRGB).with_icc(),
            AlphaMask::NO_LIVE_ALPHA,
        ),
        FormatClause::new(
            JPEG_F32_LAYOUTS,
            ColorRule::LINEAR_BT709,
            AlphaMask::NO_LIVE_ALPHA,
        ),
    ];
    let jpeg_spec = FormatSpec::from_static(JPEG_CLAUSES);

    // PNG/WebP/GIF-like decoder spec: STANDARD_ALPHA (NONE | STRAIGHT | UNDEFINED, no OPAQUE).
    const PNG_U8_LAYOUTS: &[SampleLayout] = &[
        SampleLayout::RGB8,
        SampleLayout::RGBA8,
        SampleLayout::BGRA8,
        SampleLayout::BGRX8,
    ];
    const PNG_CLAUSES: &[FormatClause] = &[FormatClause::new(
        PNG_U8_LAYOUTS,
        ColorRule::rgb(PrimariesMask::CICP_RGB, TransferMask::SRGB).with_icc(),
        AlphaMask::STANDARD_ALPHA,
    )];
    let png_spec = FormatSpec::from_static(PNG_CLAUSES);

    let bgra_opaque = PixelFormat::new(
        SampleLayout::BGRA8,
        ColorSpace::SRGB.with_alpha(AlphaMode::Opaque),
    )
    .unwrap();
    let bgra_premul = PixelFormat::new(
        SampleLayout::BGRA8,
        ColorSpace::SRGB.with_alpha(AlphaMode::Premultiplied),
    )
    .unwrap();
    let rgbf32_srgb = PixelFormat::new(SampleLayout::RGBF32, ColorSpace::SRGB).unwrap();
    let p3_rgb8 = PixelFormat::new(
        SampleLayout::RGB8,
        ColorSpace::rgb_full(Primaries::DisplayP3, Transfer::Srgb),
    )
    .unwrap();

    // 1. Native always returns source unchanged.
    assert_eq!(
        OutputRequest::Native
            .resolve_for(&PixelFormat::RGB8_SRGB, &jpeg_spec, SampleClaims::NONE)
            .unwrap(),
        PixelFormat::RGB8_SRGB
    );

    // 2. Opus Bug #3 direction A: Require(BGRA8_SRGB [Straight]) on JPEG (Opaque-only) -> Ok!
    assert_eq!(
        OutputRequest::require(PixelFormat::BGRA8_SRGB)
            .resolve_for(&PixelFormat::RGB8_SRGB, &jpeg_spec, SampleClaims::NONE)
            .unwrap(),
        PixelFormat::BGRA8_SRGB
    );
    // Also Premultiplied on opaque JPEG -> Ok via FillOpaqueThenRelabel!
    assert_eq!(
        OutputRequest::require(bgra_premul.clone())
            .resolve_for(&PixelFormat::RGB8_SRGB, &jpeg_spec, SampleClaims::NONE)
            .unwrap(),
        bgra_premul
    );

    // 3. Opus Bug #3 direction B: Require(BGRA8_SRGB_OPAQUE) on PNG/WebP/GIF (Straight-only):
    //    - With all_opaque on RGBA8_SRGB -> Ok!
    assert_eq!(
        OutputRequest::require(bgra_opaque.clone())
            .resolve_for(
                &PixelFormat::RGBA8_SRGB,
                &png_spec,
                SampleClaims::NONE.with_all_opaque(true),
            )
            .unwrap(),
        bgra_opaque
    );
    //    - From opaque RGB8_SRGB -> Ok!
    assert_eq!(
        OutputRequest::require(bgra_opaque.clone())
            .resolve_for(&PixelFormat::RGB8_SRGB, &png_spec, SampleClaims::NONE)
            .unwrap(),
        bgra_opaque
    );
    //    - On live-transparent RGBA8_SRGB WITHOUT all_opaque -> Err!
    assert!(
        OutputRequest::require(bgra_opaque.clone())
            .resolve_for(&PixelFormat::RGBA8_SRGB, &png_spec, SampleClaims::NONE)
            .is_err()
    );

    // 4. Coupled linear-float decode exit on JPEG:
    //    - Require(RGBF32_LINEAR) on sRGB JPEG -> Ok!
    assert_eq!(
        OutputRequest::require(PixelFormat::RGBF32_LINEAR)
            .resolve_for(&PixelFormat::RGB8_SRGB, &jpeg_spec, SampleClaims::NONE)
            .unwrap(),
        PixelFormat::RGBF32_LINEAR
    );
    //    - Require(RGBF32_SRGB) on JPEG -> Err (JPEG only decodes linear F32)!
    assert!(
        OutputRequest::require(rgbf32_srgb)
            .resolve_for(&PixelFormat::RGB8_SRGB, &jpeg_spec, SampleClaims::NONE)
            .is_err()
    );
    //    - Require(RGBF32_LINEAR [BT.709]) on Display P3 JPEG -> Err (no silent gamut loss)!
    assert!(
        OutputRequest::require(PixelFormat::RGBF32_LINEAR)
            .resolve_for(&p3_rgb8, &jpeg_spec, SampleClaims::NONE)
            .is_err()
    );

    // 5. Layouts resolution:
    //    - Layouts([BGRA8]) on JPEG RGB8 -> BGRA8_SRGB_OPAQUE.
    assert_eq!(
        OutputRequest::layouts(&[SampleLayout::BGRA8])
            .resolve_for(&PixelFormat::RGB8_SRGB, &jpeg_spec, SampleClaims::NONE)
            .unwrap(),
        bgra_opaque
    );
    //    - Layouts([BGRA8]) on PNG RGB8 (STANDARD_ALPHA) -> BGRA8_SRGB (Straight).
    assert_eq!(
        OutputRequest::layouts(&[SampleLayout::BGRA8])
            .resolve_for(&PixelFormat::RGB8_SRGB, &png_spec, SampleClaims::NONE)
            .unwrap(),
        PixelFormat::BGRA8_SRGB
    );
    //    - Layouts([RGBF32]) on JPEG RGB8 -> RGBF32_LINEAR (coupled linear float).
    assert_eq!(
        OutputRequest::layouts(&[SampleLayout::RGBF32])
            .resolve_for(&PixelFormat::RGB8_SRGB, &jpeg_spec, SampleClaims::NONE)
            .unwrap(),
        PixelFormat::RGBF32_LINEAR
    );
    //    - Layouts([RGB8, BGRA8]) on JPEG RGB8 -> stops at native RGB8_SRGB.
    assert_eq!(
        OutputRequest::layouts(&[SampleLayout::RGB8, SampleLayout::BGRA8])
            .resolve_for(&PixelFormat::RGB8_SRGB, &jpeg_spec, SampleClaims::NONE)
            .unwrap(),
        PixelFormat::RGB8_SRGB
    );
    //    - Layouts([RGB8]) on live-transparent PNG -> falls back to native RGBA8_SRGB.
    assert_eq!(
        OutputRequest::layouts(&[SampleLayout::RGB8])
            .resolve_for(&PixelFormat::RGBA8_SRGB, &png_spec, SampleClaims::NONE)
            .unwrap(),
        PixelFormat::RGBA8_SRGB
    );
    //    - Layouts([RGB8]) on all_opaque PNG -> RGB8_SRGB.
    assert_eq!(
        OutputRequest::layouts(&[SampleLayout::RGB8])
            .resolve_for(
                &PixelFormat::RGBA8_SRGB,
                &png_spec,
                SampleClaims::NONE.with_all_opaque(true),
            )
            .unwrap(),
        PixelFormat::RGB8_SRGB
    );
}

#[test]
fn format_spec_trait_defaults_and_operating_point_auto_population() {
    use std::borrow::Cow;
    use zencodec::decode::{
        Decode, DecodeJob, DecodeOutput, DecoderConfig, DynDecoderConfig, OutputInfo,
    };
    use zencodec::encode::{
        DecodeComplexity, DynEncoderConfig, EncodeDeclaration, EncodeJob, EncodeOutput,
        EncodeParams, EncodeParamsError, Encoder, EncoderConfig, OperatingPoint, Unsupported,
        enumerate_dyn_operating_points_with, enumerate_operating_points_with,
        select_dyn_encode_params, select_encode_params,
    };
    use zencodec::estimate::{ComputeEnvironment, ImageCharacteristics};
    use zencodec::{ImageFormat, ImageInfo, Metadata, ResourceLimits, UnsupportedOperation};
    use zenpixels::{AlphaMask, ColorRule, FormatClause, FormatSpec, PixelView};

    #[derive(Clone)]
    struct DefaultEnc;
    struct DefaultJob;
    struct DefaultInnerEnc;

    impl Encoder for DefaultInnerEnc {
        type Error = UnsupportedOperation;
        fn reject(op: UnsupportedOperation) -> Self::Error {
            op
        }
        fn encode(self, _: PixelView<'_>) -> Result<EncodeOutput, Self::Error> {
            Ok(EncodeOutput::new(Vec::new(), ImageFormat::Png))
        }
    }
    impl EncodeJob for DefaultJob {
        type Error = UnsupportedOperation;
        type Enc = DefaultInnerEnc;
        type RowEnc = Unsupported<Self::Error>;
        type AnimationFrameEnc = Unsupported<Self::Error>;
        fn with_pulse(self, _: zencodec::SharedPulse) -> Self {
            self
        }
        fn with_limits(self, _: ResourceLimits) -> Self {
            self
        }
        fn with_unfiltered_metadata(self, _: Metadata) -> Self {
            self
        }
        fn encoder(self) -> Result<Self::Enc, Self::Error> {
            Ok(DefaultInnerEnc)
        }
        fn row_encoder(self, _: &EncodeDeclaration) -> Result<Self::RowEnc, Self::Error> {
            Err(UnsupportedOperation::RowLevelEncode)
        }
        fn animation_frame_encoder(self) -> Result<Self::AnimationFrameEnc, Self::Error> {
            Err(UnsupportedOperation::AnimationEncode)
        }
    }
    impl EncoderConfig for DefaultEnc {
        type Error = UnsupportedOperation;
        type Job = DefaultJob;
        fn format() -> ImageFormat {
            ImageFormat::Png
        }
        fn supported_pixel_formats() -> &'static [PixelFormat] {
            static FMTS: &[PixelFormat] = &[PixelFormat::RGB8_SRGB, PixelFormat::RGBA8_SRGB];
            FMTS
        }
        fn job(self) -> Self::Job {
            DefaultJob
        }
    }

    // Custom codec that overrides `input_spec` and overrides `try_resolve_operating_point`
    // WITHOUT manually attaching `input_spec` (testing central auto-population!).
    const CUSTOM_LAYOUTS: &[SampleLayout] = &[SampleLayout::RGB8, SampleLayout::BGRA8];
    const CUSTOM_CLAUSES: &[FormatClause] = &[FormatClause::new(
        CUSTOM_LAYOUTS,
        ColorRule::SRGB,
        AlphaMask::NO_LIVE_ALPHA,
    )];

    #[derive(Clone)]
    struct CustomSpecEnc;
    impl EncoderConfig for CustomSpecEnc {
        type Error = UnsupportedOperation;
        type Job = DefaultJob;
        fn format() -> ImageFormat {
            ImageFormat::Jpeg
        }
        fn supported_pixel_formats() -> &'static [PixelFormat] {
            static FMTS: &[PixelFormat] = &[PixelFormat::RGB8_SRGB];
            FMTS
        }
        fn input_spec(&self) -> FormatSpec<'_> {
            FormatSpec::from_static(CUSTOM_CLAUSES)
        }
        fn try_resolve_operating_point(
            &self,
            _: &ImageCharacteristics,
        ) -> Result<OperatingPoint, EncodeParamsError> {
            // Deliberately omits `.with_input_spec(...)` — central helpers must populate it.
            Ok(OperatingPoint::new(DecodeComplexity::Normal).with_resolved_fingerprint(42))
        }
        fn job(self) -> Self::Job {
            DefaultJob
        }
    }

    #[derive(Clone)]
    struct DefaultDec;
    struct DefaultDecJob;
    struct DefaultDecInner;
    impl Decode for DefaultDecInner {
        type Error = UnsupportedOperation;
        fn decode(self) -> Result<DecodeOutput, Self::Error> {
            Err(UnsupportedOperation::RowLevelDecode)
        }
    }
    impl<'a> DecodeJob<'a> for DefaultDecJob {
        type Error = UnsupportedOperation;
        type Dec = DefaultDecInner;
        type StreamDec = Unsupported<Self::Error>;
        type AnimationFrameDec = Unsupported<Self::Error>;
        fn with_pulse(self, _: zencodec::SharedPulse) -> Self {
            self
        }
        fn with_limits(self, _: ResourceLimits) -> Self {
            self
        }
        fn probe(&self, _: &[u8]) -> Result<ImageInfo, Self::Error> {
            Ok(ImageInfo::new(1, 1, ImageFormat::Png))
        }
        fn output_info(&self, _: &[u8]) -> Result<OutputInfo, Self::Error> {
            Ok(OutputInfo::full_decode(1, 1, PixelFormat::RGB8_SRGB))
        }
        fn decoder(self, _: Cow<'a, [u8]>, _: &[PixelFormat]) -> Result<Self::Dec, Self::Error> {
            Ok(DefaultDecInner)
        }
        fn wrap_sink_error(_: zencodec::decode::SinkError) -> Self::Error {
            UnsupportedOperation::RowLevelDecode
        }
        fn streaming_decoder(
            self,
            _: Cow<'a, [u8]>,
            _: &[PixelFormat],
        ) -> Result<Self::StreamDec, Self::Error> {
            Err(UnsupportedOperation::RowLevelDecode)
        }
        fn animation_frame_decoder(
            self,
            _: Cow<'a, [u8]>,
            _: &[PixelFormat],
        ) -> Result<Self::AnimationFrameDec, Self::Error> {
            Err(UnsupportedOperation::AnimationDecode)
        }
    }
    impl DecoderConfig for DefaultDec {
        type Error = UnsupportedOperation;
        type Job<'a> = DefaultDecJob;
        fn formats() -> &'static [ImageFormat] {
            &[ImageFormat::Png]
        }
        fn supported_pixel_formats() -> &'static [PixelFormat] {
            static FMTS: &[PixelFormat] = &[PixelFormat::RGB8_SRGB];
            FMTS
        }
        fn job<'a>(self) -> Self::Job<'a> {
            DefaultDecJob
        }
    }

    // 1. Default input_spec / dyn_input_spec / output_spec / dyn_output_spec match supported_pixel_formats.
    let def_enc = DefaultEnc;
    assert_eq!(
        def_enc.input_spec(),
        FormatSpec::exact(<DefaultEnc as EncoderConfig>::supported_pixel_formats())
    );
    let dyn_def_enc: &dyn DynEncoderConfig = &def_enc;
    assert_eq!(dyn_def_enc.dyn_input_spec(), def_enc.input_spec());

    let def_dec = DefaultDec;
    assert_eq!(
        def_dec.output_spec(),
        FormatSpec::exact(<DefaultDec as DecoderConfig>::supported_pixel_formats())
    );
    let dyn_def_dec: &dyn DynDecoderConfig = &def_dec;
    assert_eq!(dyn_def_dec.dyn_output_spec(), def_dec.output_spec());

    // 2. OperatingPoint PartialEq includes input_spec.
    let expected_spec = FormatSpec::from_static(CUSTOM_CLAUSES);
    let p_none = OperatingPoint::new(DecodeComplexity::Normal);
    let p_some =
        OperatingPoint::new(DecodeComplexity::Normal).with_input_spec(expected_spec.clone());
    assert_eq!(p_none.input_spec(), None);
    assert_eq!(p_some.input_spec(), Some(&expected_spec));
    assert_ne!(p_none, p_some);

    // 3. Default try_resolve_operating_point attaches input_spec automatically.
    let img = ImageCharacteristics::new(16, 16, PixelFormat::RGB8_SRGB);
    let env = ComputeEnvironment::default();
    let def_op = def_enc.try_resolve_operating_point(&img).unwrap();
    assert_eq!(
        def_op.input_spec(),
        Some(&def_enc.input_spec().into_static())
    );

    // 4. Custom codec overriding try_resolve_operating_point WITHOUT setting input_spec
    //    still gets input_spec centrally attached across all 4 entry points!
    let custom = CustomSpecEnc;
    let dyn_custom: &dyn DynEncoderConfig = &custom;
    assert_eq!(dyn_custom.dyn_input_spec(), expected_spec);

    let op_with = custom
        .try_resolve_operating_point_with(&EncodeParams::new(), &img)
        .unwrap();
    assert_eq!(op_with.input_spec(), Some(&expected_spec));

    let dyn_op_with = dyn_custom
        .resolve_operating_point_with(&EncodeParams::new(), &img)
        .unwrap();
    assert_eq!(dyn_op_with.input_spec(), Some(&expected_spec));

    let sel =
        select_encode_params(&custom, &[EncodeParams::new()], &img, &env, None, None).unwrap();
    assert_eq!(sel.operating_point().input_spec(), Some(&expected_spec));

    let dyn_sel =
        select_dyn_encode_params(dyn_custom, &[EncodeParams::new()], &img, &env, None, None)
            .unwrap();
    assert_eq!(dyn_sel.operating_point().input_spec(), Some(&expected_spec));

    let enum_pts =
        enumerate_operating_points_with(&custom, &EncodeParams::new(), &img, &env, None, None)
            .unwrap();
    assert!(!enum_pts.is_empty());
    assert!(
        enum_pts
            .iter()
            .all(|c| c.operating_point().input_spec() == Some(&expected_spec))
    );

    let dyn_enum_pts = enumerate_dyn_operating_points_with(
        dyn_custom,
        &EncodeParams::new(),
        &img,
        &env,
        None,
        None,
    )
    .unwrap();
    assert!(!dyn_enum_pts.is_empty());
    assert!(
        dyn_enum_pts
            .iter()
            .all(|c| c.operating_point().input_spec() == Some(&expected_spec))
    );
}
