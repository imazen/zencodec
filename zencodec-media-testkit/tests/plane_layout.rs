//! Public frame/image interchange must preserve per-plane interpretation and storage.
use std::sync::Arc;
use zencodec::{
    PixelRect as Rect,
    frame::{Frame, FrameGeometry, FrameInterpretation, FrameTiming, Presentation},
    operation::FrameSummary,
    plane::{PlanarLayout, PlaneBuf, PlaneFormat, PlaneRole, SampleStride},
    sample::{ChromaSiting, ChromaSubsampling, SampleEncoding},
};
use zencodec_media::frame::OwnedPlanes;
use zenpixels::{BitPacking, SampleType};

fn fmt_code(role: PlaneRole, storage: SampleType, bits: u8, shift: u8) -> PlaneFormat {
    let se = SampleEncoding::new(storage, bits, shift).unwrap();
    PlaneFormat::new(role, storage)
        .try_with_packing(se.to_bit_packing().unwrap())
        .unwrap()
}

fn make_frame(planes: Vec<PlaneBuf>, specs: &[PlaneFormat], sub: ChromaSubsampling) -> Frame {
    let layout = PlanarLayout::new(specs, sub, ChromaSiting::Unknown).unwrap();
    let owner = Arc::new(OwnedPlanes::new(planes));
    let has_alpha = layout.has_alpha();
    let mut interpretation = FrameInterpretation::new(FrameGeometry::full(3, 2), layout);
    if has_alpha {
        interpretation = interpretation.with_alpha_mode(zenpixels::AlphaMode::Straight);
    }
    Frame::new(
        owner,
        Arc::new(interpretation),
        FrameTiming::default(),
        Presentation::default(),
    )
}

#[test]
fn mixed_depth_alpha_keeps_native_words_and_no_false_uniform_depth() {
    let y = fmt_code(PlaneRole::Y, SampleType::U16, 10, 6);
    let a = fmt_code(PlaneRole::Alpha, SampleType::U8, 8, 0);
    let data = vec![
        0u16,
        512 << 6,
        1023 << 6,
        0xbeef,
        1 << 6,
        511 << 6,
        1022 << 6,
        0xdead,
    ];
    let pointer = data.as_ptr();
    let output = make_frame(
        vec![
            PlaneBuf::from_samples_strided(data, 3, 2, SampleStride(4), y).unwrap(),
            PlaneBuf::from_samples_strided(
                vec![0u8, 128, 255, 99, 1, 127, 254, 88],
                3,
                2,
                SampleStride(4),
                a,
            )
            .unwrap(),
        ],
        &[y, a],
        ChromaSubsampling::Mono,
    );
    assert_eq!(
        FrameSummary::new(output.interpretation(), output.timing()).encoding,
        None
    );
    let mapped = output.map().unwrap();
    let luma = mapped.plane(0).unwrap();
    let first = luma.row_as::<u16>(0).unwrap();
    assert_eq!(first.as_ptr(), pointer);
    let luma_codes = luma.as_code_plane(0).unwrap();
    assert_eq!(luma_codes.code(1, 0), Some(512));
    assert_eq!(luma_codes.code(2, 1), Some(1022));
    let alpha = mapped.plane(1).unwrap();
    assert_eq!(alpha.row(1), &[1, 127, 254]);
    assert_eq!(alpha.format(), a);
}

#[test]
fn float_mapping_keeps_excursions_and_nan_bits_without_conversion() {
    let f32_y = PlaneFormat::new(PlaneRole::Y, SampleType::F32);
    let payload_nan = f32::from_bits(0x7fc01234);
    let data = vec![
        -128.0f32,
        0.0,
        127.0,
        777.0,
        -129.0,
        128.0,
        payload_nan,
        0.0,
    ];
    let pointer = data.as_ptr();
    let output = make_frame(
        vec![PlaneBuf::from_samples_strided(data, 3, 2, SampleStride(4), f32_y).unwrap()],
        &[f32_y],
        ChromaSubsampling::Mono,
    );
    assert!(
        FrameSummary::new(output.interpretation(), output.timing())
            .encoding
            .is_none()
    );
    let mapped = output.map().unwrap();
    let plane = mapped.plane(0).unwrap();
    assert_eq!(plane.format(), f32_y);
    assert_eq!(plane.stride_bytes(), 16);
    assert_eq!(plane.row_as::<f32>(0).unwrap().as_ptr(), pointer);
    assert_eq!(
        plane
            .row_as::<f32>(1)
            .unwrap()
            .iter()
            .map(|x| x.to_bits())
            .collect::<Vec<_>>(),
        [
            (-129.0f32).to_bits(),
            128.0f32.to_bits(),
            payload_nan.to_bits()
        ]
    );
}

#[test]
fn odd_width_semiplanar_chroma_counts_components_and_retains_order() {
    for role in [PlaneRole::CbCr, PlaneRole::CrCb] {
        let y_fmt = PlaneFormat::new(PlaneRole::Y, SampleType::U8);
        let uv_fmt = PlaneFormat::new(role, SampleType::U8).with_subsampling_420();
        let output = make_frame(
            vec![
                PlaneBuf::from_samples(vec![0u8; 6], 3, 2, y_fmt).unwrap(),
                PlaneBuf::from_samples(vec![10u8, 20, 30, 40], 2, 1, uv_fmt).unwrap(),
            ],
            &[y_fmt, uv_fmt],
            ChromaSubsampling::Yuv420,
        );
        let mapped = output.map().unwrap();
        assert_eq!(output.interpretation().layout.planes()[1].role(), role);
        let chroma = mapped.plane(1).unwrap();
        assert_eq!((chroma.width(), chroma.height()), (2, 1));
        assert_eq!(role.components(), 2);
        assert_eq!(chroma.row(0), &[10, 20, 30, 40]);
    }
}

#[test]
fn per_plane_owner_format_contradiction_is_a_typed_refusal() {
    let actual = PlaneFormat::new(PlaneRole::Y, SampleType::U16)
        .try_with_packing(BitPacking::U10_LSB)
        .unwrap();
    let claimed = PlaneFormat::new(PlaneRole::Y, SampleType::U16)
        .try_with_packing(BitPacking::U12_LSB)
        .unwrap();
    let output = make_frame(
        vec![PlaneBuf::from_samples(vec![0u16; 6], 3, 2, actual).unwrap()],
        &[claimed],
        ChromaSubsampling::Mono,
    );
    let error = match output.map() {
        Err(error) => error,
        Ok(_) => panic!("must refuse contradiction"),
    };
    let zencodec::frame::MapError::Component {
        expected_format,
        actual_format,
        ..
    } = error
    else {
        panic!("typed component cause")
    };
    assert_eq!(expected_format, claimed);
    assert_eq!(actual_format, actual);
}

#[test]
fn policy_facts_distinguish_mixed_depth_and_plane_order() {
    let make = |bits, reversed| {
        let mut specs = [
            fmt_code(PlaneRole::Y, SampleType::U16, bits, 0),
            fmt_code(PlaneRole::Alpha, SampleType::U8, 8, 0),
        ];
        if reversed {
            specs.reverse();
        }
        let interpretation = FrameInterpretation::new(
            FrameGeometry::full(3, 2),
            PlanarLayout::new(&specs, ChromaSubsampling::Mono, ChromaSiting::Unknown).unwrap(),
        );
        zencodec::operation::FrameSummary::new(&interpretation, FrameTiming::default())
    };
    assert_eq!(make(10, false).encoding, None);
    assert_eq!(make(12, false).encoding, None);
    assert_ne!(make(10, false), make(12, false));
    assert_ne!(make(10, false), make(10, true));
}

#[test]
fn gray_renderer_refuses_alpha_only_before_writing() {
    use zencodec_media::adapt::{Gray8, RenderFrame};
    use zenpixels::PixelViewMut;
    let fmt = PlaneFormat::new(PlaneRole::Alpha, SampleType::U8);
    let frame = Frame::new(
        Arc::new(OwnedPlanes::new(vec![
            PlaneBuf::from_samples(vec![1u8, 2], 2, 1, fmt).unwrap(),
        ])),
        Arc::new(FrameInterpretation::new(
            FrameGeometry::full(2, 1),
            PlanarLayout::new(&[fmt], ChromaSubsampling::Mono, ChromaSiting::Unknown).unwrap(),
        )),
        FrameTiming::default(),
        Presentation::default(),
    );
    let mut bytes = [99u8; 2];
    let mut canvas =
        PixelViewMut::new(&mut bytes, 2, 1, 2, &zenpixels::formats::GRAY8_SRGB).unwrap();
    assert!(Gray8::default().render(&frame, &mut canvas).is_err());
    assert_eq!(bytes, [99, 99]);
}

#[test]
fn gray_renderer_rejects_range_transfer_and_crop_before_touching_destination() {
    use zencodec::frame::ColorClaim;
    use zencodec_media::adapt::{Gray8, RenderFrame};
    use zenpixels::{Cicp, PixelViewMut};
    let fmt = PlaneFormat::new(PlaneRole::Y, SampleType::U8);
    let samples = Arc::new(OwnedPlanes::new(vec![
        PlaneBuf::from_samples(vec![17u8, 223], 2, 1, fmt).unwrap(),
    ]));
    let layout = PlanarLayout::new(&[fmt], ChromaSubsampling::Mono, ChromaSiting::Unknown).unwrap();
    for (color, crop, success) in [
        (Cicp::SRGB, false, true),
        (Cicp::new(1, 13, 0, false), false, false),
        (Cicp::BT2100_PQ_YCBCR_FULL, false, false),
        (Cicp::SRGB, true, false),
    ] {
        let mut geometry = FrameGeometry::full(2, 1);
        if crop {
            geometry.crop = Rect {
                x: 1,
                y: 0,
                width: 1,
                height: 1,
            };
        }
        let interp = FrameInterpretation::new(geometry, layout).with_color(ColorClaim::new(
            Some(color),
            None,
            Some(color),
        ));
        let frame = Frame::new(
            samples.clone(),
            Arc::new(interp),
            FrameTiming::default(),
            Presentation::default(),
        );
        let mut bytes = [99; 2];
        let mut canvas =
            PixelViewMut::new(&mut bytes, 2, 1, 2, &zenpixels::formats::GRAY8_SRGB).unwrap();
        assert_eq!(
            Gray8::default().render(&frame, &mut canvas).is_ok(),
            success
        );
        assert_eq!(bytes, if success { [17, 223] } else { [99, 99] });
    }
}
