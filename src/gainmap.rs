//! Cross-codec gain map interchange types (converged onto [`zenpixels::GainMapMetadata`]).
//!
//! Codec-level gain-map carriers ([`crate::gainmap::GainMapInfo`],
//! [`crate::gainmap::GainMapPresence`], [`crate::gainmap::GainMapRender`],
//! [`crate::gainmap::GainMapSource`], [`crate::gainmap::DecodedGainMap`]) live
//! here using `zenpixels`' exact-rational [`zenpixels::GainMapMetadata`] with
//! zero `libm` dependency.
//!
//! ISO 21496-1 binary wire parsing/serialization (`parse_iso21496_fmt`,
//! `serialize_iso21496_fmt`), UltraHDR XMP, and Apple MakerNote HDR helpers live
//! in the optional `zenmeta` crate (`zenmeta::gainmap`, `zenmeta::xmp::gainmap`,
//! `zenmeta::apple`).

use alloc::boxed::Box;
use alloc::sync::Arc;

use crate::info::Cicp;

pub use zenpixels::{
    GainMapChannels, GainMapColorSpace, GainMapComponent, GainMapDirection, GainMapMetadata,
    SignedFraction, UnsignedFraction,
};

/// Complete gain map description: exact rational parameters + image properties + alternate color.
///
/// Returned from probing when a gain map is detected. Contains enough
/// information to describe the gain map without carrying pixel data.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct GainMapInfo {
    /// Exact rational ISO 21496-1 gain map parameters.
    pub params: GainMapMetadata,
    /// Gain map image width in pixels.
    pub width: u32,
    /// Gain map image height in pixels.
    pub height: u32,
    /// Number of gain map channels: 1 (luminance) or 3 (per-channel RGB).
    pub channels: u8,
    /// Bit depth of the gain map image's samples: 8, 10, or 12.
    ///
    /// The gain-map image can be deeper than 8-bit on AVIF/JXL, and carriers that
    /// declare a sample depth (AVIF `av1C`, the JXL `jhgm` codestream) need it.
    /// Defaults to 8 — the UltraHDR / JPEG-MPF norm.
    pub bit_depth: u8,
    /// CICP color description of the alternate (typically HDR) rendition.
    pub alternate_cicp: Option<Cicp>,
    /// ICC profile of the alternate rendition.
    pub alternate_icc: Option<Arc<[u8]>>,
}

impl GainMapInfo {
    /// Create with required fields. `bit_depth` defaults to 8 and the optional
    /// alternate-color fields to `None`; set them with the builders.
    pub fn new(params: GainMapMetadata, width: u32, height: u32, channels: u8) -> Self {
        Self {
            params,
            width,
            height,
            channels,
            bit_depth: 8,
            alternate_cicp: None,
            alternate_icc: None,
        }
    }

    /// Set the gain map image's sample bit depth (8, 10, or 12). Defaults to 8.
    pub fn with_bit_depth(mut self, bit_depth: u8) -> Self {
        self.bit_depth = bit_depth;
        self
    }

    /// Set the alternate rendition's CICP color description.
    pub fn with_alternate_cicp(mut self, cicp: Cicp) -> Self {
        self.alternate_cicp = Some(cicp);
        self
    }

    /// Set the alternate rendition's ICC profile.
    pub fn with_alternate_icc(mut self, icc: impl Into<Arc<[u8]>>) -> Self {
        self.alternate_icc = Some(icc.into());
        self
    }
}

/// Gain map detection state during probe.
///
/// Three-state presence indicator:
/// - `Unknown` — can't determine from bytes probed (gain map may be beyond probe window)
/// - `Absent` — definitively no gain map in this file
/// - `Available` — gain map found and metadata parsed
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum GainMapPresence {
    /// Cannot determine gain map presence from bytes probed so far.
    #[default]
    Unknown,
    /// File definitively has no gain map.
    Absent,
    /// Gain map present, metadata parsed.
    Available(Box<GainMapInfo>),
}

impl GainMapPresence {
    /// Whether a gain map is definitely present.
    pub fn is_present(&self) -> bool {
        matches!(self, Self::Available(_))
    }

    /// Whether a gain map is definitively absent.
    pub fn is_absent(&self) -> bool {
        matches!(self, Self::Absent)
    }

    /// Whether gain map presence is unknown.
    pub fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown)
    }

    /// Reference to the gain map info, if available.
    pub fn info(&self) -> Option<&GainMapInfo> {
        match self {
            Self::Available(info) => Some(info),
            _ => None,
        }
    }

    /// Consume and return the gain map info, if available.
    pub fn into_info(self) -> Option<Box<GainMapInfo>> {
        match self {
            Self::Available(info) => Some(info),
            _ => None,
        }
    }
}

/// How a decoder should render a gain-map (HDR) image — the caller's intent for
/// what `decode()` produces.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
pub enum GainMapRender {
    /// Decode only the SDR base image; ignore the gain map. **Default**.
    #[default]
    BaseOnly,
    /// Reconstruct HDR by applying the gain map to the base, rendered for the
    /// display's HDR headroom.
    ReconstructHdr {
        /// Target display HDR headroom (linear multiple of SDR white). `None` = the
        /// gain map's encoded maximum (full reconstruction).
        target_headroom: Option<f32>,
    },
    /// Decode the SDR base **and** surface the gain map (a [`DecodedGainMap`] in the
    /// decode output's extras) without compositing — for transcoding or custom HDR
    /// processing.
    Components,
}

/// Raw gain map data extracted from container — not yet pixel-decoded.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct GainMapSource {
    /// Raw encoded bitstream of the gain map image.
    pub data: alloc::vec::Vec<u8>,
    /// Codec format needed to decode `data`.
    pub format: crate::ImageFormat,
    /// ISO 21496-1 gain map metadata (parsed from container).
    pub metadata: GainMapInfo,
    /// Nesting depth. 0 = gain map of a primary image.
    /// Callers should reject `depth >= 1` to prevent recursion.
    pub depth: u8,
}

impl GainMapSource {
    /// Create a new gain map source.
    pub fn new(
        data: alloc::vec::Vec<u8>,
        format: crate::ImageFormat,
        metadata: GainMapInfo,
    ) -> Self {
        Self {
            data,
            format,
            metadata,
            depth: 0,
        }
    }

    /// Set the recursion depth.
    pub fn with_depth(mut self, depth: u8) -> Self {
        self.depth = depth;
        self
    }
}

/// Decoded gain map image — cross-codec normalized type.
#[derive(Debug)]
#[non_exhaustive]
pub struct DecodedGainMap {
    /// Gain map image pixels.
    pub pixels: zenpixels::PixelBuf,
    /// ISO 21496-1 gain map metadata.
    pub metadata: GainMapInfo,
}

impl DecodedGainMap {
    /// Create a new decoded gain map.
    pub fn new(pixels: zenpixels::PixelBuf, metadata: GainMapInfo) -> Self {
        Self { pixels, metadata }
    }

    /// Admit integer gain samples for a codec carrier and stamp actual dimensions.
    ///
    /// For full U16 storage, the caller supplies the carrier's original bit
    /// depth in metadata. Native single-component packing declares its own depth.
    /// Alternate carrier tags are retained as provenance.
    pub fn try_new(
        pixels: zenpixels::PixelBuf,
        mut metadata: GainMapInfo,
    ) -> Result<Self, GainMapIngestError> {
        use zenpixels::{AlphaMode, BitPacking, ChannelOrder, ColorSpace, SampleType};
        let spec = pixels.format();
        let channels = match spec.layout().order() {
            ChannelOrder::Gray => 1,
            ChannelOrder::Rgb => 3,
            _ => return Err(GainMapIngestError::Layout),
        };
        if !matches!(spec.color(), ColorSpace::Untagged { total_channels: count, alpha: AlphaMode::None } if *count == channels)
            || pixels.width() == 0
            || pixels.height() == 0
        {
            return Err(GainMapIngestError::Layout);
        }
        metadata.bit_depth = match (spec.layout().sample(), spec.layout().packing()) {
            (SampleType::U8, BitPacking::Full) => 8,
            (SampleType::U16, BitPacking::Full)
                if matches!(metadata.bit_depth, 8 | 10 | 12 | 16) =>
            {
                metadata.bit_depth
            }
            (
                SampleType::U16,
                BitPacking::Lsb { bits }
                | BitPacking::Msb { bits }
                | BitPacking::Shifted { bits, .. },
            ) if matches!(bits.get(), 8 | 10 | 12 | 16) => bits.get(),
            _ => return Err(GainMapIngestError::BitDepth),
        };
        if !metadata.params.is_valid() {
            return Err(GainMapIngestError::Parameters);
        }
        if let Some(profile) = metadata.alternate_icc.as_deref()
            && !matches!(
                zenpixels::IccColorSpace::from_icc(profile),
                Some(zenpixels::IccColorSpace::Rgb | zenpixels::IccColorSpace::Gray)
            )
        {
            return Err(GainMapIngestError::AlternateProfile);
        }
        metadata.width = pixels.width();
        metadata.height = pixels.height();
        metadata.channels = channels;
        Ok(Self { pixels, metadata })
    }

    /// Gain-map image width, read from [`pixels`](Self::pixels).
    pub fn width(&self) -> u32 {
        self.pixels.width()
    }

    /// Gain-map image height, read from [`pixels`](Self::pixels).
    pub fn height(&self) -> u32 {
        self.pixels.height()
    }

    /// Gain-map channel count (1 = luminance, 3 = per-channel), read from [`pixels`](Self::pixels).
    pub fn channels(&self) -> u8 {
        self.pixels.format().layout().channels() as u8
    }
}

/// Why decoded gain samples could not be admitted for an integer carrier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum GainMapIngestError {
    /// Expected nonempty, untagged Gray or RGB samples.
    Layout,
    /// The sample storage does not carry the stated gain-map depth.
    BitDepth,
    /// Gain parameters failed invariant validation.
    Parameters,
    /// An alternate ICC must describe a display color model.
    AlternateProfile,
}

impl core::fmt::Display for GainMapIngestError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Layout => f.write_str("gain map requires nonempty numeric Gray or RGB samples"),
            Self::BitDepth => f.write_str("gain-map depth disagrees with its integer storage"),
            Self::Parameters => f.write_str("gain-map metadata failed invariant validation"),
            Self::AlternateProfile => {
                f.write_str("gain-map alternate ICC must describe RGB or gray")
            }
        }
    }
}

impl core::error::Error for GainMapIngestError {}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use zenpixels::{AlphaMode, ColorSpace, PixelBuf, PixelFormat, SampleLayout};

    #[test]
    fn decoded_gain_map_try_new_validates_layout_depth_and_profile() {
        let meta = GainMapMetadata::sdr_to_hdr_stops(2.0).unwrap();
        let info = GainMapInfo::new(meta, 1, 1, 1);

        let untagged_gray8 = PixelFormat::new_const(
            SampleLayout::GRAY8,
            ColorSpace::Untagged {
                total_channels: 1,
                alpha: AlphaMode::None,
            },
        );
        let gray8 = PixelBuf::from_bytes(vec![128; 4], 2, 2, untagged_gray8.clone()).unwrap();
        let gm = DecodedGainMap::try_new(gray8, info.clone()).unwrap();
        assert_eq!(
            (
                gm.width(),
                gm.height(),
                gm.channels(),
                gm.metadata.bit_depth
            ),
            (2, 2, 1, 8)
        );

        // Tagged sRGB buffer must be rejected (gain map must be Untagged).
        let srgb = PixelBuf::from_bytes(vec![0; 12], 2, 2, PixelFormat::RGB8_SRGB).unwrap();
        assert_eq!(
            DecodedGainMap::try_new(srgb, info.clone()).unwrap_err(),
            GainMapIngestError::Layout
        );

        // Bad alternate ICC must be rejected.
        let gray8_2 = PixelBuf::from_bytes(vec![128; 4], 2, 2, untagged_gray8).unwrap();
        assert_eq!(
            DecodedGainMap::try_new(gray8_2, info.with_alternate_icc(vec![0u8; 8])).unwrap_err(),
            GainMapIngestError::AlternateProfile
        );
    }
}
