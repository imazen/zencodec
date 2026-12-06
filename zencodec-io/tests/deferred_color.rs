//! Explicit opt-in, final descriptor and fail-closed storage contracts.
use std::sync::Arc;
use zencodec::decode::{
    BatchMeta, DecodeRowSink, DeferredColorDelivery, OutputInfo, RowMetadata, RowStrip,
    StripDimensions,
};
use zencodec::{Cicp, ImageFormat, ImageInfo};
use zencodec_io::CollectSink;
use zenpixels::{
    ColorOrigin, ColorSpace, HdrMetadata, PixelFormat, Primaries, SampleClaims, SignalRange,
    Transfer,
};

fn provisional(format: &PixelFormat) -> PixelFormat {
    PixelFormat::new(
        format.layout(),
        format
            .color()
            .clone()
            .with_primaries(Primaries::Unknown)
            .with_transfer(Transfer::Unknown),
    )
    .unwrap()
}
fn info(w: u32, h: u32) -> ImageInfo {
    ImageInfo::new(w, h, ImageFormat::Jpeg)
}
fn start(w: u32, h: u32, format: &PixelFormat) -> CollectSink {
    let mut s = CollectSink::new().with_deferred_color().unwrap();
    assert!(
        s.begin_deferred_color(
            w,
            h,
            DeferredColorDelivery::Packed,
            provisional(format),
            &info(w, h)
        )
        .unwrap()
    );
    s
}
fn hidden(s: &CollectSink) {
    assert!(s.pixel_format().is_none());
    assert!(s.as_pixel_view().is_none());
    assert!(s.to_buffer().is_none());
    assert!(!s.finished());
}
fn fill(s: &mut CollectSink, w: u32, h: u32, format: &PixelFormat) {
    for y in 0..h {
        s.provide_next_buffer(RowStrip::new(y, w, 1), &provisional(format))
            .unwrap()
            .row_mut(0)
            .fill(37 + y as u8);
    }
}

#[test]
fn legacy_and_native_declines_have_no_effects_or_implicit_begin() {
    let p = provisional(&PixelFormat::RGB8_SRGB);
    let header = info(2, 3);
    for mut s in [
        CollectSink::new(),
        CollectSink::new().with_deferred_color().unwrap(),
    ] {
        assert!(
            !s.begin_deferred_color(
                2,
                3,
                DeferredColorDelivery::NativePlanar,
                p.clone(),
                &header
            )
            .unwrap()
        );
        assert!(s.bytes().is_empty());
        assert_eq!((s.width(), s.height()), (0, 0));
        assert!(s.pixel_format().is_none());
        // Ordinary lifecycle remains authoritative even on an opted-in instance.
        s.begin(2, 3, PixelFormat::RGB8_SRGB).unwrap();
        for y in 0..3 {
            s.provide_next_buffer(RowStrip::new(y, 2, 1), &PixelFormat::RGB8_SRGB)
                .unwrap();
        }
        s.finish().unwrap();
        assert_eq!(s.pixel_format(), Some(PixelFormat::RGB8_SRGB));
    }
    let mut s = CollectSink::new();
    assert!(
        !s.begin_deferred_color(2, 3, DeferredColorDelivery::Packed, p, &header)
            .unwrap()
    );
    assert!(s.bytes().is_empty());
}

#[test]
fn direct_loans_finalize_exact_formats_without_pixel_copy() {
    for final_format in [
        PixelFormat::RGB8_DISPLAY_P3,
        PixelFormat::RGB16_DISPLAY_P3,
        PixelFormat::RGBAF32_LINEAR,
        PixelFormat::GRAY8_SRGB,
    ] {
        let mut s = start(3, 2, &final_format);
        let address = s.bytes().as_ptr();
        hidden(&s);
        fill(&mut s, 3, 2, &final_format);
        let before = s.bytes().to_vec();
        hidden(&s);
        let source = info(3, 2).with_source_color(
            zencodec::decode::SourceColor::default().with_cicp(Cicp::DISPLAY_P3),
        );
        s.finish_deferred_color(
            &OutputInfo::full_decode(3, 2, final_format.clone()),
            &source,
        )
        .unwrap();
        assert_eq!(s.bytes(), before);
        assert_eq!(s.bytes().as_ptr(), address);
        assert_eq!(s.pixel_format(), Some(final_format.clone()));
        let output = s.into_buffer().unwrap();
        assert_eq!(output.as_view().row(0).as_ptr(), address);
        assert_eq!(output.format(), &final_format);
        assert_eq!(output.origin(), &source.source_color.color_origin());
    }
}

#[test]
fn borrowed_strided_rows_preserve_claims_hdr_and_final_icc_provenance() {
    let format = PixelFormat::RGB16_SRGB;
    let p = provisional(&format);
    let hdr = HdrMetadata::new(Some(zencodec::ContentLightLevel::new(1111, 227)), None);
    let claims = SampleClaims::NONE.with_depth(
        zencodec::sample::ExactDepth::new(zenpixels::SampleType::U16, SignalRange::Full, 5, 16)
            .unwrap(),
    );
    let mut bytes = [0xA5; 40];
    for y in 0..2 {
        for x in 0..6 {
            bytes[y * 20 + x * 2..y * 20 + x * 2 + 2].copy_from_slice(&2114u16.to_ne_bytes());
        }
    }
    let rows = zenpixels::PixelView::new(&bytes, 2, 2, 20, &p)
        .unwrap()
        .with_assumed_claims(claims)
        .with_hdr(hdr);
    let mut s = start(2, 2, &format);
    let address = s.bytes().as_ptr();
    // This helper neither negotiates nor completes the lifecycle.
    zencodec::helpers::copy_rows_to_sink(&mut s, BatchMeta::final_rows(0), &rows).unwrap();
    hidden(&s);
    let before = s.bytes().to_vec();
    let mut profile = vec![0; 132];
    profile[..4].copy_from_slice(&132u32.to_be_bytes());
    profile[12..16].copy_from_slice(b"mntr");
    profile[16..20].copy_from_slice(b"RGB ");
    profile[20..24].copy_from_slice(b"XYZ ");
    profile[36..40].copy_from_slice(b"acsp");
    let profile: Arc<[u8]> = profile.into();
    let final_format = PixelFormat::new(
        format.layout(),
        ColorSpace::from_icc(
            profile.clone(),
            format.color().alpha(),
            zenpixels::RenderingIntent::RelativeColorimetric,
        )
        .unwrap(),
    )
    .unwrap();
    let source = info(2, 2).with_source_color(
        zencodec::decode::SourceColor::default()
            .with_icc_profile(profile)
            .with_cicp(Cicp::DISPLAY_P3),
    );
    s.finish_deferred_color(
        &OutputInfo::full_decode(2, 2, final_format.clone()),
        &source,
    )
    .unwrap();
    let view = s.as_pixel_view().unwrap();
    assert_eq!(view.format(), &final_format);
    assert_eq!(view.attached_claims(), claims);
    assert_eq!(view.hdr(), hdr);
    assert_eq!(view.origin(), Some(&source.source_color.color_origin()));
    assert_eq!(s.bytes(), before);
    let output = s.into_buffer().unwrap();
    assert_eq!(output.as_view().row(0).as_ptr(), address);
    assert_eq!(output.attached_claims(), claims);
    assert_eq!(output.hdr(), hdr);
    assert_eq!(output.origin(), &source.source_color.color_origin());
    assert!(
        output
            .attached_claims()
            .depth
            .unwrap()
            .holds_for(&output.as_view())
            .unwrap()
    );
}

#[test]
fn invalid_final_physical_facts_poison_without_retagging_or_copying() {
    let base = PixelFormat::RGBA8_SRGB;
    let finals = [
        OutputInfo::full_decode(3, 2, base.clone()),
        OutputInfo::full_decode(2, 3, base.clone()),
        OutputInfo::full_decode(2, 2, PixelFormat::RGBA16_SRGB),
        OutputInfo::full_decode(
            2,
            2,
            base.clone()
                .with_alpha(zenpixels::AlphaMode::Premultiplied)
                .unwrap(),
        ),
        OutputInfo::full_decode(2, 2, base.clone().with_range(SignalRange::Narrow).unwrap()),
        OutputInfo::full_decode(2, 2, base.clone()).with_alpha(false),
    ];
    for output in finals {
        let mut s = start(2, 2, &base);
        fill(&mut s, 2, 2, &base);
        let before = s.bytes().to_vec();
        let address = s.bytes().as_ptr();
        assert!(s.finish_deferred_color(&output, &info(2, 2)).is_err());
        hidden(&s);
        assert_eq!(s.bytes(), before);
        assert_eq!(s.bytes().as_ptr(), address);
        assert!(
            s.finish_deferred_color(&OutputInfo::full_decode(2, 2, base.clone()), &info(2, 2))
                .is_err()
        );
        assert!(s.into_buffer().is_none());
    }
}

#[test]
fn missing_rows_cannot_be_repaired_after_failed_deferred_completion() {
    let f = PixelFormat::RGB8_SRGB;
    let mut s = start(2, 2, &f);
    s.provide_next_buffer(RowStrip::new(0, 2, 1), &provisional(&f))
        .unwrap();
    let o = OutputInfo::full_decode(2, 2, f.clone());
    assert!(s.finish_deferred_color(&o, &info(2, 2)).is_err());
    assert!(
        s.provide_next_buffer(RowStrip::new(1, 2, 1), &provisional(&f))
            .is_err()
    );
    hidden(&s);
    assert!(s.into_buffer().is_none());
}

#[test]
fn duplicate_starts_and_ordinary_finish_cannot_bypass_deferred_validation() {
    let f = PixelFormat::RGB8_SRGB;
    for misuse in 0..3 {
        let mut s = start(1, 1, &f);
        fill(&mut s, 1, 1, &f);
        match misuse {
            0 => assert!(s.begin(1, 1, f.clone()).is_err()),
            1 => assert!(
                s.begin_deferred_color(
                    1,
                    1,
                    DeferredColorDelivery::Packed,
                    provisional(&f),
                    &info(1, 1)
                )
                .is_err()
            ),
            _ => assert!(s.finish().is_err()),
        }
        hidden(&s);
        assert!(
            s.finish_deferred_color(&OutputInfo::full_decode(1, 1, f.clone()), &info(1, 1))
                .is_err()
        );
    }
    let mut s = start(1, 1, &f);
    fill(&mut s, 1, 1, &f);
    let o = OutputInfo::full_decode(1, 1, f.clone());
    s.finish_deferred_color(&o, &info(1, 1)).unwrap();
    assert!(s.finish_deferred_color(&o, &info(1, 1)).is_err());
    assert!(
        s.provide_next_buffer(RowStrip::new(0, 1, 1), &provisional(&f))
            .is_err()
    );
    hidden(&s);
}

#[test]
fn malformed_deferred_admission_is_terminal_and_allocation_overflow_is_fallible() {
    let f = PixelFormat::RGB8_SRGB;
    for (w, h, p) in [
        (1, 1, f.clone()),
        (
            u32::MAX,
            u32::MAX,
            provisional(&PixelFormat::RGBAF32_LINEAR),
        ),
    ] {
        let mut s = CollectSink::new().with_deferred_color().unwrap();
        assert!(
            s.begin_deferred_color(w, h, DeferredColorDelivery::Packed, p, &info(w, h))
                .is_err()
        );
        hidden(&s);
        assert!(s.bytes().is_empty());
        assert!(
            s.begin_deferred_color(
                1,
                1,
                DeferredColorDelivery::Packed,
                provisional(&f),
                &info(1, 1)
            )
            .is_err()
        );
    }
}

#[test]
fn unresolved_source_claims_and_wrong_row_descriptors_are_rejected() {
    let f = PixelFormat::RGB8_SRGB;
    for source_claim in [false, true] {
        let mut s = start(1, 1, &f);
        let mut metadata = RowMetadata::default();
        metadata.origin = Some(ColorOrigin::from_cicp(Cicp::DISPLAY_P3));
        let result = if source_claim {
            s.provide_buffer_with_metadata(
                BatchMeta::final_rows(0),
                StripDimensions::new(1, 1),
                &provisional(&f),
                &metadata,
            )
        } else {
            s.provide_next_buffer(RowStrip::new(0, 1, 1), &f)
        };
        assert!(result.is_err());
        drop(result);
        hidden(&s);
        assert!(
            s.finish_deferred_color(&OutputInfo::full_decode(1, 1, f.clone()), &info(1, 1))
                .is_err()
        );
    }
}

#[test]
fn reset_reuses_storage_and_clears_failed_and_finished_color_states() {
    let f = PixelFormat::RGB8_SRGB;
    let mut s = start(3, 2, &f);
    assert!(s.finish().is_err());
    assert!(s.with_deferred_color().is_err());
    let mut s = start(3, 2, &f);
    let address2 = s.bytes().as_ptr();
    for fail in [true, false] {
        if fail {
            assert!(s.finish().is_err());
        }
        s.reset_reusing_storage();
        assert!(
            s.begin_deferred_color(
                2,
                1,
                DeferredColorDelivery::Packed,
                provisional(&f),
                &info(2, 1)
            )
            .unwrap()
        );
        assert_eq!(s.bytes().as_ptr(), address2);
        fill(&mut s, 2, 1, &f);
        s.finish_deferred_color(&OutputInfo::full_decode(2, 1, f.clone()), &info(2, 1))
            .unwrap();
        assert!(s.finished());
    }
    // Also reject opt-in after a legacy begin.
    let mut legacy = CollectSink::new();
    legacy.begin(1, 1, f).unwrap();
    assert!(legacy.with_deferred_color().is_err());
}

#[cfg(feature = "tokio")]
#[test]
fn channel_sink_declines_color_even_when_it_accepts_progressive_samples() {
    use zencodec_io::tokio_io::ChannelRowSink;
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let mut sink = ChannelRowSink::new(tx, true);
    assert!(sink.accepts_provisional());
    assert!(
        !sink
            .begin_deferred_color(
                1,
                1,
                DeferredColorDelivery::Packed,
                provisional(&PixelFormat::RGB8_SRGB),
                &info(1, 1)
            )
            .unwrap()
    );
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    assert!(
        sink.finish_deferred_color(
            &OutputInfo::full_decode(1, 1, PixelFormat::RGB8_SRGB),
            &info(1, 1)
        )
        .is_err()
    );
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BadDelivery {
    ZeroLoan,
    ZeroMetadataLoan,
    OverflowRows,
    OverflowPackedStrip,
    NativeStrip,
    ProvisionalLoan,
    ProvisionalRows,
}

fn refuse_delivery(
    sink: &mut CollectSink,
    format: &PixelFormat,
    kind: BadDelivery,
) -> Result<(), zencodec::decode::SinkError> {
    let samples = [11, 12, 13];
    let rows = zenpixels::PixelView::from_bytes(&samples, 1, 1, format).unwrap();
    match kind {
        BadDelivery::ZeroLoan => sink
            .provide_next_buffer(RowStrip::new(0, 1, 0), format)
            .map(|_| ()),
        BadDelivery::ZeroMetadataLoan => sink
            .provide_buffer_with_metadata(
                BatchMeta::final_rows(0),
                StripDimensions::new(1, 0),
                format,
                &RowMetadata::default(),
            )
            .map(|_| ()),
        BadDelivery::OverflowRows => sink.push_rows(BatchMeta::final_rows(u32::MAX), rows),
        BadDelivery::OverflowPackedStrip => sink.push_strip(
            BatchMeta::final_rows(u32::MAX),
            zenpixels::RasterView::from(rows).into_strip().unwrap(),
        ),
        BadDelivery::NativeStrip => {
            let native = zenpixels::PlanarBuf::new(
                1,
                1,
                &[zenpixels::PlaneFormat::new(
                    zenpixels::PlaneRole::Y,
                    zenpixels::SampleType::U8,
                )],
            )
            .unwrap();
            sink.push_strip(
                BatchMeta::final_rows(0),
                zenpixels::RasterView::from(native.as_view())
                    .into_strip()
                    .unwrap(),
            )
        }
        BadDelivery::ProvisionalLoan => sink
            .provide_pass_buffer(BatchMeta::new(0, false), StripDimensions::new(1, 1), format)
            .map(|_| ()),
        BadDelivery::ProvisionalRows => sink.push_rows(BatchMeta::new(0, false), rows),
    }
}

fn terminal_delivery_witness(kind: BadDelivery) {
    let format = PixelFormat::RGB8_SRGB;
    for reset in [false, true] {
        let mut sink = start(1, 1, &format);
        fill(&mut sink, 1, 1, &format);
        let address = sink.bytes().as_ptr();
        let before = sink.bytes().to_vec();
        // Complete coverage first: the previous implementation could still
        // finish successfully after these exact zero-height/overflow errors.
        let error = refuse_delivery(&mut sink, &provisional(&format), kind).unwrap_err();
        hidden(&sink);
        assert_eq!(sink.bytes(), before, "{kind:?}");
        assert_eq!(sink.bytes().as_ptr(), address, "{kind:?}");
        let output = OutputInfo::full_decode(1, 1, format.clone());
        for _ in 0..2 {
            assert!(sink.finish_deferred_color(&output, &info(1, 1)).is_err());
            assert!(
                sink.provide_next_buffer(RowStrip::new(0, 1, 1), &provisional(&format))
                    .is_err()
            );
            hidden(&sink);
        }
        match kind {
            BadDelivery::ZeroLoan | BadDelivery::ZeroMetadataLoan => {
                assert!(error.to_string().contains("zero-height"));
            }
            BadDelivery::OverflowRows | BadDelivery::OverflowPackedStrip => {
                assert_eq!(
                    error.to_string(),
                    "copied rows exceed the row coordinate range"
                );
            }
            BadDelivery::ProvisionalLoan => {
                assert_eq!(
                    error.to_string(),
                    "this sink does not accept provisional rows"
                );
            }
            BadDelivery::ProvisionalRows => {
                assert_eq!(
                    error.to_string(),
                    "CollectSink: provisional rows are not admitted"
                );
            }
            BadDelivery::NativeStrip => assert!(!error.to_string().is_empty()),
        }
        if reset {
            sink.reset_reusing_storage();
            assert!(
                sink.begin_deferred_color(
                    1,
                    1,
                    DeferredColorDelivery::Packed,
                    provisional(&format),
                    &info(1, 1),
                )
                .unwrap()
            );
            assert_eq!(sink.bytes().as_ptr(), address);
            fill(&mut sink, 1, 1, &format);
            sink.finish_deferred_color(&output, &info(1, 1)).unwrap();
            let buffer = sink.into_buffer().unwrap();
            assert_eq!(buffer.as_view().row(0).as_ptr(), address);
            assert_eq!(buffer.as_view().row(0), before);
            assert_eq!(buffer.format(), &format);
        } else {
            assert!(sink.into_buffer().is_none());
        }
    }
}

#[test]
fn zero_height_deferred_loans_are_terminal_until_explicit_reset() {
    for kind in [BadDelivery::ZeroLoan, BadDelivery::ZeroMetadataLoan] {
        terminal_delivery_witness(kind);
    }
}

#[test]
fn overflowing_deferred_pushes_are_terminal_until_explicit_reset() {
    for kind in [BadDelivery::OverflowRows, BadDelivery::OverflowPackedStrip] {
        terminal_delivery_witness(kind);
    }
}

#[test]
fn deferred_native_and_provisional_refusals_are_terminal_until_explicit_reset() {
    for kind in [
        BadDelivery::NativeStrip,
        BadDelivery::ProvisionalLoan,
        BadDelivery::ProvisionalRows,
    ] {
        terminal_delivery_witness(kind);
    }
}

#[test]
fn inactive_collectors_retain_legacy_recovery_after_delivery_errors() {
    let format = PixelFormat::RGB8_SRGB;
    for kind in [
        BadDelivery::ZeroLoan,
        BadDelivery::ZeroMetadataLoan,
        BadDelivery::OverflowRows,
        BadDelivery::OverflowPackedStrip,
        BadDelivery::NativeStrip,
        BadDelivery::ProvisionalLoan,
        BadDelivery::ProvisionalRows,
    ] {
        let mut sink = CollectSink::new();
        sink.begin(1, 1, format.clone()).unwrap();
        sink.provide_next_buffer(RowStrip::new(0, 1, 1), &format)
            .unwrap()
            .row_mut(0)
            .copy_from_slice(&[31, 32, 33]);
        let address = sink.bytes().as_ptr();
        assert!(
            refuse_delivery(&mut sink, &format, kind).is_err(),
            "{kind:?}"
        );
        sink.finish().unwrap();
        let buffer = sink.into_buffer().unwrap();
        assert_eq!(buffer.as_view().row(0), &[31, 32, 33]);
        assert_eq!(buffer.as_view().row(0).as_ptr(), address);
    }
}
