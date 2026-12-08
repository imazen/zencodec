//! A profile-aware color stage writes directly into admitted destination rows.
//! Auxiliary mapping/publication and true CMYK color arithmetic are separate.
use crate::{jxl_packaged_storage, jxl_tests::fixture};
use std::sync::Arc;
use zencodec::{
    collection::{Cause, Composition, ImageRequest},
    image::ImageOutput,
    source::{ReadAtShim, SliceReadAt},
    storage::{BudgetError, SharedStorage, StorageBudget},
};
use zenpixels::{ColorOrigin, SampleLayout, SampleType};
use zenpixels_convert::ResolvedSignaling;

#[cfg(feature = "cms_oracle")]
#[path = "jxl_color_oracle_tests.rs"]
mod oracle;

fn origin_for(pixels: &PixelView<'_>) -> ColorOrigin {
    if let Some(icc) = crate::image_items::color_icc(pixels.format().color()) {
        ColorOrigin::from_icc(Arc::from(icc))
    } else if let Ok(cicp) = pixels.format().color().project_cicp() {
        ColorOrigin::from_cicp(cicp)
    } else {
        ColorOrigin::assumed()
    }
}

/// Retain the complete native image only when samples AND current signaling
/// already satisfy the plan. Otherwise the caller still owns the source.
fn retain_identity(
    image: &ImageOutput,
    plan: &OutputPlan,
    origin: &ColorOrigin,
) -> Result<Option<(ImageOutput, ResolvedSignaling)>, Cause> {
    let signaling = plan.resolve_signaling(origin)?;
    let unchanged = image.with_pixels(|pixels| {
        if !plan.is_identity() || pixels.format() != plan.source_format() {
            return false;
        }
        signaling.icc() == origin.icc().map(|v| &**v) && signaling.cicp() == origin.cicp()
    })?;
    Ok(unchanged.then(|| (image.clone(), signaling)))
}

struct ColorStage {
    data: SharedStorage<u32>,
    width: u32,
    rows: u32,
    stride: usize,
    format: PixelFormat,
}
impl ColorStage {
    fn pixels(&self) -> PixelView<'_> {
        PixelView::new(
            bytemuck::cast_slice(self.data.as_slice()),
            self.width,
            self.rows,
            self.stride,
            &self.format,
        )
        .unwrap()
    }
}
impl zencodec::image::PackedImageOwner for ColorStage {
    fn pixels(&self) -> Result<PixelView<'_>, zencodec::At<zencodec::image::OutputError>> {
        Ok(ColorStage::pixels(self))
    }
}

// EXAMPLE: native_required_layout
use zencodec::At;
use zenpixels::{PeakSource, PixelFormat, PixelView};
use zenpixels_convert::{ConvertError, ConvertPolicy, OutputPlan, OutputSignaling};

fn plan_required_layout(
    source: &PixelView<'_>,
    required: &PixelFormat,
) -> Result<OutputPlan, At<ConvertError>> {
    // ANCHOR: native_required_layout
    OutputPlan::build(
        source.format(),
        required,
        &ConvertPolicy::lossless(),
        PeakSource::Measured,
        OutputSignaling::PreserveOrigin,
    )
    // END: native_required_layout
}
// END EXAMPLE: native_required_layout

fn identity(pixels: &PixelView<'_>) -> OutputPlan {
    plan_required_layout(pixels, pixels.format()).unwrap()
}

// A color-stage prototype, not a complete converted ImageOutput: a caller must
// still decide what to do with native auxiliary planes before publication.
fn convert(
    source: PixelView<'_>,
    plan: &OutputPlan,
    origin: &ColorOrigin,
    storage: &StorageBudget,
) -> Result<ColorStage, Cause> {
    if source.format() != plan.source_format() {
        return Err(Box::new(At::wrap(ConvertError::UnsupportedRoute)));
    }
    let _signaling = plan.resolve_signaling(origin)?;
    let row_plan = plan.build_row_plan(None)?;
    let format = plan.destination_format().clone();
    let (width, rows) = (source.width(), source.height());
    let bpp = format.layout().bytes_per_pixel();
    let stride = (width as usize)
        .checked_add(2)
        .and_then(|w| w.checked_mul(bpp))
        .ok_or(BudgetError::SizeOverflow)?;
    let bytes = stride
        .checked_mul(rows as usize)
        .ok_or(BudgetError::SizeOverflow)?;
    assert_eq!(bytes % 4, 0, "native fixture uses 32-bit channels");
    let mut data = storage.filled(bytes / 4, 0xa5a5_a5a5u32)?;
    let active = width as usize * bpp;
    for y in 0..rows {
        let offset = y as usize * stride;
        let dst_row =
            &mut bytemuck::cast_slice_mut::<u32, u8>(data.as_mut_slice())[offset..offset + active];
        row_plan.convert_row_at(y, source.row(y), dst_row, width)?;
    }
    Ok(ColorStage {
        data: data.freeze(),
        width,
        rows,
        stride,
        format,
    })
}

#[test]
fn native_output_plan_all_layers_write_exact_color_into_admitted_storage() {
    let mut total = 0;
    for name in [
        "conformance_test_images/cmyk_layers.jxl",
        "multiple_layers_noise_spline.jxl",
    ] {
        let bytes = fixture(name);
        let mut source = ReadAtShim(SliceReadAt::new(&bytes));
        let (codecs, input_pool) = jxl_packaged_storage::factories(64, 64);
        let mut images = jxl_packaged_storage::open_admitted(
            &codecs,
            &mut source,
            Composition::Uncomposited,
            64,
            &input_pool,
        )
        .unwrap();
        let mut cursor = images.images().unwrap();
        while let Some(id) = images.next(&mut cursor).unwrap() {
            let image = images.decode(&id, &ImageRequest::new()).unwrap();
            let output_pool = StorageBudget::new(256 * 1024 * 1024, 1);
            let color = image
                .with_pixels(|pixels| {
                    let plan = identity(&pixels);
                    let origin = origin_for(&pixels);
                    let color = convert(pixels.clone(), &plan, &origin, &output_pool).unwrap();
                    let view = color.pixels();
                    assert_ne!(
                        view.as_strided().expect("contiguous view").0.as_ptr(),
                        pixels.as_strided().expect("contiguous view").0.as_ptr()
                    );
                    assert_eq!(view.format(), pixels.format());
                    for y in 0..pixels.height() {
                        assert_eq!(view.row(y), pixels.row(y));
                        let active =
                            pixels.width() as usize * pixels.format().layout().bytes_per_pixel();
                        let all = bytemuck::cast_slice::<u32, u8>(color.data.as_slice());
                        assert!(
                            all[y as usize * color.stride + active
                                ..(y as usize + 1) * color.stride]
                                .iter()
                                .all(|b| *b == 0xa5)
                        );
                    }
                    color
                })
                .unwrap();
            jxl_packaged_storage::assert_charges(&input_pool, &[&image]);
            assert_eq!(
                (output_pool.reserved_bytes(), output_pool.reserved_objects()),
                (color.stride * color.rows as usize, 1)
            );
            drop(image);
            assert_eq!(
                (input_pool.reserved_bytes(), input_pool.reserved_objects()),
                (0, 0)
            );
            let held = color.data.clone();
            drop(color);
            assert_eq!(
                output_pool.reserved_bytes(),
                held.backing_allocation_bytes()
            );
            drop(held);
            assert_eq!(
                (output_pool.reserved_bytes(), output_pool.reserved_objects()),
                (0, 0)
            );
            total += 1;
        }
    }
    assert_eq!(total, 9);
}

#[test]
fn native_output_plan_admission_and_interpretation_refusal_release_destination() {
    let bytes = fixture("conformance_test_images/cmyk_layers.jxl");
    let mut source = ReadAtShim(SliceReadAt::new(&bytes));
    let (codecs, input_pool) = jxl_packaged_storage::factories(64, 64);
    let mut images = jxl_packaged_storage::open_admitted(
        &codecs,
        &mut source,
        Composition::Uncomposited,
        64,
        &input_pool,
    )
    .unwrap();
    let mut cursor = images.images().unwrap();
    let id = images.next(&mut cursor).unwrap().unwrap();
    let image = images.decode(&id, &ImageRequest::new()).unwrap();
    image
        .with_pixels(|pixels| {
            let plan = identity(&pixels);
            let origin = origin_for(&pixels);
            for pool in [
                StorageBudget::new(0, 1),
                StorageBudget::new(256 * 1024 * 1024, 0),
            ] {
                let error = convert(pixels.clone(), &plan, &origin, &pool)
                    .err()
                    .unwrap();
                assert!(zencodec::find_cause::<BudgetError>(error.as_ref()).is_some());
                assert_eq!((pool.reserved_bytes(), pool.reserved_objects()), (0, 0));
            }
            let pool = StorageBudget::new(256 * 1024 * 1024, 1);
            let changed_format = PixelFormat::new(
                pixels.format().layout(),
                zenpixels::ColorSpace::Cmyk {
                    inverted: true,
                    alpha: zenpixels::AlphaMode::None,
                    icc: None,
                },
            )
            .unwrap();
            let (bytes, stride) = pixels.as_strided().expect("contiguous view");
            let changed = PixelView::new(
                bytes,
                pixels.width(),
                pixels.height(),
                stride,
                &changed_format,
            )
            .unwrap();
            let error = convert(changed, &plan, &origin, &pool).err().unwrap();
            assert_eq!(
                zencodec::find_cause::<zenpixels_convert::ConvertError>(error.as_ref()),
                Some(&zenpixels_convert::ConvertError::UnsupportedRoute)
            );
            assert_eq!((pool.reserved_bytes(), pool.reserved_objects()), (0, 0));
            let color = convert(pixels, &plan, &origin, &pool).unwrap();
            assert_eq!(pool.reserved_objects(), 1);
            drop(color);
            assert_eq!((pool.reserved_bytes(), pool.reserved_objects()), (0, 0));
        })
        .unwrap();
    jxl_packaged_storage::assert_charges(&input_pool, &[&image]);
}

#[test]
fn native_output_plan_shared_pool_counts_source_and_destination_together() {
    let bytes = fixture("conformance_test_images/cmyk_layers.jxl");
    let decode = |pool: &StorageBudget| {
        let mut source = ReadAtShim(SliceReadAt::new(&bytes));
        let (codecs, _) = jxl_packaged_storage::factories(64, 64);
        let mut images = jxl_packaged_storage::open_admitted(
            &codecs,
            &mut source,
            Composition::Uncomposited,
            64,
            pool,
        )
        .unwrap();
        let mut cursor = images.images().unwrap();
        let id = images.next(&mut cursor).unwrap().unwrap();
        images
            .decode(&id, &ImageRequest::new())
            .unwrap()
            .into_output()
    };
    let measured = StorageBudget::new(256 * 1024 * 1024, 64);
    let source = decode(&measured);
    let native_bytes = measured.reserved_bytes();
    let native_objects = measured.reserved_objects();
    let extra = source
        .with_pixels(|pixels| {
            let plan = identity(&pixels);
            let origin = origin_for(&pixels);
            convert(pixels, &plan, &origin, &measured).unwrap()
        })
        .unwrap();
    let extra_bytes = extra.data.backing_allocation_bytes();
    drop(extra);
    drop(source);
    assert_eq!(
        (measured.reserved_bytes(), measured.reserved_objects()),
        (0, 0)
    );

    for sufficient in [false, true] {
        let capacity = native_bytes + if sufficient { extra_bytes } else { 0 };
        let pool = StorageBudget::new(capacity, native_objects + 1);
        let source = decode(&pool);
        let result = source
            .with_pixels(|pixels| {
                let plan = identity(&pixels);
                let origin = origin_for(&pixels);
                convert(pixels, &plan, &origin, &pool)
            })
            .unwrap();
        if sufficient {
            let color = result.unwrap();
            assert_eq!(
                (pool.reserved_bytes(), pool.reserved_objects()),
                (native_bytes + extra_bytes, native_objects + 1)
            );
            drop(source);
            assert_eq!(
                (pool.reserved_bytes(), pool.reserved_objects()),
                (extra_bytes, 1)
            );
            drop(color);
        } else {
            let error = result
                .err()
                .expect("source-only pool admitted another full color plane");
            assert!(zencodec::find_cause::<BudgetError>(error.as_ref()).is_some());
            jxl_packaged_storage::assert_charges(&pool, &[&source]);
            let (plan, origin) = source
                .with_pixels(|pixels| (identity(&pixels), origin_for(&pixels)))
                .unwrap();
            let (retained, _) = retain_identity(&source, &plan, &origin).unwrap().unwrap();
            drop(source);
            assert_eq!(pool.reserved_bytes(), native_bytes);
            jxl_packaged_storage::assert_charges(&pool, &[&retained]);
            drop(retained);
        }
        assert_eq!((pool.reserved_bytes(), pool.reserved_objects()), (0, 0));
    }
}

#[test]
fn native_output_plan_identity_retains_all_native_planes_and_last_owner_charge() {
    use crate::output_tests::mapped_planes;
    let mut total = 0;
    for name in [
        "conformance_test_images/cmyk_layers.jxl",
        "multiple_layers_noise_spline.jxl",
    ] {
        let bytes = fixture(name);
        let mut source = ReadAtShim(SliceReadAt::new(&bytes));
        let (codecs, pool) = jxl_packaged_storage::factories(64, 64);
        let mut images = jxl_packaged_storage::open_admitted(
            &codecs,
            &mut source,
            Composition::Uncomposited,
            64,
            &pool,
        )
        .unwrap();
        let mut cursor = images.images().unwrap();
        let mut held = Vec::new();
        let mut expected = Vec::new();
        while let Some(id) = images.next(&mut cursor).unwrap() {
            let image = images
                .decode(&id, &ImageRequest::new())
                .unwrap()
                .into_output();
            expected.push(mapped_planes(&image));
            let before = (pool.reserved_bytes(), pool.reserved_objects());
            let (plan, origin) = image
                .with_pixels(|pixels| (identity(&pixels), origin_for(&pixels)))
                .unwrap();
            let (retained, signaling) = retain_identity(&image, &plan, &origin).unwrap().unwrap();
            assert!(std::ptr::eq(
                image.interpretation(),
                retained.interpretation()
            ));
            let original_map = image.map().unwrap();
            let retained_map = retained.map().unwrap();
            assert_eq!(original_map.plane_count(), retained_map.plane_count());
            for index in 0..original_map.plane_count() {
                let original = original_map.plane(index).unwrap().unwrap();
                let retained = retained_map.plane(index).unwrap().unwrap();
                assert_eq!(original.meaning, retained.meaning);
                let zencodec::image::Row::Bytes(a) = original.samples.row(0).unwrap() else {
                    panic!("native F32 bytes")
                };
                let zencodec::image::Row::Bytes(b) = retained.samples.row(0).unwrap() else {
                    panic!("native F32 bytes")
                };
                assert_eq!(a.as_ptr(), b.as_ptr());
            }
            retained
                .with_pixels(|pixels| {
                    assert_eq!(
                        signaling.icc(),
                        crate::image_items::color_icc(pixels.format().color())
                    );
                    assert_eq!(signaling.cicp(), origin.cicp());
                })
                .unwrap();
            drop(original_map);
            drop(retained_map);
            drop(image);
            assert_eq!((pool.reserved_bytes(), pool.reserved_objects()), before);
            held.push(retained);
            total += 1;
        }
        drop(images);
        drop(bytes);
        drop(codecs);
        jxl_packaged_storage::assert_charges(&pool, &held.iter().collect::<Vec<_>>());
        for (image, samples) in held.iter().zip(expected) {
            assert_eq!(mapped_planes(image), samples);
        }
        drop(held);
        assert_eq!((pool.reserved_bytes(), pool.reserved_objects()), (0, 0));
    }
    assert_eq!(total, 9);
}

#[test]
fn native_output_plan_owner_retention_requires_matching_signaling_too() {
    use zencodec::image::{ImageGeometry, ImageInterpretation};
    use zenpixels::{Cicp, Orientation, PixelBuf, PixelRect as Rect};
    let pixels = PixelBuf::from_bytes(vec![7, 19, 121], 1, 1, PixelFormat::RGB8_SRGB).unwrap();
    let geometry = ImageGeometry {
        canvas_width: 1,
        canvas_height: 1,
        region: Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        },
    };
    let image = ImageOutput::packed(
        pixels,
        vec![],
        ImageInterpretation::packed(geometry, Orientation::Identity),
    )
    .unwrap();
    let origin = ColorOrigin::assumed();
    for format in [PixelFormat::RGB8_SRGB, PixelFormat::RGBA8_SRGB] {
        let plan = OutputPlan::build(
            &PixelFormat::RGB8_SRGB,
            &format,
            &ConvertPolicy::lossless(),
            PeakSource::Measured,
            OutputSignaling::CicpOnly,
        )
        .unwrap();
        image
            .with_pixels(|pixels| {
                let ready = plan.execute_view(pixels.clone(), &origin).unwrap();
                assert_eq!(plan.is_identity(), format == PixelFormat::RGB8_SRGB);
                if plan.is_identity() {
                    assert_eq!(
                        ready
                            .pixels()
                            .as_view()
                            .as_strided()
                            .expect("contiguous view")
                            .0
                            .as_ptr(),
                        pixels.as_strided().expect("contiguous view").0.as_ptr()
                    );
                    assert_eq!(ready.cicp(), Some(Cicp::SRGB));
                }
            })
            .unwrap();
        assert!(retain_identity(&image, &plan, &origin).unwrap().is_none());
        // Declining owner reuse must leave the original source available to the
        // conversion/relabeling adapter, with its original interpretation.
        image
            .with_pixels(|pixels| {
                assert_eq!(pixels.row(0), &[7, 19, 121]);
                assert_eq!(origin.cicp(), None);
            })
            .unwrap();
    }
}

#[test]
fn native_output_owner_keeps_auxiliaries_and_interpretation_through_color_replacement() {
    use zencodec::{
        image::{Row, Samples},
        operation::{ImageSummary, PolicySet, resolve_image},
    };
    let mut total = 0;
    for (name, view, count) in [
        (
            "conformance_test_images/cmyk_layers.jxl",
            Composition::Uncomposited,
            4,
        ),
        (
            "multiple_layers_noise_spline.jxl",
            Composition::Uncomposited,
            5,
        ),
        (
            "conformance_test_images/spot.jxl",
            Composition::Composited,
            1,
        ),
        ("extra_channels.jxl", Composition::Composited, 1),
    ] {
        let bytes = fixture(name);
        let mut source = ReadAtShim(SliceReadAt::new(&bytes));
        let (codecs, pool) = jxl_packaged_storage::factories(64, 64);
        let mut images =
            jxl_packaged_storage::open_admitted(&codecs, &mut source, view, 64, &pool).unwrap();
        let mut cursor = images.images().unwrap();
        for _ in 0..count {
            let id = images
                .next(&mut cursor)
                .unwrap()
                .expect("required native selection");
            let image = images
                .decode(&id, &ImageRequest::new())
                .unwrap()
                .into_output();
            let before = ImageSummary::new(&image);
            let input_charge = (pool.reserved_bytes(), pool.reserved_objects());
            let auxiliary_bytes = {
                let map = image.map().unwrap();
                (1..map.plane_count())
                    .map(|index| {
                        let plane = map.plane(index).unwrap().unwrap();
                        plane.samples.stride_bytes() * plane.samples.dimensions().1
                    })
                    .sum::<usize>()
            };
            let color_pool = StorageBudget::new(256 * 1024 * 1024, 1);
            let color = image
                .with_pixels(|pixels| {
                    let plan = identity(&pixels);
                    let origin = origin_for(&pixels);
                    convert(pixels, &plan, &origin, &color_pool).unwrap()
                })
                .unwrap();
            let original = image.clone();
            let replaced = image.replace_packed_color(color).unwrap();
            assert!(std::ptr::eq(
                original.interpretation(),
                replaced.interpretation()
            ));
            let after = ImageSummary::new(&replaced);
            assert_eq!(
                (
                    before.planes,
                    before.auxiliaries,
                    before.applied_spot_colors
                ),
                (after.planes, after.auxiliaries, after.applied_spot_colors)
            );
            {
                let a = original.map().unwrap();
                let b = replaced.map().unwrap();
                assert_eq!(a.plane_count(), b.plane_count());
                for index in 0..a.plane_count() {
                    let a = a.plane(index).unwrap().unwrap();
                    let b = b.plane(index).unwrap().unwrap();
                    assert_eq!(a.meaning, b.meaning);
                    assert_eq!(a.samples.dimensions(), b.samples.dimensions());
                    if let (Samples::Pixels(a), Samples::Pixels(b)) = (&a.samples, &b.samples) {
                        assert_eq!(a.format(), b.format());
                    }
                    for y in 0..a.samples.dimensions().1 {
                        let (Some(Row::Bytes(a)), Some(Row::Bytes(b))) =
                            (a.samples.row(y), b.samples.row(y))
                        else {
                            panic!()
                        };
                        assert_eq!(a, b);
                        assert_eq!(a.as_ptr() == b.as_ptr(), index != 0);
                    }
                }
            }
            assert_eq!(
                (pool.reserved_bytes(), pool.reserved_objects()),
                input_charge
            );
            drop(original);
            assert_eq!(
                (pool.reserved_bytes(), pool.reserved_objects()),
                (auxiliary_bytes, before.auxiliaries)
            );
            let published =
                resolve_image(replaced, &mut PolicySet::new(), Some(&zencodec::NoPulse)).unwrap();
            assert_eq!(color_pool.reserved_objects(), 1);
            drop(published);
            assert_eq!((pool.reserved_bytes(), pool.reserved_objects()), (0, 0));
            assert_eq!(
                (color_pool.reserved_bytes(), color_pool.reserved_objects()),
                (0, 0)
            );
            total += 1;
        }
    }
    assert_eq!(total, 11);
}

#[test]
fn native_output_owner_required_descriptor_preserves_premultiplication() {
    let bytes = fixture("conformance_test_images/alpha_premultiplied.jxl");
    let mut source = ReadAtShim(SliceReadAt::new(&bytes));
    let (codecs, pool) = jxl_packaged_storage::factories(64, 64);
    let mut images = jxl_packaged_storage::open_admitted(
        &codecs,
        &mut source,
        Composition::Composited,
        64,
        &pool,
    )
    .unwrap();
    let image = images
        .first_image(&ImageRequest::new())
        .unwrap()
        .unwrap()
        .into_output();
    let (plan, origin) = image
        .with_pixels(|pixels| (identity(&pixels), origin_for(&pixels)))
        .unwrap();
    let charged = (pool.reserved_bytes(), pool.reserved_objects());
    let (retained, signaling) = retain_identity(&image, &plan, &origin).unwrap().unwrap();
    assert_eq!(
        crate::output_tests::mapped_planes(&retained),
        crate::output_tests::mapped_planes(&image)
    );
    let expected_sig = plan.resolve_signaling(&origin).unwrap();
    assert_eq!(signaling.icc(), expected_sig.icc());
    assert_eq!(signaling.cicp(), expected_sig.cicp());
    assert_eq!((pool.reserved_bytes(), pool.reserved_objects()), charged);
    drop(retained);
    assert_eq!((pool.reserved_bytes(), pool.reserved_objects()), charged);
    let destination = StorageBudget::new(256 * 1024 * 1024, 1);
    let owner = image
        .with_pixels(|pixels| {
            assert_eq!(
                pixels.format().color().alpha(),
                zenpixels::AlphaMode::Premultiplied
            );
            let straight = PixelFormat::new(
                pixels.format().layout(),
                pixels
                    .format()
                    .color()
                    .clone()
                    .with_alpha(zenpixels::AlphaMode::Straight),
            )
            .unwrap();
            let straight_plan = OutputPlan::build(
                pixels.format(),
                &straight,
                &ConvertPolicy::lossless(),
                PeakSource::Measured,
                OutputSignaling::PreserveOrigin,
            )
            .unwrap();
            // Unpremultiplying arbitrary premultiplied pixels loses precision under lossless policy.
            let row_error = straight_plan.build_row_plan(None).unwrap_err();
            assert!(matches!(
                row_error.error(),
                zenpixels_convert::ConvertError::DepthReductionForbidden
            ));
            let exec_error = straight_plan
                .execute_view(pixels.clone(), &origin_for(&pixels))
                .unwrap_err();
            assert!(matches!(
                exec_error.error(),
                zenpixels_convert::ConvertError::DepthReductionForbidden
            ));
            assert_eq!(destination.reserved_bytes(), 0);
            let plan = identity(&pixels);
            let origin = origin_for(&pixels);
            let ready = plan.execute_view(pixels.clone(), &origin).unwrap();
            let borrowed = ready.pixels().as_view();
            assert_eq!(
                borrowed.as_strided().expect("contiguous view").0.as_ptr(),
                pixels.as_strided().expect("contiguous view").0.as_ptr()
            );
            assert_eq!(borrowed.format(), pixels.format());
            let color = convert(pixels.clone(), &plan, &origin, &destination).unwrap();
            for y in 0..pixels.height() {
                assert_eq!(color.pixels().row(y), pixels.row(y));
                let active = pixels.width() as usize * pixels.format().layout().bytes_per_pixel();
                assert!(
                    bytemuck::cast_slice::<u32, u8>(color.data.as_slice())
                        [y as usize * color.stride + active..(y as usize + 1) * color.stride]
                        .iter()
                        .all(|b| *b == 0xa5)
                );
            }
            color
        })
        .unwrap();
    let original = image.clone();
    let derived = image.replace_packed_color(owner).unwrap();
    assert_eq!(
        &crate::output_tests::mapped_planes(&original)[1..],
        &crate::output_tests::mapped_planes(&derived)[1..]
    );
    original
        .with_pixels(|a| {
            derived
                .with_pixels(|b| {
                    assert_eq!(a.format(), b.format());
                    for y in 0..a.height() {
                        assert_eq!(a.row(y), b.row(y));
                    }
                })
                .unwrap()
        })
        .unwrap();
    drop(original);
    let retained = derived.clone();
    drop(derived);
    assert_eq!(destination.reserved_objects(), 1);
    drop(retained);
    assert_eq!(
        (destination.reserved_bytes(), destination.reserved_objects()),
        (0, 0)
    );
    assert_eq!((pool.reserved_bytes(), pool.reserved_objects()), (0, 0));
}

#[test]
fn native_output_plan_adding_alpha_preserves_native_color_bits_with_or_without_cms() {
    use zenpixels::{AlphaMode, ChannelOrder};
    use zenpixels_convert::{CmsBackend, MoxCms};
    let bytes = fixture("conformance_test_images/animation_spline.jxl");
    let mut source = ReadAtShim(SliceReadAt::new(&bytes));
    let (codecs, pool) = jxl_packaged_storage::factories(64, 64);
    let mut images = jxl_packaged_storage::open_admitted(
        &codecs,
        &mut source,
        Composition::Composited,
        64,
        &pool,
    )
    .unwrap();
    let image = images
        .first_image(&ImageRequest::new())
        .unwrap()
        .unwrap()
        .into_output();
    image
        .with_pixels(|pixels| {
            assert_eq!(pixels.format().layout().sample(), SampleType::F32);
            assert_eq!(pixels.format().layout().order(), ChannelOrder::Rgb);
            let origin = origin_for(&pixels);
            let target = PixelFormat::new(
                SampleLayout::try_new(SampleType::F32, ChannelOrder::Rgba).unwrap(),
                pixels
                    .format()
                    .color()
                    .clone()
                    .with_alpha(AlphaMode::Straight),
            )
            .unwrap();
            for cms in [None, Some(Arc::new(MoxCms) as Arc<dyn CmsBackend>)] {
                let mut policy = ConvertPolicy::lossless();
                if let Some(backend) = cms {
                    policy = policy.with_cms(backend);
                }
                let plan = OutputPlan::build(
                    pixels.format(),
                    &target,
                    &policy,
                    PeakSource::Measured,
                    OutputSignaling::PreserveOrigin,
                )
                .unwrap();
                assert!(!plan.is_identity());
                let destination_pool = StorageBudget::new(256 * 1024 * 1024, 1);
                let color = convert(pixels.clone(), &plan, &origin, &destination_pool).unwrap();
                let view = color.pixels();
                assert_eq!(view.format(), &target);
                for y in 0..pixels.height() {
                    for (source, destination) in pixels
                        .row(y)
                        .as_chunks::<12>()
                        .0
                        .iter()
                        .zip(view.row(y).as_chunks::<16>().0.iter())
                    {
                        assert_eq!(
                            &destination[..12],
                            source,
                            "format-only conversion changed native RGB bits"
                        );
                        assert_eq!(&destination[12..], &1.0f32.to_ne_bytes());
                    }
                }
                drop(color);
                assert_eq!(
                    (
                        destination_pool.reserved_bytes(),
                        destination_pool.reserved_objects()
                    ),
                    (0, 0)
                );
            }
        })
        .unwrap();
}

#[derive(Debug)]
struct FailingCms {
    calls: Arc<std::sync::atomic::AtomicUsize>,
    unwind: bool,
}
impl zenpixels_convert::CmsBackend for FailingCms {
    fn build_transform(
        &self,
        _: &PixelFormat,
        _: &PixelFormat,
        _: Option<&dyn zencodec::Pulse>,
    ) -> Result<Arc<dyn zenpixels_convert::CmsTransform>, At<ConvertError>> {
        Ok(Arc::new(Self {
            calls: self.calls.clone(),
            unwind: self.unwind,
        }))
    }
}
impl zenpixels_convert::CmsTransform for FailingCms {
    fn transform_row(
        &self,
        _: &[u8],
        destination: &mut [u8],
        _: u32,
    ) -> Result<(), At<ConvertError>> {
        let row = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        destination.fill(0x33);
        if row == 2 {
            assert!(
                !self.unwind,
                "controlled CMS unwind after destination writes"
            );
            return Err(At::wrap(ConvertError::CmsBackendFailed));
        }
        Ok(())
    }
}

#[test]
fn native_output_plan_late_backend_failure_or_unwind_drops_unpublished_storage() {
    let bytes = fixture("conformance_test_images/cmyk_layers.jxl");
    let mut source = ReadAtShim(SliceReadAt::new(&bytes));
    let (codecs, input_pool) = jxl_packaged_storage::factories(64, 64);
    let mut images = jxl_packaged_storage::open_admitted(
        &codecs,
        &mut source,
        Composition::Uncomposited,
        64,
        &input_pool,
    )
    .unwrap();
    let mut cursor = images.images().unwrap();
    let id = images.next(&mut cursor).unwrap().unwrap();
    let image = images.decode(&id, &ImageRequest::new()).unwrap();
    image
        .with_pixels(|pixels| {
            let original = pixels.as_strided().expect("contiguous view").0.to_vec();
            let target = PixelFormat::new_const(SampleLayout::RGBF32, zenpixels::ColorSpace::SRGB);
            let origin = ColorOrigin::assumed();
            for unwind in [false, true] {
                let calls = Arc::default();
                let cms = Arc::new(FailingCms {
                    calls: Arc::clone(&calls),
                    unwind,
                });
                let policy = ConvertPolicy::lossless()
                    .with_gamut(zenpixels_convert::GamutPolicy::PreserveExtended)
                    .with_cms(cms);
                let plan = OutputPlan::build(
                    pixels.format(),
                    &target,
                    &policy,
                    PeakSource::Measured,
                    OutputSignaling::Strip,
                )
                .unwrap();
                let pool = StorageBudget::new(256 * 1024 * 1024, 1);
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    convert(pixels.clone(), &plan, &origin, &pool)
                }));
                if unwind {
                    assert!(result.is_err());
                } else {
                    let error = result.unwrap().err().expect("partial output was returned");
                    assert_eq!(
                        zencodec::find_cause::<ConvertError>(error.as_ref()),
                        Some(&ConvertError::CmsBackendFailed)
                    );
                }
                assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
                assert_eq!((pool.reserved_bytes(), pool.reserved_objects()), (0, 0));
                assert_eq!(pixels.as_strided().expect("contiguous view").0, original);
            }
        })
        .unwrap();
    jxl_packaged_storage::assert_charges(&input_pool, &[&image]);
}

#[test]
fn native_output_plan_exact_samples_never_require_a_cms() {
    let bytes = fixture("conformance_test_images/animation_spline.jxl");
    let mut source = ReadAtShim(SliceReadAt::new(&bytes));
    let (codecs, pool) = jxl_packaged_storage::factories(64, 64);
    let mut images = jxl_packaged_storage::open_admitted(
        &codecs,
        &mut source,
        Composition::Composited,
        64,
        &pool,
    )
    .unwrap();
    let image = images
        .first_image(&ImageRequest::new())
        .unwrap()
        .unwrap()
        .into_output();
    image
        .with_pixels(|pixels| {
            let origin = origin_for(&pixels);
            let identity = plan_required_layout(&pixels, pixels.format()).unwrap();
            let ready = identity.execute_view(pixels.clone(), &origin).unwrap();
            let borrowed = ready.pixels().as_view();
            assert_eq!(borrowed.row(0).as_ptr(), pixels.row(0).as_ptr());
            for row in 0..pixels.height() {
                assert_eq!(borrowed.row(row), pixels.row(row));
            }
            let output = PixelFormat::new(
                SampleLayout::try_new(SampleType::F32, zenpixels::ChannelOrder::Rgba).unwrap(),
                pixels
                    .format()
                    .color()
                    .clone()
                    .with_alpha(zenpixels::AlphaMode::Straight),
            )
            .unwrap();
            let expanded = plan_required_layout(&pixels, &output).unwrap();
            let storage = StorageBudget::new(256 * 1024 * 1024, 1);
            let converted = convert(pixels.clone(), &expanded, &origin, &storage).unwrap();
            let view = converted.pixels();
            for y in 0..pixels.height() {
                for (before, after) in pixels
                    .row(y)
                    .as_chunks::<12>()
                    .0
                    .iter()
                    .zip(view.row(y).as_chunks::<16>().0.iter())
                {
                    assert_eq!(before, &after[..12]);
                    assert_eq!(&after[12..], &1f32.to_ne_bytes());
                }
            }
            drop(converted);
            assert_eq!(
                (storage.reserved_bytes(), storage.reserved_objects()),
                (0, 0)
            );
        })
        .unwrap();
}
