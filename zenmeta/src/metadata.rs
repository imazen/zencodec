//! Retention filtering and EXIF text-editing helpers for extracted [`Metadata`].
//!
//! Container-aware rewrites should use `rewrite::Context`, which additionally
//! enforces byte budgets and rendering constraints. This module does not certify
//! whole-file privacy.

use alloc::borrow::Cow;
use alloc::sync::Arc;
use zencodec::IccRetention;
use zencodec::{Metadata, MetadataPolicy, Orientation};

use crate::exif::Exif;

/// Apply a retention [`MetadataPolicy`] to an extracted [`Metadata`] record and
/// reconcile its embedded EXIF orientation tag to match `out.orientation`.
///
/// - **ICC** is three-way ([`IccRetention`]): keep as-is, keep only when not a
///   redundant sRGB profile, or drop.
/// - **EXIF** is pruned by category via `ExifPolicy` and reconciled to
///   `out.orientation` in a single parse (zero-copy `Arc` clone when nothing is
///   dropped and orientation already matches).
/// - **Gain-map callers** should use [`crate::display::filter_for_gain_map`] to
///   validate rendering dependencies as well.
#[must_use]
pub fn filter(metadata: &Metadata, policy: &MetadataPolicy) -> Metadata {
    let f = policy.fields();
    let mut out = Metadata::none();

    out.icc_profile = match f.icc {
        IccRetention::Drop => None,
        IccRetention::Keep
        | IccRetention::DropIfCicpRepresentable
        | IccRetention::DropIfCicpSafeSoleCarrier => metadata.icc_profile.clone(),
        IccRetention::KeepNonSrgb => metadata
            .icc_profile
            .as_ref()
            .filter(|icc| !zenpixels::icc::IccIdentification::is_common_srgb(icc))
            .cloned(),
        _ => metadata.icc_profile.clone(),
    };

    out.orientation = if f.exif.orientation.keeps() {
        metadata.orientation
    } else {
        Orientation::Identity
    };

    if f.cicp.keeps() {
        out.cicp = metadata.cicp;
    }
    if f.hdr.keeps() {
        out.content_light_level = metadata.content_light_level;
        out.mastering_display = metadata.mastering_display;
        out.diffuse_white = metadata.diffuse_white;
    }
    if f.xmp.keeps() {
        out.xmp = metadata.xmp.clone();
    }

    out.exif = metadata.exif.as_ref().and_then(|src| {
        match crate::exif::retain_reconciled(src, &f.exif, Some(out.orientation))? {
            Cow::Borrowed(_) => Some(src.clone()),
            Cow::Owned(v) => Some(Arc::from(v)),
        }
    });
    out
}

/// Set the EXIF Copyright tag on `metadata`, creating an EXIF blob if absent
/// and merging into the existing one otherwise.
///
/// Written as ASCII (Exif 2.x). Unparseable existing EXIF is replaced with a
/// fresh blob carrying just this field.
#[must_use]
pub fn with_copyright(metadata: Metadata, copyright: &str) -> Metadata {
    set_exif_string(metadata, copyright, |e, t| e.set_copyright(t))
}

/// Set the EXIF Artist tag on `metadata`. See [`with_copyright`] for merge
/// semantics.
#[must_use]
pub fn with_artist(metadata: Metadata, artist: &str) -> Metadata {
    set_exif_string(metadata, artist, |e, t| e.set_artist(t))
}

fn set_exif_string(
    mut metadata: Metadata,
    text: &str,
    set: impl FnOnce(&mut Exif<'_>, &str),
) -> Metadata {
    let bytes = {
        let mut exif = metadata
            .exif
            .as_deref()
            .and_then(Exif::parse)
            .unwrap_or_default();
        set(&mut exif, text);
        exif.to_bytes()
    };
    metadata.exif = Some(Arc::from(bytes));
    metadata
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;
    use zencodec::advanced::MetadataFields;
    use zencodec::exif::{ExifPolicy, Retention};
    use zencodec::helpers::parse_exif_orientation;
    use zencodec::{Cicp, ContentLightLevel, ImageFormat, ImageInfo};
    use zenpixels::hdr::DiffuseWhite;

    fn src_exif(orientation: u16, copyright: &str, prefix: bool) -> Vec<u8> {
        let mut cw = copyright.as_bytes().to_vec();
        cw.push(0);
        let n: u16 = 3;
        let ifd_size = 2 + 12 * n as usize + 4;
        let ext_off = 8 + ifd_size;

        let mut t = Vec::new();
        t.extend_from_slice(b"II");
        t.extend_from_slice(&42u16.to_le_bytes());
        t.extend_from_slice(&8u32.to_le_bytes());
        t.extend_from_slice(&n.to_le_bytes());
        t.extend_from_slice(&0x010Fu16.to_le_bytes());
        t.extend_from_slice(&2u16.to_le_bytes());
        t.extend_from_slice(&4u32.to_le_bytes());
        t.extend_from_slice(b"Cam\0");
        t.extend_from_slice(&0x0112u16.to_le_bytes());
        t.extend_from_slice(&3u16.to_le_bytes());
        t.extend_from_slice(&1u32.to_le_bytes());
        t.extend_from_slice(&u32::from(orientation).to_le_bytes());
        t.extend_from_slice(&0x8298u16.to_le_bytes());
        t.extend_from_slice(&2u16.to_le_bytes());
        t.extend_from_slice(&(cw.len() as u32).to_le_bytes());
        t.extend_from_slice(&(ext_off as u32).to_le_bytes());
        t.extend_from_slice(&0u32.to_le_bytes());
        t.extend_from_slice(&cw);

        if prefix {
            let mut out = Vec::with_capacity(6 + t.len());
            out.extend_from_slice(b"Exif\0\0");
            out.extend_from_slice(&t);
            out
        } else {
            t
        }
    }

    fn has_tag(blob: &[u8], tag: u16) -> bool {
        blob.windows(2).any(|w| w == tag.to_le_bytes())
    }

    #[test]
    fn diffuse_white_survives_retaining_policies() {
        let white = DiffuseWhite::new(100.0).unwrap();
        let mut info = ImageInfo::new(1, 1, ImageFormat::Png);
        info.source_color.diffuse_white = Some(white);
        let metadata = Metadata::from(&info);
        for policy in [
            MetadataPolicy::PreserveExact,
            MetadataPolicy::Preserve,
            MetadataPolicy::Web,
            MetadataPolicy::ColorAndRotation,
            MetadataPolicy::Custom(MetadataFields::DISCARD_ALL.with_hdr(Retention::Keep)),
        ] {
            let filtered = filter(&metadata, &policy);
            assert_eq!(filtered.diffuse_white, Some(white), "{policy:?}");
            assert!(!filtered.is_empty(), "{policy:?}");
            assert_eq!(filter(&filtered, &policy), filtered, "{policy:?}");
        }
        let discarded = filter(
            &metadata,
            &MetadataPolicy::Custom(MetadataFields::KEEP_ALL.with_hdr(Retention::Discard)),
        );
        assert_eq!(discarded.diffuse_white, None);
        assert!(discarded.is_empty());
    }

    #[test]
    fn icc_three_way_retention() {
        let icc = vec![0xABu8; 256];
        let meta = Metadata::none().with_icc(icc.clone());
        assert_eq!(
            filter(&meta, &MetadataPolicy::Web).icc_profile.as_deref(),
            Some(icc.as_slice())
        );
        assert_eq!(
            filter(&meta, &MetadataPolicy::PreserveExact)
                .icc_profile
                .as_deref(),
            Some(icc.as_slice())
        );
        let drop = MetadataFields::KEEP_ALL.with_icc(IccRetention::Drop);
        assert!(
            filter(&meta, &MetadataPolicy::Custom(drop))
                .icc_profile
                .is_none()
        );
    }

    #[test]
    fn web_keeps_orientation_rights_drops_camera_and_xmp() {
        let src = src_exif(6, "(c) 2026 Lilith", false);
        let meta = Metadata::none()
            .with_exif(src.clone())
            .with_xmp(vec![1, 2, 3])
            .with_cicp(Cicp::SRGB)
            .with_content_light_level(ContentLightLevel::new(1000, 400));
        assert_eq!(meta.orientation, Orientation::Rotate90);

        let out = filter(&meta, &MetadataPolicy::Web);
        let e = out.exif.as_deref().expect("rewritten EXIF");
        let ex = Exif::parse(e).expect("parses");
        assert_eq!(ex.orientation(), Some(Orientation::Rotate90));
        assert_eq!(ex.copyright().unwrap(), "(c) 2026 Lilith");
        assert!(!has_tag(e, 0x010F));
        assert!(e.len() < src.len());
        assert_eq!(out.orientation, Orientation::Rotate90);
        assert!(out.xmp.is_none());
        assert_eq!(out.cicp, Some(Cicp::SRGB));
        assert!(out.content_light_level.is_some());
    }

    #[test]
    fn preserve_exact_passes_exif_through_byte_identical() {
        let src = src_exif(6, "(c) Owner", false);
        let meta = Metadata::none()
            .with_exif(src.clone())
            .with_xmp(vec![9, 9])
            .with_icc(vec![0xABu8; 200]);
        let out = filter(&meta, &MetadataPolicy::PreserveExact);
        assert_eq!(out.exif.as_deref(), Some(src.as_slice()));
        assert!(has_tag(out.exif.as_deref().unwrap(), 0x010F));
        assert_eq!(out.xmp.as_deref(), Some([9, 9].as_slice()));
        assert!(out.icc_profile.is_some());
    }

    #[test]
    fn color_and_rotation_keeps_orientation_drops_rights() {
        let src = src_exif(8, "(c) Owner", false);
        let meta = Metadata::none().with_exif(src).with_cicp(Cicp::SRGB);
        let out = filter(&meta, &MetadataPolicy::ColorAndRotation);
        let e = out.exif.as_deref().expect("EXIF");
        let ex = Exif::parse(e).expect("parses");
        assert_eq!(ex.orientation(), Some(Orientation::Rotate270));
        assert!(ex.copyright().is_none());
        assert!(!has_tag(e, 0x010F));
        assert_eq!(out.cicp, Some(Cicp::SRGB));
    }

    #[test]
    fn with_copyright_creates_and_merges_and_with_artist_creates() {
        let meta = with_copyright(Metadata::none(), "(c) 2026 Lilith");
        let e = meta.exif.as_deref().expect("EXIF created");
        assert_eq!(
            Exif::parse(e).unwrap().copyright().unwrap(),
            "(c) 2026 Lilith"
        );

        let src = src_exif(6, "old", false);
        let merged = with_copyright(Metadata::none().with_exif(src), "(c) New Owner");
        let e = merged.exif.as_deref().expect("EXIF");
        let x = Exif::parse(e).unwrap();
        assert_eq!(x.copyright().unwrap(), "(c) New Owner");
        assert_eq!(x.orientation(), Some(Orientation::Rotate90));
        assert!(has_tag(e, 0x010F), "Make preserved on merge");
        assert_eq!(merged.orientation, Orientation::Rotate90);

        let artist = with_artist(Metadata::none(), "Lilith");
        let e = artist.exif.as_deref().expect("EXIF");
        assert_eq!(Exif::parse(e).unwrap().artist().unwrap(), "Lilith");
    }

    #[test]
    fn filtered_reconciles_baked_orientation_tag() {
        let blob = src_exif(6, "(c) Owner", false);
        let meta = Metadata::none()
            .with_exif(blob)
            .with_orientation(Orientation::Identity);
        assert_eq!(meta.orientation, Orientation::Identity);
        assert_eq!(
            parse_exif_orientation(meta.exif.as_deref().unwrap()),
            Some(Orientation::Rotate90)
        );
        let out = filter(&meta, &MetadataPolicy::PreserveExact);
        assert_eq!(out.orientation, Orientation::Identity);
        assert_eq!(
            parse_exif_orientation(out.exif.as_deref().unwrap()),
            Some(Orientation::Identity)
        );
    }

    #[test]
    fn custom_drop_only_camera_and_prefix_and_empty() {
        let src = src_exif(6, "(c) Owner", false);
        let fields = MetadataFields::KEEP_ALL
            .with_exif(ExifPolicy::KEEP_ALL.with_camera(Retention::Discard));
        let out = filter(
            &Metadata::none().with_exif(src),
            &MetadataPolicy::Custom(fields),
        );
        let e = out.exif.as_deref().expect("EXIF");
        let ex = Exif::parse(e).expect("parses");
        assert_eq!(ex.orientation(), Some(Orientation::Rotate90));
        assert_eq!(ex.copyright().unwrap(), "(c) Owner");
        assert!(!has_tag(e, 0x010F));

        let meta = Metadata::none().with_orientation(Orientation::Rotate90);
        let drop_ori = MetadataFields::KEEP_ALL
            .with_exif(ExifPolicy::KEEP_ALL.with_orientation(Retention::Discard));
        assert_eq!(
            filter(&meta, &MetadataPolicy::Custom(drop_ori)).orientation,
            Orientation::Identity
        );

        let prefixed = src_exif(6, "(c) Owner", true);
        let out = filter(&Metadata::none().with_exif(prefixed), &MetadataPolicy::Web);
        let e = out.exif.as_deref().expect("EXIF");
        assert_eq!(&e[..6], b"Exif\0\0");
        let ex = Exif::parse(e).expect("parses");
        assert_eq!(ex.orientation(), Some(Orientation::Rotate90));
        assert_eq!(ex.copyright().unwrap(), "(c) Owner");

        for p in [
            MetadataPolicy::PreserveExact,
            MetadataPolicy::Preserve,
            MetadataPolicy::Web,
            MetadataPolicy::ColorAndRotation,
        ] {
            assert!(filter(&Metadata::none(), &p).is_empty());
        }
    }
}
