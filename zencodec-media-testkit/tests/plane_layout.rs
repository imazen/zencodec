//! Public frame/image interchange must preserve per-plane interpretation and storage.
use std::sync::Arc;
use zencodec::{
    PixelRect as Rect,
    frame::{AnyPlane, Frame, FrameGeometry, FrameInterpretation, FrameTiming, Presentation},
    operation::FrameSummary,
};
use zencodec::{
    plane::{FloatEncoding, PlanarLayout, Plane, PlaneEncoding, PlaneRole, PlaneSpec},
    sample::{ChromaSiting, ChromaSubsampling, CodePlane, SampleEncoding},
};
use zencodec_media::frame::{OwnedPlane, OwnedPlanes};
use zenpixels::SampleType;

fn code(storage: SampleType, bits: u8, shift: u8) -> PlaneEncoding {
    PlaneEncoding::Code(SampleEncoding::new(storage, bits, shift).unwrap())
}
fn make_frame(
    planes: Vec<(OwnedPlane, PlaneEncoding)>,
    specs: Vec<PlaneSpec>,
    sub: ChromaSubsampling,
) -> Frame {
    let layout = PlanarLayout::new(specs, sub, ChromaSiting::Unknown).unwrap();
    let owner = Arc::new(OwnedPlanes::from_encoded_planes(planes).unwrap());
    let has_alpha = layout.roles().any(|role| role == PlaneRole::Alpha);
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
    let y = code(SampleType::U16, 10, 6);
    let a = code(SampleType::U8, 8, 0);
    let data = vec![
        0u16,
        512 << 6,
        1023 << 6,
        0xbeef,
        1 << 6,
        511 << 6,
        1022 << 6,
    ];
    let pointer = data.as_ptr();
    let output = make_frame(
        vec![
            (OwnedPlane::U16(Plane::new(data, 3, 2, 4).unwrap()), y),
            (
                OwnedPlane::U8(Plane::new(vec![0, 128, 255, 99, 1, 127, 254], 3, 2, 4).unwrap()),
                a,
            ),
        ],
        vec![
            PlaneSpec::new(PlaneRole::Luma, y),
            PlaneSpec::new(PlaneRole::Alpha, a),
        ],
        ChromaSubsampling::Mono,
    );
    assert_eq!(
        FrameSummary::new(output.interpretation(), output.timing()).encoding,
        None
    );
    let mapped = output.map().unwrap();
    let AnyPlane::U16(luma) = mapped.plane(0).unwrap() else {
        panic!("u16 luma")
    };
    let first = luma.row(0).unwrap();
    assert_eq!(first.as_ptr(), pointer);
    let luma_codes = CodePlane::from_u16(
        luma.into_strided_samples(),
        luma.width(),
        luma.height(),
        luma.stride(),
        SampleEncoding::new(SampleType::U16, 10, 6).unwrap(),
    )
    .unwrap();
    assert_eq!(luma_codes.code(1, 0), Some(512));
    assert_eq!(luma_codes.code(2, 1), Some(1022));
    let AnyPlane::U8(alpha) = mapped.plane(1).unwrap() else {
        panic!("u8 alpha")
    };
    assert_eq!(alpha.row(1).unwrap(), &[1, 127, 254]);
    assert_eq!(mapped.encoding(1), Some(a));
}

#[test]
fn float_mapping_keeps_scale_offset_excursions_and_nan_bits_without_conversion() {
    let encoding = FloatEncoding::new(255.0, -128.0).unwrap();
    let e = PlaneEncoding::Float(encoding);
    let payload_nan = f32::from_bits(0x7fc01234);
    let data = vec![-128.0, 0.0, 127.0, 777.0, -129.0, 128.0, payload_nan];
    let pointer = data.as_ptr();
    let output = make_frame(
        vec![(OwnedPlane::F32(Plane::new(data, 3, 2, 4).unwrap()), e)],
        vec![PlaneSpec::new(PlaneRole::Luma, e)],
        ChromaSubsampling::Mono,
    );
    assert!(
        FrameSummary::new(output.interpretation(), output.timing())
            .encoding
            .is_none()
    );
    let mapped = output.map().unwrap();
    assert_eq!(mapped.encoding(0), Some(PlaneEncoding::Float(encoding)));
    let AnyPlane::F32(plane) = mapped.plane(0).unwrap() else {
        panic!("float plane")
    };
    assert_eq!(plane.stride() * size_of::<f32>(), 16);
    assert_eq!(plane.row(0).unwrap().as_ptr(), pointer);
    assert_eq!(
        plane
            .row(1)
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
        let e = code(SampleType::U8, 8, 0);
        let output = make_frame(
            vec![
                (OwnedPlane::U8(Plane::new(vec![0; 6], 3, 2, 3).unwrap()), e),
                (
                    OwnedPlane::U8(Plane::new(vec![10, 20, 30, 40], 4, 1, 4).unwrap()),
                    e,
                ),
            ],
            vec![PlaneSpec::new(PlaneRole::Luma, e), PlaneSpec::new(role, e)],
            ChromaSubsampling::Yuv420,
        );
        let mapped = output.map().unwrap();
        assert_eq!(output.interpretation().layout.planes()[1].role(), role);
        let AnyPlane::U8(chroma) = mapped.plane(1).unwrap() else {
            panic!("u8 chroma")
        };
        assert_eq!((chroma.width(), chroma.height()), (4, 1));
        assert_eq!(role.components(), 2);
        assert_eq!(chroma.row(0).unwrap(), &[10, 20, 30, 40]);
    }
}

#[test]
fn per_plane_owner_encoding_contradiction_is_a_typed_refusal() {
    let actual = code(SampleType::U16, 10, 0);
    let claimed = code(SampleType::U16, 12, 0);
    let output = make_frame(
        vec![(
            OwnedPlane::U16(Plane::new(vec![0; 6], 3, 2, 3).unwrap()),
            actual,
        )],
        vec![PlaneSpec::new(PlaneRole::Luma, claimed)],
        ChromaSubsampling::Mono,
    );
    let error = match output.map() {
        Err(error) => error,
        Ok(_) => panic!("must refuse contradiction"),
    };
    let zencodec::frame::MapError::Component {
        expected_encoding,
        actual_encoding,
        ..
    } = error
    else {
        panic!("typed component cause")
    };
    assert_eq!(expected_encoding, claimed);
    assert_eq!(actual_encoding, Some(actual));
}

#[test]
fn policy_facts_distinguish_mixed_depth_and_plane_order() {
    let make = |bits, reversed| {
        let mut specs = vec![
            PlaneSpec::new(PlaneRole::Luma, code(SampleType::U16, bits, 0)),
            PlaneSpec::new(PlaneRole::Alpha, code(SampleType::U8, 8, 0)),
        ];
        if reversed {
            specs.reverse();
        }
        let interpretation = FrameInterpretation::new(
            FrameGeometry::full(3, 2),
            PlanarLayout::new(specs, ChromaSubsampling::Mono, ChromaSiting::Unknown).unwrap(),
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
    let encoding = code(SampleType::U8, 8, 0);
    let frame = Frame::new(
        Arc::new(
            OwnedPlanes::from_encoded_planes(vec![(
                OwnedPlane::U8(Plane::new(vec![1, 2], 2, 1, 2).unwrap()),
                encoding,
            )])
            .unwrap(),
        ),
        Arc::new(FrameInterpretation::new(
            FrameGeometry::full(2, 1),
            PlanarLayout::new(
                vec![PlaneSpec::new(PlaneRole::Alpha, encoding)],
                ChromaSubsampling::Mono,
                ChromaSiting::Unknown,
            )
            .unwrap(),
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
    let encoding = code(SampleType::U8, 8, 0);
    let samples = Arc::new(
        OwnedPlanes::from_encoded_planes(vec![(
            OwnedPlane::U8(Plane::new(vec![17, 223], 2, 1, 2).unwrap()),
            encoding,
        )])
        .unwrap(),
    );
    let layout = PlanarLayout::new(
        vec![PlaneSpec::new(PlaneRole::Luma, encoding)],
        ChromaSubsampling::Mono,
        ChromaSiting::Unknown,
    )
    .unwrap();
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
        let interp = FrameInterpretation::new(geometry, layout.clone())
            .with_color(ColorClaim::new(Some(color), None, Some(color)));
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
