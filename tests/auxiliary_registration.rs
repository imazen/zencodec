use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use zencodec::{
    At, PixelRect as Rect,
    image::{
        Auxiliary, AuxiliaryGrid, AuxiliaryImageOwner, AuxiliaryKind, ImageGeometry,
        ImageInterpretation, ImageOutput, OutputError, PackedImageOwner, Samples,
        SourceSampleFormat, ValueSlice, Values,
    },
};
use zenpixels::{Orientation, PixelBuf, PixelFormat, PixelView, SampleType};

struct Extra {
    bytes: [u8; 6],
    width: u32,
    aligned: Arc<AtomicBool>,
}
impl AuxiliaryImageOwner for Extra {
    fn auxiliary(&self, index: usize) -> Result<Option<ValueSlice<'_>>, At<OutputError>> {
        if index != 0 {
            return Ok(None);
        }
        ValueSlice::new(&self.bytes, self.width, 2, 3, SampleType::U8).map(|v| {
            Some(v.with_grid(if self.aligned.load(Ordering::SeqCst) {
                AuxiliaryGrid::ColorSamples
            } else {
                AuxiliaryGrid::Unknown
            }))
        })
    }
}
struct Owner {
    extra: Arc<Extra>,
    separate: bool,
}
impl PackedImageOwner for Owner {
    fn pixels(&self) -> Result<PixelView<'_>, At<OutputError>> {
        Ok(PixelView::new(&[3; 18], 2, 2, 9, &zenpixels::formats::RGB8_SRGB).unwrap())
    }
    fn auxiliary(&self, index: usize) -> Result<Option<ValueSlice<'_>>, At<OutputError>> {
        self.extra.auxiliary(index)
    }
    fn retain_auxiliaries(&self) -> Result<Option<Arc<dyn AuxiliaryImageOwner>>, At<OutputError>> {
        Ok(self
            .separate
            .then(|| self.extra.clone() as Arc<dyn AuxiliaryImageOwner>))
    }
}
fn role() -> Auxiliary {
    Auxiliary {
        kind: AuxiliaryKind::Depth,
        name: String::new(),
        source_sample_format: SourceSampleFormat::Integer {
            bits: 8,
            signed: false,
        },
        source_dim_shift: 0,
    }
}
fn interpretation() -> ImageInterpretation {
    ImageInterpretation::packed(
        ImageGeometry {
            canvas_width: 9,
            canvas_height: 12,
            region: Rect {
                x: 3,
                y: 7,
                width: 2,
                height: 2,
            },
        },
        Orientation::Identity,
    )
}
fn owner(width: u32, aligned: bool, separate: bool) -> (Owner, Arc<AtomicBool>) {
    let flag = Arc::new(AtomicBool::new(aligned));
    (
        Owner {
            extra: Arc::new(Extra {
                bytes: [17, 18, 99, 19, 20, 98],
                width,
                aligned: flag.clone(),
            }),
            separate,
        },
        flag,
    )
}
fn grid(image: &ImageOutput) -> AuxiliaryGrid {
    let map = image.map().unwrap();
    let plane = map.plane(1).unwrap().unwrap();
    let Samples::Values(values) = plane.samples else {
        panic!("auxiliary became color");
    };
    values.grid()
}

#[test]
fn matching_dimensions_and_source_reduction_never_infer_registration() {
    for width in [1, 2] {
        let (owner, _) = owner(width, false, false);
        let image = ImageOutput::from_packed_owner(owner, vec![role()], interpretation()).unwrap();
        assert_eq!(grid(&image), AuxiliaryGrid::Unknown);
        let values =
            Values::new(vec![17, 18, 99, 19, 20, 98], width, 2, 3, SampleType::U8).unwrap();
        assert_eq!(values.grid(), AuxiliaryGrid::Unknown);
        assert_eq!(values.as_slice().grid(), AuxiliaryGrid::Unknown);
        let pixels = PixelBuf::from_bytes(vec![3; 12], 2, 2, PixelFormat::RGB8_SRGB).unwrap();
        let image = ImageOutput::packed(pixels, vec![(role(), values)], interpretation()).unwrap();
        assert_eq!(grid(&image), AuxiliaryGrid::Unknown);
    }
}

#[test]
fn known_registration_checks_shape_for_owned_and_native_planes_without_copying() {
    for width in [1, 2] {
        let (owner, _) = owner(width, true, false);
        let address = owner.extra.bytes.as_ptr();
        let native = ImageOutput::from_packed_owner(owner, vec![role()], interpretation());
        let values = Values::new(vec![17, 18, 99, 19, 20, 98], width, 2, 3, SampleType::U8)
            .unwrap()
            .with_grid(AuxiliaryGrid::ColorSamples);
        let pixels = PixelBuf::from_bytes(vec![3; 12], 2, 2, PixelFormat::RGB8_SRGB).unwrap();
        let owned = ImageOutput::packed(pixels, vec![(role(), values)], interpretation());
        if width == 1 {
            for result in [native, owned] {
                assert!(matches!(
                    result.unwrap_err().error(),
                    OutputError::AuxiliaryGrid {
                        index: 0,
                        color_dimensions: (2, 2),
                        auxiliary_dimensions: (1, 2),
                        ..
                    }
                ));
            }
        } else {
            let native = native.unwrap();
            assert_eq!(grid(&native), AuxiliaryGrid::ColorSamples);
            assert_eq!(grid(&owned.unwrap()), AuxiliaryGrid::ColorSamples);
            let map = native.map().unwrap();
            let plane = map.plane(1).unwrap().unwrap();
            let Samples::Values(values) = plane.samples else {
                panic!();
            };
            assert_eq!(values.as_strided_bytes().as_ptr(), address);
            assert_eq!(values.as_strided_bytes(), &[17, 18, 99, 19, 20, 98]);
        }
    }
}

#[test]
fn registration_is_frozen_through_clones_and_both_color_replacement_owners() {
    for initially_aligned in [false, true] {
        for separate in [false, true] {
            let (source, flag) = owner(2, initially_aligned, separate);
            let original =
                ImageOutput::from_packed_owner(source, vec![role()], interpretation()).unwrap();
            let copy = original.clone();
            let (replacement, _) = owner(2, false, false);
            let replaced = original.replace_packed_color(replacement).unwrap();
            let expected = if initially_aligned {
                AuxiliaryGrid::ColorSamples
            } else {
                AuxiliaryGrid::Unknown
            };
            assert_eq!(grid(&copy), expected);
            assert_eq!(grid(&replaced), expected);
            flag.store(!initially_aligned, Ordering::SeqCst);
            for image in [&copy, &replaced] {
                let error = match image.map() {
                    Err(error) => error,
                    Ok(_) => panic!("changed auxiliary registration escaped"),
                };
                assert!(
                    matches!(error.error(), OutputError::AuxiliaryGrid { index: 0, expected: e, actual, .. } if *e == expected && *actual != expected)
                );
            }
        }
    }
}

#[test]
fn checked_gain_map_ingestion_uses_native_shape_depth_and_shared_orientation() {
    use zencodec::gainmap::{
        DecodedGainMap, GainMapChannels, GainMapColorSpace, GainMapComponent, GainMapInfo,
        GainMapIngestError, GainMapMetadata, SignedFraction, UnsignedFraction,
    };
    use zenpixels::{
        AlphaMode, BitPacking, ColorSpace, ImageBuf, Orientation, PixelBuf, PixelFormat,
        SampleLayout,
    };
    let spec = PixelFormat::new(
        SampleLayout::GRAY16
            .try_with_packing(BitPacking::U10_LSB)
            .unwrap(),
        ColorSpace::untagged(1, AlphaMode::None),
    )
    .unwrap();
    let comp = GainMapComponent::new(
        SignedFraction::ZERO,
        SignedFraction::try_new(2, 1).unwrap(),
        UnsignedFraction::ONE,
        SignedFraction::ONE_64TH,
        SignedFraction::ONE_64TH,
    )
    .unwrap();
    let params = GainMapMetadata::new(
        GainMapChannels::Shared(comp),
        UnsignedFraction::ZERO,
        UnsignedFraction::try_new(2, 1).unwrap(),
        GainMapColorSpace::Alternate,
    )
    .unwrap();
    let stale = GainMapInfo::new(params, 9, 11, 3)
        .with_alternate_cicp(zencodec::Cicp::new(12, 16, 0, true));
    let samples = PixelBuf::from_pod_bytes(vec![0u16, 1023], 2, 1, spec.clone()).unwrap();
    let map = DecodedGainMap::try_new(samples, stale.clone()).unwrap();
    assert_eq!(
        (
            map.metadata.width,
            map.metadata.height,
            map.metadata.channels,
            map.metadata.bit_depth
        ),
        (2, 1, 1, 10)
    );
    assert_eq!(
        map.metadata.alternate_cicp,
        Some(zencodec::Cicp::new(12, 16, 0, true))
    );
    let alternate = map
        .metadata
        .alternate_cicp
        .unwrap()
        .to_color_space(AlphaMode::None)
        .unwrap();
    let pair = ImageBuf::with_gain_map(
        PixelBuf::new(3, 2, PixelFormat::RGB8_SRGB).unwrap(),
        map.pixels,
        map.metadata.params,
        Some(alternate.clone()),
    )
    .unwrap()
    .with_orientation(Orientation::Rotate90);
    assert_eq!(pair.as_view().display_dimensions(), (2, 3));
    assert_eq!(pair.orientation(), Orientation::Rotate90);
    let gm = pair.gain_map().unwrap();
    assert_eq!(gm.alternate_color(), Some(&alternate));
    assert_eq!(
        gm.gain_map().as_packed().unwrap().row(0),
        [0u16.to_ne_bytes(), 1023u16.to_ne_bytes()].concat()
    );
    let parts = pair.into_parts();
    assert!(ImageBuf::from_parts(parts.0, parts.1).is_ok());
    assert!(zenpixels::GainMapMetadata::sdr_to_hdr_stops(2.0).is_some());
    assert!(zenpixels::GainMapMetadata::sdr_to_hdr_stops(f32::NAN).is_none());

    let rgba = PixelBuf::new(2, 1, PixelFormat::RGBA8_SRGB).unwrap();
    assert!(matches!(
        DecodedGainMap::try_new(rgba, stale.clone()),
        Err(GainMapIngestError::Layout)
    ));
    let unsupported = PixelFormat::new(
        SampleLayout::GRAY16
            .try_with_packing(BitPacking::lsb(9).unwrap())
            .unwrap(),
        spec.color().clone(),
    )
    .unwrap();
    let samples = PixelBuf::from_pod_bytes(vec![0u16, 511], 2, 1, unsupported).unwrap();
    assert!(matches!(
        DecodedGainMap::try_new(samples, stale),
        Err(GainMapIngestError::BitDepth)
    ));
}

#[test]
fn spot_coverage_and_render_state_agree_across_storage_owners() {
    use zencodec::{
        image::{
            ColorContribution::{Applied, Separate},
            Meaning, SpotColor,
        },
        operation::ImageSummary,
    };
    use zenpixels::{ColorSample, SpotInterpretation};
    let lab = Arc::new(ColorSample::lab_d50([60., -15., 70.]).unwrap());
    for contribution in [Applied, Separate] {
        let ink = SpotColor::plate(true, Some(lab.clone()), contribution);
        let aux = Auxiliary {
            kind: AuxiliaryKind::SpotColor(ink),
            name: "Ink".into(),
            ..role()
        };
        let pixels = PixelBuf::from_bytes(vec![3; 12], 2, 2, PixelFormat::RGB8_SRGB).unwrap();
        let samples = Values::new(vec![17, 18, 99, 19, 20, 98], 2, 2, 3, SampleType::U8).unwrap();
        let (owned, _) = owner(2, false, false);
        let (split, _) = owner(2, false, true);
        let (new_color, _) = owner(2, false, false);
        let replaced = ImageOutput::from_packed_owner(split, vec![aux.clone()], interpretation())
            .unwrap()
            .replace_packed_color(new_color)
            .unwrap();
        for image in [
            replaced,
            ImageOutput::packed(pixels, vec![(aux.clone(), samples)], interpretation()).unwrap(),
            ImageOutput::from_packed_owner(owned, vec![aux.clone()], interpretation()).unwrap(),
        ] {
            let summary = ImageSummary::new(&image);
            assert_eq!(
                summary.applied_spot_colors,
                usize::from(contribution == Applied)
            );
            assert_eq!(summary.auxiliaries, 1);
            let map = image.map().unwrap();
            let plane = map.plane(1).unwrap().unwrap();
            let Meaning::Auxiliary(role) = plane.meaning else {
                panic!()
            };
            assert_eq!(role, &aux);
            let AuxiliaryKind::SpotColor(spot) = &role.kind else {
                panic!()
            };
            let SpotInterpretation::Plate {
                alternate: Some(color),
                ..
            } = spot.interpretation()
            else {
                panic!()
            };
            assert!(Arc::ptr_eq(color, &lab));
            let Samples::Values(v) = plane.samples else {
                panic!()
            };
            assert_eq!(v.as_strided_bytes()[..5], [17, 18, 99, 19, 20]);
        }
    }
}
