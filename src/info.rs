//! Image metadata types.
//!
//! Core types for describing image properties: dimensions, format,
//! color space, HDR metadata, and embedded metadata blobs.

use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::detect::SourceEncodingDetails;
use crate::gainmap::GainMapPresence;
use crate::metadata::Metadata;
use crate::{ImageFormat, Orientation};
use zenpixels::{ColorOrigin, Primaries, Transfer};

// Re-export color types from zenpixels — the canonical definitions.
pub use zenpixels::Cicp;

// =========================================================================
// ImageSequence
// =========================================================================

/// What kind of image sequence the file contains.
///
/// Determines which decoder trait is appropriate:
/// - `Single` → [`Decode`](crate::decode::Decode)
/// - `Animation` → [`AnimationFrameDecoder`](crate::decode::AnimationFrameDecoder)
/// - `Multi` → future `MultiPageDecoder` (or `Decode` for primary only)
///
/// # Key invariant
///
/// The variant tells you which decoder trait applies. Code that sees `Multi`
/// knows not to use `AnimationFrameDecoder`. Code that sees `Animation` knows
/// `MultiPageDecoder` is wrong. `Single` means only `Decode` is needed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum ImageSequence {
    /// Single image. `Decode` returns it.
    #[default]
    Single,

    /// Temporal animation: frames share a canvas size, have durations,
    /// and may use compositing (disposal, blending, reference slots).
    ///
    /// Use `AnimationFrameDecoder`.
    Animation {
        /// Number of displayed frames. `None` if unknown without full parse
        /// (e.g., GIF requires scanning all frames to count them).
        frame_count: Option<u32>,
        /// Loop count: 0 = infinite, N = play N times. `None` = unspecified.
        loop_count: Option<u32>,
        /// Whether frame N can be rendered without decoding frames 0..N-1.
        ///
        /// True when all frames are full-canvas replacements (no disposal
        /// dependencies). False for GIF/APNG with inter-frame disposal.
        /// JXL is typically true (keyframe-based).
        random_access: bool,
    },

    /// Multiple independent images in a single container.
    ///
    /// Pages may differ in dimensions, pixel format, color space, and
    /// metadata. `Decode` returns the primary image only. Other images
    /// require a `MultiPageDecoder` (future) or the codec's native API.
    ///
    /// Examples: multi-page TIFF, HEIF collections, ICO sizes, DICOM slices,
    /// GeoTIFF spectral bands.
    Multi {
        /// Number of primary-level images, excluding thumbnails, masks,
        /// and pyramid levels (those are reported via `Supplements`).
        ///
        /// `None` if unknown without full parse.
        image_count: Option<u32>,
        /// Whether image N can be decoded without decoding images 0..N-1.
        ///
        /// True for most container formats (TIFF IFDs, HEIF items, ICO
        /// entries) where each image is independently addressable.
        random_access: bool,
    },
}

impl ImageSequence {
    /// Frame/image count if known.
    ///
    /// - `Single` → `Some(1)`
    /// - `Animation` → `frame_count` (may be `None`)
    /// - `Multi` → `image_count` (may be `None`)
    pub fn count(&self) -> Option<u32> {
        match self {
            Self::Single => Some(1),
            Self::Animation { frame_count, .. } => *frame_count,
            Self::Multi { image_count, .. } => *image_count,
        }
    }

    /// Whether individual frames/images can be accessed without decoding all priors.
    pub fn random_access(&self) -> bool {
        match self {
            Self::Single => true,
            Self::Animation { random_access, .. } => *random_access,
            Self::Multi { random_access, .. } => *random_access,
        }
    }

    /// Whether this is an animation sequence.
    pub fn is_animation(&self) -> bool {
        matches!(self, Self::Animation { .. })
    }

    /// Whether this contains multiple independent images.
    pub fn is_multi(&self) -> bool {
        matches!(self, Self::Multi { .. })
    }
}

// =========================================================================
// Supplements
// =========================================================================

/// Supplemental content that accompanies the primary image(s).
///
/// These are not independent viewable images — they modify or augment
/// the primary content. Each supplement type implies a distinct access
/// pattern and a future accessor trait.
///
/// Populated during probe. May be incomplete from `probe()` (cheap) and
/// more complete from `probe_full()` (expensive).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Supplements {
    /// Reduced-resolution versions (image pyramid, thumbnails).
    ///
    /// TIFF pyramids, HEIF thumbnails, JPEG JFIF thumbnails.
    pub pyramid: bool,

    /// HDR gain map for SDR/HDR tone mapping.
    ///
    /// JPEG Ultra HDR (ISO 21496-1), AVIF gain map, JXL gain map,
    /// HEIF gain map.
    pub gain_map: bool,

    /// Depth map (portrait mode, 3D reconstruction).
    ///
    /// HEIF depth maps, Google Camera depth in JPEG, AVIF depth auxiliary.
    pub depth_map: bool,

    /// Segmentation mattes (portrait effects, hair, skin, teeth, glasses, sky).
    ///
    /// iPhone HEIC files with portrait mode or semantic segmentation.
    pub segmentation_mattes: bool,

    /// Other auxiliary images not covered by named fields.
    ///
    /// Alpha planes stored as separate images (HEIF), transparency masks
    /// (TIFF), vendor-specific auxiliary data.
    pub auxiliary: bool,
}

/// Physical pixel resolution (DPI or pixels-per-unit).
///
/// Sourced from JPEG JFIF density, PNG pHYs, TIFF XResolution/YResolution,
/// BMP biXPelsPerMeter/biYPelsPerMeter, etc.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Resolution {
    /// Horizontal pixels per unit.
    pub x: f64,
    /// Vertical pixels per unit.
    pub y: f64,
    /// Unit of measurement.
    pub unit: ResolutionUnit,
}

impl Resolution {
    /// Resolution in dots per inch. Converts from centimeters if needed.
    pub fn dpi(&self) -> (f64, f64) {
        match self.unit {
            ResolutionUnit::Inch => (self.x, self.y),
            ResolutionUnit::Centimeter => (self.x * 2.54, self.y * 2.54),
            ResolutionUnit::Meter => (self.x * 0.0254, self.y * 0.0254),
            ResolutionUnit::Unknown => (self.x, self.y),
        }
    }
}

/// Unit for [`Resolution`] values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum ResolutionUnit {
    /// Dots per inch (JPEG JFIF, TIFF).
    Inch,
    /// Dots per centimeter (TIFF).
    Centimeter,
    /// Pixels per meter (PNG pHYs, BMP).
    Meter,
    /// Unit unknown or not specified.
    #[default]
    Unknown,
}

pub use zenpixels::hdr::{ContentLightLevel, DiffuseWhite, MasteringDisplay};

/// A source's deciding color description; see [`SourceColor::authoritative`].
pub(crate) enum AuthoritativeColor<'a> {
    Icc(&'a Arc<[u8]>),
    Cicp(Cicp),
}

/// Disposition of the source file's authoritative color description.
///
/// Distinguishes a file that carries no color description ([`Absent`](Self::Absent),
/// where the format's documented default applies) from one whose authoritative
/// profile was blocked by decode policy ([`Withheld`](Self::Withheld), where decoded
/// pixels are labelled `ColorSpace::Untagged` and profile bytes are omitted).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ColorState {
    /// The file's authoritative color description was read and applied.
    Described,
    /// The file carried no color description; the format's documented default applies.
    #[default]
    Absent,
    /// An authoritative color profile was present, but decode policy withheld it.
    /// Decoded pixels are labelled `ColorSpace::Untagged` and profile bytes are absent.
    Withheld,
}

// Adapted from imazen/zenpixels fde59b96632557592cffa9b7301acd8db96ed078.
/// Precedence between color claims in the source file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum ColorAuthority {
    /// ICC profile bytes take precedence for CMS transforms.
    ///
    /// The CMS should parse `icc_profile` and use its TRC curves directly.
    /// Any CICP tag embedded inside the ICC should NOT override the TRC
    /// (i.e., `allow_use_cicp_transfer: false` in moxcms terms).
    ///
    /// Codecs should only set this when `icc_profile` is populated.
    /// Lenient consumers may fall back to `cicp` if ICC is absent.
    #[default]
    Icc,
    /// CICP codes take precedence for CMS transforms.
    ///
    /// The CMS should build a source profile from the `cicp` field
    /// (e.g., `ColorProfile::new_from_cicp()` in moxcms). The ICC profile,
    /// if present, is for backwards-compatible metadata roundtripping only.
    ///
    /// Codecs should only set this when `cicp` is populated.
    /// Lenient consumers may fall back to `icc_profile` if CICP is absent.
    Cicp,
}

impl ColorAuthority {
    /// Choose between the ICC and CICP form of a color source: the authoritative one
    /// when it is present, otherwise the other. Every reader of the authority should
    /// choose through this, so that they cannot disagree.
    #[inline]
    pub fn select<T>(self, icc: Option<T>, cicp: Option<T>) -> Option<T> {
        match self {
            Self::Icc => icc.or(cicp),
            Self::Cicp => cicp.or(icc),
        }
    }
}

/// Source color description from the image file.
///
/// Groups color-related metadata from the original source: CICP tags,
/// ICC profile, bit depth, channel count, and HDR descriptors
/// (content light level, mastering display).
///
/// These describe the *source* color space — not the current pixel
/// data's color space (which is tracked by [`zenpixels::PixelFormat`]).
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct SourceColor {
    /// CICP color description (ITU-T H.273).
    ///
    /// When present, describes the color space using code points for primaries,
    /// transfer function, and matrix coefficients. Both CICP and ICC may be
    /// present — which takes precedence depends on the format (see
    /// [`color_authority`](Self::color_authority)).
    pub cicp: Option<Cicp>,
    /// Embedded ICC color profile.
    ///
    /// Stored as `Arc<[u8]>` for cheap sharing across pipeline stages
    /// and pixel slices. Accepts `Vec<u8>` via [`with_icc_profile()`](Self::with_icc_profile).
    pub icc_profile: Option<Arc<[u8]>>,
    /// Which color field is authoritative for CMS transforms.
    ///
    /// Set by the codec during decode based on the format's spec.
    /// See [`ColorAuthority`] for per-format guidance.
    pub color_authority: ColorAuthority,
    /// Bits per channel (e.g. 8, 10, 12, 16, 32).
    ///
    /// `None` if unknown (e.g. from a header-only probe that doesn't
    /// report bit depth).
    pub bit_depth: Option<u8>,
    /// Number of channels (1=gray, 2=gray+alpha, 3=RGB, 4=RGBA).
    ///
    /// `None` if unknown.
    pub channel_count: Option<u8>,
    /// Content Light Level Info (CEA-861.3) for HDR content.
    pub content_light_level: Option<ContentLightLevel>,
    /// Mastering Display Color Volume (SMPTE ST 2086) for HDR content.
    pub mastering_display: Option<MasteringDisplay>,
    /// Luminance in cd/m² represented by a relative-linear sample of `1.0`.
    ///
    /// Use the diffuse-white anchor signalled by the format when available.
    /// If the codec adopts the BT.2408 reference white, set
    /// [`DiffuseWhite::BT2408`] (203 cd/m²). Use `None` when the anchor is
    /// unspecified. Gain-map reconstruction uses the BT.2408 anchor.
    ///
    /// PQ's 10,000 cd/m² endpoint and HLG's nominal display peak describe
    /// transfer or display behavior. Record signalled content and mastering
    /// peaks in [`zenpixels::HdrMetadata`] using
    /// [`Self::content_light_level`] and [`Self::mastering_display`] as applicable.
    pub diffuse_white: Option<DiffuseWhite>,
}

impl SourceColor {
    /// Set the CICP color description.
    pub fn with_cicp(mut self, cicp: Cicp) -> Self {
        self.cicp = Some(cicp);
        self
    }

    /// Set the ICC color profile.
    pub fn with_icc_profile(mut self, icc: impl Into<Arc<[u8]>>) -> Self {
        self.icc_profile = Some(icc.into());
        self
    }

    /// Set the bit depth.
    pub fn with_bit_depth(mut self, bit_depth: u8) -> Self {
        self.bit_depth = Some(bit_depth);
        self
    }

    /// Set the channel count.
    pub fn with_channel_count(mut self, channel_count: u8) -> Self {
        self.channel_count = Some(channel_count);
        self
    }

    /// Set the Content Light Level Info.
    pub fn with_content_light_level(mut self, clli: ContentLightLevel) -> Self {
        self.content_light_level = Some(clli);
        self
    }

    /// Set the Mastering Display Color Volume.
    pub fn with_mastering_display(mut self, mdcv: MasteringDisplay) -> Self {
        self.mastering_display = Some(mdcv);
        self
    }

    /// Set which color metadata is authoritative for CMS transforms.
    pub fn with_color_authority(mut self, authority: ColorAuthority) -> Self {
        self.color_authority = authority;
        self
    }

    /// Whether the authoritative source carrier signals PQ or HLG.
    ///
    /// The ICC check reads its CICP tag. For decoded pixels, use their current
    /// image spec, which can differ from the source carriers after conversion.
    pub fn has_hdr_transfer(&self) -> bool {
        let cicp = match self.authoritative() {
            Some(AuthoritativeColor::Cicp(cicp)) => Some(cicp),
            Some(AuthoritativeColor::Icc(icc)) => zenpixels::Cicp::from_icc(icc),
            None => None,
        };
        cicp.is_some_and(|c| matches!(c.transfer_characteristics, 16 | 18))
    }

    /// Check whether either original source carrier signals PQ or HLG.
    pub fn any_tag_has_hdr_transfer(&self) -> bool {
        if let Some(c) = self.cicp
            && matches!(c.transfer_characteristics, 16 | 18)
        {
            return true;
        }
        if let Some(ref icc) = self.icc_profile
            && let Some(c) = zenpixels::Cicp::from_icc(icc)
        {
            return matches!(c.transfer_characteristics, 16 | 18);
        }
        false
    }

    /// Read the transfer function from the raw source CICP tuple.
    ///
    /// This inspects [`Self::cicp`] even when ICC is authoritative. An absent
    /// or unrecognized CICP transfer yields [`Transfer::Unknown`]. For the
    /// selected source carrier, use [`Self::authoritative_origin`]. For
    /// decoded samples, consult their [`zenpixels::PixelFormat`].
    pub fn transfer_function(&self) -> Transfer {
        self.cicp
            .and_then(|c| Transfer::from_cicp(c.transfer_characteristics))
            .unwrap_or(Transfer::Unknown)
    }

    /// Read the primaries from the raw source CICP tuple.
    ///
    /// This inspects [`Self::cicp`] even when ICC is authoritative. An absent
    /// tuple yields [`Primaries::Bt709`] and an unrecognized code yields
    /// [`Primaries::Unknown`]. For the selected source carrier, use
    /// [`Self::authoritative_origin`].
    pub fn color_primaries(&self) -> Primaries {
        self.cicp
            .map(|c| Primaries::from_cicp(c.color_primaries).unwrap_or(Primaries::Unknown))
            .unwrap_or(Primaries::Bt709)
    }

    /// Select the source carrier for color interpretation, falling back to the
    /// other carrier when the authoritative one is absent.
    pub(crate) fn authoritative(&self) -> Option<AuthoritativeColor<'_>> {
        self.color_authority.select(
            self.icc_profile.as_ref().map(AuthoritativeColor::Icc),
            self.cicp.map(AuthoritativeColor::Cicp),
        )
    }

    /// Return the chosen source-file color claim using the codec's precedence.
    ///
    /// For full source provenance, use [`Self::color_origin`].
    pub fn authoritative_origin(&self) -> ColorOrigin {
        match self.authoritative() {
            Some(AuthoritativeColor::Icc(icc)) => ColorOrigin::from_icc(icc.clone()),
            Some(AuthoritativeColor::Cicp(cicp)) => ColorOrigin::from_cicp(cicp),
            None => ColorOrigin::assumed(),
        }
    }

    /// Return both original color carriers when they exist.
    pub fn color_origin(&self) -> ColorOrigin {
        ColorOrigin::from_icc_cicp(self.icc_profile.clone(), self.cicp)
            .unwrap_or_else(ColorOrigin::assumed)
    }
}

/// Embedded non-color metadata from the image file.
///
/// Groups metadata blobs (EXIF, XMP) that are carried through
/// decode/encode for roundtrip preservation but don't affect
/// pixel interpretation.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct EmbeddedMetadata {
    /// Embedded EXIF metadata.
    pub exif: Option<Arc<[u8]>>,
    /// Embedded XMP metadata.
    pub xmp: Option<Arc<[u8]>>,
}

impl EmbeddedMetadata {
    /// Set the EXIF metadata.
    ///
    /// Accepts `Vec<u8>`, `&[u8]`, or `Arc<[u8]>`.
    pub fn with_exif(mut self, exif: impl Into<Arc<[u8]>>) -> Self {
        self.exif = Some(exif.into());
        self
    }

    /// Set the XMP metadata.
    ///
    /// Accepts `Vec<u8>`, `&[u8]`, or `Arc<[u8]>`.
    pub fn with_xmp(mut self, xmp: impl Into<Arc<[u8]>>) -> Self {
        self.xmp = Some(xmp.into());
        self
    }

    /// Whether any metadata is present.
    pub fn is_empty(&self) -> bool {
        self.exif.is_none() && self.xmp.is_none()
    }
}

/// Image metadata obtained from probing or decoding.
///
/// # Field scope by sequence type
///
/// | Field | Single | Animation | Multi |
/// |-------|--------|-----------|-------|
/// | `width`, `height` | The image | Canvas size | Primary image only |
/// | `has_alpha` | The image | Canvas alpha | Primary image only |
/// | `orientation` | The image | Canvas orientation | Primary image only |
/// | `source_color` | The image | Overall color info | Primary image only |
/// | `embedded_metadata` | The image | Container-level | Primary image only |
///
/// For `Multi`, other images may have completely different dimensions, color
/// spaces, and metadata. Per-image information requires a future
/// `MultiPageDecoder` or the codec's native API.
#[derive(Clone)]
#[non_exhaustive]
pub struct ImageInfo {
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
    /// Detected image format.
    pub format: ImageFormat,
    /// Whether the image has an alpha channel.
    pub has_alpha: bool,
    /// Whether the source encoding uses progressive or interlaced scan order.
    ///
    /// **Definition.** The codestream is ordered as a *refinement* sequence:
    /// a decoder can render an approximation of the **whole** picture
    /// (coarser resolution, or fewer coefficient bits) before the last byte
    /// arrives, then refine it. Spatial partitions in raster order — strips,
    /// tiles, groups, row batches — are **not** progressive: they let a
    /// decoder emit *finished* regions early, never a coarse whole. Whether
    /// the decoder actually streams is irrelevant; this describes the file.
    ///
    /// Per format, that definition resolves to:
    ///
    /// | format | `true` when | never (`false`) |
    /// |---|---|---|
    /// | JPEG | progressive DCT frame (SOF2/SOF6/SOF10/SOF14 — spectral selection / successive approximation scans) | baseline / extended sequential |
    /// | PNG | Adam7 interlace | |
    /// | GIF | interlace flag on the (first) image descriptor | |
    /// | JPEG XL | the frame is split into more than one pass (`num_passes > 1`) — ISO/IEC 18181-1 progressive AC passes; a lone DC frame (`kLfFrame`) is a downscaled preview, not a pass, so a DC frame alone does not qualify | single-pass VarDCT / modular frames |
    /// | AVIF / HEIC | the primary item is a *layered* image (`a1lx` layer sizes, one operating point per layer — the AVIF specification's progressive rendering; HEIF layered items likewise) | a single AV1 / HEVC layer; **tiles are not progressive** |
    /// | WebP | — | VP8 / VP8L have no refinement order |
    /// | TIFF | — | strips and tiles are spatial partitions; TIFF/EP, DNG and BigTIFF add none |
    /// | BMP / PNM / Farbfeld / QOI / TGA / Radiance HDR / EXR | — | raster order (EXR scanline/tile) |
    /// | RAW / DNG / PDF / SVG | — | not applicable (demosaiced / rasterised) |
    ///
    /// `is_progressive` is a file-level structural property: report it from the
    /// cheap probe when the header carries it (JPEG SOF marker, PNG IHDR, GIF
    /// image descriptor, JXL frame header, AVIF `a1lx`) and leave it `false`
    /// where the format has no such order. Do not set it from a decoder's own
    /// streaming ability, and do not set it for merely *interleaved* or
    /// *tiled* layouts.
    ///
    /// Used by [`DecodePolicy::allow_progressive`](crate::decode::DecodePolicy)
    /// to reject progressive/interlaced input.
    pub is_progressive: bool,
    /// What kind of image sequence the file contains.
    ///
    /// For `Single`, all fields describe the one image.
    /// For `Animation`, `width`/`height` are the canvas size.
    /// For `Multi`, `width`/`height` describe the primary image only.
    pub sequence: ImageSequence,
    /// Supplemental content alongside the primary image(s).
    ///
    /// Pyramids, gain maps, depth maps, and other auxiliary data.
    pub supplements: Supplements,
    /// Gain map detection state.
    ///
    /// Three-state: `Unknown` (not yet probed), `Absent` (definitively none),
    /// or `Available` (metadata parsed). When `Available`, the gain map
    /// image pixels are NOT included — only the metadata and dimensions.
    pub gain_map: GainMapPresence,
    /// EXIF orientation (1-8).
    ///
    /// When a codec applies orientation during decode (rotating the pixel
    /// data), this is set to [`Identity`](Orientation::Identity) and `width`/`height`
    /// reflect the display dimensions.
    ///
    /// When orientation is NOT applied, `width`/`height` are the stored
    /// dimensions and this field tells the caller what transform to apply.
    /// Use [`display_width()`](ImageInfo::display_width) /
    /// [`display_height()`](ImageInfo::display_height) to get effective
    /// display dimensions regardless.
    pub orientation: Orientation,
    /// Physical pixel resolution (DPI).
    ///
    /// From JPEG JFIF density, PNG pHYs, TIFF resolution tags, BMP
    /// pels-per-meter, etc. `None` if the file doesn't specify resolution.
    pub resolution: Option<Resolution>,

    /// Whether the file's authoritative color description was withheld by policy.
    ///
    /// Kept private so [`color_state()`](Self::color_state) can never contradict
    /// `source_color.icc_profile` / `source_color.cicp`. Set via
    /// [`withhold_icc()`](Self::withhold_icc).
    color_withheld: bool,
    /// Source color description (CICP, ICC, bit depth, HDR metadata).
    pub source_color: SourceColor,
    /// Embedded non-color metadata (EXIF, XMP).
    pub embedded_metadata: EmbeddedMetadata,
    /// Source encoding details (quality estimate, encoder fingerprint, etc.).
    ///
    /// Populated by codecs that can detect how the image was encoded.
    /// Use [`source_encoding_details()`](ImageInfo::source_encoding_details)
    /// for the generic interface and
    /// `codec_details::<T>()` for codec-specific fields.
    ///
    /// Skipped by `PartialEq` (trait objects aren't comparable).
    pub source_encoding: Option<Arc<dyn SourceEncodingDetails>>,
    /// Non-fatal diagnostic messages from probing or decoding.
    ///
    /// Populated when the operation succeeded but encountered unusual
    /// conditions (e.g., metadata located beyond the fast-path probe cap,
    /// permissive parsing recovered from structural issues).
    pub warnings: Vec<alloc::string::String>,
}

// ImageInfo contains Arc, Vec, trait objects — heavily pointer-dependent.
// (Option<DiffuseWhite> uses NonZeroU32 niche so SourceColor fits back into 248 bytes on 64-bit.)
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<ImageInfo>() == 248);

impl ImageInfo {
    /// Create a new `ImageInfo` with the given dimensions and format.
    ///
    /// Other fields default to no alpha, single image, no metadata.
    /// Use the `with_*` builder methods to set them.
    pub fn new(width: u32, height: u32, format: ImageFormat) -> Self {
        Self {
            width,
            height,
            format,
            has_alpha: false,
            is_progressive: false,
            sequence: ImageSequence::Single,
            supplements: Supplements::default(),
            gain_map: GainMapPresence::default(),
            orientation: Orientation::Identity,
            resolution: None,
            color_withheld: false,
            source_color: SourceColor::default(),
            embedded_metadata: EmbeddedMetadata::default(),
            source_encoding: None,
            warnings: Vec::new(),
        }
    }

    /// Set whether the image has alpha.
    pub fn with_alpha(mut self, has_alpha: bool) -> Self {
        self.has_alpha = has_alpha;
        self
    }

    /// Set whether the source uses progressive or interlaced scan order.
    pub fn with_progressive(mut self, progressive: bool) -> Self {
        self.is_progressive = progressive;
        self
    }

    /// Set the image sequence type.
    pub fn with_sequence(mut self, sequence: ImageSequence) -> Self {
        self.sequence = sequence;
        self
    }

    /// Set supplemental content flags.
    pub fn with_supplements(mut self, supplements: Supplements) -> Self {
        self.supplements = supplements;
        self
    }

    /// Set gain map detection state.
    pub fn with_gain_map(mut self, gain_map: GainMapPresence) -> Self {
        self.gain_map = gain_map;
        self
    }

    /// Set physical pixel resolution.
    pub fn with_resolution(mut self, resolution: Resolution) -> Self {
        self.resolution = Some(resolution);
        self
    }

    // --- Compatibility helpers ---

    /// Whether this file contains animation.
    ///
    /// Convenience for `matches!(self.sequence, ImageSequence::Animation { .. })`.
    pub fn is_animation(&self) -> bool {
        self.sequence.is_animation()
    }

    /// Whether this file contains multiple independent images.
    pub fn is_multi_image(&self) -> bool {
        self.sequence.is_multi()
    }

    /// Whether `Decode` returns only one of multiple images in this file.
    ///
    /// True for both animation and multi-image. When true, `Decode` returns
    /// the primary image and additional images require specialized decoders.
    pub fn has_additional_images(&self) -> bool {
        !matches!(self.sequence, ImageSequence::Single)
    }

    /// Frame/image count from the sequence, if known.
    pub fn frame_count(&self) -> Option<u32> {
        self.sequence.count()
    }

    /// Set the bit depth (bits per channel). Convenience for `source_color.bit_depth`.
    pub fn with_bit_depth(mut self, bit_depth: u8) -> Self {
        self.source_color.bit_depth = Some(bit_depth);
        self
    }

    /// Set the channel count. Convenience for `source_color.channel_count`.
    pub fn with_channel_count(mut self, channel_count: u8) -> Self {
        self.source_color.channel_count = Some(channel_count);
        self
    }

    /// Set the CICP color description. Convenience for `source_color.cicp`.
    pub fn with_cicp(mut self, cicp: Cicp) -> Self {
        self.source_color.cicp = Some(cicp);
        self
    }

    /// Set the Content Light Level Info. Convenience for `source_color.content_light_level`.
    pub fn with_content_light_level(mut self, clli: ContentLightLevel) -> Self {
        self.source_color.content_light_level = Some(clli);
        self
    }

    /// Set the Mastering Display Color Volume. Convenience for `source_color.mastering_display`.
    pub fn with_mastering_display(mut self, mdcv: MasteringDisplay) -> Self {
        self.source_color.mastering_display = Some(mdcv);
        self
    }

    /// Set the ICC color profile. Convenience for `source_color.icc_profile`.
    ///
    /// Accepts `Vec<u8>`, `&[u8]`, or `Arc<[u8]>`.
    pub fn with_icc_profile(mut self, icc: impl Into<Arc<[u8]>>) -> Self {
        self.source_color.icc_profile = Some(icc.into());
        self
    }

    /// Remove any attached ICC profile and record that color was withheld whenever
    /// no authoritative CICP description remains.
    ///
    /// Codecs honoring `DecodePolicy::allow_icc == Some(false)` should call this
    /// instead of clearing `info.source_color.icc_profile = None` directly so
    /// [`color_state()`](Self::color_state) distinguishes a withheld profile from
    /// a file that never carried one.
    pub fn withhold_icc(&mut self) {
        self.source_color.icc_profile = None;
        let cicp_authoritative = self.source_color.color_authority == ColorAuthority::Cicp
            && self.source_color.cicp.is_some();
        if !cicp_authoritative {
            self.color_withheld = true;
        }
    }

    /// Disposition of the file's authoritative color description, derived from
    /// `source_color` and whether a profile was withheld via [`withhold_icc`](Self::withhold_icc).
    #[inline]
    #[must_use]
    pub const fn color_state(&self) -> ColorState {
        if self.color_withheld {
            ColorState::Withheld
        } else if self.source_color.icc_profile.is_some() || self.source_color.cicp.is_some() {
            ColorState::Described
        } else {
            ColorState::Absent
        }
    }

    /// Set which color metadata is authoritative. Convenience for `source_color.color_authority`.
    pub fn with_color_authority(mut self, authority: ColorAuthority) -> Self {
        self.source_color.color_authority = authority;
        self
    }

    /// Set the EXIF metadata. Convenience for `embedded_metadata.exif`.
    ///
    /// Accepts `Vec<u8>`, `&[u8]`, or `Arc<[u8]>`.
    pub fn with_exif(mut self, exif: impl Into<Arc<[u8]>>) -> Self {
        self.embedded_metadata.exif = Some(exif.into());
        self
    }

    /// Set the XMP metadata. Convenience for `embedded_metadata.xmp`.
    ///
    /// Accepts `Vec<u8>`, `&[u8]`, or `Arc<[u8]>`.
    pub fn with_xmp(mut self, xmp: impl Into<Arc<[u8]>>) -> Self {
        self.embedded_metadata.xmp = Some(xmp.into());
        self
    }

    /// Set the EXIF orientation.
    pub fn with_orientation(mut self, orientation: Orientation) -> Self {
        self.orientation = orientation;
        self
    }

    /// Set the source color description.
    pub fn with_source_color(mut self, source_color: SourceColor) -> Self {
        self.source_color = source_color;
        self
    }

    /// Set the embedded metadata.
    pub fn with_embedded_metadata(mut self, embedded_metadata: EmbeddedMetadata) -> Self {
        self.embedded_metadata = embedded_metadata;
        self
    }

    /// Attach source encoding details (quality estimate, codec-specific probe data).
    ///
    /// The concrete type must implement [`SourceEncodingDetails`] — typically
    /// a codec's probe type (e.g. `WebPProbe`, `JpegProbe`).
    pub fn with_source_encoding_details<T: SourceEncodingDetails + 'static>(
        mut self,
        details: T,
    ) -> Self {
        self.source_encoding = Some(Arc::new(details));
        self
    }

    /// Source encoding details, if available.
    ///
    /// Returns the generic interface for querying source quality and losslessness.
    /// Downcast to the codec-specific type via `codec_details::<T>()`.
    pub fn source_encoding_details(&self) -> Option<&dyn SourceEncodingDetails> {
        self.source_encoding.as_deref()
    }

    /// Add a single warning message.
    pub fn with_warning(mut self, msg: alloc::string::String) -> Self {
        self.warnings.push(msg);
        self
    }

    /// Replace warnings with the given list.
    pub fn with_warnings(mut self, msgs: Vec<alloc::string::String>) -> Self {
        self.warnings = msgs;
        self
    }

    /// Non-fatal diagnostic messages.
    pub fn warnings(&self) -> &[alloc::string::String] {
        &self.warnings
    }

    /// Whether any warnings were recorded.
    pub fn has_warnings(&self) -> bool {
        !self.warnings.is_empty()
    }

    /// Display width after applying EXIF orientation.
    ///
    /// For orientations 5-8 (90/270 rotation), this returns `height`.
    /// For orientations 1-4, this returns `width`.
    pub fn display_width(&self) -> u32 {
        if self.orientation.swaps_axes() {
            self.height
        } else {
            self.width
        }
    }

    /// Display height after applying EXIF orientation.
    ///
    /// For orientations 5-8 (90/270 rotation), this returns `width`.
    /// For orientations 1-4, this returns `height`.
    pub fn display_height(&self) -> u32 {
        if self.orientation.swaps_axes() {
            self.width
        } else {
            self.height
        }
    }

    /// Read the transfer function from the raw source CICP tuple.
    ///
    /// Delegates to [`SourceColor::transfer_function()`]. Consult the decoded
    /// pixels' [`zenpixels::PixelFormat`] for their current transfer function.
    pub fn transfer_function(&self) -> Transfer {
        self.source_color.transfer_function()
    }

    /// Read the primaries from the raw source CICP tuple.
    ///
    /// Delegates to [`SourceColor::color_primaries()`].
    pub fn color_primaries(&self) -> Primaries {
        self.source_color.color_primaries()
    }

    /// Get embedded metadata for roundtrip encode.
    ///
    /// Clones Arc-backed byte buffers (cheap ref-count bump).
    pub fn metadata(&self) -> Metadata {
        Metadata::from(self)
    }
}

impl core::fmt::Debug for ImageInfo {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut s = f.debug_struct("ImageInfo");
        s.field("width", &self.width)
            .field("height", &self.height)
            .field("format", &self.format)
            .field("has_alpha", &self.has_alpha)
            .field("is_progressive", &self.is_progressive)
            .field("sequence", &self.sequence)
            .field("supplements", &self.supplements)
            .field("gain_map", &self.gain_map)
            .field("orientation", &self.orientation)
            .field("color_state", &self.color_state())
            .field("source_color", &self.source_color)
            .field("embedded_metadata", &self.embedded_metadata);
        if self.source_encoding.is_some() {
            s.field("source_encoding", &"Some(...)");
        }
        if !self.warnings.is_empty() {
            s.field("warnings", &self.warnings);
        }
        s.finish()
    }
}

/// Manual `PartialEq` — skips `source_encoding` (trait objects aren't comparable).
impl PartialEq for ImageInfo {
    fn eq(&self, other: &Self) -> bool {
        self.width == other.width
            && self.height == other.height
            && self.format == other.format
            && self.has_alpha == other.has_alpha
            && self.is_progressive == other.is_progressive
            && self.sequence == other.sequence
            && self.supplements == other.supplements
            && self.gain_map == other.gain_map
            && self.orientation == other.orientation
            && self.color_state() == other.color_state()
            && self.source_color == other.source_color
            && self.resolution == other.resolution
            && self.embedded_metadata == other.embedded_metadata
            && self.warnings == other.warnings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_dimensions_normal() {
        let info = ImageInfo::new(100, 200, ImageFormat::Jpeg);
        assert_eq!(info.display_width(), 100);
        assert_eq!(info.display_height(), 200);
    }

    #[test]
    fn display_dimensions_rotated() {
        let info =
            ImageInfo::new(100, 200, ImageFormat::Jpeg).with_orientation(Orientation::Rotate90);
        assert_eq!(info.display_width(), 200);
        assert_eq!(info.display_height(), 100);
    }

    #[test]
    fn display_dimensions_rotate180() {
        let info =
            ImageInfo::new(100, 200, ImageFormat::Jpeg).with_orientation(Orientation::Rotate180);
        // 180 does not swap dimensions
        assert_eq!(info.display_width(), 100);
        assert_eq!(info.display_height(), 200);
    }

    #[test]
    fn display_dimensions_all_orientations() {
        let info = ImageInfo::new(100, 200, ImageFormat::Jpeg);
        for orient in [
            Orientation::Identity,
            Orientation::FlipH,
            Orientation::Rotate180,
            Orientation::FlipV,
        ] {
            let i = info.clone().with_orientation(orient);
            assert_eq!((i.display_width(), i.display_height()), (100, 200));
        }
        for orient in [
            Orientation::Transpose,
            Orientation::Rotate90,
            Orientation::Transverse,
            Orientation::Rotate270,
        ] {
            let i = info.clone().with_orientation(orient);
            assert_eq!((i.display_width(), i.display_height()), (200, 100));
        }
    }

    #[test]
    fn image_info_builder() {
        let info = ImageInfo::new(10, 20, ImageFormat::Png)
            .with_alpha(true)
            .with_sequence(ImageSequence::Animation {
                frame_count: Some(5),
                loop_count: None,
                random_access: false,
            })
            .with_icc_profile(alloc::vec![1, 2])
            .with_exif(alloc::vec![3, 4])
            .with_xmp(alloc::vec![5, 6]);
        assert!(info.has_alpha);
        assert!(info.is_animation());
        assert_eq!(info.frame_count(), Some(5));
        assert_eq!(
            info.source_color.icc_profile.as_deref(),
            Some([1, 2].as_slice())
        );
        assert_eq!(
            info.embedded_metadata.exif.as_deref(),
            Some([3, 4].as_slice())
        );
        assert_eq!(
            info.embedded_metadata.xmp.as_deref(),
            Some([5, 6].as_slice())
        );
    }

    #[test]
    fn image_info_eq() {
        let a = ImageInfo::new(10, 20, ImageFormat::Png).with_alpha(true);
        let b = ImageInfo::new(10, 20, ImageFormat::Png).with_alpha(true);
        assert_eq!(a, b);

        let c = ImageInfo::new(10, 20, ImageFormat::Jpeg).with_alpha(true);
        assert_ne!(a, c);
    }

    #[test]
    fn cicp_constants() {
        assert_eq!(Cicp::SRGB.color_primaries, 1);
        assert_eq!(Cicp::SRGB.transfer_characteristics, 13);
        assert_eq!(Cicp::BT2100_PQ_YCBCR_FULL.transfer_characteristics, 16);
        assert_eq!(Cicp::BT2100_HLG_YCBCR_FULL.transfer_characteristics, 18);
        const { assert!(Cicp::SRGB.full_range) };
    }

    #[test]
    fn image_info_bit_depth_channels() {
        let info = ImageInfo::new(100, 100, ImageFormat::Avif)
            .with_bit_depth(10)
            .with_channel_count(4)
            .with_alpha(true);
        assert_eq!(info.source_color.bit_depth, Some(10));
        assert_eq!(info.source_color.channel_count, Some(4));
    }

    #[test]
    fn image_info_hdr_metadata() {
        let clli = ContentLightLevel::new(4000, 1000);
        let mdcv = MasteringDisplay::new(
            [[0.680, 0.320], [0.265, 0.690], [0.150, 0.060]],
            [0.3127, 0.3290],
            4000.0,
            0.005,
        );
        let info = ImageInfo::new(3840, 2160, ImageFormat::Avif)
            .with_cicp(Cicp::BT2100_PQ_YCBCR_FULL)
            .with_content_light_level(clli)
            .with_mastering_display(mdcv);
        assert_eq!(info.source_color.cicp, Some(Cicp::BT2100_PQ_YCBCR_FULL));
        assert_eq!(
            info.source_color
                .content_light_level
                .unwrap()
                .max_content_light_level,
            4000
        );
        assert_eq!(
            info.source_color.mastering_display.unwrap().max_luminance,
            4000.0
        );
    }

    #[test]
    fn transfer_function_from_cicp() {
        use Transfer;

        let info = ImageInfo::new(100, 100, ImageFormat::Avif).with_cicp(Cicp::SRGB);
        assert_eq!(info.transfer_function(), Transfer::Srgb);

        let info =
            ImageInfo::new(100, 100, ImageFormat::Avif).with_cicp(Cicp::BT2100_PQ_YCBCR_FULL);
        assert_eq!(info.transfer_function(), Transfer::Pq);

        let info =
            ImageInfo::new(100, 100, ImageFormat::Avif).with_cicp(Cicp::BT2100_HLG_YCBCR_FULL);
        assert_eq!(
            info.transfer_function(),
            Transfer::Hlg(zenpixels::HlgMode::Scene)
        );
    }

    #[test]
    fn transfer_function_without_cicp() {
        use Transfer;

        let info = ImageInfo::new(100, 100, ImageFormat::Jpeg);
        assert_eq!(info.transfer_function(), Transfer::Unknown);
    }

    #[test]
    fn transfer_function_unrecognized_cicp() {
        use Transfer;

        // CICP with unrecognized transfer characteristics code
        let info = ImageInfo::new(100, 100, ImageFormat::Avif).with_cicp(Cicp::new(1, 99, 0, true));
        assert_eq!(info.transfer_function(), Transfer::Unknown);
    }

    #[test]
    fn cicp_display_srgb() {
        let s = alloc::format!("{}", crate::helpers::CicpDisplay(Cicp::SRGB));
        assert_eq!(s, "BT.709 / sRGB / Identity (RGB) (full range)");
    }

    #[test]
    fn cicp_display_bt2100_pq() {
        let s = alloc::format!(
            "{}",
            crate::helpers::CicpDisplay(Cicp::BT2100_PQ_YCBCR_FULL)
        );
        assert_eq!(s, "BT.2020 / PQ (SMPTE ST 2084) / BT.2020 NCL (full range)");
    }

    #[test]
    fn cicp_display_limited_range() {
        let cicp = Cicp::new(1, 1, 1, false);
        let s = alloc::format!("{}", crate::helpers::CicpDisplay(cicp));
        assert_eq!(s, "BT.709 / BT.709 / BT.709 (limited range)");
    }

    #[test]
    fn cicp_name_helpers() {
        assert_eq!(crate::helpers::color_primaries_name(1), Some("BT.709"));
        assert_eq!(
            crate::helpers::color_primaries_name(12),
            Some("SMPTE 432-1 (Display P3)")
        );
        assert_eq!(crate::helpers::color_primaries_name(255), None);

        assert_eq!(
            crate::helpers::transfer_characteristics_name(13),
            Some("sRGB")
        );
        assert_eq!(
            crate::helpers::transfer_characteristics_name(16),
            Some("PQ (SMPTE ST 2084)")
        );
        assert_eq!(
            crate::helpers::transfer_characteristics_name(18),
            Some("HLG (ARIB STD-B67)")
        );

        assert_eq!(
            crate::helpers::matrix_coefficients_name(0),
            Some("Identity (RGB)")
        );
        assert_eq!(crate::helpers::matrix_coefficients_name(6), Some("BT.601"));
        assert_eq!(
            crate::helpers::matrix_coefficients_name(9),
            Some("BT.2020 NCL")
        );
    }

    // -----------------------------------------------------------------------
    // SourceColor + ColorAuthority + has_hdr_transfer() tests
    // -----------------------------------------------------------------------

    /// Build a minimal valid ICC profile with a cicp tag for testing.
    fn build_icc_with_cicp(cp: u8, tc: u8, mc: u8, fr: bool) -> alloc::vec::Vec<u8> {
        let mut data = alloc::vec![0u8; 256];
        let size = data.len() as u32;
        data[0..4].copy_from_slice(&size.to_be_bytes());
        data[8..12].copy_from_slice(&[4, 0x40, 0, 0]);
        data[12..16].copy_from_slice(b"mntr");
        data[16..20].copy_from_slice(b"RGB ");
        data[36..40].copy_from_slice(b"acsp");
        data[128..132].copy_from_slice(&1u32.to_be_bytes());
        data[132..136].copy_from_slice(b"cicp");
        data[136..140].copy_from_slice(&144u32.to_be_bytes());
        data[140..144].copy_from_slice(&12u32.to_be_bytes());
        data[144..148].copy_from_slice(b"cicp");
        data[152] = cp;
        data[153] = tc;
        data[154] = mc;
        data[155] = if fr { 1 } else { 0 };
        data
    }

    /// Build a minimal ICC profile without a cicp tag.
    fn build_icc_no_cicp() -> alloc::vec::Vec<u8> {
        let mut data = alloc::vec![0u8; 256];
        data[0..4].copy_from_slice(&256u32.to_be_bytes());
        data[36..40].copy_from_slice(b"acsp");
        data[128..132].copy_from_slice(&1u32.to_be_bytes());
        data[132..136].copy_from_slice(b"desc");
        data[136..140].copy_from_slice(&144u32.to_be_bytes());
        data[140..144].copy_from_slice(&12u32.to_be_bytes());
        data
    }

    #[test]
    fn source_color_default_is_icc_authority() {
        let sc = SourceColor::default();
        assert_eq!(sc.color_authority, ColorAuthority::Icc);
        assert!(sc.cicp.is_none());
        assert!(sc.icc_profile.is_none());
    }

    #[test]
    fn source_color_with_color_authority() {
        let sc = SourceColor::default().with_color_authority(ColorAuthority::Cicp);
        assert_eq!(sc.color_authority, ColorAuthority::Cicp);
    }

    #[test]
    fn image_info_with_color_authority() {
        let info =
            ImageInfo::new(1, 1, ImageFormat::Png).with_color_authority(ColorAuthority::Cicp);
        assert_eq!(info.source_color.color_authority, ColorAuthority::Cicp);
    }

    // --- has_hdr_transfer() from CICP ---

    #[test]
    fn has_hdr_transfer_cicp_pq() {
        let sc = SourceColor::default().with_cicp(Cicp::BT2100_PQ_YCBCR_FULL);
        assert!(sc.has_hdr_transfer());
    }

    #[test]
    fn has_hdr_transfer_cicp_hlg() {
        let sc = SourceColor::default().with_cicp(Cicp::BT2100_HLG_YCBCR_FULL);
        assert!(sc.has_hdr_transfer());
    }

    #[test]
    fn has_hdr_transfer_cicp_srgb_is_false() {
        let sc = SourceColor::default().with_cicp(Cicp::SRGB);
        assert!(!sc.has_hdr_transfer());
    }

    #[test]
    fn has_hdr_transfer_cicp_p3_is_false() {
        let sc = SourceColor::default().with_cicp(Cicp::DISPLAY_P3);
        assert!(!sc.has_hdr_transfer());
    }

    #[test]
    fn has_hdr_transfer_cicp_bt709_is_false() {
        let sc = SourceColor::default().with_cicp(Cicp::new(1, 1, 0, true));
        assert!(!sc.has_hdr_transfer());
    }

    #[test]
    fn has_hdr_transfer_cicp_linear_is_false() {
        let sc = SourceColor::default().with_cicp(Cicp::new(1, 8, 0, true));
        assert!(!sc.has_hdr_transfer());
    }

    // --- has_hdr_transfer() from ICC cicp tag ---

    #[test]
    fn has_hdr_transfer_icc_pq_tag() {
        let icc = build_icc_with_cicp(9, 16, 0, true);
        let sc = SourceColor::default().with_icc_profile(icc);
        assert!(sc.has_hdr_transfer());
    }

    #[test]
    fn has_hdr_transfer_icc_hlg_tag() {
        let icc = build_icc_with_cicp(9, 18, 0, false);
        let sc = SourceColor::default().with_icc_profile(icc);
        assert!(sc.has_hdr_transfer());
    }

    #[test]
    fn has_hdr_transfer_icc_srgb_tag_is_false() {
        let icc = build_icc_with_cicp(1, 13, 0, true);
        let sc = SourceColor::default().with_icc_profile(icc);
        assert!(!sc.has_hdr_transfer());
    }

    #[test]
    fn has_hdr_transfer_icc_no_cicp_tag_is_false() {
        let icc = build_icc_no_cicp();
        let sc = SourceColor::default().with_icc_profile(icc);
        assert!(!sc.has_hdr_transfer());
    }

    // --- Conflicting carrier diagnostics and authority ---

    #[test]
    fn has_hdr_transfer_cicp_wins_over_icc() {
        // CICP is explicitly selected over the SDR ICC.
        let icc = build_icc_with_cicp(1, 13, 0, true);
        let sc = SourceColor::default()
            .with_cicp(Cicp::BT2100_PQ_YCBCR_FULL)
            .with_icc_profile(icc)
            .with_color_authority(ColorAuthority::Cicp);
        assert!(sc.has_hdr_transfer());
    }

    #[test]
    fn has_hdr_transfer_chooses_authority_in_both_directions() {
        let cases = [
            (Cicp::SRGB, build_icc_with_cicp(9, 16, 0, true), false),
            (
                Cicp::BT2100_PQ_YCBCR_FULL,
                build_icc_with_cicp(1, 13, 0, true),
                true,
            ),
        ];
        for (cicp, icc, cicp_is_hdr) in cases {
            let sc = SourceColor::default()
                .with_cicp(cicp)
                .with_icc_profile(icc)
                .with_color_authority(ColorAuthority::Cicp);
            assert_eq!(sc.has_hdr_transfer(), cicp_is_hdr);
            assert!(sc.any_tag_has_hdr_transfer());
            let sc = sc.with_color_authority(ColorAuthority::Icc);
            assert_eq!(sc.has_hdr_transfer(), !cicp_is_hdr);
            assert!(sc.any_tag_has_hdr_transfer());
        }
    }

    #[test]
    fn source_cicp_accessors_report_raw_codes_with_authoritative_icc() {
        let source = SourceColor::default()
            .with_icc_profile(build_icc_with_cicp(1, 13, 0, true))
            .with_color_authority(ColorAuthority::Icc);
        assert_eq!(source.transfer_function(), Transfer::Unknown);
        assert_eq!(source.color_primaries(), Primaries::Bt709);

        let source = source.with_cicp(Cicp::BT2100_PQ_YCBCR_FULL);
        assert_eq!(source.transfer_function(), Transfer::Pq);
        assert_eq!(source.color_primaries(), Primaries::Bt2020);
        assert!(!source.has_hdr_transfer());
    }

    #[test]
    fn has_hdr_transfer_cicp_pq_short_circuits_before_icc() {
        // CICP says PQ → first check matches → returns true immediately.
        // Even garbage ICC doesn't prevent detection.
        let sc = SourceColor::default()
            .with_cicp(Cicp::BT2100_PQ_YCBCR_FULL)
            .with_icc_profile(alloc::vec![0xFF; 10])
            .with_color_authority(ColorAuthority::Cicp);
        assert!(sc.has_hdr_transfer());
    }

    // --- has_hdr_transfer() with no metadata ---

    #[test]
    fn has_hdr_transfer_no_metadata_is_false() {
        let sc = SourceColor::default();
        assert!(!sc.has_hdr_transfer());
    }

    // --- has_hdr_transfer() edge cases ---

    #[test]
    fn has_hdr_transfer_empty_icc_is_false() {
        let sc = SourceColor::default().with_icc_profile(alloc::vec![]);
        assert!(!sc.has_hdr_transfer());
    }

    #[test]
    fn has_hdr_transfer_garbage_icc_is_false() {
        let sc = SourceColor::default().with_icc_profile(alloc::vec![0xFF; 200]);
        assert!(!sc.has_hdr_transfer());
    }

    // -----------------------------------------------------------------------
    // transfer_function() and color_primaries() coverage
    // -----------------------------------------------------------------------

    #[test]
    fn source_color_transfer_function() {
        let sc = SourceColor::default().with_cicp(Cicp::SRGB);
        assert_eq!(sc.transfer_function(), Transfer::Srgb);

        let sc = SourceColor::default().with_cicp(Cicp::BT2100_PQ_YCBCR_FULL);
        assert_eq!(sc.transfer_function(), Transfer::Pq);

        let sc = SourceColor::default().with_cicp(Cicp::BT2100_HLG_YCBCR_FULL);
        assert_eq!(
            sc.transfer_function(),
            Transfer::Hlg(zenpixels::HlgMode::Scene)
        );

        // No CICP → Unknown
        let sc = SourceColor::default();
        assert_eq!(sc.transfer_function(), Transfer::Unknown);
    }

    #[test]
    fn source_color_primaries() {
        let sc = SourceColor::default().with_cicp(Cicp::SRGB);
        assert_eq!(sc.color_primaries(), Primaries::Bt709);

        let sc = SourceColor::default().with_cicp(Cicp::DISPLAY_P3);
        assert_eq!(sc.color_primaries(), Primaries::DisplayP3);

        // No CICP → defaults to BT.709 (sRGB primaries)
        let sc = SourceColor::default();
        assert_eq!(sc.color_primaries(), Primaries::Bt709);
    }

    // -----------------------------------------------------------------------
    // SourceColor builder completeness
    // -----------------------------------------------------------------------

    #[test]
    fn source_color_with_icc_accepts_vec() {
        let sc = SourceColor::default().with_icc_profile(alloc::vec![1, 2, 3]);
        assert_eq!(sc.icc_profile.as_deref(), Some(&[1, 2, 3][..]));
    }

    #[test]
    fn source_color_with_icc_accepts_arc() {
        let arc: Arc<[u8]> = Arc::from(&[4, 5, 6][..]);
        let sc = SourceColor::default().with_icc_profile(arc.clone());
        assert_eq!(sc.icc_profile, Some(arc));
    }

    #[test]
    fn source_color_hdr_metadata_fields() {
        let clli = ContentLightLevel::new(1000, 400);
        let mdcv = MasteringDisplay::new(
            [[0.680, 0.320], [0.265, 0.690], [0.150, 0.060]],
            [0.3127, 0.3290],
            1000.0,
            0.005,
        );
        let sc = SourceColor::default()
            .with_content_light_level(clli)
            .with_mastering_display(mdcv);
        assert_eq!(
            sc.content_light_level.unwrap().max_content_light_level,
            1000
        );
        assert!(sc.mastering_display.is_some());
    }

    #[test]
    fn source_color_bit_depth_channel_count() {
        let sc = SourceColor::default()
            .with_bit_depth(10)
            .with_channel_count(4);
        assert_eq!(sc.bit_depth, Some(10));
        assert_eq!(sc.channel_count, Some(4));
    }

    // -----------------------------------------------------------------------
    // Format-level ColorAuthority specification tests.
    //
    // These document the expected codec behavior per format spec.
    // Codec crates should construct SourceColor following these patterns.
    // -----------------------------------------------------------------------

    /// JPEG: ICC is the only color signal. Authority is always Icc.
    #[test]
    fn spec_jpeg_icc_only() {
        let icc = alloc::vec![0u8; 128]; // placeholder
        let sc = SourceColor::default()
            .with_icc_profile(icc)
            .with_color_authority(ColorAuthority::Icc);
        assert_eq!(sc.color_authority, ColorAuthority::Icc);
        assert!(sc.icc_profile.is_some());
        assert!(sc.cicp.is_none());
    }

    /// AVIF with ICC colr box: ICC takes authority, CICP may co-exist for roundtrip.
    #[test]
    fn spec_avif_icc_colr_box() {
        let icc = alloc::vec![0u8; 128];
        let sc = SourceColor::default()
            .with_icc_profile(icc)
            .with_cicp(Cicp::BT2100_PQ_YCBCR_FULL)
            .with_color_authority(ColorAuthority::Icc);
        assert_eq!(sc.color_authority, ColorAuthority::Icc);
        assert!(sc.icc_profile.is_some());
        assert!(sc.cicp.is_some()); // preserved for roundtripping
    }

    /// AVIF with NCLX colr box (no ICC): CICP takes authority.
    #[test]
    fn spec_avif_nclx_only() {
        let sc = SourceColor::default()
            .with_cicp(Cicp::BT2100_PQ_YCBCR_FULL)
            .with_color_authority(ColorAuthority::Cicp);
        assert_eq!(sc.color_authority, ColorAuthority::Cicp);
        assert!(sc.cicp.is_some());
        assert!(sc.icc_profile.is_none());
    }

    /// PNG 3rd Ed with cICP chunk: CICP takes authority.
    #[test]
    fn spec_png_cicp_chunk() {
        let icc = alloc::vec![0u8; 128]; // iCCP may co-exist
        let sc = SourceColor::default()
            .with_cicp(Cicp::SRGB)
            .with_icc_profile(icc)
            .with_color_authority(ColorAuthority::Cicp);
        assert_eq!(sc.color_authority, ColorAuthority::Cicp);
    }

    /// PNG with only iCCP chunk (no cICP): ICC takes authority.
    #[test]
    fn spec_png_iccp_only() {
        let icc = alloc::vec![0u8; 128];
        let sc = SourceColor::default()
            .with_icc_profile(icc)
            .with_color_authority(ColorAuthority::Icc);
        assert_eq!(sc.color_authority, ColorAuthority::Icc);
        assert!(sc.cicp.is_none());
    }

    /// JXL with enum color encoding (want_icc=false): CICP takes authority.
    #[test]
    fn spec_jxl_enum_encoding() {
        let sc = SourceColor::default()
            .with_cicp(Cicp::SRGB)
            .with_color_authority(ColorAuthority::Cicp);
        assert_eq!(sc.color_authority, ColorAuthority::Cicp);
    }

    /// JXL with embedded ICC profile: ICC takes authority.
    #[test]
    fn spec_jxl_embedded_icc() {
        let icc = alloc::vec![0u8; 128];
        let sc = SourceColor::default()
            .with_icc_profile(icc)
            .with_color_authority(ColorAuthority::Icc);
        assert_eq!(sc.color_authority, ColorAuthority::Icc);
    }

    /// Codec contract: setting authority without corresponding data is a bug.
    /// This test documents what happens — not that it's correct.
    #[test]
    fn mismatch_icc_authority_no_icc_profile() {
        let sc = SourceColor::default()
            .with_cicp(Cicp::BT2100_PQ_YCBCR_FULL)
            .with_color_authority(ColorAuthority::Icc);
        // Authority says ICC, but only CICP present — codec bug.
        // The present CICP carrier is the fallback.
        assert!(sc.has_hdr_transfer());
        assert!(sc.icc_profile.is_none()); // the mismatch
    }

    /// Codec contract: setting CICP authority without cicp is a bug.
    #[test]
    fn mismatch_cicp_authority_no_cicp() {
        let icc_pq = build_icc_with_cicp(9, 16, 0, true);
        let sc = SourceColor::default()
            .with_icc_profile(icc_pq)
            .with_color_authority(ColorAuthority::Cicp);
        // Authority says CICP, but only ICC present — codec bug.
        // The present ICC carrier is the fallback.
        assert!(sc.has_hdr_transfer());
        assert!(sc.cicp.is_none()); // the mismatch
    }

    // -----------------------------------------------------------------------
    // to_color_context — drop-dupe authority enforcement
    // -----------------------------------------------------------------------

    #[test]
    fn to_color_context_cicp_authoritative_drops_icc() {
        let sc = SourceColor::default()
            .with_icc_profile(alloc::vec![1, 2, 3])
            .with_cicp(Cicp::DISPLAY_P3)
            .with_color_authority(ColorAuthority::Cicp);
        let ctx = sc.authoritative_origin();
        assert!(
            ctx.icc().is_none(),
            "ICC should be dropped when CICP is authoritative"
        );
        assert_eq!(ctx.cicp(), Some(Cicp::DISPLAY_P3));
    }

    #[test]
    fn to_color_context_icc_authoritative_drops_cicp() {
        let icc = alloc::vec![10, 20, 30];
        let sc = SourceColor::default()
            .with_icc_profile(icc.clone())
            .with_cicp(Cicp::SRGB)
            .with_color_authority(ColorAuthority::Icc);
        let ctx = sc.authoritative_origin();
        assert!(
            ctx.cicp().is_none(),
            "CICP should be dropped when ICC is authoritative"
        );
        assert_eq!(ctx.icc().map(|p| p.as_ref()), Some(icc.as_slice()));
    }

    #[test]
    fn to_color_context_cicp_authoritative_no_cicp_keeps_icc_fallback() {
        let icc = alloc::vec![10, 20, 30];
        let sc = SourceColor::default()
            .with_icc_profile(icc.clone())
            .with_color_authority(ColorAuthority::Cicp);
        let ctx = sc.authoritative_origin();
        // CICP was authoritative but absent — fall back to ICC.
        assert_eq!(ctx.icc().map(|p| p.as_ref()), Some(icc.as_slice()));
        assert!(ctx.cicp().is_none());
    }

    #[test]
    fn to_color_context_icc_authoritative_no_icc_keeps_cicp_fallback() {
        let sc = SourceColor::default()
            .with_cicp(Cicp::BT2100_PQ_YCBCR_FULL)
            .with_color_authority(ColorAuthority::Icc);
        let ctx = sc.authoritative_origin();
        // ICC was authoritative but absent — fall back to CICP.
        assert!(ctx.icc().is_none());
        assert_eq!(ctx.cicp(), Some(Cicp::BT2100_PQ_YCBCR_FULL));
    }

    #[test]
    fn to_color_context_neither_field_present() {
        let sc = SourceColor::default();
        let ctx = sc.authoritative_origin();
        assert!(ctx.icc().is_none());
        assert!(ctx.cicp().is_none());
    }

    #[test]
    fn to_color_context_as_profile_source_returns_authoritative() {
        // CICP authoritative → as_profile_source should return CICP.
        let sc = SourceColor::default()
            .with_icc_profile(alloc::vec![1, 2, 3])
            .with_cicp(Cicp::SRGB)
            .with_color_authority(ColorAuthority::Cicp);
        let ctx = sc.authoritative_origin();
        let src = ctx.kind();
        assert!(
            matches!(src, zenpixels::OriginKind::Cicp),
            "CICP authoritative should produce Cicp source, got {src:?}"
        );

        // ICC authoritative → as_profile_source should return ICC.
        let icc = alloc::vec![10, 20, 30];
        let sc = SourceColor::default()
            .with_icc_profile(icc)
            .with_cicp(Cicp::SRGB)
            .with_color_authority(ColorAuthority::Icc);
        let ctx = sc.authoritative_origin();
        let src = ctx.kind();
        assert!(
            matches!(src, zenpixels::OriginKind::Icc),
            "ICC authoritative should produce Icc source, got {src:?}"
        );
    }
}
