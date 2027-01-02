//! Black-box conformance invariants for decoder `preferred: &[PixelFormat]` handling.
//!
//! Catches precedence bugs, silent color relabeling, live-alpha erasure or mode
//! flips, unintended precision/HDR/linear narrowing, and cross-path divergence
//! across one-shot, erased, push-sink, and streaming decode without assuming
//! internal implementation details.

use std::borrow::Cow;

use zencodec::decode::{
    Decode, DecodeJob, DecoderConfig, DynDecoderConfig, StreamingDecode, can_represent_losslessly,
    effective_channel_bits, retarget_format_layout,
};
use zencodec::operation::DecodeOptions;
use zencodec::{CodecSet, ImageFormat};
use zenpixels::{
    AlphaMode, BitPacking, ChannelOrder, ColorSpace, PixelBuf, PixelFormat, PixelView, Primaries,
    SampleClaims, SampleLayout, SampleType, SignalRange, Transfer,
};

use super::{CollectSink, Conformance, Pixels, check_lossless_rgb_samples, fail, grab, grab_ref};

const CHECK: &str = "decode preference invariants";

/// Precision policy a decoder declares for non-empty `preferred: &[PixelFormat]` lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PreferencePolicy {
    /// Never narrows precision on a `preferred` request
    /// ([`zencodec::decode::DecodeNegotiationPolicy::LosslessOnly`]).
    LosslessOnly,
    /// May honor an explicitly requested gamma-encoded SDR depth reduction when
    /// no lossless entry in `preferred` matches
    /// ([`zencodec::decode::DecodeNegotiationPolicy::PreferLosslessThenRequested`]).
    AllowSdrReduction,
}

/// Verify black-box `preferred: &[PixelFormat]` invariants on a fixture.
///
/// Decodes `bytes` natively (`preferred = &[]`) to establish the decoder's
/// authoritative native format and pixels, then probes:
///
/// 1. **Rank precedence under color mismatch**: `[wrong_color_same, wrong_color_alt]`
///    must keep native output rather than skipping rank 0 to take a rank-1 layout fallback.
/// 2. **Rank-0 layout vs rank-1 exact color**: `[wrong_color_same, native_color_alt]`
///    must keep native output rather than letting a lower-rank exact color override
///    a higher-rank native layout.
/// 3. **Color, alpha, and sample preservation on layout hints**: `[wrong_color_alt]`
///    must either keep native output or produce `alt` losslessly without relabeling
///    color or altering live alpha (verifying exact RGB(A)/BGR(A) and Gray→RGB samples).
/// 4. **Live alpha guards** (when native has `Straight` or `Premultiplied` alpha and
///    at least one active pixel is non-opaque): must never drop alpha or flip
///    `Straight ↔ Premultiplied`.
/// 5. **Precision, linear-light, and HDR guards** (when native depth `> 8` bits):
///    `[narrow_8bit, lossless]` and `DecodeOptions::prefer_layouts([narrow_8bit])`
///    must preserve `> 8`-bit lossless output under both policies; `[narrow_8bit]`
///    alone must stay `> 8` bits for [`PreferencePolicy::LosslessOnly`], HDR,
///    linear-light, or out-of-unit float sources, and for
///    [`PreferencePolicy::AllowSdrReduction`] on gamma-encoded SDR sources must
///    still preserve native color space and live alpha mode if it narrows.
/// 6. **Cross-path parity**: every probe verifies identical output `PixelFormat`
///    and active pixels across typed `decoder`, `dyn_job().into_decoder`, typed and
///    erased `push_decoder`, and (when declared) typed and erased `streaming_decoder`.
pub fn check_decode_preference_invariants<D: DecoderConfig + 'static>(
    decoder: D,
    bytes: &[u8],
    policy: PreferencePolicy,
) -> Conformance {
    let (native, info_format) =
        decode_verified_paths(&decoder, bytes, &[], "native baseline (&[])")?;
    let native_pixels = grab(native.as_view());
    let native_fmt = native.format().clone();
    let live_transparent = has_non_opaque_alpha(native.as_view());
    let claims = SampleClaims::NONE.with_all_opaque(!live_transparent);
    let supported = D::supported_pixel_formats();
    let alt_layout = pick_alternate_lossless_layout(&native_fmt, supported, claims);

    // 1 & 2. Rank precedence with color mismatch on native layout.
    if let (Some(wrong_same), Some(alt)) = (
        contrasting_color_format(&native_fmt, native_fmt.layout()),
        alt_layout,
    ) {
        if let Some(wrong_alt) = contrasting_color_format(&native_fmt, alt) {
            let prefs = [wrong_same.clone(), wrong_alt.clone()];
            let (actual, _) = decode_verified_paths(
                &decoder,
                bytes,
                &prefs,
                "rank-0 color-mismatch layout vs rank-1 layout",
            )?;
            if grab(actual.as_view()) != native_pixels {
                return Err(fail(
                    CHECK,
                    format!(
                        "preferred [wrong_color_same, wrong_color_alt] ({prefs:?}) returned {:?} instead of native {:?}",
                        actual.format(),
                        native_fmt,
                    ),
                ));
            }

            // 3. Single contrasting-color layout hint must preserve color, alpha, and samples.
            let single = [wrong_alt];
            let (actual, _) =
                decode_verified_paths(&decoder, bytes, &single, "single layout hint")?;
            check_lossless_or_native(
                native.as_view(),
                &native_pixels,
                actual.as_view(),
                alt,
                claims,
                "single layout hint",
            )?;
        }

        if let Some(native_alt) = retarget_for_probe(&native_fmt, alt, AlphaMode::Straight)
            .or_else(|| retarget_for_probe(&native_fmt, alt, AlphaMode::Opaque))
        {
            let prefs = [wrong_same, native_alt];
            let (actual, _) = decode_verified_paths(
                &decoder,
                bytes,
                &prefs,
                "rank-0 layout vs rank-1 exact color",
            )?;
            if grab(actual.as_view()) != native_pixels {
                return Err(fail(
                    CHECK,
                    format!(
                        "preferred [wrong_color_same, native_color_alt] ({prefs:?}) returned {:?} instead of native {:?}",
                        actual.format(),
                        native_fmt,
                    ),
                ));
            }
        }
    }

    // 4. Live alpha guards (only when at least one pixel has non-opaque alpha).
    if live_transparent {
        if let Some(no_alpha_layout) = pick_alpha_dropped_layout(&native_fmt, supported)
            && let Some(no_alpha_fmt) =
                retarget_for_probe(&native_fmt, no_alpha_layout, AlphaMode::None)
        {
            let prefs = [no_alpha_fmt];
            let (actual, _) =
                decode_verified_paths(&decoder, bytes, &prefs, "live alpha drop guard")?;
            if actual.format().alpha() != native_fmt.alpha()
                || !actual.format().order().has_alpha_slot()
                || !can_represent_losslessly(&native_fmt, actual.format(), SampleClaims::NONE)
            {
                return Err(fail(
                    CHECK,
                    format!(
                        "decoder dropped or altered live alpha on {prefs:?}: native {:?}, got {:?}",
                        native_fmt,
                        actual.format(),
                    ),
                ));
            }
        }

        let other_alpha = match native_fmt.alpha() {
            AlphaMode::Straight => AlphaMode::Premultiplied,
            AlphaMode::Premultiplied => AlphaMode::Straight,
            _ => unreachable!("live_transparent only true for Straight or Premultiplied"),
        };
        if let Ok(same_other_alpha) = native_fmt.clone().with_alpha(other_alpha) {
            let single = [same_other_alpha.clone()];
            let (actual, _) =
                decode_verified_paths(&decoder, bytes, &single, "same-layout alpha-mode guard")?;
            if grab(actual.as_view()) != native_pixels {
                return Err(fail(
                    CHECK,
                    format!(
                        "preferred same layout with {:?} altered native {:?} to {:?}",
                        other_alpha,
                        native_fmt,
                        actual.format(),
                    ),
                ));
            }

            if let Some(alt) = alt_layout.filter(|l| l.order().has_alpha_slot())
                && let Some(alt_same_alpha) =
                    retarget_for_probe(&native_fmt, alt, native_fmt.alpha())
                && let Ok(alt_other_alpha) = alt_same_alpha.clone().with_alpha(other_alpha)
            {
                let ranked = [same_other_alpha, alt_same_alpha];
                let (actual, _) = decode_verified_paths(
                    &decoder,
                    bytes,
                    &ranked,
                    "rank-0 alpha-mismatch vs rank-1 alt",
                )?;
                if grab(actual.as_view()) != native_pixels {
                    return Err(fail(
                        CHECK,
                        format!(
                            "preferred [same_other_alpha, alt_same_alpha] returned {:?} instead of native {:?}",
                            actual.format(),
                            native_fmt,
                        ),
                    ));
                }

                let alt_only = [alt_other_alpha];
                let (actual, _) = decode_verified_paths(
                    &decoder,
                    bytes,
                    &alt_only,
                    "alt layout alpha-mode guard",
                )?;
                if actual.format().alpha() != native_fmt.alpha() {
                    return Err(fail(
                        CHECK,
                        format!(
                            "preferred alt layout with {:?} flipped live alpha mode from {:?} to {:?}",
                            other_alpha,
                            native_fmt.alpha(),
                            actual.format().alpha(),
                        ),
                    ));
                }
                check_lossless_or_native(
                    native.as_view(),
                    &native_pixels,
                    actual.as_view(),
                    alt,
                    SampleClaims::NONE,
                    "alt layout alpha-mode guard",
                )?;
            }
        }
    }

    // 5. Precision, linear-light, and HDR guards for >8-bit native sources.
    let native_bits = effective_channel_bits(&native_fmt);
    if native_bits > 8
        && let Some(narrow_layout) = pick_narrow_8bit_layout(&native_fmt, supported)
        && let Some(narrow_pref) = contrasting_color_format(&native_fmt, narrow_layout)
            .or_else(|| retarget_for_probe(&native_fmt, narrow_layout, AlphaMode::Straight))
    {
        // 5a. [narrow_8bit, lossless] must keep >= native_bits under both policies.
        let mut lossless_targets = vec![native_fmt.clone()];
        if let Some(alt) = alt_layout.filter(|&l| {
            retarget_for_probe(&native_fmt, l, AlphaMode::Opaque)
                .is_some_and(|f| effective_channel_bits(&f) >= native_bits)
        }) && let Some(alt_fmt) = retarget_for_probe(&native_fmt, alt, AlphaMode::Straight)
            .or_else(|| retarget_for_probe(&native_fmt, alt, AlphaMode::Opaque))
        {
            lossless_targets.push(alt_fmt);
        }
        for lossless_target in lossless_targets {
            let prefs = [narrow_pref.clone(), lossless_target];
            let (actual, _) = decode_verified_paths(
                &decoder,
                bytes,
                &prefs,
                "narrow preference before lossless entry",
            )?;
            if effective_channel_bits(actual.format()) < native_bits
                || !can_represent_losslessly(&native_fmt, actual.format(), claims)
            {
                return Err(fail(
                    CHECK,
                    format!(
                        "preferred [narrow_8bit, lossless] ({prefs:?}) narrowed or lost fidelity: native {:?}, got {:?}",
                        native_fmt,
                        actual.format(),
                    ),
                ));
            }
        }

        // 5b. DecodeOptions::prefer_layouts([narrow_layout]) must stay lossless for both policies.
        if let Some(format) = resolve_registered_format::<D>(info_format) {
            let codecs = CodecSet::new().with_decoder(decoder.clone());
            let out = DecodeOptions::new()
                .with_format(format)
                .prefer_layouts([narrow_layout])
                .decode(&codecs, bytes)
                .map_err(|e| fail(CHECK, format!("prefer_layouts([narrow_8bit]) failed: {e}")))?;
            let pixels = out.pixels();
            let actual_fmt = pixels.format();
            if effective_channel_bits(actual_fmt) < native_bits
                || !can_represent_losslessly(&native_fmt, actual_fmt, claims)
            {
                return Err(fail(
                    CHECK,
                    format!(
                        "DecodeOptions::prefer_layouts([{narrow_layout:?}]) narrowed native {native_fmt:?} to {actual_fmt:?}",
                    ),
                ));
            }
        }

        // 5c. [narrow_8bit] alone.
        let single_narrow = [narrow_pref];
        let (actual, _) = decode_verified_paths(
            &decoder,
            bytes,
            &single_narrow,
            "single 8-bit narrow request",
        )?;
        let must_keep_depth = policy == PreferencePolicy::LosslessOnly
            || refuses_eight_bit_reduction(&native_fmt, native.as_view());
        if must_keep_depth {
            if effective_channel_bits(actual.format()) < native_bits
                || !can_represent_losslessly(&native_fmt, actual.format(), claims)
            {
                return Err(fail(
                    CHECK,
                    format!(
                        "decoder narrowed protected source ({policy:?}) on {single_narrow:?}: native {:?}, got {:?}",
                        native_fmt,
                        actual.format(),
                    ),
                ));
            }
        } else {
            let actual_pixels = grab(actual.as_view());
            if actual_pixels != native_pixels {
                let actual_fmt = actual.format();
                if actual_fmt.layout() != narrow_layout {
                    return Err(fail(
                        CHECK,
                        format!(
                            "SDR narrow request {single_narrow:?} returned unexpected layout {:?} (expected native {:?} or {:?})",
                            actual_fmt.layout(),
                            native_fmt.layout(),
                            narrow_layout,
                        ),
                    ));
                }
                if live_transparent && actual_fmt.alpha() != native_fmt.alpha() {
                    return Err(fail(
                        CHECK,
                        format!(
                            "SDR narrow request flipped live alpha from {:?} to {:?}",
                            native_fmt.alpha(),
                            actual_fmt.alpha(),
                        ),
                    ));
                }
                if native_fmt.color().clone().with_alpha(actual_fmt.alpha()) != *actual_fmt.color()
                {
                    return Err(fail(
                        CHECK,
                        format!(
                            "SDR narrow request silently changed color space from {:?} to {:?}",
                            native_fmt.color(),
                            actual_fmt.color(),
                        ),
                    ));
                }
            }
        }
    }

    Ok(())
}

fn resolve_registered_format<D: DecoderConfig>(info_format: ImageFormat) -> Option<ImageFormat> {
    let formats = D::formats();
    if formats.contains(&info_format) {
        Some(info_format)
    } else {
        formats.first().copied()
    }
}

fn decode_verified_paths<D: DecoderConfig + 'static>(
    decoder: &D,
    bytes: &[u8],
    preferred: &[PixelFormat],
    context: &str,
) -> Result<(PixelBuf, ImageFormat), super::Failure> {
    let typed_out = decoder
        .clone()
        .job()
        .decoder(Cow::Borrowed(bytes), preferred)
        .and_then(|d| d.decode())
        .map_err(|e| fail(CHECK, format!("{context}: typed decode failed: {e}")))?;
    let info_format = typed_out.info().format;
    let typed_buf = typed_out.into_buffer();
    let expected = grab(typed_buf.as_view());

    let erased = decoder
        .dyn_job()
        .into_decoder(Cow::Borrowed(bytes), preferred)
        .and_then(|d| d.decode())
        .map_err(|e| fail(CHECK, format!("{context}: erased decode failed: {e}")))?;
    if grab(erased.pixels()) != expected {
        return Err(fail(
            CHECK,
            format!(
                "{context}: erased decode ({:?}) disagreed with typed decode ({:?})",
                erased.pixels().format(),
                typed_buf.format(),
            ),
        ));
    }

    for erased_push in [false, true] {
        let mut sink = CollectSink::default();
        let completion = if erased_push {
            decoder
                .dyn_job()
                .push_decode(Cow::Borrowed(bytes), &mut sink, preferred)
                .map_err(|e| fail(CHECK, format!("{context}: erased push_decode failed: {e}")))?
        } else {
            decoder
                .clone()
                .job()
                .push_decoder(Cow::Borrowed(bytes), &mut sink, preferred)
                .map_err(|e| fail(CHECK, format!("{context}: typed push_decoder failed: {e}")))?
        };
        sink.verify_completion(&completion)
            .map_err(|e| fail(CHECK, format!("{context}: push_decoder completion: {e}")))?;
        let pushed = sink
            .into_pixels()
            .map_err(|e| fail(CHECK, format!("{context}: push_decoder pixels: {e}")))?;
        if pushed != expected {
            let label = if erased_push { "erased" } else { "typed" };
            return Err(fail(
                CHECK,
                format!(
                    "{context}: {label} push_decoder ({:?}) disagreed with typed decode ({:?})",
                    pushed.desc,
                    typed_buf.format(),
                ),
            ));
        }
    }

    if D::capabilities().streaming() {
        let mut typed_stream = decoder
            .clone()
            .job()
            .streaming_decoder(Cow::Borrowed(bytes), preferred)
            .map_err(|e| {
                fail(
                    CHECK,
                    format!("{context}: typed streaming_decoder failed: {e}"),
                )
            })?;
        let mut erased_stream = decoder
            .dyn_job()
            .into_streaming_decoder(Cow::Borrowed(bytes), preferred)
            .map_err(|e| {
                fail(
                    CHECK,
                    format!("{context}: erased streaming_decoder failed: {e}"),
                )
            })?;
        let expected_view = typed_buf.as_view();
        for erased_mode in [false, true] {
            let label = if erased_mode { "erased" } else { "typed" };
            let mut next_y = 0u32;
            loop {
                let batch = if erased_mode {
                    erased_stream.next_batch().map_err(|e| {
                        fail(
                            CHECK,
                            format!("{context}: {label} streaming batch failed: {e}"),
                        )
                    })?
                } else {
                    typed_stream.next_batch().map_err(|e| {
                        fail(
                            CHECK,
                            format!("{context}: {label} streaming batch failed: {e}"),
                        )
                    })?
                };
                let Some((y, rows)) = batch else { break };
                if y != next_y || rows.height() == 0 {
                    return Err(fail(
                        CHECK,
                        format!(
                            "{context}: {label} streaming_decoder yielded unexpected coordinates y={y}, expected {next_y}, height={}",
                            rows.height()
                        ),
                    ));
                }
                let span = expected_view
                    .sub_rows(y, rows.height())
                    .map_err(|e| fail(CHECK, format!("{context}: streaming row bounds: {e}")))?;
                if grab_ref(&rows) != grab_ref(&span) {
                    return Err(fail(
                        CHECK,
                        format!(
                            "{context}: {label} streaming_decoder ({:?}) disagreed with typed decode ({:?}) at row {y}",
                            rows.format(),
                            typed_buf.format(),
                        ),
                    ));
                }
                next_y += rows.height();
            }
            if next_y != expected_view.height() {
                return Err(fail(
                    CHECK,
                    format!(
                        "{context}: {label} streaming_decoder ended at row {next_y}, expected {}",
                        expected_view.height()
                    ),
                ));
            }
        }
    }

    Ok((typed_buf, info_format))
}

fn check_lossless_or_native(
    native: PixelView<'_>,
    native_pixels: &Pixels,
    actual: PixelView<'_>,
    expected_alt: SampleLayout,
    claims: SampleClaims,
    context: &str,
) -> Conformance {
    if grab_ref(&actual) == *native_pixels {
        return Ok(());
    }
    let src = native.format();
    let dst = actual.format();
    if dst.layout() != expected_alt {
        return Err(fail(
            CHECK,
            format!(
                "{context}: returned unexpected layout {:?} (expected native {:?} or requested {:?})",
                dst.layout(),
                src.layout(),
                expected_alt,
            ),
        ));
    }
    if !can_represent_losslessly(src, dst, claims) {
        return Err(fail(
            CHECK,
            format!(
                "{context}: output {:?} is not a lossless representation of native {:?}",
                dst, src,
            ),
        ));
    }
    if is_full_u8_or_u16_rgb_family(src) && is_full_u8_or_u16_rgb_family(dst) {
        check_lossless_rgb_samples(native, actual)?;
    } else if is_full_u8_or_u16_gray_family(src) && is_full_u8_or_u16_rgb_family(dst) {
        check_lossless_gray_to_rgb_samples(native, actual)?;
    }
    Ok(())
}

fn is_full_u8_or_u16_rgb_family(format: &PixelFormat) -> bool {
    matches!(
        format.order(),
        ChannelOrder::Rgb | ChannelOrder::Bgr | ChannelOrder::Rgba | ChannelOrder::Bgra
    ) && matches!(format.layout().sample(), SampleType::U8 | SampleType::U16)
        && format.layout().packing() == BitPacking::Full
}

fn is_full_u8_or_u16_gray_family(format: &PixelFormat) -> bool {
    matches!(format.order(), ChannelOrder::Gray | ChannelOrder::GrayAlpha)
        && matches!(format.layout().sample(), SampleType::U8 | SampleType::U16)
        && format.layout().packing() == BitPacking::Full
}

fn check_lossless_gray_to_rgb_samples(native: PixelView<'_>, actual: PixelView<'_>) -> Conformance {
    let src = native.format();
    let dst = actual.format();
    if native.size() != actual.size() {
        return Err(fail(CHECK, "gray -> RGB changed dimensions"));
    }
    let narrow = src.range() == Some(SignalRange::Narrow);
    let src_bpp = src.layout().bytes_per_pixel();
    let dst_bpp = dst.layout().bytes_per_pixel();
    let src_w = src.layout().sample().byte_size();
    let dst_w = dst.layout().sample().byte_size();
    let read = |bytes: &[u8], w: usize, is_color: bool| -> u16 {
        if w == 1 {
            u16::from(bytes[0]) * if narrow && is_color { 256 } else { 257 }
        } else {
            u16::from_ne_bytes([bytes[0], bytes[1]])
        }
    };
    for y in 0..native.height() {
        let before = native.row(y).chunks_exact(src_bpp);
        let after = actual.row(y).chunks_exact(dst_bpp);
        for (x, (g, rgb)) in before.zip(after).enumerate() {
            let y_val = read(&g[..src_w], src_w, true);
            let a_src = if src.order().has_alpha_slot() {
                read(&g[src_w..2 * src_w], src_w, false)
            } else {
                u16::MAX
            };
            let c0 = read(&rgb[..dst_w], dst_w, true);
            let c1 = read(&rgb[dst_w..2 * dst_w], dst_w, true);
            let c2 = read(&rgb[2 * dst_w..3 * dst_w], dst_w, true);
            let a_dst = if dst.order().has_alpha_slot() {
                read(&rgb[3 * dst_w..4 * dst_w], dst_w, false)
            } else {
                u16::MAX
            };
            if [c0, c1, c2, a_dst] != [y_val, y_val, y_val, a_src] {
                return Err(fail(
                    CHECK,
                    format!(
                        "gray -> RGB sample mismatch at ({x}, {y}): expected [{y_val}, {y_val}, {y_val}, {a_src}], got [{c0}, {c1}, {c2}, {a_dst}]"
                    ),
                ));
            }
        }
    }
    Ok(())
}

fn retarget_for_probe(
    source: &PixelFormat,
    layout: SampleLayout,
    added_alpha: AlphaMode,
) -> Option<PixelFormat> {
    if source.order().is_gray_family() == layout.order().is_gray_family() {
        return retarget_format_layout(source, layout, added_alpha);
    }
    if source.order().is_gray_family() && layout.order().is_rgb_family() {
        let ColorSpace::Gray {
            transfer,
            range,
            diffuse_white,
            ..
        } = *source.color()
        else {
            return None;
        };
        let alpha = if layout.order().has_padding_slot() {
            AlphaMode::Undefined
        } else if !layout.order().has_alpha_slot() {
            AlphaMode::None
        } else if source.order().has_alpha_slot() {
            source.alpha()
        } else {
            added_alpha
        };
        return PixelFormat::new(
            layout,
            ColorSpace::rgb(Primaries::Bt709, transfer, range, alpha, diffuse_white),
        )
        .ok();
    }
    None
}

fn contrasting_color_format(native_fmt: &PixelFormat, layout: SampleLayout) -> Option<PixelFormat> {
    let alpha = if layout.order().has_padding_slot() {
        AlphaMode::Undefined
    } else if !layout.order().has_alpha_slot() {
        AlphaMode::None
    } else if native_fmt.order().has_alpha_slot() {
        native_fmt.alpha()
    } else {
        AlphaMode::Straight
    };

    let color = if layout.order().is_rgb_family() {
        let srgb = ColorSpace::rgb(
            Primaries::Bt709,
            Transfer::Srgb,
            SignalRange::Full,
            alpha,
            None,
        );
        if native_fmt.color().clone().with_alpha(alpha) != srgb {
            srgb
        } else {
            ColorSpace::rgb(
                Primaries::DisplayP3,
                Transfer::Srgb,
                SignalRange::Full,
                alpha,
                None,
            )
        }
    } else if layout.order().is_gray_family() {
        let srgb = ColorSpace::gray(Transfer::Srgb, SignalRange::Full, alpha, None);
        if native_fmt.color().clone().with_alpha(alpha) != srgb {
            srgb
        } else {
            ColorSpace::gray(Transfer::Bt709, SignalRange::Full, alpha, None)
        }
    } else {
        return None;
    };

    PixelFormat::new(layout, color).ok()
}

fn pick_alternate_lossless_layout(
    native_fmt: &PixelFormat,
    supported: &[PixelFormat],
    claims: SampleClaims,
) -> Option<SampleLayout> {
    let mut best: Option<(u8, SampleLayout)> = None;
    for cand in supported {
        let layout = cand.layout();
        if layout == native_fmt.layout() {
            continue;
        }
        let Some(target) = retarget_for_probe(native_fmt, layout, AlphaMode::Opaque) else {
            continue;
        };
        if !can_represent_losslessly(native_fmt, &target, claims) {
            continue;
        }
        let same_sample = layout.sample() == native_fmt.layout().sample();
        let same_family = layout.order().is_gray_family() == native_fmt.order().is_gray_family();
        let same_channels = layout.channels() == native_fmt.layout().channels();
        let rank = match (same_sample, same_family, same_channels) {
            (true, true, true) => 0,
            (true, true, false) => 1,
            (true, false, _) => 2,
            (false, _, _) => 3,
        };
        if best.is_none_or(|(best_rank, _)| rank < best_rank) {
            best = Some((rank, layout));
        }
    }
    best.map(|(_, layout)| layout)
}

fn pick_alpha_dropped_layout(
    native_fmt: &PixelFormat,
    supported: &[PixelFormat],
) -> Option<SampleLayout> {
    let sample = native_fmt.layout().sample();
    let is_gray = native_fmt.order().is_gray_family();
    for cand in supported {
        let layout = cand.layout();
        if layout.sample() == sample
            && !layout.order().has_alpha_slot()
            && !layout.order().has_padding_slot()
            && layout.order().is_gray_family() == is_gray
        {
            return Some(layout);
        }
    }
    let order = if is_gray {
        ChannelOrder::Gray
    } else if native_fmt.order().is_rgb_family() {
        ChannelOrder::Rgb
    } else {
        return None;
    };
    Some(SampleLayout::new(sample, order))
}

fn pick_narrow_8bit_layout(
    native_fmt: &PixelFormat,
    supported: &[PixelFormat],
) -> Option<SampleLayout> {
    let is_gray = native_fmt.order().is_gray_family();
    let has_alpha = native_fmt.order().has_alpha_slot();
    for cand in supported {
        let layout = cand.layout();
        if layout.sample() == SampleType::U8
            && layout.packing() == BitPacking::Full
            && layout.order().is_gray_family() == is_gray
            && layout.order().has_alpha_slot() == has_alpha
        {
            return Some(layout);
        }
    }
    let order = match (is_gray, native_fmt.order().is_rgb_family(), has_alpha) {
        (true, _, true) => ChannelOrder::GrayAlpha,
        (true, _, false) => ChannelOrder::Gray,
        (false, true, true) => ChannelOrder::Rgba,
        (false, true, false) => ChannelOrder::Rgb,
        _ => return None,
    };
    Some(SampleLayout::new(SampleType::U8, order))
}

fn declared_transfer(format: &PixelFormat) -> Option<Transfer> {
    match format.color() {
        ColorSpace::Icc { profile, .. } => zenpixels::Cicp::from_icc(profile)
            .and_then(|c| Transfer::from_cicp(c.transfer_characteristics)),
        _ => format.transfer(),
    }
}

fn refuses_eight_bit_reduction(format: &PixelFormat, view: PixelView<'_>) -> bool {
    matches!(format.color(), ColorSpace::Xyz { .. })
        || declared_transfer(format).is_some_and(|t| t.is_hdr() || t.is_linear())
        || has_out_of_unit_float(view)
}

fn has_non_opaque_alpha(view: PixelView<'_>) -> bool {
    let fmt = view.format();
    if !matches!(fmt.alpha(), AlphaMode::Straight | AlphaMode::Premultiplied)
        || !fmt.order().has_alpha_slot()
    {
        return false;
    }
    let layout = fmt.layout();
    let bpp = layout.bytes_per_pixel();
    let channels = layout.channels();
    let alpha_idx = channels - 1;
    let packing = layout.packing();
    let sample = layout.sample();
    for y in 0..view.height() {
        let row = &view.row(y)[..view.width() as usize * bpp];
        for px in row.chunks_exact(bpp) {
            let opaque = match packing {
                BitPacking::Full => {
                    let w = sample.byte_size();
                    let slot = &px[alpha_idx * w..(alpha_idx + 1) * w];
                    match sample {
                        SampleType::U8 => slot[0] == u8::MAX,
                        SampleType::U16 => u16::from_ne_bytes([slot[0], slot[1]]) == u16::MAX,
                        SampleType::U32 => {
                            u32::from_ne_bytes([slot[0], slot[1], slot[2], slot[3]]) == u32::MAX
                        }
                        SampleType::F16 => u16::from_ne_bytes([slot[0], slot[1]]) == 0x3C00,
                        SampleType::F32 => {
                            f32::from_ne_bytes([slot[0], slot[1], slot[2], slot[3]]) == 1.0
                        }
                        SampleType::F64 => {
                            f64::from_ne_bytes(slot.try_into().expect("8 bytes")) == 1.0
                        }
                        _ => true,
                    }
                }
                BitPacking::Bitfields { bits, shifts } => {
                    let abits = bits[alpha_idx];
                    let ashift = shifts[alpha_idx];
                    let max = (1u64 << abits) - 1;
                    let word = match bpp {
                        2 => u64::from(u16::from_ne_bytes([px[0], px[1]])),
                        4 => u64::from(u32::from_ne_bytes([px[0], px[1], px[2], px[3]])),
                        _ => return false,
                    };
                    ((word >> ashift) & max) == max
                }
                _ => true,
            };
            if !opaque {
                return true;
            }
        }
    }
    false
}

fn has_out_of_unit_float(view: PixelView<'_>) -> bool {
    let layout = view.format().layout();
    if !layout.sample().is_float() || layout.packing() != BitPacking::Full {
        return false;
    }
    let bpp = layout.bytes_per_pixel();
    let w = layout.sample().byte_size();
    let active = view.width() as usize * bpp;
    for y in 0..view.height() {
        for chunk in view.row(y)[..active].chunks_exact(w) {
            let in_unit = match layout.sample() {
                SampleType::F16 => {
                    let bits = u16::from_ne_bytes([chunk[0], chunk[1]]);
                    bits <= 0x3C00 || bits == 0x8000
                }
                SampleType::F32 => {
                    let v = f32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                    (0.0..=1.0).contains(&v)
                }
                SampleType::F64 => {
                    let v = f64::from_ne_bytes(chunk.try_into().expect("8 bytes"));
                    (0.0..=1.0).contains(&v)
                }
                _ => true,
            };
            if !in_unit {
                return true;
            }
        }
    }
    false
}
