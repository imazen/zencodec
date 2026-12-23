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
