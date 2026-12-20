//! A converted color owner composes with original auxiliary guards and charges.
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};
use zencodec::{
    At, PixelRect as Rect,
    frame::MapError,
    image::{
        Auxiliary, AuxiliaryGrid, AuxiliaryImageOwner, AuxiliaryKind, ColorContribution,
        ImageGeometry, ImageInterpretation, ImageOutput, Meaning, OutputError, PackedImageOwner,
        Samples, SourceSampleFormat, SpotPlaneError, ValueSlice, Values,
    },
    operation::{Decision, Decline, ImageSummary, PublicationOffer, Question, resolve_image},
    storage::{SharedStorage, StorageBudget},
};
use zenpixels::{ColorSpace, Orientation, PixelFormat, PixelView, SampleType};

#[derive(Debug)]
struct NativeMapFailure;
impl std::fmt::Display for NativeMapFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("private native mapping details")
    }
}
impl std::error::Error for NativeMapFailure {}

struct Owner {
    pixels: SharedStorage<u8>,
    auxiliary: Option<SharedStorage<u8>>,
    mode: Arc<AtomicU8>,
}
impl PackedImageOwner for Owner {
    fn pixels(&self) -> Result<PixelView<'_>, At<OutputError>> {
        let mode = self.mode.load(Ordering::SeqCst);
        let pixels = PixelView::new(
            self.pixels.as_slice(),
            if mode == 1 { 1 } else { 2 },
            2,
            9,
            if mode == 3 {
                use zenpixels_convert::icc_profiles::SynthesizedIcc;
                let SynthesizedIcc::Profile(profile) =
                    SynthesizedIcc::for_cicp(zencodec::Cicp::DISPLAY_P3)
                else {
                    panic!("expected a real RGB profile");
                };
                PixelFormat::new(
                    zenpixels::SampleLayout::RGB8,
                    ColorSpace::icc(
                        Arc::from(profile.as_ref()),
                        3,
                        zenpixels::AlphaMode::None,
                        zenpixels::RenderingIntent::RelativeColorimetric,
                    ),
                )
                .unwrap()
            } else {
                PixelFormat::RGB8_SRGB
            },
        )
        .unwrap();
        Ok(pixels)
    }
    fn auxiliary(&self, index: usize) -> Result<Option<ValueSlice<'_>>, At<OutputError>> {
        if self.mode.load(Ordering::SeqCst) == 2 {
            return Err(At::wrap(OutputError::Mapping(MapError::Backend(Box::new(
                At::wrap(NativeMapFailure).at_named("retained auxiliary mapping"),
            )))));
        }
        match (&self.auxiliary, index) {
            (Some(data), 0) => ValueSlice::new(data.as_slice(), 2, 2, 3, SampleType::U8).map(Some),
            _ => Ok(None),
        }
    }
}
fn owner(pool: &StorageBudget, extras: bool, fill: u8) -> (Owner, Arc<AtomicU8>) {
    let mode = Arc::new(AtomicU8::new(0));
    (
        Owner {
            pixels: pool.filled(18, fill).unwrap().freeze(),
            auxiliary: extras.then(|| pool.filled(6, 71).unwrap().freeze()),
            mode: mode.clone(),
        },
        mode,
    )
}
fn image(pool: &StorageBudget, extras: bool) -> (ImageOutput, Arc<AtomicU8>) {
    let (owner, mode) = owner(pool, extras, 7);
    (image_from(owner, extras), mode)
}
fn image_from(owner: impl PackedImageOwner + 'static, extras: bool) -> ImageOutput {
    let roles = if extras {
        vec![Auxiliary {
            kind: AuxiliaryKind::Depth,
            name: "source depth".to_owned(),
            source_sample_format: SourceSampleFormat::Integer {
                bits: 7,
                signed: false,
            },
            source_dim_shift: 0,
        }]
    } else {
        vec![]
    };
    let interpretation = ImageInterpretation::packed(
        ImageGeometry {
            canvas_width: 2,
            canvas_height: 2,
            region: Rect {
                x: 0,
                y: 0,
                width: 2,
                height: 2,
            },
        },
        Orientation::from_exif(1).unwrap(),
    );
    ImageOutput::from_packed_owner(owner, roles, interpretation).unwrap()
}
fn charges(pool: &StorageBudget) -> (usize, usize) {
    (pool.reserved_bytes(), pool.reserved_objects())
}

struct Separable {
    packed: Owner,
    retained: Arc<SeparateAuxiliary>,
    calls: Arc<AtomicU8>,
}
struct SeparateAuxiliary {
    values: SharedStorage<u8>,
    mode: Arc<AtomicU8>,
}
impl AuxiliaryImageOwner for SeparateAuxiliary {
    fn auxiliary(&self, index: usize) -> Result<Option<ValueSlice<'_>>, At<OutputError>> {
        if index != 0 {
            return Ok(None);
        }
        match self.mode.load(Ordering::SeqCst) {
            1 => Ok(None),
            2 => ValueSlice::new(self.values.as_slice(), 1, 2, 3, SampleType::U8).map(Some),
            3 => Err(At::wrap(OutputError::Mapping(MapError::Backend(Box::new(
                At::wrap(NativeMapFailure).at_named("separate auxiliary mapping"),
            ))))),
            _ => ValueSlice::new(self.values.as_slice(), 2, 2, 3, SampleType::U8).map(Some),
        }
    }
}
impl PackedImageOwner for Separable {
    fn pixels(&self) -> Result<PixelView<'_>, At<OutputError>> {
        self.packed.pixels()
    }
    fn auxiliary(&self, index: usize) -> Result<Option<ValueSlice<'_>>, At<OutputError>> {
        self.packed.auxiliary(index)
    }
    fn retain_auxiliaries(&self) -> Result<Option<Arc<dyn AuxiliaryImageOwner>>, At<OutputError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.retained.mode.load(Ordering::SeqCst) == 4 {
            return Err(At::wrap(OutputError::Mapping(MapError::Backend(Box::new(
                At::wrap(NativeMapFailure).at_named("retain separate auxiliary"),
            )))));
        }
        if self.retained.mode.load(Ordering::SeqCst) == 5 {
            panic!("controlled retain auxiliary unwind");
        }
        Ok(Some(self.retained.clone()))
    }
}
fn separable(pool: &StorageBudget) -> (ImageOutput, Arc<AtomicU8>, Arc<AtomicU8>) {
    let (owner, mode, calls) = separable_owner(pool);
    (image_from(owner, true), mode, calls)
}
fn separable_owner(pool: &StorageBudget) -> (Separable, Arc<AtomicU8>, Arc<AtomicU8>) {
    let (packed, _) = owner(pool, true, 7);
    let mode = Arc::new(AtomicU8::new(0));
    let calls = Arc::new(AtomicU8::new(0));
    let retained = Arc::new(SeparateAuxiliary {
        values: packed.auxiliary.as_ref().unwrap().clone(),
        mode: mode.clone(),
    });
    (
        Separable {
            packed,
            retained,
            calls: calls.clone(),
        },
        mode,
        calls,
    )
}

#[test]
fn separate_auxiliary_releases_old_color_but_respects_original_clones_and_repeated_replacement() {
    let pool = StorageBudget::new(60, 4);
    let (image, _, calls) = separable(&pool);
    let address = {
        let mapped = image.map().unwrap();
        let Samples::Values(values) = mapped.plane(1).unwrap().unwrap().samples else {
            panic!()
        };
        values.as_strided_bytes().as_ptr()
    };
    let original = image.clone();
    let (color, _) = owner(&pool, false, 19);
    let first = image.replace_packed_color(color).unwrap();
    assert_eq!(charges(&pool), (42, 3));
    drop(original);
    assert_eq!(charges(&pool), (24, 2)); // only the 6 auxiliary bytes remain
    let (color, _) = owner(&pool, false, 29);
    let last = first.replace_packed_color(color).unwrap();
    assert_eq!(charges(&pool), (24, 2));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let facts = ImageSummary::new(&last);
    assert_eq!((facts.planes, facts.auxiliaries), (2, 1));
    {
        let mapped = last.map().unwrap();
        assert_eq!(mapped.plane_count(), 2);
        assert!(mapped.plane(2).unwrap().is_none());
        assert!(mapped.plane(usize::MAX).unwrap().is_none());
        let plane = mapped.plane(1).unwrap().unwrap();
        assert!(matches!(
            plane.meaning,
            Meaning::Auxiliary(Auxiliary {
                kind: AuxiliaryKind::Depth,
                ..
            })
        ));
        let Samples::Values(values) = plane.samples else {
            panic!()
        };
        assert_eq!(values.as_strided_bytes().as_ptr(), address);
        assert_eq!(values.as_strided_bytes(), &[71; 6]);
    }
    let retained = last.clone();
    drop(last);
    assert_eq!(charges(&pool), (24, 2));
    drop(retained);
    assert_eq!(charges(&pool), (0, 0));
}

#[test]
fn separate_auxiliary_checks_retained_layout_and_preserves_hook_mapping_failures_and_unwind() {
    for failure in 1..=5 {
        let pool = StorageBudget::new(42, 3);
        let (image, mode, _) = separable(&pool);
        let original = image.clone();
        let (color, _) = owner(&pool, false, 19);
        mode.store(failure, Ordering::SeqCst);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            image.replace_packed_color(color)
        }));
        if failure == 5 {
            assert!(result.is_err());
        } else {
            let error = result
                .unwrap()
                .expect_err("invalid retained auxiliary was accepted");
            match failure {
                1 => assert!(matches!(error.error(), OutputError::MissingPlane)),
                2 => assert!(matches!(error.error(), OutputError::Geometry)),
                3 | 4 => {
                    let original =
                        zencodec::find_cause::<At<NativeMapFailure>>(error.as_ref()).unwrap();
                    assert!(original.full_trace().to_string().contains(if failure == 3 {
                        "separate auxiliary mapping"
                    } else {
                        "retain separate auxiliary"
                    }));
                    assert!(
                        !format!("{error:?} {error}").contains("private native mapping details")
                    );
                }
                _ => unreachable!(),
            }
        }
        assert_eq!(charges(&pool), (24, 2)); // independent original survives
        assert!(original.map().is_ok());
        drop(original);
        assert_eq!(charges(&pool), (0, 0));
    }
    let pool = StorageBudget::new(42, 3);
    let (image, mode, _) = separable(&pool);
    let (color, _) = owner(&pool, false, 19);
    let output = image.replace_packed_color(color).unwrap();
    for failure in 1..=3 {
        mode.store(failure, Ordering::SeqCst);
        let error = output
            .map()
            .err()
            .expect("changed retained mapping accepted");
        match failure {
            1 => assert!(matches!(error.error(), OutputError::MissingPlane)),
            2 => assert!(matches!(error.error(), OutputError::Geometry)),
            3 => assert!(zencodec::find_cause::<NativeMapFailure>(error.as_ref()).is_some()),
            _ => unreachable!(),
        }
    }
    drop(output);
    assert_eq!(charges(&pool), (0, 0));
}

#[test]
fn separate_auxiliary_hook_needs_declared_planes_and_valid_replacement_color() {
    for declares_auxiliaries in [false, true] {
        let pool = StorageBudget::new(42, 3);
        let (source, mode, calls) = separable_owner(&pool);
        let image = image_from(source, declares_auxiliaries);
        mode.store(5, Ordering::SeqCst); // any hook call would unwind
        let (color, color_mode) = owner(&pool, false, 19);
        if declares_auxiliaries {
            color_mode.store(1, Ordering::SeqCst);
            assert!(matches!(
                image.replace_packed_color(color).unwrap_err().error(),
                OutputError::Geometry
            ));
        } else {
            let output = image.replace_packed_color(color).unwrap();
            assert_eq!(output.map().unwrap().plane_count(), 1);
            assert_eq!(charges(&pool), (18, 1));
            drop(output);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(charges(&pool), (0, 0));
    }
}

#[test]
fn packed_color_replacement_retains_auxiliary_addresses_and_flattens_repeated_replacements() {
    let pool = StorageBudget::new(60, 4);
    let (source, _) = image(&pool, true);
    let (address, role) = {
        let map = source.map().unwrap();
        let plane = map.plane(1).unwrap().unwrap();
        let Samples::Values(values) = plane.samples else {
            panic!()
        };
        (values.as_strided_bytes().as_ptr(), plane.meaning.clone())
    };
    let (color, _) = owner(&pool, false, 19);
    let first = source.replace_packed_color(color).unwrap();
    assert_eq!(charges(&pool), (42, 3)); // original packed owner remains intact
    let (color, _) = owner(&pool, false, 29);
    assert_eq!(charges(&pool), (60, 4));
    let last = first.replace_packed_color(color).unwrap();
    assert_eq!(charges(&pool), (42, 3)); // intermediate color is gone
    let facts = ImageSummary::new(&last);
    assert_eq!((facts.planes, facts.auxiliaries), (2, 1));
    {
        let map = last.map().unwrap();
        assert_eq!(map.plane_count(), 2);
        let plane = map.plane(1).unwrap().unwrap();
        assert_eq!(*plane.meaning, role);
        let Samples::Values(values) = plane.samples else {
            panic!()
        };
        assert_eq!(values.as_strided_bytes().as_ptr(), address);
        assert_eq!(values.as_strided_bytes(), &[71; 6]);
        assert!(map.plane(2).unwrap().is_none());
        let plane = map.plane(0).unwrap().unwrap();
        assert_eq!(*plane.meaning, Meaning::Color);
        let Samples::Pixels(pixels) = plane.samples else {
            panic!()
        };
        assert_eq!(pixels.row(0), &[29; 6]);
        assert_eq!(pixels.row(1), &[29; 6]);
    }
    let retained = last.clone();
    drop(last);
    assert_eq!(charges(&pool), (42, 3));
    drop(retained);
    assert_eq!(charges(&pool), (0, 0));
}

#[test]
fn packed_color_replacement_without_auxiliaries_releases_source_payload() {
    let source_pool = StorageBudget::new(18, 1);
    let color_pool = StorageBudget::new(18, 1);
    let (source, _) = image(&source_pool, false);
    let (color, _) = owner(&color_pool, false, 19);
    let result = source.replace_packed_color(color).unwrap();
    assert_eq!(charges(&source_pool), (0, 0));
    assert_eq!(charges(&color_pool), (18, 1));
    assert_eq!(result.map().unwrap().plane_count(), 1);
    drop(result);
    assert_eq!(charges(&color_pool), (0, 0));
}

#[test]
fn packed_color_replacement_checks_both_owners_and_preserves_late_native_causes() {
    let source_pool = StorageBudget::new(24, 2);
    let color_pool = StorageBudget::new(18, 1);
    let (source, source_mode) = image(&source_pool, true);
    let source_clone = source.clone();
    let (color, mode) = owner(&color_pool, false, 19);
    mode.store(1, Ordering::SeqCst);
    let error = source.replace_packed_color(color).unwrap_err();
    assert!(matches!(error.error(), OutputError::Geometry));
    assert_eq!(charges(&color_pool), (0, 0));
    assert_eq!(charges(&source_pool), (24, 2));

    source_mode.store(2, Ordering::SeqCst);
    let (color, _) = owner(&color_pool, false, 19);
    let error = source_clone
        .clone()
        .replace_packed_color(color)
        .unwrap_err();
    assert!(zencodec::find_cause::<NativeMapFailure>(&error).is_some());
    assert_eq!(charges(&color_pool), (0, 0));
    source_mode.store(0, Ordering::SeqCst);
    let (color, mode) = owner(&color_pool, false, 19);
    let result = source_clone.replace_packed_color(color).unwrap();
    for (changed, geometry) in [(1, true), (3, false)] {
        mode.store(changed, Ordering::SeqCst);
        let error = result.map().err().unwrap();
        assert_eq!(matches!(error.error(), OutputError::Geometry), geometry);
        assert_eq!(
            matches!(error.error(), OutputError::Interpretation),
            !geometry
        );
    }
    mode.store(0, Ordering::SeqCst);
    source_mode.store(2, Ordering::SeqCst);
    let error = result.map().err().unwrap();
    let original = zencodec::find_cause::<At<NativeMapFailure>>(&error).unwrap();
    assert!(
        original
            .full_trace()
            .to_string()
            .contains("retained auxiliary mapping")
    );
    assert!(!format!("{error:?} {error}").contains("private native mapping details"));
    source_mode.store(0, Ordering::SeqCst);
    assert_eq!(result.map().unwrap().plane_count(), 2);
    drop(result);
    assert_eq!(charges(&source_pool), (0, 0));
    assert_eq!(charges(&color_pool), (0, 0));
}

#[test]
fn packed_color_replacement_remains_subject_to_publication_refusal_and_unwind() {
    let pool = StorageBudget::new(42, 3);
    for panic in [false, true] {
        let (source, _) = image(&pool, true);
        let (color, _) = owner(&pool, false, 19);
        let converted = source.replace_packed_color(color).unwrap();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            resolve_image(
                converted,
                &mut |question: Question<'_>| -> Result<Decision, At<NativeMapFailure>> {
                    let Question::Image {
                        image,
                        facts,
                        choices,
                    } = question
                    else {
                        panic!()
                    };
                    assert_eq!(facts.auxiliaries, 1);
                    assert_eq!(
                        *choices.first().unwrap().value(),
                        PublicationOffer::ReturnHeld
                    );
                    image
                        .with_pixels(|pixels| assert_eq!(pixels.row(0), &[19; 6]))
                        .unwrap();
                    assert!(!panic, "publication unwind control");
                    Ok(Decision::decline(Decline::ApplicationRule))
                },
                Some(&zencodec::NoPulse),
            )
        }));
        if panic {
            assert!(result.is_err());
        } else {
            let error = result.unwrap().unwrap_err();
            assert_eq!(
                zencodec::find_cause::<Decline>(&error),
                Some(&Decline::ApplicationRule)
            );
        }
        assert_eq!(charges(&pool), (0, 0));
    }
}

struct MultiAux {
    planes: [SharedStorage<u8>; 4],
}
impl AuxiliaryImageOwner for MultiAux {
    fn auxiliary(&self, index: usize) -> Result<Option<ValueSlice<'_>>, At<OutputError>> {
        let Some(buf) = self.planes.get(index) else {
            return Ok(None);
        };
        let grid = if index == 1 {
            AuxiliaryGrid::Unknown
        } else {
            AuxiliaryGrid::ColorSamples
        };
        ValueSlice::new(buf.as_slice(), 2, 2, 3, SampleType::U8).map(|v| Some(v.with_grid(grid)))
    }
}

struct MultiSpotOwner {
    pixels: SharedStorage<u8>,
    aux: Arc<MultiAux>,
    separable: bool,
    retain_calls: Arc<AtomicU8>,
}
impl PackedImageOwner for MultiSpotOwner {
    fn pixels(&self) -> Result<PixelView<'_>, At<OutputError>> {
        Ok(PixelView::new(self.pixels.as_slice(), 2, 2, 9, PixelFormat::RGB8_SRGB).unwrap())
    }
    fn auxiliary(&self, index: usize) -> Result<Option<ValueSlice<'_>>, At<OutputError>> {
        self.aux.auxiliary(index)
    }
    fn retain_auxiliaries(&self) -> Result<Option<Arc<dyn AuxiliaryImageOwner>>, At<OutputError>> {
        self.retain_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .separable
            .then(|| self.aux.clone() as Arc<dyn AuxiliaryImageOwner>))
    }
}

fn spot_roles() -> Vec<Auxiliary> {
    vec![
        Auxiliary {
            kind: AuxiliaryKind::SpotColor {
                linear_rgba: [0.9, 0.1, 0.2, 0.75],
                contribution: ColorContribution::Separate,
            },
            name: "private-spot-1".to_owned(),
            source_sample_format: SourceSampleFormat::Integer {
                bits: 8,
                signed: false,
            },
            source_dim_shift: 0,
        },
        Auxiliary {
            kind: AuxiliaryKind::Depth,
            name: "private-depth".to_owned(),
            source_sample_format: SourceSampleFormat::Integer {
                bits: 8,
                signed: false,
            },
            source_dim_shift: 1,
        },
        Auxiliary {
            kind: AuxiliaryKind::SpotColor {
                linear_rgba: [0.1, 0.8, 0.4, 0.5],
                contribution: ColorContribution::Separate,
            },
            name: "private-spot-2".to_owned(),
            source_sample_format: SourceSampleFormat::Float {
                bits: 16,
                exponent_bits: 5,
            },
            source_dim_shift: 0,
        },
        Auxiliary {
            kind: AuxiliaryKind::SpotColor {
                linear_rgba: [0.0, 0.2, 0.9, 1.0],
                contribution: ColorContribution::Applied,
            },
            name: "private-preapplied".to_owned(),
            source_sample_format: SourceSampleFormat::Integer {
                bits: 8,
                signed: false,
            },
            source_dim_shift: 0,
        },
    ]
}

fn multi_interp() -> ImageInterpretation {
    ImageInterpretation::packed(
        ImageGeometry {
            canvas_width: 2,
            canvas_height: 2,
            region: Rect {
                x: 0,
                y: 0,
                width: 2,
                height: 2,
            },
        },
        Orientation::Identity,
    )
}

fn assert_spot_contributions(
    image: &ImageOutput,
    expected_color_fill: u8,
    expected: [ColorContribution; 3],
    ptrs: [*const u8; 4],
    unselected_name_ptrs: (*const u8, *const u8),
) {
    let expected_applied = expected
        .iter()
        .filter(|&&c| c == ColorContribution::Applied)
        .count();
    let summary = ImageSummary::new(image);
    assert_eq!(
        (
            summary.planes,
            summary.auxiliaries,
            summary.applied_spot_colors
        ),
        (5, 4, expected_applied)
    );
    let mapped = image.map().unwrap();
    assert_eq!(mapped.plane_count(), 5);
    assert!(mapped.plane(5).unwrap().is_none());

    let p0 = mapped.plane(0).unwrap().unwrap();
    assert_eq!(*p0.meaning, Meaning::Color);
    let Samples::Pixels(px) = p0.samples else {
        panic!()
    };
    assert_eq!(px.row(0), &[expected_color_fill; 6]);

    let roles = spot_roles();
    for (aux_idx, &ptr) in ptrs.iter().enumerate() {
        let plane = mapped.plane(1 + aux_idx).unwrap().unwrap();
        let Samples::Values(vals) = plane.samples else {
            panic!()
        };
        assert_eq!(vals.as_strided_bytes().as_ptr(), ptr);
        assert_eq!(vals.as_strided_bytes(), &[40 + aux_idx as u8; 6]);
        let mut expected_role = roles[aux_idx].clone();
        if let (idx, AuxiliaryKind::SpotColor { contribution, .. }) =
            (aux_idx, &mut expected_role.kind)
        {
            *contribution = match idx {
                0 => expected[0],
                2 => expected[1],
                3 => expected[2],
                _ => unreachable!(),
            };
        }
        assert_eq!(*plane.meaning, Meaning::Auxiliary(expected_role));
        let Meaning::Auxiliary(actual_aux) = plane.meaning else {
            panic!()
        };
        // Unselected auxiliary names must remain borrowed from the original allocation.
        if aux_idx == 1 {
            assert_eq!(actual_aux.name.as_ptr(), unselected_name_ptrs.0);
        } else if aux_idx == 3 {
            assert_eq!(actual_aux.name.as_ptr(), unselected_name_ptrs.1);
        }
    }
}

#[test]
fn spot_applied_replacement_transitions_partial_and_subsequent_replacements_without_copying() {
    use zenpixels::PixelBuf;

    // Exercise `ImageOutput::packed` plus inseparable and separable `PackedImageOwner`s,
    // applying plane 3 first and plane 1 second, with and without a retained clone.
    for kind in 0..3 {
        for hold_intermediate_clone in [false, true] {
            let pool = StorageBudget::new(256, 16);
            let calls = Arc::new(AtomicU8::new(0));
            let original = if kind == 0 {
                let pixels =
                    PixelBuf::from_bytes(vec![11; 12], 2, 2, PixelFormat::RGB8_SRGB).unwrap();
                let extras = spot_roles()
                    .into_iter()
                    .enumerate()
                    .map(|(i, r)| {
                        let grid = if i == 1 {
                            AuxiliaryGrid::Unknown
                        } else {
                            AuxiliaryGrid::ColorSamples
                        };
                        let v = Values::new(vec![40 + i as u8; 6], 2, 2, 3, SampleType::U8)
                            .unwrap()
                            .with_grid(grid);
                        (r, v)
                    })
                    .collect();
                ImageOutput::packed(pixels, extras, multi_interp()).unwrap()
            } else {
                let separable = kind == 2;
                let src = MultiSpotOwner {
                    pixels: pool.filled(18, 11).unwrap().freeze(),
                    aux: Arc::new(MultiAux {
                        planes: core::array::from_fn(|i| {
                            pool.filled(6, 40 + i as u8).unwrap().freeze()
                        }),
                    }),
                    separable,
                    retain_calls: calls.clone(),
                };
                ImageOutput::from_packed_owner(src, spot_roles(), multi_interp()).unwrap()
            };

            let (ptrs, unselected_names) = {
                let mapped = original.map().unwrap();
                let ptrs: [*const u8; 4] = core::array::from_fn(|i| {
                    let Samples::Values(v) = mapped.plane(1 + i).unwrap().unwrap().samples else {
                        panic!()
                    };
                    v.as_strided_bytes().as_ptr()
                });
                let Meaning::Auxiliary(d) = mapped.plane(2).unwrap().unwrap().meaning else {
                    panic!()
                };
                let Meaning::Auxiliary(p) = mapped.plane(4).unwrap().unwrap().meaning else {
                    panic!()
                };
                (ptrs, (d.name.as_ptr(), p.name.as_ptr()))
            };

            if kind == 0 && !hold_intermediate_clone {
                let (color, _) = owner(&pool, false, 17);
                let both = original
                    .clone()
                    .replace_packed_color_with_applied_spots(color, &[3, 1])
                    .unwrap();
                assert_spot_contributions(
                    &both,
                    17,
                    [ColorContribution::Applied; 3],
                    ptrs,
                    unselected_names,
                );
            }

            let original_clone = original.clone();

            // 1. Partial spot application: mark mapped plane 3 Applied; leave plane 1 Separate.
            let (c1, _) = owner(&pool, false, 21);
            let pass1 = original
                .replace_packed_color_with_applied_spots(c1, &[3])
                .unwrap();
            assert_spot_contributions(
                &original_clone,
                11,
                [
                    ColorContribution::Separate,
                    ColorContribution::Separate,
                    ColorContribution::Applied,
                ],
                ptrs,
                unselected_names,
            );
            assert_spot_contributions(
                &pass1,
                21,
                [
                    ColorContribution::Separate,
                    ColorContribution::Applied,
                    ColorContribution::Applied,
                ],
                ptrs,
                unselected_names,
            );
            drop(original_clone);
            if kind == 2 {
                assert_eq!(charges(&pool), (42, 5));
            }

            // 2. Ordinary subsequent `replace_packed_color` preserves Applied state and drops c1.
            let (c2, _) = owner(&pool, false, 31);
            let converted = pass1.replace_packed_color(c2).unwrap();
            if kind == 2 {
                assert_eq!(charges(&pool), (42, 5));
                assert_eq!(calls.load(Ordering::SeqCst), 1);
            } else if kind == 1 {
                assert_eq!(charges(&pool), (60, 6));
            }
            assert_spot_contributions(
                &converted,
                31,
                [
                    ColorContribution::Separate,
                    ColorContribution::Applied,
                    ColorContribution::Applied,
                ],
                ptrs,
                unselected_names,
            );

            // A later pass can apply an earlier plane without changing an existing clone.
            let maybe_clone = hold_intermediate_clone.then(|| converted.clone());
            let (c3, _) = owner(&pool, false, 41);
            let pass2 = converted
                .replace_packed_color_with_applied_spots(c3, &[1])
                .unwrap();
            if let Some(ref kept) = maybe_clone {
                assert_spot_contributions(
                    kept,
                    31,
                    [
                        ColorContribution::Separate,
                        ColorContribution::Applied,
                        ColorContribution::Applied,
                    ],
                    ptrs,
                    unselected_names,
                );
            }
            assert_spot_contributions(
                &pass2,
                41,
                [
                    ColorContribution::Applied,
                    ColorContribution::Applied,
                    ColorContribution::Applied,
                ],
                ptrs,
                unselected_names,
            );
            drop(maybe_clone);
            if kind == 2 {
                assert_eq!(charges(&pool), (42, 5));
                assert_eq!(calls.load(Ordering::SeqCst), 1);
            } else if kind == 1 {
                assert_eq!(charges(&pool), (60, 6));
            }
            drop(pass2);
            assert_eq!(charges(&pool), (0, 0));
        }
    }
}

#[test]
fn spot_applied_replacement_rejects_invalid_planes_without_leaking_or_exposing_names() {
    let pool = StorageBudget::new(256, 16);
    let src = MultiSpotOwner {
        pixels: pool.filled(18, 11).unwrap().freeze(),
        aux: Arc::new(MultiAux {
            planes: core::array::from_fn(|i| pool.filled(6, 40 + i as u8).unwrap().freeze()),
        }),
        separable: true,
        retain_calls: Arc::new(AtomicU8::new(0)),
    };
    let base = ImageOutput::from_packed_owner(src, spot_roles(), multi_interp()).unwrap();
    let baseline_charges = charges(&pool);

    for (request, expected_plane, expected_reason) in [
        (&[0usize][..], 0, SpotPlaneError::NotSpotColor),
        (&[2][..], 2, SpotPlaneError::NotSpotColor),
        (&[1, 1, 1, 1, 1, 1][..], 1, SpotPlaneError::Duplicate),
        (&[5][..], 5, SpotPlaneError::Absent),
        (&[usize::MAX][..], usize::MAX, SpotPlaneError::Absent),
        (&[1, 1][..], 1, SpotPlaneError::Duplicate),
        (&[3, 1, 3][..], 3, SpotPlaneError::Duplicate),
        (&[4][..], 4, SpotPlaneError::AlreadyApplied),
    ] {
        let (color, _) = owner(&pool, false, 99);
        let err = base
            .clone()
            .replace_packed_color_with_applied_spots(color, request)
            .unwrap_err();
        assert!(
            matches!(
                err.error(),
                OutputError::SpotPlane { plane, reason }
                    if *plane == expected_plane && *reason == expected_reason
            ),
            "unexpected {err:?} for {request:?}"
        );
        let formatted = format!("{err:?} {err}");
        assert!(!formatted.contains("private-"));
        assert_eq!(charges(&pool), baseline_charges);
    }

    // Re-applying a plane applied in an earlier replacement is also rejected as AlreadyApplied.
    let (c1, _) = owner(&pool, false, 21);
    let applied_once = base
        .replace_packed_color_with_applied_spots(c1, &[1])
        .unwrap();
    let survivor = applied_once.clone();
    let (c2, _) = owner(&pool, false, 31);
    let err = applied_once
        .replace_packed_color_with_applied_spots(c2, &[1])
        .unwrap_err();
    assert!(matches!(
        err.error(),
        OutputError::SpotPlane {
            plane: 1,
            reason: SpotPlaneError::AlreadyApplied,
        }
    ));
    assert_eq!(ImageSummary::new(&survivor).applied_spot_colors, 2);
    drop(survivor);
    assert_eq!(charges(&pool), (0, 0));

    // Image without any auxiliaries rejects plane 0 as NotSpotColor and >=1 as Absent,
    // while accepting an empty slice `&[]` identically to `replace_packed_color`.
    let (no_aux, _) = image(&pool, false);
    for (req, expected_plane, expected_reason) in [
        (&[0usize][..], 0, SpotPlaneError::NotSpotColor),
        (&[1][..], 1, SpotPlaneError::Absent),
    ] {
        let (c, _) = owner(&pool, false, 55);
        let err = no_aux
            .clone()
            .replace_packed_color_with_applied_spots(c, req)
            .unwrap_err();
        assert!(matches!(
            err.error(),
            OutputError::SpotPlane { plane, reason }
                if *plane == expected_plane && *reason == expected_reason
        ));
    }
    let (c, _) = owner(&pool, false, 55);
    let empty_ok = no_aux
        .replace_packed_color_with_applied_spots(c, &[])
        .unwrap();
    assert_eq!(empty_ok.map().unwrap().plane_count(), 1);
    drop(empty_ok);
    assert_eq!(charges(&pool), (0, 0));
}
