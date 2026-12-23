use super::*;
use crate::{
    MinimalDecoderConfig, MinimalEncoderConfig, ReferenceDecoderConfig, ReferenceEncoderConfig,
    TestImage,
};

fn cell<'a>(rows: &'a [Observation], path: &str, check: &str) -> &'a Observation {
    let mut found = rows.iter().filter(|r| r.path == path && r.check == check);
    let result = found
        .next()
        .unwrap_or_else(|| panic!("missing {path} {check}"));
    assert!(found.next().is_none());
    result
}

#[test]
fn reference_distinguishes_rejection_from_ignored_limits() {
    let enc = ReferenceEncoderConfig::new();
    let dec = ReferenceDecoderConfig;
    let images = [1, 2, 3].map(|seed| TestImage::rgb8_gradient_seeded(8, 6, seed));
    let frames = images.each_ref().map(TestImage::as_slice);
    let mut a = enc.clone().job().animation_frame_encoder().unwrap();
    for frame in &frames {
        a.push_frame(frame.clone(), FrameDuration::from_millis(100), None)
            .unwrap();
    }
    let animation = a.finish(None).unwrap().into_vec();
    let pixels = images[0].as_slice();
    let bytes = enc
        .clone()
        .job()
        .encoder()
        .unwrap()
        .encode(pixels.clone())
        .unwrap()
        .into_vec();
    let rows = check_encode_resource_limits(
        &enc,
        pixels,
        Some(frames),
        |e| Some(e.category()),
        |b, _| crate::dec_oneshot(&dec, b).is_ok(),
    );
    for name in ["baseline", "boundary", "sequential", "parallel", "fallible"] {
        assert_eq!(cell(&rows, "encode", name).status, Status::Control);
    }
    for name in ["width", "height", "pixels", "output", "stop"] {
        assert_eq!(cell(&rows, "encode", name).status, Status::Enforced);
    }
    assert_eq!(cell(&rows, "encode", "pixels").advertised, Some(false));
    assert_eq!(cell(&rows, "animate", "frames").status, Status::Enforced);
    let decode = check_resource_limits_honesty(&dec, &bytes, Some(&animation));
    for path in [
        "probe",
        "full",
        "decode",
        "stream",
        "push",
        "frames",
        "anim_probe",
        "anim_full",
    ] {
        assert_eq!(cell(&decode, path, "baseline").status, Status::Control);
        assert_eq!(cell(&decode, path, "width").status, Status::Ignored);
    }
    for name in ["frames", "duration", "total"] {
        assert_eq!(cell(&decode, "frames", name).status, Status::Ignored);
    }
    let policy = check_decode_policy_honesty(&dec, &animation, DecodeFixture::Animation);
    assert_eq!(
        cell(&policy, "policy", "animation").status,
        Status::FailClosed
    );
}

#[test]
fn minimal_has_no_hidden_claims_and_refuses_checked_policies() {
    let enc = MinimalEncoderConfig::default();
    let dec = MinimalDecoderConfig::default();
    let img = TestImage::rgba8_gradient(5, 4);
    let bytes = enc
        .clone()
        .job()
        .encoder()
        .unwrap()
        .encode(img.as_slice())
        .unwrap()
        .into_vec();
    let mut rows = check_resource_limits_honesty(&dec, &bytes, None);
    rows.extend(check_encode_resource_limits(
        &enc,
        img.as_slice(),
        None,
        |e| Some(e.category()),
        |b, _| crate::dec_oneshot(&dec, b).is_ok(),
    ));
    for path in ["encode", "decode"] {
        for name in ["pixels", "memory", "stop"] {
            let row = cell(&rows, path, name);
            assert_eq!(row.advertised, Some(false));
            assert_eq!(row.status, Status::Ignored);
        }
    }
    let policies = check_decode_policy_honesty(&dec, &bytes, DecodeFixture::Still);
    assert_eq!(policies.len(), 9);
    assert!(policies.iter().all(|r| r.status == Status::FailClosed));
    let rows = check_encode_policy_and_metadata_leakage(
        &enc,
        img.as_slice(),
        &crate::fixtures::sample_icc(),
        &[],
        |_, b| crate::dec_oneshot(&dec, b).ok().map(|v| v.1),
    );
    assert_eq!(rows.len(), 13);
    assert!(rows.iter().all(|r| r.status == Status::FailClosed));
}

#[test]
fn reference_strip_requires_both_clean_readback_and_absent_byte_markers() {
    let img = TestImage::rgb8_gradient(8, 6);
    let inspect = |_: &str, b: &[u8]| {
        crate::dec_oneshot(&ReferenceDecoderConfig, b)
            .ok()
            .map(|v| v.1)
    };
    let check = |markers: &[&[u8]]| {
        check_encode_policy_and_metadata_leakage(
            &ReferenceEncoderConfig::new(),
            img.as_slice(),
            &crate::fixtures::sample_icc(),
            markers,
            inspect,
        )
    };
    let rows = check(&[]);
    for name in ["icc", "exif", "xmp", "cicp"] {
        for path in ["strip", "retain"] {
            let row = cell(&rows, path, name);
            assert_eq!(row.status, Status::Enforced, "{row:?}");
        }
    }
    assert_eq!(cell(&rows, "emit", "strict").status, Status::FailClosed);
    assert_eq!(cell(&rows, "emit", "verbatim").status, Status::Enforced);
    let marked = check(&[&img.as_slice().row(0)[..12]]);
    assert_eq!(cell(&marked, "strip", "exif").status, Status::Ignored);
}

#[test]
fn publication_check_detects_profiles_and_independent_markers() {
    let enc = ReferenceEncoderConfig::new();
    let profile = crate::fixtures::sample_icc();
    let img = TestImage::rgb8_gradient(4, 4);
    let bytes = enc
        .clone()
        .job()
        .with_unfiltered_metadata(zencodec::Metadata::none().with_icc(profile.clone()))
        .encoder()
        .unwrap()
        .encode(img.as_slice())
        .unwrap()
        .into_vec();
    let decoded = ReferenceDecoderConfig
        .job()
        .decoder(Cow::Borrowed(&bytes), &[])
        .unwrap()
        .decode()
        .unwrap();
    let read = |b: &[u8]| {
        crate::dec_oneshot(&ReferenceDecoderConfig, b)
            .ok()
            .map(|v| v.1)
    };
    let row = check_transcode_metadata_leakage(&enc, &decoded, &[], read);
    assert_eq!(row.status, Status::Enforced);
    let row = check_transcode_metadata_leakage(&enc, &decoded, &[], |_| Some(decoded.metadata()));
    assert_eq!(row.status, Status::Ignored);
    let row =
        check_transcode_metadata_leakage(&enc, &decoded, &[&img.as_slice().row(0)[..12]], read);
    assert_eq!(row.status, Status::Ignored);
    let row =
        check_transcode_metadata_leakage(&MinimalEncoderConfig::default(), &decoded, &[], read);
    assert_eq!(row.status, Status::FailClosed);
}

#[test]
fn wrong_cause_and_claimed_silent_success_are_distinct() {
    let cases = Cases {
        width: 2,
        height: 3,
        bytes: 18,
        packed: 18,
        animation: false,
        pixels_cap: true,
        memory_cap: true,
        input_cap: Some(true),
        stop: true,
    };
    let rows = cases.run(
        "decode",
        |e: &crate::RefError| Some(e.category()),
        |l, _| {
            if l.max_width == Some(1) {
                return Err(zencodec::LimitExceeded::Height { actual: 3, max: 2 }.into());
            }
            Ok(true)
        },
    );
    assert_eq!(cell(&rows, "decode", "width").status, Status::Error);
    assert_eq!(
        rows.iter()
            .filter(|r| r.contradicts_capability())
            .map(|r| r.check)
            .collect::<Vec<_>>(),
        ["pixels", "input", "memory", "stop"]
    );
}

#[test]
fn discard_checks_descriptor_even_when_source_info_is_empty() {
    use zenpixels::{ColorSpace, PixelBuf, PixelFormat, RenderingIntent};

    let icc = crate::fixtures::sample_icc_with_class(b"RGB ");
    let rgb = PixelFormat::RGB8_SRGB;
    let color = ColorSpace::icc(
        icc.clone().into(),
        3,
        rgb.alpha(),
        RenderingIntent::Perceptual,
    );
    let fmt = PixelFormat::new(rgb.layout(), color).unwrap();
    let pixels = PixelBuf::from_bytes(vec![1, 2, 3], 1, 1, fmt).unwrap();
    let info = zencodec::ImageInfo::new(1, 1, zencodec::ImageFormat::Pnm);
    let decoded = zencodec::decode::DecodeOutput::new(pixels, info);
    assert!(decoded.metadata().icc_profile.is_none());
    let row =
        check_transcode_metadata_leakage(&ReferenceEncoderConfig::new(), &decoded, &[], |_| {
            Some(zencodec::Metadata::none().with_icc(icc))
        });
    assert_eq!(row.status, Status::Ignored, "{row:?}");
    assert!(row.detail.contains("same_icc=true"), "{row:?}");
}

#[test]
fn strict_report_separates_discovery_from_limit_and_publication_failures() {
    let diagnostics = [
        observation("probe", "pixels", Status::Ignored, Some(true), "valid"),
        observation("stream", "tight", Status::Ignored, Some(true), "valid"),
        observation("policy", "exif", Status::Unverified, Some(true), "no EXIF"),
        observation("strip", "icc", Status::FailClosed, None, "admission"),
    ];
    require_honesty(&diagnostics).unwrap();
    assert!(require_honesty(&[]).is_err());

    let failures = [
        observation("decode", "memory", Status::Ignored, Some(true), "valid"),
        observation("encode", "output", Status::Ignored, None, "valid"),
        observation("frames", "total", Status::Error, None, "wrong cause"),
        observation(
            "descriptor",
            "icc",
            Status::Ignored,
            None,
            "source_icc_retained=true",
        ),
        observation(
            "transcode",
            "discard",
            Status::Ignored,
            None,
            "same_icc=true",
        ),
    ];
    assert!(failures[0].contradicts_capability());
    assert!(!failures[1].contradicts_capability());
    let failure = require_honesty(&failures).unwrap_err();
    assert_eq!(failure.check, "honesty");
    assert_eq!(failure.detail.lines().count(), failures.len());
    assert!(
        failure
            .detail
            .contains("decode.memory Ignored advertised=true valid")
    );
    assert!(
        failure
            .detail
            .contains("transcode.discard Ignored same_icc=true")
    );
}
