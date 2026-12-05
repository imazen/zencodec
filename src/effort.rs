//! Algebraic encode effort: fixed-process levels (including `> 1.0` archival
//! tiers), size-adaptive curves, deterministic cross-machine work budgets, and
//! per-config discrete effort discovery.
//!
//! [`Effort`] replaces codec-specific integer effort knobs with a single
//! request passed to [`EncoderConfig::try_with_effort`](crate::encode::EncoderConfig::try_with_effort)
//! or [`EncodeParams::with_effort`](crate::encode::EncodeParams::with_effort).
//!
//! Four shapes are included:
//! - **[`Fixed`](Effort::Fixed)** — open-ended non-negative scale (`0.0`
//!   fastest, `0.5` balanced, `1.0` max practical, `> 1.0` unreasonably slow
//!   archival/research tiers). Deterministic across machines.
//! - **[`Adaptive`](Effort::Adaptive)** — deterministic image-size scaling
//!   anchored at 1 MP (`1_000_000` pixels): higher effort on smaller images
//!   (capped at `base.max(1.0)`), lower effort on larger images. Deterministic
//!   across machines.
//! - **[`Work`](Effort::Work)** — deterministic cross-machine compute budget
//!   ([`WorkBudget`], `1` unit ≈ `1 ms` on
//!   [`ComputeEnvironment::conservative()`](crate::estimate::ComputeEnvironment::conservative)),
//!   evaluated independently of host core count or CPU speed so output bytes
//!   stay identical across machines. Codecs must only accept `Work` when they
//!   have a calibrated deterministic work meter (`EffortSupport::supports_work_budget`).
//! - **[`CodecSpecific`](Effort::CodecSpecific)** — explicit codec-native integer
//!   effort dial.
//!
//! Codecs enumerate discrete, useful stops for their current configuration via
//! [`EncoderConfig::supported_efforts`](crate::encode::EncoderConfig::supported_efforts)
//! (`EffortSupport` / `EffortStep`) so UIs and sweeps expose meaningful choices
//! without raw dense integer ranges or duplicate presets.
//!
//! # Interaction with [`ResourceLimits`](crate::ResourceLimits)
//!
//! - `Effort` carries zero memory caps (`ResourceLimits` is the sole authority
//!   for memory, output size, and threading ceilings).
//! - **Byte-neutral adaptation** (using fewer threads, streaming scratch, or
//!   fallible allocation) is permitted to stay inside limits.
//! - **Output-changing conflicts fail closed:** deterministic `Effort` must
//!   never be silently downgraded to fit `max_memory_bytes` or `max_output_bytes`
//!   — codecs must refuse with `LimitExceeded` instead of silently changing
//!   output bytes across workers.

use alloc::borrow::Cow;
use core::fmt;

use crate::capabilities::UnsupportedOperation;
use crate::error::{CategorizedError, ErrorCategory, InvalidKind, RequestError};
use crate::estimate::ImageCharacteristics;

/// Algebraic encoder effort request.
///
/// Apply with [`EncoderConfig::try_with_effort`](crate::encode::EncoderConfig::try_with_effort)
/// or [`EncodeParams::with_effort`](crate::encode::EncodeParams::with_effort),
/// probe without consuming `self` via
/// [`EncoderConfig::check_effort`](crate::encode::EncoderConfig::check_effort),
/// inspect configured intent with
/// [`EncoderConfig::effort`](crate::encode::EncoderConfig::effort), and inspect
/// resolved geometry-aware effort via
/// [`EncoderConfig::try_resolve_operating_point`](crate::encode::EncoderConfig::try_resolve_operating_point).
///
/// `#[non_exhaustive]`: predictive wall/CPU `TimeBudget` targets are
/// deferred cleanly (see the reserved block at the bottom of `effort.rs`).
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum Effort {
    /// Fixed-process effort on an open-ended non-negative scale (`>= 0.0`):
    /// - `0.0` — fastest preset
    /// - `0.5` — balanced default
    /// - `1.0` — slowest practical preset
    /// - `> 1.0` — unreasonably slow approaches (archival, research, brute-force)
    ///
    /// Legacy codecs declaring an [`effort_range`](crate::encode::EncodeCapabilities::effort_range)
    /// accept `0.0..=1.0` and reject `> 1.0` with [`EffortError::Unsupported`]
    /// unless overridden natively.
    Fixed(f32),

    /// Size-adaptive effort centered on `base` at 1 MP (`1_000_000` pixels):
    /// spends more work on smaller images (capped at `base.max(1.0)`) and less
    /// work on larger images. Deterministic across machines.
    ///
    /// For still images and fixed-length animations, total pixel count is
    /// `width * height * frame_count`. Streaming animations with an unknown
    /// frame count may refuse with [`UnsupportedOperation::Effort`] at startup
    /// if the encoder cannot defer effort selection until frame count is known.
    Adaptive(f32),

    /// Machine-deterministic work-unit budget (`1` unit ≈ `1 ms` on
    /// [`ComputeEnvironment::conservative()`](crate::estimate::ComputeEnvironment::conservative)),
    /// ignoring host core count and host speed so output bytes stay identical
    /// across machines.
    ///
    /// Codecs should only accept `Work` when backed by a calibrated
    /// deterministic work meter (not wall-clock timers or uncalibrated timing
    /// estimates) and advertise [`EffortSupport::supports_work_budget`].
    Work(WorkBudget),

    /// The codec's **native** fixed-process effort integer, on its own scale.
    ///
    /// Unlike legacy [`with_generic_effort`](crate::encode::EncoderConfig::with_generic_effort),
    /// `CodecSpecific` is never silently forwarded through a mismatched generic
    /// range by default: codecs must explicitly accept their native scale.
    CodecSpecific(i32),
}

impl Effort {
    /// Fastest fixed-process effort (`0.0`).
    pub const FASTEST: Self = Self::Fixed(0.0);
    /// Fast fixed-process effort (`0.25`).
    pub const FAST: Self = Self::Fixed(0.25);
    /// Balanced fixed-process effort (`0.5`).
    pub const BALANCED: Self = Self::Fixed(0.5);
    /// High fixed-process effort (`0.75`).
    pub const HIGH: Self = Self::Fixed(0.75);
    /// Slowest practical fixed-process effort (`1.0`).
    pub const MAX_PRACTICAL: Self = Self::Fixed(1.0);
    /// Representative archival / unreasonably slow fixed-process effort (`1.5`).
    pub const ARCHIVAL: Self = Self::Fixed(1.5);
    /// Anchor total pixel count for [`Effort::Adaptive`] (`1_000_000` = 1 MP).
    pub const ADAPTIVE_REFERENCE_PIXELS: u64 = 1_000_000;
    /// Effort shift per `4×` change in total pixel count (2× linear scale) for [`Effort::Adaptive`].
    pub const ADAPTIVE_STEP_PER_QUADRUPLE: f32 = 0.25;

    /// Fixed-process effort (`>= 0.0`; `> 1.0` selects unreasonably slow modes).
    #[must_use]
    pub const fn fixed(level: f32) -> Self {
        Self::Fixed(level)
    }

    /// Fixed-process effort expressed as an integer percentage (`0` = fastest,
    /// `50` = balanced, `100` = max practical, `> 100` = archival/research).
    #[must_use]
    pub const fn fixed_percent(percent: u16) -> Self {
        Self::Fixed(percent as f32 / 100.0)
    }

    /// Size-adaptive effort centered on `base` at 1 MP (`1_000_000` pixels).
    #[must_use]
    pub const fn adaptive(base: f32) -> Self {
        Self::Adaptive(base)
    }

    /// Size-adaptive effort expressed as an integer percentage at 1 MP (`0`..`100`
    /// practical, `> 100` archival).
    #[must_use]
    pub const fn adaptive_percent(percent: u16) -> Self {
        Self::Adaptive(percent as f32 / 100.0)
    }

    /// Deterministic per-image work-unit budget.
    #[must_use]
    pub const fn work(units: u64) -> Self {
        Self::Work(WorkBudget::PerImage(units))
    }

    /// Deterministic per-megapixel work-unit budget.
    #[must_use]
    pub const fn work_per_megapixel(units: u64) -> Self {
        Self::Work(WorkBudget::PerMegapixel(units))
    }

    /// Native codec-specific fixed-process integer effort.
    #[must_use]
    pub const fn codec_specific(effort: i32) -> Self {
        Self::CodecSpecific(effort)
    }

    /// Validate that floating-point effort values are finite and `>= 0.0`.
    pub fn validate(self) -> Result<(), EffortError> {
        match self {
            Self::Fixed(level) | Self::Adaptive(level) => {
                if level.is_finite() && level >= 0.0 {
                    Ok(())
                } else {
                    Err(EffortError::InvalidValue)
                }
            }
            Self::Work(_) | Self::CodecSpecific(_) => Ok(()),
        }
    }

    /// Canonical deterministic adaptive curve for [`Effort::Adaptive`]:
    /// given `base` (effort at `1_000_000` pixels), shifts by `0.25` per `4×`
    /// change in `total_pixels`, clamped to `[0.0, if base > 1.0 { base } else { 1.0 }]`.
    /// Continuous at `base == 0.0` (e.g. `0.25` at 250 Kpx, `0.0` at `>= 1 MP`).
    #[must_use]
    pub fn adaptive_level_for_pixels(base: f32, total_pixels: u64) -> f32 {
        if !base.is_finite() || base < 0.0 {
            return 0.0;
        }
        let hi = if base > 1.0 { base } else { 1.0 };
        let px = total_pixels.max(1) as f64;
        let ref_px = Self::ADAPTIVE_REFERENCE_PIXELS as f64;
        let quadruples = log2_pos(px / ref_px) * 0.5;
        let raw = (base as f64 - (Self::ADAPTIVE_STEP_PER_QUADRUPLE as f64) * quadruples) as f32;
        let clamped = raw.clamp(0.0, hi);
        if clamped == 0.0 { 0.0 } else { clamped }
    }

    /// Canonical deterministic adaptive curve evaluated for `image` (multiplying
    /// frame pixel count by `frame_count()`).
    #[must_use]
    pub fn adaptive_level_for_image(base: f32, image: &ImageCharacteristics) -> f32 {
        let total = image
            .pixels()
            .saturating_mul(u64::from(image.frame_count().max(1)));
        Self::adaptive_level_for_pixels(base, total)
    }

    /// Map a normalized fixed-process effort level in `0.0..=1.0` onto an
    /// inclusive integer range `[fastest, max_practical]` using deterministic
    /// rounding.
    ///
    /// Supports both ascending ranges (e.g. `[0, 10]` where higher = slower)
    /// and inverted speed ranges (e.g. AV1 `[10, 0]` where lower = slower).
    ///
    /// Codecs overriding [`EncoderConfig::try_with_effort`](crate::encode::EncoderConfig::try_with_effort)
    /// can reuse this helper directly so `Fixed` and `Adaptive` share identical
    /// tier boundaries with the default compatibility bridge.
    #[must_use]
    pub fn map_level_to_range(level: f32, range: [i32; 2]) -> i32 {
        let [fastest, max_practical] = range;
        if !level.is_finite() {
            return fastest;
        }
        let frac = (level as f64).clamp(0.0, 1.0);
        if frac == 0.0 {
            return fastest;
        }
        if frac == 1.0 {
            return max_practical;
        }
        let span = max_practical as i64 - fastest as i64;
        let offset = if span >= 0 {
            (frac * span as f64 + 0.5) as i64
        } else {
            (frac * span as f64 - 0.5) as i64
        };
        let (lo, hi) = if fastest <= max_practical {
            (fastest as i64, max_practical as i64)
        } else {
            (max_practical as i64, fastest as i64)
        };
        (fastest as i64 + offset).clamp(lo, hi) as i32
    }

    /// Normalize a native integer effort/speed value back into `0.0..=1.0`
    /// over an inclusive range `[fastest, max_practical]`.
    ///
    /// Exact inverse of [`map_level_to_range`](Self::map_level_to_range):
    /// supports both ascending ranges (e.g. `[0, 10]` where higher = slower)
    /// and inverted speed ranges (e.g. AV1 `[10, 0]` where lower = slower).
    #[must_use]
    pub fn normalize_from_range(native: i32, range: [i32; 2]) -> f32 {
        let [fastest, max_practical] = range;
        let span = max_practical as i64 - fastest as i64;
        if span == 0 {
            return 0.0;
        }
        let norm = ((native as i64 - fastest as i64) as f64 / span as f64).clamp(0.0, 1.0) as f32;
        if norm == 0.0 { 0.0 } else { norm }
    }
}

/// Deterministic cross-machine compute budget for [`Effort::Work`].
///
/// One unit corresponds to roughly `1 ms` on a single-core reference baseline
/// ([`ComputeEnvironment::conservative()`](crate::estimate::ComputeEnvironment::conservative)).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum WorkBudget {
    /// Total work units allowed for the entire image / animation.
    PerImage(u64),
    /// Work units allowed per megapixel (`pixels * frame_count / 1_000_000`).
    PerMegapixel(u64),
}

impl WorkBudget {
    /// Resolve this budget to total work units for `image` (accounting for
    /// animation frame count), saturating cleanly at `u64::MAX`.
    #[must_use]
    pub fn budget_for_image(self, image: &ImageCharacteristics) -> u64 {
        match self {
            Self::PerImage(units) => units,
            Self::PerMegapixel(units_per_mp) => {
                let total_pixels = u128::from(image.pixels())
                    .saturating_mul(u128::from(image.frame_count().max(1)));
                let q = u128::from(units_per_mp / 1_000_000);
                let r = u128::from(units_per_mp % 1_000_000);
                let total = q
                    .saturating_mul(total_pixels)
                    .saturating_add(r.saturating_mul(total_pixels) / 1_000_000);
                if total > u128::from(u64::MAX) {
                    u64::MAX
                } else {
                    total as u64
                }
            }
        }
    }
}

/// A single discrete, curated effort stop advertised by a configured encoder.
///
/// Codecs list only genuinely distinct, useful stops (fastest to slowest) in
/// [`EffortSupport`] so UIs, CLIs, and operating-point sweeps never have to
/// guess step counts or sweep hundreds of redundant raw integer settings.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct EffortStep {
    effort: Effort,
    label: &'static str,
    archival: bool,
    native_effort: Option<i32>,
}

impl EffortStep {
    /// Create a practical (non-archival) effort stop with a short human label.
    #[must_use]
    pub const fn new(effort: Effort, label: &'static str) -> Self {
        Self {
            effort,
            label,
            archival: false,
            native_effort: None,
        }
    }

    /// Mark whether this stop is an archival / unreasonably slow tier (`> 1.0`).
    #[must_use]
    pub const fn with_archival(mut self, archival: bool) -> Self {
        self.archival = archival;
        self
    }

    /// Attach the codec-native integer effort corresponding to this stop.
    #[must_use]
    pub const fn with_native_effort(mut self, native: i32) -> Self {
        self.native_effort = Some(native);
        self
    }

    /// The [`Effort`] value to pass to
    /// [`EncoderConfig::try_with_effort`](crate::encode::EncoderConfig::try_with_effort).
    #[must_use]
    pub const fn effort(&self) -> Effort {
        self.effort
    }

    /// Short human-readable label for UIs / CLIs (e.g. `"fast"`, `"balanced"`, `"zopfli"`).
    #[must_use]
    pub const fn label(&self) -> &'static str {
        self.label
    }

    /// Whether this stop represents an archival / unreasonably slow tier (`> 1.0`).
    #[must_use]
    pub const fn is_archival(&self) -> bool {
        self.archival
    }

    /// Codec-native integer effort associated with this stop, if applicable.
    #[must_use]
    pub const fn native_effort(&self) -> Option<i32> {
        self.native_effort
    }
}

/// Per-configuration effort capabilities and discrete curated stops.
///
/// Returned by [`EncoderConfig::supported_efforts`](crate::encode::EncoderConfig::supported_efforts)
/// and [`DynEncoderConfig::dyn_supported_efforts`](crate::encode::DynEncoderConfig::dyn_supported_efforts).
/// Because discovery runs on a configured `&self`, the advertised steps shrink
/// automatically when active settings (e.g. lossless mode, active AV1 backend,
/// or [`DecodeComplexity::Fastest`](crate::encode::DecodeComplexity::Fastest))
/// collapse or disable effort knobs.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct EffortSupport {
    steps: Cow<'static, [EffortStep]>,
    max_fixed: Option<f32>,
    supports_adaptive: bool,
    supports_work_budget: bool,
    native_range: Option<[i32; 2]>,
}

impl EffortSupport {
    /// No effort control supported in the current configuration.
    #[must_use]
    pub const fn unsupported() -> Self {
        Self {
            steps: Cow::Borrowed(&[]),
            max_fixed: None,
            supports_adaptive: false,
            supports_work_budget: false,
            native_range: None,
        }
    }

    /// Build from a static slice of curated discrete stops (fastest to slowest).
    #[must_use]
    pub const fn from_static(steps: &'static [EffortStep]) -> Self {
        Self {
            steps: Cow::Borrowed(steps),
            max_fixed: Some(1.0),
            supports_adaptive: false,
            supports_work_budget: false,
            native_range: None,
        }
    }

    /// Build from an owned/borrowed list of discrete stops (fastest to slowest).
    #[must_use]
    pub fn new(steps: impl Into<Cow<'static, [EffortStep]>>) -> Self {
        Self {
            steps: steps.into(),
            max_fixed: Some(1.0),
            supports_adaptive: false,
            supports_work_budget: false,
            native_range: None,
        }
    }

    /// Maximum supported [`Effort::Fixed`] level (e.g. `Some(1.0)` practical-only,
    /// `Some(2.0)` with archival tiers, or `None` if `Fixed` is unsupported).
    #[must_use]
    pub const fn with_max_fixed(mut self, max_fixed: Option<f32>) -> Self {
        self.max_fixed = max_fixed;
        self
    }

    /// Declare whether [`Effort::Adaptive`] is supported for this config.
    #[must_use]
    pub const fn with_adaptive(mut self, supported: bool) -> Self {
        self.supports_adaptive = supported;
        self
    }

    /// Declare whether calibrated deterministic [`Effort::Work`] budgets are
    /// supported for this config.
    #[must_use]
    pub const fn with_work_budget(mut self, supported: bool) -> Self {
        self.supports_work_budget = supported;
        self
    }

    /// Inclusive codec-native integer range accepted by [`Effort::CodecSpecific`].
    ///
    /// Distinct from legacy [`EncodeCapabilities::effort_range`](crate::encode::EncodeCapabilities::effort_range),
    /// which describes the legacy `with_generic_effort` dial.
    #[must_use]
    pub const fn with_native_range(mut self, range: [i32; 2]) -> Self {
        self.native_range = Some(range);
        self
    }

    /// Curated discrete effort stops for this configuration, ordered fastest to slowest.
    #[must_use]
    pub fn steps(&self) -> &[EffortStep] {
        &self.steps
    }

    /// Maximum supported [`Effort::Fixed`] level, or `None` if `Fixed` is unsupported.
    #[must_use]
    pub const fn max_fixed(&self) -> Option<f32> {
        self.max_fixed
    }

    /// Whether [`Effort::Adaptive`] is supported for this configuration.
    #[must_use]
    pub const fn supports_adaptive(&self) -> bool {
        self.supports_adaptive
    }

    /// Whether calibrated deterministic [`Effort::Work`] is supported.
    #[must_use]
    pub const fn supports_work_budget(&self) -> bool {
        self.supports_work_budget
    }

    /// Inclusive codec-native integer range for [`Effort::CodecSpecific`], if any.
    #[must_use]
    pub const fn native_range(&self) -> Option<[i32; 2]> {
        self.native_range
    }

    /// Whether any effort control is advertised for this configuration.
    #[must_use]
    pub fn is_supported(&self) -> bool {
        !self.steps.is_empty()
            || self.max_fixed.is_some()
            || self.supports_adaptive
            || self.supports_work_budget
            || self.native_range.is_some()
    }
}

/// Why an [`Effort`] request was rejected by a configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum EffortError {
    /// Effort parameters contain NaN, infinity, or a negative level.
    InvalidValue,
    /// This encoder does not support the requested effort value or mode.
    Unsupported,
}

impl fmt::Display for EffortError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidValue => f.write_str("effort must be finite and non-negative"),
            Self::Unsupported => f.write_str("requested effort value or mode is not supported"),
        }
    }
}

impl core::error::Error for EffortError {}

impl CategorizedError for EffortError {
    fn codec_name(&self) -> Option<&'static str> {
        None
    }

    fn category(&self) -> ErrorCategory {
        match self {
            Self::InvalidValue => {
                ErrorCategory::Request(RequestError::Invalid(InvalidKind::Parameters))
            }
            Self::Unsupported => {
                ErrorCategory::Request(RequestError::Unsupported(UnsupportedOperation::Effort))
            }
        }
    }
}

/// Fast `#![no_std]` base-2 logarithm for finite positive `x`, exact at powers of 2.
fn log2_pos(mut x: f64) -> f64 {
    if !x.is_finite() || x <= 0.0 {
        return 0.0;
    }
    let mut exp_bias = 1023i32;
    let mut bits = x.to_bits();
    if ((bits >> 52) & 0x7ff) == 0 {
        x *= 18_014_398_509_481_984.0_f64;
        bits = x.to_bits();
        exp_bias += 54;
    }
    let k = (((bits >> 52) & 0x7ff) as i32 - exp_bias) as f64;
    let m = f64::from_bits((bits & ((1u64 << 52) - 1)) | (1023u64 << 52));
    if m == 1.0 {
        return k;
    }
    let s = (m - 1.0) / (m + 1.0);
    let s2 = s * s;
    let poly = 1.0
        + s2 * (1.0 / 3.0
            + s2 * (1.0 / 5.0 + s2 * (1.0 / 7.0 + s2 * (1.0 / 9.0 + s2 * (1.0 / 11.0)))));
    k + (2.0 * s * poly) * core::f64::consts::LOG2_E
}

// ═════════════════════════════════════════════════════════════════════════════
// DEFERRED DESIGN — host-adaptive `Effort::Time(TimeBudget)`.
//
// Deferred until resource-estimate calibration is broad enough across codecs
// and wall-vs-CPU + ThreadingPolicy clamping rules are wired end-to-end.
//
//   Effort::Time(TimeBudget)
//   enum TimeBudget {
//       Wall(Duration),
//       WallPerMegapixel(Duration),
//       Cpu(Duration),
//       CpuPerMegapixel(Duration),
//   }
//
// Unlike `Fixed`, `Adaptive`, and `Work`, `Time` intentionally adapts to the
// caller's `ComputeEnvironment` (cores clamped to 1 under Sequential, and
// candidate efforts filtered against `ResourceLimits::max_memory_bytes`).
// ═════════════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;
    use zenpixels::SampleLayout;

    #[test]
    fn effort_validation_and_categories() {
        assert_eq!(Effort::FASTEST.validate(), Ok(()));
        assert_eq!(Effort::BALANCED.validate(), Ok(()));
        assert_eq!(Effort::ARCHIVAL.validate(), Ok(()));
        assert_eq!(Effort::adaptive(1.5).validate(), Ok(()));
        assert_eq!(Effort::work(250).validate(), Ok(()));
        assert_eq!(Effort::work_per_megapixel(100).validate(), Ok(()));
        assert_eq!(Effort::codec_specific(-3).validate(), Ok(()));

        assert_eq!(
            Effort::Fixed(-0.01).validate(),
            Err(EffortError::InvalidValue)
        );
        assert_eq!(
            Effort::Fixed(f32::NAN).validate(),
            Err(EffortError::InvalidValue)
        );
        assert_eq!(
            Effort::Adaptive(f32::INFINITY).validate(),
            Err(EffortError::InvalidValue)
        );

        assert_eq!(
            EffortError::InvalidValue.category(),
            ErrorCategory::Request(RequestError::Invalid(InvalidKind::Parameters))
        );
        assert_eq!(
            EffortError::Unsupported.category(),
            ErrorCategory::Request(RequestError::Unsupported(UnsupportedOperation::Effort))
        );
    }

    #[test]
    fn adaptive_curve_and_work_budget_scaling() {
        assert_eq!(Effort::adaptive_level_for_pixels(0.5, 1_000_000), 0.5);
        assert_eq!(Effort::adaptive_level_for_pixels(0.0, 1_000_000), 0.0);
        assert_eq!(Effort::adaptive_level_for_pixels(0.0, 250_000), 0.25);
        assert_eq!(Effort::adaptive_level_for_pixels(0.5, 250_000), 0.75);
        assert_eq!(Effort::adaptive_level_for_pixels(0.5, 62_500), 1.0);
        assert_eq!(Effort::adaptive_level_for_pixels(0.5, 256), 1.0); // default safety cap
        assert_eq!(Effort::adaptive_level_for_pixels(0.5, 4_000_000), 0.25);
        assert_eq!(Effort::adaptive_level_for_pixels(0.5, 16_000_000), 0.0);
        assert_eq!(Effort::adaptive_level_for_pixels(1.5, 1_000_000), 1.5);
        assert!(!Effort::adaptive_level_for_pixels(0.5, u64::MAX).is_sign_negative());

        let rgb8 = crate::helpers::codec_spec(SampleLayout::RGB8);
        let img1 = ImageCharacteristics::new(1000, 1000, rgb8.clone());
        let anim4 = ImageCharacteristics::new(1000, 1000, rgb8).with_frame_count(4);
        assert_eq!(WorkBudget::PerImage(500).budget_for_image(&anim4), 500);
        assert_eq!(WorkBudget::PerMegapixel(100).budget_for_image(&img1), 100);
        assert_eq!(WorkBudget::PerMegapixel(100).budget_for_image(&anim4), 400);
        assert_eq!(Effort::adaptive_level_for_image(0.5, &anim4), 0.25);
    }

    #[test]
    fn map_level_to_range_and_support_builders() {
        assert_eq!(Effort::map_level_to_range(0.0, [0, 10]), 0);
        assert_eq!(Effort::map_level_to_range(0.5, [0, 10]), 5);
        assert_eq!(Effort::map_level_to_range(1.0, [0, 10]), 10);
        assert_eq!(Effort::map_level_to_range(0.0, [1, 10]), 1);
        assert_eq!(Effort::map_level_to_range(0.5, [1, 10]), 6);
        assert_eq!(Effort::map_level_to_range(1.0, [1, 10]), 10);
        // Inverted AV1 speed range [fastest=10, max_practical=0]:
        assert_eq!(Effort::map_level_to_range(0.0, [10, 0]), 10);
        assert_eq!(Effort::map_level_to_range(0.5, [10, 0]), 5);
        assert_eq!(Effort::map_level_to_range(1.0, [10, 0]), 0);

        static STEPS: [EffortStep; 2] = [
            EffortStep::new(Effort::FASTEST, "fast").with_native_effort(1),
            EffortStep::new(Effort::ARCHIVAL, "archival")
                .with_archival(true)
                .with_native_effort(115),
        ];
        let support = EffortSupport::from_static(&STEPS)
            .with_max_fixed(Some(2.0))
            .with_adaptive(true)
            .with_native_range([0, 200]);
        assert!(support.is_supported());
        assert_eq!(support.steps().len(), 2);
        assert!(!support.steps()[0].is_archival());
        assert!(support.steps()[1].is_archival());
        assert_eq!(support.steps()[1].native_effort(), Some(115));
        assert_eq!(support.max_fixed(), Some(2.0));
        assert!(support.supports_adaptive());
        assert!(!support.supports_work_budget());
        assert_eq!(support.native_range(), Some([0, 200]));
        assert!(!EffortSupport::unsupported().is_supported());
    }
}
