//! Target decoder complexity for emitted bitstreams, discrete option
//! enumeration, and cross-codec relative decode cost scoring.
//!
//! [`DecodeComplexity`] expresses an ordered fast-decode preference from
//! [`Fastest`](DecodeComplexity::Fastest) to
//! [`Unconstrained`](DecodeComplexity::Unconstrained), orthogonally to
//! encode [`Effort`](crate::encode::Effort), [`Fidelity`](crate::encode::Fidelity),
//! [`with_prefer_streaming`](crate::encode::EncoderConfig::with_prefer_streaming),
//! and [`ResourceLimits::threading`](crate::ResourceLimits::threading).
//!
//! # Combining `Normal` and `Unconstrained`, plus cross-codec scores
//!
//! - **Explicit combining:** codecs without a heavier-than-normal decode mode
//!   (e.g. JPEG, PNG, GIF, WebP) may combine [`Normal`](DecodeComplexity::Normal)
//!   and [`Unconstrained`](DecodeComplexity::Unconstrained) into a single
//!   [`DecodeComplexityOption`] with
//!   [`DecodeComplexitySet::NORMAL_AND_UNCONSTRAINED`]. Multi-tier codecs
//!   (e.g. SVT-AV1 `fast_decode` `3/2/1/0`, JXL `faster_decoding` `4/2/1/0`,
//!   IMI `Fastest`/`Fast`/`Balanced`/`None`) expose up to all four tiers.
//! - **Cross-codec general decode cost:** intra-codec tier names are not
//!   directly comparable across formats — a progressive JPEG at `Unconstrained`
//!   still decodes faster than AVIF at `Fastest`. Each
//!   [`DecodeComplexityOption`] may therefore carry an optional
//!   [`decode_cost`](DecodeComplexityOption::decode_cost), expressed as a
//!   dimensionless relative single-core decode cost anchored to **baseline
//!   8-bit 4:2:0 JPEG = `1.0`** (`< 1.0` faster than baseline JPEG, `~1.5`
//!   progressive JPEG, `~2.0` PNG/WebP, `~3.0–7.5` JXL, `~7.0–15.0` AVIF).
//!
//! # Scope and interaction with [`ResourceLimits`](crate::ResourceLimits)
//!
//! - **Parallel chunking is separate:** multi-threaded decode framing (JPEG
//!   sequential restart markers `DRI`/`RSTn`, AV1 tile grids, JXL groups, PNG
//!   decode segments) is an independent axis from single-stream tool
//!   complexity and is deferred to its own control.
//! - **Independent of [`ResourceLimits::threading`](crate::ResourceLimits::threading):**
//!   encoder thread count controls how encoding runs now, never the decoder-side
//!   complexity profile requested here.
//! - **Fail-closed:** checked `DecodeComplexity` targets must never be silently
//!   dropped to satisfy `ResourceLimits` (refuse with `LimitExceeded` or
//!   [`DecodeComplexityError::Unsupported`]).

use core::fmt;

use crate::capabilities::UnsupportedOperation;
use crate::error::{CategorizedError, ErrorCategory, RequestError};

/// Ordered target decoder complexity profile for an encode operation.
///
/// Orthogonal to encode [`Effort`](crate::encode::Effort),
/// [`Fidelity`](crate::encode::Fidelity),
/// [`with_prefer_streaming`](crate::encode::EncoderConfig::with_prefer_streaming),
/// and [`ResourceLimits::threading`](crate::ResourceLimits::threading).
///
/// Codecs with no heavier-than-default decode profile may combine
/// [`Normal`](Self::Normal) and [`Unconstrained`](Self::Unconstrained) onto a
/// single [`DecodeComplexityOption`] (and the default
/// [`EncoderConfig::try_with_decode_complexity`](crate::encode::EncoderConfig::try_with_decode_complexity)
/// accepts both as a no-op).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum DecodeComplexity {
    /// Aggressive decode-speed optimization prioritizing minimum decoder CPU
    /// and memory over compression ratio (e.g. SVT-AV1 `fast_decode 3`, JXL
    /// tier `4`, stored / filter-None PNG, WebP VP8 `filter_strength=0, segments=1`).
    Fastest,
    /// Significant decode speedup with modest file-size overhead (e.g. SVT-AV1
    /// `fast_decode 2`, JXL tier `2`, sequential baseline JPEG `SOF0`, WebP VP8
    /// `filter_strength=0`).
    Fast,
    /// Ordinary codec decode complexity — either a mild decode-speed profile
    /// (e.g. SVT-AV1 `fast_decode 1`, JXL tier `1`) or the codec's normal
    /// default combined with [`Unconstrained`](Self::Unconstrained).
    Normal,
    /// No decoder complexity restriction; maximize compression or fidelity
    /// freely (e.g. progressive JPEG, SVT-AV1 `fast_decode 0`, JXL tier `0`).
    #[default]
    Unconstrained,
}

impl DecodeComplexity {
    /// All defined tiers in fastest-to-unconstrained order.
    pub const ALL: &'static [Self] =
        &[Self::Fastest, Self::Fast, Self::Normal, Self::Unconstrained];

    /// Snap `self` to the closest supported option in `options` ("snap to most
    /// possible"):
    /// 1. Canonical exact match (`opt.tier() == self`) if present.
    /// 2. Explicit alias match (`opt.matches(self)`) if present.
    /// 3. Otherwise the fastest supported option whose representative tier is
    ///    `>= self` (for example `Fastest` snaps to `Fast` on JPEG rather than
    ///    dropping to `Unconstrained`).
    /// 4. Otherwise the slowest/highest available option (fallback when
    ///    `options` contains only faster tiers than `self`).
    #[must_use]
    pub fn snap_to_supported(
        self,
        options: &[DecodeComplexityOption],
    ) -> Option<&DecodeComplexityOption> {
        if let Some(canonical) = options.iter().find(|opt| opt.tier() == self) {
            return Some(canonical);
        }
        if let Some(aliased) = options.iter().find(|opt| opt.matches(self)) {
            return Some(aliased);
        }
        options
            .iter()
            .filter(|opt| opt.tier() >= self)
            .min_by_key(|opt| opt.tier())
            .or_else(|| options.iter().max_by_key(|opt| opt.tier()))
    }

    #[inline]
    const fn bit(self) -> u8 {
        match self {
            Self::Fastest => 1 << 0,
            Self::Fast => 1 << 1,
            Self::Normal => 1 << 2,
            Self::Unconstrained => 1 << 3,
        }
    }
}

/// Compact bitset of [`DecodeComplexity`] tiers that map onto a single
/// [`DecodeComplexityOption`] or collapsed operating point.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct DecodeComplexitySet(u8);

impl DecodeComplexitySet {
    /// Empty tier set.
    pub const EMPTY: Self = Self(0);
    /// Combined [`DecodeComplexity::Normal`] and [`DecodeComplexity::Unconstrained`].
    pub const NORMAL_AND_UNCONSTRAINED: Self =
        Self(DecodeComplexity::Normal.bit() | DecodeComplexity::Unconstrained.bit());
    /// All four tiers.
    pub const ALL: Self = Self(
        DecodeComplexity::Fastest.bit()
            | DecodeComplexity::Fast.bit()
            | DecodeComplexity::Normal.bit()
            | DecodeComplexity::Unconstrained.bit(),
    );

    /// Single-tier set.
    #[must_use]
    pub const fn from_tier(tier: DecodeComplexity) -> Self {
        Self(tier.bit())
    }

    /// Return a new set with `tier` included.
    #[must_use]
    pub const fn with(self, tier: DecodeComplexity) -> Self {
        Self(self.0 | tier.bit())
    }

    /// Union of two tier sets.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Whether `tier` is present in this set.
    #[must_use]
    pub const fn contains(self, tier: DecodeComplexity) -> bool {
        (self.0 & tier.bit()) != 0
    }

    /// Number of tiers in this set.
    #[must_use]
    pub const fn len(self) -> usize {
        self.0.count_ones() as usize
    }

    /// Whether this set contains no tiers.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Iterate over included tiers in fastest-to-unconstrained order.
    pub fn iter(self) -> impl Iterator<Item = DecodeComplexity> {
        DecodeComplexity::ALL
            .iter()
            .copied()
            .filter(move |&t| self.contains(t))
    }
}

/// A single distinct decode-complexity option advertised by a configured encoder.
///
/// Returned by
/// [`EncoderConfig::supported_decode_complexities`](crate::encode::EncoderConfig::supported_decode_complexities)
/// and
/// [`DynEncoderConfig::dyn_supported_decode_complexities`](crate::encode::DynEncoderConfig::dyn_supported_decode_complexities).
///
/// When a codec combines multiple tiers (such as [`DecodeComplexity::Normal`]
/// and [`DecodeComplexity::Unconstrained`] on JPEG/PNG/GIF/WebP), it emits ONE
/// `DecodeComplexityOption` whose [`aliases`](Self::aliases) set includes both
/// tiers — so UIs show only distinct options while callers passing either tier
/// know they resolve identically.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct DecodeComplexityOption {
    tier: DecodeComplexity,
    aliases: DecodeComplexitySet,
    label: &'static str,
    decode_cost: Option<f32>,
    native_level: Option<i32>,
}

impl DecodeComplexityOption {
    /// Reference decode cost anchor: baseline 8-bit 4:2:0 JPEG (`1.0`).
    pub const BASELINE_JPEG_COST: f32 = 1.0;

    /// Create an option represented by `tier` with a short human label.
    #[must_use]
    pub const fn new(tier: DecodeComplexity, label: &'static str) -> Self {
        Self {
            tier,
            aliases: DecodeComplexitySet::from_tier(tier),
            label,
            decode_cost: None,
            native_level: None,
        }
    }

    /// Default single option representing combined `Normal | Unconstrained`.
    #[must_use]
    pub const fn default_combined(label: &'static str) -> Self {
        Self {
            tier: DecodeComplexity::Unconstrained,
            aliases: DecodeComplexitySet::NORMAL_AND_UNCONSTRAINED,
            label,
            decode_cost: None,
            native_level: None,
        }
    }

    /// Mark another tier as collapsing to this exact same option.
    #[must_use]
    pub const fn with_alias(mut self, tier: DecodeComplexity) -> Self {
        self.aliases = self.aliases.with(tier);
        self
    }

    /// Replace the alias set (always retaining [`tier`](Self::tier)).
    #[must_use]
    pub const fn with_aliases(mut self, aliases: DecodeComplexitySet) -> Self {
        self.aliases = aliases.with(self.tier);
        self
    }

    /// Attach a coarse cross-codec single-core decode cost score relative to
    /// **baseline 8-bit 4:2:0 JPEG = `1.0`** (must be finite and `> 0.0`;
    /// invalid values normalize to `None` on insertion).
    ///
    /// Indicative single-core reference ratios (decoder- and content-dependent):
    /// stored PNG `~0.2`, baseline JPEG `1.0`, progressive JPEG `~1.5`,
    /// WebP VP8 `~1.3–2.2`, JXL `~3.0–7.5`, AVIF `~7.0–15.0`.
    #[must_use]
    pub const fn with_decode_cost(mut self, relative_to_baseline_jpeg: f32) -> Self {
        self.decode_cost =
            if relative_to_baseline_jpeg.is_finite() && relative_to_baseline_jpeg > 0.0 {
                Some(relative_to_baseline_jpeg)
            } else {
                None
            };
        self
    }

    /// Attach the codec-native integer fast-decode level (e.g. SVT-AV1
    /// `fast_decode` `0..=3` or JXL `faster_decoding` `0/1/2/4`).
    #[must_use]
    pub const fn with_native_level(mut self, level: i32) -> Self {
        self.native_level = Some(level);
        self
    }

    /// Representative [`DecodeComplexity`] tier for this option.
    #[must_use]
    pub const fn tier(&self) -> DecodeComplexity {
        self.tier
    }

    /// All [`DecodeComplexity`] tiers that collapse onto this option (always
    /// includes [`tier`](Self::tier)).
    #[must_use]
    pub const fn aliases(&self) -> DecodeComplexitySet {
        self.aliases
    }

    /// Whether `tier` selects this option (either directly or as an alias).
    #[must_use]
    pub const fn matches(&self, tier: DecodeComplexity) -> bool {
        self.aliases.contains(tier)
    }

    /// Short human-readable label (e.g. `"baseline SOF0"`, `"progressive"`, `"fast-decode 3"`).
    #[must_use]
    pub const fn label(&self) -> &'static str {
        self.label
    }

    /// Coarse cross-codec relative decode cost anchored to baseline 8-bit 4:2:0
    /// JPEG = `1.0`, or `None` if uncalibrated/invalid.
    #[must_use]
    pub fn decode_cost(&self) -> Option<f32> {
        self.decode_cost.filter(|c| c.is_finite() && *c > 0.0)
    }

    /// Codec-native fast-decode integer level, if applicable.
    #[must_use]
    pub const fn native_level(&self) -> Option<i32> {
        self.native_level
    }
}

/// Default single combined option (`Normal | Unconstrained`) returned when a
/// codec does not override [`EncoderConfig::supported_decode_complexities`](crate::encode::EncoderConfig::supported_decode_complexities).
pub(crate) static DEFAULT_DECODE_COMPLEXITY_OPTIONS: [DecodeComplexityOption; 1] =
    [DecodeComplexityOption::default_combined("default")];

/// Why a [`DecodeComplexity`] request was rejected by a configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DecodeComplexityError {
    /// This encoder does not support the requested [`DecodeComplexity`] tier.
    Unsupported,
}

impl fmt::Display for DecodeComplexityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => f.write_str("requested decode complexity tier is not supported"),
        }
    }
}

impl core::error::Error for DecodeComplexityError {}

impl CategorizedError for DecodeComplexityError {
    fn codec_name(&self) -> Option<&'static str> {
        None
    }

    fn category(&self) -> ErrorCategory {
        match self {
            Self::Unsupported => ErrorCategory::Request(RequestError::Unsupported(
                UnsupportedOperation::DecodeComplexity,
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordering_sets_options_and_error_category() {
        assert_eq!(DecodeComplexity::default(), DecodeComplexity::Unconstrained);
        assert!(DecodeComplexity::Fastest < DecodeComplexity::Fast);
        assert!(DecodeComplexity::Fast < DecodeComplexity::Normal);
        assert!(DecodeComplexity::Normal < DecodeComplexity::Unconstrained);

        let combined = DecodeComplexityOption::default_combined("progressive")
            .with_decode_cost(1.5)
            .with_native_level(0);
        assert!(combined.matches(DecodeComplexity::Normal));
        assert!(combined.matches(DecodeComplexity::Unconstrained));
        assert!(!combined.matches(DecodeComplexity::Fast));
        assert_eq!(combined.aliases().len(), 2);
        assert_eq!(combined.decode_cost(), Some(1.5));
        assert_eq!(combined.native_level(), Some(0));

        let invalid_cost =
            DecodeComplexityOption::new(DecodeComplexity::Fast, "bad").with_decode_cost(f32::NAN);
        assert_eq!(invalid_cost.decode_cost(), None);

        assert_eq!(
            DecodeComplexityError::Unsupported.category(),
            ErrorCategory::Request(RequestError::Unsupported(
                UnsupportedOperation::DecodeComplexity,
            ))
        );
    }
}
