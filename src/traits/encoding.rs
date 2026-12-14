//! Encoder configuration and encode jobs.

use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::sync::Arc;

use crate::decode_complexity::{
    DEFAULT_DECODE_COMPLEXITY_OPTIONS, DecodeComplexity, DecodeComplexityError,
    DecodeComplexityOption,
};
use crate::effort::{Effort, EffortError, EffortSupport};
use crate::estimate::{ComputeEnvironment, ImageCharacteristics, ResourceEstimate};
use crate::fidelity::Fidelity;
use crate::format::ImageFormat;
use crate::operating_point::{
    ConflictPolicy, CustomCodecParams, CustomParamsError, EncodeParamsError, OperatingPoint,
    ResolutionAdjustment, ResolutionAxis,
};
use crate::{EncodeCapabilities, EncodeOutput, Metadata, ResourceLimits, UnsupportedOperation};
use zenpixels::{PixelFormat, PixelView};

use super::BoxedError;
use super::dyn_encoding::{
    AnimationFrameEncoderShim, DynAnimationFrameEncoder, DynEncodeJob, DynEncoder, DynRowEncoder,
    RowEncoderShim,
};
use super::encoder::{AnimationFrameEncoder, Encoder, RowEncoder};

// ===========================================================================
// Per-request encode parameters
// ===========================================================================

/// Codec-agnostic per-request encoding parameters applied to a cloned
/// [`EncoderConfig`] before creating a job.
///
/// Carries a curated standard **superset** (`fidelity`, `generic_effort`,
/// `effort`, `decode_complexity`, `alpha_quality`, `prefer_streaming`), an
/// optional erased codec-specific [`CustomCodecParams`] patch, and an explicit
/// [`ConflictPolicy`] (`Strict` by default, or `PreferStandard`,
/// `PreferCustom`, `SnapToSupported`).
///
/// Any field left `None` inherits the registered template's setting. Applying
/// via [`apply`](Self::apply) delegates to
/// [`EncoderConfig::try_with_params`] so codecs can resolve multi-knob combos
/// and custom flags atomically without order dependence.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct EncodeParams {
    fidelity: Option<Fidelity>,
    effort: Option<i32>,
    effort_request: Option<Effort>,
    decode_complexity: Option<DecodeComplexity>,
    alpha_quality: Option<f32>,
    prefer_streaming: Option<bool>,
    custom: Option<Arc<dyn CustomCodecParams>>,
    conflict_policy: ConflictPolicy,
}

impl PartialEq for EncodeParams {
    fn eq(&self, other: &Self) -> bool {
        let custom_eq = match (&self.custom, &other.custom) {
            (None, None) => true,
            (Some(a), Some(b)) => a.dyn_eq(b.as_ref()),
            _ => false,
        };
        self.fidelity == other.fidelity
            && self.effort == other.effort
            && self.effort_request == other.effort_request
            && self.decode_complexity == other.decode_complexity
            && self.alpha_quality == other.alpha_quality
            && self.prefer_streaming == other.prefer_streaming
            && self.conflict_policy == other.conflict_policy
            && custom_eq
    }
}

impl EncodeParams {
    /// Empty parameter overrides (inherits every setting from the template,
    /// with [`ConflictPolicy::Strict`]).
    #[inline]
    pub const fn new() -> Self {
        Self {
            fidelity: None,
            effort: None,
            effort_request: None,
            decode_complexity: None,
            alpha_quality: None,
            prefer_streaming: None,
            custom: None,
            conflict_policy: ConflictPolicy::Strict,
        }
    }

    /// Set the checked [`Fidelity`] target for this request.
    #[inline]
    pub const fn with_fidelity(mut self, fidelity: Fidelity) -> Self {
        self.fidelity = Some(fidelity);
        self
    }

    /// Set the generic encoding effort for this request.
    #[inline]
    pub const fn with_generic_effort(mut self, effort: i32) -> Self {
        self.effort = Some(effort);
        self
    }

    /// Set the checked algebraic [`Effort`] target for this request.
    #[inline]
    pub const fn with_effort(mut self, effort: Effort) -> Self {
        self.effort_request = Some(effort);
        self
    }

    /// Set the checked target [`DecodeComplexity`] for this request.
    #[inline]
    pub const fn with_decode_complexity(mut self, complexity: DecodeComplexity) -> Self {
        self.decode_complexity = Some(complexity);
        self
    }

    /// Set independent alpha quality (`0.0..=100.0`) for this request.
    #[inline]
    pub const fn with_alpha_quality(mut self, quality: f32) -> Self {
        self.alpha_quality = Some(quality);
        self
    }

    /// Set the streaming output preference for this request.
    #[inline]
    pub const fn with_prefer_streaming(mut self, prefer: bool) -> Self {
        self.prefer_streaming = Some(prefer);
        self
    }

    /// Attach a codec-specific [`CustomCodecParams`] patch to this request.
    #[inline]
    pub fn with_custom<P: CustomCodecParams + 'static>(mut self, custom: P) -> Self {
        self.custom = Some(Arc::new(custom));
        self
    }

    /// Attach an already-shared [`CustomCodecParams`] patch to this request.
    #[inline]
    pub fn with_custom_arc(mut self, custom: Arc<dyn CustomCodecParams>) -> Self {
        self.custom = Some(custom);
        self
    }

    /// Set how conflicts, unsupported superset knobs, and out-of-range
    /// effort/decode requests should be resolved (default: [`ConflictPolicy::Strict`]).
    #[inline]
    pub const fn with_conflict_policy(mut self, policy: ConflictPolicy) -> Self {
        self.conflict_policy = policy;
        self
    }

    /// Configured fidelity override, if any.
    #[inline]
    pub const fn fidelity(&self) -> Option<Fidelity> {
        self.fidelity
    }

    /// Configured generic effort override, if any.
    #[inline]
    pub const fn generic_effort(&self) -> Option<i32> {
        self.effort
    }

    /// Configured algebraic [`Effort`] override, if any.
    #[inline]
    pub const fn effort(&self) -> Option<Effort> {
        self.effort_request
    }

    /// Configured [`DecodeComplexity`] override, if any.
    #[inline]
    pub const fn decode_complexity(&self) -> Option<DecodeComplexity> {
        self.decode_complexity
    }

    /// Configured independent alpha quality override, if any.
    #[inline]
    pub const fn alpha_quality(&self) -> Option<f32> {
        self.alpha_quality
    }

    /// Configured streaming preference override, if any.
    #[inline]
    pub const fn prefer_streaming(&self) -> Option<bool> {
        self.prefer_streaming
    }

    /// Attached codec-specific [`CustomCodecParams`] patch, if any.
    #[inline]
    pub fn custom(&self) -> Option<&dyn CustomCodecParams> {
        self.custom.as_deref()
    }

    /// Attached [`Arc<dyn CustomCodecParams>`], if any.
    #[inline]
    pub fn custom_arc(&self) -> Option<&Arc<dyn CustomCodecParams>> {
        self.custom.as_ref()
    }

    /// Downcast the attached [`CustomCodecParams`] patch to a concrete codec type `P`.
    #[inline]
    pub fn custom_as<P: CustomCodecParams + 'static>(&self) -> Option<&P> {
        self.custom
            .as_deref()
            .and_then(|c| (c as &dyn core::any::Any).downcast_ref::<P>())
    }

    /// Configured [`ConflictPolicy`] (default: [`ConflictPolicy::Strict`]).
    #[inline]
    pub const fn conflict_policy(&self) -> ConflictPolicy {
        self.conflict_policy
    }

    /// Whether no overrides (standard or custom) are set.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.fidelity.is_none()
            && self.effort.is_none()
            && self.effort_request.is_none()
            && self.decode_complexity.is_none()
            && self.alpha_quality.is_none()
            && self.prefer_streaming.is_none()
            && self.custom.is_none()
    }

    /// Atomically apply every configured override (standard superset,
    /// optional [`CustomCodecParams`], and [`ConflictPolicy`]) to `config`
    /// via [`EncoderConfig::try_with_params`].
    pub fn apply<C: EncoderConfig>(&self, config: C) -> Result<C, EncodeParamsError> {
        config.try_with_params(self)
    }
}

/// Default safe `SnapToSupported` effort snapping for [`EncoderConfig::try_with_params`].
///
/// Snaps only `Fixed` / `Adaptive` requests onto advertised bounds or steps;
/// never invents a fallback for deterministic `Work` budgets or opaque
/// `CodecSpecific` integers.
fn snap_effort_default(effort: Effort, support: &EffortSupport) -> Option<Effort> {
    match effort {
        Effort::Fixed(level) => {
            if let Some(max_fixed) = support.max_fixed()
                && level > max_fixed
            {
                return Some(Effort::Fixed(max_fixed));
            }
            let fixed_steps = support.steps().iter().filter_map(|s| match s.effort() {
                Effort::Fixed(l) => Some(l),
                _ => None,
            });
            let best_le = fixed_steps
                .clone()
                .filter(|&l| l <= level)
                .fold(None::<f32>, |acc, l| Some(acc.map_or(l, |a| a.max(l))));
            let chosen = best_le.or_else(|| {
                fixed_steps.fold(None::<f32>, |acc, l| Some(acc.map_or(l, |a| a.min(l))))
            });
            chosen.map(Effort::Fixed)
        }
        Effort::Adaptive(base) => {
            let clamped = support.max_fixed().map_or(base, |m| base.min(m));
            if support.supports_adaptive() {
                if (clamped - base).abs() > 1e-6 {
                    Some(Effort::Adaptive(clamped))
                } else {
                    None
                }
            } else if support.max_fixed().is_some() {
                Some(Effort::Fixed(clamped))
            } else {
                snap_effort_default(Effort::Fixed(clamped), support)
            }
        }
        Effort::Work(_) | Effort::CodecSpecific(_) => None,
    }
}

// ===========================================================================
// Encoder configuration
// ===========================================================================

/// Reusable encoder configuration.
///
/// Implemented by each codec's config type. Config types are `Clone + Send +
/// Sync` with no lifetimes — store them in structs, share across threads.
///
/// Universal encoding parameters (`fidelity`, `effort`, `alpha_quality`,
/// `prefer_streaming`) have default no-op implementations. Use the
/// corresponding getter (`resolved_target_fidelity`, `generic_effort`,
/// `alpha_quality`, `prefers_streaming`) or checked `try_with_fidelity` to
/// verify what the codec accepted.
///
/// The `job()` method consumes the config and creates a per-operation
/// [`EncodeJob`] that owns it. Clone the config first if you need to
/// reuse it: `config.clone().job()`.
pub trait EncoderConfig: Clone + Send + Sync {
    /// The codec-specific error type.
    type Error: core::error::Error + Send + Sync + 'static;

    /// Per-operation job type. Owns all configuration including stop token.
    type Job: EncodeJob<Error = Self::Error>;

    /// The image format this encoder produces.
    fn format() -> ImageFormat;

    /// Pixel formats this encoder accepts natively (without internal conversion).
    ///
    /// Every pixel format in this list is a guarantee: the encoder accepts this
    /// format without implicit format conversion. Must not be empty.
    fn supported_pixel_formats() -> &'static [PixelFormat];

    /// Encoder capabilities (metadata support, cancellation, etc.).
    ///
    /// Returns a static reference describing what this encoder supports.
    fn capabilities() -> &'static EncodeCapabilities {
        &EncodeCapabilities::EMPTY
    }

    /// Set encoding effort (higher = slower, better compression).
    ///
    /// "Generic" because this is the codec-agnostic effort knob. Individual
    /// codecs may also have format-specific effort/speed methods, and
    /// [`try_with_effort`](EncoderConfig::try_with_effort) offers an algebraic
    /// request ([`Effort`]) covering open-ended fixed levels (including
    /// `> 1.0` archival tiers), size-adaptive scaling, and deterministic
    /// work budgets.
    ///
    /// Each codec maps this to its internal effort/speed scale.
    ///
    /// # Note
    ///
    /// The default implementation is a no-op. Not all codecs support effort
    /// tuning. Use [`generic_effort()`](EncoderConfig::generic_effort) after
    /// calling this to verify the codec accepted the value -- it returns `None`
    /// if the codec does not support effort settings.
    fn with_generic_effort(self, _effort: i32) -> Self {
        self
    }

    /// Set independent alpha channel quality on a calibrated 0.0--100.0 scale.
    ///
    /// # Note
    ///
    /// The default implementation is a no-op. Not all codecs support separate
    /// alpha quality. Use [`alpha_quality()`](EncoderConfig::alpha_quality) after
    /// calling this to verify the codec accepted the value -- it returns `None`
    /// if the codec does not support alpha quality settings.
    fn with_alpha_quality(self, _quality: f32) -> Self {
        self
    }

    /// Prefer (or not) a configuration whose output streams: one for which
    /// [`RowEncoder::plan`](crate::encode::RowEncoder::plan) reports
    /// [`OutputTiming::streaming`](crate::encode::OutputTiming::streaming),
    /// trading size or speed where the format needs it (fixed entropy tables
    /// and a sequential scan for JPEG; no whole-image reductions for PNG).
    ///
    /// A codec-agnostic caller (a server choosing chunked transfer, a pipeline
    /// with a memory budget) asks with this; the codec decides what it means.
    /// Settings made explicitly through the codec's own API still win, and
    /// startup reports what the encoder will actually do, so a caller never
    /// needs to know which knob produced it.
    ///
    /// # Note
    ///
    /// The default implementation is a no-op: codecs whose output streams in
    /// every configuration, or in none, have no choice to make. Use
    /// [`prefers_streaming()`](EncoderConfig::prefers_streaming) to see
    /// whether the codec took the preference.
    fn with_prefer_streaming(self, _prefer: bool) -> Self {
        self
    }

    /// The streaming preference set with
    /// [`with_prefer_streaming`](EncoderConfig::with_prefer_streaming), or
    /// `None` if the codec has no such choice.
    fn prefers_streaming(&self) -> Option<bool> {
        None
    }

    /// Current generic effort value, or `None` if the codec has no effort tuning.
    fn generic_effort(&self) -> Option<i32> {
        None
    }

    /// Configure encode [`Effort`] (`Fixed`, `Adaptive`, `Work`, or
    /// `CodecSpecific`), rejecting invalid values with
    /// [`EffortError::InvalidValue`] and unsupported values or modes with
    /// [`EffortError::Unsupported`].
    ///
    /// The default bridges `Fixed(0.0..=1.0)` onto
    /// [`with_generic_effort`](Self::with_generic_effort) using
    /// [`EncodeCapabilities::effort_range`](crate::encode::EncodeCapabilities::effort_range)
    /// and [`Effort::map_level_to_range`], rejecting `Fixed(> 1.0)`,
    /// `Adaptive`, `Work`, `CodecSpecific` (whose native scale/polarity can
    /// differ from legacy `generic_effort`), and codecs with
    /// `effort_range() == None`. Codecs override this to support native
    /// `CodecSpecific`, archival `> 1.0`, `Adaptive`, or calibrated `Work`.
    /// Image- or encoder-time unsupported combinations may also fail at encode
    /// time with [`UnsupportedOperation::Effort`].
    fn try_with_effort(self, effort: Effort) -> Result<Self, EffortError> {
        effort.validate()?;
        let Some(range) = Self::capabilities().effort_range() else {
            return Err(EffortError::Unsupported);
        };
        match effort {
            Effort::Fixed(level) if level <= 1.0 => {
                let mapped = Effort::map_level_to_range(level, range);
                let updated = self.with_generic_effort(mapped);
                if updated.generic_effort() != Some(mapped) {
                    return Err(EffortError::Unsupported);
                }
                Ok(updated)
            }
            _ => Err(EffortError::Unsupported),
        }
    }

    /// Probe whether `effort` is accepted without consuming `self`.
    fn check_effort(&self, effort: Effort) -> Result<(), EffortError> {
        self.clone().try_with_effort(effort).map(|_| ())
    }

    /// Configured [`Effort`] request, or `None` if unsupported/unreported.
    ///
    /// Native codecs override this alongside [`try_with_effort`](Self::try_with_effort).
    /// To inspect the resolved geometry-aware native effort (e.g. for
    /// [`Effort::Adaptive`]), call
    /// [`try_resolve_operating_point`](Self::try_resolve_operating_point).
    fn effort(&self) -> Option<Effort> {
        None
    }

    /// Discrete curated effort stops and mode capabilities supported by this
    /// current configuration.
    ///
    /// Because this is queried on `&self`, codecs should shrink or collapse the
    /// advertised stops when active settings (e.g. lossless mode, active
    /// backend, or [`DecodeComplexity::Fastest`]) disable or collapse effort
    /// knobs.
    fn supported_efforts(&self) -> EffortSupport {
        if Self::capabilities().effort_range().is_some() {
            EffortSupport::unsupported().with_max_fixed(Some(1.0))
        } else {
            EffortSupport::unsupported()
        }
    }

    /// Configure target [`DecodeComplexity`], rejecting unsupported tiers with
    /// [`DecodeComplexityError::Unsupported`].
    ///
    /// Orthogonal to encode [`Effort`], [`Fidelity`],
    /// [`with_prefer_streaming`](Self::with_prefer_streaming), and
    /// [`ResourceLimits::threading`](crate::ResourceLimits::threading).
    ///
    /// The default accepts both [`DecodeComplexity::Normal`] and
    /// [`DecodeComplexity::Unconstrained`] as a combined no-op (matching
    /// [`supported_decode_complexities`](Self::supported_decode_complexities))
    /// and rejects faster tiers (`Fast`, `Fastest`) with
    /// [`DecodeComplexityError::Unsupported`]. Image- or mode-dependent
    /// incompatibilities may also fail at encode time with
    /// [`UnsupportedOperation::DecodeComplexity`].
    fn try_with_decode_complexity(
        self,
        complexity: DecodeComplexity,
    ) -> Result<Self, DecodeComplexityError> {
        match complexity {
            DecodeComplexity::Normal | DecodeComplexity::Unconstrained => Ok(self),
            _ => Err(DecodeComplexityError::Unsupported),
        }
    }

    /// Probe whether `complexity` is accepted without consuming `self`.
    fn check_decode_complexity(
        &self,
        complexity: DecodeComplexity,
    ) -> Result<(), DecodeComplexityError> {
        self.clone()
            .try_with_decode_complexity(complexity)
            .map(|_| ())
    }

    /// Configured [`DecodeComplexity`] tier, or `None` if unsupported/unreported.
    fn decode_complexity(&self) -> Option<DecodeComplexity> {
        None
    }

    /// Distinct [`DecodeComplexityOption`] entries supported by this current
    /// configuration, ordered fastest to unconstrained.
    ///
    /// When `Normal` and `Unconstrained` collapse to identical output, codecs
    /// emit one option whose [`DecodeComplexityOption::aliases`] includes both
    /// tiers (and attach an optional cross-codec
    /// [`decode_cost`](DecodeComplexityOption::decode_cost) relative to
    /// baseline 8-bit 4:2:0 JPEG = `1.0`). Because this runs on `&self`,
    /// options shrink automatically when active fidelity or effort already
    /// disables slower decode tools.
    fn supported_decode_complexities(&self) -> Cow<'static, [DecodeComplexityOption]> {
        Cow::Borrowed(&DEFAULT_DECODE_COMPLEXITY_OPTIONS)
    }

    /// Atomically apply an [`EncodeParams`] patch (standard superset, optional
    /// [`CustomCodecParams`], and [`ConflictPolicy`]) to this configuration.
    ///
    /// Codecs with cross-axis interactions (such as switching `Lossy + Fast` →
    /// `Lossless + Unconstrained`, resolving `CustomCodecParams` conflicts, or
    /// recording exact [`ResolutionAdjustment`](crate::encode::ResolutionAdjustment)s)
    /// override this to validate the combined final state in one transaction.
    ///
    /// The default implementation enforces [`EncodeParams::conflict_policy`]:
    /// - Rejects unrecognized [`CustomCodecParams`] under `Strict` / `PreferCustom`
    ///   with [`CustomParamsError::ForeignType`], and ignores them under
    ///   `PreferStandard` / `SnapToSupported`.
    /// - Keeps checked [`Fidelity`] strictly validated via `try_with_fidelity`
    ///   (never silently downgrading `Lossless` or unsupported fidelity via
    ///   best-effort `with_fidelity`).
    /// - Rejects dual effort (`generic_effort` + algebraic `effort`) under
    ///   `Strict` with [`CustomParamsError::Conflict`]; under other policies
    ///   algebraic `effort` takes precedence.
    /// - Under `SnapToSupported`, clamps/snaps out-of-range `Effort::Fixed` /
    ///   `Effort::Adaptive` onto supported bounds/stops and snaps
    ///   [`DecodeComplexity`] via [`DecodeComplexity::snap_to_supported`].
    ///   Returns the original error if the snapped retry still fails, and keeps
    ///   unsupported `Effort::Work` / `Effort::CodecSpecific` rejected unless
    ///   the codec overrides this method.
    /// - Validates `alpha_quality` (must be finite and in `0.0..=100.0`) and
    ///   under [`ConflictPolicy::Strict`] rejects codecs that ignore it with
    ///   [`EncodeParamsError::UnsupportedKnob`]; under other policies records
    ///   [`ResolutionAdjustment::IgnoredUnsupported`](crate::encode::ResolutionAdjustment::IgnoredUnsupported)
    ///   during [`try_resolve_operating_point_with`](Self::try_resolve_operating_point_with).
    /// - Keeps `prefer_streaming` advisory under all policies (reported via
    ///   [`ResolutionAdjustment::IgnoredUnsupported`](crate::encode::ResolutionAdjustment::IgnoredUnsupported)
    ///   when the codec has no streaming choice).
    fn try_with_params(mut self, params: &EncodeParams) -> Result<Self, EncodeParamsError> {
        let policy = params.conflict_policy();
        if let Some(custom) = params.custom()
            && matches!(
                policy,
                ConflictPolicy::Strict | ConflictPolicy::PreferCustom
            )
        {
            return Err(EncodeParamsError::Custom(CustomParamsError::ForeignType {
                actual_type: custom.type_name(),
            }));
        }

        if let Some(fidelity) = params.fidelity() {
            self = self.try_with_fidelity(fidelity)?;
        }

        if params.generic_effort().is_some() && params.effort().is_some() {
            if policy == ConflictPolicy::Strict {
                return Err(EncodeParamsError::Custom(CustomParamsError::Conflict {
                    axis: ResolutionAxis::Effort,
                    detail: "cannot set both generic_effort and algebraic effort under Strict",
                }));
            }
        } else if let Some(effort) = params.generic_effort() {
            self = self.with_generic_effort(effort);
        }

        if let Some(effort) = params.effort() {
            effort.validate()?;
            match self.clone().try_with_effort(effort) {
                Ok(c) => self = c,
                Err(EffortError::Unsupported) if policy == ConflictPolicy::SnapToSupported => {
                    let support = self.supported_efforts();
                    let snapped = snap_effort_default(effort, &support);
                    if let Some(candidate) = snapped
                        && let Ok(c) = self.clone().try_with_effort(candidate)
                    {
                        self = c;
                    } else {
                        return Err(EncodeParamsError::Effort(EffortError::Unsupported));
                    }
                }
                Err(e) => return Err(EncodeParamsError::Effort(e)),
            }
        }

        if let Some(complexity) = params.decode_complexity() {
            match self.clone().try_with_decode_complexity(complexity) {
                Ok(c) => self = c,
                Err(DecodeComplexityError::Unsupported)
                    if policy == ConflictPolicy::SnapToSupported =>
                {
                    let opts = self.supported_decode_complexities();
                    if let Some(opt) = complexity.snap_to_supported(&opts)
                        && let Ok(c) = self.clone().try_with_decode_complexity(opt.tier())
                    {
                        self = c;
                    } else {
                        return Err(EncodeParamsError::DecodeComplexity(
                            DecodeComplexityError::Unsupported,
                        ));
                    }
                }
                Err(e) => return Err(EncodeParamsError::DecodeComplexity(e)),
            }
        }

        if let Some(alpha_quality) = params.alpha_quality() {
            if !alpha_quality.is_finite() || !(0.0..=100.0).contains(&alpha_quality) {
                return Err(EncodeParamsError::InvalidValue {
                    axis: ResolutionAxis::AlphaQuality,
                    detail: "alpha_quality must be finite and in 0.0..=100.0",
                });
            }
            self = self.with_alpha_quality(alpha_quality);
            if self.alpha_quality().is_none() && policy == ConflictPolicy::Strict {
                return Err(EncodeParamsError::UnsupportedKnob {
                    axis: ResolutionAxis::AlphaQuality,
                    detail: "codec does not support independent alpha quality",
                });
            }
        }
        if let Some(prefer) = params.prefer_streaming() {
            self = self.with_prefer_streaming(prefer);
        }
        Ok(self)
    }

    /// Probe whether `params` is accepted without consuming `self`.
    fn check_params(&self, params: &EncodeParams) -> Result<(), EncodeParamsError> {
        self.clone().try_with_params(params).map(|_| ())
    }

    /// Static schema describing codec-specific custom parameters accepted by
    /// [`parse_custom_params`](Self::parse_custom_params).
    ///
    /// Returns `&[]` by default (codec accepts no dynamic custom parameters).
    fn custom_param_schema(&self) -> &'static [crate::params::ParamDescriptor] {
        &[]
    }

    /// Validate and parse codec-specific custom keys from `map` into an erased
    /// [`CustomCodecParams`] payload.
    ///
    /// The default validates `map` strictly against [`custom_param_schema`](Self::custom_param_schema)
    /// (failing closed on unknown keys or invalid values) and returns `Ok(None)`.
    fn parse_custom_params(
        &self,
        map: &crate::params::ParamMap,
    ) -> Result<Option<Arc<dyn CustomCodecParams>>, crate::params::ParamParseError> {
        map.validate_against_schema(self.custom_param_schema())?;
        Ok(None)
    }

    /// Parse a dynamic [`ParamMap`](crate::params::ParamMap) (standard keys,
    /// `<fmt>.<subkey>` format-namespaced keys, and codec-specific custom keys)
    /// into a validated [`EncodeParams`] for this encoder under
    /// [`NamespacePolicy::RejectForeign`](crate::params::NamespacePolicy::RejectForeign).
    fn encode_params_from_map(
        &self,
        map: &crate::params::ParamMap,
    ) -> Result<EncodeParams, EncodeParamsError> {
        self.encode_params_from_map_with_policy(map, crate::params::NamespacePolicy::RejectForeign)
    }

    /// Like [`encode_params_from_map`](Self::encode_params_from_map), with an
    /// explicit [`NamespacePolicy`](crate::params::NamespacePolicy) controlling
    /// foreign `<other_fmt>.*` keys (e.g.
    /// [`NamespacePolicy::IgnoreForeign`](crate::params::NamespacePolicy::IgnoreForeign)
    /// for shared multi-codec parameter maps while keeping
    /// [`ConflictPolicy::Strict`] on this codec).
    fn encode_params_from_map_with_policy(
        &self,
        map: &crate::params::ParamMap,
        policy: crate::params::NamespacePolicy,
    ) -> Result<EncodeParams, EncodeParamsError> {
        let split = EncodeParams::split_param_map_for_schema(
            map,
            Some(Self::format()),
            self.custom_param_schema(),
            policy,
        )?;
        let mut params = split.standard().clone();
        if !split.custom().is_empty()
            && let Some(custom) = self.parse_custom_params(split.custom())?
        {
            params = params.with_custom_arc(custom);
        }
        Ok(params)
    }

    /// Parse `map` via [`encode_params_from_map`](Self::encode_params_from_map)
    /// (under [`NamespacePolicy::RejectForeign`](crate::params::NamespacePolicy::RejectForeign))
    /// and atomically apply the resulting [`EncodeParams`] to `self` via
    /// [`try_with_params`](Self::try_with_params).
    fn try_with_param_map(self, map: &crate::params::ParamMap) -> Result<Self, EncodeParamsError> {
        self.try_with_param_map_policy(map, crate::params::NamespacePolicy::RejectForeign)
    }

    /// Parse `map` via
    /// [`encode_params_from_map_with_policy`](Self::encode_params_from_map_with_policy)
    /// and atomically apply the resulting [`EncodeParams`] to `self` via
    /// [`try_with_params`](Self::try_with_params).
    fn try_with_param_map_policy(
        self,
        map: &crate::params::ParamMap,
        policy: crate::params::NamespacePolicy,
    ) -> Result<Self, EncodeParamsError> {
        let params = self.encode_params_from_map_with_policy(map, policy)?;
        self.try_with_params(&params)
    }

    /// Parse canonical string `(key, value)` pairs using this encoder's schema
    /// under [`NamespacePolicy::RejectForeign`](crate::params::NamespacePolicy::RejectForeign)
    /// and atomically apply them to `self`.
    fn try_with_str_params<'a, I>(self, pairs: I) -> Result<Self, EncodeParamsError>
    where
        I: IntoIterator<Item = (&'a str, &'a str)>,
    {
        self.try_with_str_params_policy(pairs, crate::params::NamespacePolicy::RejectForeign)
    }

    /// Parse canonical string `(key, value)` pairs using this encoder's schema
    /// under an explicit [`NamespacePolicy`](crate::params::NamespacePolicy)
    /// and atomically apply them to `self`.
    fn try_with_str_params_policy<'a, I>(
        self,
        pairs: I,
        policy: crate::params::NamespacePolicy,
    ) -> Result<Self, EncodeParamsError>
    where
        I: IntoIterator<Item = (&'a str, &'a str)>,
    {
        let map = crate::params::ParamMap::from_str_pairs_for_encode(
            pairs,
            Some(Self::format()),
            self.custom_param_schema(),
            policy,
        )?;
        self.try_with_param_map_policy(&map, policy)
    }

    /// Atomically apply `params` to a clone of `self` and resolve its effective
    /// [`OperatingPoint`] for `image` in one transaction — concrete counterpart
    /// of [`DynEncoderConfig::resolve_operating_point_with`](crate::encode::DynEncoderConfig::resolve_operating_point_with).
    ///
    /// Preserves the caller's original `requested_*` axes from `params` and
    /// supplements per-axis [`ResolutionAdjustment`](crate::encode::ResolutionAdjustment)s
    /// (foreign custom ignored, effort snapped/clamped, decode complexity
    /// snapped, dual effort overridden, or ignored/changed advisory
    /// `alpha_quality` / `prefer_streaming`) for any axis not already annotated
    /// by the codec's [`try_resolve_operating_point`](Self::try_resolve_operating_point).
    fn try_resolve_operating_point_with(
        &self,
        params: &EncodeParams,
        image: &ImageCharacteristics,
    ) -> Result<OperatingPoint, EncodeParamsError> {
        let configured = self.clone().try_with_params(params)?;
        let mut point = configured.try_resolve_operating_point(image)?;

        if let Some(req_fidelity) = params.fidelity()
            && point.requested_fidelity().is_none()
        {
            point = point.with_requested_fidelity(req_fidelity);
        }
        if let Some(req_effort) = params.effort() {
            point = point.with_requested_effort(req_effort);
        }
        if let Some(req_dcx) = params.decode_complexity() {
            point = point.with_requested_decode_complexity(req_dcx);
        }

        let has_axis = |adjs: &[ResolutionAdjustment], axis: ResolutionAxis| {
            adjs.iter().any(|a| a.axis() == Some(axis))
        };

        if let Some(custom) = params.custom()
            && point.resolved_custom().is_none()
            && !has_axis(point.adjustments(), ResolutionAxis::Custom)
        {
            point = point.with_adjustment(ResolutionAdjustment::IgnoredForeignCustom {
                actual_type: custom.type_name(),
            });
        }
        if params.generic_effort().is_some()
            && params.effort().is_some()
            && !has_axis(point.adjustments(), ResolutionAxis::Effort)
        {
            point = point.with_adjustment(ResolutionAdjustment::StandardOverridden {
                axis: ResolutionAxis::Effort,
                detail: "algebraic effort took precedence over generic_effort",
            });
        }
        if let Some(req_effort) = params.effort()
            && !has_axis(point.adjustments(), ResolutionAxis::Effort)
        {
            let effective = point.effective_effort().or_else(|| configured.effort());
            match (req_effort, effective) {
                (Effort::Fixed(req_l), Some(Effort::Fixed(eff_l))) if req_l != eff_l => {
                    point = point.with_adjustment(ResolutionAdjustment::Clamped {
                        axis: ResolutionAxis::Effort,
                        detail: "fixed effort clamped/snapped to supported effort bound",
                    });
                }
                (Effort::Adaptive(_), Some(Effort::Fixed(_))) => {
                    if !configured.supported_efforts().supports_adaptive() {
                        point = point.with_adjustment(ResolutionAdjustment::Snapped {
                            axis: ResolutionAxis::Effort,
                            detail: "adaptive effort snapped to fixed effort",
                        });
                    }
                }
                (Effort::Adaptive(req_b), Some(Effort::Adaptive(eff_b))) if req_b != eff_b => {
                    point = point.with_adjustment(ResolutionAdjustment::Clamped {
                        axis: ResolutionAxis::Effort,
                        detail: "adaptive base effort clamped to supported maximum",
                    });
                }
                _ => {}
            }
        }
        if let Some(req_dcx) = params.decode_complexity()
            && !has_axis(point.adjustments(), ResolutionAxis::DecodeComplexity)
        {
            let eff_dcx = point.effective_decode_complexity();
            let opts = configured.supported_decode_complexities();
            let aliased = opts
                .iter()
                .any(|o| o.tier() == eff_dcx && o.matches(req_dcx));
            if req_dcx != eff_dcx && !aliased {
                point = point.with_adjustment(ResolutionAdjustment::Snapped {
                    axis: ResolutionAxis::DecodeComplexity,
                    detail: "decode complexity snapped to closest supported tier",
                });
            }
        }
        if let Some(req_alpha) = params.alpha_quality()
            && !has_axis(point.adjustments(), ResolutionAxis::AlphaQuality)
        {
            match configured.alpha_quality() {
                None => {
                    point = point.with_adjustment(ResolutionAdjustment::IgnoredUnsupported {
                        axis: ResolutionAxis::AlphaQuality,
                        detail: "codec does not support independent alpha quality",
                    });
                }
                Some(eff_alpha) if eff_alpha != req_alpha => {
                    point = point.with_adjustment(ResolutionAdjustment::Clamped {
                        axis: ResolutionAxis::AlphaQuality,
                        detail: "independent alpha quality adjusted by codec",
                    });
                }
                Some(_) => {}
            }
        }
        if let Some(req_stream) = params.prefer_streaming()
            && !has_axis(point.adjustments(), ResolutionAxis::Streaming)
        {
            match configured.prefers_streaming() {
                None => {
                    point = point.with_adjustment(ResolutionAdjustment::IgnoredUnsupported {
                        axis: ResolutionAxis::Streaming,
                        detail: "codec has no configurable streaming preference",
                    });
                }
                Some(eff_stream) if eff_stream != req_stream => {
                    point = point.with_adjustment(ResolutionAdjustment::StandardOverridden {
                        axis: ResolutionAxis::Streaming,
                        detail: "streaming preference overridden by codec configuration",
                    });
                }
                Some(_) => {}
            }
        }

        Ok(point)
    }

    /// Resolve the effective [`OperatingPoint`] (`resolved_fingerprint`,
    /// snapped `effective_*` axes, `decode_cost`, `relative_file_size`,
    /// `resolved_custom`, and `adjustments`) for this configuration and `image`.
    ///
    /// Returns `Err` when the combined configuration is incompatible with
    /// `image` (for example an adaptive request on an unsupported mode or a
    /// deferred native pin conflict).
    ///
    /// The default leaves [`OperatingPoint::resolved_fingerprint`] as **`None`**
    /// (row-safe: never falsely deduplicates unverified native state). Codecs
    /// override this to compute `Some(fingerprint)` through the exact same
    /// resolver the encoder runs.
    fn try_resolve_operating_point(
        &self,
        _image: &ImageCharacteristics,
    ) -> Result<OperatingPoint, EncodeParamsError> {
        let requested_dcx = self.decode_complexity();
        let lookup_dcx = requested_dcx.unwrap_or(DecodeComplexity::Unconstrained);
        let options = self.supported_decode_complexities();
        let matched = options
            .iter()
            .find(|opt| opt.tier() == lookup_dcx)
            .or_else(|| options.iter().find(|opt| opt.matches(lookup_dcx)));
        let effective_dcx = matched.map_or(lookup_dcx, DecodeComplexityOption::tier);
        let mut point = OperatingPoint::new(effective_dcx);
        if let Some(req_dcx) = requested_dcx {
            point = point.with_requested_decode_complexity(req_dcx);
        }
        if let Some(fidelity) = self.resolved_target_fidelity() {
            point = point
                .with_requested_fidelity(fidelity)
                .with_effective_fidelity(fidelity);
        }
        if let Some(effort) = self.effort() {
            point = point.with_requested_effort(effort);
            if matches!(effort, Effort::Fixed(_) | Effort::CodecSpecific(_)) {
                point = point.with_effective_effort(effort);
            }
        } else if let Some(native) = self.generic_effort()
            && let Some(range) = Self::capabilities().effort_range()
        {
            let norm = Effort::normalize_from_range(native, range);
            point = point.with_effective_effort(Effort::Fixed(norm));
        }
        if let Some(native) = self.generic_effort() {
            point = point.with_effective_native_effort(native);
        }
        if let Some(level) = matched.and_then(DecodeComplexityOption::native_level) {
            point = point.with_effective_decode_level(level);
        }
        if let Some(cost) = matched.and_then(DecodeComplexityOption::decode_cost) {
            point = point.with_decode_cost(cost);
        }
        Ok(point)
    }

    /// Set the encode [`Fidelity`] — a lossy [`LossyTarget`](crate::encode::LossyTarget) or lossless.
    ///
    /// Infallible and **best-effort**: the codec honors targets it supports and
    /// substitutes or ignores unsupported ones. Read what it actually resolved
    /// to with [`resolved_target_fidelity`](Self::resolved_target_fidelity), or
    /// use [`try_with_fidelity`](Self::try_with_fidelity) to reject silent
    /// substitution.
    ///
    /// The default implementation is a no-op (for codecs without a fidelity
    /// control, e.g. fixed-lossless formats that report `None` from
    /// `resolved_target_fidelity` or override both methods to accept only
    /// `Fidelity::Lossless`).
    fn with_fidelity(self, _fidelity: Fidelity) -> Self {
        self
    }

    /// The fidelity the codec actually resolved to, or `None` if it has no
    /// fidelity control.
    fn resolved_target_fidelity(&self) -> Option<Fidelity> {
        None
    }

    /// Select a target only if the configuration reports that exact target.
    ///
    /// Rejects silent substitution and unreported support. This is a checked
    /// alternative to the published best-effort setter, not a promise that a
    /// metric score will be achieved or arbitrary pixels encoded losslessly.
    /// Content, descriptor, alpha and backend restrictions still apply at encode.
    /// Approximate metric targets remain approximate; a native quality value
    /// retains its codec-specific scale. No encode is attempted here.
    fn try_with_fidelity(
        self,
        target: Fidelity,
    ) -> Result<Self, crate::encode::FidelityTargetError> {
        target.validate_target()?;
        let configured = self.with_fidelity(target);
        match configured.resolved_target_fidelity() {
            Some(resolved) if resolved == target => Ok(configured),
            Some(resolved) => Err(crate::encode::FidelityTargetError::Substituted { resolved }),
            None => Err(crate::encode::FidelityTargetError::Unreported),
        }
    }

    /// Query checked target selection without changing this configuration.
    /// Has the same configuration-only scope as [`Self::try_with_fidelity`].
    fn check_fidelity_target(
        &self,
        target: Fidelity,
    ) -> Result<(), crate::encode::FidelityTargetError> {
        self.clone().try_with_fidelity(target).map(|_| ())
    }

    /// Select the first confirmed target from an explicit ordered preference list.
    /// Returns its index and a new configuration. Each attempt starts from this
    /// original configuration; failed candidates cannot alter subsequent ones.
    /// Every rejection is retained when no candidate succeeds. This does not
    /// encode pixels and must not be used to retry arbitrary encode failures.
    fn select_fidelity(
        &self,
        preferences: &[Fidelity],
    ) -> Result<(usize, Self), crate::encode::FidelitySelectionError> {
        crate::fidelity::select_target(preferences, |target| self.clone().try_with_fidelity(target))
    }

    /// Current alpha quality value, or `None` if unsupported.
    fn alpha_quality(&self) -> Option<f32> {
        None
    }

    /// Predict peak memory, wall time, and CPU-core scaling for encoding
    /// `image` on the `compute` environment.
    ///
    /// The returned [`ResourceEstimate`] is already adjusted for
    /// `compute.cores()` (its `time_ms` and peak terms fold in the codec's
    /// measured [`ThreadingInformation`](crate::estimate::ThreadingInformation)). The
    /// three inputs are expandable: this config carries the encode knobs
    /// (effort / quality / lossless / thread intent),
    /// [`ImageCharacteristics`] the image, and [`ComputeEnvironment`] the
    /// hardware.
    ///
    /// The default is [`ResourceEstimate::unknown`] — every field `None`,
    /// i.e. "this codec does not model its resource use." Codecs with a
    /// calibrated `heuristics` model override this (a quick option is to return
    /// [`ResourceEstimate::conservative`]`(image).at_cores(compute.cores())`).
    fn estimate_encode_resources(
        &self,
        image: &ImageCharacteristics,
        compute: &ComputeEnvironment,
    ) -> ResourceEstimate {
        let _ = (image, compute);
        ResourceEstimate::unknown()
    }

    /// Create a per-operation job, consuming the config.
    ///
    /// The job owns the config and all configuration set on it
    /// (stop token, limits, metadata).
    fn job(self) -> Self::Job;

    /// One-shot convenience: encode `pixels` with default job settings.
    ///
    /// Equivalent to `self.job().encoder()?.encode(pixels)`. For metadata,
    /// limits, cancellation, or streaming/animation encode, go through
    /// [`job()`](EncoderConfig::job).
    ///
    /// ```rust,ignore
    /// let out = zenjpeg::JpegEncoderConfig::new()
    ///     .with_fidelity(Fidelity::codec_quality(85.0))
    ///     .encode(pixels)?;
    /// ```
    fn encode(self, pixels: PixelView<'_>) -> Result<EncodeOutput, Self::Error>
    where
        Self: Sized,
    {
        self.job().encoder()?.encode(pixels)
    }
}

// ===========================================================================
// Encode job
// ===========================================================================

/// Per-operation encode job.
///
/// Created by [`EncoderConfig::job()`]. Binds metadata, limits, and
/// cancellation for a single encode operation. Produces a one-shot [`Encoder`],
/// a streaming [`RowEncoder`], or an [`AnimationFrameEncoder`].
pub trait EncodeJob: Sized {
    /// The codec-specific error type.
    type Error: core::error::Error + Send + Sync + 'static;

    /// Single-image one-shot encoder type.
    ///
    /// Animation-only codecs that do not support still encoding set
    /// `type Enc = Unsupported<Self::Error>`.
    type Enc: Encoder<Error = Self::Error> + 'static;

    /// Started row-level / streaming encoder type.
    ///
    /// Codecs that do not support row-level encoding set
    /// `type RowEnc = Unsupported<Self::Error>`.
    type RowEnc: RowEncoder<Error = Self::Error> + 'static;

    /// Full-frame animation encoder type.
    ///
    /// Codecs that do not support animation encoding set
    /// `type AnimationFrameEnc = Unsupported<Self::Error>`.
    ///
    /// Must be `'static` and `Send` — frame encoders own their configuration
    /// (clone configs, convert stop tokens to owned form). This lets
    /// callers use the encoder independently of the job's scope and across
    /// thread boundaries (e.g., in pipeline `Sink` implementations).
    type AnimationFrameEnc: AnimationFrameEncoder<Error = Self::Error> + Send + 'static;

    /// Retain progress, cancellation, phase planning and sharing for this job.
    /// Codecs must not erase this to a cancellation-only token.
    fn with_pulse(self, pulse: how_far::SharedPulse) -> Self;

    /// Override resource limits for this operation.
    fn with_limits(self, limits: ResourceLimits) -> Self;

    /// Configured resource limits, if retained by this job.
    ///
    /// Used by [`buffered_row_encoder`](Self::buffered_row_encoder) to cap
    /// full-raster buffering to [`ResourceLimits::max_memory_bytes`]. Default: `None`.
    fn resource_limits(&self) -> Option<ResourceLimits> {
        None
    }

    /// Apply every specified policy field, or reject without changing this job.
    ///
    /// The default accepts only [`EncodePolicy::none()`](crate::EncodePolicy::none)
    /// as a no-op. Codecs override this single primitive once they can enforce
    /// the requested fields; type-erased jobs delegate to the same primitive.
    /// Acceptance does not guarantee that content-dependent processing succeeds.
    fn try_set_policy(
        &mut self,
        policy: crate::EncodePolicy,
    ) -> Result<(), crate::UnsupportedOperation> {
        if policy != crate::EncodePolicy::none() {
            return Err(crate::UnsupportedOperation::EncodePolicy);
        }
        Ok(())
    }

    /// Builder form of [`try_set_policy`](Self::try_set_policy).
    ///
    /// A rejection consumes this builder. Use the mutable setter to retain it.
    fn try_with_policy(
        mut self,
        policy: crate::EncodePolicy,
    ) -> Result<Self, crate::UnsupportedOperation> {
        self.try_set_policy(policy)?;
        Ok(self)
    }

    /// Require a spatial representation, or reject without changing this job.
    ///
    /// Intrinsic orientation comes from the job's metadata; this does not set
    /// it a second time. Later metadata changes must honor the selected mode,
    /// or fail before output. Acceptance is not a streaming or memory promise:
    /// the effective plan must still describe acquisition before source reads.
    /// The default refuses even identity input because it cannot guarantee the
    /// behavior after later metadata changes. Type-erased jobs forward here.
    fn try_set_orientation_mode(
        &mut self,
        _mode: crate::encode::EncodeOrientation,
    ) -> Result<(), crate::UnsupportedOperation> {
        Err(crate::UnsupportedOperation::EncodeOrientation)
    }

    /// Builder form of [`Self::try_set_orientation_mode`].
    fn try_with_orientation_mode(
        mut self,
        mode: crate::encode::EncodeOrientation,
    ) -> Result<Self, crate::UnsupportedOperation> {
        self.try_set_orientation_mode(mode)?;
        Ok(self)
    }

    /// Require exact physical density, or an equivalent unknown-unit aspect
    /// ratio. Unsupported/rounded substitutions refuse and leave this job intact.
    /// A later conflicting configuration must refuse before publishing output.
    /// This does not resize pixels or change video sample aspect.
    fn try_set_resolution(
        &mut self,
        resolution: crate::Resolution,
    ) -> Result<(), crate::ResolutionError> {
        resolution.validate()?;
        Err(crate::ResolutionError::Unsupported)
    }

    /// Builder form of [`Self::try_set_resolution`]. A rejection consumes it.
    fn try_with_resolution(
        mut self,
        resolution: crate::Resolution,
    ) -> Result<Self, crate::ResolutionError> {
        self.try_set_resolution(resolution)?;
        Ok(self)
    }

    /// Replace metadata under a required retention policy, or leave this job unchanged.
    ///
    /// Unlike the best-effort setter, success obligates every encode path to
    /// retain the policy-filtered record, including HDR fields. Opaque retained
    /// blobs are byte-exact after the policy's documented EXIF reconciliation;
    /// typed values must remain equivalent without unrequested rounding. An
    /// explicitly requested orientation bake may normalize orientation to
    /// identity and reconcile its EXIF tag, but must actually transform pixels.
    /// Retention alone never authorizes baking or changing pixel interpretation.
    /// Discarded fields must not survive from a previous configuration.
    ///
    /// Conditions depending on later pixels, color conversion or configuration
    /// must be checked before affected output is published. Later setters cannot
    /// silently erase this obligation. Native validation errors retain their
    /// original cause. This does not certify unreported metadata or opaque blobs
    /// as PII-free, nor require absence of format-mandated color signaling.
    ///
    /// The default refuses even an empty record: it cannot promise to clear
    /// previously configured metadata. Static capabilities do not admit a request.
    fn try_set_metadata_policy(
        &mut self,
        _meta: Metadata,
        _policy: crate::MetadataPolicy,
    ) -> Result<(), BoxedError> {
        Err(alloc::boxed::Box::new(
            UnsupportedOperation::MetadataRetention,
        ))
    }

    /// Builder form of [`Self::try_set_metadata_policy`]. Rejection consumes it.
    /// Use the mutable setter when the configured job must survive refusal.
    fn try_with_metadata_policy(
        mut self,
        meta: Metadata,
        policy: crate::MetadataPolicy,
    ) -> Result<Self, BoxedError> {
        self.try_set_metadata_policy(meta, policy)?;
        Ok(self)
    }

    /// Attach raw, unfiltered metadata (ICC, EXIF, XMP) for best-effort
    /// embedding without policy checks.
    ///
    /// **Prefer [`try_with_metadata_policy`](Self::try_with_metadata_policy)**
    /// whenever policy-checked retention or PII stripping matters. This raw
    /// primitive embeds only the carriers the format supports and silently
    /// skips unsupported ones; callers that need to reuse `meta` should
    /// `.clone()` first (`Arc<[u8]>` makes cloning cheap).
    fn with_unfiltered_metadata(self, meta: Metadata) -> Self;

    /// Set animation canvas dimensions.
    ///
    /// For full-frame animation, this sets the expected frame dimensions.
    /// All pushed frames must match these dimensions. Default: canvas =
    /// first frame's dimensions.
    fn with_canvas_size(self, _width: u32, _height: u32) -> Self {
        self
    }

    /// Set animation loop count.
    ///
    /// - `Some(0)` = loop forever
    /// - `Some(n)` = play exactly `n` times in total, including the first play
    /// - `None` = format default
    ///
    /// Codecs must reject counts outside the format's range when the animation
    /// encoder is constructed, rather than truncating or wrapping them. GIF's
    /// wire count represents repeats after the first play and needs conversion.
    ///
    /// Must be set before [`animation_frame_encoder()`](EncodeJob::animation_frame_encoder)
    /// because formats write the loop count before frame data.
    fn with_loop_count(self, _count: Option<u32>) -> Self {
        self
    }

    /// Embed a gain map supplied as **decoded pixels** (UltraHDR / ISO 21496-1).
    ///
    /// The codec encodes [`gain_map.pixels`](crate::gainmap::DecodedGainMap::pixels)
    /// in its own image codec, serializes
    /// [`gain_map.metadata`](crate::gainmap::DecodedGainMap::metadata) (for example
    /// via `zenmeta::gainmap::serialize_iso21496_metadata`) for the
    /// target container, and muxes the result into the output. This is the
    /// universal entry point — pass-through across formats and tone-map/generate
    /// both reduce to it (decode/compute → pixels → here).
    ///
    /// # Errors
    ///
    /// **Fallible by design**, returning the codec's own [`Error`](Self::Error). The
    /// default rejects with [`UnsupportedOperation::GainMapEncode`] (built via the
    /// encoder's [`reject`](crate::encode::Encoder::reject)) — a codec (or build) that
    /// can't embed a gain map fails *loudly* rather than silently dropping it (a dropped
    /// gain map is lost HDR). Codecs that can embed override this to validate and store
    /// the gain map, returning their own error (e.g. an invalid channel count or
    /// dimension) for a bad one; the override is itself the support signal (query
    /// [`EncodeCapabilities::gain_map`](crate::EncodeCapabilities::gain_map) to know in
    /// advance). `self` is consumed on success, so the chain reads
    /// `config.job().with_gain_map_pixels(gm)?.try_with_metadata_policy(..)?`.
    ///
    /// **Geometry** comes from [`gain_map.pixels`](crate::gainmap::DecodedGainMap::pixels)
    /// (use the [`width`](crate::gainmap::DecodedGainMap::width) /
    /// [`height`](crate::gainmap::DecodedGainMap::height) /
    /// [`channels`](crate::gainmap::DecodedGainMap::channels) accessors); the
    /// `metadata` copies are advisory. **Fidelity**: the gain-map image is a smooth,
    /// low-frequency, single-channel *control signal* with a shallow rate–distortion
    /// knee around **q90** (measured: SSIM2 of the rendered HDR plateaus above ~q90,
    /// and re-compression stays sub-JND under cvvdp even at 5-stop headroom). Encode
    /// it at the base quality or near the knee — not lossless (wasted bytes) and not
    /// far below ~q90 (the rendered HDR falls off) — and lean on **downsampling**,
    /// the larger size lever. It is gain, not color — encode it **without** any
    /// color transform.
    fn with_gain_map_pixels(
        self,
        _gain_map: crate::gainmap::DecodedGainMap,
    ) -> Result<Self, Self::Error> {
        Err(<Self::Enc as Encoder>::reject(
            UnsupportedOperation::GainMapEncode,
        ))
    }

    /// Embed a gain map supplied as an **already-encoded image bitstream**.
    ///
    /// A fast path for pass-through: when
    /// [`gain_map.format`](crate::gainmap::GainMapSource::format) matches the
    /// codec's own image codec, the bytes are carried verbatim (re-muxed, with
    /// metadata re-serialized for the target container). When the formats differ
    /// the caller should decode the gain-map image to pixels and use
    /// [`with_gain_map_pixels`](Self::with_gain_map_pixels) instead.
    ///
    /// # Errors
    ///
    /// Fallible like [`with_gain_map_pixels`](Self::with_gain_map_pixels), returning the
    /// codec's own [`Error`](Self::Error): the default rejects with
    /// [`UnsupportedOperation::GainMapEncode`]. Codecs override to byte-carry a gain-map
    /// image in their own container and return `Ok` — returning their own error when the
    /// gain map's `format` doesn't match (decode to pixels and use
    /// [`with_gain_map_pixels`](Self::with_gain_map_pixels) then).
    ///
    /// **Base-invalidation hazard.** An encoded gain map is computed against one
    /// *specific* base rendition; if the base is re-encoded at a different fidelity
    /// the carried map can desync and reconstruct wrong HDR. Pass an encoded gain
    /// map through only when the base bytes are unchanged — otherwise recompute and
    /// use [`with_gain_map_pixels`](Self::with_gain_map_pixels).
    fn with_gain_map_encoded(
        self,
        _gain_map: crate::gainmap::GainMapSource,
    ) -> Result<Self, Self::Error> {
        Err(<Self::Enc as Encoder>::reject(
            UnsupportedOperation::GainMapEncode,
        ))
    }

    /// Access codec-specific extensions for this job.
    ///
    /// Returns a reference to a `'static` extension type stored inside
    /// the job. Callers downcast via `Any::downcast_ref` to the codec's
    /// extension type. Returns `None` if the codec has no extensions.
    ///
    /// The extension type must be `'static` (no borrowed data), but the
    /// *reference* borrows from the job, which is fine.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// if let Some(ext) = job.extensions() {
    ///     if let Some(jpeg) = ext.downcast_ref::<JpegEncodeExtensions>() {
    ///         // read codec-specific state
    ///     }
    /// }
    /// ```
    fn extensions(&self) -> Option<&dyn core::any::Any> {
        None
    }

    /// Mutable access to codec-specific extensions.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// if let Some(ext) = job.extensions_mut() {
    ///     if let Some(jpeg) = ext.downcast_mut::<JpegEncodeExtensions>() {
    ///         jpeg.optimize_huffman = true;
    ///     }
    /// }
    /// ```
    fn extensions_mut(&mut self) -> Option<&mut dyn core::any::Any> {
        None
    }

    /// Plan the exact configured job without constructing its native encoder.
    ///
    /// Bind the full image interpretation and actual destination access. Do not
    /// read pixels, publish bytes, allocate native image state or start workers.
    /// The caller must retain this same job and declaration through admission,
    /// then compare [`RowEncoder::plan`] from [`Self::row_encoder`] before any
    /// effects. Unknown carrier evidence is not proof of absence or privacy
    /// compliance.
    ///
    /// The default explicitly refuses. Planning uses the existing boxed error
    /// envelope so even jobs with no single-image encoder need no new associated
    /// type or error conversion. Preserve native errors and location traces in
    /// the box; never stringify them. Successful planning allocates no error box.
    fn plan_encode(
        &self,
        _declaration: &crate::encode::EncodeDeclaration,
    ) -> Result<crate::encode::EncodePlan, super::BoxedError> {
        Err(alloc::boxed::Box::new(
            crate::UnsupportedOperation::EncodePlanning,
        ))
    }

    /// Create a one-shot encoder for a single image.
    fn encoder(self) -> Result<Self::Enc, Self::Error>;

    /// Start a row-level / streaming encoder for `declaration`.
    ///
    /// Validates geometry, pixel format, color space, exact-depth claims, and
    /// destination [`OutputAccess`](crate::output_patch::OutputAccess) upfront.
    /// The returned [`RowEncoder`] is already started and exposes its committed
    /// [`EncodePlan`](crate::encode::EncodePlan) through [`RowEncoder::plan`].
    ///
    /// Codecs that do not support native row-level encoding reject with
    /// [`UnsupportedOperation::RowLevelEncode`]; callers that want row-pushing
    /// over whole-frame codecs can use
    /// [`buffered_row_encoder`](Self::buffered_row_encoder).
    fn row_encoder(
        self,
        declaration: &crate::encode::EncodeDeclaration,
    ) -> Result<Self::RowEnc, Self::Error>;

    /// Wrap this job's one-shot [`Encoder`] in a [`BufferedRowEncoder`](crate::encode::BufferedRowEncoder)
    /// so rows can be pushed to any codec (including whole-frame formats).
    ///
    /// Buffers the full raster in memory (`OutputTiming::AT_FINISH`) and
    /// passes it to [`Encoder::encode_in_place`] on completion. Honors
    /// [`ResourceLimits::max_memory_bytes`] when reported by
    /// [`resource_limits`](Self::resource_limits).
    fn buffered_row_encoder(
        self,
        declaration: &crate::encode::EncodeDeclaration,
    ) -> Result<
        crate::encode::BufferedRowEncoder<Self::Enc>,
        crate::encode::BufferedRowError<Self::Error>,
    > {
        let max_bytes = self
            .resource_limits()
            .and_then(|l| l.max_memory_bytes)
            .map_or(usize::MAX, |b| usize::try_from(b).unwrap_or(usize::MAX));
        let enc = self
            .encoder()
            .map_err(crate::encode::BufferedRowError::Encoder)?;
        crate::encode::BufferedRowEncoder::with_max_bytes(enc, declaration, max_bytes)
    }

    /// One-shot: encode `pixels` with this job's configuration.
    ///
    /// The common tail after `try_with_metadata_policy` / `with_limits` /
    /// `try_with_policy` — equivalent to `self.encoder()?.encode(pixels)`. This is
    /// the job-level analog of [`EncoderConfig::encode`], which encodes with
    /// *default* job settings; use this when you have configured the job first.
    /// For streaming row-push or animation, take the encoder yourself with
    /// [`row_encoder()`](Self::row_encoder) /
    /// [`animation_frame_encoder()`](Self::animation_frame_encoder).
    fn encode(self, pixels: PixelView<'_>) -> Result<EncodeOutput, Self::Error> {
        self.encoder()?.encode(pixels)
    }

    /// One-shot: encode `pixels` with this job's configuration, appending the
    /// encoded bytes into `out` and returning the number of bytes appended.
    ///
    /// Equivalent to `self.encoder()?.encode_into(pixels, out)`. See
    /// [`Encoder::encode_into`](crate::encode::Encoder::encode_into).
    fn encode_into(
        self,
        pixels: PixelView<'_>,
        out: &mut alloc::vec::Vec<u8>,
    ) -> Result<usize, Self::Error> {
        self.encoder()?.encode_into(pixels, out)
    }

    /// Create a full-frame animation encoder.
    ///
    /// Set loop count and canvas size before calling this.
    fn animation_frame_encoder(self) -> Result<Self::AnimationFrameEnc, Self::Error>;

    // --- Type-erased convenience methods ---

    /// Erase this configured job without cloning it or creating an encoder.
    ///
    /// Use this after codec-specific job settings (for example scratch storage)
    /// and before passing the job to a codec-agnostic driver. Any retained plan
    /// and job-owned resources move into the existing shared adapter unchanged.
    /// Erasure performs no planning, validation or native startup; later calls
    /// preserve their normal errors and admission requirements.
    ///
    /// The returned job can move to another thread. The job must own its data
    /// and implement `Send`; borrowed or non-`Send` jobs can use typed drivers.
    /// Codecs without animation or row encoding use `Unsupported<Self::Error>`.
    /// This allocates one adapter box and does not clone codec configuration.
    ///
    /// Unlike [`dyn_encoder`](Self::dyn_encoder), this leaves encoder creation
    /// to the driver, after its admission checks.
    fn into_dyn_job(self) -> Box<dyn DynEncodeJob + Send>
    where
        Self: Send + 'static,
        Self::Enc: Send,
        Self::RowEnc: Send,
    {
        super::dyn_encoding::erase_send_job(self)
    }

    /// Create a type-erased one-shot encoder.
    ///
    /// Returns a boxed [`DynEncoder`] that accepts any [`PixelView`](zenpixels::PixelView)
    /// (type-erased) and produces encoded output. All configuration —
    /// both universal ([`EncoderConfig::with_fidelity`]) and
    /// codec-specific (methods on the concrete config type) — is
    /// applied *before* this call.
    fn dyn_encoder(self) -> Result<Box<dyn DynEncoder>, BoxedError>
    where
        Self::Enc: Send,
    {
        let enc = self.encoder().map_err(|e| Box::new(e) as BoxedError)?;
        Ok(Box::new(super::dyn_encoding::EncoderShim(enc)))
    }

    /// Create a type-erased started row encoder for `declaration`.
    ///
    /// Validates `declaration`'s format and exact-depth claim before invoking
    /// [`Self::row_encoder`].
    fn dyn_row_encoder(
        self,
        declaration: &crate::encode::EncodeDeclaration,
    ) -> Result<Box<dyn DynRowEncoder>, BoxedError>
    where
        Self::RowEnc: Send,
    {
        declaration.validate_format()?;
        declaration.validate_exact_depth()?;
        let enc = self
            .row_encoder(declaration)
            .map_err(|e| Box::new(e) as BoxedError)?;
        Ok(Box::new(RowEncoderShim(enc)))
    }

    /// Create a type-erased full-frame animation encoder.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// let mut enc = config.job()
    ///     .with_loop_count(Some(0))
    ///     .dyn_animation_frame_encoder()?;
    ///
    /// enc.push_frame(frame1_pixels, FrameDuration::from_millis(100), None)?;
    /// enc.push_frame(frame2_pixels, FrameDuration::from_millis(100), None)?;
    /// let output = enc.finish(None)?;
    /// ```
    fn dyn_animation_frame_encoder(self) -> Result<Box<dyn DynAnimationFrameEncoder>, BoxedError> {
        let enc = self
            .animation_frame_encoder()
            .map_err(|e| Box::new(e) as BoxedError)?;
        Ok(Box::new(AnimationFrameEncoderShim(enc)))
    }
}
