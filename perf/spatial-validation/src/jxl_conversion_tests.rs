//! Native CMYK carriage versus output conversion: qualify the public entry point.
use crate::{jxl_packaged_storage, jxl_tests::fixture};
use std::sync::Arc;
use zencodec::{
    collection::{Composition, ImageRequest},
    image::ImageOutput,
    source::{ReadAtShim, SliceReadAt},
    storage::StorageBudget,
};
use zenpixels::{
    AlphaMode, ChannelOrder, ColorOrigin, ColorSpace, PeakSource, PixelBuf, PixelFormat, PixelView,
};
use zenpixels_convert::{
    ConvertError, ConvertPolicy, GamutPolicy, MoxCms, OutputPlan, OutputSignaling,
};

fn native_cmyk(view: Composition) -> (ImageOutput, StorageBudget) {
    let bytes = fixture("conformance_test_images/cmyk_layers.jxl");
    let mut source = ReadAtShim(SliceReadAt::new(&bytes));
    let (codecs, storage) = jxl_packaged_storage::factories(64, 64);
    let mut images =
        jxl_packaged_storage::open_admitted(&codecs, &mut source, view, 64, &storage).unwrap();
    let mut cursor = images.images().unwrap();
    let id = images.next(&mut cursor).unwrap().unwrap();
    let image = images.decode(&id, &ImageRequest::new()).unwrap();
    (image.into_output(), storage)
}

/// Deliberately retain prefix, row padding and a suffix so a contiguous-only copy is caught.
fn stage_for_finalizer(pixels: PixelView<'_>) -> PixelBuf {
    let bpp = pixels.format().layout().bytes_per_pixel();
    let stride = (pixels.width() as usize + 2) * bpp;
    let mut buffer = PixelBuf::from_storage_parts(
        zenpixels::PixelStorage::from(vec![0xa5u8; bpp + stride * pixels.height() as usize + bpp]),
        bpp,
        pixels.width(),
        pixels.height(),
        stride,
        pixels.format().clone(),
    )
    .unwrap();
    for y in 0..pixels.height() {
        buffer
            .as_view_mut()
            .row_mut(y)
            .copy_from_slice(pixels.row(y));
    }
    buffer
}

fn icc(buffer: &PixelBuf) -> Arc<[u8]> {
    Arc::from(crate::image_items::color_icc(buffer.format().color()).unwrap())
}

#[test]
fn native_cmyk_finalization_identity_preserves_samples_and_current_profile() {
    let (image, storage) = native_cmyk(Composition::Uncomposited);
    let buffer = image.with_pixels(stage_for_finalizer).unwrap();
    assert_eq!(buffer.format().layout().order(), ChannelOrder::CmykInverted);
    assert!(matches!(
        buffer.format().color(),
        ColorSpace::Cmyk { inverted: true, .. }
    ));
    let profile = icc(&buffer);
    assert_eq!(&profile[16..20], b"CMYK");
    let origin = ColorOrigin::from_icc(profile.clone());
    let original = buffer
        .as_view()
        .as_strided()
        .expect("contiguous view")
        .0
        .to_vec();
    for signaling in [
        OutputSignaling::PreserveOrigin,
        OutputSignaling::ExplicitIcc(profile.clone()),
    ] {
        let plan = OutputPlan::build(
            buffer.format(),
            buffer.format(),
            &ConvertPolicy::lossless(),
            PeakSource::Measured,
            signaling,
        )
        .unwrap();
        let ready = plan.execute_view(buffer.as_view(), &origin).unwrap();
        let converted = ready.pixels().as_view();
        assert_eq!(converted.format(), buffer.format());
        assert_eq!(
            crate::image_items::color_icc(converted.format().color()),
            Some(profile.as_ref())
        );
        assert_eq!(ready.icc(), Some(profile.as_ref()));
        assert_eq!(ready.cicp(), None);
        for y in 0..converted.height() {
            assert_eq!(converted.row(y), buffer.as_view().row(y));
        }
        assert_eq!(
            buffer.as_view().as_strided().expect("contiguous view").0,
            original
        );
        jxl_packaged_storage::assert_charges(&storage, &[&image]);
    }
}

#[test]
fn native_cmyk_finalization_float_cmyk_requires_cms_and_policy() {
    let (image, storage) = native_cmyk(Composition::Uncomposited);
    let buffer = image.with_pixels(stage_for_finalizer).unwrap();
    let origin = ColorOrigin::from_icc(icc(&buffer));
    let original = buffer
        .as_view()
        .as_strided()
        .expect("contiguous view")
        .0
        .to_vec();
    let target = PixelFormat::new_const(zenpixels::SampleLayout::RGBF32, ColorSpace::SRGB);

    // Without a CMS, CMYK -> RGBF32 refuses with CmsRequired.
    let no_cms = OutputPlan::build(
        buffer.format(),
        &target,
        &ConvertPolicy::lossless().with_gamut(GamutPolicy::PreserveExtended),
        PeakSource::Measured,
        OutputSignaling::Auto,
    )
    .expect_err("CMYK conversion without CMS must fail with CmsRequired");
    assert!(
        matches!(no_cms.error(), ConvertError::CmsRequired),
        "{no_cms:?}"
    );
    assert_eq!(
        buffer.as_view().as_strided().expect("contiguous view").0,
        original
    );
    jxl_packaged_storage::assert_charges(&storage, &[&image]);

    // With MoxCms but GamutPolicy::Forbid, cross-profile gamut narrowing refuses.
    let forbid_gamut = OutputPlan::build(
        buffer.format(),
        &target,
        &ConvertPolicy::lossless()
            .with_gamut(GamutPolicy::Forbid)
            .with_cms(Arc::new(MoxCms)),
        PeakSource::Measured,
        OutputSignaling::Auto,
    )
    .expect_err("GamutPolicy::Forbid must reject cross-profile CMYK conversion");
    assert!(
        matches!(forbid_gamut.error(), ConvertError::GamutLossForbidden),
        "{forbid_gamut:?}"
    );
    assert_eq!(
        buffer.as_view().as_strided().expect("contiguous view").0,
        original
    );
    jxl_packaged_storage::assert_charges(&storage, &[&image]);

    // With MoxCms and PreserveExtended, zenpixels-convert 0.5 converts F32 inverted CMYK -> RGBF32 sRGB.
    let plan = OutputPlan::build(
        buffer.format(),
        &target,
        &ConvertPolicy::lossless()
            .with_gamut(GamutPolicy::PreserveExtended)
            .with_cms(Arc::new(MoxCms)),
        PeakSource::Measured,
        OutputSignaling::Auto,
    )
    .unwrap();
    let ready = plan.execute_view(buffer.as_view(), &origin).unwrap();
    let converted = ready.pixels().as_view();
    assert_eq!(converted.format(), &target);
    assert_eq!(ready.cicp(), Some(zenpixels::Cicp::SRGB));
    assert_eq!(ready.icc(), None);
    let mut nonzero = 0usize;
    for y in 0..converted.height() {
        for chunk in converted.row(y).as_chunks::<4>().0 {
            let value = f32::from_ne_bytes(*chunk);
            assert!(value.is_finite(), "non-finite CMYK->sRGB sample: {value}");
            nonzero += usize::from(value != 0.0);
        }
    }
    assert!(nonzero > 0, "CMYK->sRGB conversion produced all zeros");
    assert_eq!(
        buffer.as_view().as_strided().expect("contiguous view").0,
        original
    );
    jxl_packaged_storage::assert_charges(&storage, &[&image]);
}

#[test]
fn native_cmyk_finalization_copies_are_outside_the_decode_output_pool() {
    let (image, storage) = native_cmyk(Composition::Uncomposited);
    let original_address = image
        .with_pixels(|p| p.as_strided().expect("contiguous view").0.as_ptr() as usize)
        .unwrap();
    let buffer = image.with_pixels(stage_for_finalizer).unwrap();
    let staged_address = buffer
        .as_view()
        .as_strided()
        .expect("contiguous view")
        .0
        .as_ptr() as usize;
    let plan = OutputPlan::build(
        buffer.format(),
        buffer.format(),
        &ConvertPolicy::lossless(),
        PeakSource::Measured,
        OutputSignaling::PreserveOrigin,
    )
    .unwrap();
    let cloned = buffer
        .clone()
        .with_origin(ColorOrigin::from_icc(icc(&buffer)));
    let ready = plan.execute_buf(cloned).unwrap();
    let finalized_address = ready
        .pixels()
        .as_view()
        .as_strided()
        .expect("contiguous view")
        .0
        .as_ptr() as usize;
    assert_ne!(original_address, staged_address);
    assert_ne!(original_address, finalized_address);
    assert_ne!(staged_address, finalized_address);
    jxl_packaged_storage::assert_charges(&storage, &[&image]);
    drop(image);
    assert_eq!(
        (storage.reserved_bytes(), storage.reserved_objects()),
        (0, 0)
    );
    for y in 0..buffer.height() {
        assert_eq!(buffer.as_view().row(y), ready.pixels().as_view().row(y));
    }
}

#[test]
fn native_cmyk_finalization_origin_cannot_replace_missing_current_profile() {
    let (image, storage) = native_cmyk(Composition::Uncomposited);
    let buffer = image.with_pixels(stage_for_finalizer).unwrap();
    let origin = ColorOrigin::from_icc(icc(&buffer));
    let unprofiled_format = PixelFormat::new(
        buffer.format().layout(),
        ColorSpace::Cmyk {
            inverted: true,
            alpha: AlphaMode::None,
            icc: None,
        },
    )
    .unwrap();
    let width = buffer.width();
    let height = buffer.height();
    let stride = buffer.as_strided().expect("contiguous buffer").1;
    let mut unprofiled = PixelBuf::from_storage_parts(
        zenpixels::PixelStorage::from(vec![0xa5u8; stride * height as usize]),
        0,
        width,
        height,
        stride,
        unprofiled_format,
    )
    .unwrap();
    for y in 0..height {
        unprofiled
            .as_view_mut()
            .row_mut(y)
            .copy_from_slice(buffer.as_view().row(y));
    }
    let original = unprofiled
        .as_view()
        .as_strided()
        .expect("contiguous view")
        .0
        .to_vec();
    let policy = ConvertPolicy::lossless().with_cms(Arc::new(MoxCms));
    let error = OutputPlan::build(
        unprofiled.format(),
        unprofiled.format(),
        &policy,
        PeakSource::Measured,
        OutputSignaling::PreserveOrigin,
    )
    .and_then(|plan| plan.execute_view(unprofiled.as_view(), &origin))
    .expect_err("provenance is not the current sample interpretation");
    assert!(
        matches!(error.error(), ConvertError::OutputSignalingMismatch),
        "{error:?}"
    );
    assert_eq!(
        unprofiled
            .as_view()
            .as_strided()
            .expect("contiguous view")
            .0,
        original
    );
    jxl_packaged_storage::assert_charges(&storage, &[&image]);
}
