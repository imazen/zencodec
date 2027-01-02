//! Compositional custom codec params, conflict resolution policies, geometry-aware
//! operating-point resolution, row-safe resolved-state deduplication, and
//! ordered fallback selection.
//!
//! # Four-phase lifecycle
//!
//! 1. **Configure (`try_with_*` / atomic `try_with_params`):** attach standard
//!    superset knobs (`Fidelity`, `Effort`, `DecodeComplexity`, `alpha_quality`,
//!    `prefer_streaming`), an optional erased [`CustomCodecParams`] patch, and a
//!    [`ConflictPolicy`] (`Strict`, `PreferStandard`, `PreferCustom`,
//!    `SnapToSupported`).
//! 2. **Resolve (`try_resolve_operating_point`):** the codec validates the
//!    combined configuration for [`ImageCharacteristics`], chooses its own
//!    snaps/resolutions (`effective_fidelity`, `effective_effort`,
//!    `effective_decode_complexity`, `resolved_custom`), computes a row-safe
//!    byte-identity [`resolved_fingerprint`](OperatingPoint::resolved_fingerprint),
//!    estimates [`decode_cost`](OperatingPoint::decode_cost) and
//!    [`relative_file_size`](OperatingPoint::relative_file_size), and logs every
//!    snap, clamp, override, or ignored knob in
//!    [`adjustments`](OperatingPoint::adjustments).
//! 3. **Consolidate & fallback (`enumerate_operating_points` /
//!    `select_encode_params`):** deduplicate only equal `Some(fingerprint)`
//!    points (never guessing when `None`), check [`ResourceLimits`] against
//!    [`ResourceEstimate`], inspect [`EncodePlan`] resequencing/buffering, and
//!    fall back cheaply with full transparency.
//! 4. **Execute (`job().plan_encode(decl)` → `encoder().encode(pixels)`):**
//!    enforce limits and input constraints fail-closed.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::fmt;
use core::panic::RefUnwindSafe;

use crate::capabilities::UnsupportedOperation;
use crate::decode_complexity::{DecodeComplexity, DecodeComplexityError};
use crate::effort::{Effort, EffortError};
use crate::encode_plan::{EncodeDeclaration, EncodePlan};
use crate::error::{CategorizedError, ErrorCategory, InvalidKind, RequestError};
use crate::estimate::{ComputeEnvironment, ImageCharacteristics, ResourceEstimate};
use crate::fidelity::{Fidelity, FidelityTargetError};
use crate::format::ImageFormat;
use crate::limits::{LimitExceeded, ResourceLimits};
use crate::traits::{
    BoxedError, DynEncodeJob, DynEncoderConfig, EncodeJob, EncodeParams, EncoderConfig,
};

// ===========================================================================
// Erased custom codec parameters & conflict resolution policy
// ===========================================================================

/// Type-erased codec-specific parameter patch carried inside [`EncodeParams`]
/// and optionally echoed back (post-resolution) on [`OperatingPoint::resolved_custom`].
///
/// Codecs define an immutable `Debug + PartialEq + Send + Sync + RefUnwindSafe + 'static`
/// params struct implementing this trait so callers can compose native codec
/// flags alongside standard superset knobs (`Fidelity`, `Effort`,
/// `DecodeComplexity`, `alpha_quality`, `prefer_streaming`) under an explicit
/// [`ConflictPolicy`], through both concrete and type-erased APIs.
///
/// Because [`EncodeParams`] and [`OperatingPoint`] store patches in an [`Arc`],
/// implementations must be immutable enough for shared value semantics and
/// [`dyn_eq`](Self::dyn_eq) must define a reflexive, symmetric, transitive
/// same-type equivalence relation.
pub trait CustomCodecParams: Any + Send + Sync + RefUnwindSafe + fmt::Debug {
    /// Target image format (or [`ImageFormat::Unknown`] for custom/format-independent codecs).
    fn format(&self) -> ImageFormat;

    /// Stable human-readable identifier for diagnostics and conflict messages
    /// (defaults to `core::any::type_name_of_val(self)`).
    fn type_name(&self) -> &'static str {
        core::any::type_name_of_val(self)
    }

    /// Value equality check against another `CustomCodecParams` instance.
    ///
    /// One-line implementation via [`custom_params_eq`]:
    /// `zencodec::encode::custom_params_eq(self, other)`
    fn dyn_eq(&self, other: &dyn CustomCodecParams) -> bool;
}

/// One-line helper for implementing [`CustomCodecParams::dyn_eq`] on any
/// `PartialEq + 'static` custom params type.
#[must_use]
pub fn custom_params_eq<P: CustomCodecParams + PartialEq + 'static>(
    this: &P,
    other: &dyn CustomCodecParams,
) -> bool {
    (other as &dyn Any).downcast_ref::<P>() == Some(this)
}

/// Winner chosen when a standard [`EncodeParams`] axis conflicts with a
/// codec-native [`CustomCodecParams`] or template pin under a [`ConflictPolicy`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConflictResolution {
    /// Keep the standard constraint; the custom/native pin was overridden.
    UseStandard,
    /// Keep the custom/native pin; the standard constraint was overridden.
    UseCustom,
}

/// How an encoder resolves conflicts, unsupported superset knobs, and
/// out-of-range effort/decode requests inside [`EncodeParams`].
///
/// Regardless of policy, every snap, clamp, override, or ignored knob MUST be
/// reported transparently in [`OperatingPoint::adjustments`].
///
/// [`ResourceLimits`] remains orthogonal and fail-closed under every policy:
/// memory/output-size fallback is always an explicit caller decision (for
/// example via [`enumerate_operating_points`] or [`select_encode_params`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ConflictPolicy {
    /// Reject any conflict, unsupported non-advisory superset knob (including
    /// `fidelity`, `effort`, `decode_complexity`, and `alpha_quality`),
    /// out-of-range level/tier, or foreign [`CustomCodecParams`] with an error.
    /// Safe default.
    ///
    /// Advisory hints (`prefer_streaming`) are never rejected under `Strict`
    /// and are logged as [`ResolutionAdjustment::IgnoredUnsupported`] if the
    /// codec has no streaming choice (use [`EncodeDeclaration`] /
    /// `into_row_encoder` for hard streaming requirements).
    #[default]
    Strict,
    /// Resolve conflicts between standard [`EncodeParams`] knobs and explicit
    /// template or [`CustomCodecParams`] pins in favor of the standard knobs
    /// (recording [`ResolutionAdjustment::CustomOverridden`]). Foreign
    /// [`CustomCodecParams`] and unsupported optional knobs are ignored and
    /// logged in [`OperatingPoint::adjustments`].
    PreferStandard,
    /// Resolve conflicts between standard [`EncodeParams`] knobs and explicit
    /// [`CustomCodecParams`] / native template pins in favor of the custom pins
    /// (recording [`ResolutionAdjustment::StandardOverridden`]). Foreign
    /// [`CustomCodecParams`] are still rejected with
    /// [`CustomParamsError::ForeignType`].
    PreferCustom,
    /// "Snap to most possible": clamp out-of-range [`Effort`] to the nearest /
    /// highest supported stop (e.g. `Fixed(1.5)` → `Fixed(1.0)`), snap
    /// unsupported [`DecodeComplexity`] to the closest supported tier via
    /// [`DecodeComplexity::snap_to_supported`] (e.g. `Fastest` → `Fast` rather
    /// than dropping to `Unconstrained`), ignore unsupported optional superset
    /// knobs / foreign custom params, and resolve standard-vs-custom overlap
    /// deterministically in favor of standard constraints — logging every
    /// adjustment in [`OperatingPoint::adjustments`].
    SnapToSupported,
}

impl ConflictPolicy {
    /// Resolve a detected conflict between a standard [`EncodeParams`] axis and
    /// a codec-native [`CustomCodecParams`] or template pin.
    ///
    /// Returns the winning side plus the matching [`ResolutionAdjustment`] to
    /// record on [`OperatingPoint`], or `Err(CustomParamsError::Conflict)`
    /// under [`ConflictPolicy::Strict`].
    pub fn resolve_conflict(
        self,
        axis: ResolutionAxis,
        custom_field: &'static str,
        detail: &'static str,
    ) -> Result<(ConflictResolution, ResolutionAdjustment), CustomParamsError> {
        match self {
            Self::Strict => Err(CustomParamsError::Conflict { axis, detail }),
            Self::PreferStandard | Self::SnapToSupported => Ok((
                ConflictResolution::UseStandard,
                ResolutionAdjustment::CustomOverridden {
                    axis,
                    field: custom_field,
                    detail,
                },
            )),
            Self::PreferCustom => Ok((
                ConflictResolution::UseCustom,
                ResolutionAdjustment::StandardOverridden { axis, detail },
            )),
        }
    }

    /// Extract a concrete [`CustomCodecParams`] payload of type `P` from
    /// `params`, enforcing this policy's foreign-type contract.
    ///
    /// - Matching type `P` → `Ok((Some(custom), None))`.
    /// - Absent custom payload → `Ok((None, None))`.
    /// - Foreign type under `Strict` / `PreferCustom` →
    ///   `Err(CustomParamsError::ForeignType)`.
    /// - Foreign type under `PreferStandard` / `SnapToSupported` →
    ///   `Ok((None, Some(ResolutionAdjustment::IgnoredForeignCustom { .. })))`.
    pub fn extract_custom<P: CustomCodecParams + 'static>(
        self,
        params: &EncodeParams,
    ) -> Result<(Option<&P>, Option<ResolutionAdjustment>), CustomParamsError> {
        let Some(raw) = params.custom() else {
            return Ok((None, None));
        };
        if let Some(typed) = (raw as &dyn Any).downcast_ref::<P>() {
            return Ok((Some(typed), None));
        }
        match self {
            Self::Strict | Self::PreferCustom => Err(CustomParamsError::ForeignType {
                actual_type: raw.type_name(),
            }),
            Self::PreferStandard | Self::SnapToSupported => Ok((
                None,
                Some(ResolutionAdjustment::IgnoredForeignCustom {
                    actual_type: raw.type_name(),
                }),
            )),
        }
    }
}

/// Which configuration axis was adjusted during operating-point resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ResolutionAxis {
    /// [`Fidelity`] target or coding mode.
    Fidelity,
    /// [`Effort`] request.
    Effort,
    /// [`DecodeComplexity`] tier.
    DecodeComplexity,
    /// Independent alpha quality.
    AlphaQuality,
    /// Streaming preference.
    Streaming,
    /// Codec-specific [`CustomCodecParams`] or native template pin.
    Custom,
}

/// Transparent record of a snap, clamp, conflict override, or ignored knob
/// applied during [`EncodeParams`] / [`OperatingPoint`] resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ResolutionAdjustment {
    /// A continuous, adaptive, or discrete request snapped onto a real codec stop.
    Snapped {
        axis: ResolutionAxis,
        detail: &'static str,
    },
    /// An out-of-range request was clamped to the nearest/most possible supported bound.
    Clamped {
        axis: ResolutionAxis,
        detail: &'static str,
    },
    /// A standard [`EncodeParams`] knob was overridden by an explicit native/custom pin
    /// (under [`ConflictPolicy::PreferCustom`] or [`ConflictPolicy::SnapToSupported`]).
    StandardOverridden {
        axis: ResolutionAxis,
        detail: &'static str,
    },
    /// An explicit [`CustomCodecParams`] or native template pin was overridden by a
    /// standard knob (under [`ConflictPolicy::PreferStandard`] or [`ConflictPolicy::SnapToSupported`]).
    CustomOverridden {
        axis: ResolutionAxis,
        field: &'static str,
        detail: &'static str,
    },
    /// An optional superset knob not supported by this codec/mode was ignored.
    IgnoredUnsupported {
        axis: ResolutionAxis,
        detail: &'static str,
    },
    /// A [`CustomCodecParams`] payload belonging to a different codec was ignored.
    IgnoredForeignCustom { actual_type: &'static str },
}

impl ResolutionAdjustment {
    /// The primary [`ResolutionAxis`] affected by this adjustment.
    #[must_use]
    pub const fn axis(&self) -> Option<ResolutionAxis> {
        match self {
            Self::Snapped { axis, .. }
            | Self::Clamped { axis, .. }
            | Self::StandardOverridden { axis, .. }
            | Self::CustomOverridden { axis, .. }
            | Self::IgnoredUnsupported { axis, .. } => Some(*axis),
            Self::IgnoredForeignCustom { .. } => Some(ResolutionAxis::Custom),
        }
    }
}

impl fmt::Display for ResolutionAdjustment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Snapped { axis, detail } => write!(f, "snapped {axis:?}: {detail}"),
            Self::Clamped { axis, detail } => write!(f, "clamped {axis:?}: {detail}"),
            Self::StandardOverridden { axis, detail } => {
                write!(f, "standard {axis:?} overridden: {detail}")
            }
            Self::CustomOverridden {
                axis,
                field,
                detail,
            } => {
                write!(f, "custom field `{field}` ({axis:?}) overridden: {detail}")
            }
            Self::IgnoredUnsupported { axis, detail } => {
                write!(f, "ignored unsupported {axis:?}: {detail}")
            }
            Self::IgnoredForeignCustom { actual_type } => {
                write!(f, "ignored foreign custom codec params `{actual_type}`")
            }
        }
    }
}

/// Error returned when a [`CustomCodecParams`] payload cannot be accepted by
/// the target encoder under the active [`ConflictPolicy`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CustomParamsError {
    /// The encoder does not recognize or support the attached [`CustomCodecParams`] type.
    ForeignType { actual_type: &'static str },
    /// A custom parameter conflicted with a standard knob or native constraint.
    Conflict {
        axis: ResolutionAxis,
        detail: &'static str,
    },
}

impl fmt::Display for CustomParamsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ForeignType { actual_type } => {
                write!(f, "unsupported custom codec params type `{actual_type}`")
            }
            Self::Conflict { axis, detail } => {
                write!(f, "custom codec params conflict on {axis:?}: {detail}")
            }
        }
    }
}

impl core::error::Error for CustomParamsError {}

impl CategorizedError for CustomParamsError {
    fn codec_name(&self) -> Option<&'static str> {
        None
    }

    fn category(&self) -> ErrorCategory {
        match self {
            Self::ForeignType { .. } => ErrorCategory::Request(RequestError::Unsupported(
                UnsupportedOperation::EncodePolicy,
            )),
            Self::Conflict { .. } => {
                ErrorCategory::Request(RequestError::Invalid(InvalidKind::Parameters))
            }
        }
    }
}

/// Structured error returned when applying or resolving [`EncodeParams`] on an
/// [`EncoderConfig`] or [`DynEncoderConfig`].
///
/// Preserves typed standard failures (`Fidelity`, `Effort`, `DecodeComplexity`,
/// `Custom`) so callers can match and recover cleanly without downcasting
/// [`BoxedError`], while retaining [`Codec`](Self::Codec) for codec-specific
/// validation or resolution failures.
#[derive(Debug)]
#[non_exhaustive]
pub enum EncodeParamsError {
    /// Checked [`Fidelity`] target failed validation or was unsupported/substituted.
    Fidelity(FidelityTargetError),
    /// Checked [`Effort`] request failed validation or was unsupported.
    Effort(EffortError),
    /// Checked [`DecodeComplexity`] tier was unsupported.
    DecodeComplexity(DecodeComplexityError),
    /// [`CustomCodecParams`] or [`ConflictPolicy`] conflict / foreign type.
    Custom(CustomParamsError),
    /// A standard superset knob (such as `alpha_quality`) is not supported by
    /// this encoder under [`ConflictPolicy::Strict`].
    UnsupportedKnob {
        /// Axis that the encoder does not support.
        axis: ResolutionAxis,
        /// Short static explanation.
        detail: &'static str,
    },
    /// A standard superset knob value was invalid (e.g. `NaN` or out-of-range
    /// `alpha_quality`).
    InvalidValue {
        /// Axis with the invalid value.
        axis: ResolutionAxis,
        /// Short static explanation.
        detail: &'static str,
    },
    /// Codec-specific failure during parameter application or operating-point resolution.
    Codec(BoxedError),
}

impl fmt::Display for EncodeParamsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fidelity(e) => write!(f, "{e}"),
            Self::Effort(e) => write!(f, "{e}"),
            Self::DecodeComplexity(e) => write!(f, "{e}"),
            Self::Custom(e) => write!(f, "{e}"),
            Self::UnsupportedKnob { axis, detail } => {
                write!(f, "unsupported encode knob on {axis:?}: {detail}")
            }
            Self::InvalidValue { axis, detail } => {
                write!(f, "invalid encode parameter on {axis:?}: {detail}")
            }
            Self::Codec(e) => write!(f, "{e}"),
        }
    }
}

impl core::error::Error for EncodeParamsError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Fidelity(e) => Some(e),
            Self::Effort(e) => Some(e),
            Self::DecodeComplexity(e) => Some(e),
            Self::Custom(e) => Some(e),
            Self::UnsupportedKnob { .. } | Self::InvalidValue { .. } => None,
            Self::Codec(e) => Some(e.as_ref()),
        }
    }
}

impl CategorizedError for EncodeParamsError {
    fn codec_name(&self) -> Option<&'static str> {
        None
    }

    fn category(&self) -> ErrorCategory {
        match self {
            Self::Fidelity(FidelityTargetError::NonFinite) | Self::InvalidValue { .. } => {
                ErrorCategory::Request(RequestError::Invalid(InvalidKind::Parameters))
            }
            Self::Fidelity(
                FidelityTargetError::Unreported | FidelityTargetError::Substituted { .. },
            )
            | Self::UnsupportedKnob { .. } => ErrorCategory::Request(RequestError::Unsupported(
                UnsupportedOperation::EncodePolicy,
            )),
            Self::Effort(e) => e.category(),
            Self::DecodeComplexity(e) => e.category(),
            Self::Custom(e) => e.category(),
            Self::Codec(e) => {
                if let Some(&op) = e.downcast_ref::<UnsupportedOperation>() {
                    ErrorCategory::Request(RequestError::Unsupported(op))
                } else {
                    ErrorCategory::Request(RequestError::Invalid(InvalidKind::Parameters))
                }
            }
        }
    }
}

impl From<FidelityTargetError> for EncodeParamsError {
    fn from(err: FidelityTargetError) -> Self {
        Self::Fidelity(err)
    }
}

impl From<EffortError> for EncodeParamsError {
    fn from(err: EffortError) -> Self {
        Self::Effort(err)
    }
}

impl From<DecodeComplexityError> for EncodeParamsError {
    fn from(err: DecodeComplexityError) -> Self {
        Self::DecodeComplexity(err)
    }
}

impl From<CustomParamsError> for EncodeParamsError {
    fn from(err: CustomParamsError) -> Self {
        Self::Custom(err)
    }
}

impl From<BoxedError> for EncodeParamsError {
    fn from(err: BoxedError) -> Self {
        Self::Codec(err)
    }
}

// ===========================================================================
// OperatingPoint
// ===========================================================================

/// Resolved fidelity, effort, decode-complexity, and custom-config operating
/// point for a specific configuration and [`ImageCharacteristics`].
///
/// # Row-safe resolved-state deduplication
///
/// [`resolved_fingerprint`](Self::resolved_fingerprint) is `Option<u64>` and
/// defaults to **`None`** (never deduplicate). Codecs populate `Some(fp)` ONLY
/// by running the **exact same resolver** the encoder executes — hashing all
/// output-affecting resolved state (coding mode, snapped fidelity/quantizer,
/// snapped effort, active decode tools, pixel-path/chroma/bit-depth knobs, and
/// active custom flags). Equal `Some(fp)` is a byte-identity claim for the same
/// input image and job scope; whenever any output-affecting flag is unmodeled
/// or input-dependent (`Auto`), return `None`.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct OperatingPoint {
    resolved_fingerprint: Option<u64>,
    requested_fidelity: Option<Fidelity>,
    effective_fidelity: Option<Fidelity>,
    requested_effort: Option<Effort>,
    effective_effort: Option<Effort>,
    effective_native_effort: Option<i32>,
    requested_decode_complexity: Option<DecodeComplexity>,
    effective_decode_complexity: DecodeComplexity,
    effective_decode_level: Option<i32>,
    decode_cost: Option<f32>,
    relative_file_size: Option<f32>,
    resolved_custom: Option<Arc<dyn CustomCodecParams>>,
    adjustments: Vec<ResolutionAdjustment>,
    input_spec: Option<zenpixels::FormatSpec<'static>>,
}

impl PartialEq for OperatingPoint {
    fn eq(&self, other: &Self) -> bool {
        let custom_eq = match (&self.resolved_custom, &other.resolved_custom) {
            (None, None) => true,
            (Some(a), Some(b)) => a.dyn_eq(b.as_ref()),
            _ => false,
        };
        self.resolved_fingerprint == other.resolved_fingerprint
            && self.requested_fidelity == other.requested_fidelity
            && self.effective_fidelity == other.effective_fidelity
            && self.requested_effort == other.requested_effort
            && self.effective_effort == other.effective_effort
            && self.effective_native_effort == other.effective_native_effort
            && self.requested_decode_complexity == other.requested_decode_complexity
            && self.effective_decode_complexity == other.effective_decode_complexity
            && self.effective_decode_level == other.effective_decode_level
            && self.decode_cost == other.decode_cost
            && self.relative_file_size == other.relative_file_size
            && custom_eq
            && self.adjustments == other.adjustments
            && self.input_spec == other.input_spec
    }
}

impl OperatingPoint {
    /// Construct a resolved operating point with `resolved_fingerprint = None`
    /// (row-safe: never falsely merges) and the effective [`DecodeComplexity`].
    #[must_use]
    pub const fn new(effective_decode_complexity: DecodeComplexity) -> Self {
        Self {
            resolved_fingerprint: None,
            requested_fidelity: None,
            effective_fidelity: None,
            requested_effort: None,
            effective_effort: None,
            effective_native_effort: None,
            requested_decode_complexity: None,
            effective_decode_complexity,
            effective_decode_level: None,
            decode_cost: None,
            relative_file_size: None,
            resolved_custom: None,
            adjustments: Vec::new(),
            input_spec: None,
        }
    }

    /// Attach a byte-identity resolved-state fingerprint computed through the
    /// codec's actual encoder resolver (`None` means do not deduplicate).
    #[must_use]
    pub const fn with_resolved_fingerprint(mut self, fingerprint: u64) -> Self {
        self.resolved_fingerprint = Some(fingerprint);
        self
    }

    /// Record the requested [`Fidelity`], if any.
    #[must_use]
    pub const fn with_requested_fidelity(mut self, fidelity: Fidelity) -> Self {
        self.requested_fidelity = Some(fidelity);
        self
    }

    /// Record the actual snapped/resolved [`Fidelity`] (for example
    /// `Fidelity::codec_quality(q)` or `Fidelity::Lossless`).
    #[must_use]
    pub const fn with_effective_fidelity(mut self, fidelity: Fidelity) -> Self {
        self.effective_fidelity = Some(fidelity);
        self
    }

    /// Record the configured [`Effort`] request, if any.
    #[must_use]
    pub const fn with_requested_effort(mut self, effort: Effort) -> Self {
        self.requested_effort = Some(effort);
        self
    }

    /// Record the actual snapped/simplified [`Effort`] variant for the target
    /// image (for example `Fixed(0.63)` → `Fixed(0.5)`, or `Adaptive(0.5)` on a
    /// large image → `Fixed(0.0)`).
    #[must_use]
    pub const fn with_effective_effort(mut self, effort: Effort) -> Self {
        self.effective_effort = Some(effort);
        self
    }

    /// Record the resolved codec-native integer effort for the target image.
    #[must_use]
    pub const fn with_effective_native_effort(mut self, native_effort: i32) -> Self {
        self.effective_native_effort = Some(native_effort);
        self
    }

    /// Record the explicitly requested [`DecodeComplexity`] tier (before
    /// combining or snapping).
    #[must_use]
    pub const fn with_requested_decode_complexity(mut self, tier: DecodeComplexity) -> Self {
        self.requested_decode_complexity = Some(tier);
        self
    }

    /// Record the codec-native integer fast-decode level, if applicable.
    #[must_use]
    pub const fn with_effective_decode_level(mut self, level: i32) -> Self {
        self.effective_decode_level = Some(level);
        self
    }

    /// Attach a coarse cross-codec single-core decode cost multiplier anchored
    /// to **baseline 8-bit 4:2:0 JPEG = `1.0`** (must be finite and `> 0.0`;
    /// invalid values normalize to `None` on insertion).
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

    /// Attach a rough relative file-size multiplier anchored to **`1.0` = this
    /// codec's normal/default operating point in the same coding mode and
    /// fidelity** (must be finite and `> 0.0`; invalid values normalize to
    /// `None` on insertion; e.g. `0.94` ≈ 6% smaller, `1.07` ≈ 7% larger).
    #[must_use]
    pub const fn with_relative_file_size(mut self, multiplier: f32) -> Self {
        self.relative_file_size = if multiplier.is_finite() && multiplier > 0.0 {
            Some(multiplier)
        } else {
            None
        };
        self
    }

    /// Attach the post-resolution codec-specific [`CustomCodecParams`] so
    /// callers can inspect exact effective native flags or feed them back in.
    #[must_use]
    pub fn with_resolved_custom<P: CustomCodecParams + 'static>(mut self, custom: P) -> Self {
        self.resolved_custom = Some(Arc::new(custom));
        self
    }

    /// Attach an already-shared post-resolution [`CustomCodecParams`].
    #[must_use]
    pub fn with_resolved_custom_arc(mut self, custom: Arc<dyn CustomCodecParams>) -> Self {
        self.resolved_custom = Some(custom);
        self
    }

    /// Record one transparent [`ResolutionAdjustment`].
    #[must_use]
    pub fn with_adjustment(mut self, adjustment: ResolutionAdjustment) -> Self {
        self.adjustments.push(adjustment);
        self
    }

    /// Replace all recorded [`ResolutionAdjustment`]s.
    #[must_use]
    pub fn with_adjustments(mut self, adjustments: Vec<ResolutionAdjustment>) -> Self {
        self.adjustments = adjustments;
        self
    }

    /// Attach the resolved encoder [`FormatSpec`](zenpixels::FormatSpec) describing
    /// the pixel formats this operating point natively accepts without conversion.
    #[must_use]
    pub fn with_input_spec(mut self, spec: zenpixels::FormatSpec<'static>) -> Self {
        self.input_spec = Some(spec);
        self
    }

    /// Resolved encoder [`FormatSpec`](zenpixels::FormatSpec) for this operating point,
    /// if populated.
    #[must_use]
    pub const fn input_spec(&self) -> Option<&zenpixels::FormatSpec<'static>> {
        self.input_spec.as_ref()
    }

    /// Row-safe byte-identity resolved-state fingerprint, or `None` when the
    /// codec does not certify byte-identity deduplication for this config.
    #[must_use]
    pub const fn resolved_fingerprint(&self) -> Option<u64> {
        self.resolved_fingerprint
    }

    /// Whether `self` and `other` are certified to collapse onto byte-identical
    /// resolved encoder state within the **same codec, image, and job context**.
    ///
    /// Independent codecs may reuse the same numeric fingerprint values, so
    /// never compare fingerprints across different codecs or images. Returns
    /// `false` if either side has `resolved_fingerprint() == None`.
    #[must_use]
    pub fn collapses_with(&self, other: &Self) -> bool {
        matches!(
            (self.resolved_fingerprint, other.resolved_fingerprint),
            (Some(a), Some(b)) if a == b
        )
    }

    /// Requested [`Fidelity`], if any.
    #[must_use]
    pub const fn requested_fidelity(&self) -> Option<Fidelity> {
        self.requested_fidelity
    }

    /// Actual snapped/resolved [`Fidelity`], if reported.
    #[must_use]
    pub const fn effective_fidelity(&self) -> Option<Fidelity> {
        self.effective_fidelity
    }

    /// Configured [`Effort`] request, if any.
    #[must_use]
    pub const fn requested_effort(&self) -> Option<Effort> {
        self.requested_effort
    }

    /// Actual snapped/simplified [`Effort`] variant for the queried image.
    #[must_use]
    pub const fn effective_effort(&self) -> Option<Effort> {
        self.effective_effort
    }

    /// Resolved codec-native effort integer for the queried image, if applicable.
    #[must_use]
    pub const fn effective_native_effort(&self) -> Option<i32> {
        self.effective_native_effort
    }

    /// Explicitly requested [`DecodeComplexity`] tier before combining/snapping,
    /// or `None` if the caller did not specify a decode-complexity override.
    #[must_use]
    pub const fn requested_decode_complexity(&self) -> Option<DecodeComplexity> {
        self.requested_decode_complexity
    }

    /// Effective [`DecodeComplexity`] tier applied for the queried image.
    #[must_use]
    pub const fn effective_decode_complexity(&self) -> DecodeComplexity {
        self.effective_decode_complexity
    }

    /// Codec-native fast-decode integer level, if applicable.
    #[must_use]
    pub const fn effective_decode_level(&self) -> Option<i32> {
        self.effective_decode_level
    }

    /// Coarse cross-codec relative decode cost anchored to baseline 8-bit 4:2:0
    /// JPEG = `1.0`, or `None` if uncalibrated/invalid.
    #[must_use]
    pub fn decode_cost(&self) -> Option<f32> {
        self.decode_cost.filter(|c| c.is_finite() && *c > 0.0)
    }

    /// Rough relative file-size multiplier anchored to `1.0` = this codec's
    /// normal/default operating point at the same fidelity/mode, or `None` if
    /// uncalibrated/invalid.
    #[must_use]
    pub fn relative_file_size(&self) -> Option<f32> {
        self.relative_file_size
            .filter(|m| m.is_finite() && *m > 0.0)
    }

    /// Post-resolution erased [`CustomCodecParams`], if reported by the codec.
    #[must_use]
    pub fn resolved_custom(&self) -> Option<&dyn CustomCodecParams> {
        self.resolved_custom.as_deref()
    }

    /// Post-resolution shared [`Arc<dyn CustomCodecParams>`], if reported by
    /// the codec, so type-erased routers can replay the resolved custom patch
    /// into [`EncodeParams::with_custom_arc`] without knowing the concrete type.
    #[must_use]
    pub fn resolved_custom_arc(&self) -> Option<&Arc<dyn CustomCodecParams>> {
        self.resolved_custom.as_ref()
    }

    /// Materialize this resolved operating point back onto `base` as a concrete
    /// [`EncodeParams`] suitable for passing directly into
    /// [`DynEncoderConfig::dyn_job_with`] or [`EncoderConfig::try_with_params`].
    ///
    /// Preserves `base`'s `alpha_quality` and `prefer_streaming`, replaces
    /// `fidelity` / `effort` / `decode_complexity` with this point's effective
    /// values (dropping any shadowed legacy `generic_effort` when
    /// `effective_effort` is present), and attaches
    /// [`resolved_custom_arc`](Self::resolved_custom_arc) when present.
    ///
    /// When [`resolved_custom_arc`](Self::resolved_custom_arc) is present and
    /// `base.conflict_policy()` is [`ConflictPolicy::Strict`], the returned
    /// params use [`ConflictPolicy::PreferCustom`] so the codec's own frozen
    /// resolved custom cell takes precedence over any rounded standard summary
    /// without self-conflicting, while still failing closed on foreign codecs
    /// and unsupported fidelity/effort/decode axes.
    #[must_use]
    pub fn apply_to_params(&self, base: &EncodeParams) -> EncodeParams {
        let replay_policy =
            if self.resolved_custom.is_some() && base.conflict_policy() == ConflictPolicy::Strict {
                ConflictPolicy::PreferCustom
            } else {
                base.conflict_policy()
            };
        let mut out = EncodeParams::new().with_conflict_policy(replay_policy);
        if let Some(fidelity) = self.effective_fidelity.or_else(|| base.fidelity()) {
            out = out.with_fidelity(fidelity);
        }
        if let Some(effort) = self.effective_effort {
            out = out.with_effort(effort);
        } else if let Some(effort) = base.effort() {
            out = out.with_effort(effort);
        } else if let Some(generic) = base.generic_effort() {
            out = out.with_generic_effort(generic);
        }
        out = out.with_decode_complexity(self.effective_decode_complexity);
        if let Some(alpha_q) = base.alpha_quality() {
            out = out.with_alpha_quality(alpha_q);
        }
        if let Some(prefer) = base.prefer_streaming() {
            out = out.with_prefer_streaming(prefer);
        }
        if let Some(custom) = self.resolved_custom.as_ref().or_else(|| base.custom_arc()) {
            out = out.with_custom_arc(Arc::clone(custom));
        }
        out
    }

    /// Downcast [`resolved_custom`](Self::resolved_custom) to a concrete codec
    /// params type `P`.
    #[must_use]
    pub fn resolved_custom_as<P: CustomCodecParams + 'static>(&self) -> Option<&P> {
        self.resolved_custom
            .as_deref()
            .and_then(|c| (c as &dyn Any).downcast_ref::<P>())
    }

    /// All snaps, clamps, overrides, and ignored knobs recorded while resolving
    /// this operating point (empty iff exact match with zero adjustments).
    #[must_use]
    pub fn adjustments(&self) -> &[ResolutionAdjustment] {
        &self.adjustments
    }

    /// `true` when resolution required zero snaps, clamps, overrides, or ignored knobs.
    #[must_use]
    pub fn is_exact(&self) -> bool {
        self.adjustments.is_empty()
    }
}

// ===========================================================================
// OperatingPointCandidate, Enumeration & Ordered Fallback Selection
// ===========================================================================

/// One deduplicated `(Effort, DecodeComplexity)` operating point evaluated
/// against an image, compute environment, optional [`ResourceLimits`], and
/// optional [`EncodeDeclaration`] plan.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct OperatingPointCandidate {
    effort: Option<Effort>,
    decode_complexity: DecodeComplexity,
    collapsed_pairs: Vec<(Option<Effort>, DecodeComplexity)>,
    operating_point: OperatingPoint,
    estimate: ResourceEstimate,
    limit_check: Result<(), LimitExceeded>,
    memory_limit_verified: bool,
    plan: Option<Result<EncodePlan, Arc<dyn core::error::Error + Send + Sync + 'static>>>,
}

impl OperatingPointCandidate {
    /// Representative [`Effort`] for this operating point (`None` when the
    /// codec advertised no effort steps and kept its template default).
    #[must_use]
    pub const fn effort(&self) -> Option<Effort> {
        self.effort
    }

    /// Representative [`DecodeComplexity`] tier for this operating point.
    #[must_use]
    pub const fn decode_complexity(&self) -> DecodeComplexity {
        self.decode_complexity
    }

    /// Representative `(effort, decode_complexity)` requests from the enumerated
    /// option grid that collapsed onto this operating point with both equal
    /// `Some(resolved_fingerprint)` and interchangeable limit/plan outcomes.
    ///
    /// Note that individual [`DecodeComplexityOption`](crate::encode::DecodeComplexityOption)
    /// entries already carry their own [`aliases`](crate::encode::DecodeComplexityOption::aliases)
    /// (for example `Normal | Unconstrained`).
    #[must_use]
    pub fn collapsed_pairs(&self) -> &[(Option<Effort>, DecodeComplexity)] {
        &self.collapsed_pairs
    }

    /// Resolved [`OperatingPoint`] (`resolved_fingerprint`, snapped axes,
    /// `decode_cost`, `relative_file_size`, `resolved_custom`, `adjustments`).
    #[must_use]
    pub const fn operating_point(&self) -> &OperatingPoint {
        &self.operating_point
    }

    /// Resource estimate for encoding `image` on `compute` at this point.
    #[must_use]
    pub const fn estimate(&self) -> &ResourceEstimate {
        &self.estimate
    }

    /// Result of checking `ResourceLimits` (dimensions, frames, total pixels,
    /// and estimated peak memory when known) for this operating point.
    pub fn limit_check(&self) -> Result<(), &LimitExceeded> {
        match &self.limit_check {
            Ok(()) => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// Whether any requested `ResourceLimits::max_memory_bytes` cap was actually
    /// checked against a codec-supplied peak-memory estimate.
    ///
    /// Returns `true` when no `max_memory_bytes` cap was supplied OR when the
    /// codec supplied a memory estimate (checked by [`limit_check`](Self::limit_check)).
    /// Returns `false` when a finite `max_memory_bytes` cap was requested but
    /// the codec returned an unknown peak-memory estimate (`None`).
    #[must_use]
    pub const fn memory_limit_verified(&self) -> bool {
        self.memory_limit_verified
    }

    /// Optional [`EncodePlan`] result when an [`EncodeDeclaration`] was
    /// supplied and the codec supports `plan_encode` (`None` if no declaration
    /// was supplied or the codec returned [`UnsupportedOperation::EncodePlanning`]).
    ///
    /// Inspect `plan.retention`, `plan.timing`, and `plan.input` to detect
    /// buffering/resequencing changes across operating points.
    pub fn plan(
        &self,
    ) -> Option<Result<&EncodePlan, &(dyn core::error::Error + Send + Sync + 'static)>> {
        self.plan.as_ref().map(|res| match res {
            Ok(plan) => Ok(plan),
            Err(err) => Err(err.as_ref()),
        })
    }

    /// Whether this operating point passed both the [`ResourceLimits`] check
    /// and any [`EncodePlan`] admission check.
    ///
    /// Note: when a finite `max_memory_bytes` cap was requested and the codec
    /// returned an unknown memory estimate, `fits_limits()` may still be `true`
    /// while [`memory_limit_verified`](Self::memory_limit_verified) is `false`.
    #[must_use]
    pub fn fits_limits(&self) -> bool {
        self.limit_check.is_ok() && !matches!(self.plan, Some(Err(_)))
    }
}

/// Which stage rejected an entry during [`select_encode_params`] /
/// [`select_dyn_encode_params`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ParamsRejectionStage {
    /// Failed [`EncoderConfig::try_with_params`] admission or policy check.
    Apply,
    /// Failed operating-point resolution.
    Resolve,
    /// Failed resource estimation.
    Estimate,
    /// Exceeded [`ResourceLimits`] (dimensions, frames, total pixels, or memory).
    Limits,
    /// Failed [`EncodeDeclaration`] validation or [`EncodeJob::plan_encode`].
    Plan,
}

/// One rejected entry in an ordered [`select_encode_params`] /
/// [`select_dyn_encode_params`] fallback list.
#[derive(Debug)]
#[non_exhaustive]
pub struct ParamsRejection {
    /// Zero-based index in the caller's preference slice.
    pub index: usize,
    /// Which preflight stage rejected this candidate.
    pub stage: ParamsRejectionStage,
    /// Why this candidate was rejected.
    pub reason: BoxedError,
}

impl ParamsRejection {
    /// Downcast [`reason`](Self::reason) to [`EncodeParamsError`] if this
    /// rejection came from parameter admission, resolution, or estimation.
    #[must_use]
    pub fn encode_params_error(&self) -> Option<&EncodeParamsError> {
        self.reason.downcast_ref::<EncodeParamsError>()
    }

    /// Downcast [`reason`](Self::reason) to [`LimitExceeded`] if this
    /// rejection came from [`ParamsRejectionStage::Limits`].
    #[must_use]
    pub fn limit_exceeded(&self) -> Option<&LimitExceeded> {
        self.reason.downcast_ref::<LimitExceeded>()
    }
}

/// Winning result from [`select_encode_params`] or [`select_dyn_encode_params`],
/// carrying the winning preference index, the configured encoder, the evaluated
/// [`OperatingPointCandidate`], and every [`ParamsRejection`] from skipped
/// earlier preferences.
#[non_exhaustive]
pub struct ParamsSelection<C> {
    index: usize,
    config: C,
    candidate: OperatingPointCandidate,
    prior_rejections: Vec<ParamsRejection>,
}

impl<C> fmt::Debug for ParamsSelection<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParamsSelection")
            .field("index", &self.index)
            .field("candidate", &self.candidate)
            .field("prior_rejections", &self.prior_rejections)
            .finish_non_exhaustive()
    }
}

impl<C> ParamsSelection<C> {
    /// Zero-based index of the winning [`EncodeParams`] in the preference slice.
    #[must_use]
    pub const fn index(&self) -> usize {
        self.index
    }

    /// Configured encoder for the winning preference.
    #[must_use]
    pub const fn config(&self) -> &C {
        &self.config
    }

    /// Consume this selection and take ownership of the configured encoder.
    #[must_use]
    pub fn into_config(self) -> C {
        self.config
    }

    /// Evaluated [`OperatingPointCandidate`] for the winning preference.
    #[must_use]
    pub const fn candidate(&self) -> &OperatingPointCandidate {
        &self.candidate
    }

    /// Resolved [`OperatingPoint`] for the winning preference.
    #[must_use]
    pub const fn operating_point(&self) -> &OperatingPoint {
        self.candidate.operating_point()
    }

    /// Rejections recorded for earlier preferences before this one was selected.
    #[must_use]
    pub fn prior_rejections(&self) -> &[ParamsRejection] {
        &self.prior_rejections
    }

    /// Consume this selection into `(index, config, candidate, prior_rejections)`.
    #[must_use]
    pub fn into_parts(self) -> (usize, C, OperatingPointCandidate, Vec<ParamsRejection>) {
        (
            self.index,
            self.config,
            self.candidate,
            self.prior_rejections,
        )
    }
}

impl ParamsSelection<Option<Box<dyn DynEncoderConfig>>> {
    /// Already-configured boxed [`DynEncoderConfig`] for the winning preference
    /// (`Some` for every [`EncoderConfig`] via blanket impl and any handwritten
    /// [`DynEncoderConfig`] that implements [`DynEncoderConfig::dyn_with_params`]).
    #[must_use]
    pub fn configured(&self) -> Option<&dyn DynEncoderConfig> {
        self.config.as_deref()
    }

    /// Consume this selection and take the already-configured boxed
    /// [`DynEncoderConfig`], if available.
    #[must_use]
    pub fn into_configured(self) -> Option<Box<dyn DynEncoderConfig>> {
        self.config
    }

    /// Create a [`DynEncodeJob`] for the winning preference without re-applying
    /// parameters when [`configured`](Self::configured) is `Some`; falls back
    /// to `fallback.dyn_job_with(selected_params)` only for handwritten
    /// [`DynEncoderConfig`] implementations that omit `dyn_with_params`.
    pub fn into_job(
        self,
        fallback: &dyn DynEncoderConfig,
        selected_params: &EncodeParams,
    ) -> Result<Box<dyn DynEncodeJob>, EncodeParamsError> {
        if let Some(cfg) = self.config {
            Ok(cfg.dyn_job())
        } else {
            fallback.dyn_job_with(selected_params)
        }
    }
}

/// Failure when every entry in an ordered [`EncodeParams`] preference list was
/// rejected (or the list was empty).
#[derive(Debug)]
#[non_exhaustive]
pub enum ParamsSelectionError {
    /// Preference slice was empty.
    Empty,
    /// Every candidate failed admission, resolution, limits, or planning.
    Rejected(Vec<ParamsRejection>),
}

impl fmt::Display for ParamsSelectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("encode params preference list is empty"),
            Self::Rejected(list) => write!(
                f,
                "all {} encode params preferences were rejected",
                list.len()
            ),
        }
    }
}

impl core::error::Error for ParamsSelectionError {}

fn check_image_limits(
    limits: Option<&ResourceLimits>,
    image: &ImageCharacteristics,
) -> Result<(), LimitExceeded> {
    let Some(lim) = limits else {
        return Ok(());
    };
    lim.check_dimensions(image.width(), image.height())?;
    lim.check_frames(image.frame_count())?;
    if let Some(max_total) = lim.max_total_pixels {
        let total_u128 =
            (image.width() as u128) * (image.height() as u128) * (image.frame_count() as u128);
        if total_u128 > max_total as u128 {
            return Err(LimitExceeded::TotalPixels {
                actual: total_u128.min(u64::MAX as u128) as u64,
                max: max_total,
            });
        }
    }
    Ok(())
}

fn check_memory_limit(
    limits: Option<&ResourceLimits>,
    estimate: &ResourceEstimate,
) -> (Result<(), LimitExceeded>, bool) {
    let Some(lim) = limits else {
        return (Ok(()), true);
    };
    // Only a worst-case upper bound (`peak_memory_bytes_max`) verifies a finite
    // memory cap; a typical estimate (`peak_memory_bytes_est`) still screens
    // `limit_check` as advisory preflight, while `memory_limit_verified` stays
    // `false`.
    let mem_verified = lim.max_memory_bytes.is_none() || estimate.peak_memory_bytes_max().is_some();
    if let Some(mem) = estimate
        .peak_memory_bytes_max()
        .or_else(|| estimate.peak_memory_bytes_est())
        && let Err(err) = lim.check_memory(mem)
    {
        return (Err(err), mem_verified);
    }
    (Ok(()), mem_verified)
}

fn validate_declaration_against_image(
    decl: &EncodeDeclaration,
    image: &ImageCharacteristics,
) -> Result<(), BoxedError> {
    if decl.width != image.width() || decl.height != image.height() {
        return Err(Box::new(CustomParamsError::Conflict {
            axis: ResolutionAxis::Custom,
            detail: "EncodeDeclaration dimensions do not match ImageCharacteristics",
        }));
    }
    if decl.pixel_format != *image.pixel_format() {
        return Err(Box::new(CustomParamsError::Conflict {
            axis: ResolutionAxis::Custom,
            detail: "EncodeDeclaration pixel_format does not match ImageCharacteristics",
        }));
    }
    Ok(())
}

fn plans_compatible(
    a: &Option<Result<EncodePlan, Arc<dyn core::error::Error + Send + Sync + 'static>>>,
    b: &Option<Result<EncodePlan, Arc<dyn core::error::Error + Send + Sync + 'static>>>,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(Ok(pa)), Some(Ok(pb))) => pa == pb,
        // Never merge distinct plan failures: two routes can fail planning for
        // completely different reasons.
        _ => false,
    }
}

fn normalize_plan_result_arc(
    res: Result<EncodePlan, BoxedError>,
    decl: &EncodeDeclaration,
) -> Option<Result<EncodePlan, Arc<dyn core::error::Error + Send + Sync + 'static>>> {
    normalize_plan_result(res, decl).map(|r| r.map_err(Arc::from))
}

fn normalize_plan_result(
    res: Result<EncodePlan, BoxedError>,
    decl: &EncodeDeclaration,
) -> Option<Result<EncodePlan, BoxedError>> {
    match res {
        Ok(plan) => match plan.validate(decl) {
            Ok(()) => Some(Ok(plan)),
            Err(err) => Some(Err(Box::new(err) as BoxedError)),
        },
        Err(err) => {
            if err.downcast_ref::<UnsupportedOperation>()
                == Some(&UnsupportedOperation::EncodePlanning)
            {
                None
            } else {
                Some(Err(err))
            }
        }
    }
}

fn push_pair_unique(
    pairs: &mut Vec<(Option<Effort>, DecodeComplexity)>,
    pair: (Option<Effort>, DecodeComplexity),
) {
    if !pairs.contains(&pair) {
        pairs.push(pair);
    }
}

/// Enumerate the distinct, combinatorially collapsed `(Effort, DecodeComplexity)`
/// operating points for `config` starting from a `base` [`EncodeParams`] patch
/// (for example a target [`Fidelity`] or [`CustomCodecParams`] preset).
///
/// Any axis already pinned in `base` (`effort` or `decode_complexity`) is held
/// fixed; unspecified axes are swept over the codec's advertised stops/options.
/// Image-wide geometry/frame/total-pixel [`ResourceLimits`] are checked before
/// calling codec estimators, and returned [`EncodePlan`]s are validated via
/// [`EncodePlan::validate`] before collapsing. Deduplicates ONLY when
/// `resolved_fingerprint` is `Some(fp)` AND `estimate`, `limit_check`,
/// `memory_limit_verified`, and validated `plan` all match.
pub fn enumerate_operating_points_with<C: EncoderConfig>(
    config: &C,
    base: &EncodeParams,
    image: &ImageCharacteristics,
    compute: &ComputeEnvironment,
    limits: Option<&ResourceLimits>,
    declaration: Option<&EncodeDeclaration>,
) -> Result<Vec<OperatingPointCandidate>, EncodeParamsError> {
    let base_cfg = config.clone().try_with_params(base)?;
    let effort_seeds: Vec<Option<Effort>> = if let Some(pinned) = base.effort() {
        alloc::vec![Some(pinned)]
    } else {
        let effort_support = base_cfg.supported_efforts();
        if effort_support.steps().is_empty() {
            alloc::vec![None]
        } else {
            effort_support
                .steps()
                .iter()
                .map(|step| Some(step.effort()))
                .collect()
        }
    };

    let image_limit_res = check_image_limits(limits, image);
    let mut out: Vec<OperatingPointCandidate> = Vec::new();

    for effort_seed in effort_seeds {
        let mut effort_params = base.clone();
        if let Some(effort) = effort_seed {
            effort_params = effort_params.with_effort(effort);
        }
        let Ok(cfg_e) = config.clone().try_with_params(&effort_params) else {
            continue;
        };

        let dcx_seeds: Vec<DecodeComplexity> = if let Some(pinned_dcx) = base.decode_complexity() {
            alloc::vec![pinned_dcx]
        } else {
            let dcx_options = cfg_e.supported_decode_complexities();
            if dcx_options.is_empty() {
                alloc::vec![DecodeComplexity::Unconstrained]
            } else {
                dcx_options.iter().map(|opt| opt.tier()).collect()
            }
        };

        for tier in dcx_seeds {
            let params = effort_params.clone().with_decode_complexity(tier);
            let Ok(cfg_ed) = config.clone().try_with_params(&params) else {
                continue;
            };
            let Ok(mut point) = config.try_resolve_operating_point_with(&params, image) else {
                continue;
            };
            if point.input_spec().is_none() {
                point = point.with_input_spec(cfg_ed.input_spec().into_static());
            }

            let (estimate, limit_check, memory_limit_verified) = match &image_limit_res {
                Err(img_err) => (
                    ResourceEstimate::unknown(),
                    Err(img_err.clone()),
                    limits.is_none_or(|l| l.max_memory_bytes.is_none()),
                ),
                Ok(()) => {
                    let est = cfg_ed.estimate_encode_resources(image, compute);
                    let (mem_res, verified) = check_memory_limit(limits, &est);
                    (est, mem_res, verified)
                }
            };
            let plan = declaration.and_then(|decl| {
                if let Err(err) = validate_declaration_against_image(decl, image) {
                    return Some(Err(Arc::from(err)));
                }
                let mut job = cfg_ed.clone().job();
                if let Some(lim) = limits {
                    job = job.with_limits(*lim);
                }
                normalize_plan_result_arc(job.plan_encode(decl), decl)
            });

            if let Some(existing) = out.iter_mut().find(|cand| {
                cand.operating_point.collapses_with(&point)
                    && cand.estimate == estimate
                    && cand.limit_check == limit_check
                    && cand.memory_limit_verified == memory_limit_verified
                    && plans_compatible(&cand.plan, &plan)
            }) {
                push_pair_unique(&mut existing.collapsed_pairs, (effort_seed, tier));
                continue;
            }

            out.push(OperatingPointCandidate {
                effort: effort_seed,
                decode_complexity: tier,
                collapsed_pairs: alloc::vec![(effort_seed, tier)],
                operating_point: point,
                estimate,
                limit_check,
                memory_limit_verified,
                plan,
            });
        }
    }

    Ok(out)
}

/// Enumerate the distinct, combinatorially collapsed `(Effort, DecodeComplexity)`
/// operating points for `config` on `image` with default [`EncodeParams::new`].
///
/// Convenience wrapper over [`enumerate_operating_points_with`].
#[must_use]
pub fn enumerate_operating_points<C: EncoderConfig>(
    config: &C,
    image: &ImageCharacteristics,
    compute: &ComputeEnvironment,
    limits: Option<&ResourceLimits>,
    declaration: Option<&EncodeDeclaration>,
) -> Vec<OperatingPointCandidate> {
    enumerate_operating_points_with(
        config,
        &EncodeParams::new(),
        image,
        compute,
        limits,
        declaration,
    )
    .unwrap_or_default()
}

/// Type-erased counterpart of [`enumerate_operating_points_with`] over
/// [`DynEncoderConfig`]. Applies `base` first via
/// [`DynEncoderConfig::dyn_supported_efforts_with`] /
/// [`DynEncoderConfig::dyn_with_params`] so inter-codec routers (such as
/// `zenpicker` over a `CodecSet`) can sweep `(effort, decode_complexity)` under
/// any target [`Fidelity`] or [`CustomCodecParams`] preset.
pub fn enumerate_dyn_operating_points_with(
    config: &dyn DynEncoderConfig,
    base: &EncodeParams,
    image: &ImageCharacteristics,
    compute: &ComputeEnvironment,
    limits: Option<&ResourceLimits>,
    declaration: Option<&EncodeDeclaration>,
) -> Result<Vec<OperatingPointCandidate>, EncodeParamsError> {
    let effort_seeds: Vec<Option<Effort>> = if let Some(pinned) = base.effort() {
        let _ = config.dyn_supported_efforts_with(base)?;
        alloc::vec![Some(pinned)]
    } else {
        let effort_support = config.dyn_supported_efforts_with(base)?;
        if effort_support.steps().is_empty() {
            alloc::vec![None]
        } else {
            effort_support
                .steps()
                .iter()
                .map(|step| Some(step.effort()))
                .collect()
        }
    };

    let image_limit_res = check_image_limits(limits, image);
    let mut out: Vec<OperatingPointCandidate> = Vec::new();

    for effort_seed in effort_seeds {
        let mut effort_params = base.clone();
        if let Some(effort) = effort_seed {
            effort_params = effort_params.with_effort(effort);
        }
        let Ok(dcx_options) = config.dyn_supported_decode_complexities_with(&effort_params) else {
            continue;
        };
        let dcx_seeds: Vec<DecodeComplexity> = if let Some(pinned_dcx) = base.decode_complexity() {
            alloc::vec![pinned_dcx]
        } else if dcx_options.is_empty() {
            alloc::vec![DecodeComplexity::Unconstrained]
        } else {
            dcx_options.iter().map(|opt| opt.tier()).collect()
        };

        for tier in dcx_seeds {
            let params = effort_params.clone().with_decode_complexity(tier);

            let Ok(mut point) = config.resolve_operating_point_with(&params, image) else {
                continue;
            };
            let configured_dyn = config.dyn_with_params(&params).ok();
            if point.input_spec().is_none() {
                let spec = configured_dyn
                    .as_deref()
                    .unwrap_or(config)
                    .dyn_input_spec()
                    .into_static();
                point = point.with_input_spec(spec);
            }

            let (estimate, limit_check, memory_limit_verified) = match &image_limit_res {
                Err(img_err) => (
                    ResourceEstimate::unknown(),
                    Err(img_err.clone()),
                    limits.is_none_or(|l| l.max_memory_bytes.is_none()),
                ),
                Ok(()) => {
                    let est = if let Some(ref cfg_d) = configured_dyn {
                        cfg_d.estimate_encode_resources(image, compute)
                    } else {
                        let Ok(e) = config.estimate_encode_resources_with(&params, image, compute)
                        else {
                            continue;
                        };
                        e
                    };
                    let (mem_res, verified) = check_memory_limit(limits, &est);
                    (est, mem_res, verified)
                }
            };
            let plan = declaration.and_then(|decl| {
                if let Err(err) = validate_declaration_against_image(decl, image) {
                    return Some(Err(Arc::from(err)));
                }
                let mut job = if let Some(ref cfg_d) = configured_dyn {
                    cfg_d.dyn_job()
                } else {
                    match config.dyn_job_with(&params) {
                        Ok(job) => job,
                        Err(err) => {
                            return Some(Err(Arc::from(Box::new(err) as BoxedError)));
                        }
                    }
                };
                if let Some(lim) = limits {
                    job.set_limits(*lim);
                }
                normalize_plan_result_arc(job.plan_encode(decl), decl)
            });

            if let Some(existing) = out.iter_mut().find(|cand| {
                cand.operating_point.collapses_with(&point)
                    && cand.estimate == estimate
                    && cand.limit_check == limit_check
                    && cand.memory_limit_verified == memory_limit_verified
                    && plans_compatible(&cand.plan, &plan)
            }) {
                push_pair_unique(&mut existing.collapsed_pairs, (effort_seed, tier));
                continue;
            }

            out.push(OperatingPointCandidate {
                effort: effort_seed,
                decode_complexity: tier,
                collapsed_pairs: alloc::vec![(effort_seed, tier)],
                operating_point: point,
                estimate,
                limit_check,
                memory_limit_verified,
                plan,
            });
        }
    }

    Ok(out)
}

/// Type-erased counterpart of [`enumerate_operating_points`] over
/// [`DynEncoderConfig`] with default [`EncodeParams::new`].
#[must_use]
pub fn enumerate_dyn_operating_points(
    config: &dyn DynEncoderConfig,
    image: &ImageCharacteristics,
    compute: &ComputeEnvironment,
    limits: Option<&ResourceLimits>,
    declaration: Option<&EncodeDeclaration>,
) -> Vec<OperatingPointCandidate> {
    enumerate_dyn_operating_points_with(
        config,
        &EncodeParams::new(),
        image,
        compute,
        limits,
        declaration,
    )
    .unwrap_or_default()
}

/// Preflight-evaluate an ordered list of [`EncodeParams`] preferences against
/// `config`, returning the first admitted [`ParamsSelection`] that resolves
/// cleanly and satisfies `limits` and optional `declaration` planning — without
/// consuming `config`.
///
/// This is an **advisory preflight selector**:
/// - Any probe job created to check `declaration` is dropped after inspection.
///   When executing the chosen encoder with an [`EncodeDeclaration`], create a
///   fresh job with `limits` and retain the planned job through admission per
///   [`EncodeJob::plan_encode`].
/// - [`ResourceLimits::max_output_bytes`] is content-dependent and enforced at
///   encode time rather than preflight; callers enforcing a strict encoded byte
///   cap still measure actual encoded output bytes.
///
/// Earlier skipped preferences are preserved in
/// [`ParamsSelection::prior_rejections`]. If every preference fails, returns
/// [`ParamsSelectionError::Rejected`] with every rejection stage and reason in
/// caller order.
pub fn select_encode_params<C: EncoderConfig>(
    config: &C,
    preferences: &[EncodeParams],
    image: &ImageCharacteristics,
    compute: &ComputeEnvironment,
    limits: Option<&ResourceLimits>,
    declaration: Option<&EncodeDeclaration>,
) -> Result<ParamsSelection<C>, ParamsSelectionError> {
    if preferences.is_empty() {
        return Err(ParamsSelectionError::Empty);
    }

    let image_limit_res = check_image_limits(limits, image);
    let mut rejections = Vec::new();
    for (index, params) in preferences.iter().enumerate() {
        let configured = match config.clone().try_with_params(params) {
            Ok(c) => c,
            Err(err) => {
                rejections.push(ParamsRejection {
                    index,
                    stage: ParamsRejectionStage::Apply,
                    reason: Box::new(err),
                });
                continue;
            }
        };
        let mut point = match config.try_resolve_operating_point_with(params, image) {
            Ok(p) => p,
            Err(err) => {
                rejections.push(ParamsRejection {
                    index,
                    stage: ParamsRejectionStage::Resolve,
                    reason: Box::new(err),
                });
                continue;
            }
        };
        if point.input_spec().is_none() {
            point = point.with_input_spec(configured.input_spec().into_static());
        }
        if let Err(limit_err) = &image_limit_res {
            rejections.push(ParamsRejection {
                index,
                stage: ParamsRejectionStage::Limits,
                reason: Box::new(limit_err.clone()),
            });
            continue;
        }
        let estimate = configured.estimate_encode_resources(image, compute);
        let (limit_res, memory_limit_verified) = check_memory_limit(limits, &estimate);
        if let Err(limit_err) = limit_res {
            rejections.push(ParamsRejection {
                index,
                stage: ParamsRejectionStage::Limits,
                reason: Box::new(limit_err),
            });
            continue;
        }
        let plan = declaration.and_then(|decl| {
            if let Err(err) = validate_declaration_against_image(decl, image) {
                return Some(Err(err));
            }
            let mut job = configured.clone().job();
            if let Some(lim) = limits {
                job = job.with_limits(*lim);
            }
            normalize_plan_result(job.plan_encode(decl), decl)
        });
        let admitted_plan = match plan {
            Some(Err(reason)) => {
                rejections.push(ParamsRejection {
                    index,
                    stage: ParamsRejectionStage::Plan,
                    reason,
                });
                continue;
            }
            Some(Ok(p)) => Some(Ok(p)),
            None => None,
        };

        let effort = params.effort().or_else(|| point.effective_effort());
        let dcx = point.effective_decode_complexity();
        let candidate = OperatingPointCandidate {
            effort,
            decode_complexity: dcx,
            collapsed_pairs: alloc::vec![(effort, dcx)],
            operating_point: point,
            estimate,
            limit_check: Ok(()),
            memory_limit_verified,
            plan: admitted_plan,
        };
        return Ok(ParamsSelection {
            index,
            config: configured,
            candidate,
            prior_rejections: rejections,
        });
    }

    Err(ParamsSelectionError::Rejected(rejections))
}

/// Type-erased advisory preflight counterpart of [`select_encode_params`] over
/// [`DynEncoderConfig`].
///
/// Retains the already-configured `Box<dyn DynEncoderConfig>` inside
/// [`ParamsSelection::configured`] / [`ParamsSelection::into_job`] (when
/// supported by `config`) and preserves earlier skipped preference reasons in
/// [`ParamsSelection::prior_rejections`].
pub fn select_dyn_encode_params(
    config: &dyn DynEncoderConfig,
    preferences: &[EncodeParams],
    image: &ImageCharacteristics,
    compute: &ComputeEnvironment,
    limits: Option<&ResourceLimits>,
    declaration: Option<&EncodeDeclaration>,
) -> Result<ParamsSelection<Option<Box<dyn DynEncoderConfig>>>, ParamsSelectionError> {
    if preferences.is_empty() {
        return Err(ParamsSelectionError::Empty);
    }

    let image_limit_res = check_image_limits(limits, image);
    let mut rejections = Vec::new();
    for (index, params) in preferences.iter().enumerate() {
        let configured_dyn = match config.dyn_with_params(params) {
            Ok(c) => Some(c),
            Err(EncodeParamsError::Codec(ref e))
                if e.downcast_ref::<UnsupportedOperation>()
                    == Some(&UnsupportedOperation::EncodePolicy) =>
            {
                // Handwritten `DynEncoderConfig` that did not override
                // `dyn_with_params`: fall back to `resolve_operating_point_with`.
                None
            }
            Err(err) => {
                rejections.push(ParamsRejection {
                    index,
                    stage: ParamsRejectionStage::Apply,
                    reason: Box::new(err),
                });
                continue;
            }
        };
        let mut point = match config.resolve_operating_point_with(params, image) {
            Ok(p) => p,
            Err(err) => {
                rejections.push(ParamsRejection {
                    index,
                    stage: ParamsRejectionStage::Resolve,
                    reason: Box::new(err),
                });
                continue;
            }
        };
        if point.input_spec().is_none() {
            let spec = configured_dyn
                .as_deref()
                .unwrap_or(config)
                .dyn_input_spec()
                .into_static();
            point = point.with_input_spec(spec);
        }
        if let Err(limit_err) = &image_limit_res {
            rejections.push(ParamsRejection {
                index,
                stage: ParamsRejectionStage::Limits,
                reason: Box::new(limit_err.clone()),
            });
            continue;
        }
        let estimate = if let Some(ref cfg_d) = configured_dyn {
            cfg_d.estimate_encode_resources(image, compute)
        } else {
            match config.estimate_encode_resources_with(params, image, compute) {
                Ok(e) => e,
                Err(err) => {
                    rejections.push(ParamsRejection {
                        index,
                        stage: ParamsRejectionStage::Estimate,
                        reason: Box::new(err),
                    });
                    continue;
                }
            }
        };
        let (limit_res, memory_limit_verified) = check_memory_limit(limits, &estimate);
        if let Err(limit_err) = limit_res {
            rejections.push(ParamsRejection {
                index,
                stage: ParamsRejectionStage::Limits,
                reason: Box::new(limit_err),
            });
            continue;
        }
        let plan = declaration.and_then(|decl| {
            if let Err(err) = validate_declaration_against_image(decl, image) {
                return Some(Err(err));
            }
            let mut job = if let Some(ref cfg_d) = configured_dyn {
                cfg_d.dyn_job()
            } else {
                match config.dyn_job_with(params) {
                    Ok(j) => j,
                    Err(err) => return Some(Err(Box::new(err) as BoxedError)),
                }
            };
            if let Some(lim) = limits {
                job.set_limits(*lim);
            }
            normalize_plan_result(job.plan_encode(decl), decl)
        });
        let admitted_plan = match plan {
            Some(Err(reason)) => {
                rejections.push(ParamsRejection {
                    index,
                    stage: ParamsRejectionStage::Plan,
                    reason,
                });
                continue;
            }
            Some(Ok(p)) => Some(Ok(p)),
            None => None,
        };

        let effort = params.effort().or_else(|| point.effective_effort());
        let dcx = point.effective_decode_complexity();
        let candidate = OperatingPointCandidate {
            effort,
            decode_complexity: dcx,
            collapsed_pairs: alloc::vec![(effort, dcx)],
            operating_point: point,
            estimate,
            limit_check: Ok(()),
            memory_limit_verified,
            plan: admitted_plan,
        };
        return Ok(ParamsSelection {
            index,
            config: configured_dyn,
            candidate,
            prior_rejections: rejections,
        });
    }

    Err(ParamsSelectionError::Rejected(rejections))
}
