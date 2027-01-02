//! Pixel format negotiation.
//!
//! Provides the shared matching logic for the `preferred: &[PixelFormat]`
//! protocol used by [`DecodeJob::decoder`](crate::DecodeJob::decoder) and
//! related methods.

#[cfg(test)]
use crate::helpers::codec_spec;
use zenpixels::{
    AlphaMode, BitPacking, ChannelOrder, ColorSpace, PixelFormat, Primaries, SampleClaims,
    SampleLayout, SampleType, Transfer,
};

/// Select the best output pixel format from available options.
///
/// Given a caller's ranked preference list and the formats the decoder can
/// produce for this image, returns the best match. Decoders call this inside
/// their [`DecodeJob::decoder`](crate::decode::DecodeJob::decoder) (and similar)
/// implementations to resolve the `preferred` parameter consistently.
///
/// # Matching strategy
///
/// For each preferred descriptor in priority order:
/// 1. **Exact match** — all fields identical (format, transfer, alpha,
///    primaries, signal range)
/// 2. **Format match** — same [`SampleLayout`] (channel type + layout),
///    ignoring transfer function, alpha mode, primaries, and signal range
///
/// Returns the first match found (the *available* entry, not the *preferred*
/// entry, so the descriptor accurately describes what the decoder produces).
///
/// If no preferred descriptor matches any available format, returns
/// `Some(available[0].clone())` — the decoder's default for this image.
///
/// If `preferred` is empty, returns `Some(available[0].clone())` immediately.
///
/// Returns `None` if `available` is empty.
///
/// # Example
///
/// ```
/// use zencodec::decode::negotiate_pixel_format;
/// use zenpixels::PixelFormat;
///
/// // Caller wants RGBA8, falling back to RGB8
/// let preferred = &[PixelFormat::RGBA8_SRGB, PixelFormat::RGB8_SRGB];
///
/// // This image is a JPEG — decoder can only produce RGB8
/// let available = &[PixelFormat::RGB8_SRGB];
///
/// let picked = negotiate_pixel_format(preferred, available).unwrap();
/// assert_eq!(picked, PixelFormat::RGB8_SRGB);
/// ```
pub fn negotiate_pixel_format(
    preferred: &[PixelFormat],
    available: &[PixelFormat],
) -> Option<PixelFormat> {
    negotiate_pixel_format_match(preferred, available).map(|matched| matched.spec.clone())
}

/// How a decoder chose a format relative to the preference list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FormatMatch {
    /// The complete image spec matched the ranked preference.
    Exact,
    /// The sample layout matched. The returned spec supplies the actual interpretation.
    Layout,
    /// No preference matched, or none was supplied.
    Default,
}

/// A negotiation result and the decoder's actual available spec.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FormatSelection<'a> {
    /// Actual spec the decoder offers.
    pub spec: &'a PixelFormat,
    /// Match quality.
    pub kind: FormatMatch,
}

/// Negotiate a ranked preference with the exact/layout/default distinction intact.
pub fn negotiate_pixel_format_match<'a>(
    preferred: &[PixelFormat],
    available: &'a [PixelFormat],
) -> Option<FormatSelection<'a>> {
    for pref in preferred {
        if let Some(spec) = available.iter().find(|spec| *spec == pref) {
            return Some(FormatSelection {
                spec,
                kind: FormatMatch::Exact,
            });
        }
        if let Some(spec) = available.iter().find(|spec| spec.layout() == pref.layout()) {
            return Some(FormatSelection {
                spec,
                kind: FormatMatch::Layout,
            });
        }
    }
    Some(FormatSelection {
        spec: available.first()?,
        kind: FormatMatch::Default,
    })
}

/// Prefer an acceptable decoder output that retains the source's sample depth.
///
/// Unlike [`negotiate_pixel_format`], this first tries preferred/available
/// matches whose effective channel precision is at least `source_bits`. Caller
/// order wins among those sufficient matches. If the caller only accepts
/// narrower formats, falls back to [`negotiate_pixel_format`]. An empty
/// preference list chooses the first sufficiently precise available entry, then
/// the decoder's first available format. Returned metadata always comes from
/// the available format; this function does not convert samples.
///
/// `source_bits` is the decoded source's meaningful precision (for example
/// `10` for a 10-bit AVIF source), not its byte-container width. `F16`/`F32`/`F64`
/// have `11`/`24`/`53` precision bits; sub-container `BitPacking` reports its
/// active bit width. Zero or more than `64` returns `None`.
///
/// # Example
///
/// ```
/// use zencodec::decode::negotiate_pixel_format_for_depth;
/// use zenpixels::PixelFormat;
///
/// let formats = [PixelFormat::RGB8_SRGB, PixelFormat::RGB16_SRGB];
/// assert_eq!(
///     negotiate_pixel_format_for_depth(&formats, &formats, 10),
///     Some(PixelFormat::RGB16_SRGB)
/// );
/// ```
pub fn negotiate_pixel_format_for_depth(
    preferred: &[PixelFormat],
    available: &[PixelFormat],
    source_bits: u8,
) -> Option<PixelFormat> {
    if !(1..=64).contains(&source_bits) {
        return None;
    }
    let sufficient = |entry: &&PixelFormat| effective_channel_bits(entry) >= source_bits;
    if preferred.is_empty() {
        return available
            .iter()
            .find(sufficient)
            .cloned()
            .or_else(|| available.first().cloned());
    }
    for pref in preferred {
        if let Some(exact) = available.iter().filter(sufficient).find(|a| **a == *pref) {
            return Some(exact.clone());
        }
        if let Some(compatible) = available
            .iter()
            .filter(sufficient)
            .find(|a| a.layout() == pref.layout())
        {
            return Some(compatible.clone());
        }
    }
    negotiate_pixel_format(preferred, available)
}

/// Select the best encode format for given pixel data.
///
/// Returns an exact supported spec for `source`, including its color and alpha,
/// or `None`. Use [`best_encode_layout`] to find a conversion candidate.
///
/// Encoders can use this to check whether they can accept the caller's
/// pixel data without conversion.
///
/// # Example
///
/// ```
/// use zencodec::encode::best_encode_format;
/// use zenpixels::PixelFormat;
///
/// let source = PixelFormat::RGB8_SRGB;
/// let supported = &[PixelFormat::RGB8_SRGB, PixelFormat::RGBA8_SRGB];
///
/// assert_eq!(best_encode_format(source, supported), Some(PixelFormat::RGB8_SRGB));
/// ```
pub fn best_encode_format(source: PixelFormat, supported: &[PixelFormat]) -> Option<PixelFormat> {
    supported.iter().find(|spec| **spec == source).cloned()
}

/// Find a layout-compatible encode candidate for conversion or checked reinterpretation.
pub fn best_encode_layout(source: &PixelFormat, supported: &[PixelFormat]) -> Option<PixelFormat> {
    best_encode_format(source.clone(), supported).or_else(|| {
        supported
            .iter()
            .find(|spec| spec.layout() == source.layout())
            .cloned()
    })
}

/// Check whether a pixel format can be produced by selecting from available
/// formats by storage layout alone. This checks neither color nor live alpha.
///
/// This is a looser check than [`negotiate_pixel_format`] — it returns `true`
/// if the bytes could be reinterpreted as the target format (same channel type
/// and channel count), regardless of color metadata differences.
pub fn is_format_available(target: SampleLayout, available: &[PixelFormat]) -> bool {
    available.iter().any(|a| a.layout() == target)
}

/// Policy controlling how source-aware decode negotiation handles narrowing or loss.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DecodeNegotiationPolicy {
    /// Only select a preferred format that represents `source` without information loss.
    ///
    /// Widening (`U8 → U16 → F32`, `Gray → RGB → RGBA`, adding opaque alpha, byte-order
    /// swizzles, dropping `Undefined`/`Opaque` padding) is lossless. Depth narrowing,
    /// HDR-to-SDR flattening, chroma collapse, and unproven live-alpha loss are declined,
    /// falling back to the image's native format.
    LosslessOnly,
    /// Prefer a lossless match in caller order first; if none matches, allow an explicitly
    /// requested SDR depth reduction while still declining HDR-to-8-bit flattening and
    /// silent live-alpha or chroma destruction.
    ///
    /// When `preferred` is empty or nothing in `preferred` is acceptable, falls back to the
    /// image's native format rather than an unrelated `available[0]`.
    #[default]
    PreferLosslessThenRequested,
}

/// Source-aware decode negotiation result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct DecodeSelection<'a> {
    /// Actual format the decoder offers.
    pub spec: &'a PixelFormat,
    /// How `spec` matched (`Exact`, `Layout`, or `Default` for native fallback).
    pub kind: FormatMatch,
    /// `true` when an entry from `preferred` was selected; `false` on native fallback.
    pub matched_preference: bool,
    /// `true` when `spec` preserves `source` without loss under the supplied `claims`.
    pub lossless: bool,
}

/// Effective active color-channel precision in bits for a [`PixelFormat`].
///
/// `F16`/`F32`/`F64` report their IEEE-754 significand precisions (`11`/`24`/`53` bits);
/// sub-container `BitPacking` reports its active bit width.
#[must_use]
pub fn effective_channel_bits(format: &PixelFormat) -> u8 {
    let layout = format.layout();
    match layout.sample() {
        SampleType::F16 => 11,
        SampleType::F32 => 24,
        SampleType::F64 => 53,
        _ => match layout.packing() {
            BitPacking::Bitfields { bits, .. } => {
                let color_channels = layout.order().color_channels() as usize;
                bits.into_iter()
                    .take(color_channels)
                    .filter(|&b| b > 0)
                    .min()
                    .unwrap_or(0)
            }
            _ => format.effective_bits(),
        },
    }
}

/// Retarget `source` to `target` layout while preserving color interpretation and
/// adapting alpha (`added_alpha` when introducing an alpha slot).
#[must_use]
pub fn retarget_format_layout(
    source: &PixelFormat,
    target: SampleLayout,
    added_alpha: AlphaMode,
) -> Option<PixelFormat> {
    if let Ok(fmt) = source.with_layout_adapting_alpha(target, added_alpha) {
        return Some(fmt);
    }
    if matches!(source.color(), ColorSpace::Untagged { .. }) {
        let src_order = source.order();
        let dst_order = target.order();
        let compatible = (src_order.is_rgb_family() && dst_order.is_rgb_family())
            || (src_order.is_gray_family()
                && (dst_order.is_gray_family() || dst_order.is_rgb_family()))
            || src_order == dst_order;
        if compatible {
            let alpha = if dst_order.has_padding_slot() {
                AlphaMode::Undefined
            } else if dst_order.has_alpha_slot() {
                match source.alpha() {
                    AlphaMode::None | AlphaMode::Undefined => added_alpha,
                    existing => existing,
                }
            } else {
                AlphaMode::None
            };
            return PixelFormat::new(
                target,
                ColorSpace::untagged(dst_order.channels() as u8, alpha),
            )
            .ok();
        }
    }
    None
}

// A neutral conversion changes the color model as well as the channel order.
// Use the same rule for fixed destinations and source-derived templates.
fn neutral_color(
    source: &PixelFormat,
    dst: ChannelOrder,
    alpha: AlphaMode,
    claims: SampleClaims,
) -> Option<ColorSpace> {
    match *source.color() {
        ColorSpace::Gray {
            transfer,
            range,
            diffuse_white,
            ..
        } if dst.is_rgb_family() => Some(ColorSpace::rgb(
            Primaries::Bt709,
            transfer,
            range,
            alpha,
            diffuse_white,
        )),
        ColorSpace::Rgb {
            primaries: Primaries::Bt709,
            transfer,
            range,
            diffuse_white,
            ..
        } if dst.is_gray_family() && claims.all_grayscale => {
            Some(ColorSpace::gray(transfer, range, alpha, diffuse_white))
        }
        ColorSpace::Untagged { .. } if source.order().is_gray_family() && dst.is_rgb_family() => {
            Some(ColorSpace::untagged(dst.channels() as u8, alpha))
        }
        _ => None,
    }
}

// The caller still checks the resulting format for precision and live alpha.
pub(crate) fn layout_target(
    source: &PixelFormat,
    layout: SampleLayout,
    claims: SampleClaims,
) -> Option<PixelFormat> {
    let dst = layout.order();
    if source.order().is_gray_family() == dst.is_gray_family() {
        return retarget_format_layout(source, layout, AlphaMode::Opaque);
    }
    let alpha = if dst.has_padding_slot() {
        AlphaMode::Undefined
    } else if !dst.has_alpha_slot() {
        AlphaMode::None
    } else if source.order().has_alpha_slot() {
        source.alpha()
    } else {
        AlphaMode::Opaque
    };
    PixelFormat::new(layout, neutral_color(source, dst, alpha, claims)?).ok()
}

fn has_live_alpha(format: &PixelFormat) -> bool {
    matches!(
        format.color().alpha(),
        AlphaMode::Straight | AlphaMode::Premultiplied
    )
}

fn declared_transfer(format: &PixelFormat) -> Option<Transfer> {
    // ICC has no direct transfer. Check the declared coding here because
    // ordinary linear floats can also hold HDR values.
    match format.color() {
        ColorSpace::Icc { profile, .. } => zenpixels::Cicp::from_icc(profile)
            .and_then(|c| Transfer::from_cicp(c.transfer_characteristics)),
        _ => format.transfer(),
    }
}

fn is_hdr_source(format: &PixelFormat) -> bool {
    declared_transfer(format).is_some_and(Transfer::is_hdr)
}

fn is_linear_source(format: &PixelFormat) -> bool {
    declared_transfer(format).is_some_and(Transfer::is_linear)
}

// A single depth is sufficient only for uniform channels. Compare packed
// components in logical order, regardless of storage order or bit shifts.
fn color_bits(format: &PixelFormat, channel: usize) -> u8 {
    let layout = format.layout();
    let BitPacking::Bitfields { bits, .. } = layout.packing() else {
        return effective_channel_bits(format);
    };
    let order = layout.order();
    let index = if order.is_gray_family() {
        0
    } else if order.is_bgr() {
        2 - channel
    } else {
        channel
    };
    bits[index]
}

fn alpha_bits(format: &PixelFormat) -> u8 {
    match format.layout().packing() {
        BitPacking::Bitfields { bits, .. } => bits[format.layout().channels() - 1],
        _ => effective_channel_bits(format),
    }
}

// A layout match only describes storage. No color transform, remapping of
// signed values, or change of live alpha association is implied by a hint.
fn compatible_interpretation(
    source: &PixelFormat,
    candidate: &PixelFormat,
    claims: SampleClaims,
) -> bool {
    let src = source.layout().order();
    let dst = candidate.layout().order();
    if has_live_alpha(source)
        && !claims.all_opaque
        && source.color().alpha() != candidate.color().alpha()
    {
        return false;
    }
    let from = source.layout().sample();
    let to = candidate.layout().sample();
    if crate::sample::changes_integer_signedness(from, to) {
        return false;
    }
    if matches!(
        (source.color(), candidate.color()),
        (ColorSpace::Untagged { .. }, ColorSpace::Untagged { .. })
    ) {
        // Pure byte-layout ops on Untagged never rescale sample depth or sample type.
        let same_packing_depth = (source.layout().packing().is_full()
            && candidate.layout().packing().is_full())
            || (src.channels() == dst.channels()
                && (0..src.channels()).all(|c| {
                    source.layout().packing().max_code(from, c)
                        == candidate.layout().packing().max_code(to, c)
                }));
        if from != to || !same_packing_depth {
            return false;
        }
    }
    use ChannelOrder::{Cmyk, CmykInverted, Cmyka, CmykaInverted, Perceptual3, Perceptual4};
    if src == dst
        || (src.is_rgb_family() && dst.is_rgb_family())
        || (src.is_gray_family() && dst.is_gray_family())
        || (src.is_xyz_family() && dst.is_xyz_family())
        || (src.is_oklab_family() && dst.is_oklab_family())
        // ICC can cover either ink polarity, so check the physical order too.
        || matches!((src, dst),
            (Cmyk | Cmyka, Cmyk | Cmyka)
            | (CmykInverted | CmykaInverted, CmykInverted | CmykaInverted)
            | (Perceptual3 | Perceptual4, Perceptual3 | Perceptual4))
    {
        if matches!(
            (source.color(), candidate.color()),
            (ColorSpace::Untagged { .. }, ColorSpace::Untagged { .. })
        ) {
            return true;
        }
        return &source.color().clone().with_alpha(candidate.color().alpha()) == candidate.color();
    }

    neutral_color(source, dst, candidate.alpha(), claims).as_ref() == Some(candidate.color())
}

/// Check whether `candidate` can represent `source` without information loss under `claims`.
///
/// Widening (`U8 → U16 → F32`, `Gray → RGB → RGBA`, adding opaque alpha, byte-order
/// swizzles, and dropping `AlphaMode::Undefined`/`Opaque` padding or proven-opaque alpha)
/// returns `true`. Depth narrowing, float-to-integer quantization, chroma collapse (unless
/// `claims.all_grayscale`), live-alpha loss (unless `claims.all_opaque`), and HDR-to-SDR
/// integer flattening return `false`. Color transforms require separate planning.
/// This checks representability only. A codec must also support the conversion.
#[must_use]
pub fn can_represent_losslessly(
    source: &PixelFormat,
    candidate: &PixelFormat,
    claims: SampleClaims,
) -> bool {
    if source == candidate {
        return true;
    }
    if !compatible_interpretation(source, candidate, claims)
        || (source.layout().sample().is_float() && !candidate.layout().sample().is_float())
    {
        return false;
    }
    let src_order = source.layout().order();
    let dst_order = candidate.layout().order();
    if source.layout().packing().is_packed_word() || candidate.layout().packing().is_packed_word() {
        let src = src_order.color_channels();
        let dst = dst_order.color_channels();
        if src != dst && !src_order.is_gray_family() && !dst_order.is_gray_family() {
            return false;
        }
        if (0..usize::from(src.max(dst))).any(|i| color_bits(candidate, i) < color_bits(source, i))
        {
            return false;
        }
    } else if effective_channel_bits(candidate) < effective_channel_bits(source) {
        return false;
    }

    !has_live_alpha(source) || claims.all_opaque || alpha_bits(candidate) >= alpha_bits(source)
}

fn sane_requested_reduction(
    source: &PixelFormat,
    candidate: &PixelFormat,
    claims: SampleClaims,
) -> bool {
    if !compatible_interpretation(source, candidate, claims) {
        return false;
    }
    let hdr = is_hdr_source(source);
    if hdr || is_linear_source(source) {
        // An existing 8-bit lane must not hide a reduction on a deeper lane.
        // Match logical colors even when the requested storage swaps R and B.
        // Quantizing >8-bit HDR or linear-light channels to <=8-bit integer
        // crushes shadows or HDR range even when the caller asked for 8-bit.
        let colors = source
            .order()
            .color_channels()
            .max(candidate.order().color_channels());
        if (0..usize::from(colors))
            .any(|i| color_bits(source, i) > 8 && color_bits(candidate, i) <= 8)
        {
            return false;
        }
        if hdr
            && !candidate.layout().sample().is_float()
            && candidate.transfer().is_some_and(|t| !t.is_hdr())
        {
            return false;
        }
    }
    !(source.layout().sample().is_float()
        && !candidate.layout().sample().is_float()
        && !claims.float.is_unit_interval())
}

/// Source-aware decode pixel-format negotiation using [`DecodeNegotiationPolicy::PreferLosslessThenRequested`].
///
/// Unlike [`negotiate_pixel_format`], this knows the image's native `source` format so:
/// - High-bit-depth or HDR images never get silently flattened when `preferred` includes
///   both 8-bit and 16-bit/float entries (e.g. `&[RGBA8_SRGB, RGBA16_SRGB]`).
/// - Unmatched `preferred` lists fall back to `source` in `available`, **never** to an
///   unrelated `available[0]` entry in a static codec table.
#[must_use]
pub fn negotiate_pixel_format_from_source<'a>(
    source: &PixelFormat,
    preferred: &[PixelFormat],
    available: &'a [PixelFormat],
) -> Option<DecodeSelection<'a>> {
    negotiate_pixel_format_from_source_with(
        source,
        preferred,
        available,
        SampleClaims::NONE,
        DecodeNegotiationPolicy::PreferLosslessThenRequested,
    )
}

/// Source-aware decode pixel-format negotiation with explicit [`SampleClaims`] and
/// [`DecodeNegotiationPolicy`]. Entries in `available` are concrete deliverable
/// formats. Post-decode adapters with a layout table use [`negotiate_decode_target`].
#[must_use]
pub fn negotiate_pixel_format_from_source_with<'a>(
    source: &PixelFormat,
    preferred: &[PixelFormat],
    available: &'a [PixelFormat],
    claims: SampleClaims,
    policy: DecodeNegotiationPolicy,
) -> Option<DecodeSelection<'a>> {
    if available.is_empty() {
        return None;
    }

    // Pass 1: Fidelity-preserving match in caller preference order.
    for pref in preferred {
        if let Some(spec) = available
            .iter()
            .find(|a| *a == pref && can_represent_losslessly(source, a, claims))
        {
            return Some(DecodeSelection {
                spec,
                kind: FormatMatch::Exact,
                matched_preference: true,
                lossless: true,
            });
        }
        if let Some(spec) = available
            .iter()
            .find(|a| a.layout() == pref.layout() && can_represent_losslessly(source, a, claims))
        {
            return Some(DecodeSelection {
                spec,
                kind: FormatMatch::Layout,
                matched_preference: true,
                lossless: true,
            });
        }
    }

    // Pass 2: Caller-requested SDR reduction (only when policy allows and preferred is non-empty).
    if matches!(policy, DecodeNegotiationPolicy::PreferLosslessThenRequested) {
        for pref in preferred {
            if let Some(spec) = available
                .iter()
                .find(|a| *a == pref && sane_requested_reduction(source, a, claims))
            {
                return Some(DecodeSelection {
                    spec,
                    kind: FormatMatch::Exact,
                    matched_preference: true,
                    lossless: can_represent_losslessly(source, spec, claims),
                });
            }
            if let Some(spec) = available.iter().find(|a| {
                a.layout() == pref.layout() && sane_requested_reduction(source, a, claims)
            }) {
                return Some(DecodeSelection {
                    spec,
                    kind: FormatMatch::Layout,
                    matched_preference: true,
                    lossless: can_represent_losslessly(source, spec, claims),
                });
            }
        }
    }

    // Fallback: native `source` format in `available` (exact, then layout match).
    // Never fall back to an unrelated `available[0]`!
    if let Some(spec) = available.iter().find(|a| *a == source) {
        return Some(DecodeSelection {
            spec,
            kind: FormatMatch::Default,
            matched_preference: false,
            lossless: true,
        });
    }
    if let Some(spec) = available
        .iter()
        .find(|a| a.layout() == source.layout() && can_represent_losslessly(source, a, claims))
    {
        return Some(DecodeSelection {
            spec,
            kind: FormatMatch::Default,
            matched_preference: false,
            lossless: true,
        });
    }
    None
}

/// Like [`negotiate_decode_target`], but lets a post-decode adapter validate
/// and build an executable conversion plan (such as a `RowPlan`) for each
/// admissible target in pass and caller preference order.
///
/// If `accept` returns `None` (for example, because a target color space such as
/// `ColorSpace::Untagged` or a non-fast-path ICC profile has no executable route
/// without a CMS), negotiation continues to the next admissible candidate while
/// preserving two-pass [`DecodeNegotiationPolicy::PreferLosslessThenRequested`]
/// precedence and never invoking `accept` twice for the same lossless target.
///
/// Returns `None` when `preferred` is empty, already satisfied by `source`'s
/// layout, or no admissible candidate is accepted — guaranteeing the decoder
/// keeps its native buffer untouched.
#[must_use]
pub fn negotiate_decode_target_with<T>(
    source: &PixelFormat,
    preferred: &[PixelFormat],
    available: &[PixelFormat],
    claims: SampleClaims,
    policy: DecodeNegotiationPolicy,
    mut accept: impl FnMut(PixelFormat) -> Option<T>,
) -> Option<T> {
    for allow_reduction in [false, true] {
        if allow_reduction && policy == DecodeNegotiationPolicy::LosslessOnly {
            break;
        }
        for pref in preferred {
            let layout = pref.layout();
            if layout == source.layout() {
                return None;
            }
            let admissible = |target: &PixelFormat| {
                if allow_reduction {
                    !can_represent_losslessly(source, target, claims)
                        && sane_requested_reduction(source, target, claims)
                } else {
                    can_represent_losslessly(source, target, claims)
                }
            };
            if !is_format_available(layout, available) {
                continue;
            }
            // Color is a template, but an exact alpha request must be supported.
            let exact_ok = available
                .iter()
                .any(|f| f.layout() == layout && f.alpha() == pref.alpha())
                && admissible(pref);
            if exact_ok && let Some(accepted) = accept(pref.clone()) {
                return Some(accepted);
            }
            if let Some(target) = layout_target(source, layout, claims).filter(admissible)
                && (!exact_ok || target != *pref)
                && let Some(accepted) = accept(target)
            {
                return Some(accepted);
            }
        }
    }
    None
}

/// Post-decode adapters may treat advertised formats as layout templates when
/// they can retain the source color. Use the returned format, including its
/// color, for conversion. For fixed destinations use
/// [`negotiate_pixel_format_from_source_with`]. When candidate usability depends
/// on building an executable conversion plan, use
/// [`negotiate_decode_target_with`].
///
/// An advertised RGBA mode also applies when retaining other source primaries.
/// For example, a straight sRGB template can satisfy a straight Display P3
/// request from Display P3 RGB. A codec that always labels added alpha opaque
/// should advertise opaque templates. A native layout match keeps its mode.
///
/// Return `Some(target)` only when a caller
/// preference actually matched and requires converting away from `source`'s layout.
///
/// Returns `None` when `preferred` is empty, already satisfied by `source`, or has no
/// acceptable match in `available` — guaranteeing the decoder keeps its native buffer
/// untouched instead of converting to an unrelated static default.
#[must_use]
pub fn negotiate_decode_target(
    source: &PixelFormat,
    preferred: &[PixelFormat],
    available: &[PixelFormat],
    claims: SampleClaims,
    policy: DecodeNegotiationPolicy,
) -> Option<PixelFormat> {
    negotiate_decode_target_with(source, preferred, available, claims, policy, Some)
}

/// Unified decode output format request.
///
/// Replaces ad-hoc `preferred: &[PixelFormat]` lists with three explicit modes that
/// never imply precision or color loss:
/// - [`Native`](Self::Native): decode to this image's natural pixel format.
/// - [`Layouts`](Self::Layouts): pick the first layout from the slice that preserves
///   this image's color, precision, and live alpha losslessly, otherwise keep native.
/// - [`Require`](Self::Require): require this exact [`PixelFormat`] or fail with a typed
///   error.
///
/// For lossy color, depth, gamut, or HDR conversions, decode with `Native` or `Layouts`
/// and convert explicitly with `zenpixels-convert`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum OutputRequest<'a> {
    /// Decode to whatever [`PixelFormat`] this image naturally produces.
    #[default]
    Native,
    /// Prefer the first lossless storage layout preserving this image's color and
    /// precision; fall back to native if none can be represented losslessly.
    Layouts(&'a [SampleLayout]),
    /// Require this exact [`PixelFormat`] or fail (never narrows or converts silently).
    Require(PixelFormat),
}

impl<'a> OutputRequest<'a> {
    /// Request the decoder's native output for this image.
    #[inline]
    #[must_use]
    pub const fn native() -> Self {
        Self::Native
    }

    /// Prefer the first lossless storage layout preserving this image's color and precision.
    #[inline]
    #[must_use]
    pub const fn layouts(layouts: &'a [SampleLayout]) -> Self {
        if layouts.is_empty() {
            Self::Native
        } else {
            Self::Layouts(layouts)
        }
    }

    /// Require an exact [`PixelFormat`] or fail with a typed error.
    #[inline]
    #[must_use]
    pub const fn require(format: PixelFormat) -> Self {
        Self::Require(format)
    }

    /// Resolve this output request against an image's native `source` format and a
    /// decoder's declarative [`FormatSpec`](zenpixels::FormatSpec).
    ///
    /// - [`OutputRequest::Native`] always returns `Ok(source.clone())`.
    /// - [`OutputRequest::Layouts`] returns the first layout in `layouts` accepted by
    ///   `spec` that preserves `source`'s color, precision, and live alpha losslessly
    ///   (stopping immediately if `source.layout()` appears earlier). When a requested
    ///   alpha-slot layout differs only by `Opaque` vs. `Straight` alpha compatibility
    ///   under `claims`, the spec-accepted compatible alpha mode is tried. When a
    ///   requested layout uses [`SampleType::F32`] and the decoder offers a coupled
    ///   linear-float decode exit (such as `zenjpeg` or `zenpng` decoding SDR integer
    ///   samples directly to linear `F32` while preserving primaries, signal range,
    ///   and diffuse white), that linear-float target is accepted when matched by `spec`.
    ///   Falls back to `Ok(source.clone())` if no requested layout qualifies.
    /// - [`OutputRequest::Require`] returns `Ok(requested)` when `source` satisfies
    ///   `requested` under the asymmetric opaque-alpha rule (`Opaque` satisfies
    ///   `Straight`/`Premultiplied` via opaque alpha fill; `Straight` satisfies `Opaque`
    ///   only when `claims.all_opaque` holds), OR when `spec` accepts `requested` (or an
    ///   alpha-compatible `Opaque`/`Straight` output that satisfies `requested` when
    ///   `source` has no live alpha or `claims.all_opaque` holds) and `source` is
    ///   losslessly representable (including coupled SDR-integer → linear-`F32` decode
    ///   exits). Otherwise returns [`OutputRequestError`].
    pub fn resolve_for(
        &self,
        source: &PixelFormat,
        spec: &zenpixels::FormatSpec<'_>,
        claims: SampleClaims,
    ) -> Result<PixelFormat, OutputRequestError> {
        match self {
            Self::Native => Ok(source.clone()),
            Self::Layouts(layouts) => {
                for &layout in *layouts {
                    if layout == source.layout() {
                        return Ok(source.clone());
                    }
                    if !spec.accepts_layout(layout) {
                        continue;
                    }
                    if let Some(target) = layout_target(source, layout, claims) {
                        if spec.accepts(&target)
                            && can_represent_losslessly(source, &target, claims)
                        {
                            return Ok(target);
                        }
                        if layout.order().has_alpha_slot() {
                            let alt_alpha = match target.alpha() {
                                AlphaMode::Straight => Some(AlphaMode::Opaque),
                                AlphaMode::Opaque => Some(AlphaMode::Straight),
                                _ => None,
                            };
                            if let Some(alpha) = alt_alpha
                                && let Ok(alt) = target.clone().with_alpha(alpha)
                                && spec.accepts(&alt)
                                && can_represent_losslessly(source, &alt, claims)
                            {
                                return Ok(alt);
                            }
                        }
                        if layout.sample() == SampleType::F32
                            && let Some(lin_color) = linear_color_variant(target.color())
                            && let Ok(lin) = PixelFormat::new(layout, lin_color)
                        {
                            if spec.accepts(&lin)
                                && is_coupled_linear_float_lossless(source, &lin, claims)
                            {
                                return Ok(lin);
                            }
                            if layout.order().has_alpha_slot() {
                                let alt_alpha = match lin.alpha() {
                                    AlphaMode::Straight => Some(AlphaMode::Opaque),
                                    AlphaMode::Opaque => Some(AlphaMode::Straight),
                                    _ => None,
                                };
                                if let Some(alpha) = alt_alpha
                                    && let Ok(alt_lin) = lin.clone().with_alpha(alpha)
                                    && spec.accepts(&alt_lin)
                                    && is_coupled_linear_float_lossless(source, &alt_lin, claims)
                                {
                                    return Ok(alt_lin);
                                }
                            }
                        }
                    }
                }
                Ok(source.clone())
            }
            Self::Require(requested) => {
                if let Some(action) = crate::operation::admit_required_alpha(source, requested) {
                    match action {
                        crate::operation::RequiredAlphaAction::Exact
                        | crate::operation::RequiredAlphaAction::FillOpaqueThenRelabel => {
                            return Ok(requested.clone());
                        }
                        crate::operation::RequiredAlphaAction::RequireAllOpaqueClaim => {
                            if claims.all_opaque {
                                return Ok(requested.clone());
                            }
                        }
                    }
                }
                if spec.accepts(requested)
                    && can_represent_losslessly_for_decode(source, requested, claims)
                {
                    return Ok(requested.clone());
                }
                if requested.layout().order().has_alpha_slot()
                    && (!has_live_alpha(source) || claims.all_opaque)
                {
                    match requested.alpha() {
                        AlphaMode::Straight | AlphaMode::Premultiplied => {
                            if let Ok(opaque_cand) = requested.clone().with_alpha(AlphaMode::Opaque)
                                && crate::operation::admit_required_alpha(&opaque_cand, requested)
                                    == Some(
                                        crate::operation::RequiredAlphaAction::FillOpaqueThenRelabel,
                                    )
                                && spec.accepts(&opaque_cand)
                                && can_represent_losslessly_for_decode(source, &opaque_cand, claims)
                            {
                                return Ok(requested.clone());
                            }
                        }
                        AlphaMode::Opaque => {
                            if let Ok(straight_cand) =
                                requested.clone().with_alpha(AlphaMode::Straight)
                                && crate::operation::admit_required_alpha(&straight_cand, requested)
                                    == Some(
                                        crate::operation::RequiredAlphaAction::RequireAllOpaqueClaim,
                                    )
                                && spec.accepts(&straight_cand)
                                && can_represent_losslessly_for_decode(
                                    source,
                                    &straight_cand,
                                    claims,
                                )
                            {
                                return Ok(requested.clone());
                            }
                        }
                        _ => {}
                    }
                }
                Err(OutputRequestError {
                    requested: requested.clone(),
                    native: source.clone(),
                })
            }
        }
    }
}

fn linear_color_variant(color: &ColorSpace) -> Option<ColorSpace> {
    match color {
        ColorSpace::Rgb {
            primaries,
            transfer,
            range,
            alpha,
            diffuse_white,
            ..
        } if !transfer.is_hdr() && *transfer != Transfer::Unknown => Some(ColorSpace::rgb(
            *primaries,
            Transfer::Linear,
            *range,
            *alpha,
            *diffuse_white,
        )),
        ColorSpace::RgbCustom {
            primaries,
            transfer,
            range,
            alpha,
            diffuse_white,
            ..
        } if !transfer.is_hdr() && *transfer != Transfer::Unknown => Some(ColorSpace::rgb_custom(
            **primaries,
            Transfer::Linear,
            *range,
            *alpha,
            *diffuse_white,
        )),
        ColorSpace::Gray {
            transfer,
            range,
            alpha,
            diffuse_white,
            ..
        } if !transfer.is_hdr() && *transfer != Transfer::Unknown => Some(ColorSpace::gray(
            Transfer::Linear,
            *range,
            *alpha,
            *diffuse_white,
        )),
        _ => None,
    }
}

fn is_coupled_linear_float_lossless(
    source: &PixelFormat,
    candidate: &PixelFormat,
    claims: SampleClaims,
) -> bool {
    if candidate.layout().sample() != SampleType::F32
        || candidate.transfer() != Some(Transfer::Linear)
    {
        return false;
    }
    let src_sample = source.layout().sample();
    if src_sample.is_float() || src_sample.is_signed() || effective_channel_bits(source) > 16 {
        return false;
    }
    let Some(lin_color) = linear_color_variant(source.color()) else {
        return false;
    };
    let Ok(lin_source) = PixelFormat::new(source.layout(), lin_color) else {
        return false;
    };
    can_represent_losslessly(&lin_source, candidate, claims)
}

fn can_represent_losslessly_for_decode(
    source: &PixelFormat,
    candidate: &PixelFormat,
    claims: SampleClaims,
) -> bool {
    can_represent_losslessly(source, candidate, claims)
        || is_coupled_linear_float_lossless(source, candidate, claims)
}

/// Returned by [`resolve_output_request`] or [`OutputRequest::resolve_for`] when an
/// [`OutputRequest::Require`] cannot be satisfied losslessly from the image's native
/// format and the decoder's supported outputs.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct OutputRequestError {
    /// Exact format required by the caller.
    pub requested: PixelFormat,
    /// Native format of this image.
    pub native: PixelFormat,
}

impl core::fmt::Display for OutputRequestError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "decoder cannot produce required format {:?} from native format {:?} without conversion",
            crate::helpers::redacted_spec(&self.requested),
            crate::helpers::redacted_spec(&self.native),
        )
    }
}

impl core::error::Error for OutputRequestError {}

/// Single central lossless/exact resolver for [`OutputRequest`].
///
/// Given this image's native `source` format, the caller's `request`, the storage layouts
/// the decoder can produce while preserving `source`'s color, and any verified `claims`:
///
/// - [`OutputRequest::Native`] always returns `Ok(source.clone())`.
/// - [`OutputRequest::Layouts`] returns the first layout in `layouts` that is in
///   `available_layouts` and satisfies [`can_represent_losslessly`], stopping if
///   `source.layout()` appears earlier in `layouts`; falls back to `Ok(source.clone())`.
/// - [`OutputRequest::Require`] returns `Ok(requested)` only when `source` satisfies
///   `requested` (including the asymmetric opaque-alpha rule: `Opaque` satisfies
///   `Straight`/`Premultiplied` when alpha is filled to maximum, `Straight` satisfies
///   `Opaque` only with `claims.all_opaque`, and `Straight` and `Premultiplied` never
///   substitute for each other) or when `requested.layout()` is in `available_layouts`
///   and [`can_represent_losslessly`] holds; otherwise returns [`OutputRequestError`].
///
/// Precision, live-alpha, and color loss are never implied here.
pub fn resolve_output_request(
    source: &PixelFormat,
    request: &OutputRequest<'_>,
    available_layouts: &[SampleLayout],
    claims: SampleClaims,
) -> Result<PixelFormat, OutputRequestError> {
    match request {
        OutputRequest::Native => Ok(source.clone()),
        OutputRequest::Layouts(layouts) => {
            for &layout in *layouts {
                if layout == source.layout() {
                    return Ok(source.clone());
                }
                if !available_layouts.contains(&layout) {
                    continue;
                }
                if let Some(target) = layout_target(source, layout, claims)
                    && can_represent_losslessly(source, &target, claims)
                {
                    return Ok(target);
                }
            }
            Ok(source.clone())
        }
        OutputRequest::Require(requested) => {
            if let Some(action) = crate::operation::admit_required_alpha(source, requested) {
                match action {
                    crate::operation::RequiredAlphaAction::Exact
                    | crate::operation::RequiredAlphaAction::FillOpaqueThenRelabel => {
                        return Ok(requested.clone());
                    }
                    crate::operation::RequiredAlphaAction::RequireAllOpaqueClaim => {
                        if claims.all_opaque {
                            return Ok(requested.clone());
                        }
                    }
                }
            }
            if available_layouts.contains(&requested.layout())
                && can_represent_losslessly(source, requested, claims)
            {
                return Ok(requested.clone());
            }
            Err(OutputRequestError {
                requested: requested.clone(),
                native: source.clone(),
            })
        }
    }
}

/// How an encoder candidate matches a source [`PixelFormat`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum EncodeMatchKind {
    /// Complete [`PixelFormat`] match (zero conversion).
    Exact,
    /// Identical [`SampleLayout`] and compatible interpretation under the supplied claims.
    SameLayout,
    /// Lossless same-depth swizzle, padding drop/fill, or gray-to-RGB replication.
    LosslessSwizzleOrPad,
    /// Lossless bit-depth or channel widening (`U8 → U16` ranked ahead of `F32`).
    LosslessWiden,
    /// Requires lossy conversion (depth narrowing, chroma collapse, or alpha drop).
    LossyConversion,
}

impl EncodeMatchKind {
    /// Whether this match preserves source information without loss.
    #[inline]
    #[must_use]
    pub const fn is_lossless(self) -> bool {
        !matches!(self, Self::LossyConversion)
    }
}

/// Selected encode candidate from [`negotiate_encode_format`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct EncodeSelection<'a> {
    /// Supported encoder format.
    pub spec: &'a PixelFormat,
    /// Index of `spec` in the `supported` slice.
    pub index: usize,
    /// Match quality tier.
    pub kind: EncodeMatchKind,
}

fn encode_candidate_key(
    source: &PixelFormat,
    cand: &PixelFormat,
    claims: SampleClaims,
    index: usize,
) -> (EncodeMatchKind, u8, u8, u8, usize) {
    let bpp = cand.layout().bytes_per_pixel().min(255) as u8;
    let src_bits = effective_channel_bits(source);
    let dst_bits = effective_channel_bits(cand);

    if cand == source {
        return (EncodeMatchKind::Exact, 0, 0, bpp, index);
    }
    if can_represent_losslessly(source, cand, claims) {
        if cand.layout() == source.layout() {
            return (EncodeMatchKind::SameLayout, 0, 0, bpp, index);
        }
        if dst_bits == src_bits && cand.layout().sample() == source.layout().sample() {
            return (EncodeMatchKind::LosslessSwizzleOrPad, 0, 0, bpp, index);
        }
        let bit_overhead = dst_bits.saturating_sub(src_bits);
        return (EncodeMatchKind::LosslessWiden, bit_overhead, 0, bpp, index);
    }

    let mut loss_mask = 0u8;
    if has_live_alpha(source) && !claims.all_opaque && !has_live_alpha(cand) {
        loss_mask |= 1 << 3;
    }
    if !source.layout().order().is_gray_family()
        && cand.layout().order().is_gray_family()
        && !claims.all_grayscale
    {
        loss_mask |= 1 << 2;
    }
    if is_hdr_source(source)
        && !cand.layout().sample().is_float()
        && (dst_bits <= 8 || cand.transfer().is_some_and(|t| !t.is_hdr()))
    {
        loss_mask |= 1 << 1;
    }
    if dst_bits < src_bits
        || (source.layout().sample().is_float() && !cand.layout().sample().is_float())
    {
        loss_mask |= 1 << 0;
    }
    let depth_gap = src_bits.saturating_sub(dst_bits);
    (
        EncodeMatchKind::LossyConversion,
        loss_mask,
        depth_gap,
        bpp,
        index,
    )
}

/// Select the best supported encoder format for `source` using source-aware lossless-first ranking.
///
/// Ranks candidates deterministically:
/// 1. [`EncodeMatchKind::Exact`]
/// 2. [`EncodeMatchKind::SameLayout`]
/// 3. [`EncodeMatchKind::LosslessSwizzleOrPad`] (e.g. `BGRX8 → RGB8`, `BGRA8 → RGBA8`,
///    proven-opaque `RGBA8 → RGB8`, `Gray8 → RGB8`)
/// 4. [`EncodeMatchKind::LosslessWiden`] (`U8 → U16` preferred over `F32` to avoid bloat)
/// 5. [`EncodeMatchKind::LossyConversion`] (minimum loss severity, then smallest depth gap)
#[must_use]
pub fn negotiate_encode_format<'a>(
    source: &PixelFormat,
    supported: &'a [PixelFormat],
    claims: SampleClaims,
) -> Option<EncodeSelection<'a>> {
    select_encode(source, supported, claims, false)
}

fn select_encode<'a>(
    source: &PixelFormat,
    supported: &'a [PixelFormat],
    claims: SampleClaims,
    strict: bool,
) -> Option<EncodeSelection<'a>> {
    supported
        .iter()
        .enumerate()
        .filter_map(|(index, spec)| {
            let key = encode_candidate_key(source, spec, claims, index);
            (!strict || key.0.is_lossless()).then_some((
                key,
                EncodeSelection {
                    spec,
                    index,
                    kind: key.0,
                },
            ))
        })
        .min_by_key(|(key, _)| *key)
        .map(|(_, selection)| selection)
}

/// Choose an input layout for an encoder that can preserve and signal the
/// source color. Rank the resulting formats using the same lossless tiers as
/// [`negotiate_encode_format_lossless`]. Added alpha must be filled opaque.
/// A codec with fixed color destinations must use the format selector instead.
#[must_use]
pub fn negotiate_encode_layout_lossless(
    source: &PixelFormat,
    supported: &[SampleLayout],
    claims: SampleClaims,
) -> Option<PixelFormat> {
    supported
        .iter()
        .enumerate()
        .filter_map(|(index, &layout)| {
            let target = layout_target(source, layout, claims)?;
            let key = encode_candidate_key(source, &target, claims, index);
            key.0.is_lossless().then_some((key, target))
        })
        .min_by_key(|(key, _)| *key)
        .map(|(_, target)| target)
}

/// Select the best lossless supported encoder format for `source`, or `None` if every
/// supported format would lose precision, chroma, HDR range, or unproven alpha.
/// For layout templates with source color signaling, use [`negotiate_encode_layout_lossless`].
#[must_use]
pub fn negotiate_encode_format_lossless<'a>(
    source: &PixelFormat,
    supported: &'a [PixelFormat],
    claims: SampleClaims,
) -> Option<EncodeSelection<'a>> {
    select_encode(source, supported, claims, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_distinguishes_ranked_layout_exact_and_default() {
        let rgb = PixelFormat::RGB8_SRGB;
        let p3 = PixelFormat::RGB8_DISPLAY_P3;
        let rgba = PixelFormat::RGBA8_SRGB;
        let gray = PixelFormat::GRAY8_SRGB;
        let avail = [rgba.clone(), rgb.clone()];
        let layout = negotiate_pixel_format_match(&[p3.clone(), rgba.clone()], &avail).unwrap();
        assert_eq!((layout.spec, layout.kind), (&rgb, FormatMatch::Layout));
        let avail = [rgba.clone(), rgb.clone(), p3.clone()];
        let exact = negotiate_pixel_format_match(core::slice::from_ref(&p3), &avail).unwrap();
        assert_eq!((exact.spec, exact.kind), (&p3, FormatMatch::Exact));
        let default = negotiate_pixel_format_match(&[gray], &avail).unwrap();
        assert_eq!((default.spec, default.kind), (&rgba, FormatMatch::Default));
        assert!(best_encode_format(p3, &[rgb]).is_none());
    }

    #[test]
    fn exact_match_wins() {
        let preferred = &[PixelFormat::RGBA8_SRGB];
        let available = &[PixelFormat::RGB8_SRGB, PixelFormat::RGBA8_SRGB];
        assert_eq!(
            negotiate_pixel_format(preferred, available),
            Some(PixelFormat::RGBA8_SRGB)
        );
    }

    #[test]
    fn format_match_ignores_transfer() {
        // Caller asks for sRGB, decoder produces unknown-transfer RGB8
        let preferred = &[PixelFormat::RGB8_SRGB];
        let available = &[codec_spec(SampleLayout::RGB8)]; // Unknown transfer
        let picked = negotiate_pixel_format(preferred, available).unwrap();
        assert_eq!(picked.layout(), codec_spec(SampleLayout::RGB8).layout());
        assert_eq!(picked, codec_spec(SampleLayout::RGB8)); // returns the available entry
    }

    #[test]
    fn preference_order_respected() {
        // Caller prefers RGBA8, but only RGB8 is available — skips to second preference
        let preferred = &[PixelFormat::RGBA8_SRGB, PixelFormat::RGB8_SRGB];
        let available = &[PixelFormat::RGB8_SRGB];
        assert_eq!(
            negotiate_pixel_format(preferred, available),
            Some(PixelFormat::RGB8_SRGB)
        );
    }

    #[test]
    fn fallback_to_first_available() {
        // No preference matches — get the decoder's default
        let preferred = &[PixelFormat::GRAY8_SRGB];
        let available = &[PixelFormat::RGB8_SRGB, PixelFormat::RGBA8_SRGB];
        assert_eq!(
            negotiate_pixel_format(preferred, available),
            Some(PixelFormat::RGB8_SRGB)
        );
    }

    #[test]
    fn empty_preferred_uses_default() {
        let available = &[PixelFormat::RGBA8_SRGB, PixelFormat::RGB8_SRGB];
        assert_eq!(
            negotiate_pixel_format(&[], available),
            Some(PixelFormat::RGBA8_SRGB)
        );
    }

    #[test]
    fn first_preference_wins_over_later() {
        // Both preferences are available — first one wins
        let preferred = &[PixelFormat::RGB8_SRGB, PixelFormat::RGBA8_SRGB];
        let available = &[PixelFormat::RGBA8_SRGB, PixelFormat::RGB8_SRGB];
        assert_eq!(
            negotiate_pixel_format(preferred, available),
            Some(PixelFormat::RGB8_SRGB)
        );
    }

    #[test]
    fn empty_available_returns_none() {
        assert_eq!(negotiate_pixel_format(&[PixelFormat::RGB8_SRGB], &[]), None);
    }

    #[test]
    fn best_encode_exact() {
        let supported = &[PixelFormat::RGB8_SRGB, PixelFormat::RGBA8_SRGB];
        assert_eq!(
            best_encode_format(PixelFormat::RGBA8_SRGB, supported),
            Some(PixelFormat::RGBA8_SRGB)
        );
    }

    #[test]
    fn best_encode_format_match() {
        let supported = &[codec_spec(SampleLayout::RGB8)]; // unknown transfer
        assert_eq!(best_encode_format(PixelFormat::RGB8_SRGB, supported), None);
        assert_eq!(
            best_encode_layout(&PixelFormat::RGB8_SRGB, supported),
            Some(codec_spec(SampleLayout::RGB8))
        );
    }

    #[test]
    fn best_encode_no_match() {
        let supported = &[PixelFormat::RGBA8_SRGB];
        assert_eq!(best_encode_format(PixelFormat::GRAY8_SRGB, supported), None);
    }

    #[test]
    fn is_format_available_found() {
        let available = &[PixelFormat::RGB8_SRGB, PixelFormat::GRAY8_SRGB];
        assert!(is_format_available(
            PixelFormat::RGB8_SRGB.layout(),
            available
        ));
    }

    #[test]
    fn is_format_available_not_found() {
        let available = &[PixelFormat::RGB8_SRGB];
        assert!(!is_format_available(
            PixelFormat::RGBA8_SRGB.layout(),
            available
        ));
    }
}

#[cfg(test)]
mod source_depth_tests {
    use super::*;
    use zenpixels::PixelFormat as F;

    #[test]
    fn deep_source_retains_its_codes_before_caller_order() {
        let formats = [F::RGB8_SRGB, F::RGB16_SRGB];
        for bits in [9, 10, 12, 16] {
            assert_eq!(
                negotiate_pixel_format_for_depth(&formats, &formats, bits),
                Some(F::RGB16_SRGB)
            );
            assert_eq!(
                negotiate_pixel_format_for_depth(&[], &formats, bits),
                Some(F::RGB16_SRGB)
            );
        }
        assert_eq!(
            negotiate_pixel_format_for_depth(&formats, &formats, 8),
            Some(F::RGB8_SRGB)
        );
        assert_eq!(
            negotiate_pixel_format(&formats, &formats),
            Some(F::RGB8_SRGB)
        );
    }

    #[test]
    fn equal_precision_keeps_preference_and_explicit_narrowing() {
        let available = [F::RGB16_SRGB, F::RGBA16_SRGB, F::RGB8_SRGB];
        let preferred = [F::RGBA16_SRGB, F::RGB16_SRGB];
        assert_eq!(
            negotiate_pixel_format_for_depth(&preferred, &available, 12),
            Some(F::RGBA16_SRGB)
        );
        assert_eq!(
            negotiate_pixel_format_for_depth(&[F::RGB8_SRGB], &available, 12),
            Some(F::RGB8_SRGB)
        );
        assert_eq!(negotiate_pixel_format_for_depth(&preferred, &[], 12), None);
        for invalid in [0, 65, 255] {
            assert_eq!(
                negotiate_pixel_format_for_depth(&preferred, &available, invalid),
                None
            );
        }
    }

    #[test]
    fn source_aware_decode_never_flattens_to_static_default() {
        let avail = &[
            PixelFormat::RGB8_SRGB,
            PixelFormat::RGBA8_SRGB,
            PixelFormat::RGB16_SRGB,
            PixelFormat::RGBA16_SRGB,
            PixelFormat::RGB16_BT2100_PQ,
        ];
        let sel = negotiate_pixel_format_from_source(
            &PixelFormat::RGBA16_SRGB,
            &[PixelFormat::GRAY8_SRGB],
            avail,
        )
        .unwrap();
        assert_eq!(sel.spec, &PixelFormat::RGBA16_SRGB);
        assert!(!sel.matched_preference);
        assert_eq!(
            negotiate_decode_target(
                &PixelFormat::RGBA16_SRGB,
                &[PixelFormat::GRAY8_SRGB],
                avail,
                SampleClaims::NONE,
                DecodeNegotiationPolicy::PreferLosslessThenRequested,
            ),
            None
        );

        let sel2 = negotiate_pixel_format_from_source(
            &PixelFormat::RGBA16_SRGB,
            &[PixelFormat::RGBA8_SRGB, PixelFormat::RGBA16_SRGB],
            avail,
        )
        .unwrap();
        assert_eq!(sel2.spec, &PixelFormat::RGBA16_SRGB);
        assert!(sel2.matched_preference);
        assert!(sel2.lossless);

        let hdr_sel = negotiate_pixel_format_from_source(
            &PixelFormat::RGB16_BT2100_PQ,
            &[PixelFormat::RGB8_SRGB],
            avail,
        )
        .unwrap();
        assert_eq!(hdr_sel.spec, &PixelFormat::RGB16_BT2100_PQ);
        assert!(!hdr_sel.matched_preference);

        let sdr_narrow = negotiate_decode_target(
            &PixelFormat::RGB16_SRGB,
            &[PixelFormat::RGB8_SRGB],
            avail,
            SampleClaims::NONE,
            DecodeNegotiationPolicy::PreferLosslessThenRequested,
        );
        assert_eq!(sdr_narrow, Some(PixelFormat::RGB8_SRGB));
        let sdr_strict = negotiate_decode_target(
            &PixelFormat::RGB16_SRGB,
            &[PixelFormat::RGB8_SRGB],
            avail,
            SampleClaims::NONE,
            DecodeNegotiationPolicy::LosslessOnly,
        );
        assert_eq!(sdr_strict, None);

        assert_eq!(
            negotiate_decode_target(
                &PixelFormat::RGBA8_SRGB,
                &[PixelFormat::RGB8_SRGB],
                avail,
                SampleClaims::NONE,
                DecodeNegotiationPolicy::PreferLosslessThenRequested,
            ),
            None
        );
        let mut opaque = SampleClaims::NONE;
        opaque.all_opaque = true;
        assert_eq!(
            negotiate_decode_target(
                &PixelFormat::RGBA8_SRGB,
                &[PixelFormat::RGB8_SRGB],
                avail,
                opaque,
                DecodeNegotiationPolicy::LosslessOnly,
            ),
            Some(PixelFormat::RGB8_SRGB)
        );
    }

    #[test]
    fn source_aware_encode_prefers_minimal_lossless_over_f32_bloat() {
        let wide = [PixelFormat::RGBF32_LINEAR, PixelFormat::RGB16_SRGB];
        let sel =
            negotiate_encode_format(&PixelFormat::RGB8_SRGB, &wide, SampleClaims::NONE).unwrap();
        assert_eq!(sel.spec, &PixelFormat::RGB16_SRGB);
        assert_eq!(sel.kind, EncodeMatchKind::LosslessWiden);

        let pad_cands = [PixelFormat::RGB16_SRGB, PixelFormat::RGB8_SRGB];
        let pad = negotiate_encode_format_lossless(
            &PixelFormat::BGRX8_SRGB,
            &pad_cands,
            SampleClaims::NONE,
        )
        .unwrap();
        assert_eq!(pad.spec, &PixelFormat::RGB8_SRGB);
        assert_eq!(pad.kind, EncodeMatchKind::LosslessSwizzleOrPad);

        assert!(
            negotiate_encode_format_lossless(
                &PixelFormat::RGBA8_SRGB,
                &[PixelFormat::RGB8_SRGB],
                SampleClaims::NONE,
            )
            .is_none()
        );
        let mut opaque = SampleClaims::NONE;
        opaque.all_opaque = true;
        assert_eq!(
            negotiate_encode_format_lossless(
                &PixelFormat::RGBA8_SRGB,
                &[PixelFormat::RGB8_SRGB],
                opaque,
            )
            .unwrap()
            .kind,
            EncodeMatchKind::LosslessSwizzleOrPad
        );
    }

    #[test]
    fn lossless_negotiation_checks_green_and_live_alpha_widths() {
        use zenpixels::ColorSpace;
        let rgb565 = PixelFormat::new(SampleLayout::RGB565, ColorSpace::SRGB).unwrap();
        let rgb555 = PixelFormat::new(
            SampleLayout::RGB16
                .try_with_packing(BitPacking::lsb(5).unwrap())
                .unwrap(),
            ColorSpace::SRGB,
        )
        .unwrap();
        let rgba10 = PixelFormat::new(SampleLayout::RGB10A2, ColorSpace::SRGB_ALPHA).unwrap();
        for (src, dst) in [(&rgb565, &rgb555), (&PixelFormat::RGBA8_SRGB, &rgba10)] {
            let only = core::slice::from_ref(dst);
            assert!(!can_represent_losslessly(src, dst, SampleClaims::NONE));
            assert!(negotiate_encode_format_lossless(src, only, SampleClaims::NONE).is_none());
            assert!(
                negotiate_pixel_format_from_source_with(
                    src,
                    only,
                    only,
                    SampleClaims::NONE,
                    DecodeNegotiationPolicy::LosslessOnly
                )
                .is_none()
            );
            assert!(
                !negotiate_pixel_format_from_source(src, only, only)
                    .unwrap()
                    .lossless
            );
            assert!(can_represent_losslessly(src, src, SampleClaims::NONE));
            assert!(can_represent_losslessly(
                src,
                &PixelFormat::RGBA16_SRGB,
                SampleClaims::NONE
            ));
        }
        let mut opaque = SampleClaims::NONE;
        opaque.all_opaque = true;
        assert!(can_represent_losslessly(
            &PixelFormat::RGBA8_SRGB,
            &rgba10,
            opaque
        ));
        assert!(can_represent_losslessly(
            &rgb555,
            &rgb565,
            SampleClaims::NONE
        ));
    }

    #[test]
    fn bitfield_swizzles_compare_widths_by_color() {
        use zenpixels::{ChannelOrder, ColorSpace};
        let packed = |order, bits, shifts| {
            PixelFormat::new(
                SampleLayout::new(SampleType::U16, order)
                    .try_with_packing(BitPacking::Bitfields { bits, shifts })
                    .unwrap(),
                ColorSpace::SRGB,
            )
            .unwrap()
        };
        let src = packed(ChannelOrder::Rgb, [6, 5, 5, 0], [0, 6, 11, 0]);
        let dst = packed(ChannelOrder::Bgr, [5, 5, 6, 0], [0, 5, 10, 0]);
        let narrow_red = packed(ChannelOrder::Bgr, [6, 5, 5, 0], [0, 6, 11, 0]);
        assert!(can_represent_losslessly(&src, &dst, SampleClaims::NONE));
        assert!(!can_represent_losslessly(
            &src,
            &narrow_red,
            SampleClaims::NONE
        ));
    }
}
