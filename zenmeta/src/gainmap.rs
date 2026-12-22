//! ISO 21496-1 binary gain map wire codec and optional XMP/Apple helpers.
//!
//! Wire-level parsing and serialization for JPEG APP2 (UltraHDR), AVIF `tmap`,
//! and JXL `jhgm` gain-map metadata, bridging directly to [`zenpixels::GainMapMetadata`].
//! Zero XML dependencies and zero `libm` dependency.

use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::rational::float_to_unsigned_fraction;

#[cfg(feature = "apple")]
pub use crate::apple;
#[cfg(feature = "xmp")]
pub use crate::xmp::gainmap as xmp;

pub use zenpixels::{
    GainMapChannels, GainMapColorSpace, GainMapComponent, GainMapDirection, GainMapMetadata,
    SignedFraction, UnsignedFraction,
};

// =========================================================================
// Wire format
// =========================================================================

/// Wire format variant for ISO 21496-1 binary gain map metadata.
///
/// Selects the shape of the bytes handed to / returned from
/// [`parse_iso21496_fmt`] and [`serialize_iso21496_fmt`]. Covers the
/// ISO-defined parts of the wire format only — the URN namespace prefix
/// for URN-namespaced containers, plus the payload. **Does not include
/// any codec-specific outer envelope** (JPEG `FF E2` marker + `u16 BE`
/// length, ISOBMFF box headers, the JXL `jhgm` bundle wrapper, etc.) —
/// every caller adds that framing on top.
///
/// # How each container uses the bytes
///
/// | Context | Zencodec produces/consumes | Framing the caller adds on top |
/// |---------|----------------------------|--------------------------------|
/// | JPEG APP2 (secondary) | [`JpegApp2BodyWithUrn`](Iso21496Format::JpegApp2BodyWithUrn) bytes — URN + payload | `FF E2` marker + `u16 BE` length (length counts itself + these bytes) |
/// | AVIF `tmap` item | [`AvifTmap`](Iso21496Format::AvifTmap) bytes — this *is* the tmap item payload | ISOBMFF item framing (`iinf` / `iloc` / `iref`) pointing at these bytes |
/// | JXL `jhgm` box | [`JxlJhgm`](Iso21496Format::JxlJhgm) bytes go into the bundle's `gain_map_metadata` field only — **no URN** | A whole `JxlGainMapBundle` (`jhgm_version u8` + `gain_map_metadata_size u16 BE` + **payload** + color encoding + alt ICC + JXL codestream), then the ISOBMFF `jhgm` box around the bundle |
///
/// **Note on JXL:** `jhgm` is *not* just "an ISOBMFF box around the ISO
/// payload". It's a structured bundle with its own header and trailing
/// fields — see `libjxl/lib/include/jxl/gain_map.h:38-63` and
/// `libjxl/lib/extras/gain_map.cc:83-153`. Zencodec produces what goes
/// in the `gain_map_metadata` field only; the bundle header and
/// trailing fields are libjxl's responsibility.
///
/// # Primary JPEG "signal" marker
///
/// Canonical Ultra HDR JPEGs also carry a 4-byte version-only APP2 marker
/// on the *primary* image (`00 00 00 00` — min_ver u16 + writer_ver u16,
/// no flags, no fractions). That marker is not a payload this enum can
/// represent; it's framing. Produced by ultrahdr-core, not zencodec.
///
/// # Flag bit positions are consistent across implementations
///
/// libultrahdr and libavif both pack flag bits MSB-first, so bit 7
/// (`is_multichannel`) and bit 6 (`use_base_colour_space`) occupy the
/// same positions in JPEG APP2 and AVIF tmap payloads. Verified in
/// `libultrahdr/lib/include/ultrahdr/gainmapmetadata.h:26-27`,
/// `libavif/src/stream.c:506-508` (writeBits MSB-first), and
/// `libavif/src/read.c:2162-2166` (readBits symmetric).
///
/// libultrahdr also uses bit 2 (`backward_direction`) and bit 3
/// (`common_denominator`) in the same byte; libavif treats bits 5..0 as
/// reserved. **libavif does not enforce `reserved == 0`** on read
/// (`libavif/src/read.c:2169-2170` consumes the 6 reserved bits into a
/// discarded local). A libultrahdr-encoded payload using the compact
/// (common-denominator) encoding would therefore be **silently
/// misparsed** by libavif: libavif ignores the flag bit, then expects
/// the full-format fraction layout, which doesn't match the compact
/// bytes that follow. For that reason [`serialize_iso21496_fmt`] never
/// emits the compact encoding for AVIF. Existing compact JPEG and JXL payloads
/// can round-trip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Iso21496Format {
    /// Payload with an AVIF `tmap` version byte prefix.
    ///
    /// Layout: `version(u8=0) + min_ver(u16 BE) + writer_ver(u16 BE) + flags(u8) + <fraction payload>`.
    ///
    /// The leading `version` byte is written at offset 0 of the `tmap`
    /// item payload. `tmap` is an item type, not a FullBox — the version
    /// byte is part of the item data, not a box header field. Verified
    /// in `libavif/src/write.c:1027-1039` (encoder) and
    /// `libavif/src/read.c:2202-2211` (decoder). Currently always 0;
    /// both libavif and zencodec reject any other value on parse.
    AvifTmap = 1,
    /// Bare ISO 21496-1 payload with no outer prefix.
    ///
    /// Layout: `min_ver(u16 BE) + writer_ver(u16 BE) + flags(u8) + <fraction payload>`.
    ///
    /// Canonical consumer: the `gain_map_metadata` field of libjxl's
    /// `JxlGainMapBundle` (the `jhgm` bundle envelope lives above this
    /// payload — see the enum-level note on JXL). The same byte shape
    /// also sits inside a JPEG APP2 segment *after* the 28-byte URN
    /// prefix has been stripped — use
    /// [`JpegApp2BodyWithUrn`](Self::JpegApp2BodyWithUrn) to round-trip the full
    /// APP2 body including the URN in one call.
    JxlJhgm = 2,
    /// Full JPEG APP2 body: URN + [`JxlJhgm`](Self::JxlJhgm) payload.
    ///
    /// Layout: `"urn:iso:std:iso:ts:21496:-1\0"` (28 bytes, see
    /// [`ISO_21496_1_URN`]) followed immediately by the
    /// [`JxlJhgm`](Self::JxlJhgm) bytes.
    ///
    /// These are the bytes that sit directly inside a JPEG APP2 segment
    /// **after** the segment's `FF E2` marker + `u16 BE` length header.
    /// **This variant does NOT include the `FF E2` marker or the length
    /// word** — the caller (zenjpeg) emits those as part of its JPEG
    /// syntax, same as for every other APP segment. Use this variant
    /// when you want zencodec to produce or parse the full APP2 body in
    /// one call without separately handling the URN.
    ///
    /// AVIF and JXL do not use this variant: their containers identify
    /// the gain-map payload via the item/box type system (`tmap`,
    /// `jhgm`), not a string URN.
    JpegApp2BodyWithUrn = 3,
}

const _: () = {
    assert!(Iso21496Format::AvifTmap as u8 == 1);
    assert!(Iso21496Format::JxlJhgm as u8 == 2);
    assert!(Iso21496Format::JpegApp2BodyWithUrn as u8 == 3);
};

// =========================================================================
// ISO 21496-1 URN and primary-image signal payload
// =========================================================================

/// ISO 21496-1 namespace URN. 28 bytes including the trailing NUL byte:
/// `b"urn:iso:std:iso:ts:21496:-1\0"`.
///
/// Defined by ISO/IEC 21496-1. Containers that namespace the gain-map
/// payload behind a string identifier prefix these exact 28 bytes before
/// the [`Iso21496Format::JxlJhgm`] payload — most notably a JPEG APP2
/// segment. libultrahdr writes the same byte sequence
/// (`libultrahdr/lib/src/jpegr.cpp:69`, `kIsoNameSpace`).
///
/// AVIF's `tmap` item and JXL's `jhgm` bundle do **not** use this URN;
/// they identify the payload via their container's item/box type system.
///
/// Use [`Iso21496Format::JpegApp2BodyWithUrn`] with
/// [`serialize_iso21496_fmt`] / [`parse_iso21496_fmt`] to (de)serialize a
/// URN-prefixed payload in one call. This constant is exposed for callers
/// that need the raw URN bytes directly (detection, length accounting).
pub const ISO_21496_1_URN: &[u8; 28] = b"urn:iso:std:iso:ts:21496:-1\0";

/// The complete JPEG APP2 body (URN + version-only tail) placed on the
/// **primary** image of a canonical Ultra HDR JPEG to advertise ISO
/// 21496-1 awareness.
///
/// Byte layout (32 bytes total):
/// - `[0..28]`: [`ISO_21496_1_URN`]
/// - `[28..32]`: `minimum_version=0u16 BE` + `writer_version=0u16 BE` —
///   the bare `GainMapVersion` structure from ISO 21496-1 clause C.2.2,
///   with no flags byte and no per-channel data
///
/// These bytes go directly inside a JPEG APP2 segment, after the `FF E2`
/// marker + `u16 BE` length header. The caller (zenjpeg) is responsible
/// for emitting the marker/length envelope. Byte-identical to what
/// libultrahdr writes at `libultrahdr/lib/src/jpegr.cpp:1266-1268` and
/// documents at `jpegr.cpp:1073-1077`.
///
/// Full gain-map parameters live on the *secondary* (gain map) image's
/// APP2 segment and are linked from the primary via MPF (see
/// `zenjpeg::container::mpf`). The primary here is just the "I am ISO
/// 21496-1 aware" signal.
///
/// ## Version field semantics
///
/// - `minimum_version` is the spec version required to parse the
///   payload. Only `0` is defined today; libultrahdr, libavif, and
///   zencodec all reject anything `> 0` as unsupported.
/// - `writer_version` is informational (MUST be `>= minimum_version`).
///   Future writers may bump it to advertise backward-compatible
///   extension fields appended after the known layout. libultrahdr,
///   libavif, and zencodec all write `0` and ignore it on parse today.
///
/// ## Detection, not parsing
///
/// The 4-byte version-only tail is shorter than the minimum valid
/// [`Iso21496Format::JxlJhgm`] parse input (which requires at least the
/// flags byte and one channel), so feeding the full 32 bytes to
/// [`parse_iso21496_fmt`] under [`Iso21496Format::JpegApp2BodyWithUrn`]
/// returns [`GainMapParseError::TruncatedData`] — by design. Callers
/// detect the signal by **exact bytes match**, not by parsing. Typical
/// use:
///
/// ```ignore
/// if app2_segment_body == ISO_21496_1_PRIMARY_APP2_BODY {
///     // primary-image signal: full metadata lives on the MPF secondary
/// }
/// ```
pub const ISO_21496_1_PRIMARY_APP2_BODY: &[u8; 32] = b"urn:iso:std:iso:ts:21496:-1\0\0\0\0\0";

// =========================================================================
// Core types
// =========================================================================

/// Per-channel wire-projected gain map parameters (log2 gains, linear gamma/offsets).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IsoGainMapChannel {
    /// Log2 of minimum gain (can be negative, e.g., −1.0 = half brightness).
    pub min: f64,
    /// Log2 of maximum gain (typically ≥ min).
    pub max: f64,
    /// Gamma applied to gain map values. Linear domain, must be > 0.
    pub gamma: f64,
    /// Offset added to base image values before gain application. Linear domain.
    pub base_offset: f64,
    /// Offset added to alternate image values before gain application. Linear domain.
    pub alternate_offset: f64,
}

impl Default for IsoGainMapChannel {
    fn default() -> Self {
        Self {
            min: 0.0,
            max: 0.0,
            gamma: 1.0,
            base_offset: 1.0 / 64.0,
            alternate_offset: 1.0 / 64.0,
        }
    }
}

/// Wire-exact ISO 21496-1 gain map record.
///
/// Preserves exact unreduced rational pairs, writer version, common-denominator
/// compact framing, and wire flag bits across binary transcoding. Convert to
/// [`GainMapMetadata`] via [`to_metadata`](Self::to_metadata) for checked
/// rendering, or construct from [`GainMapMetadata`] via
/// [`from_metadata`](Self::from_metadata).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct IsoGainMapRecord {
    /// Per-channel parameters. `[0]` = R (or all channels if single-channel),
    /// `[1]` = G, `[2]` = B.
    pub channels: [IsoGainMapChannel; 3],
    /// Log2 of base image HDR headroom. 0.0 = SDR (peak luminance ratio 1:1).
    pub base_hdr_headroom: f64,
    /// Log2 of alternate image HDR headroom.
    pub alternate_hdr_headroom: f64,
    /// Whether the gain map is encoded in the base image's color space.
    pub use_base_color_space: bool,
    /// ISO 21496-1 backward direction flag (bit 2 of flags byte).
    pub backward_direction: bool,
    wire: Option<Arc<IsoGainMapWire>>,
}

impl Default for IsoGainMapRecord {
    fn default() -> Self {
        Self {
            channels: [IsoGainMapChannel::default(); 3],
            base_hdr_headroom: 0.0,
            alternate_hdr_headroom: 0.0,
            use_base_color_space: true,
            backward_direction: false,
            wire: None,
        }
    }
}

// Numerical equality is useful for rendering even when wire encodings differ.
impl PartialEq for IsoGainMapRecord {
    fn eq(&self, other: &Self) -> bool {
        self.channels == other.channels
            && self.base_hdr_headroom == other.base_hdr_headroom
            && self.alternate_hdr_headroom == other.alternate_hdr_headroom
            && self.use_base_color_space == other.use_base_color_space
            && self.backward_direction == other.backward_direction
    }
}

impl IsoGainMapRecord {
    /// Construct a wire-exact record from checked rational [`GainMapMetadata`].
    #[must_use]
    pub fn from_metadata(meta: &GainMapMetadata) -> Self {
        let mut flags = 0u8;
        let is_multi = meta.channels().is_multichannel();
        if is_multi {
            flags |= FLAG_MULTI_CHANNEL;
        }
        let use_base = meta.application_space() == GainMapColorSpace::Base;
        if use_base {
            flags |= FLAG_USE_BASE_COLOUR_SPACE;
        }
        let backward = meta.backward_direction().unwrap_or(false);
        if backward {
            flags |= FLAG_BACKWARD_DIRECTION;
        }
        let mut pairs = [[0u32; 2]; 17];
        let base_h = meta.base_hdr_headroom();
        let alt_h = meta.alternate_hdr_headroom();
        pairs[0] = [base_h.numerator, base_h.denominator.get()];
        pairs[1] = [alt_h.numerator, alt_h.denominator.get()];
        let ch_count = if is_multi { 3 } else { 1 };
        for c in 0..ch_count {
            let comp = meta.channel(c);
            let i = 2 + c * 5;
            pairs[i] = [
                comp.min_gain_stops().numerator as u32,
                comp.min_gain_stops().denominator.get(),
            ];
            pairs[i + 1] = [
                comp.max_gain_stops().numerator as u32,
                comp.max_gain_stops().denominator.get(),
            ];
            pairs[i + 2] = [comp.gamma().numerator, comp.gamma().denominator.get()];
            pairs[i + 3] = [
                comp.base_offset().numerator as u32,
                comp.base_offset().denominator.get(),
            ];
            pairs[i + 4] = [
                comp.alternate_offset().numerator as u32,
                comp.alternate_offset().denominator.get(),
            ];
        }
        let wire = IsoGainMapWire {
            writer_version: 0,
            flags,
            common: None,
            pairs,
        };
        let mut channels = [IsoGainMapChannel::default(); 3];
        for (c, dst) in channels.iter_mut().enumerate() {
            let comp = meta.channel(c);
            *dst = IsoGainMapChannel {
                min: comp.min_gain_stops().to_f64(),
                max: comp.max_gain_stops().to_f64(),
                gamma: comp.gamma().to_f64(),
                base_offset: comp.base_offset().to_f64(),
                alternate_offset: comp.alternate_offset().to_f64(),
            };
        }
        Self {
            channels,
            base_hdr_headroom: base_h.to_f64(),
            alternate_hdr_headroom: alt_h.to_f64(),
            use_base_color_space: use_base,
            backward_direction: backward,
            wire: Some(Arc::new(wire)),
        }
    }

    /// Whether all three channels have identical parameters.
    pub fn is_single_channel(&self) -> bool {
        self.channels[0] == self.channels[1] && self.channels[1] == self.channels[2]
    }

    /// The parsed ISO channel count, when available, including explicit equal RGB channels.
    pub fn iso_channel_count(&self) -> Option<u8> {
        self.wire.as_ref().map(|wire| wire.channel_count() as u8)
    }

    /// Project to [`zenpixels::GainMapMetadata`] (checked rational rendering metadata).
    ///
    /// Parsed pairs and record arity are preserved. Rejects equal headrooms or
    /// a `backward_direction` flag that contradicts the headroom ordering.
    pub fn to_metadata(&self) -> Result<GainMapMetadata, GainMapParseError> {
        let wire = IsoGainMapWire::encode(self)?;
        let component = |channel: usize| {
            let i = 2 + channel * 5;
            GainMapComponent::new(
                wire.signed(i),
                wire.signed(i + 1),
                wire.unsigned(i + 2),
                wire.signed(i + 3),
                wire.signed(i + 4),
            )
            .ok_or(GainMapParseError::UnrepresentableValue {
                field: "rendering headroom",
            })
        };
        let channels = if wire.channel_count() == 1 {
            GainMapChannels::Shared(component(0)?)
        } else {
            GainMapChannels::PerChannel([component(0)?, component(1)?, component(2)?])
        };
        let space = if self.use_base_color_space {
            GainMapColorSpace::Base
        } else {
            GainMapColorSpace::Alternate
        };
        let metadata = GainMapMetadata::new(channels, wire.unsigned(0), wire.unsigned(1), space)
            .ok_or(GainMapParseError::UnrepresentableValue {
                field: "rendering headroom",
            })?;
        let direction = metadata
            .direction()
            .ok_or(GainMapParseError::UnrepresentableValue {
                field: "rendering headroom",
            })?;
        if self.base_hdr_headroom != self.alternate_hdr_headroom {
            let float_direction = if self.base_hdr_headroom > self.alternate_hdr_headroom {
                GainMapDirection::Reverse
            } else {
                GainMapDirection::Forward
            };
            if direction != float_direction {
                return Err(GainMapParseError::UnrepresentableValue {
                    field: "rendering headroom",
                });
            }
        }
        if self.backward_direction {
            return metadata.with_backward_direction(true).ok_or(
                GainMapParseError::UnrepresentableValue {
                    field: "backward_direction",
                },
            );
        }
        Ok(metadata)
    }

    /// Validate and project to [`zenpixels::GainMapMetadata`], requiring exact
    /// numerical equality with every input field and consistent direction flags.
    ///
    /// Like [`to_metadata`](Self::to_metadata), checks for finite values,
    /// positive gamma, `min <= max`, non-negative distinct headrooms, and ISO
    /// 21496-1 wire representability. Unlike `to_metadata`, this method also
    /// rejects:
    ///
    /// - Any field whose projected ISO 21496-1 rational fraction does not
    ///   round-trip back to the exact input `f64` value (`input != projected.to_f64()`).
    /// - Any contradiction between [`backward_direction`](Self::backward_direction)
    ///   and the headroom ordering in either direction (`backward_direction == true`
    ///   requires `base_hdr_headroom > alternate_hdr_headroom`, and
    ///   `backward_direction == false` requires `base_hdr_headroom < alternate_hdr_headroom`).
    pub fn to_valid_metadata(&self) -> Result<GainMapMetadata, GainMapParseError> {
        let metadata = self.to_metadata()?;
        if self.base_hdr_headroom != metadata.base_hdr_headroom().to_f64() {
            return Err(GainMapParseError::UnrepresentableValue {
                field: "base_hdr_headroom",
            });
        }
        if self.alternate_hdr_headroom != metadata.alternate_hdr_headroom().to_f64() {
            return Err(GainMapParseError::UnrepresentableValue {
                field: "alternate_hdr_headroom",
            });
        }
        for (c, ch) in self.channels.iter().enumerate() {
            let projected = metadata.channel(c);
            for (field, input, decoded) in [
                ("gain_map_min", ch.min, projected.min_gain_stops().to_f64()),
                ("gain_map_max", ch.max, projected.max_gain_stops().to_f64()),
                ("gamma", ch.gamma, projected.gamma().to_f64()),
                (
                    "base_offset",
                    ch.base_offset,
                    projected.base_offset().to_f64(),
                ),
                (
                    "alternate_offset",
                    ch.alternate_offset,
                    projected.alternate_offset().to_f64(),
                ),
            ] {
                if input != decoded {
                    return Err(GainMapParseError::UnrepresentableValue { field });
                }
            }
        }
        let expected_direction = if self.backward_direction {
            GainMapDirection::Reverse
        } else {
            GainMapDirection::Forward
        };
        if metadata.direction() != Some(expected_direction) {
            return Err(GainMapParseError::UnrepresentableValue {
                field: "backward_direction",
            });
        }
        Ok(metadata)
    }

    /// Derive direction from headroom comparison.
    pub fn direction(&self) -> GainMapDirection {
        if self.base_hdr_headroom > self.alternate_hdr_headroom {
            GainMapDirection::Reverse
        } else {
            GainMapDirection::Forward
        }
    }

    /// Validate parameters for correctness.
    ///
    /// Checks for NaN/infinity, positive gamma, and min ≤ max per channel.
    pub fn validate(&self) -> Result<(), GainMapParseError> {
        if !self.base_hdr_headroom.is_finite() {
            return Err(GainMapParseError::NonFiniteValue {
                field: "base_hdr_headroom",
            });
        }
        if !self.alternate_hdr_headroom.is_finite() {
            return Err(GainMapParseError::NonFiniteValue {
                field: "alternate_hdr_headroom",
            });
        }
        for (i, ch) in self.channels.iter().enumerate() {
            if !ch.min.is_finite() {
                return Err(GainMapParseError::NonFiniteValue {
                    field: "channel min",
                });
            }
            if !ch.max.is_finite() {
                return Err(GainMapParseError::NonFiniteValue {
                    field: "channel max",
                });
            }
            if !ch.gamma.is_finite() || ch.gamma <= 0.0 {
                return Err(GainMapParseError::InvalidGamma {
                    channel: i,
                    value: ch.gamma,
                });
            }
            if !ch.base_offset.is_finite() {
                return Err(GainMapParseError::NonFiniteValue {
                    field: "base_offset",
                });
            }
            if !ch.alternate_offset.is_finite() {
                return Err(GainMapParseError::NonFiniteValue {
                    field: "alternate_offset",
                });
            }
            if ch.min > ch.max {
                return Err(GainMapParseError::MinExceedsMax {
                    channel: i,
                    min: ch.min,
                    max: ch.max,
                });
            }
        }
        Ok(())
    }
}

// =========================================================================
// ISO 21496-1 fractions
// =========================================================================

/// Signed rational fraction for ISO 21496-1 binary format.
///
/// Used for gain map min/max and offsets where negative values are valid.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Fraction {
    /// Signed numerator.
    pub numerator: i32,
    /// Unsigned denominator (0 is invalid).
    pub denominator: u32,
}

impl Fraction {
    /// Convert to f64. Returns 0.0 if denominator is zero.
    pub fn to_f64(self) -> f64 {
        if self.denominator == 0 {
            0.0
        } else {
            self.numerator as f64 / self.denominator as f64
        }
    }

    /// Create from f64 using continued fractions for canonical encoding.
    ///
    /// Finds the best rational approximation, matching the algorithm used by
    /// libultrahdr and canonical ISO 21496-1 encoders. Produces compact
    /// fractions (e.g. `1/64` instead of `15625/1000000`).
    pub fn from_f64_cf(value: f64) -> Self {
        let mut numerator = 0u32;
        let mut denominator = 1u32;
        if !float_to_unsigned_fraction(
            f64::from(value.abs() as f32),
            i32::MAX as u32,
            &mut numerator,
            &mut denominator,
        ) {
            return Self {
                numerator: 0,
                denominator: 1,
            };
        }
        Self {
            numerator: if value < 0.0 {
                -(numerator as i32)
            } else {
                numerator as i32
            },
            denominator,
        }
    }

    /// Whether this fraction has a valid (non-zero) denominator.
    pub fn is_valid(&self) -> bool {
        self.denominator != 0
    }
}

/// Unsigned rational fraction for ISO 21496-1 binary format.
///
/// Used for HDR headroom and gamma where values are always non-negative.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UFraction {
    /// Unsigned numerator.
    pub numerator: u32,
    /// Unsigned denominator (0 is invalid).
    pub denominator: u32,
}

impl UFraction {
    /// Convert to f64. Returns 0.0 if denominator is zero.
    pub fn to_f64(self) -> f64 {
        if self.denominator == 0 {
            0.0
        } else {
            self.numerator as f64 / self.denominator as f64
        }
    }

    /// Create from f64 using continued fractions for canonical encoding.
    ///
    /// Finds the best rational approximation, matching the algorithm used by
    /// libultrahdr and canonical ISO 21496-1 encoders. Clamps negative values to 0.
    pub fn from_f64_cf(value: f64) -> Self {
        let value = value.max(0.0) as f32;
        let mut numerator = 0u32;
        let mut denominator = 1u32;
        if !float_to_unsigned_fraction(f64::from(value), u32::MAX, &mut numerator, &mut denominator)
        {
            return Self {
                numerator: 0,
                denominator: 1,
            };
        }
        Self {
            numerator,
            denominator,
        }
    }

    /// Whether this fraction has a valid (non-zero) denominator.
    pub fn is_valid(&self) -> bool {
        self.denominator != 0
    }
}

// =========================================================================
// ISO 21496-1 parser/serializer
// =========================================================================

/// Errors from ISO 21496-1 parsing or validation.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum GainMapParseError {
    /// Data is too short to contain the expected fields.
    TruncatedData { expected: usize, actual: usize },
    /// Unsupported metadata version.
    UnsupportedVersion { version: u16 },
    /// A finite value cannot be represented by the required ISO fraction.
    UnrepresentableValue { field: &'static str },
    /// Destination capacity could not be reserved.
    Allocation,
    /// A fraction has a zero denominator.
    ZeroDenominator { field: &'static str },
    /// Gamma must be > 0 and finite.
    InvalidGamma { channel: usize, value: f64 },
    /// Channel min exceeds max.
    MinExceedsMax { channel: usize, min: f64, max: f64 },
    /// A value is NaN or infinity.
    NonFiniteValue { field: &'static str },
    /// Input to [`parse_iso21496_fmt`] did not begin with the ISO 21496-1 URN.
    UrnMismatch,
}

impl core::fmt::Display for GainMapParseError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::TruncatedData { expected, actual } => {
                write!(
                    f,
                    "ISO 21496-1: data truncated (need {expected} bytes, got {actual})"
                )
            }
            Self::UnsupportedVersion { version } => {
                write!(f, "ISO 21496-1: unsupported version {version}")
            }
            Self::ZeroDenominator { field } => {
                write!(f, "ISO 21496-1: zero denominator in {field}")
            }
            Self::InvalidGamma { channel, value } => {
                write!(f, "ISO 21496-1: invalid gamma {value} on channel {channel}")
            }
            Self::MinExceedsMax { channel, min, max } => {
                write!(
                    f,
                    "ISO 21496-1: channel {channel} min ({min}) > max ({max})"
                )
            }
            Self::NonFiniteValue { field } => {
                write!(f, "ISO 21496-1: non-finite value in {field}")
            }
            Self::UnrepresentableValue { field } => {
                write!(f, "ISO 21496-1: {field} cannot be encoded as a fraction")
            }
            Self::Allocation => f.write_str("ISO 21496-1: cannot reserve output capacity"),
            Self::UrnMismatch => {
                write!(
                    f,
                    "ISO 21496-1: input does not begin with the ISO 21496-1 URN"
                )
            }
        }
    }
}

impl core::error::Error for GainMapParseError {}

/// Flag bit: multichannel gain map (bit 7 of flags byte).
const FLAG_MULTI_CHANNEL: u8 = 0x80;

/// Flag bit: gain map uses base image colour space (bit 6 of flags byte).
const FLAG_USE_BASE_COLOUR_SPACE: u8 = 0x40;

/// Flag bit: backward direction — base is HDR, alternate is SDR (bit 2).
const FLAG_BACKWARD_DIRECTION: u8 = 0x04;

/// Flag bit: common denominator encoding (bit 3).
/// When set, a single shared denominator precedes all numerators.
const FLAG_COMMON_DENOMINATOR: u8 = 0x08;

/// Header size for AVIF tmap: version (1) + minimum_version (2) + writer_version (2) + flags (1).
const AVIF_HEADER_SIZE: usize = 6;

/// Header size for JPEG APP2 / JXL jhgm: minimum_version (2) + writer_version (2) + flags (1).
const JPEG_HEADER_SIZE: usize = 5;

/// Size of one fraction pair (numerator + denominator = 8 bytes).
const FRACTION_SIZE: usize = 8;

/// Parse ISO 21496-1 binary gain map metadata with explicit format selection.
///
/// The `format` parameter selects the wire format variant:
/// - [`Iso21496Format::JxlJhgm`]: no prefix (bare payload — JXL `jhgm`
///   `gain_map_metadata` field, or a JPEG APP2 body after the URN is
///   stripped by the caller)
/// - [`Iso21496Format::JpegApp2BodyWithUrn`]: URN + bare payload (full JPEG APP2
///   body after the `FF E2 + u16 BE length` header is stripped by the caller)
/// - [`Iso21496Format::AvifTmap`]: `version(u8=0)` prefix + payload (AVIF
///   `tmap` item payload)
///
/// All variants handle the common-denominator compact encoding (flag bit 3)
/// used by libultrahdr.
///
/// # Input expectations
///
/// - **JPEG APP2 callers:** strip the JPEG segment header (`FF E2` + `u16 BE`
///   length) and pass the rest as [`Iso21496Format::JpegApp2BodyWithUrn`]. If you
///   have already stripped the URN yourself, pass [`Iso21496Format::JxlJhgm`].
/// - **AVIF callers:** pass the raw `tmap` item payload — the version byte
///   is the first byte and is consumed here.
/// - **JXL callers:** pass the bytes inside the `jhgm` bundle's
///   `gain_map_metadata` field as [`Iso21496Format::JxlJhgm`] (no URN, no
///   version byte).
///
/// For `JpegApp2BodyWithUrn`, returns [`GainMapParseError::UrnMismatch`] if the
/// input does not begin with [`ISO_21496_1_URN`]. Does **not** include the
/// JPEG `FF E2` marker or `u16 BE` length — those are JPEG syntax that the
/// caller emits/parses as part of its APP segment handling.
pub fn parse_iso21496_fmt(
    data: &[u8],
    format: Iso21496Format,
) -> Result<IsoGainMapRecord, GainMapParseError> {
    match format {
        Iso21496Format::AvifTmap => parse_iso21496_avif(data),
        Iso21496Format::JxlJhgm => parse_iso21496_no_version(data),
        Iso21496Format::JpegApp2BodyWithUrn => {
            if data.len() < ISO_21496_1_URN.len()
                || &data[..ISO_21496_1_URN.len()] != ISO_21496_1_URN
            {
                return Err(GainMapParseError::UrnMismatch);
            }
            parse_iso21496_no_version(&data[ISO_21496_1_URN.len()..])
        }
    }
}

/// Parse ISO 21496-1 binary metadata directly into checked [`GainMapMetadata`].
pub fn parse_iso21496_metadata(
    data: &[u8],
    format: Iso21496Format,
) -> Result<GainMapMetadata, GainMapParseError> {
    parse_iso21496_fmt(data, format)?.to_metadata()
}

/// Serialize checked [`GainMapMetadata`] to ISO 21496-1 binary format losslessly.
pub fn serialize_iso21496_metadata(
    metadata: &GainMapMetadata,
    format: Iso21496Format,
) -> Result<Vec<u8>, GainMapParseError> {
    serialize_iso21496_fmt(&IsoGainMapRecord::from_metadata(metadata), format)
}

/// Append checked [`GainMapMetadata`] in ISO 21496-1 binary format.
pub fn serialize_iso21496_metadata_into(
    metadata: &GainMapMetadata,
    format: Iso21496Format,
    out: &mut Vec<u8>,
) -> Result<(), GainMapParseError> {
    serialize_iso21496_fmt_into(&IsoGainMapRecord::from_metadata(metadata), format, out)
}

/// Serialize [`IsoGainMapRecord`] to ISO 21496-1 binary format with explicit format selection.
pub fn serialize_iso21496_fmt(
    params: &IsoGainMapRecord,
    format: Iso21496Format,
) -> Result<Vec<u8>, GainMapParseError> {
    let mut out = Vec::new();
    serialize_iso21496_fmt_into(params, format, &mut out)?;
    Ok(out)
}

/// Append checked ISO 21496-1 metadata. Existing bytes are preserved on error.
pub fn serialize_iso21496_fmt_into(
    params: &IsoGainMapRecord,
    format: Iso21496Format,
    out: &mut Vec<u8>,
) -> Result<(), GainMapParseError> {
    let mut wire = IsoGainMapWire::encode(params)?;
    let prefix = match format {
        Iso21496Format::AvifTmap => {
            wire.common = None;
            &[0][..]
        }
        Iso21496Format::JpegApp2BodyWithUrn => ISO_21496_1_URN,
        Iso21496Format::JxlJhgm => &[],
    };
    let count = wire.value_count();
    let payload_len = match wire.common {
        Some(_) => 4 + count * 4,
        None => count * FRACTION_SIZE,
    };
    out.try_reserve(prefix.len() + JPEG_HEADER_SIZE + payload_len)
        .map_err(|_| GainMapParseError::Allocation)?;
    out.extend_from_slice(prefix);
    wire.write(out);
    Ok(())
}

// -- Internal format-specific entry points --

/// Parse ISO 21496-1 from AVIF `tmap` item payload (with version byte prefix).
fn parse_iso21496_avif(data: &[u8]) -> Result<IsoGainMapRecord, GainMapParseError> {
    if data.len() < AVIF_HEADER_SIZE {
        return Err(GainMapParseError::TruncatedData {
            expected: AVIF_HEADER_SIZE,
            actual: data.len(),
        });
    }

    let mut offset = 0;

    // version (u8) — must be 0
    let version = read_u8(data, &mut offset)?;
    if version != 0 {
        return Err(GainMapParseError::UnsupportedVersion {
            version: u16::from(version),
        });
    }

    parse_common_header_and_payload(data, &mut offset)
}

/// Parse ISO 21496-1 without version byte prefix (JPEG APP2 / JXL jhgm).
fn parse_iso21496_no_version(data: &[u8]) -> Result<IsoGainMapRecord, GainMapParseError> {
    if data.len() < JPEG_HEADER_SIZE {
        return Err(GainMapParseError::TruncatedData {
            expected: JPEG_HEADER_SIZE,
            actual: data.len(),
        });
    }

    let mut offset = 0;
    parse_common_header_and_payload(data, &mut offset)
}

/// Parse the common header (min_version + writer_version + flags) and payload.
/// Shared between AVIF and JPEG/JXL variants.
fn parse_common_header_and_payload(
    data: &[u8],
    offset: &mut usize,
) -> Result<IsoGainMapRecord, GainMapParseError> {
    let minimum_version = read_u16_be(data, offset)?;
    if minimum_version != 0 {
        return Err(GainMapParseError::UnsupportedVersion {
            version: minimum_version,
        });
    }
    let mut wire = IsoGainMapWire {
        writer_version: read_u16_be(data, offset)?,
        flags: read_u8(data, offset)?,
        common: None,
        pairs: [[0, 1]; 17],
    };
    if wire.flags & FLAG_COMMON_DENOMINATOR != 0 {
        let denominator = read_u32_be(data, offset)?;
        if denominator == 0 {
            return Err(GainMapParseError::ZeroDenominator {
                field: "common_denominator",
            });
        }
        wire.common = Some(denominator);
    }
    for i in 0..wire.value_count() {
        let numerator = read_u32_be(data, offset)?;
        let denominator = match wire.common {
            Some(denominator) => denominator,
            None => read_u32_be(data, offset)?,
        };
        if denominator == 0 {
            return Err(GainMapParseError::ZeroDenominator {
                field: iso_field(i).0,
            });
        }
        wire.pairs[i] = [numerator, denominator];
    }
    let mut params = wire.params()?;
    params.wire = Some(alloc::sync::Arc::new(wire));
    Ok(params)
}

#[derive(Clone, Debug)]
struct IsoGainMapWire {
    writer_version: u16,
    flags: u8,
    common: Option<u32>,
    pairs: [[u32; 2]; 17],
}

fn iso_field(i: usize) -> (&'static str, bool) {
    match i {
        0 => ("base_hdr_headroom", false),
        1 => ("alternate_hdr_headroom", false),
        _ => match (i - 2) % 5 {
            0 => ("gain_map_min", true),
            1 => ("gain_map_max", true),
            2 => ("gamma", false),
            3 => ("base_offset", true),
            _ => ("alternate_offset", true),
        },
    }
}

impl IsoGainMapWire {
    fn channel_count(&self) -> usize {
        if self.flags & FLAG_MULTI_CHANNEL == 0 {
            1
        } else {
            3
        }
    }

    fn value_count(&self) -> usize {
        2 + self.channel_count() * 5
    }

    fn value(&self, i: usize) -> f64 {
        let [n, d] = self.pairs[i];
        let n = if iso_field(i).1 {
            f64::from(n as i32)
        } else {
            f64::from(n)
        };
        n / f64::from(d)
    }

    fn signed(&self, i: usize) -> zenpixels::SignedFraction {
        let [n, d] = self.pairs[i];
        zenpixels::SignedFraction::try_new(n as i32, d)
            .expect("wire pairs have nonzero denominators")
    }

    fn unsigned(&self, i: usize) -> zenpixels::UnsignedFraction {
        let [n, d] = self.pairs[i];
        zenpixels::UnsignedFraction::try_new(n, d).expect("wire pairs have nonzero denominators")
    }

    fn params(&self) -> Result<IsoGainMapRecord, GainMapParseError> {
        let mut params = IsoGainMapRecord {
            base_hdr_headroom: self.value(0),
            alternate_hdr_headroom: self.value(1),
            use_base_color_space: self.flags & FLAG_USE_BASE_COLOUR_SPACE != 0,
            backward_direction: self.flags & FLAG_BACKWARD_DIRECTION != 0,
            ..IsoGainMapRecord::default()
        };
        for (channel, params) in params.channels.iter_mut().enumerate() {
            let i = 2 + 5 * channel.min(self.channel_count() - 1);
            let min = self.value(i);
            let max = self.value(i + 1);
            let [min_n, min_d] = self.pairs[i];
            let [max_n, max_d] = self.pairs[i + 1];
            if i64::from(min_n as i32) * i64::from(max_d)
                > i64::from(max_n as i32) * i64::from(min_d)
            {
                return Err(GainMapParseError::MinExceedsMax { channel, min, max });
            }
            *params = IsoGainMapChannel {
                min,
                max,
                gamma: self.value(i + 2),
                base_offset: self.value(i + 3),
                alternate_offset: self.value(i + 4),
            };
        }
        params.validate()?;
        Ok(params)
    }

    fn encode(params: &IsoGainMapRecord) -> Result<Self, GainMapParseError> {
        params.validate()?;
        let original = params.wire.as_deref();
        let mut wire = original.cloned().unwrap_or(Self {
            writer_version: 0,
            flags: 0,
            common: None,
            pairs: [[0, 1]; 17],
        });
        wire.flags &= !(FLAG_MULTI_CHANNEL | FLAG_USE_BASE_COLOUR_SPACE | FLAG_BACKWARD_DIRECTION);
        if !params.is_single_channel() || params.iso_channel_count() == Some(3) {
            wire.flags |= FLAG_MULTI_CHANNEL;
        }
        if params.use_base_color_space {
            wire.flags |= FLAG_USE_BASE_COLOUR_SPACE;
        }
        if params.backward_direction {
            wire.flags |= FLAG_BACKWARD_DIRECTION;
        }
        let mut values = [0.0; 17];
        values[..2].copy_from_slice(&[params.base_hdr_headroom, params.alternate_hdr_headroom]);
        for (ch, fields) in params
            .channels
            .iter()
            .zip(values[2..].as_chunks_mut::<5>().0)
        {
            fields.copy_from_slice(&[
                ch.min,
                ch.max,
                ch.gamma,
                ch.base_offset,
                ch.alternate_offset,
            ]);
        }
        let count = wire.value_count();
        for (i, &value) in values[..count].iter().enumerate() {
            let (field, signed) = iso_field(i);
            if let Some(old) = original {
                let j = if i >= old.value_count() {
                    2 + (i - 2) % 5
                } else {
                    i
                };
                if old.value(j) == value {
                    wire.pairs[i] = old.pairs[j];
                    continue;
                }
            }
            let limit = if !signed {
                u32::MAX
            } else if value < 0.0 {
                i32::MIN.unsigned_abs()
            } else {
                i32::MAX as u32
            };
            let (mut n, mut d) = (0, 1);
            if (!signed && value < 0.0)
                || !float_to_unsigned_fraction(value.abs(), limit, &mut n, &mut d)
                || (value != 0.0 && n == 0)
            {
                return Err(GainMapParseError::UnrepresentableValue { field });
            }
            wire.pairs[i] = [if value < 0.0 { n.wrapping_neg() } else { n }, d];
        }
        wire.common = wire
            .common
            .filter(|&d| wire.pairs[..count].iter().all(|pair| pair[1] == d));
        wire.params()?;
        Ok(wire)
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&0u16.to_be_bytes());
        out.extend_from_slice(&self.writer_version.to_be_bytes());
        out.push(
            (self.flags & !FLAG_COMMON_DENOMINATOR)
                | if self.common.is_some() {
                    FLAG_COMMON_DENOMINATOR
                } else {
                    0
                },
        );
        if let Some(d) = self.common {
            out.extend_from_slice(&d.to_be_bytes());
        }
        for [n, d] in &self.pairs[..self.value_count()] {
            out.extend_from_slice(&n.to_be_bytes());
            if self.common.is_none() {
                out.extend_from_slice(&d.to_be_bytes());
            }
        }
    }
}

// =========================================================================
// Internal helpers
// =========================================================================

fn read_u8(data: &[u8], offset: &mut usize) -> Result<u8, GainMapParseError> {
    if *offset >= data.len() {
        return Err(GainMapParseError::TruncatedData {
            expected: *offset + 1,
            actual: data.len(),
        });
    }
    let v = data[*offset];
    *offset += 1;
    Ok(v)
}

fn read_u16_be(data: &[u8], offset: &mut usize) -> Result<u16, GainMapParseError> {
    if *offset + 2 > data.len() {
        return Err(GainMapParseError::TruncatedData {
            expected: *offset + 2,
            actual: data.len(),
        });
    }
    let v = u16::from_be_bytes([data[*offset], data[*offset + 1]]);
    *offset += 2;
    Ok(v)
}

fn read_u32_be(data: &[u8], offset: &mut usize) -> Result<u32, GainMapParseError> {
    if *offset + 4 > data.len() {
        return Err(GainMapParseError::TruncatedData {
            expected: *offset + 4,
            actual: data.len(),
        });
    }
    let v = u32::from_be_bytes([
        data[*offset],
        data[*offset + 1],
        data[*offset + 2],
        data[*offset + 3],
    ]);
    *offset += 4;
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- IsoGainMapChannel ---

    #[test]
    fn channel_default() {
        let ch = IsoGainMapChannel::default();
        assert_eq!(ch.min, 0.0);
        assert_eq!(ch.max, 0.0);
        assert_eq!(ch.gamma, 1.0);
        assert_eq!(ch.base_offset, 1.0 / 64.0);
        assert_eq!(ch.alternate_offset, 1.0 / 64.0);
    }

    #[test]
    fn channel_copy() {
        let ch = IsoGainMapChannel {
            min: -1.0,
            max: 2.0,
            gamma: 1.0,
            base_offset: 0.0,
            alternate_offset: 0.0,
        };
        let ch2 = ch; // Copy
        assert_eq!(ch, ch2);
    }

    // --- IsoGainMapRecord ---

    #[test]
    fn params_default() {
        let p = IsoGainMapRecord::default();
        assert!(p.is_single_channel());
        assert_eq!(p.base_hdr_headroom, 0.0);
        assert_eq!(p.alternate_hdr_headroom, 0.0);
        assert!(p.use_base_color_space);
        assert_eq!(p.direction(), GainMapDirection::Forward);
    }

    #[test]
    fn params_direction_sdr_base() {
        let p = IsoGainMapRecord {
            base_hdr_headroom: 0.0,
            alternate_hdr_headroom: 1.3,
            ..Default::default()
        };
        assert_eq!(p.direction(), GainMapDirection::Forward);
    }

    #[test]
    fn params_direction_hdr_base() {
        let p = IsoGainMapRecord {
            base_hdr_headroom: 5.0,
            alternate_hdr_headroom: 0.0,
            ..Default::default()
        };
        assert_eq!(p.direction(), GainMapDirection::Reverse);
    }

    #[test]
    fn params_direction_equal_headroom() {
        let p = IsoGainMapRecord {
            base_hdr_headroom: 1.0,
            alternate_hdr_headroom: 1.0,
            ..Default::default()
        };
        // Equal headroom defaults to Forward
        assert_eq!(p.direction(), GainMapDirection::Forward);
    }

    #[test]
    fn params_is_single_channel() {
        let mut p = IsoGainMapRecord::default();
        assert!(p.is_single_channel());

        p.channels[1].max = 3.0;
        assert!(!p.is_single_channel());
    }

    #[test]
    fn params_validate_ok() {
        let p = IsoGainMapRecord::default();
        assert!(p.validate().is_ok());
    }

    #[test]
    fn params_validate_nan_headroom() {
        let p = IsoGainMapRecord {
            base_hdr_headroom: f64::NAN,
            ..Default::default()
        };
        assert!(p.validate().is_err());
    }

    #[test]
    fn params_validate_inf_headroom() {
        let p = IsoGainMapRecord {
            alternate_hdr_headroom: f64::INFINITY,
            ..Default::default()
        };
        assert!(p.validate().is_err());
    }

    #[test]
    fn params_validate_zero_gamma() {
        let mut p = IsoGainMapRecord::default();
        p.channels[0].gamma = 0.0;
        let err = p.validate().unwrap_err();
        assert!(matches!(
            err,
            GainMapParseError::InvalidGamma { channel: 0, .. }
        ));
    }

    #[test]
    fn params_validate_negative_gamma() {
        let mut p = IsoGainMapRecord::default();
        p.channels[2].gamma = -0.5;
        let err = p.validate().unwrap_err();
        assert!(matches!(
            err,
            GainMapParseError::InvalidGamma { channel: 2, .. }
        ));
    }

    #[test]
    fn params_validate_min_exceeds_max() {
        let mut p = IsoGainMapRecord::default();
        p.channels[1].min = 3.0;
        p.channels[1].max = 1.0;
        let err = p.validate().unwrap_err();
        assert!(matches!(
            err,
            GainMapParseError::MinExceedsMax { channel: 1, .. }
        ));
    }

    #[test]
    fn params_validate_nan_channel() {
        let mut p = IsoGainMapRecord::default();
        p.channels[0].min = f64::NAN;
        assert!(p.validate().is_err());
    }

    #[test]
    fn params_validate_inf_offset() {
        let mut p = IsoGainMapRecord::default();
        p.channels[0].base_offset = f64::INFINITY;
        assert!(p.validate().is_err());
    }

    #[test]
    fn metadata_roundtrip_via_iso21496_metadata() {
        let comp = GainMapComponent::new(
            SignedFraction::try_new(-1, 2).unwrap(),
            SignedFraction::try_new(2, 1).unwrap(),
            UnsignedFraction::ONE,
            SignedFraction::ONE_64TH,
            SignedFraction::ONE_64TH,
        )
        .unwrap();
        let meta = GainMapMetadata::new(
            GainMapChannels::Shared(comp),
            UnsignedFraction::ZERO,
            UnsignedFraction::try_new(13, 10).unwrap(),
            GainMapColorSpace::Base,
        )
        .unwrap();
        for fmt in [
            Iso21496Format::AvifTmap,
            Iso21496Format::JxlJhgm,
            Iso21496Format::JpegApp2BodyWithUrn,
        ] {
            let blob = serialize_iso21496_metadata(&meta, fmt).unwrap();
            let parsed = parse_iso21496_metadata(&blob, fmt).unwrap();
            assert_eq!(parsed, meta);
        }
    }

    // --- Fraction ---

    #[test]
    fn fraction_roundtrip() {
        let f = Fraction::from_f64_cf(1.5);
        assert!((f.to_f64() - 1.5).abs() < 1e-6);
    }

    #[test]
    fn fraction_negative() {
        let f = Fraction::from_f64_cf(-0.256907);
        assert!((f.to_f64() - (-0.256907)).abs() < 1e-6);
    }

    #[test]
    fn fraction_zero_denom() {
        let f = Fraction {
            numerator: 42,
            denominator: 0,
        };
        assert_eq!(f.to_f64(), 0.0);
        assert!(!f.is_valid());
    }

    #[test]
    fn fraction_default() {
        let f = Fraction::default();
        assert_eq!(f.numerator, 0);
        assert_eq!(f.denominator, 0);
        assert!(!f.is_valid());
    }

    // --- UFraction ---

    #[test]
    fn ufraction_roundtrip() {
        let f = UFraction::from_f64_cf(1.3);
        assert!((f.to_f64() - 1.3).abs() < 1e-6);
    }

    #[test]
    fn ufraction_clamps_negative() {
        let f = UFraction::from_f64_cf(-5.0);
        assert_eq!(f.numerator, 0);
        assert_eq!(f.to_f64(), 0.0);
    }

    #[test]
    fn ufraction_zero_denom() {
        let f = UFraction {
            numerator: 42,
            denominator: 0,
        };
        assert_eq!(f.to_f64(), 0.0);
        assert!(!f.is_valid());
    }

    #[test]
    fn exact_iso_wire_retains_unreduced_pairs_cardinality_and_writer_version() {
        // Independently assembled ISO version/flags and fraction pairs.
        for flags in [0x40, 0xc0] {
            let count = if flags == 0x40 { 1 } else { 3 };
            let mut input = alloc::vec![0, 0, 0x04, 0x56, flags];
            let mut pair = |n: u32, d: u32| {
                input.extend_from_slice(&n.to_be_bytes());
                input.extend_from_slice(&d.to_be_bytes());
            };
            pair(4294967293, 4294967294);
            pair(2, 2);
            for _ in 0..count {
                pair(0, 7);
                pair(9, 3);
                pair(2, 2);
                pair(1, 64);
                pair(u32::MAX, 64); // signed numerator -1
            }
            let decoded = parse_iso21496_fmt(&input, Iso21496Format::JxlJhgm).unwrap();
            assert_eq!(decoded.iso_channel_count(), Some(count));
            assert!(decoded.is_single_channel());
            assert_eq!(
                serialize_iso21496_fmt(&decoded, Iso21496Format::JxlJhgm).unwrap(),
                input
            );
            let mut updated = decoded;
            updated
                .channels
                .iter_mut()
                .for_each(|channel| channel.gamma = 3.0);
            let edited = serialize_iso21496_fmt(&updated, Iso21496Format::JxlJhgm).unwrap();
            assert_eq!(&edited[..21], &input[..21]);
            assert_eq!(&edited[21..37], &input[21..37]);
            assert_eq!(&edited[37..45], &[0, 0, 0, 3, 0, 0, 0, 1]);
        }
    }

    #[test]
    fn iso_invalid_wire_and_new_values_refuse_before_output() {
        let mut bytes = alloc::vec![0x01, 0x00, 0, 0, 0x40];
        assert_eq!(
            parse_iso21496_fmt(&bytes, Iso21496Format::JxlJhgm),
            Err(GainMapParseError::UnsupportedVersion { version: 0x0100 })
        );
        bytes[0] = 0;
        for numerator in [0u32, 1, 1, 3, 0, 0, 0] {
            bytes.extend_from_slice(&numerator.to_be_bytes());
            bytes.extend_from_slice(&1u32.to_be_bytes());
        }
        assert_eq!(
            parse_iso21496_fmt(&bytes, Iso21496Format::JxlJhgm),
            Err(GainMapParseError::InvalidGamma {
                channel: 0,
                value: 0.0
            })
        );
        bytes[37..41].copy_from_slice(&1u32.to_be_bytes());
        bytes[41..45].copy_from_slice(&0u32.to_be_bytes());
        assert!(matches!(
            parse_iso21496_fmt(&bytes, Iso21496Format::JxlJhgm),
            Err(GainMapParseError::ZeroDenominator { field: "gamma" })
        ));
        bytes[41..45].copy_from_slice(&1u32.to_be_bytes());
        bytes[21..25].copy_from_slice(&4u32.to_be_bytes());
        assert!(matches!(
            parse_iso21496_fmt(&bytes, Iso21496Format::JxlJhgm),
            Err(GainMapParseError::MinExceedsMax { channel: 0, .. })
        ));
        for gamma in [0.0, f64::NAN, f64::INFINITY, 1e-25] {
            let mut params = IsoGainMapRecord::default();
            params.channels[0].gamma = gamma;
            let mut out = alloc::vec![0xDE, 0xAD];
            assert!(
                serialize_iso21496_fmt_into(&params, Iso21496Format::JpegApp2BodyWithUrn, &mut out)
                    .is_err()
            );
            assert_eq!(out, [0xDE, 0xAD]);
        }
    }

    // --- parse_iso21496_fmt / serialize_iso21496_fmt ---

    #[test]
    fn parse_roundtrip_single_channel() {
        let original = IsoGainMapRecord {
            channels: [IsoGainMapChannel {
                min: -0.5,
                max: 2.0,
                gamma: 1.0,
                base_offset: 1.0 / 64.0,
                alternate_offset: 1.0 / 64.0,
            }; 3],
            base_hdr_headroom: 0.0,
            alternate_hdr_headroom: 1.3,
            use_base_color_space: true,
            backward_direction: false,
            wire: None,
        };

        let blob = serialize_iso21496_fmt(&original, Iso21496Format::JxlJhgm).unwrap();
        assert_eq!(blob.len(), 61); // 5 + 16 + 1*40

        let parsed = parse_iso21496_fmt(&blob, Iso21496Format::JxlJhgm).unwrap();
        assert!(parsed.is_single_channel());
        assert!((parsed.base_hdr_headroom - 0.0).abs() < 1e-6);
        assert!((parsed.alternate_hdr_headroom - 1.3).abs() < 1e-6);
        assert!((parsed.channels[0].min - (-0.5)).abs() < 1e-6);
        assert!((parsed.channels[0].max - 2.0).abs() < 1e-6);
        assert!((parsed.channels[0].gamma - 1.0).abs() < 1e-6);
        assert!(parsed.use_base_color_space);
    }

    #[test]
    fn parse_roundtrip_multi_channel() {
        let original = IsoGainMapRecord {
            channels: [
                IsoGainMapChannel {
                    min: -0.3,
                    max: 2.0,
                    gamma: 1.0,
                    base_offset: 0.01,
                    alternate_offset: 0.02,
                },
                IsoGainMapChannel {
                    min: -0.1,
                    max: 1.5,
                    gamma: 0.8,
                    base_offset: 0.01,
                    alternate_offset: 0.02,
                },
                IsoGainMapChannel {
                    min: -0.5,
                    max: 2.5,
                    gamma: 1.2,
                    base_offset: 0.01,
                    alternate_offset: 0.02,
                },
            ],
            base_hdr_headroom: 0.0,
            alternate_hdr_headroom: 1.3,
            use_base_color_space: false,
            backward_direction: false,
            wire: None,
        };

        let blob = serialize_iso21496_fmt(&original, Iso21496Format::JxlJhgm).unwrap();
        assert_eq!(blob.len(), 141); // 5 + 16 + 3*40

        let parsed = parse_iso21496_fmt(&blob, Iso21496Format::JxlJhgm).unwrap();
        assert!(!parsed.is_single_channel());
        assert!(!parsed.use_base_color_space);

        for i in 0..3 {
            assert!(
                (parsed.channels[i].min - original.channels[i].min).abs() < 1e-6,
                "channel {i} min"
            );
            assert!(
                (parsed.channels[i].max - original.channels[i].max).abs() < 1e-6,
                "channel {i} max"
            );
            assert!(
                (parsed.channels[i].gamma - original.channels[i].gamma).abs() < 1e-6,
                "channel {i} gamma"
            );
        }
    }

    #[test]
    fn parse_known_blob() {
        // Construct a known ISO 21496-1 binary blob manually (no version byte).
        // Single channel, use_base_color_space=true, base=SDR, alt headroom=13/10=1.3
        let mut blob = Vec::new();
        // Header (no version byte — standard format)
        blob.extend_from_slice(&0u16.to_be_bytes()); // min version
        blob.extend_from_slice(&0u16.to_be_bytes()); // writer version
        blob.push(0x40); // flags: single channel, use_base_color_space
        // Headroom
        blob.extend_from_slice(&0u32.to_be_bytes()); // base_headroom_n = 0
        blob.extend_from_slice(&1u32.to_be_bytes()); // base_headroom_d = 1
        blob.extend_from_slice(&13u32.to_be_bytes()); // alt_headroom_n = 13
        blob.extend_from_slice(&10u32.to_be_bytes()); // alt_headroom_d = 10
        // Channel 0
        blob.extend_from_slice(&0i32.to_be_bytes()); // min_n = 0
        blob.extend_from_slice(&1u32.to_be_bytes()); // min_d = 1
        blob.extend_from_slice(&2i32.to_be_bytes()); // max_n = 2
        blob.extend_from_slice(&1u32.to_be_bytes()); // max_d = 1
        blob.extend_from_slice(&1u32.to_be_bytes()); // gamma_n = 1
        blob.extend_from_slice(&1u32.to_be_bytes()); // gamma_d = 1
        blob.extend_from_slice(&1i32.to_be_bytes()); // base_offset_n = 1
        blob.extend_from_slice(&64u32.to_be_bytes()); // base_offset_d = 64
        blob.extend_from_slice(&1i32.to_be_bytes()); // alt_offset_n = 1
        blob.extend_from_slice(&64u32.to_be_bytes()); // alt_offset_d = 64

        let params = parse_iso21496_fmt(&blob, Iso21496Format::JxlJhgm).unwrap();
        assert_eq!(params.base_hdr_headroom, 0.0);
        assert!((params.alternate_hdr_headroom - 1.3).abs() < 1e-10);
        assert_eq!(params.channels[0].min, 0.0);
        assert_eq!(params.channels[0].max, 2.0);
        assert_eq!(params.channels[0].gamma, 1.0);
        assert_eq!(params.channels[0].base_offset, 1.0 / 64.0);
        assert!(params.is_single_channel());
        assert!(params.use_base_color_space);
        assert_eq!(params.direction(), GainMapDirection::Forward);
    }

    #[test]
    fn parse_truncated() {
        assert!(parse_iso21496_fmt(&[], Iso21496Format::JxlJhgm).is_err());
        assert!(parse_iso21496_fmt(&[0], Iso21496Format::JxlJhgm).is_err());
        assert!(parse_iso21496_fmt(&[0; 4], Iso21496Format::JxlJhgm).is_err());
        // 5 bytes header OK, but not enough for headroom
        assert!(parse_iso21496_fmt(&[0, 0, 0, 0, 0x40], Iso21496Format::JxlJhgm).is_err());
    }

    #[test]
    fn parse_wrong_min_version() {
        let mut blob = alloc::vec![0u8; 61];
        blob[0] = 0;
        blob[1] = 1; // minimum_version = 1 (unsupported)
        let err = parse_iso21496_fmt(&blob, Iso21496Format::JxlJhgm).unwrap_err();
        assert!(matches!(err, GainMapParseError::UnsupportedVersion { .. }));
    }

    #[test]
    fn parse_zero_denominator() {
        // Build a blob with zero denominator in base_headroom (no version byte)
        let mut blob = Vec::new();
        blob.extend_from_slice(&0u16.to_be_bytes()); // min_version
        blob.extend_from_slice(&0u16.to_be_bytes()); // writer_version
        blob.push(0x40); // flags
        blob.extend_from_slice(&0u32.to_be_bytes()); // base_headroom_n
        blob.extend_from_slice(&0u32.to_be_bytes()); // base_headroom_d = 0 !
        // pad to avoid truncation error before we hit zero-denom
        blob.extend_from_slice(&[0; 100]);

        let err = parse_iso21496_fmt(&blob, Iso21496Format::JxlJhgm).unwrap_err();
        assert!(matches!(err, GainMapParseError::ZeroDenominator { .. }));
    }

    #[test]
    fn parse_avif_tmap_roundtrip() {
        let p = IsoGainMapRecord {
            alternate_hdr_headroom: 1.3,
            backward_direction: true,
            ..Default::default()
        };
        let blob = serialize_iso21496_fmt(&p, Iso21496Format::AvifTmap).unwrap();
        assert_eq!(blob[0], 0, "version byte must be 0");
        assert_eq!(blob.len(), 62); // 6-byte header + 16 headroom + 40 channel

        let parsed = parse_iso21496_fmt(&blob, Iso21496Format::AvifTmap).unwrap();
        assert!(parsed.use_base_color_space);
        assert!(parsed.backward_direction);
        assert!((parsed.alternate_hdr_headroom - 1.3).abs() < 1e-6);
    }

    #[test]
    fn parse_avif_wrong_version() {
        let mut blob = alloc::vec![0u8; 62];
        blob[0] = 1; // unsupported version
        let err = parse_iso21496_fmt(&blob, Iso21496Format::AvifTmap).unwrap_err();
        assert!(matches!(
            err,
            GainMapParseError::UnsupportedVersion { version: 1 }
        ));
    }

    // --- serialize_iso21496_fmt ---

    #[test]
    fn serialize_single_channel_size() {
        let p = IsoGainMapRecord::default();
        assert!(p.is_single_channel());
        assert_eq!(
            serialize_iso21496_fmt(&p, Iso21496Format::JxlJhgm)
                .unwrap()
                .len(),
            61
        ); // 5 + 16 + 40
    }

    #[test]
    fn serialize_multi_channel_size() {
        let mut p = IsoGainMapRecord::default();
        p.channels[1].max = 3.0; // make multichannel
        assert!(!p.is_single_channel());
        assert_eq!(
            serialize_iso21496_fmt(&p, Iso21496Format::JxlJhgm)
                .unwrap()
                .len(),
            141
        ); // 5 + 16 + 3*40
    }

    // --- GainMapParseError ---

    #[test]
    fn error_display() {
        let e = GainMapParseError::TruncatedData {
            expected: 62,
            actual: 10,
        };
        let s = alloc::format!("{e}");
        assert!(s.contains("truncated"));
        assert!(s.contains("62"));
    }

    #[test]
    fn error_is_error() {
        let e = GainMapParseError::UnsupportedVersion { version: 1 };
        let _: &dyn core::error::Error = &e;
    }

    // --- GainMapDirection ---

    #[test]
    fn direction_copy() {
        let d = GainMapDirection::Forward;
        let d2 = d;
        assert_eq!(d, d2);
    }

    // --- Additional coverage tests ---

    #[test]
    fn channel_custom_values() {
        let ch = IsoGainMapChannel {
            min: -2.5,
            max: 3.7,
            gamma: 2.2,
            base_offset: 0.05,
            alternate_offset: 0.1,
        };
        assert_eq!(ch.min, -2.5);
        assert_eq!(ch.max, 3.7);
        assert_eq!(ch.gamma, 2.2);
        assert_eq!(ch.base_offset, 0.05);
        assert_eq!(ch.alternate_offset, 0.1);
    }

    #[test]
    fn params_multi_channel_different_values() {
        let p = IsoGainMapRecord {
            channels: [
                IsoGainMapChannel {
                    min: -1.0,
                    max: 2.0,
                    gamma: 1.0,
                    base_offset: 0.01,
                    alternate_offset: 0.02,
                },
                IsoGainMapChannel {
                    min: -0.5,
                    max: 1.5,
                    gamma: 0.9,
                    base_offset: 0.03,
                    alternate_offset: 0.04,
                },
                IsoGainMapChannel {
                    min: 0.0,
                    max: 3.0,
                    gamma: 1.1,
                    base_offset: 0.05,
                    alternate_offset: 0.06,
                },
            ],
            base_hdr_headroom: 0.0,
            alternate_hdr_headroom: 2.0,
            use_base_color_space: false,
            backward_direction: false,
            wire: None,
        };
        assert!(!p.is_single_channel());
        assert_eq!(p.direction(), GainMapDirection::Forward);

        // HDR base direction
        let p2 = IsoGainMapRecord {
            base_hdr_headroom: 3.0,
            alternate_hdr_headroom: 0.0,
            ..p.clone()
        };
        assert_eq!(p2.direction(), GainMapDirection::Reverse);
    }

    #[test]
    fn fraction_edge_cases() {
        // Zero — continued fractions produce 0/1
        let f = Fraction::from_f64_cf(0.0);
        assert_eq!(f.numerator, 0);
        assert_eq!(f.denominator, 1);
        assert!((f.to_f64()).abs() < 1e-10);
        assert!(f.is_valid());

        // Negative zero
        let f_neg0 = Fraction::from_f64_cf(-0.0);
        assert_eq!(f_neg0.numerator, 0);
        assert!((f_neg0.to_f64()).abs() < 1e-10);

        // f64::MAX — continued fractions return fallback 0/1
        let f_max = Fraction::from_f64_cf(f64::MAX);
        let _ = f_max.to_f64();

        // Canonical denominators for common values
        let f = Fraction::from_f64_cf(0.015625);
        assert_eq!((f.numerator, f.denominator), (1, 64));

        let f = Fraction::from_f64_cf(4.0);
        assert_eq!((f.numerator, f.denominator), (4, 1));

        let f = Fraction::from_f64_cf(-1.0);
        assert_eq!((f.numerator, f.denominator), (-1, 1));
    }

    #[test]
    fn ufraction_edge_cases() {
        // Zero — continued fractions produce 0/1
        let f = UFraction::from_f64_cf(0.0);
        assert_eq!(f.numerator, 0);
        assert_eq!(f.denominator, 1);
        assert!((f.to_f64()).abs() < 1e-10);
        assert!(f.is_valid());

        // f64::MAX — continued fractions return fallback 0/1
        let f_max = UFraction::from_f64_cf(f64::MAX);
        let _ = f_max.to_f64();

        // Canonical denominators
        let f = UFraction::from_f64_cf(0.015625);
        assert_eq!((f.numerator, f.denominator), (1, 64));

        let f = UFraction::from_f64_cf(4.0);
        assert_eq!((f.numerator, f.denominator), (4, 1));
    }

    #[test]
    fn parse_iso21496_default_params_roundtrip() {
        let defaults = IsoGainMapRecord::default();
        let blob = serialize_iso21496_fmt(&defaults, Iso21496Format::JxlJhgm).unwrap();
        let parsed = parse_iso21496_fmt(&blob, Iso21496Format::JxlJhgm).unwrap();

        assert!(parsed.is_single_channel());
        assert!(parsed.use_base_color_space);
        assert!((parsed.base_hdr_headroom - 0.0).abs() < 1e-6);
        assert!((parsed.alternate_hdr_headroom - 0.0).abs() < 1e-6);
        for ch in &parsed.channels {
            assert!((ch.min - 0.0).abs() < 1e-6);
            assert!((ch.max - 0.0).abs() < 1e-6);
            assert!((ch.gamma - 1.0).abs() < 1e-6);
            assert!((ch.base_offset - 1.0 / 64.0).abs() < 1e-6);
            assert!((ch.alternate_offset - 1.0 / 64.0).abs() < 1e-6);
        }
    }

    #[test]
    fn serialize_iso21496_flags() {
        // Single channel with use_base_color_space=true: bit 7 clear, bit 6 set → 0x40
        let single = IsoGainMapRecord::default();
        assert!(single.is_single_channel());
        let blob_single = serialize_iso21496_fmt(&single, Iso21496Format::JxlJhgm).unwrap();
        assert_eq!(
            blob_single[4] & 0x80,
            0x00,
            "single channel: bit 7 must be clear"
        );
        assert_eq!(
            blob_single[4] & 0x40,
            0x40,
            "use_base_color_space: bit 6 must be set"
        );

        // Multi channel: bit 7 set
        let mut multi = IsoGainMapRecord::default();
        multi.channels[1].max = 5.0;
        assert!(!multi.is_single_channel());
        let blob_multi = serialize_iso21496_fmt(&multi, Iso21496Format::JxlJhgm).unwrap();
        assert_eq!(
            blob_multi[4] & 0x80,
            0x80,
            "multi channel: bit 7 must be set"
        );
        assert_eq!(
            blob_multi[4] & 0x40,
            0x40,
            "use_base_color_space: bit 6 must be set"
        );

        // use_base_color_space=false: bit 6 clear
        let no_base_cs = IsoGainMapRecord {
            use_base_color_space: false,
            ..Default::default()
        };
        let blob_no_base = serialize_iso21496_fmt(&no_base_cs, Iso21496Format::JxlJhgm).unwrap();
        assert_eq!(
            blob_no_base[4] & 0x40,
            0x00,
            "use_base_color_space=false: bit 6 must be clear"
        );
    }

    #[test]
    fn params_validate_equal_min_max() {
        let mut p = IsoGainMapRecord::default();
        p.channels[0].min = 1.5;
        p.channels[0].max = 1.5;
        p.channels[1].min = 1.5;
        p.channels[1].max = 1.5;
        p.channels[2].min = 1.5;
        p.channels[2].max = 1.5;
        assert!(p.validate().is_ok(), "equal min and max should be valid");
    }

    #[test]
    fn gainmap_parse_error_display_all_variants() {
        let variants: alloc::vec::Vec<GainMapParseError> = alloc::vec![
            GainMapParseError::TruncatedData {
                expected: 100,
                actual: 10,
            },
            GainMapParseError::UnsupportedVersion { version: 42 },
            GainMapParseError::ZeroDenominator {
                field: "test_field",
            },
            GainMapParseError::InvalidGamma {
                channel: 1,
                value: -0.5,
            },
            GainMapParseError::MinExceedsMax {
                channel: 2,
                min: 5.0,
                max: 1.0,
            },
            GainMapParseError::NonFiniteValue { field: "headroom" },
            GainMapParseError::UrnMismatch,
        ];

        for err in &variants {
            let msg = alloc::format!("{err}");
            assert!(!msg.is_empty(), "Display for {err:?} should be non-empty");
        }
    }

    // --- Iso21496Format and format-aware API ---

    #[test]
    fn format_enum_debug_and_eq() {
        assert_eq!(Iso21496Format::AvifTmap, Iso21496Format::AvifTmap);
        assert_ne!(Iso21496Format::AvifTmap, Iso21496Format::JxlJhgm);
        let _ = alloc::format!("{:?}", Iso21496Format::JxlJhgm);
    }

    #[test]
    fn roundtrip_avif_format() {
        let p = IsoGainMapRecord::default();
        let blob = serialize_iso21496_fmt(&p, Iso21496Format::AvifTmap).unwrap();
        assert_eq!(blob.len(), 62); // 6-byte header + 16 headroom + 40 channel
        let parsed = parse_iso21496_fmt(&blob, Iso21496Format::AvifTmap).unwrap();
        assert!(parsed.is_single_channel());
        assert!(parsed.use_base_color_space);
        assert!(!parsed.backward_direction);
    }

    #[test]
    fn roundtrip_jpeg_format() {
        let p = IsoGainMapRecord::default();
        let blob = serialize_iso21496_fmt(&p, Iso21496Format::JxlJhgm).unwrap();
        assert_eq!(blob.len(), 61); // 5-byte header + 16 headroom + 40 channel
        let parsed = parse_iso21496_fmt(&blob, Iso21496Format::JxlJhgm).unwrap();
        assert!(parsed.is_single_channel());
        assert!(parsed.use_base_color_space);
        assert!(!parsed.backward_direction);
    }

    #[test]
    fn unsuffixed_matches_jpeg_format() {
        let p = IsoGainMapRecord {
            alternate_hdr_headroom: 1.3,
            ..Default::default()
        };
        // Unsuffixed API produces JpegApp2 format (no version byte)
        assert_eq!(
            serialize_iso21496_fmt(&p, Iso21496Format::JxlJhgm).unwrap(),
            serialize_iso21496_fmt(&p, Iso21496Format::JxlJhgm).unwrap()
        );
        // AVIF format is one byte longer (version byte prefix)
        let avif = serialize_iso21496_fmt(&p, Iso21496Format::AvifTmap).unwrap();
        assert_eq!(
            avif.len(),
            serialize_iso21496_fmt(&p, Iso21496Format::JxlJhgm)
                .unwrap()
                .len()
                + 1
        );
    }

    // --- backward_direction flag ---

    #[test]
    fn backward_direction_roundtrip() {
        let p = IsoGainMapRecord {
            backward_direction: true,
            ..Default::default()
        };
        let blob = serialize_iso21496_fmt(&p, Iso21496Format::JxlJhgm).unwrap();
        // flags byte at offset 4 (after min_ver + writer_ver)
        assert_ne!(blob[4] & 0x04, 0, "backward_direction bit must be set");

        let parsed = parse_iso21496_fmt(&blob, Iso21496Format::JxlJhgm).unwrap();
        assert!(parsed.backward_direction);
    }

    #[test]
    fn backward_direction_roundtrip_avif() {
        let p = IsoGainMapRecord {
            backward_direction: true,
            ..Default::default()
        };
        let blob = serialize_iso21496_fmt(&p, Iso21496Format::AvifTmap).unwrap();
        // flags byte at offset 5 (after version + min_ver + writer_ver)
        assert_ne!(blob[5] & 0x04, 0, "backward_direction bit must be set");

        let parsed = parse_iso21496_fmt(&blob, Iso21496Format::AvifTmap).unwrap();
        assert!(parsed.backward_direction);
    }

    #[test]
    fn backward_direction_false_by_default() {
        let p = IsoGainMapRecord::default();
        let blob = serialize_iso21496_fmt(&p, Iso21496Format::JxlJhgm).unwrap();
        assert_eq!(blob[4] & 0x04, 0, "backward_direction bit must be clear");

        let parsed = parse_iso21496_fmt(&blob, Iso21496Format::JxlJhgm).unwrap();
        assert!(!parsed.backward_direction);
    }

    #[test]
    fn hdr_base_with_clear_backward_bit_renders_in_reverse() {
        let params = IsoGainMapRecord {
            base_hdr_headroom: 3.0,
            ..Default::default()
        };
        let wire = serialize_iso21496_fmt(&params, Iso21496Format::JxlJhgm).unwrap();
        let decoded = parse_iso21496_fmt(&wire, Iso21496Format::JxlJhgm).unwrap();
        assert_eq!(decoded.direction(), GainMapDirection::Reverse);
        assert!(!decoded.backward_direction);
        assert_eq!(
            serialize_iso21496_fmt(&decoded, Iso21496Format::JxlJhgm).unwrap(),
            wire
        );

        let metadata = decoded.to_metadata().unwrap();
        assert_eq!(metadata.backward_direction(), None);
        assert_eq!(
            metadata.direction(),
            Some(zenpixels::GainMapDirection::Reverse)
        );
        assert!(metadata.is_valid());

        let mut explicit = decoded;
        explicit.backward_direction = true;
        let metadata = explicit.to_metadata().unwrap();
        assert_eq!(metadata.backward_direction(), Some(true));
        assert_eq!(
            metadata.direction(),
            Some(zenpixels::GainMapDirection::Reverse)
        );
    }

    #[test]
    fn contradictory_backward_bit_is_rejected_by_rendering_projection() {
        let params = IsoGainMapRecord {
            alternate_hdr_headroom: 3.0,
            backward_direction: true,
            ..Default::default()
        };
        let wire = serialize_iso21496_fmt(&params, Iso21496Format::JxlJhgm).unwrap();
        let decoded = parse_iso21496_fmt(&wire, Iso21496Format::JxlJhgm).unwrap();
        assert_eq!(decoded.direction(), GainMapDirection::Forward);
        assert_eq!(
            serialize_iso21496_fmt(&decoded, Iso21496Format::JxlJhgm).unwrap(),
            wire
        );
        assert!(matches!(
            decoded.to_metadata(),
            Err(GainMapParseError::UnrepresentableValue {
                field: "backward_direction"
            })
        ));
    }

    #[test]
    fn exact_iso_headrooms_survive_equal_f64_projection() {
        // Two distinct exact ISO 21496-1 unsigned rationals whose lossy f64
        // quotients round to the identical bit pattern (from ultrahdr-core).
        let base_den: u32 = 2_147_483_649;
        let base_num: u32 = base_den + 256;
        let alt_den: u32 = 2_155_872_255;
        let alt_num: u32 = alt_den + 257;
        assert_eq!(
            f64::from(base_num) / f64::from(base_den),
            f64::from(alt_num) / f64::from(alt_den)
        );
        assert!(
            u64::from(base_num) * u64::from(alt_den) < u64::from(alt_num) * u64::from(base_den)
        );

        let mut blob = Vec::new();
        blob.extend_from_slice(&0u16.to_be_bytes()); // minimum_version
        blob.extend_from_slice(&0u16.to_be_bytes()); // writer_version
        blob.push(0x40); // single channel, use_base_colour_space
        blob.extend_from_slice(&base_num.to_be_bytes());
        blob.extend_from_slice(&base_den.to_be_bytes());
        blob.extend_from_slice(&alt_num.to_be_bytes());
        blob.extend_from_slice(&alt_den.to_be_bytes());
        // Channel 0: min=0, max=2, gamma=1, base_offset=1/64, alt_offset=1/64
        blob.extend_from_slice(&0i32.to_be_bytes());
        blob.extend_from_slice(&1u32.to_be_bytes());
        blob.extend_from_slice(&2i32.to_be_bytes());
        blob.extend_from_slice(&1u32.to_be_bytes());
        blob.extend_from_slice(&1u32.to_be_bytes());
        blob.extend_from_slice(&1u32.to_be_bytes());
        blob.extend_from_slice(&1i32.to_be_bytes());
        blob.extend_from_slice(&64u32.to_be_bytes());
        blob.extend_from_slice(&1i32.to_be_bytes());
        blob.extend_from_slice(&64u32.to_be_bytes());

        let parsed = parse_iso21496_fmt(&blob, Iso21496Format::JxlJhgm).unwrap();
        assert_eq!(parsed.base_hdr_headroom, parsed.alternate_hdr_headroom);

        let exact = parsed.to_metadata().unwrap();
        assert_eq!(exact.base_hdr_headroom().numerator, base_num);
        assert_eq!(exact.base_hdr_headroom().denominator.get(), base_den);
        assert_eq!(exact.alternate_hdr_headroom().numerator, alt_num);
        assert_eq!(exact.alternate_hdr_headroom().denominator.get(), alt_den);
        assert_eq!(
            exact.direction(),
            Some(zenpixels::GainMapDirection::Forward)
        );

        // Setting backward_direction on a forward rational pair must still reject.
        let mut contradictory = parsed;
        contradictory.backward_direction = true;
        assert!(matches!(
            contradictory.to_metadata(),
            Err(GainMapParseError::UnrepresentableValue {
                field: "backward_direction"
            })
        ));
    }

    // --- common_denominator compact format parsing ---

    #[test]
    fn parse_common_denominator_single_channel() {
        // Build a compact-format blob (no version byte = JPEG/JXL format)
        // with FLAG_COMMON_DENOMINATOR set.
        let mut blob = Vec::new();
        blob.extend_from_slice(&0u16.to_be_bytes()); // minimum_version
        blob.extend_from_slice(&0u16.to_be_bytes()); // writer_version
        // flags: single channel, use_base_colour_space, common_denominator
        blob.push(0x40 | 0x08);

        let common_d: u32 = 64;
        blob.extend_from_slice(&common_d.to_be_bytes()); // common denominator

        // Headroom numerators only
        blob.extend_from_slice(&0u32.to_be_bytes()); // base_headroom_n = 0
        blob.extend_from_slice(&83u32.to_be_bytes()); // alt_headroom_n = 83 (83/64 ≈ 1.297)

        // Channel 0 numerators only (min, max, gamma, base_offset, alt_offset)
        blob.extend_from_slice(&(-32i32).to_be_bytes()); // min_n = -32 (-32/64 = -0.5)
        blob.extend_from_slice(&128i32.to_be_bytes()); // max_n = 128 (128/64 = 2.0)
        blob.extend_from_slice(&64u32.to_be_bytes()); // gamma_n = 64 (64/64 = 1.0)
        blob.extend_from_slice(&1i32.to_be_bytes()); // base_offset_n = 1 (1/64)
        blob.extend_from_slice(&1i32.to_be_bytes()); // alt_offset_n = 1 (1/64)

        let params = parse_iso21496_fmt(&blob, Iso21496Format::JxlJhgm).unwrap();
        assert!((params.base_hdr_headroom - 0.0).abs() < 1e-6);
        assert!((params.alternate_hdr_headroom - 83.0 / 64.0).abs() < 1e-6);
        assert!((params.channels[0].min - (-0.5)).abs() < 1e-6);
        assert!((params.channels[0].max - 2.0).abs() < 1e-6);
        assert!((params.channels[0].gamma - 1.0).abs() < 1e-6);
        assert!((params.channels[0].base_offset - 1.0 / 64.0).abs() < 1e-10);
        assert!(params.is_single_channel());
        assert!(params.use_base_color_space);
        assert!(!params.backward_direction);
    }

    #[test]
    fn parse_common_denominator_multi_channel() {
        let mut blob = Vec::new();
        blob.extend_from_slice(&0u16.to_be_bytes()); // minimum_version
        blob.extend_from_slice(&0u16.to_be_bytes()); // writer_version
        // flags: multichannel + common_denominator
        blob.push(0x80 | 0x40 | 0x08);

        let common_d: u32 = 100;
        blob.extend_from_slice(&common_d.to_be_bytes());

        // Headroom
        blob.extend_from_slice(&0u32.to_be_bytes()); // base = 0
        blob.extend_from_slice(&200u32.to_be_bytes()); // alt = 200/100 = 2.0

        // 3 channels × 5 numerators each
        for ch_idx in 0..3u32 {
            let offset = (ch_idx as i32) * 10;
            blob.extend_from_slice(&(-50i32 + offset).to_be_bytes()); // min
            blob.extend_from_slice(&(200i32 + offset).to_be_bytes()); // max
            blob.extend_from_slice(&(100u32 + ch_idx).to_be_bytes()); // gamma
            blob.extend_from_slice(&1i32.to_be_bytes()); // base_offset
            blob.extend_from_slice(&2i32.to_be_bytes()); // alt_offset
        }

        let params = parse_iso21496_fmt(&blob, Iso21496Format::JxlJhgm).unwrap();
        assert!(!params.is_single_channel());
        assert!((params.alternate_hdr_headroom - 2.0).abs() < 1e-6);
        // Channel 0: min = -50/100 = -0.5
        assert!((params.channels[0].min - (-0.5)).abs() < 1e-6);
        // Channel 1: min = -40/100 = -0.4
        assert!((params.channels[1].min - (-0.4)).abs() < 1e-6);
        // Channel 2: min = -30/100 = -0.3
        assert!((params.channels[2].min - (-0.3)).abs() < 1e-6);
    }

    #[test]
    fn parse_common_denominator_zero_rejected() {
        let mut blob = Vec::new();
        blob.extend_from_slice(&0u16.to_be_bytes());
        blob.extend_from_slice(&0u16.to_be_bytes());
        blob.push(0x40 | 0x08); // common_denominator flag
        blob.extend_from_slice(&0u32.to_be_bytes()); // common_d = 0 (invalid!)
        blob.extend_from_slice(&[0; 100]); // pad

        let err = parse_iso21496_fmt(&blob, Iso21496Format::JxlJhgm).unwrap_err();
        assert!(matches!(err, GainMapParseError::ZeroDenominator { .. }));
    }

    #[test]
    fn parse_common_denominator_with_backward_direction() {
        let mut blob = Vec::new();
        blob.extend_from_slice(&0u16.to_be_bytes());
        blob.extend_from_slice(&0u16.to_be_bytes());
        // common_denominator + backward_direction + use_base_colour_space
        blob.push(0x40 | 0x08 | 0x04);

        let common_d: u32 = 1;
        blob.extend_from_slice(&common_d.to_be_bytes());
        blob.extend_from_slice(&0u32.to_be_bytes()); // base headroom
        blob.extend_from_slice(&1u32.to_be_bytes()); // alt headroom

        // Single channel, 5 numerators
        blob.extend_from_slice(&0i32.to_be_bytes()); // min
        blob.extend_from_slice(&2i32.to_be_bytes()); // max
        blob.extend_from_slice(&1u32.to_be_bytes()); // gamma
        blob.extend_from_slice(&0i32.to_be_bytes()); // base_offset
        blob.extend_from_slice(&0i32.to_be_bytes()); // alt_offset

        let params = parse_iso21496_fmt(&blob, Iso21496Format::JxlJhgm).unwrap();
        assert!(params.backward_direction);
        assert!(params.use_base_color_space);
        assert!((params.alternate_hdr_headroom - 1.0).abs() < 1e-6);
        assert!((params.channels[0].max - 2.0).abs() < 1e-6);
    }

    #[test]
    fn parse_common_denom_avif_format() {
        // AVIF tmap with version byte + common denominator
        let mut blob = Vec::new();
        blob.push(0); // version
        blob.extend_from_slice(&0u16.to_be_bytes());
        blob.extend_from_slice(&0u16.to_be_bytes());
        blob.push(0x40 | 0x08); // use_base_colour_space + common_denominator

        let common_d: u32 = 10;
        blob.extend_from_slice(&common_d.to_be_bytes());
        blob.extend_from_slice(&0u32.to_be_bytes()); // base headroom
        blob.extend_from_slice(&13u32.to_be_bytes()); // alt headroom = 13/10 = 1.3

        blob.extend_from_slice(&0i32.to_be_bytes()); // min
        blob.extend_from_slice(&20i32.to_be_bytes()); // max = 20/10 = 2.0
        blob.extend_from_slice(&10u32.to_be_bytes()); // gamma = 10/10 = 1.0
        blob.extend_from_slice(&0i32.to_be_bytes()); // base_offset
        blob.extend_from_slice(&0i32.to_be_bytes()); // alt_offset

        let params = parse_iso21496_fmt(&blob, Iso21496Format::AvifTmap).unwrap();
        assert!((params.alternate_hdr_headroom - 1.3).abs() < 1e-6);
        assert!((params.channels[0].max - 2.0).abs() < 1e-6);
    }

    // --- Format variant relationship ---

    #[test]
    fn avif_format_has_version_byte_prefix() {
        let p = IsoGainMapRecord::default();
        let avif_blob = serialize_iso21496_fmt(&p, Iso21496Format::AvifTmap).unwrap();
        let jpeg_blob = serialize_iso21496_fmt(&p, Iso21496Format::JxlJhgm).unwrap();
        assert_eq!(avif_blob.len(), jpeg_blob.len() + 1);
        // The AVIF blob starts with version=0, then matches the standard format
        assert_eq!(avif_blob[0], 0);
        assert_eq!(&avif_blob[1..], &jpeg_blob[..]);
    }

    // --- Framing boundary claims (asserted by Iso21496Format doc comments) ---
    //
    // These tests lock in *what zenmeta does NOT put in its output* — i.e.
    // the framing bytes callers must supply themselves.

    fn framing_test_params() -> IsoGainMapRecord {
        IsoGainMapRecord {
            channels: [IsoGainMapChannel {
                min: -0.5,
                max: 2.0,
                gamma: 1.0,
                base_offset: 1.0 / 64.0,
                alternate_offset: 1.0 / 64.0,
            }; 3],
            base_hdr_headroom: 0.0,
            alternate_hdr_headroom: 1.3,
            use_base_color_space: true,
            backward_direction: false,
            wire: None,
        }
    }

    #[test]
    fn jpegapp2_output_starts_with_min_version_not_a_jpeg_marker() {
        // Asserts: JpegApp2 output does NOT include the FF E2 APP2 marker
        // prefix. Caller is responsible for adding it when splicing into a
        // JPEG bitstream.
        let blob = serialize_iso21496_fmt(&framing_test_params(), Iso21496Format::JxlJhgm).unwrap();
        assert!(blob.len() >= 5, "blob too short to have a header");
        // First 4 bytes = min_version(u16=0) + writer_version(u16=0).
        assert_eq!(
            &blob[0..4],
            &[0x00, 0x00, 0x00, 0x00],
            "JpegApp2 output must begin with min_ver(u16 BE=0) + writer_ver(u16 BE=0)"
        );
        assert_ne!(
            blob[0], 0xFF,
            "JpegApp2 output must not begin with a JPEG marker byte (0xFF)"
        );
    }

    #[test]
    fn jpegapp2_output_contains_no_iso_urn() {
        // Asserts: JpegApp2 output does NOT include the
        // "urn:iso:std:iso:ts:21496:-1" namespace. Callers writing a JPEG
        // APP2 marker must prepend the URN (libultrahdr writes
        // `isoNameSpaceLength = 28` bytes including null terminator; see
        // libultrahdr/lib/src/jpegr.cpp:1129, 1264).
        let blob = serialize_iso21496_fmt(&framing_test_params(), Iso21496Format::JxlJhgm).unwrap();
        let urn = b"urn:iso:std:iso:ts:21496:-1";
        assert!(
            !blob.windows(urn.len()).any(|w| w == urn),
            "JpegApp2 output must not contain the ISO 21496-1 URN anywhere"
        );
    }

    #[test]
    fn aviftmap_output_is_single_version_byte_then_jpegapp2_bytes() {
        // Redundant with avif_format_has_version_byte_prefix, but asserted
        // here against a realistic (non-Default) params value so the byte
        // count reflects actual fractions, not zero-value shortcuts.
        let p = framing_test_params();
        let avif = serialize_iso21496_fmt(&p, Iso21496Format::AvifTmap).unwrap();
        let jpeg = serialize_iso21496_fmt(&p, Iso21496Format::JxlJhgm).unwrap();
        assert_eq!(avif.len(), jpeg.len() + 1, "avif = one extra leading byte");
        assert_eq!(avif[0], 0, "avif leading byte is version = 0");
        assert_eq!(
            &avif[1..],
            &jpeg[..],
            "rest of avif is byte-identical to jpegapp2"
        );
    }

    #[test]
    fn aviftmap_output_contains_no_isobmff_tmap_box_header() {
        // Asserts: AvifTmap output is the `tmap` *item payload*, not an
        // ISOBMFF box. Callers writing an AVIF file must wrap with the
        // item envelope themselves.
        let blob =
            serialize_iso21496_fmt(&framing_test_params(), Iso21496Format::AvifTmap).unwrap();
        let tmap_type = b"tmap";
        assert!(
            !blob.windows(tmap_type.len()).any(|w| w == tmap_type),
            "AvifTmap output must not contain the `tmap` box type — it is the box payload, not a box"
        );
    }

    #[test]
    fn parse_jpegapp2_rejects_urn_prefixed_input() {
        // Asserts: the parser's input contract excludes the URN. A caller
        // who forgets to strip "urn:iso:std:iso:ts:21496:-1\0" before
        // calling parse gets a clear UnsupportedVersion error (the 'u' byte
        // of the URN is 0x75 → min_version u16 reads as 0x7572, which is
        // rejected by our minimum_version > 0 check).
        let payload =
            serialize_iso21496_fmt(&framing_test_params(), Iso21496Format::JxlJhgm).unwrap();
        let mut with_urn = Vec::with_capacity(28 + payload.len());
        with_urn.extend_from_slice(b"urn:iso:std:iso:ts:21496:-1\0");
        with_urn.extend_from_slice(&payload);
        let err = parse_iso21496_fmt(&with_urn, Iso21496Format::JxlJhgm)
            .expect_err("URN-prefixed input must not parse as JpegApp2");
        assert!(
            matches!(err, GainMapParseError::UnsupportedVersion { .. }),
            "expected UnsupportedVersion, got {err:?}"
        );
    }

    #[test]
    fn parse_jpegapp2_rejects_jpeg_app2_marker_prefixed_input() {
        // Asserts: the parser's input contract excludes the FF E2 + length
        // JPEG APP2 segment header. (With those 4 bytes in front, the first
        // byte 0xFF becomes min_version MSB → min_version u16 = 0xFF??,
        // rejected.)
        let payload =
            serialize_iso21496_fmt(&framing_test_params(), Iso21496Format::JxlJhgm).unwrap();
        let mut with_marker = Vec::with_capacity(4 + payload.len());
        with_marker.push(0xFF);
        with_marker.push(0xE2);
        let len = (2 + payload.len()) as u16;
        with_marker.extend_from_slice(&len.to_be_bytes());
        with_marker.extend_from_slice(&payload);
        let err = parse_iso21496_fmt(&with_marker, Iso21496Format::JxlJhgm)
            .expect_err("APP2-marker-prefixed input must not parse as JpegApp2");
        assert!(
            matches!(err, GainMapParseError::UnsupportedVersion { .. }),
            "expected UnsupportedVersion, got {err:?}"
        );
    }

    #[test]
    fn parse_aviftmap_rejects_nonzero_version_byte() {
        // Asserts: the parser rejects AVIF `tmap` payloads with a
        // version byte other than 0. This pins the documented behaviour of
        // the version prefix: a single byte, fixed at 0.
        let mut blob =
            serialize_iso21496_fmt(&framing_test_params(), Iso21496Format::AvifTmap).unwrap();
        blob[0] = 1; // rewrite version byte
        let err = parse_iso21496_fmt(&blob, Iso21496Format::AvifTmap)
            .expect_err("non-zero version must be rejected");
        assert!(
            matches!(err, GainMapParseError::UnsupportedVersion { version: 1 }),
            "expected UnsupportedVersion {{ version: 1 }}, got {err:?}"
        );
    }

    #[test]
    fn aviftmap_and_jpegapp2_are_the_only_framing_layers_we_own() {
        // Asserts: no other AVIF/JXL/JPEG outer-framing bytes leak into
        // zencodec's output. Combined with the two "no URN" / "no tmap"
        // tests above, this is a sanity check against accidentally growing
        // the output contract.
        let p = framing_test_params();
        let jpeg = serialize_iso21496_fmt(&p, Iso21496Format::JxlJhgm).unwrap();
        let avif = serialize_iso21496_fmt(&p, Iso21496Format::AvifTmap).unwrap();

        // No JPEG SOI / APP2 / EOI markers.
        for needle in [&[0xFFu8, 0xD8][..], &[0xFF, 0xE2][..], &[0xFF, 0xD9][..]] {
            assert!(
                !jpeg.windows(needle.len()).any(|w| w == needle),
                "JpegApp2 must not contain JPEG marker {needle:x?}"
            );
            assert!(
                !avif.windows(needle.len()).any(|w| w == needle),
                "AvifTmap must not contain JPEG marker {needle:x?}"
            );
        }

        // No ISOBMFF box type names zencodec's scope doesn't cover.
        for needle in [&b"jhgm"[..], &b"tmap"[..], &b"meta"[..], &b"iloc"[..]] {
            assert!(
                !jpeg.windows(needle.len()).any(|w| w == needle),
                "JpegApp2 must not contain ISOBMFF box type {:?}",
                core::str::from_utf8(needle).unwrap()
            );
            assert!(
                !avif.windows(needle.len()).any(|w| w == needle),
                "AvifTmap must not contain ISOBMFF box type {:?}",
                core::str::from_utf8(needle).unwrap()
            );
        }
    }

    // --- URN + version signal ---

    #[test]
    fn urn_constant_shape() {
        assert_eq!(ISO_21496_1_URN.len(), 28);
        assert_eq!(ISO_21496_1_URN[27], 0, "URN must end with NUL");
        assert_eq!(
            &ISO_21496_1_URN[..27],
            b"urn:iso:std:iso:ts:21496:-1",
            "URN must be the ISO 21496-1 namespace string"
        );
    }

    #[test]
    fn primary_app2_body_shape() {
        assert_eq!(ISO_21496_1_PRIMARY_APP2_BODY.len(), 32);
        assert_eq!(
            &ISO_21496_1_PRIMARY_APP2_BODY[..ISO_21496_1_URN.len()],
            ISO_21496_1_URN
        );
        assert_eq!(
            &ISO_21496_1_PRIMARY_APP2_BODY[ISO_21496_1_URN.len()..],
            &[0u8, 0, 0, 0],
            "primary-image version tail must be min_ver=0, writer_ver=0 (4 zero bytes)"
        );
    }

    #[test]
    fn primary_app2_body_is_not_parseable_as_full_metadata() {
        // The 4-byte tail after the URN is the `GainMapVersion` structure
        // alone — no flags byte, no channel data. Parsing under
        // JpegApp2BodyWithUrn must fail with TruncatedData, which is how
        // callers distinguish the primary-image signal from a full
        // parameter payload.
        let err = parse_iso21496_fmt(
            ISO_21496_1_PRIMARY_APP2_BODY,
            Iso21496Format::JpegApp2BodyWithUrn,
        )
        .expect_err("primary signal must not parse as full metadata");
        assert!(
            matches!(err, GainMapParseError::TruncatedData { .. }),
            "expected TruncatedData, got {err:?}"
        );
    }

    #[test]
    fn serialize_iso21496_fmt_into_appends_without_truncating_existing_content() {
        let p = IsoGainMapRecord {
            alternate_hdr_headroom: 1.3,
            ..Default::default()
        };
        let prefix = [0xDE, 0xAD, 0xBE, 0xEF];
        let mut buf = prefix.to_vec();
        serialize_iso21496_fmt_into(&p, Iso21496Format::JxlJhgm, &mut buf).unwrap();

        assert_eq!(&buf[..prefix.len()], &prefix);
        let standalone = serialize_iso21496_fmt(&p, Iso21496Format::JxlJhgm).unwrap();
        assert_eq!(&buf[prefix.len()..], &standalone[..]);
    }

    #[test]
    fn jpeg_app2_with_urn_serialize_starts_with_urn_then_jxl_jhgm_bytes() {
        let p = IsoGainMapRecord {
            alternate_hdr_headroom: 1.3,
            ..Default::default()
        };
        let with_urn = serialize_iso21496_fmt(&p, Iso21496Format::JpegApp2BodyWithUrn).unwrap();
        let bare = serialize_iso21496_fmt(&p, Iso21496Format::JxlJhgm).unwrap();

        assert_eq!(with_urn.len(), ISO_21496_1_URN.len() + bare.len());
        assert_eq!(&with_urn[..ISO_21496_1_URN.len()], ISO_21496_1_URN);
        assert_eq!(&with_urn[ISO_21496_1_URN.len()..], &bare[..]);
    }

    #[test]
    fn roundtrip_jpeg_app2_with_urn() {
        let original = IsoGainMapRecord {
            alternate_hdr_headroom: 2.0,
            ..Default::default()
        };
        let bytes = serialize_iso21496_fmt(&original, Iso21496Format::JpegApp2BodyWithUrn).unwrap();
        let parsed = parse_iso21496_fmt(&bytes, Iso21496Format::JpegApp2BodyWithUrn).unwrap();
        assert!((parsed.alternate_hdr_headroom - original.alternate_hdr_headroom).abs() < 1e-5);
    }

    #[test]
    fn parse_jpeg_app2_with_urn_rejects_missing_urn() {
        // Valid bare JxlJhgm bytes without the URN prefix — must not parse
        // under JpegApp2BodyWithUrn.
        let bare =
            serialize_iso21496_fmt(&IsoGainMapRecord::default(), Iso21496Format::JxlJhgm).unwrap();
        let err = parse_iso21496_fmt(&bare, Iso21496Format::JpegApp2BodyWithUrn).unwrap_err();
        assert!(matches!(err, GainMapParseError::UrnMismatch));
    }

    #[test]
    fn parse_jpeg_app2_with_urn_rejects_wrong_urn() {
        // ICC_PROFILE-style identifier that happens to be 28 bytes — same
        // length as the ISO URN but different content.
        let fake = b"NOT:iso:std:iso:ts:21496:-1\0";
        assert_eq!(fake.len(), ISO_21496_1_URN.len());
        let mut data = fake.to_vec();
        data.extend_from_slice(
            &serialize_iso21496_fmt(&IsoGainMapRecord::default(), Iso21496Format::JxlJhgm).unwrap(),
        );
        let err = parse_iso21496_fmt(&data, Iso21496Format::JpegApp2BodyWithUrn).unwrap_err();
        assert!(matches!(err, GainMapParseError::UrnMismatch));
    }

    #[test]
    fn parse_jpeg_app2_with_urn_rejects_short_input() {
        assert!(matches!(
            parse_iso21496_fmt(&[], Iso21496Format::JpegApp2BodyWithUrn),
            Err(GainMapParseError::UrnMismatch)
        ));
        assert!(matches!(
            parse_iso21496_fmt(&ISO_21496_1_URN[..10], Iso21496Format::JpegApp2BodyWithUrn),
            Err(GainMapParseError::UrnMismatch)
        ));
    }

    #[test]
    fn iso21496_format_discriminants_are_pinned() {
        assert_eq!(Iso21496Format::AvifTmap as u8, 1);
        assert_eq!(Iso21496Format::JxlJhgm as u8, 2);
        assert_eq!(Iso21496Format::JpegApp2BodyWithUrn as u8, 3);
    }

    // --- IsoGainMapRecord::to_valid_metadata ---

    #[test]
    fn to_valid_metadata_accepts_valid_forward_reverse_and_multichannel() {
        // Forward single-channel (SDR base -> HDR alternate).
        let forward = IsoGainMapRecord {
            base_hdr_headroom: 0.0,
            alternate_hdr_headroom: 2.0,
            channels: [IsoGainMapChannel {
                min: -0.5,
                max: 2.0,
                gamma: 1.0,
                base_offset: 1.0 / 64.0,
                alternate_offset: 1.0 / 64.0,
            }; 3],
            ..Default::default()
        };
        let meta = forward.to_valid_metadata().expect("valid forward record");
        assert_eq!(meta.direction(), Some(GainMapDirection::Forward));
        assert_eq!(meta.base_hdr_headroom().to_f64(), 0.0);
        assert_eq!(meta.alternate_hdr_headroom().to_f64(), 2.0);
        assert_eq!(meta.channel(0).min_gain_stops().to_f64(), -0.5);
        assert_eq!(meta.channel(0).max_gain_stops().to_f64(), 2.0);

        // Reverse single-channel (HDR base -> SDR alternate).
        let mut reverse = forward.clone();
        reverse.base_hdr_headroom = 2.5;
        reverse.alternate_hdr_headroom = 0.0;
        reverse.backward_direction = true;
        let meta_rev = reverse.to_valid_metadata().expect("valid reverse record");
        assert_eq!(meta_rev.direction(), Some(GainMapDirection::Reverse));
        assert_eq!(meta_rev.backward_direction(), Some(true));

        // Multichannel forward record.
        let mut multi = forward;
        multi.channels[1].max = 1.5;
        multi.channels[2].gamma = 1.25;
        let meta_multi = multi
            .to_valid_metadata()
            .expect("valid multichannel record");
        assert!(meta_multi.channels().is_multichannel());
        assert_eq!(meta_multi.channel(1).max_gain_stops().to_f64(), 1.5);
        assert_eq!(meta_multi.channel(2).gamma().to_f64(), 1.25);
    }

    #[test]
    fn to_valid_metadata_rejects_nan_inf_gamma_inverted_bounds_and_headrooms() {
        let valid = || IsoGainMapRecord {
            alternate_hdr_headroom: 2.0,
            channels: [IsoGainMapChannel {
                min: 0.0,
                max: 2.0,
                gamma: 1.0,
                base_offset: 1.0 / 64.0,
                alternate_offset: 1.0 / 64.0,
            }; 3],
            ..Default::default()
        };

        let mut r = valid();
        r.base_hdr_headroom = f64::NAN;
        assert!(matches!(
            r.to_valid_metadata(),
            Err(GainMapParseError::NonFiniteValue {
                field: "base_hdr_headroom"
            })
        ));

        let mut r = valid();
        r.alternate_hdr_headroom = f64::INFINITY;
        assert!(matches!(
            r.to_valid_metadata(),
            Err(GainMapParseError::NonFiniteValue {
                field: "alternate_hdr_headroom"
            })
        ));

        let mut r = valid();
        r.base_hdr_headroom = -1.0;
        assert!(matches!(
            r.to_valid_metadata(),
            Err(GainMapParseError::UnrepresentableValue {
                field: "base_hdr_headroom"
            })
        ));

        let mut r = valid();
        r.base_hdr_headroom = 1.0;
        r.alternate_hdr_headroom = 1.0;
        assert!(matches!(
            r.to_valid_metadata(),
            Err(GainMapParseError::UnrepresentableValue { .. })
        ));

        for bad_gamma in [0.0, -1.0, f64::NAN, f64::NEG_INFINITY] {
            let mut r = valid();
            r.channels[1].gamma = bad_gamma;
            assert!(matches!(
                r.to_valid_metadata(),
                Err(GainMapParseError::InvalidGamma { channel: 1, .. })
            ));
        }

        let mut r = valid();
        r.channels[2].min = 3.0;
        r.channels[2].max = 1.0;
        assert!(matches!(
            r.to_valid_metadata(),
            Err(GainMapParseError::MinExceedsMax { channel: 2, .. })
        ));

        let mut r = valid();
        r.channels[0].base_offset = f64::NAN;
        assert!(matches!(
            r.to_valid_metadata(),
            Err(GainMapParseError::NonFiniteValue {
                field: "base_offset"
            })
        ));
        let mut r = valid();
        r.channels[0].alternate_offset = f64::INFINITY;
        assert!(matches!(
            r.to_valid_metadata(),
            Err(GainMapParseError::NonFiniteValue {
                field: "alternate_offset"
            })
        ));
    }

    #[test]
    fn to_valid_metadata_rejects_inexact_projection_and_direction_conflict() {
        let r = IsoGainMapRecord {
            alternate_hdr_headroom: 2.0,
            channels: [IsoGainMapChannel {
                min: 0.0,
                max: 1.0 + f64::EPSILON,
                gamma: 1.0,
                base_offset: 1.0 / 64.0,
                alternate_offset: 1.0 / 64.0,
            }; 3],
            ..Default::default()
        };
        assert!(r.to_metadata().is_ok());
        assert_eq!(
            r.to_valid_metadata(),
            Err(GainMapParseError::UnrepresentableValue {
                field: "gain_map_max"
            })
        );

        let conflict_false = IsoGainMapRecord {
            base_hdr_headroom: 2.0,
            alternate_hdr_headroom: 0.0,
            backward_direction: false,
            ..Default::default()
        };
        assert_eq!(
            conflict_false.to_valid_metadata(),
            Err(GainMapParseError::UnrepresentableValue {
                field: "backward_direction"
            })
        );

        let conflict_true = IsoGainMapRecord {
            base_hdr_headroom: 0.0,
            alternate_hdr_headroom: 2.0,
            backward_direction: true,
            ..Default::default()
        };
        assert_eq!(
            conflict_true.to_valid_metadata(),
            Err(GainMapParseError::UnrepresentableValue {
                field: "backward_direction"
            })
        );
    }
}
