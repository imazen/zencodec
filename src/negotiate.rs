//! Pixel format negotiation.
//!
//! Provides the shared matching logic for the `preferred: &[PixelFormat]`
//! protocol used by [`DecodeJob::decoder`](crate::DecodeJob::decoder) and
//! related methods.

#[cfg(test)]
use crate::helpers::codec_spec;
use zenpixels::{PixelFormat, SampleLayout};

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
pub struct NegotiatedFormat<'a> {
    /// Actual spec the decoder offers.
    pub spec: &'a PixelFormat,
    /// Match quality.
    pub kind: FormatMatch,
}

/// Negotiate a ranked preference with the exact/layout/default distinction intact.
pub fn negotiate_pixel_format_match<'a>(
    preferred: &[PixelFormat],
    available: &'a [PixelFormat],
) -> Option<NegotiatedFormat<'a>> {
    for pref in preferred {
        if let Some(spec) = available.iter().find(|spec| *spec == pref) {
            return Some(NegotiatedFormat {
                spec,
                kind: FormatMatch::Exact,
            });
        }
        if let Some(spec) = available.iter().find(|spec| spec.layout() == pref.layout()) {
            return Some(NegotiatedFormat {
                spec,
                kind: FormatMatch::Layout,
            });
        }
    }
    Some(NegotiatedFormat {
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
    use zenpixels::{BitPacking, SampleType};
    if !(1..=64).contains(&source_bits) {
        return None;
    }
    let precision = |spec: &PixelFormat| -> u8 {
        let layout = spec.layout();
        match layout.sample() {
            SampleType::F16 => 11,
            SampleType::F32 => 24,
            SampleType::F64 => 53,
            sample => match layout.packing() {
                BitPacking::Full => sample.bits(),
                BitPacking::Lsb { bits }
                | BitPacking::Msb { bits }
                | BitPacking::Shifted { bits, .. } => bits.get(),
                BitPacking::Bitfields { bits, .. } => {
                    let color_channels = layout
                        .order()
                        .channels()
                        .saturating_sub(usize::from(layout.order().has_alpha_slot()));
                    bits.into_iter()
                        .take(color_channels)
                        .filter(|&b| b > 0)
                        .min()
                        .unwrap_or(0)
                }
                _ => sample.bits(),
            },
        }
    };
    let sufficient = |entry: &&PixelFormat| precision(entry) >= source_bits;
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
/// formats, considering lossless layout-compatible reinterpretation.
///
/// This is a looser check than [`negotiate_pixel_format`] — it returns `true`
/// if the bytes could be reinterpreted as the target format (same channel type
/// and channel count), regardless of color metadata differences.
pub fn is_format_available(target: SampleLayout, available: &[PixelFormat]) -> bool {
    available.iter().any(|a| a.layout() == target)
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
}
