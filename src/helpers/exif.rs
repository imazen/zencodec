//! Lightweight EXIF orientation and color-space reconciliation helpers.
//!
//! Backed by the bounded classic-TIFF entry reader/patcher in [`crate::exif`].
//! For full IFD-tree parsing, category pruning, and TIFF re-serialization use
//! the optional `zenmeta` crate.

use alloc::borrow::Cow;
use whereat::At;
use zenpixels::Orientation;

pub use crate::exif::ExifOrientationError;

/// Parse the EXIF Orientation tag (0x0112) from a TIFF/EXIF blob.
///
/// Accepts raw TIFF bytes or a JPEG APP1 `Exif\0\0`-prefixed blob, both byte
/// orders, and SHORT or LONG values. Fully bounds-checked and never panics on
/// malformed input. Returns `None` if the blob is malformed or carries no valid
/// Orientation tag.
///
/// # Examples
///
/// ```
/// use zencodec::helpers::parse_exif_orientation;
/// use zenpixels::Orientation;
///
/// let tiff = vec![
///     b'I', b'I', 42, 0, 8, 0, 0, 0, // header: LE, magic 42, IFD0 @ 8
///     1, 0,                          // 1 entry
///     0x12, 0x01, 3, 0, 1, 0, 0, 0,  // tag 0x0112, SHORT, count 1
///     6, 0, 0, 0,                    // value 6 (Rotate90)
///     0, 0, 0, 0,                    // next IFD = 0
/// ];
/// assert_eq!(parse_exif_orientation(&tiff), Some(Orientation::Rotate90));
/// ```
pub fn parse_exif_orientation(data: &[u8]) -> Option<Orientation> {
    crate::exif::parse_orientation(data)
}

/// Rewrite the EXIF Orientation tag (0x0112) in a TIFF/EXIF blob to `value`,
/// returning a new blob.
///
/// The orientation value is stored inline (SHORT or LONG), so the bounded
/// classic-TIFF reader locates it and the bytes are overwritten in place — no
/// TIFF offsets are recomputed, so the rest of the blob is byte-identical.
/// Accepts raw TIFF bytes or a JPEG APP1 `Exif\0\0`-prefixed blob, both byte
/// orders.
///
/// Returns `None` if the blob is malformed or carries no inline Orientation
/// tag — the caller should then leave the blob unchanged. This is a
/// *reconciliation* primitive, so it deliberately never **adds** a tag; to
/// insert or synthesize one when the codec owns EXIF as its display-orientation
/// carrier, use [`upsert_exif_orientation`] (or `zenmeta::exif::Exif::set_orientation`
/// for full IFD-tree rewriting). It is the byte-level half of closing the
/// double-rotation hazard: when a decoder bakes orientation upright, the
/// structured field says `Identity` but the embedded blob still says e.g.
/// `Rotate90`; rewriting the tag to `1` keeps them in agreement.
pub fn set_exif_orientation(data: &[u8], value: Orientation) -> Option<alloc::vec::Vec<u8>> {
    crate::exif::set_orientation(data, value)
}

/// Ensure an optional classic-TIFF/EXIF blob encodes `orientation` in IFD0 tag
/// `0x0112`, synthesizing or appending IFD0 when needed.
///
/// Designed for codecs whose display-orientation carrier is EXIF (WebP, JPEG,
/// PNG) so they can reconcile `Metadata::orientation` with `Metadata::exif`
/// without pulling in a full IFD-tree parser.
///
/// # Behavior
///
/// - **`data` is `None`:** returns `Ok(None)` for [`Orientation::Identity`], or
///   synthesizes a minimal 26-byte little-endian raw TIFF blob for any other
///   orientation.
/// - **One valid inline `0x0112` entry (`SHORT` or `LONG`, `count == 1`):**
///   borrows `data` unchanged if the value already matches; otherwise copies
///   once and patches the value in place in the original byte order and width
///   (including writing `1` for [`Orientation::Identity`] and correcting
///   out-of-range scalar values).
/// - **Valid IFD0 with no `0x0112` entry:** borrows `data` unchanged for
///   [`Orientation::Identity`]; otherwise appends a word-aligned replacement
///   IFD0 at the end of the blob and updates the header's IFD0 offset so all
///   existing value, sub-IFD, and thumbnail offsets stay valid. Preserves any
///   single `Exif\0\0` prefix, original byte order, original entries, and the
///   next-IFD pointer.
/// - **Malformed or ambiguous input:** scans all of IFD0 first and returns an
///   [`ExifOrientationError`] for non-classic TIFF / BigTIFF, truncated IFD0 or
///   missing next-IFD word, duplicate or non-scalar `0x0112` entries, unsorted
///   IFD0 or out-of-bounds value/sub-IFD offsets on append, or >1,000 IFD0
///   entries.
///
/// Container framing (adding/stripping `Exif\0\0` or enforcing per-format size
/// caps such as JPEG APP1's 65,527-byte TIFF budget) stays with the caller.
///
/// # Examples
///
/// ```
/// use zencodec::helpers::{parse_exif_orientation, upsert_exif_orientation};
/// use zenpixels::Orientation;
///
/// // Absent EXIF + Identity -> None
/// assert_eq!(upsert_exif_orientation(None, Orientation::Identity).unwrap(), None);
///
/// // Absent EXIF + Rotate90 -> minimal 26-byte classic TIFF
/// let synth = upsert_exif_orientation(None, Orientation::Rotate90)
///     .unwrap()
///     .unwrap();
/// assert_eq!(synth.len(), 26);
/// assert_eq!(parse_exif_orientation(&synth), Some(Orientation::Rotate90));
/// ```
pub fn upsert_exif_orientation<'a>(
    data: Option<&'a [u8]>,
    orientation: Orientation,
) -> Result<Option<Cow<'a, [u8]>>, At<ExifOrientationError>> {
    crate::exif::upsert_orientation(data, orientation)
}

/// Rewrite the EXIF ColorSpace tag (0xA001) to match the colour the image is
/// encoded with: `1` (sRGB) when `srgb`, else `0xFFFF` (uncalibrated, "see
/// the ICC profile"). Readers that consult ColorSpace treat `1` as sRGB
/// whatever profile is embedded, so a wide-gamut encode that kept a source's
/// `1` would be shown as sRGB (imazen/zencodec#132).
///
/// Like [`set_exif_orientation`], a reconciliation primitive: the value is
/// overwritten in place (the rest of the blob is byte-identical), the tag is
/// never added, and `None` means the blob is malformed, has no ColorSpace
/// tag, or stores it in a form this can't patch — leave the blob unchanged.
pub fn set_exif_color_space(data: &[u8], srgb: bool) -> Option<alloc::vec::Vec<u8>> {
    crate::exif::set_color_space(data, if srgb { 1 } else { 0xFFFF })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    /// Minimal TIFF with one orientation entry (SHORT or LONG), either order.
    fn tiff(order_be: bool, value: u32, type_id: u16) -> Vec<u8> {
        let mut v = Vec::new();
        let w16 = |v: &mut Vec<u8>, x: u16| {
            v.extend_from_slice(&if order_be {
                x.to_be_bytes()
            } else {
                x.to_le_bytes()
            })
        };
        let w32 = |v: &mut Vec<u8>, x: u32| {
            v.extend_from_slice(&if order_be {
                x.to_be_bytes()
            } else {
                x.to_le_bytes()
            })
        };
        v.extend_from_slice(if order_be { b"MM" } else { b"II" });
        w16(&mut v, 42);
        w32(&mut v, 8);
        w16(&mut v, 1); // 1 entry
        w16(&mut v, 0x0112);
        w16(&mut v, type_id);
        w32(&mut v, 1);
        // Inline value: SHORT occupies the leading bytes of the 4-byte field.
        if type_id == 3 {
            w16(&mut v, value as u16);
            w16(&mut v, 0);
        } else {
            w32(&mut v, value);
        }
        w32(&mut v, 0); // next IFD
        v
    }

    #[test]
    fn short_little_endian() {
        assert_eq!(
            parse_exif_orientation(&tiff(false, 6, 3)),
            Some(Orientation::Rotate90)
        );
    }

    #[test]
    fn short_big_endian() {
        assert_eq!(
            parse_exif_orientation(&tiff(true, 6, 3)),
            Some(Orientation::Rotate90)
        );
    }

    #[test]
    fn long_type_both_orders() {
        assert_eq!(
            parse_exif_orientation(&tiff(false, 8, 4)),
            Some(Orientation::Rotate270)
        );
        assert_eq!(
            parse_exif_orientation(&tiff(true, 8, 4)),
            Some(Orientation::Rotate270)
        );
    }

    #[test]
    fn with_exif_prefix() {
        let mut blob = b"Exif\0\0".to_vec();
        blob.extend_from_slice(&tiff(false, 6, 3));
        assert_eq!(parse_exif_orientation(&blob), Some(Orientation::Rotate90));
    }

    #[test]
    fn invalid_inputs_return_none() {
        assert_eq!(parse_exif_orientation(b"garbage"), None);
        assert_eq!(parse_exif_orientation(&[]), None);
        assert_eq!(parse_exif_orientation(&[0u8; 7]), None);
        // Orientation value out of range (9) → no valid orientation.
        assert_eq!(parse_exif_orientation(&tiff(false, 9, 3)), None);
        assert_eq!(parse_exif_orientation(&tiff(false, 0, 3)), None);
    }

    #[test]
    fn set_orientation_roundtrips_all_orders_and_types() {
        for be in [false, true] {
            for &type_id in &[3u16, 4] {
                // Start at Rotate90 (6), rewrite to Identity (1), read back.
                let blob = tiff(be, 6, type_id);
                assert_eq!(parse_exif_orientation(&blob), Some(Orientation::Rotate90));
                let rewritten =
                    set_exif_orientation(&blob, Orientation::Identity).expect("tag present");
                assert_eq!(rewritten.len(), blob.len()); // offsets unchanged
                assert_eq!(
                    parse_exif_orientation(&rewritten),
                    Some(Orientation::Identity)
                );
            }
        }
    }

    #[test]
    fn set_orientation_with_exif_prefix() {
        let mut blob = b"Exif\0\0".to_vec();
        blob.extend_from_slice(&tiff(false, 6, 3));
        let out = set_exif_orientation(&blob, Orientation::Rotate180).expect("tag present");
        assert_eq!(parse_exif_orientation(&out), Some(Orientation::Rotate180));
    }

    #[test]
    fn set_orientation_absent_tag_or_garbage_is_none() {
        // No 0x0112 entry: a minimal IFD with a different tag.
        let mut v = b"II".to_vec();
        v.extend_from_slice(&42u16.to_le_bytes());
        v.extend_from_slice(&8u32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes()); // 1 entry
        v.extend_from_slice(&0x010Fu16.to_le_bytes()); // Make tag, not orientation
        v.extend_from_slice(&3u16.to_le_bytes());
        v.extend_from_slice(&1u32.to_le_bytes());
        v.extend_from_slice(&[0, 0, 0, 0]);
        v.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(set_exif_orientation(&v, Orientation::Identity), None);
        assert_eq!(
            set_exif_orientation(b"garbage", Orientation::Identity),
            None
        );
        assert_eq!(set_exif_orientation(&[], Orientation::Identity), None);
    }
}

#[cfg(test)]
mod color_space_tests {
    use super::set_exif_color_space;

    /// II TIFF: IFD0 {ExifIFD ->} ; Exif IFD {ColorSpace = `cs`}.
    fn tiff_with_color_space(cs: u16) -> alloc::vec::Vec<u8> {
        let mut t = alloc::vec::Vec::new();
        t.extend_from_slice(b"II*\0");
        t.extend_from_slice(&8u32.to_le_bytes());
        // IFD0: one entry, ExifIFD pointer (LONG) -> 26
        t.extend_from_slice(&1u16.to_le_bytes());
        t.extend_from_slice(&[0x69, 0x87, 4, 0, 1, 0, 0, 0]);
        t.extend_from_slice(&26u32.to_le_bytes());
        t.extend_from_slice(&0u32.to_le_bytes());
        // Exif IFD at 26: ColorSpace (SHORT)
        t.extend_from_slice(&1u16.to_le_bytes());
        t.extend_from_slice(&[0x01, 0xA0, 3, 0, 1, 0, 0, 0]);
        t.extend_from_slice(&cs.to_le_bytes());
        t.extend_from_slice(&[0, 0]);
        t.extend_from_slice(&0u32.to_le_bytes());
        t
    }

    #[test]
    fn rewrites_the_tag_in_place_both_ways() {
        let srgb = tiff_with_color_space(1);
        let wide = set_exif_color_space(&srgb, false).expect("tag present");
        assert_eq!(wide.len(), srgb.len());
        assert_eq!(
            wide,
            tiff_with_color_space(0xFFFF),
            "only the value changes"
        );
        assert_eq!(set_exif_color_space(&wide, true).unwrap(), srgb);

        let mut app1 = b"Exif\0\0".to_vec();
        app1.extend_from_slice(&srgb);
        let mut want = b"Exif\0\0".to_vec();
        want.extend_from_slice(&tiff_with_color_space(0xFFFF));
        assert_eq!(set_exif_color_space(&app1, false).unwrap(), want);
    }

    #[test]
    fn never_adds_the_tag() {
        let mut no_exif_ifd = alloc::vec::Vec::new();
        no_exif_ifd.extend_from_slice(b"II*\0");
        no_exif_ifd.extend_from_slice(&8u32.to_le_bytes());
        no_exif_ifd.extend_from_slice(&0u16.to_le_bytes());
        no_exif_ifd.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(set_exif_color_space(&no_exif_ifd, false), None);
        assert_eq!(set_exif_color_space(b"not exif", true), None);
    }
}

#[cfg(test)]
mod upsert_tests {
    use alloc::borrow::Cow;
    use alloc::vec::Vec;
    use zenpixels::Orientation;

    use super::{
        ExifOrientationError, parse_exif_orientation, set_exif_color_space, upsert_exif_orientation,
    };
    use crate::errors::{
        CategorizedError, ErrorCategory, InvalidKind, RequestError, ResourceError,
    };

    const ALL_ORIENTATIONS: [Orientation; 8] = [
        Orientation::Identity,
        Orientation::FlipH,
        Orientation::Rotate180,
        Orientation::FlipV,
        Orientation::Transpose,
        Orientation::Rotate90,
        Orientation::Transverse,
        Orientation::Rotate270,
    ];

    fn push_u16(v: &mut Vec<u8>, be: bool, x: u16) {
        v.extend_from_slice(&if be { x.to_be_bytes() } else { x.to_le_bytes() });
    }

    fn push_u32(v: &mut Vec<u8>, be: bool, x: u32) {
        v.extend_from_slice(&if be { x.to_be_bytes() } else { x.to_le_bytes() });
    }

    fn write_u32_at(v: &mut [u8], off: usize, be: bool, x: u32) {
        let b = if be { x.to_be_bytes() } else { x.to_le_bytes() };
        v[off..off + 4].copy_from_slice(&b);
    }

    /// Single-entry IFD0 with an inline SHORT or LONG orientation.
    fn single_orient_tiff(
        be: bool,
        kind: u16,
        count: u32,
        raw_val: u32,
        prefixed: bool,
    ) -> Vec<u8> {
        let mut v = Vec::new();
        if prefixed {
            v.extend_from_slice(b"Exif\0\0");
        }
        v.extend_from_slice(if be { b"MM" } else { b"II" });
        push_u16(&mut v, be, 42);
        push_u32(&mut v, be, 8);
        push_u16(&mut v, be, 1);
        push_u16(&mut v, be, 0x0112);
        push_u16(&mut v, be, kind);
        push_u32(&mut v, be, count);
        if kind == 3 {
            push_u16(&mut v, be, raw_val as u16);
            push_u16(&mut v, be, 0xBEEF); // trailing pad should survive SHORT patch
        } else {
            push_u32(&mut v, be, raw_val);
        }
        push_u32(&mut v, be, 0);
        v
    }

    /// Rich tag-less multi-IFD TIFF:
    /// IFD0 { Make (0x010F, out-of-line), Copyright (0x8298, out-of-line),
    ///        ExifIFD (0x8769) -> ColorSpace=1, GPSInfo (0x8825) -> GPSVersionID }
    /// IFD1 { JPEGInterchangeFormat (0x0201), JPEGInterchangeFormatLength (0x0202) }
    /// plus an optional trailing odd byte to test word-alignment padding.
    fn rich_tagless_tiff(be: bool, prefixed: bool, odd_tail: bool) -> Vec<u8> {
        let mut tiff = Vec::new();
        tiff.extend_from_slice(if be { b"MM" } else { b"II" });
        push_u16(&mut tiff, be, 42);
        push_u32(&mut tiff, be, 8); // IFD0 @ 8

        // IFD0: 4 entries (sorted ascending: 0x010F, 0x8298, 0x8769, 0x8825)
        push_u16(&mut tiff, be, 4);

        let make_bytes = b"ZenCam Pro\0";
        let copy_bytes = b"Copyright Test\0";

        // 0: Make (0x010F, ASCII, out-of-line)
        push_u16(&mut tiff, be, 0x010F);
        push_u16(&mut tiff, be, 2);
        push_u32(&mut tiff, be, make_bytes.len() as u32);
        let make_off_pos = tiff.len();
        push_u32(&mut tiff, be, 0);

        // 1: Copyright (0x8298, ASCII, out-of-line)
        push_u16(&mut tiff, be, 0x8298);
        push_u16(&mut tiff, be, 2);
        push_u32(&mut tiff, be, copy_bytes.len() as u32);
        let copy_off_pos = tiff.len();
        push_u32(&mut tiff, be, 0);

        // 2: ExifIFD (0x8769, LONG, count 1)
        push_u16(&mut tiff, be, 0x8769);
        push_u16(&mut tiff, be, 4);
        push_u32(&mut tiff, be, 1);
        let exif_ifd_off_pos = tiff.len();
        push_u32(&mut tiff, be, 0);

        // 3: GPSInfo (0x8825, LONG, count 1)
        push_u16(&mut tiff, be, 0x8825);
        push_u16(&mut tiff, be, 4);
        push_u32(&mut tiff, be, 1);
        let gps_ifd_off_pos = tiff.len();
        push_u32(&mut tiff, be, 0);

        // next IFD -> IFD1
        let next_ifd_pos = tiff.len();
        push_u32(&mut tiff, be, 0);

        // Out-of-line strings
        let make_off = tiff.len() as u32;
        tiff.extend_from_slice(make_bytes);
        if tiff.len() % 2 != 0 {
            tiff.push(0);
        }
        let copy_off = tiff.len() as u32;
        tiff.extend_from_slice(copy_bytes);
        if tiff.len() % 2 != 0 {
            tiff.push(0);
        }

        // Exif sub-IFD: ColorSpace (0xA001, SHORT=1)
        let exif_ifd_off = tiff.len() as u32;
        push_u16(&mut tiff, be, 1);
        push_u16(&mut tiff, be, 0xA001);
        push_u16(&mut tiff, be, 3);
        push_u32(&mut tiff, be, 1);
        push_u16(&mut tiff, be, 1);
        push_u16(&mut tiff, be, 0);
        push_u32(&mut tiff, be, 0);

        // GPS sub-IFD: GPSVersionID (0x0000, BYTE, count 4 = 2.3.0.0)
        let gps_ifd_off = tiff.len() as u32;
        push_u16(&mut tiff, be, 1);
        push_u16(&mut tiff, be, 0x0000);
        push_u16(&mut tiff, be, 1);
        push_u32(&mut tiff, be, 4);
        tiff.extend_from_slice(&[2, 3, 0, 0]);
        push_u32(&mut tiff, be, 0);

        // IFD1 (thumbnail): 0x0201 offset + 0x0202 length
        let ifd1_off = tiff.len() as u32;
        let thumb = b"\xFF\xD8\xFF\xE0thumb\xFF\xD9";
        push_u16(&mut tiff, be, 2);
        push_u16(&mut tiff, be, 0x0201);
        push_u16(&mut tiff, be, 4);
        push_u32(&mut tiff, be, 1);
        let thumb_off_pos = tiff.len();
        push_u32(&mut tiff, be, 0);
        push_u16(&mut tiff, be, 0x0202);
        push_u16(&mut tiff, be, 4);
        push_u32(&mut tiff, be, 1);
        push_u32(&mut tiff, be, thumb.len() as u32);
        push_u32(&mut tiff, be, 0);

        let thumb_off = tiff.len() as u32;
        tiff.extend_from_slice(thumb);
        if odd_tail && tiff.len() % 2 == 0 {
            tiff.push(0xAA);
        }

        write_u32_at(&mut tiff, make_off_pos, be, make_off);
        write_u32_at(&mut tiff, copy_off_pos, be, copy_off);
        write_u32_at(&mut tiff, exif_ifd_off_pos, be, exif_ifd_off);
        write_u32_at(&mut tiff, gps_ifd_off_pos, be, gps_ifd_off);
        write_u32_at(&mut tiff, next_ifd_pos, be, ifd1_off);
        write_u32_at(&mut tiff, thumb_off_pos, be, thumb_off);

        if prefixed {
            let mut out = b"Exif\0\0".to_vec();
            out.extend_from_slice(&tiff);
            out
        } else {
            tiff
        }
    }

    #[test]
    fn absent_blob_synthesizes_or_returns_none() {
        assert_eq!(
            upsert_exif_orientation(None, Orientation::Identity).unwrap(),
            None
        );
        for orient in ALL_ORIENTATIONS {
            if orient == Orientation::Identity {
                continue;
            }
            let out = upsert_exif_orientation(None, orient)
                .unwrap()
                .expect("synthesized EXIF");
            assert!(matches!(out, Cow::Owned(_)));
            assert_eq!(out.len(), 26);
            assert_eq!(parse_exif_orientation(&out), Some(orient));
            let parsed = zenmeta::exif::Exif::parse(&out).expect("zenmeta parses synthesized TIFF");
            assert_eq!(parsed.orientation(), Some(orient));
        }
    }

    #[test]
    fn existing_inline_borrows_on_match_and_patches_in_place() {
        for be in [false, true] {
            for kind in [3u16, 4] {
                for prefixed in [false, true] {
                    for start in ALL_ORIENTATIONS {
                        let blob =
                            single_orient_tiff(be, kind, 1, u32::from(start.to_exif()), prefixed);
                        // Matching orientation borrows zero-copy.
                        let same = upsert_exif_orientation(Some(&blob), start)
                            .unwrap()
                            .unwrap();
                        assert!(
                            matches!(same, Cow::Borrowed(s) if core::ptr::eq(s, blob.as_slice()))
                        );

                        // Different orientation (including Identity clear) patches in place.
                        let target = if start == Orientation::Identity {
                            Orientation::Rotate90
                        } else {
                            Orientation::Identity
                        };
                        let patched = upsert_exif_orientation(Some(&blob), target)
                            .unwrap()
                            .unwrap();
                        assert!(matches!(patched, Cow::Owned(_)));
                        assert_eq!(patched.len(), blob.len());
                        assert_eq!(patched.starts_with(b"Exif\0\0"), prefixed);
                        assert_eq!(parse_exif_orientation(&patched), Some(target));
                        let parsed = zenmeta::exif::Exif::parse(&patched)
                            .expect("zenmeta parses patched TIFF");
                        assert_eq!(parsed.orientation(), Some(target));
                    }

                    // Out-of-range scalar (0 or 9) with valid inline layout can still be corrected.
                    for bad_val in [0u32, 9, 42] {
                        let blob = single_orient_tiff(be, kind, 1, bad_val, prefixed);
                        let fixed = upsert_exif_orientation(Some(&blob), Orientation::Identity)
                            .unwrap()
                            .unwrap();
                        assert!(matches!(fixed, Cow::Owned(_)));
                        assert_eq!(fixed.len(), blob.len());
                        assert_eq!(parse_exif_orientation(&fixed), Some(Orientation::Identity));
                    }
                }
            }
        }
    }

    #[test]
    fn tagless_multi_ifd_preserves_sub_ifds_and_thumbnail_via_zenmeta() {
        for be in [false, true] {
            for prefixed in [false, true] {
                for odd_tail in [false, true] {
                    let blob = rich_tagless_tiff(be, prefixed, odd_tail);

                    // Identity borrows unchanged.
                    let unchanged = upsert_exif_orientation(Some(&blob), Orientation::Identity)
                        .unwrap()
                        .unwrap();
                    assert!(
                        matches!(unchanged, Cow::Borrowed(s) if core::ptr::eq(s, blob.as_slice()))
                    );

                    // Non-Identity appends a word-aligned IFD0 with sorted Orientation.
                    let upserted = upsert_exif_orientation(Some(&blob), Orientation::Rotate270)
                        .unwrap()
                        .unwrap();
                    assert!(matches!(upserted, Cow::Owned(_)));
                    assert_eq!(upserted.starts_with(b"Exif\0\0"), prefixed);
                    assert_eq!(
                        parse_exif_orientation(&upserted),
                        Some(Orientation::Rotate270)
                    );

                    // Independent full-tree validation via zenmeta.
                    let exif = zenmeta::exif::Exif::parse(&upserted)
                        .expect("zenmeta parses appended multi-IFD TIFF");
                    assert_eq!(exif.orientation(), Some(Orientation::Rotate270));
                    assert_eq!(exif.copyright().as_deref(), Some("Copyright Test"));
                    assert!(exif.has_camera(), "Make tag must be preserved");
                    assert!(exif.has_gps(), "GPS sub-IFD must be preserved");
                    assert!(exif.has_thumbnail(), "IFD1 thumbnail must be preserved");
                    assert!(
                        set_exif_color_space(&upserted, false).is_some(),
                        "Exif sub-IFD pointer must remain valid"
                    );

                    // Subsequent call with matching orientation borrows; Identity patches without growing.
                    let again = upsert_exif_orientation(Some(&upserted), Orientation::Rotate270)
                        .unwrap()
                        .unwrap();
                    assert!(matches!(again, Cow::Borrowed(_)));
                    let cleared = upsert_exif_orientation(Some(&upserted), Orientation::Identity)
                        .unwrap()
                        .unwrap();
                    assert_eq!(cleared.len(), upserted.len());
                    assert_eq!(
                        parse_exif_orientation(&cleared),
                        Some(Orientation::Identity)
                    );
                }
            }
        }
    }

    #[test]
    fn insert_at_beginning_and_end_of_sorted_ifd0() {
        // Entry with tag > 0x0112 -> Orientation inserted first.
        let mut only_high = b"II*\0".to_vec();
        push_u32(&mut only_high, false, 8);
        push_u16(&mut only_high, false, 1);
        push_u16(&mut only_high, false, 0x0213); // YCbCrPositioning
        push_u16(&mut only_high, false, 3);
        push_u32(&mut only_high, false, 1);
        push_u16(&mut only_high, false, 1);
        push_u16(&mut only_high, false, 0);
        push_u32(&mut only_high, false, 0);

        let out_first = upsert_exif_orientation(Some(&only_high), Orientation::FlipH)
            .unwrap()
            .unwrap();
        assert_eq!(parse_exif_orientation(&out_first), Some(Orientation::FlipH));
        assert_eq!(
            zenmeta::exif::Exif::parse(&out_first)
                .unwrap()
                .orientation(),
            Some(Orientation::FlipH)
        );

        // Entry with tag < 0x0112 -> Orientation inserted last.
        let mut only_low = b"II*\0".to_vec();
        push_u32(&mut only_low, false, 8);
        push_u16(&mut only_low, false, 1);
        push_u16(&mut only_low, false, 0x0100); // ImageWidth
        push_u16(&mut only_low, false, 4);
        push_u32(&mut only_low, false, 1);
        push_u32(&mut only_low, false, 64);
        push_u32(&mut only_low, false, 0);

        let out_last = upsert_exif_orientation(Some(&only_low), Orientation::FlipV)
            .unwrap()
            .unwrap();
        assert_eq!(parse_exif_orientation(&out_last), Some(Orientation::FlipV));
        assert_eq!(
            zenmeta::exif::Exif::parse(&out_last).unwrap().orientation(),
            Some(Orientation::FlipV)
        );
    }

    #[test]
    fn refuses_malformed_bigtiff_duplicates_nonscalar_and_unsorted() {
        // Garbage / empty / short / double prefix / BigTIFF.
        for bad in [
            &[][..],
            b"garbage",
            b"II*\0\x08\0\0",
            b"Exif\0\0Exif\0\0II*\0\x08\0\0\0\0\0\0\0\0\0",
            b"II\x2b\x00\x08\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
            b"MM\x00\x2b\x00\x08\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
        ] {
            for orient in [Orientation::Identity, Orientation::Rotate90] {
                let err = upsert_exif_orientation(Some(bad), orient).unwrap_err();
                assert_eq!(*err.error(), ExifOrientationError::InvalidTiff);
                assert_eq!(err.crate_info().unwrap().name(), "zencodec");
            }
        }

        // Truncated IFD0 missing next-IFD word — rejected even when Orientation matches.
        let mut trunc = single_orient_tiff(false, 3, 1, 6, false);
        trunc.truncate(trunc.len() - 2);
        assert_eq!(
            *upsert_exif_orientation(Some(&trunc), Orientation::Rotate90)
                .unwrap_err()
                .error(),
            ExifOrientationError::InvalidTiff
        );

        // Duplicate 0x0112 entries — rejected even on apparent match or Identity.
        let mut dup = b"II*\0".to_vec();
        push_u32(&mut dup, false, 8);
        push_u16(&mut dup, false, 2);
        for val in [6u16, 1u16] {
            push_u16(&mut dup, false, 0x0112);
            push_u16(&mut dup, false, 3);
            push_u32(&mut dup, false, 1);
            push_u16(&mut dup, false, val);
            push_u16(&mut dup, false, 0);
        }
        push_u32(&mut dup, false, 0);
        for orient in [Orientation::Rotate90, Orientation::Identity] {
            assert_eq!(
                *upsert_exif_orientation(Some(&dup), orient)
                    .unwrap_err()
                    .error(),
                ExifOrientationError::UnsupportedLayout
            );
        }

        // Non-scalar Orientation (SHORT count=2, count=0, out-of-line count=3, or ASCII type).
        let short_c2 = single_orient_tiff(false, 3, 2, 1, false);
        let short_c0 = single_orient_tiff(false, 3, 0, 1, false);
        let ascii_orient = single_orient_tiff(false, 2, 1, 1, false);
        let mut ool = b"II*\0".to_vec();
        push_u32(&mut ool, false, 8);
        push_u16(&mut ool, false, 1);
        push_u16(&mut ool, false, 0x0112);
        push_u16(&mut ool, false, 3);
        push_u32(&mut ool, false, 3);
        push_u32(&mut ool, false, 26); // out-of-line
        push_u32(&mut ool, false, 0);
        ool.extend_from_slice(&[6, 0, 1, 0, 1, 0]);
        for bad in [&short_c2, &short_c0, &ascii_orient, &ool] {
            for orient in [Orientation::Identity, Orientation::Rotate90] {
                assert_eq!(
                    *upsert_exif_orientation(Some(bad), orient)
                        .unwrap_err()
                        .error(),
                    ExifOrientationError::UnsupportedLayout
                );
            }
        }

        // Unsorted IFD0 refused on append.
        let mut unsorted = b"II*\0".to_vec();
        push_u32(&mut unsorted, false, 8);
        push_u16(&mut unsorted, false, 2);
        for tag in [0x0213u16, 0x0100u16] {
            push_u16(&mut unsorted, false, tag);
            push_u16(&mut unsorted, false, 3);
            push_u32(&mut unsorted, false, 1);
            push_u16(&mut unsorted, false, 1);
            push_u16(&mut unsorted, false, 0);
        }
        push_u32(&mut unsorted, false, 0);
        assert_eq!(
            *upsert_exif_orientation(Some(&unsorted), Orientation::Rotate180)
                .unwrap_err()
                .error(),
            ExifOrientationError::UnsupportedLayout
        );
    }

    #[test]
    fn refuses_entry_limits_and_dangling_pre_append_offsets() {
        // 1,000-entry tag-less IFD0 -> appending would produce 1,001 entries -> LimitExceeded.
        let mut max_entries = b"II*\0".to_vec();
        push_u32(&mut max_entries, false, 8);
        push_u16(&mut max_entries, false, 1000);
        for i in 0..1000u16 {
            push_u16(&mut max_entries, false, 0x0200 + i);
            push_u16(&mut max_entries, false, 3);
            push_u32(&mut max_entries, false, 1);
            push_u16(&mut max_entries, false, 0);
            push_u16(&mut max_entries, false, 0);
        }
        push_u32(&mut max_entries, false, 0);
        assert_eq!(
            *upsert_exif_orientation(Some(&max_entries), Orientation::Rotate90)
                .unwrap_err()
                .error(),
            ExifOrientationError::LimitExceeded
        );
        // Identity still borrows cleanly (no insertion needed).
        assert!(matches!(
            upsert_exif_orientation(Some(&max_entries), Orientation::Identity).unwrap(),
            Some(Cow::Borrowed(_))
        ));

        // Dangling next_ifd pointing exactly to EOF (where appended IFD0 would land).
        let mut dangling_next = b"II*\0".to_vec();
        push_u32(&mut dangling_next, false, 8);
        push_u16(&mut dangling_next, false, 0);
        push_u32(&mut dangling_next, false, 14); // == tiff.len()
        assert_eq!(
            *upsert_exif_orientation(Some(&dangling_next), Orientation::Rotate90)
                .unwrap_err()
                .error(),
            ExifOrientationError::InvalidTiff
        );

        // Out-of-line value overlapping TIFF header bytes [4..8].
        let mut hdr_overlap = b"II*\0".to_vec();
        push_u32(&mut hdr_overlap, false, 8);
        push_u16(&mut hdr_overlap, false, 1);
        push_u16(&mut hdr_overlap, false, 0x010F);
        push_u16(&mut hdr_overlap, false, 2);
        push_u32(&mut hdr_overlap, false, 8);
        push_u32(&mut hdr_overlap, false, 4); // overlaps IFD0 offset word!
        push_u32(&mut hdr_overlap, false, 0);
        assert_eq!(
            *upsert_exif_orientation(Some(&hdr_overlap), Orientation::Rotate90)
                .unwrap_err()
                .error(),
            ExifOrientationError::InvalidTiff
        );

        // Out-of-line value extending past EOF.
        let mut ool_eof = b"II*\0".to_vec();
        push_u32(&mut ool_eof, false, 8);
        push_u16(&mut ool_eof, false, 1);
        push_u16(&mut ool_eof, false, 0x010F);
        push_u16(&mut ool_eof, false, 2);
        push_u32(&mut ool_eof, false, 8);
        push_u32(&mut ool_eof, false, 26); // == tiff.len()
        push_u32(&mut ool_eof, false, 0);
        assert_eq!(
            *upsert_exif_orientation(Some(&ool_eof), Orientation::Rotate90)
                .unwrap_err()
                .error(),
            ExifOrientationError::InvalidTiff
        );

        // Exif sub-IFD cycle back to IFD0.
        let mut cycle = b"II*\0".to_vec();
        push_u32(&mut cycle, false, 8);
        push_u16(&mut cycle, false, 1);
        push_u16(&mut cycle, false, 0x8769);
        push_u16(&mut cycle, false, 4);
        push_u32(&mut cycle, false, 1);
        push_u32(&mut cycle, false, 8); // points to IFD0
        push_u32(&mut cycle, false, 0);
        assert_eq!(
            *upsert_exif_orientation(Some(&cycle), Orientation::Rotate90)
                .unwrap_err()
                .error(),
            ExifOrientationError::InvalidTiff
        );

        // Error categories & Display.
        assert_eq!(
            ExifOrientationError::InvalidTiff.category(),
            ErrorCategory::Request(RequestError::Invalid(InvalidKind::Parameters))
        );
        assert_eq!(
            ExifOrientationError::UnsupportedLayout.category(),
            ErrorCategory::Request(RequestError::Invalid(InvalidKind::Parameters))
        );
        assert_eq!(
            ExifOrientationError::LimitExceeded.category(),
            ErrorCategory::Request(RequestError::Invalid(InvalidKind::Parameters))
        );
        assert_eq!(
            ExifOrientationError::AllocationFailed.category(),
            ErrorCategory::Resource(ResourceError::OutOfMemory)
        );
        assert!(!alloc::format!("{}", ExifOrientationError::InvalidTiff).is_empty());
    }
}
