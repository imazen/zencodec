//! Owned metadata for encode/decode roundtrip.
//!
//! [`Metadata`] carries ICC, EXIF, XMP, CICP, HDR, and orientation data
//! using `Arc<[u8]>` for byte buffers (cheap cloning via ref-count bump).
//!
//! # Forward compatibility
//!
//! This surface is shaped so it never needs a semver-major break. Every
//! growable record ([`Metadata`], [`MetadataFields`], [`ExifPolicy`]) is
//! `#[non_exhaustive]` and built from a constructor plus `with_*` setters, and
//! every disposition enum ([`MetadataPolicy`], [`IccRetention`],
//! [`Retention`](crate::exif::Retention)) is `#[non_exhaustive]` — so new
//! record fields and new enum variants both land additively, and downstream
//! cannot struct-literal or exhaustively match these types. Query
//! [`Retention`](crate::exif::Retention) via
//! [`keeps`](crate::exif::Retention::keeps) / `discards` rather than matching,
//! so callers stay correct as variants are added.
//!
//! Anticipated additive growth (each a new field or variant, never a break):
//! partial-XMP retention beside the whole-segment `xmp` switch, gain-map and
//! depth-map retention, new [`ExifPolicy`] categories, new [`IccRetention`]
//! modes, and new color-signaling fields on [`Metadata`] /
//! [`SourceColor`](crate::SourceColor).
//!
//! The known cross-codec carrier gaps (imazen/zenpipe#36 —
//! `Metadata::orientation` emission, decode-side EXIF-orientation
//! normalization, CICP wiring for native-carrier formats, and AVIF EXIF-blob
//! preservation) are fixable as behavioral changes in the codec adapters:
//! [`Metadata`] already models every value those fixes produce
//! ([`orientation`](Metadata::orientation), [`cicp`](Metadata::cicp),
//! [`exif`](Metadata::exif)), so none require a type, field, or signature
//! change here.

use alloc::sync::Arc;

use crate::Orientation;
use crate::exif::{ExifPolicy, Retention};
use crate::info::{Cicp, ContentLightLevel, DiffuseWhite, MasteringDisplay};
use zenpixels::{Primaries, Transfer};

/// Owned image metadata for encode/decode roundtrip.
///
/// Byte buffers (ICC, EXIF, XMP) use `Arc<[u8]>` so cloning is a cheap
/// ref-count bump. Construct via [`Metadata::none()`] + builders,
/// or extract from decoded info via `From<&ImageInfo>`.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Metadata {
    /// ICC color profile.
    pub icc_profile: Option<Arc<[u8]>>,
    /// EXIF metadata.
    pub exif: Option<Arc<[u8]>>,
    /// XMP metadata.
    pub xmp: Option<Arc<[u8]>>,
    /// CICP color description.
    pub cicp: Option<Cicp>,
    /// Content Light Level Info for HDR content.
    pub content_light_level: Option<ContentLightLevel>,
    /// Mastering Display Color Volume for HDR content.
    pub mastering_display: Option<MasteringDisplay>,
    /// Absolute-luminance anchor — the nits that a relative-linear sample
    /// value of `1.0` represents.
    ///
    /// Codec-side contract: same as [`crate::SourceColor::diffuse_white`] — emit
    /// `Some(value)` for explicit signals AND for format-defined implicit
    /// defaults; reserve `None` for genuinely-ambiguous cases. See that
    /// field for the per-format guidance.
    pub diffuse_white: Option<DiffuseWhite>,
    /// EXIF orientation.
    pub orientation: Orientation,
}

// Metadata contains 3× Option<Arc<[u8]>> (fat pointers), so size varies by
// pointer width. Catch unexpected growth from new fields or alignment changes.
// (The diffuse_white Option<f32> anchor grew this 104 → 112 on 64-bit.)
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<Metadata>() == 112);

impl Metadata {
    /// Create empty metadata.
    pub fn none() -> Self {
        Self::default()
    }

    /// Set the ICC color profile.
    ///
    /// Accepts `Vec<u8>`, `&[u8]`, or `Arc<[u8]>`.
    pub fn with_icc(mut self, icc: impl Into<Arc<[u8]>>) -> Self {
        self.icc_profile = Some(icc.into());
        self
    }

    /// Set the EXIF metadata.
    ///
    /// Accepts `Vec<u8>`, `&[u8]`, or `Arc<[u8]>`.
    ///
    /// As a convenience, the Orientation tag (0x0112) is parsed from the
    /// blob and stored in `self.orientation` — but only if `self.orientation`
    /// is currently `Identity` (the default). Callers who set orientation
    /// explicitly via [`with_orientation`](Self::with_orientation) before
    /// `with_exif` keep their explicit value; callers who set it after
    /// also override the parsed one.
    pub fn with_exif(mut self, exif: impl Into<Arc<[u8]>>) -> Self {
        let bytes: Arc<[u8]> = exif.into();
        if self.orientation == Orientation::Identity
            && let Some(o) = parse_exif_orientation(&bytes)
        {
            self.orientation = o;
        }
        self.exif = Some(bytes);
        self
    }

    /// Set the XMP metadata.
    ///
    /// Accepts `Vec<u8>`, `&[u8]`, or `Arc<[u8]>`.
    pub fn with_xmp(mut self, xmp: impl Into<Arc<[u8]>>) -> Self {
        self.xmp = Some(xmp.into());
        self
    }

    /// Set the CICP color description.
    pub fn with_cicp(mut self, cicp: Cicp) -> Self {
        self.cicp = Some(cicp);
        self
    }

    /// Set the Content Light Level Info.
    pub fn with_content_light_level(mut self, clli: ContentLightLevel) -> Self {
        self.content_light_level = Some(clli);
        self
    }

    /// Set the absolute-luminance anchor (the nits of relative-linear `1.0`).
    pub fn with_diffuse_white(mut self, white: DiffuseWhite) -> Self {
        self.diffuse_white = Some(white);
        self
    }

    /// Clear the absolute-luminance anchor — drop back to "unsignalled" so a
    /// downstream re-encoder knows there is no anchor to emit, or so the
    /// converter falls through to its `DiffuseWhite::BT2408` default.
    ///
    /// Needed because `Metadata` is `#[non_exhaustive]`: callers can't reach
    /// in with a struct literal to set the field back to `None`. Pairs with
    /// [`with_diffuse_white`](Self::with_diffuse_white).
    pub fn clear_diffuse_white(mut self) -> Self {
        self.diffuse_white = None;
        self
    }

    /// Set the Mastering Display Color Volume.
    pub fn with_mastering_display(mut self, mdcv: MasteringDisplay) -> Self {
        self.mastering_display = Some(mdcv);
        self
    }

    /// Set the EXIF orientation.
    pub fn with_orientation(mut self, orientation: Orientation) -> Self {
        self.orientation = orientation;
        self
    }

    /// Whether any metadata is present.
    pub fn is_empty(&self) -> bool {
        self.icc_profile.is_none()
            && self.exif.is_none()
            && self.xmp.is_none()
            && self.cicp.is_none()
            && self.content_light_level.is_none()
            && self.mastering_display.is_none()
            && self.diffuse_white.is_none()
            && self.orientation == Orientation::Identity
    }

    /// Derive the transfer function from CICP metadata.
    ///
    /// Returns the [`Transfer`] corresponding to the CICP
    /// `transfer_characteristics` code, or [`Unknown`](Transfer::Unknown)
    /// if CICP is absent or the code is not recognized.
    pub fn transfer_function(&self) -> Transfer {
        self.cicp
            .and_then(|c| Transfer::from_cicp(c.transfer_characteristics))
            .unwrap_or(Transfer::Unknown)
    }

    /// Derive the color primaries from CICP metadata.
    ///
    /// Returns [`Bt709`](Primaries::Bt709) if CICP is absent.
    pub fn color_primaries(&self) -> Primaries {
        self.cicp
            .map(|c| Primaries::from_cicp(c.color_primaries).unwrap_or(Primaries::Unknown))
            .unwrap_or(Primaries::Bt709)
    }
}

/// How to treat the ICC profile when filtering [`Metadata`].
///
/// `#[non_exhaustive]`: ICC handling can gain dispositions (e.g. a future
/// convert-to-sRGB or keep-if-display-referred mode) without a breaking
/// change. Match with a `_` arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum IccRetention {
    /// Always drop the profile.
    Drop,
    /// Keep the profile unless it is a redundant sRGB profile — the common
    /// choice (sRGB is the assumed default, so embedding it is pure weight).
    KeepNonSrgb,
    /// Keep the profile as-is, even a redundant sRGB one (byte-faithful).
    Keep,
    /// Drop the profile when it maps to a CICP expressible as code points
    /// (sRGB / Display-P3 / BT.2020 / BT.2100…) — i.e. CICP fully describes the
    /// color. **Target-aware**: only takes effect in
    /// [`color::resolve_color_emit`](crate::color::resolve_color_emit), where the
    /// target's CICP carrier is known. In the target-blind `zenmeta::metadata::filter`
    /// path it conservatively keeps the profile.
    DropIfCicpRepresentable,
    /// Drop the profile only when the target format's CICP is safe as the sole
    /// color carrier ([`EncodeCapabilities::cicp_safe_sole_carrier`](crate::encode::EncodeCapabilities::cicp_safe_sole_carrier)
    /// — JXL today) and CICP represents the color. Like
    /// [`DropIfCicpRepresentable`](Self::DropIfCicpRepresentable), this is
    /// target-aware and keeps the profile in `zenmeta::metadata::filter`.
    DropIfCicpSafeSoleCarrier,
}

/// Per-field metadata retention for [`MetadataPolicy::Custom`].
///
/// EXIF is encapsulated in [`ExifPolicy`] (pruned by category); the remaining
/// fields use [`Retention`] (explicit `Keep`/`Discard`). This type is
/// `#[non_exhaustive]` (new fields can be added without a breaking change), so
/// downstream crates build from [`KEEP_ALL`](Self::KEEP_ALL) /
/// [`DISCARD_ALL`](Self::DISCARD_ALL) via the `with_*` builders rather than
/// struct-update syntax. Drop only GPS, keep all else:
///
/// ```
/// use zencodec::advanced::MetadataFields;
/// use zencodec::exif::{ExifPolicy, Retention};
/// let fields = MetadataFields::KEEP_ALL
///     .with_exif(ExifPolicy::KEEP_ALL.with_gps(Retention::Discard));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct MetadataFields {
    /// ICC color profile.
    pub icc: IccRetention,
    /// EXIF, pruned by category.
    pub exif: ExifPolicy,
    /// XMP, whole-segment. The XMP packet (RDF/XML) can carry GPS
    /// (`exif:GPS*`), edit history (`photoshop:History`, `xmpMM:History`),
    /// and C2PA provenance (`xmpMM` manifests), so the presets that strip
    /// privacy/bloat ([`Web`](MetadataPolicy::Web)) discard it wholesale while
    /// keeping EXIF rights.
    ///
    /// Partial XMP (e.g. keep `dc:rights`/`dc:creator`, drop GPS + history +
    /// C2PA) is a planned future addition — it needs an RDF/XML parser, so it
    /// is deferred rather than half-done. It will arrive as a *new*
    /// `MetadataFields` field (this struct is `#[non_exhaustive]`, so adding
    /// one is non-breaking); `xmp` will remain the whole-segment master switch.
    pub xmp: Retention,
    /// CICP color signaling.
    pub cicp: Retention,
    /// HDR `ContentLightLevel`, `MasteringDisplay`, and `DiffuseWhite`.
    pub hdr: Retention,
}

impl MetadataFields {
    /// Keep every field (ICC kept as-is, including a redundant sRGB).
    pub const KEEP_ALL: Self = Self {
        icc: IccRetention::Keep,
        exif: ExifPolicy::KEEP_ALL,
        xmp: Retention::Keep,
        cicp: Retention::Keep,
        hdr: Retention::Keep,
    };
    /// Discard every field.
    pub const DISCARD_ALL: Self = Self {
        icc: IccRetention::Drop,
        exif: ExifPolicy::DISCARD_ALL,
        xmp: Retention::Discard,
        cicp: Retention::Discard,
        hdr: Retention::Discard,
    };

    /// Set ICC retention. (Builder — this type is `#[non_exhaustive]`.)
    #[must_use]
    pub const fn with_icc(mut self, r: IccRetention) -> Self {
        self.icc = r;
        self
    }
    /// Set the EXIF retention policy.
    #[must_use]
    pub const fn with_exif(mut self, p: ExifPolicy) -> Self {
        self.exif = p;
        self
    }
    /// Set XMP retention.
    #[must_use]
    pub const fn with_xmp(mut self, r: Retention) -> Self {
        self.xmp = r;
        self
    }
    /// Set CICP retention.
    #[must_use]
    pub const fn with_cicp(mut self, r: Retention) -> Self {
        self.cicp = r;
        self
    }
    /// Set HDR (light-level/mastering) retention.
    #[must_use]
    pub const fn with_hdr(mut self, r: Retention) -> Self {
        self.hdr = r;
        self
    }
}

/// Field-level metadata retention policy applied by `zenmeta::metadata::filter`.
///
/// `Copy` (all variants, including `Custom(MetadataFields)`, are `Copy`) so it
/// can be bundled by value into [`EncodePolicy`](crate::encode::EncodePolicy).
///
/// **No `Default`.** Metadata retention is a privacy decision, so callers must
/// name a policy explicitly — there is no implicit fallback. [`Web`](Self::Web)
/// retains attribution for publishing; [`ColorAndRotation`](Self::ColorAndRotation)
/// also removes names/attribution. Both remove CameraOwnerName and identifiers.
/// Start from one of these presets rather than subtracting from `KEEP_ALL`.
///
/// This filters only the fields of [`Metadata`], not an entire encoded file.
/// Retained ICC profiles may contain identifying text/private tags; thumbnails,
/// auxiliary images and other container metadata outside this record require
/// codec/pipeline handling. This is not an anonymity guarantee.
///
/// # Delivery exceptions
///
/// Each variant's per-channel promise holds in the common case; these are the
/// edges where it does not, by design:
///
/// - **Unparseable or > 4 GiB EXIF under a *partial* policy ([`Web`](Self::Web),
///   [`ColorAndRotation`](Self::ColorAndRotation), or any [`Custom`](Self::Custom)
///   that drops an EXIF category) → the *whole* EXIF blob is dropped (fail-safe:
///   an unverifiable strip must not leak).** So the "keep EXIF orientation tag +
///   rights" part of those policies is *not* delivered for such a blob. The
///   authoritative [`orientation`](Metadata::orientation) **field** is separate
///   and is always preserved; only EXIF-blob-carried data (rights/copyright,
///   the embedded tag) is lost. [`PreserveExact`](Self::PreserveExact) /
///   [`Preserve`](Self::Preserve) keep EXIF byte-faithfully (no parse, so an
///   unparseable/oversize blob passes through unchanged).
/// - **Any EXIF prune drops opaque `MakerNote` and unknown Interop entries**, even
///   when `camera` is kept. MakerNotes can contain GPS/serials and internal offsets
///   that cannot be relocated safely. Uncompressed thumbnails are also dropped
///   on a rewrite; explicit thumbnail retention can keep a JPEG thumbnail's own
///   embedded metadata. The publishing presets discard thumbnails entirely.
/// - **CICP/HDR vs the pixels and any gain map** is the caller's responsibility —
///   `zenmeta::metadata::filter` cannot see the gain map; use
///   `zenmeta::display::filter_for_gain_map` when carrying one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MetadataPolicy {
    /// Keep everything the source carried, byte-faithfully — including a
    /// redundant sRGB ICC profile.
    ///
    /// One exception: if the embedded EXIF orientation tag disagrees with the
    /// authoritative [`orientation`](Metadata::orientation) field (e.g. a decoder
    /// baked the image upright and set the field to `Identity`), the tag is
    /// rewritten in place to match the field — preventing a double-rotation. The
    /// EXIF is otherwise byte-identical; only that 2-byte value changes, and only
    /// on a mismatch.
    PreserveExact,
    /// Keep everything, but drop a redundant sRGB ICC profile.
    Preserve,
    /// The web-publish set (recommended for publishing): keep the ICC profile
    /// (unless a redundant sRGB), EXIF orientation, rights (copyright/artist),
    /// EXIF colour signalling (ColorSpace / Gamma / validated Interop tags), and
    /// CICP / HDR color signaling. Drop the rest of EXIF (GPS, timestamps,
    /// camera/device identity, CameraOwnerName, ImageUniqueID, thumbnail) and all XMP.
    /// Attribution includes Photographer/ImageEditor and can expose names/contact
    /// details; use `ColorAndRotation` when that is not intended.
    Web,
    /// Keep only what places pixels on screen: the ICC profile (unless a
    /// redundant sRGB), CICP / HDR color signaling, EXIF orientation and EXIF
    /// colour signalling (ColorSpace / Gamma / validated Interop tags). Drops
    /// attribution, XMP, and all other EXIF.
    ColorAndRotation,
    /// Explicit per-field control via [`MetadataFields`].
    Custom(MetadataFields),
}

impl MetadataPolicy {
    /// Resolve the policy to its concrete per-field retention set.
    #[must_use]
    pub fn fields(&self) -> MetadataFields {
        match self {
            Self::PreserveExact => MetadataFields::KEEP_ALL,
            Self::Preserve => MetadataFields {
                icc: IccRetention::KeepNonSrgb,
                ..MetadataFields::KEEP_ALL
            },
            Self::Web => MetadataFields {
                icc: IccRetention::KeepNonSrgb,
                exif: ExifPolicy::ATTRIBUTED_ORIENTATION,
                xmp: Retention::Discard,
                cicp: Retention::Keep,
                hdr: Retention::Keep,
            },
            Self::ColorAndRotation => MetadataFields {
                icc: IccRetention::KeepNonSrgb,
                exif: ExifPolicy::ORIENTATION_ONLY,
                xmp: Retention::Discard,
                cicp: Retention::Keep,
                hdr: Retention::Keep,
            },
            Self::Custom(f) => *f,
        }
    }
}

/// Extract a [`Metadata`] from decoded [`ImageInfo`](crate::ImageInfo).
///
/// `info.orientation` is taken as the authoritative orientation **verbatim** — it
/// is *not* re-derived from the embedded EXIF tag. A decoder MUST set
/// `info.orientation` to the intended display orientation (the EXIF tag value if
/// it carries the rotation, or `Identity` if it baked the pixels upright). If a
/// decoder leaves `info.orientation` at the default `Identity` while
/// `embedded_metadata.exif` still carries a non-identity tag, `zenmeta::metadata::filter` will
/// reconcile the blob's tag down to `Identity` — silently discarding the rotation.
/// (The [`with_exif`](Metadata::with_exif) builder, by contrast, syncs the field
/// from the tag; `From` trusts the decoder.)
impl From<&crate::ImageInfo> for Metadata {
    fn from(info: &crate::ImageInfo) -> Self {
        Self {
            icc_profile: info.source_color.icc_profile.clone(),
            exif: info.embedded_metadata.exif.clone(),
            xmp: info.embedded_metadata.xmp.clone(),
            cicp: info.source_color.cicp,
            content_light_level: info.source_color.content_light_level,
            mastering_display: info.source_color.mastering_display,
            diffuse_white: info.source_color.diffuse_white,
            orientation: info.orientation,
        }
    }
}

/// Parse the EXIF Orientation tag (0x0112) from a TIFF/EXIF blob.
///
/// Delegates to the canonical implementation in
/// [`helpers::parse_exif_orientation`](crate::helpers::parse_exif_orientation),
/// which performs full bounds-checking, supports both `SHORT` and `LONG`
/// TIFF types, validates the TIFF magic, and caps IFD entry count to
/// prevent DoS from malformed data.
///
/// Handles both little-endian (`II*\0`) and big-endian (`MM\0*`) byte
/// orders. Returns `None` if the blob is malformed or no Orientation
/// tag exists.
fn parse_exif_orientation(blob: &[u8]) -> Option<Orientation> {
    crate::helpers::parse_exif_orientation(blob)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ImageFormat;

    #[test]
    fn metadata_roundtrip() {
        let info = crate::ImageInfo::new(100, 200, ImageFormat::Jpeg)
            .with_icc_profile(alloc::vec![1, 2, 3])
            .with_exif(alloc::vec![4, 5])
            .with_cicp(Cicp::SRGB)
            .with_content_light_level(ContentLightLevel {
                max_content_light_level: 1000,
                max_frame_average_light_level: 400,
            });
        let meta = info.metadata();
        assert_eq!(meta.icc_profile.as_deref(), Some([1, 2, 3].as_slice()));
        assert_eq!(meta.exif.as_deref(), Some([4, 5].as_slice()));
        assert!(meta.xmp.is_none());
        assert_eq!(meta.cicp, Some(Cicp::SRGB));
        assert_eq!(
            meta.content_light_level.unwrap().max_content_light_level,
            1000
        );
        assert!(meta.mastering_display.is_none());
        assert!(!meta.is_empty());
    }

    #[test]
    fn metadata_empty() {
        let meta = Metadata::none();
        assert!(meta.is_empty());
    }

    #[test]
    fn metadata_with_cicp_not_empty() {
        let meta = Metadata::none().with_cicp(Cicp::SRGB);
        assert!(!meta.is_empty());
    }

    #[test]
    fn metadata_with_hdr_not_empty() {
        let meta = Metadata::none().with_content_light_level(ContentLightLevel {
            max_content_light_level: 1000,
            max_frame_average_light_level: 400,
        });
        assert!(!meta.is_empty());
    }

    #[test]
    fn metadata_orientation_roundtrip() {
        let info = crate::ImageInfo::new(100, 200, ImageFormat::Jpeg)
            .with_orientation(Orientation::Rotate90);
        let meta = info.metadata();
        assert_eq!(meta.orientation, Orientation::Rotate90);
    }

    #[test]
    fn metadata_orientation_default_is_normal() {
        let meta = Metadata::none();
        assert_eq!(meta.orientation, Orientation::Identity);
    }

    #[test]
    fn metadata_with_orientation_builder() {
        let meta = Metadata::none().with_orientation(Orientation::Rotate270);
        assert_eq!(meta.orientation, Orientation::Rotate270);
    }

    #[test]
    fn metadata_orientation_not_empty() {
        let meta = Metadata::none().with_orientation(Orientation::Rotate90);
        assert!(!meta.is_empty());
    }

    #[test]
    fn metadata_identity_orientation_is_empty() {
        let meta = Metadata::none().with_orientation(Orientation::Identity);
        assert!(meta.is_empty());
    }

    #[test]
    fn metadata_transfer_function() {
        let meta = Metadata::none().with_cicp(Cicp::SRGB);
        assert_eq!(meta.transfer_function(), Transfer::Srgb);

        let meta = Metadata::none();
        assert_eq!(meta.transfer_function(), Transfer::Unknown);
    }

    #[test]
    fn metadata_builder() {
        let meta = Metadata::none()
            .with_icc(alloc::vec![1, 2, 3])
            .with_exif(alloc::vec![4, 5])
            .with_cicp(Cicp::SRGB)
            .with_orientation(Orientation::Rotate90);
        assert!(!meta.is_empty());
        assert_eq!(meta.icc_profile.as_deref(), Some([1, 2, 3].as_slice()));
        assert_eq!(meta.exif.as_deref(), Some([4, 5].as_slice()));
        assert!(meta.xmp.is_none());
        assert_eq!(meta.cicp, Some(Cicp::SRGB));
        assert_eq!(meta.orientation, Orientation::Rotate90);
    }

    #[test]
    fn metadata_from_image_info() {
        let info = crate::ImageInfo::new(100, 200, ImageFormat::Jpeg)
            .with_icc_profile(alloc::vec![10, 20, 30])
            .with_exif(alloc::vec![4, 5])
            .with_cicp(Cicp::SRGB)
            .with_orientation(Orientation::Rotate270);
        let meta = Metadata::from(&info);
        assert_eq!(meta.icc_profile.as_deref(), Some([10, 20, 30].as_slice()));
        assert_eq!(meta.exif.as_deref(), Some([4, 5].as_slice()));
        assert_eq!(meta.cicp, Some(Cicp::SRGB));
        assert_eq!(meta.orientation, Orientation::Rotate270);
    }

    fn build_minimal_exif_with_orientation(value: u16, big_endian: bool) -> alloc::vec::Vec<u8> {
        let mut v = alloc::vec::Vec::new();
        if big_endian {
            v.extend_from_slice(b"MM\x00\x2a");
            v.extend_from_slice(&8u32.to_be_bytes());
            v.extend_from_slice(&1u16.to_be_bytes());
            v.extend_from_slice(&0x0112u16.to_be_bytes());
            v.extend_from_slice(&3u16.to_be_bytes());
            v.extend_from_slice(&1u32.to_be_bytes());
            // SHORT value is padded right within 4-byte value field; for BE
            // the value sits in the FIRST 2 bytes.
            v.extend_from_slice(&value.to_be_bytes());
            v.extend_from_slice(&[0u8, 0]);
            v.extend_from_slice(&0u32.to_be_bytes());
        } else {
            v.extend_from_slice(b"II\x2a\x00");
            v.extend_from_slice(&8u32.to_le_bytes());
            v.extend_from_slice(&1u16.to_le_bytes());
            v.extend_from_slice(&0x0112u16.to_le_bytes());
            v.extend_from_slice(&3u16.to_le_bytes());
            v.extend_from_slice(&1u32.to_le_bytes());
            v.extend_from_slice(&(value as u32).to_le_bytes());
            v.extend_from_slice(&0u32.to_le_bytes());
        }
        v
    }

    #[test]
    fn parse_exif_orientation_le_returns_correct_variant() {
        let blob = build_minimal_exif_with_orientation(6, false);
        assert_eq!(parse_exif_orientation(&blob), Some(Orientation::Rotate90));
    }

    #[test]
    fn parse_exif_orientation_be_returns_correct_variant() {
        let blob = build_minimal_exif_with_orientation(6, true);
        assert_eq!(parse_exif_orientation(&blob), Some(Orientation::Rotate90));
    }

    #[test]
    fn parse_exif_orientation_garbage_returns_none() {
        assert_eq!(parse_exif_orientation(b"garbage"), None);
        assert_eq!(parse_exif_orientation(&[]), None);
        assert_eq!(parse_exif_orientation(&[0u8; 7]), None);
    }

    #[test]
    fn with_exif_auto_parses_orientation_from_blob() {
        let blob = build_minimal_exif_with_orientation(8, false);
        let meta = Metadata::none().with_exif(blob);
        assert_eq!(meta.orientation, Orientation::Rotate270);
    }

    /// Build TIFF with the orientation tag stored as TIFF_LONG (type 4)
    /// instead of SHORT (type 3). The previous loose parser in this file
    /// only read u16 at +8 regardless of type, so for big-endian LONG it
    /// would read the high zero bytes and miss the value. The delegated
    /// helper handles both types correctly.
    fn build_exif_with_long_orientation(value: u32, big_endian: bool) -> alloc::vec::Vec<u8> {
        let mut v = alloc::vec::Vec::new();
        if big_endian {
            v.extend_from_slice(b"MM\x00\x2a");
            v.extend_from_slice(&8u32.to_be_bytes());
            v.extend_from_slice(&1u16.to_be_bytes());
            v.extend_from_slice(&0x0112u16.to_be_bytes());
            v.extend_from_slice(&4u16.to_be_bytes()); // type = LONG
            v.extend_from_slice(&1u32.to_be_bytes());
            v.extend_from_slice(&value.to_be_bytes());
        } else {
            v.extend_from_slice(b"II\x2a\x00");
            v.extend_from_slice(&8u32.to_le_bytes());
            v.extend_from_slice(&1u16.to_le_bytes());
            v.extend_from_slice(&0x0112u16.to_le_bytes());
            v.extend_from_slice(&4u16.to_le_bytes()); // type = LONG
            v.extend_from_slice(&1u32.to_le_bytes());
            v.extend_from_slice(&value.to_le_bytes());
        }
        v
    }

    #[test]
    fn parse_exif_orientation_accepts_long_type_be() {
        let blob = build_exif_with_long_orientation(6, true);
        assert_eq!(parse_exif_orientation(&blob), Some(Orientation::Rotate90));
    }

    #[test]
    fn parse_exif_orientation_accepts_long_type_le() {
        let blob = build_exif_with_long_orientation(8, false);
        assert_eq!(parse_exif_orientation(&blob), Some(Orientation::Rotate270));
    }

    #[test]
    fn with_exif_does_not_override_explicit_orientation() {
        let blob = build_minimal_exif_with_orientation(6, false);
        let meta = Metadata::none()
            .with_orientation(Orientation::FlipH)
            .with_exif(blob);
        // Explicit FlipH must win over the EXIF blob's Rotate90.
        assert_eq!(meta.orientation, Orientation::FlipH);
    }

    // ── MetadataPolicy field resolution ────────────────────────────────────

    #[test]
    fn policy_fields_resolution() {
        assert_eq!(
            MetadataPolicy::PreserveExact.fields(),
            MetadataFields::KEEP_ALL
        );
        assert_eq!(
            MetadataPolicy::PreserveExact.fields().icc,
            IccRetention::Keep
        );
        assert_eq!(
            MetadataPolicy::Preserve.fields().icc,
            IccRetention::KeepNonSrgb
        );
        assert_eq!(MetadataPolicy::Preserve.fields().exif, ExifPolicy::KEEP_ALL);

        let web = MetadataPolicy::Web.fields();
        assert_eq!(web.icc, IccRetention::KeepNonSrgb);
        assert_eq!(web.exif, ExifPolicy::ATTRIBUTED_ORIENTATION);
        assert_eq!(web.xmp, Retention::Discard);
        assert_eq!(web.cicp, Retention::Keep);
        assert_eq!(web.hdr, Retention::Keep);

        let car = MetadataPolicy::ColorAndRotation.fields();
        assert_eq!(car.exif, ExifPolicy::ORIENTATION_ONLY);
        assert_eq!(car.cicp, Retention::Keep);

        let custom = MetadataFields {
            xmp: Retention::Keep,
            ..MetadataFields::DISCARD_ALL
        };
        assert_eq!(MetadataPolicy::Custom(custom).fields(), custom);
    }

    #[test]
    fn diffuse_white_alone_is_not_empty() {
        let metadata = Metadata::none().with_diffuse_white(DiffuseWhite::new(100.0).unwrap());
        assert!(!metadata.is_empty());
        assert!(metadata.clear_diffuse_white().is_empty());
    }
}
