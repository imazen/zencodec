//! Conformance checks for [`RowEncoder`] and [`AnimationFrameEncoder`]
//! implementations across typed and type-erased dispatch paths.

use super::*;
use zencodec::ResourceLimits;
use zencodec::animation::FrameDuration;
use zencodec::encode::DynEncoderConfig;

// ===========================================================================
// Row encoder & animation encoder conformance contracts
// ===========================================================================

fn cancelled_pulse() -> &'static dyn zencodec::Pulse {
    struct Cancelled;
    impl enough::Stop for Cancelled {
        fn check(&self) -> Result<(), enough::StopReason> {
            Err(enough::StopReason::Cancelled)
        }
    }
    static PULSE: std::sync::LazyLock<zencodec::how_far::StopOnly<'static>> =
        std::sync::LazyLock::new(|| zencodec::how_far::StopOnly::new(Cancelled));
    &*PULSE
}

fn pick_unsupported_format(supported: &[PixelFormat]) -> Option<PixelFormat> {
    let f64_generic = PixelFormat::new(
        SampleLayout::new(
            zenpixels::SampleType::F64,
            zenpixels::ChannelOrder::Generic(1),
        ),
        ColorSpace::untagged(1, zenpixels::AlphaMode::None),
    )
    .ok();
    f64_generic
        .into_iter()
        .chain([
            PixelFormat::GRAYF32_LINEAR,
            PixelFormat::RGBA16_SRGB,
            PixelFormat::GRAY8_SRGB,
            PixelFormat::BGRA8_SRGB,
        ])
        .find(|fmt| !supported.contains(fmt))
}

fn pick_mismatch_format(current: &PixelFormat) -> PixelFormat {
    if current != &PixelFormat::RGB8_SRGB {
        PixelFormat::RGB8_SRGB
    } else {
        PixelFormat::RGBA8_SRGB
    }
}

/// Build an aligned strided buffer for rows `y..y+h` of `img` with non-zero
/// `0xDE` canary bytes in every row's trailing padding.
fn strided_strip_storage(img: &TestImage, y: u32, h: u32) -> (AlignedSamples, usize) {
    let view = img.strip(y, h);
    let desc = view.format();
    let bpp = desc.layout().bytes_per_pixel();
    let align = desc.layout().sample().byte_size().max(1);
    let active = img.width as usize * bpp;
    let stride = active + 32 + align;
    let mut storage =
        AlignedSamples::zeroed_bytes(stride * h as usize).expect("strided test storage allocates");
    storage.as_bytes_mut().fill(0xDE);
    for r in 0..h {
        let off = r as usize * stride;
        storage.as_bytes_mut()[off..off + active].copy_from_slice(&view.row(r)[..active]);
    }
    (storage, stride)
}

fn dummy_view(width: u32, height: u32, desc: &PixelFormat) -> PixelBuf {
    PixelBuf::new(width, height, desc.clone()).expect("dummy PixelBuf allocates")
}

fn finish_row_enc_typed<R: RowEncoder>(mut enc: R) -> Result<Vec<u8>, R::Error> {
    let mut out = Vec::new();
    enc.take_output(&mut out);
    let tail = enc.finish()?;
    out.extend_from_slice(tail.data());
    Ok(out)
}

fn encode_rows_pattern_typed<E>(
    enc: &E,
    img: &TestImage,
    heights: &[u32],
    strided: bool,
    in_place: bool,
    meta: Metadata,
) -> Result<Vec<u8>, String>
where
    E: EncoderConfig,
    <E::Job as EncodeJob>::RowEnc: RowEncoder<Error = E::Error>,
{
    let desc = img.strip(0, 1).format().clone();
    let decl = EncodeDeclaration::new(img.width, img.height, desc.clone());
    let mut row_enc = enc
        .clone()
        .job()
        .with_unfiltered_metadata(meta)
        .row_encoder(&decl)
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    row_enc.take_output(&mut out);
    let mut y = 0u32;
    let mut idx = 0usize;
    while y < img.height {
        let step = heights[idx % heights.len()].max(1);
        idx += 1;
        let h = step.min(img.height - y);
        if strided {
            let (mut storage, stride) = strided_strip_storage(img, y, h);
            if in_place {
                let view = PixelViewMut::new(storage.as_bytes_mut(), img.width, h, stride, &desc)
                    .map_err(|e| e.to_string())?;
                row_enc
                    .push_rows_in_place(view)
                    .map_err(|e| e.to_string())?;
            } else {
                let view = PixelView::new(storage.as_bytes(), img.width, h, stride, &desc)
                    .map_err(|e| e.to_string())?;
                row_enc.push_rows(view).map_err(|e| e.to_string())?;
            }
        } else {
            row_enc
                .push_rows(img.strip(y, h))
                .map_err(|e| e.to_string())?;
        }
        row_enc.take_output(&mut out);
        y += h;
    }
    let tail = row_enc.finish().map_err(|e| e.to_string())?;
    out.extend_from_slice(tail.data());
    Ok(out)
}

// Run identical probes through typed and erased startup. A codec can decline
// a declaration; accepting it commits the encoder to checking every strip.
fn check_declaration<R: RowEncoder>(
    img: &TestImage,
    mut start: impl FnMut(&EncodeDeclaration) -> Option<R>,
) -> Conformance {
    use zenpixels::{ExactDepth, HdrMetadata, SampleType, SignalRange};
    const CHECK: &str = "row_encoder_contract";
    let plain = EncodeDeclaration::from_view(&img.as_slice());
    let sample = plain.pixel_format.layout().sample();
    let wrong = if sample == SampleType::U16 {
        SampleType::U8
    } else {
        SampleType::U16
    };
    let mismatch = ExactDepth::new(wrong, SignalRange::Full, 1, 1).unwrap();
    if start(&plain.clone().with_exact_depth(mismatch)).is_some() {
        return Err(fail(CHECK, "accepted exact depth for different storage"));
    }
    if let Ok(depth) = ExactDepth::new(sample, SignalRange::Full, 1, 1)
        && depth.validate_format(&plain.pixel_format).is_ok()
        && let Some(mut enc) = start(&plain.clone().with_exact_depth(depth))
    {
        let mut bad = dummy_view(img.width, 1, &plain.pixel_format);
        bad.as_view_mut().row_mut(0).fill(1);
        if enc.push_rows(bad.as_view()).is_ok() || enc.finish().is_ok() {
            return Err(fail(CHECK, "accepted a strip off the declared sample grid"));
        }
    }
    let hdr = |n| HdrMetadata::new(Some(ContentLightLevel::new(n, 250)), None);
    let declared = EncodeDeclaration::from_view(&img.as_slice().with_hdr(hdr(1000)));
    if let Some(mut enc) = start(&declared) {
        let changed = img.strip(0, 1).with_hdr(hdr(900));
        if enc.push_rows(changed).is_ok() || enc.finish().is_ok() {
            return Err(fail(CHECK, "accepted conflicting HDR on the first strip"));
        }
    }
    if img.height > 1
        && let Some(mut enc) = start(&plain)
    {
        enc.push_rows(img.strip(0, 1))
            .map_err(|e| fail(CHECK, e.to_string()))?;
        if enc.push_rows(img.strip(1, 1).with_hdr(hdr(1000))).is_ok() || enc.finish().is_ok() {
            return Err(fail(CHECK, "accepted HDR added after the first strip"));
        }
    }
    Ok(())
}

/// Typed `RowEncoder` contract check invoked by both [`check_all`] (without
/// requiring `'static`/`Send`) and [`check_row_encoder_contract`].
pub(crate) fn check_row_encoder_typed<E, D>(enc: &E, dec: &D, img: &TestImage) -> Conformance
where
    E: EncoderConfig,
    D: DecoderConfig,
    <E::Job as EncodeJob>::RowEnc: RowEncoder<Error = E::Error>,
{
    use zencodec::encode::InputRequirement;
    const CHECK: &str = "row_encoder_contract";
    let desc = img.strip(0, 1).format().clone();
    let decl = EncodeDeclaration::new(img.width, img.height, desc.clone());
    let caps = E::capabilities();

    if !caps.push_rows() {
        if caps.streaming_output() {
            return Err(fail(CHECK, "declares streaming_output without push_rows"));
        }
        match enc.clone().job().row_encoder(&decl) {
            Ok(_) => {
                return Err(fail(
                    CHECK,
                    "push_rows is false but row_encoder(&decl) succeeded",
                ));
            }
            Err(err)
                if err.unsupported_operation() == Some(&UnsupportedOperation::RowLevelEncode) =>
            {
                return Ok(());
            }
            Err(err) => {
                return Err(fail(
                    CHECK,
                    format!(
                        "push_rows is false: expected UnsupportedOperation::RowLevelEncode, got {err}"
                    ),
                ));
            }
        }
    }

    let start_row = |d: &EncodeDeclaration, limits: Option<ResourceLimits>, meta: Metadata| {
        let mut job = enc.clone().job().with_unfiltered_metadata(meta);
        if let Some(lim) = limits {
            job = job.with_limits(lim);
        }
        job.row_encoder(d)
    };

    // Baseline canonical run (also lets a config decline RowLevelEncode cleanly).
    let preferred_strip = match start_row(&decl, None, Metadata::none()) {
        Ok(e) => e.preferred_strip_height().max(1),
        Err(err) if err.unsupported_operation() == Some(&UnsupportedOperation::RowLevelEncode) => {
            return Ok(());
        }
        Err(err) => return Err(fail(CHECK, format!("row_encoder startup: {err}"))),
    };
    let canonical_bytes =
        encode_rows_pattern_typed(enc, img, &[preferred_strip], false, false, Metadata::none())
            .map_err(|e| fail(CHECK, format!("canonical row encode: {e}")))?;
    let (baseline, _) = dec_oneshot(dec, &canonical_bytes)
        .map_err(|e| fail(CHECK, format!("decode canonical row encode: {e}")))?;

    check_declaration(img, |decl| start_row(decl, None, Metadata::none()).ok())?;
    // A codec may refuse unrepresentable metadata. If both routes accept
    // the image, compare the actual carriers exposed by its decoder.
    let origin = zenpixels::ColorOrigin::from_cicp(Cicp::SRGB);
    let mut tagged = img.as_slice().with_hdr(zenpixels::HdrMetadata::new(
        Some(ContentLightLevel::new(1000, 250)),
        None,
    ));
    if matches!(tagged.format().transfer(), Some(Transfer::Srgb))
        && tagged.format().primaries() == Some(zenpixels::Primaries::Bt709)
    {
        tagged = tagged.with_origin(&origin);
    }
    let declared = EncodeDeclaration::from_view(&tagged);
    if let Ok(whole) = enc.clone().job().encode(tagged)
        && let Ok(mut rows) = start_row(&declared, None, Metadata::none())
    {
        let (_, expected) = dec_oneshot(dec, whole.data()).map_err(|e| fail(CHECK, e))?;
        // Deliberately omit all strip metadata. The declaration alone must suffice.
        for y in 0..img.height {
            rows.push_rows(img.strip(y, 1))
                .map_err(|e| fail(CHECK, e.to_string()))?;
        }
        let file = finish_row_enc_typed(rows).map_err(|e| fail(CHECK, e.to_string()))?;
        let (_, actual) = dec_oneshot(dec, &file).map_err(|e| fail(CHECK, e))?;
        if actual.content_light_level != expected.content_light_level
            || actual.cicp != expected.cicp
        {
            return Err(fail(
                CHECK,
                "declared row color or HDR differs from one-shot output",
            ));
        }
    }

    // 1. Startup admission: zero dimensions, unsupported format, dimension limits.
    for (w, h) in [(0, img.height), (img.width, 0)] {
        let empty = EncodeDeclaration::new(w, h, desc.clone());
        if start_row(&empty, None, Metadata::none()).is_ok() {
            return Err(fail(CHECK, format!("row_encoder accepted {w}x{h}")));
        }
    }
    if let Some(bad_fmt) = pick_unsupported_format(E::supported_pixel_formats()) {
        let bad_decl = EncodeDeclaration::new(img.width, img.height, bad_fmt.clone());
        match start_row(&bad_decl, None, Metadata::none()) {
            Ok(_) => {
                return Err(fail(
                    CHECK,
                    format!("row_encoder accepted unsupported format {bad_fmt:?}"),
                ));
            }
            Err(err) if err.unsupported_operation() == Some(&UnsupportedOperation::PixelFormat) => {
            }
            Err(err) => {
                return Err(fail(
                    CHECK,
                    format!(
                        "unsupported format {bad_fmt:?}: expected UnsupportedOperation::PixelFormat, got {err}"
                    ),
                ));
            }
        }
    }
    if img.width > 1 {
        let lim = ResourceLimits::none().with_max_width(img.width - 1);
        if let Ok(mut e) = start_row(&decl, Some(lim), Metadata::none()) {
            let mut failed = false;
            for y in 0..img.height {
                if e.push_rows(img.strip(y, 1)).is_err() {
                    failed = true;
                    break;
                }
            }
            if !failed && finish_row_enc_typed(e).is_ok() {
                return Err(fail(CHECK, "row_encoder ignored max_width limit"));
            }
        }
    }
    if img.height > 1 {
        let lim = ResourceLimits::none().with_max_height(img.height - 1);
        if let Ok(mut e) = start_row(&decl, Some(lim), Metadata::none()) {
            let mut failed = false;
            for y in 0..img.height {
                if e.push_rows(img.strip(y, 1)).is_err() {
                    failed = true;
                    break;
                }
            }
            if !failed && finish_row_enc_typed(e).is_ok() {
                return Err(fail(CHECK, "row_encoder ignored max_height limit"));
            }
        }
    }

    // 2. Strided input, 1-row strips, uneven prime strips, push_rows_in_place, full-frame strip.
    let patterns: &[(&str, &[u32], bool, bool)] = &[
        ("1-row strided", &[1], true, false),
        ("uneven strided", &[1, 3, 5, 2, 7], true, false),
        ("push_rows_in_place strided", &[2, 3, 1, 5], true, true),
        ("single full-frame strip", &[img.height], false, false),
    ];
    for &(label, heights, strided, in_place) in patterns {
        let bytes =
            encode_rows_pattern_typed(enc, img, heights, strided, in_place, Metadata::none())
                .map_err(|e| fail(CHECK, format!("{label}: {e}")))?;
        let (got, _) =
            dec_oneshot(dec, &bytes).map_err(|e| fail(CHECK, format!("{label} decode: {e}")))?;
        if got != baseline {
            return Err(fail(
                CHECK,
                format!("{label} decoded differently from canonical preferred-strip row encode"),
            ));
        }
    }

    // 3. Geometry, format, overflow, and fail-closed rejections.
    let bad_widths: Vec<u32> = if img.width > 1 {
        vec![img.width + 1, img.width - 1]
    } else {
        vec![img.width + 1]
    };
    for bw in bad_widths {
        let mut e = start_row(&decl, None, Metadata::none())
            .map_err(|err| fail(CHECK, format!("row_encoder: {err}")))?;
        let wrong = dummy_view(bw, 1, &desc);
        if e.push_rows(wrong.as_view()).is_ok() {
            return Err(fail(
                CHECK,
                format!(
                    "push_rows accepted width {bw} for declared width {}",
                    img.width
                ),
            ));
        }
        // Fail-closed: pushing remaining valid rows and finishing must not succeed.
        let mut still_ok = true;
        for y in 0..img.height {
            if e.push_rows(img.strip(y, 1)).is_err() {
                still_ok = false;
                break;
            }
        }
        if still_ok && finish_row_enc_typed(e).is_ok() {
            return Err(fail(
                CHECK,
                format!("row_encoder recovered and finished after width {bw} error"),
            ));
        }
    }

    {
        let wrong_fmt = pick_mismatch_format(&desc);
        let mut e = start_row(&decl, None, Metadata::none())
            .map_err(|err| fail(CHECK, format!("row_encoder: {err}")))?;
        let wrong = dummy_view(img.width, 1, &wrong_fmt);
        if e.push_rows(wrong.as_view()).is_ok() {
            return Err(fail(
                CHECK,
                format!("push_rows accepted format {wrong_fmt:?} for declared {desc:?}"),
            ));
        }
        let mut still_ok = true;
        for y in 0..img.height {
            if e.push_rows(img.strip(y, 1)).is_err() {
                still_ok = false;
                break;
            }
        }
        if still_ok && finish_row_enc_typed(e).is_ok() {
            return Err(fail(
                CHECK,
                "row_encoder recovered and finished after format mismatch error",
            ));
        }
    }

    // Row overflow after full image pushed -> must reject AND poison finish().
    {
        let mut e = start_row(&decl, None, Metadata::none())
            .map_err(|err| fail(CHECK, format!("row_encoder: {err}")))?;
        e.push_rows(img.as_slice())
            .map_err(|err| fail(CHECK, format!("full push_rows: {err}")))?;
        if e.push_rows(img.strip(0, 1)).is_ok() {
            return Err(fail(
                CHECK,
                "push_rows accepted extra row beyond declared height",
            ));
        }
        if finish_row_enc_typed(e).is_ok() {
            return Err(fail(
                CHECK,
                "finish succeeded after row-overflow push_rows error",
            ));
        }
    }

    // Under-pushed finish: 0 rows and height - 1 rows (on Rows input mode).
    {
        let e = start_row(&decl, None, Metadata::none())
            .map_err(|err| fail(CHECK, format!("row_encoder: {err}")))?;
        if e.plan().input == InputRequirement::Rows && finish_row_enc_typed(e).is_ok() {
            return Err(fail(CHECK, "finish accepted 0 of declared rows"));
        }
    }
    if img.height > 1 {
        let mut e = start_row(&decl, None, Metadata::none())
            .map_err(|err| fail(CHECK, format!("row_encoder: {err}")))?;
        if e.plan().input == InputRequirement::Rows {
            e.push_rows(img.strip(0, img.height - 1))
                .map_err(|err| fail(CHECK, format!("partial push_rows: {err}")))?;
            if finish_row_enc_typed(e).is_ok() {
                return Err(fail(
                    CHECK,
                    format!(
                        "finish accepted {} of {} declared rows",
                        img.height - 1,
                        img.height
                    ),
                ));
            }
        }
    }

    // 4. Orientation display preservation (or honest RowLevelEncode refusal).
    let rot_meta = zenmeta::metadata::filter(
        &Metadata::none().with_orientation(Orientation::Rotate90),
        &MetadataPolicy::ColorAndRotation,
    );
    match start_row(&decl, None, rot_meta.clone()) {
        Ok(mut e) => {
            let mut out = Vec::new();
            e.take_output(&mut out);
            for y in 0..img.height {
                e.push_rows(img.strip(y, 1))
                    .map_err(|err| fail(CHECK, format!("oriented push_rows: {err}")))?;
                e.take_output(&mut out);
            }
            let tail = e
                .finish()
                .map_err(|err| fail(CHECK, format!("oriented finish: {err}")))?;
            out.extend_from_slice(tail.data());
            let (px, decoded) = dec_oneshot(dec, &out)
                .map_err(|err| fail(CHECK, format!("oriented row decode: {err}")))?;
            if render(&px, decoded.orientation) != render(&baseline, Orientation::Rotate90) {
                return Err(fail(
                    CHECK,
                    format!(
                        "row_encoder with Rotate90 did not preserve displayed orientation (decoded orientation = {:?})",
                        decoded.orientation
                    ),
                ));
            }
        }
        Err(err) if err.unsupported_operation() == Some(&UnsupportedOperation::RowLevelEncode) => {}
        Err(err) => {
            return Err(fail(
                CHECK,
                format!("row_encoder with Rotate90 failed unexpectedly: {err}"),
            ));
        }
    }

    Ok(())
}

/// Verify [`RowEncoder`] conformance across both typed (`EncodeJob::row_encoder`)
/// and type-erased (`DynEncodeJob::into_row_encoder`) dispatch paths.
///
/// Works for both lossless and deterministic lossy encoders by comparing
/// strided, uneven-strip, `push_rows_in_place`, full-frame, and erased runs
/// against the decoder output of the codec's own canonical preferred-strip row
/// encode.
///
/// Covers:
/// - Capability honesty when `push_rows` is false (typed + erased).
/// - Startup rejection of zero dimensions, unsupported pixel formats, and
///   `ResourceLimits` width/height bounds.
/// - Invalid depth, off-grid samples and conflicting or late HDR on both dispatch paths.
/// - Strided input (`0xDE` padding canary), 1-row strips, uneven prime-height
///   strips, `push_rows_in_place`, full-frame single strip, and dyn-erased parity.
/// - Fail-closed rejection of width mismatches, format mismatches, row overflows,
///   and under-pushed `finish()`.
/// - Orientation (`Rotate90`) display preservation or honest `RowLevelEncode`
///   refusal on streaming row encode.
pub fn check_row_encoder_contract<E, D>(enc: E, dec: D, img: &TestImage) -> Conformance
where
    E: EncoderConfig + 'static,
    D: DecoderConfig + 'static,
    <E::Job as EncodeJob>::Enc: Encoder<Error = E::Error> + Send,
    <E::Job as EncodeJob>::RowEnc: RowEncoder<Error = E::Error> + Send,
    <E::Job as EncodeJob>::AnimationFrameEnc: AnimationFrameEncoder,
{
    const CHECK: &str = "row_encoder_contract";
    check_row_encoder_typed(&enc, &dec, img)?;

    let desc = img.strip(0, 1).format().clone();
    let decl = EncodeDeclaration::new(img.width, img.height, desc.clone());

    if !E::capabilities().push_rows() {
        match enc.dyn_job().into_row_encoder(&decl) {
            Ok(_) => {
                return Err(fail(
                    CHECK,
                    "push_rows is false but dyn into_row_encoder succeeded",
                ));
            }
            Err(err)
                if zencodec::find_cause::<UnsupportedOperation>(err.as_ref())
                    == Some(&UnsupportedOperation::RowLevelEncode) =>
            {
                return Ok(());
            }
            Err(err) => {
                return Err(fail(
                    CHECK,
                    format!("erased push_rows refusal lost RowLevelEncode: {err}"),
                ));
            }
        }
    }

    let typed_plan = match enc.clone().job().row_encoder(&decl) {
        Ok(e) => e.plan().clone(),
        Err(err) if err.unsupported_operation() == Some(&UnsupportedOperation::RowLevelEncode) => {
            return Ok(());
        }
        Err(err) => return Err(fail(CHECK, format!("typed row_encoder: {err}"))),
    };
    check_declaration(img, |decl| {
        enc.dyn_job()
            .into_row_encoder(decl)
            .ok()
            .map(zencodec::encode::DynRowAdapter::new)
    })?;

    // Erased strided uneven-strip parity against canonical typed decode.
    let mut dyn_enc = enc
        .dyn_job()
        .into_row_encoder(&decl)
        .map_err(|e| fail(CHECK, format!("dyn into_row_encoder: {e}")))?;
    if dyn_enc.plan() != &typed_plan {
        return Err(fail(
            CHECK,
            "typed and erased row encoders reported different EncodePlan",
        ));
    }
    let mut dyn_out = Vec::new();
    dyn_enc.take_output(&mut dyn_out);
    let heights = [1u32, 3, 5, 2, 7];
    let mut y = 0u32;
    let mut idx = 0usize;
    while y < img.height {
        let h = heights[idx % heights.len()].min(img.height - y);
        idx += 1;
        let (storage, stride) = strided_strip_storage(img, y, h);
        let view = PixelView::new(storage.as_bytes(), img.width, h, stride, &desc)
            .map_err(|e| fail(CHECK, e.to_string()))?;
        dyn_enc
            .push_rows(view)
            .map_err(|e| fail(CHECK, format!("dyn push_rows: {e}")))?;
        dyn_enc.take_output(&mut dyn_out);
        y += h;
    }
    let dyn_tail = dyn_enc
        .finish()
        .map_err(|e| fail(CHECK, format!("dyn finish: {e}")))?;
    dyn_out.extend_from_slice(dyn_tail.data());

    let canonical = encode_rows_pattern_typed(
        &enc,
        img,
        &[enc
            .clone()
            .job()
            .row_encoder(&decl)
            .map_err(|e| fail(CHECK, e.to_string()))?
            .preferred_strip_height()
            .max(1)],
        false,
        false,
        Metadata::none(),
    )
    .map_err(|e| fail(CHECK, e))?;
    let (want, _) = dec_oneshot(&dec, &canonical).map_err(|e| fail(CHECK, e))?;
    let (got, _) = dec_oneshot(&dec, &dyn_out).map_err(|e| fail(CHECK, e))?;
    if got != want {
        return Err(fail(
            CHECK,
            "erased row encoder decoded differently from typed row encoder",
        ));
    }

    // Erased mismatch and under-push refusal.
    {
        let mut bad = enc
            .dyn_job()
            .into_row_encoder(&decl)
            .map_err(|e| fail(CHECK, format!("dyn row_encoder: {e}")))?;
        let wrong = dummy_view(img.width + 1, 1, &desc);
        if bad.push_rows(wrong.as_view()).is_ok() {
            return Err(fail(CHECK, "erased push_rows accepted wrong width"));
        }
        if bad.finish().is_ok() {
            return Err(fail(
                CHECK,
                "erased finish succeeded after width mismatch error",
            ));
        }
    }

    Ok(())
}

fn decode_anim_with_hint<D: DecoderConfig>(
    dec: &D,
    bytes: &[u8],
    hint: zencodec::OrientationHint,
) -> Result<(Orientation, Vec<(Pixels, FrameDuration)>), String> {
    let mut d = dec
        .clone()
        .job()
        .with_orientation(hint)
        .animation_frame_decoder(Cow::Borrowed(bytes), &[])
        .map_err(|e| e.to_string())?;
    let ori = d.info().orientation;
    let mut frames = Vec::new();
    while let Some(f) = d.render_next_frame(None).map_err(|e| e.to_string())? {
        frames.push((grab_ref(f.pixels()), f.duration()));
    }
    Ok((ori, frames))
}

fn encode_anim_pattern_typed<E>(
    enc: &E,
    frames: &[TestImage],
    use_begin: Option<Option<u32>>,
    strided: bool,
    meta: Metadata,
) -> Result<Option<Vec<u8>>, String>
where
    E: EncoderConfig,
    <E::Job as EncodeJob>::AnimationFrameEnc: AnimationFrameEncoder,
{
    let first = frames.first().ok_or("no frames")?;
    let desc = first.strip(0, 1).format().clone();
    let mut a = enc
        .clone()
        .job()
        .with_unfiltered_metadata(meta)
        .with_loop_count(Some(0))
        .animation_frame_encoder()
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    if let Some(declare) = use_begin {
        match a.begin(first.width, first.height, desc.clone(), declare) {
            Ok(_) => {}
            Err(err) if err.unsupported_operation().is_some() => return Ok(None),
            Err(err) => return Err(format!("begin: {err}")),
        }
        a.take_output(&mut out);
    }
    for (i, f) in frames.iter().enumerate() {
        let dur = FrameDuration::from_millis(40 + i as u32 * 10);
        if strided {
            let (storage, stride) = strided_strip_storage(f, 0, f.height);
            let view = PixelView::new(storage.as_bytes(), f.width, f.height, stride, &desc)
                .map_err(|e| e.to_string())?;
            a.push_frame(view, dur, None)
                .map_err(|e| format!("push_frame {i}: {e}"))?;
        } else {
            a.push_frame(f.as_slice(), dur, None)
                .map_err(|e| format!("push_frame {i}: {e}"))?;
        }
        a.take_output(&mut out);
    }
    let tail = a.finish(None).map_err(|e| format!("finish: {e}"))?;
    out.extend_from_slice(tail.data());
    Ok(Some(out))
}

/// Typed `AnimationFrameEncoder` contract check invoked by both [`check_all`]
/// (without requiring `'static`/`Send`) and [`check_animation_encoder_contract`].
pub(crate) fn check_animation_encoder_typed<E, D>(
    enc: &E,
    dec: &D,
    frames: &[TestImage],
) -> Conformance
where
    E: EncoderConfig,
    D: DecoderConfig,
    <E::Job as EncodeJob>::AnimationFrameEnc: AnimationFrameEncoder,
{
    const CHECK: &str = "animation_encoder_contract";
    let caps = E::capabilities();

    if !caps.animation() {
        if caps.animation_timing() {
            return Err(fail(CHECK, "declares animation_timing without animation"));
        }
        match enc.clone().job().animation_frame_encoder() {
            Err(err)
                if err.unsupported_operation() == Some(&UnsupportedOperation::AnimationEncode) =>
            {
                return Ok(());
            }
            Err(err) => {
                return Err(fail(
                    CHECK,
                    format!(
                        "animation is false: expected UnsupportedOperation::AnimationEncode, got {err}"
                    ),
                ));
            }
            Ok(mut a) => {
                let first = frames
                    .first()
                    .ok_or_else(|| fail(CHECK, "no frames supplied"))?;
                let res = a.push_frame(first.as_slice(), FrameDuration::from_millis(40), None);
                match res {
                    Err(err)
                        if err.unsupported_operation()
                            == Some(&UnsupportedOperation::AnimationEncode) =>
                    {
                        return Ok(());
                    }
                    other => {
                        return Err(fail(
                            CHECK,
                            format!(
                                "animation is false: expected AnimationEncode refusal, got {:?}",
                                other.map_err(|e| e.to_string())
                            ),
                        ));
                    }
                }
            }
        }
    }

    if frames.len() < 2 {
        return Err(fail(CHECK, "supply at least two animation frames"));
    }
    let first = &frames[0];
    let (w, h) = (first.width, first.height);
    let desc = first.strip(0, 1).format().clone();
    let count = frames.len() as u32;
    let d40 = FrameDuration::from_millis(40);

    let new_anim = |limits: Option<ResourceLimits>, meta: Metadata| {
        let mut job = enc
            .clone()
            .job()
            .with_unfiltered_metadata(meta)
            .with_loop_count(Some(0));
        if let Some(lim) = limits {
            job = job.with_limits(lim);
        }
        job.animation_frame_encoder()
    };

    // Baseline canonical encode (no begin, tightly packed).
    let canonical_bytes = encode_anim_pattern_typed(enc, frames, None, false, Metadata::none())
        .map_err(|e| fail(CHECK, format!("canonical animation encode: {e}")))?
        .ok_or_else(|| fail(CHECK, "canonical animation encode declined"))?;
    let (_, canonical_decoded) =
        decode_anim_with_hint(dec, &canonical_bytes, zencodec::OrientationHint::Preserve)
            .map_err(|e| fail(CHECK, format!("decode canonical animation: {e}")))?;

    // 1. Empty finish rejected without begin.
    {
        let a = new_anim(None, Metadata::none())
            .map_err(|e| fail(CHECK, format!("animation_frame_encoder: {e}")))?;
        if a.finish(None).is_ok() {
            return Err(fail(CHECK, "finish(None) accepted 0 frames (no begin)"));
        }
    }

    // 2. begin() state machine checks (for BOTH AT_FINISH and streaming!).
    for declare in [None, Some(count)] {
        let label = if declare.is_some() {
            "Some(count)"
        } else {
            "None"
        };
        let mut probe = new_anim(None, Metadata::none())
            .map_err(|e| fail(CHECK, format!("animation_frame_encoder: {e}")))?;
        let begin_supported = match probe.begin(w, h, desc.clone(), declare) {
            Ok(_) => true,
            Err(err) if err.unsupported_operation().is_some() => false,
            Err(err) => return Err(fail(CHECK, format!("begin({label}): {err}"))),
        };
        if !begin_supported {
            continue;
        }
        // Empty finish after begin must fail.
        if probe.finish(None).is_ok() {
            return Err(fail(
                CHECK,
                format!("begin({label}): finish accepted 0 frames"),
            ));
        }

        // Invalid begin parameters must fail without publishing pending_output.
        for (bw, bh, bcount, desc_lbl) in [
            (0, h, declare, "zero width"),
            (w, 0, declare, "zero height"),
            (w, h, Some(0), "Some(0) frames"),
        ] {
            let mut a = new_anim(None, Metadata::none())
                .map_err(|e| fail(CHECK, format!("animation_frame_encoder: {e}")))?;
            if a.begin(bw, bh, desc.clone(), bcount).is_ok() {
                return Err(fail(CHECK, format!("begin accepted {desc_lbl}")));
            }
            if !a.pending_output().is_empty() {
                return Err(fail(
                    CHECK,
                    format!("refused begin({desc_lbl}) published pending_output"),
                ));
            }
        }
        if let Some(bad_fmt) = pick_unsupported_format(E::supported_pixel_formats()) {
            let mut a = new_anim(None, Metadata::none())
                .map_err(|e| fail(CHECK, format!("animation_frame_encoder: {e}")))?;
            match a.begin(w, h, bad_fmt.clone(), declare) {
                Ok(_) => {
                    return Err(fail(
                        CHECK,
                        format!("begin({label}) accepted unsupported format {bad_fmt:?}"),
                    ));
                }
                Err(err)
                    if err.unsupported_operation() == Some(&UnsupportedOperation::PixelFormat) => {}
                Err(err) => {
                    return Err(fail(
                        CHECK,
                        format!(
                            "begin({label}) unsupported format {bad_fmt:?}: expected PixelFormat, got {err}"
                        ),
                    ));
                }
            }
            if !a.pending_output().is_empty() {
                return Err(fail(
                    CHECK,
                    format!("refused begin({label}, unsupported format) published bytes"),
                ));
            }
        }

        // Double begin must fail (for BOTH None and Some(count), even AT_FINISH!).
        {
            let mut a = new_anim(None, Metadata::none())
                .map_err(|e| fail(CHECK, format!("animation_frame_encoder: {e}")))?;
            a.begin(w, h, desc.clone(), declare)
                .map_err(|e| fail(CHECK, format!("begin({label}): {e}")))?;
            if a.begin(w, h, desc.clone(), declare).is_ok() {
                return Err(fail(
                    CHECK,
                    format!("begin({label}): second begin accepted"),
                ));
            }
        }

        // begin after push_frame must fail.
        {
            let mut a = new_anim(None, Metadata::none())
                .map_err(|e| fail(CHECK, format!("animation_frame_encoder: {e}")))?;
            a.push_frame(first.as_slice(), d40, None)
                .map_err(|e| fail(CHECK, format!("push_frame: {e}")))?;
            if a.begin(w, h, desc.clone(), declare).is_ok() {
                return Err(fail(
                    CHECK,
                    format!("begin({label}) accepted after push_frame"),
                ));
            }
        }

        // Mismatched geometry or format after begin must fail.
        for (mw, mh, mfmt, mlbl) in [
            (w + 1, h, desc.clone(), "wrong width"),
            (w, h + 1, desc.clone(), "wrong height"),
            (w, h, pick_mismatch_format(&desc), "wrong format"),
        ] {
            let mut a = new_anim(None, Metadata::none())
                .map_err(|e| fail(CHECK, format!("animation_frame_encoder: {e}")))?;
            a.begin(w, h, desc.clone(), declare)
                .map_err(|e| fail(CHECK, format!("begin({label}): {e}")))?;
            let wrong = dummy_view(mw, mh, &mfmt);
            if a.push_frame(wrong.as_view(), d40, None).is_ok() {
                return Err(fail(
                    CHECK,
                    format!("begin({label}): push_frame accepted {mlbl}"),
                ));
            }
        }

        // Declared frame count enforcement (under-push & over-push, AT_FINISH or streaming!).
        if declare.is_some() {
            // Under-push: count - 1 frames -> finish must fail.
            let mut under = new_anim(None, Metadata::none())
                .map_err(|e| fail(CHECK, format!("animation_frame_encoder: {e}")))?;
            under
                .begin(w, h, desc.clone(), Some(count))
                .map_err(|e| fail(CHECK, format!("begin(Some({count})): {e}")))?;
            for (i, f) in frames[..frames.len() - 1].iter().enumerate() {
                under
                    .push_frame(
                        f.as_slice(),
                        FrameDuration::from_millis(40 + i as u32 * 10),
                        None,
                    )
                    .map_err(|e| fail(CHECK, format!("under-push frame {i}: {e}")))?;
            }
            if under.finish(None).is_ok() {
                return Err(fail(
                    CHECK,
                    format!("begin(Some({count})): finish accepted {} frames", count - 1),
                ));
            }

            // Over-push: count + 1 frames -> extra push_frame must fail without
            // mutating pending_output.
            let mut over = new_anim(None, Metadata::none())
                .map_err(|e| fail(CHECK, format!("animation_frame_encoder: {e}")))?;
            over.begin(w, h, desc.clone(), Some(count))
                .map_err(|e| fail(CHECK, format!("begin(Some({count})): {e}")))?;
            for (i, f) in frames.iter().enumerate() {
                over.push_frame(
                    f.as_slice(),
                    FrameDuration::from_millis(40 + i as u32 * 10),
                    None,
                )
                .map_err(|e| fail(CHECK, format!("over-push frame {i}: {e}")))?;
            }
            let pending_before = over.pending_output().len();
            if over.push_frame(first.as_slice(), d40, None).is_ok() {
                return Err(fail(
                    CHECK,
                    format!("begin(Some({count})): accepted frame {}", count + 1),
                ));
            }
            if over.pending_output().len() != pending_before {
                return Err(fail(
                    CHECK,
                    format!("begin(Some({count})): rejected over-push changed pending_output"),
                ));
            }
        }
    }

    // 3. Without begin: unsupported frame-0 format and frame-1 mismatch rejections.
    if let Some(bad_fmt) = pick_unsupported_format(E::supported_pixel_formats()) {
        let mut a = new_anim(None, Metadata::none())
            .map_err(|e| fail(CHECK, format!("animation_frame_encoder: {e}")))?;
        let wrong = dummy_view(w, h, &bad_fmt);
        match a.push_frame(wrong.as_view(), d40, None) {
            Ok(_) => {
                return Err(fail(
                    CHECK,
                    format!("push_frame (no begin) accepted unsupported format {bad_fmt:?}"),
                ));
            }
            Err(err) if err.unsupported_operation() == Some(&UnsupportedOperation::PixelFormat) => {
            }
            Err(err) => {
                return Err(fail(
                    CHECK,
                    format!(
                        "push_frame (no begin) unsupported format {bad_fmt:?}: expected PixelFormat, got {err}"
                    ),
                ));
            }
        }
    }
    for (mw, mh, mfmt, mlbl) in [
        (w + 1, h, desc.clone(), "wrong width"),
        (w, h + 1, desc.clone(), "wrong height"),
        (w, h, pick_mismatch_format(&desc), "wrong format"),
    ] {
        let mut a = new_anim(None, Metadata::none())
            .map_err(|e| fail(CHECK, format!("animation_frame_encoder: {e}")))?;
        a.push_frame(first.as_slice(), d40, None)
            .map_err(|e| fail(CHECK, format!("frame 0: {e}")))?;
        let pending_before = a.pending_output().len();
        let wrong = dummy_view(mw, mh, &mfmt);
        if a.push_frame(wrong.as_view(), d40, None).is_ok() {
            return Err(fail(
                CHECK,
                format!("push_frame frame 1 (no begin) accepted {mlbl}"),
            ));
        }
        if a.pending_output().len() != pending_before {
            return Err(fail(
                CHECK,
                format!("rejected frame 1 ({mlbl}) changed pending_output"),
            ));
        }
    }

    // 4. Strided PixelView frames (no begin, begin(None), begin(Some(count))).
    for (label, use_begin) in [
        ("strided no-begin", None),
        ("strided begin(None)", Some(None)),
        ("strided begin(Some(count))", Some(Some(count))),
    ] {
        if let Some(bytes) =
            encode_anim_pattern_typed(enc, frames, use_begin, true, Metadata::none())
                .map_err(|e| fail(CHECK, format!("{label}: {e}")))?
        {
            let (_, got) = decode_anim_with_hint(dec, &bytes, zencodec::OrientationHint::Preserve)
                .map_err(|e| fail(CHECK, format!("{label} decode: {e}")))?;
            if got != canonical_decoded {
                return Err(fail(
                    CHECK,
                    format!("{label}: decoded frames/durations differ from tightly-packed encode"),
                ));
            }
        }
    }

    // 5. Cancellation (pre-cancelled Pulse on push_frame and finish) & max_frames(1).
    {
        let mut a = new_anim(None, Metadata::none())
            .map_err(|e| fail(CHECK, format!("animation_frame_encoder: {e}")))?;
        if a.push_frame(first.as_slice(), d40, Some(cancelled_pulse()))
            .is_ok()
        {
            return Err(fail(CHECK, "push_frame ignored pre-cancelled Pulse"));
        }
    }
    {
        let mut a = new_anim(None, Metadata::none())
            .map_err(|e| fail(CHECK, format!("animation_frame_encoder: {e}")))?;
        a.push_frame(first.as_slice(), d40, None)
            .map_err(|e| fail(CHECK, format!("frame 0 before cancel finish: {e}")))?;
        if a.finish(Some(cancelled_pulse())).is_ok() {
            return Err(fail(CHECK, "finish ignored pre-cancelled Pulse"));
        }
    }
    {
        let lim = ResourceLimits::none().with_max_frames(1);
        if let Ok(mut a) = new_anim(Some(lim), Metadata::none()) {
            let mut failed = false;
            for (i, f) in frames[..2].iter().enumerate() {
                if a.push_frame(
                    f.as_slice(),
                    FrameDuration::from_millis(40 + i as u32 * 10),
                    None,
                )
                .is_err()
                {
                    failed = true;
                    break;
                }
            }
            if !failed && a.finish(None).is_ok() {
                return Err(fail(CHECK, "animation encoder ignored max_frames(1) limit"));
            }
        }
    }

    // 6. Orientation display preservation on animation encode + OrientationHint::Correct decode.
    let rot_meta = zenmeta::metadata::filter(
        &Metadata::none().with_orientation(Orientation::Rotate90),
        &MetadataPolicy::ColorAndRotation,
    );
    let rot_bytes = encode_anim_pattern_typed(enc, frames, None, false, rot_meta)
        .map_err(|e| fail(CHECK, format!("oriented animation encode: {e}")))?
        .ok_or_else(|| fail(CHECK, "oriented animation encode declined"))?;
    let (preserve_ori, preserve_frames) =
        decode_anim_with_hint(dec, &rot_bytes, zencodec::OrientationHint::Preserve)
            .map_err(|e| fail(CHECK, format!("oriented animation decode: {e}")))?;
    if preserve_frames.len() != canonical_decoded.len() {
        return Err(fail(
            CHECK,
            "oriented animation frame count differs from canonical encode",
        ));
    }
    for (i, ((gpx, gdur), (wpx, wdur))) in
        preserve_frames.iter().zip(&canonical_decoded).enumerate()
    {
        if gdur != wdur || render(gpx, preserve_ori) != render(wpx, Orientation::Rotate90) {
            return Err(fail(
                CHECK,
                format!(
                    "oriented animation frame {i}: displayed pixels or duration not preserved (decoded orientation = {preserve_ori:?})"
                ),
            ));
        }
    }
    match dec
        .clone()
        .job()
        .with_orientation(zencodec::OrientationHint::Correct)
        .animation_frame_decoder(Cow::Borrowed(&rot_bytes), &[])
    {
        Ok(mut d) => {
            if d.info().orientation != Orientation::Identity {
                return Err(fail(
                    CHECK,
                    format!(
                        "OrientationHint::Correct animation decoder left orientation {:?} instead of Identity",
                        d.info().orientation
                    ),
                ));
            }
            for (i, (wpx, wdur)) in canonical_decoded.iter().enumerate() {
                let want_px = render(wpx, Orientation::Rotate90);
                let f = d
                    .render_next_frame(None)
                    .map_err(|e| fail(CHECK, format!("Correct borrowed frame {i}: {e}")))?
                    .ok_or_else(|| fail(CHECK, format!("Correct borrowed frame {i} missing")))?;
                if f.duration() != *wdur || grab_ref(f.pixels()) != want_px {
                    return Err(fail(
                        CHECK,
                        format!("OrientationHint::Correct frame {i} disagrees with Rotate90"),
                    ));
                }
            }
            // Owned + sink parity under OrientationHint::Correct.
            let mut d_owned = dec
                .clone()
                .job()
                .with_orientation(zencodec::OrientationHint::Correct)
                .animation_frame_decoder(Cow::Borrowed(&rot_bytes), &[])
                .map_err(|e| fail(CHECK, format!("Correct owned anim dec: {e}")))?;
            let mut d_sink = dec
                .clone()
                .job()
                .with_orientation(zencodec::OrientationHint::Correct)
                .animation_frame_decoder(Cow::Borrowed(&rot_bytes), &[])
                .map_err(|e| fail(CHECK, format!("Correct sink anim dec: {e}")))?;
            for (i, (wpx, _)) in canonical_decoded.iter().enumerate() {
                let want_px = render(wpx, Orientation::Rotate90);
                let owned = d_owned
                    .render_next_frame_owned(None)
                    .map_err(|e| fail(CHECK, format!("Correct owned frame {i}: {e}")))?
                    .ok_or_else(|| fail(CHECK, format!("Correct owned frame {i} missing")))?;
                if grab(owned.pixels()) != want_px {
                    return Err(fail(
                        CHECK,
                        format!("OrientationHint::Correct owned frame {i} disagrees"),
                    ));
                }
                let mut sink = CollectSink::default();
                let completion = d_sink
                    .render_next_frame_to_sink(None, &mut sink)
                    .map_err(|e| fail(CHECK, format!("Correct sink frame {i}: {e}")))?
                    .ok_or_else(|| fail(CHECK, format!("Correct sink frame {i} missing")))?;
                sink.verify_completion(&completion)
                    .map_err(|e| fail(CHECK, format!("Correct sink frame {i}: {e}")))?;
                if sink
                    .into_pixels()
                    .map_err(|e| fail(CHECK, format!("Correct sink frame {i}: {e}")))?
                    != want_px
                {
                    return Err(fail(
                        CHECK,
                        format!("OrientationHint::Correct sink frame {i} disagrees"),
                    ));
                }
            }
        }
        Err(err) if err.unsupported_operation().is_some() => {}
        Err(err) => {
            return Err(fail(
                CHECK,
                format!("OrientationHint::Correct animation decoder failed: {err}"),
            ));
        }
    }

    Ok(())
}

/// Verify [`AnimationFrameEncoder`] conformance across both typed
/// (`EncodeJob::animation_frame_encoder`) and type-erased
/// (`DynEncodeJob::into_animation_frame_encoder`) dispatch paths.
///
/// Works for both lossless and deterministic lossy animation encoders by
/// comparing strided, `begin`-declared, oriented, and erased runs against the
/// decoder output of the codec's own canonical tightly-packed animation encode.
///
/// Covers:
/// - Capability honesty when `animation` is false (typed + erased).
/// - Empty `finish` refusal, invalid `begin` refusal without `pending_output`,
///   double-`begin` refusal (both `None` and `Some(count)` even on `AT_FINISH`),
///   `begin`-after-`push_frame` refusal, and under-push / over-push refusal.
/// - Canvas width, height, and `PixelFormat` consistency both with and without
///   `begin`.
/// - Strided `PixelView` (`0xDE` padding canary) and typed/erased parity.
/// - Pre-cancelled `Pulse` and `ResourceLimits::with_max_frames(1)` enforcement.
/// - Orientation (`Rotate90`) display preservation across frames and
///   `OrientationHint::Correct` animation decode parity.
pub fn check_animation_encoder_contract<E, D>(enc: E, dec: D, frames: &[TestImage]) -> Conformance
where
    E: EncoderConfig + 'static,
    D: DecoderConfig + 'static,
    <E::Job as EncodeJob>::Enc: Encoder<Error = E::Error> + Send,
    <E::Job as EncodeJob>::RowEnc: RowEncoder<Error = E::Error> + Send,
    <E::Job as EncodeJob>::AnimationFrameEnc: AnimationFrameEncoder,
{
    const CHECK: &str = "animation_encoder_contract";
    check_animation_encoder_typed(&enc, &dec, frames)?;

    if !E::capabilities().animation() {
        match enc.dyn_job().into_animation_frame_encoder() {
            Err(err)
                if zencodec::find_cause::<UnsupportedOperation>(err.as_ref())
                    == Some(&UnsupportedOperation::AnimationEncode) =>
            {
                return Ok(());
            }
            Err(err) => {
                return Err(fail(
                    CHECK,
                    format!("erased animation refusal lost AnimationEncode: {err}"),
                ));
            }
            Ok(mut a) => {
                let first = frames
                    .first()
                    .ok_or_else(|| fail(CHECK, "no frames supplied"))?;
                match a.push_frame(first.as_slice(), FrameDuration::from_millis(40), None) {
                    Err(err)
                        if zencodec::find_cause::<UnsupportedOperation>(err.as_ref())
                            == Some(&UnsupportedOperation::AnimationEncode) =>
                    {
                        return Ok(());
                    }
                    other => {
                        return Err(fail(
                            CHECK,
                            format!("erased animation refusal unexpected result: {other:?}"),
                        ));
                    }
                }
            }
        }
    }

    let first = &frames[0];
    let (w, h) = (first.width, first.height);
    let desc = first.strip(0, 1).format().clone();
    let count = frames.len() as u32;
    let d40 = FrameDuration::from_millis(40);

    let canonical_bytes = encode_anim_pattern_typed(&enc, frames, None, false, Metadata::none())
        .map_err(|e| fail(CHECK, format!("canonical animation encode: {e}")))?
        .ok_or_else(|| fail(CHECK, "canonical animation encode declined"))?;
    let (_, canonical_decoded) =
        decode_anim_with_hint(&dec, &canonical_bytes, zencodec::OrientationHint::Preserve)
            .map_err(|e| fail(CHECK, format!("decode canonical animation: {e}")))?;

    // Erased strided parity (no begin, begin(None), begin(Some(count))).
    for (label, use_begin) in [
        ("erased strided no-begin", None),
        ("erased strided begin(None)", Some(None)),
        ("erased strided begin(Some(count))", Some(Some(count))),
    ] {
        let mut job = enc.dyn_job();
        job.set_loop_count(Some(0));
        let mut a = job
            .into_animation_frame_encoder()
            .map_err(|e| fail(CHECK, format!("{label}: {e}")))?;
        let mut out = Vec::new();
        if let Some(declare) = use_begin {
            match a.begin(w, h, desc.clone(), declare) {
                Ok(_) => {}
                Err(err)
                    if zencodec::find_cause::<UnsupportedOperation>(err.as_ref()).is_some() =>
                {
                    continue;
                }
                Err(err) => return Err(fail(CHECK, format!("{label} begin: {err}"))),
            }
            a.take_output(&mut out);
        }
        for (i, f) in frames.iter().enumerate() {
            let (storage, stride) = strided_strip_storage(f, 0, f.height);
            let view = PixelView::new(storage.as_bytes(), f.width, f.height, stride, &desc)
                .map_err(|e| fail(CHECK, e.to_string()))?;
            a.push_frame(view, FrameDuration::from_millis(40 + i as u32 * 10), None)
                .map_err(|e| fail(CHECK, format!("{label} frame {i}: {e}")))?;
            a.take_output(&mut out);
        }
        let tail = a
            .finish(None)
            .map_err(|e| fail(CHECK, format!("{label} finish: {e}")))?;
        out.extend_from_slice(tail.data());
        let (_, got) = decode_anim_with_hint(&dec, &out, zencodec::OrientationHint::Preserve)
            .map_err(|e| fail(CHECK, format!("{label} decode: {e}")))?;
        if got != canonical_decoded {
            return Err(fail(
                CHECK,
                format!("{label}: decoded frames/durations differ from typed canonical encode"),
            ));
        }
    }

    // Erased mismatch refusal (frame 1 wrong width without begin).
    {
        let mut a = enc
            .dyn_job()
            .into_animation_frame_encoder()
            .map_err(|e| fail(CHECK, format!("erased anim: {e}")))?;
        a.push_frame(first.as_slice(), d40, None)
            .map_err(|e| fail(CHECK, format!("erased frame 0: {e}")))?;
        let pending_before = a.pending_output().len();
        let wrong = dummy_view(w + 1, h, &desc);
        if a.push_frame(wrong.as_view(), d40, None).is_ok() {
            return Err(fail(
                CHECK,
                "erased push_frame accepted frame 1 with wrong width",
            ));
        }
        if a.pending_output().len() != pending_before {
            return Err(fail(
                CHECK,
                "erased rejected frame 1 width mismatch changed pending_output",
            ));
        }
    }

    Ok(())
}
