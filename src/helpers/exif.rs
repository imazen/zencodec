//! Lightweight EXIF orientation and color-space reconciliation helpers.
//!
//! Backed by the bounded classic-TIFF entry reader/patcher in [`crate::exif`].
//! For full IFD-tree parsing, category pruning, and TIFF re-serialization use
//! the optional `zenmeta` crate.

use zenpixels::Orientation;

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
/// synthesize a minimal orientation-only blob when no EXIF is present use
/// [`minimal_orientation_exif`], or use `zenmeta::exif::upsert_orientation` /
/// `zenmeta::exif::Exif::set_orientation` to insert into an existing tag-less
/// blob. It is the byte-level half of closing the double-rotation hazard: when
/// a decoder bakes orientation upright, the structured field says `Identity`
/// but the embedded blob still says e.g. `Rotate90`; rewriting the tag to `1`
/// keeps them in agreement.
pub fn set_exif_orientation(data: &[u8], value: Orientation) -> Option<alloc::vec::Vec<u8>> {
    crate::exif::set_orientation(data, value)
}

/// Build a minimal 26-byte little-endian classic-TIFF EXIF blob carrying only
/// the IFD0 Orientation tag (`0x0112`).
///
/// Returned as raw TIFF bytes (no `Exif\0\0` prefix): WebP `EXIF` and PNG
/// `eXIf` chunks embed raw TIFF directly, while JPEG APP1 writers prepend
/// `Exif\0\0`.
///
/// Stack-allocated, infallible, and `const`. Codecs whose display-orientation
/// carrier is EXIF use this when `Metadata::exif` is `None` and
/// `Metadata::orientation` is non-[`Identity`](Orientation::Identity). To insert
/// an orientation tag into an *existing* tag-less EXIF blob, use
/// `zenmeta::exif::upsert_orientation`.
///
/// # Examples
///
/// ```
/// use zencodec::helpers::{minimal_orientation_exif, parse_exif_orientation};
/// use zenpixels::Orientation;
///
/// let blob = minimal_orientation_exif(Orientation::Rotate90);
/// assert_eq!(blob.len(), 26);
/// assert_eq!(parse_exif_orientation(&blob), Some(Orientation::Rotate90));
/// ```
#[must_use]
pub const fn minimal_orientation_exif(orientation: Orientation) -> [u8; 26] {
    let val = orientation.to_exif();
    [
        b'I', b'I', 42, 0, 8, 0, 0, 0, // LE classic TIFF header, IFD0 @ 8
        1, 0, // 1 IFD0 entry
        0x12, 0x01, // tag 0x0112 (Orientation)
        3, 0, // type SHORT
        1, 0, 0, 0, // count = 1
        val, 0, 0, 0, // inline SHORT value + 2-byte pad
        0, 0, 0, 0, // next IFD offset = 0
    ]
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

    #[test]
    fn minimal_orientation_exif_roundtrips_all_eight() {
        for orient in [
            Orientation::Identity,
            Orientation::FlipH,
            Orientation::Rotate180,
            Orientation::FlipV,
            Orientation::Transpose,
            Orientation::Rotate90,
            Orientation::Transverse,
            Orientation::Rotate270,
        ] {
            let blob = minimal_orientation_exif(orient);
            assert_eq!(blob.len(), 26);
            assert_eq!(parse_exif_orientation(&blob), Some(orient));
            let parsed = zenmeta::exif::Exif::parse(&blob).expect("zenmeta parses minimal TIFF");
            assert_eq!(parsed.orientation(), Some(orient));
        }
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
