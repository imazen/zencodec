//! Integration tests for compositional `CustomCodecParams`, `ConflictPolicy`,
//! transparent `ResolutionAdjustment`s, `ContentClass`-aware `relative_file_size`,
//! row-safe `resolved_fingerprint`, combinatorial collapsing, `ResourceLimits`,
//! `EncodePlan` resequencing, and `select_encode_params` fallback.

extern crate alloc;
use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::panic::{RefUnwindSafe, UnwindSafe};

use zencodec::advanced::{ImageEncodeRole, RegistrationId};
use zencodec::encode::{
    BoxedError, ConflictPolicy, ConflictResolution, CustomCodecParams, CustomParamsError,
    DecodeComplexity, DecodeComplexityError, DecodeComplexityOption, DecodeComplexitySet,
    DynEncodeJob, DynEncoderConfig, Effort, EffortError, EffortStep, EffortSupport,
    EncodeCapabilities, EncodeDeclaration, EncodeJob, EncodeOutput, EncodeParams,
    EncodeParamsError, EncodePlan, Encoder, EncoderConfig, Fidelity, FidelityTargetError,
    InputRetention, OperatingPoint, OutputTiming, ParamsRejectionStage, ParamsSelectionError,
    ResolutionAdjustment, ResolutionAxis, Unsupported, custom_params_eq,
    enumerate_dyn_operating_points, enumerate_dyn_operating_points_with,
    enumerate_operating_points, enumerate_operating_points_with, select_dyn_encode_params,
    select_encode_params,
};
use zencodec::errors::{CategorizedError, ErrorCategory, InvalidKind, RequestError};
use zencodec::estimate::{
    ComputeEnvironment, ContentClass, ImageCharacteristics, ResourceEstimate,
};
use zencodec::{
    CodecSet, CodecSetError, ImageFormat, LimitExceeded, Metadata, ResourceLimits, SharedPulse,
    UnsupportedOperation,
};
use zenpixels::{PixelBuf, PixelFormat, PixelView};

const FMT_RGB8: PixelFormat = PixelFormat::RGB8_SRGB;
static RGB8_FORMATS: [PixelFormat; 1] = [FMT_RGB8];

#[derive(Clone, Copy)]
struct DummyEnc(u8);

impl Encoder for DummyEnc {
    type Error = UnsupportedOperation;

    fn reject(op: UnsupportedOperation) -> Self::Error {
        op
    }

    fn encode(self, _pixels: PixelView<'_>) -> Result<EncodeOutput, Self::Error> {
        Ok(EncodeOutput::new(alloc::vec![self.0], ImageFormat::Jpeg))
    }
}

// ===========================================================================
// Custom codec params types (target JPEG-like + foreign WebP-like)
// ===========================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct JpegCustomParams {
    progressive: bool,
    subsampling_420: bool,
}

impl CustomCodecParams for JpegCustomParams {
    fn format(&self) -> ImageFormat {
        ImageFormat::Jpeg
    }

    fn type_name(&self) -> &'static str {
        "test::JpegCustomParams"
    }

    fn dyn_eq(&self, other: &dyn CustomCodecParams) -> bool {
        (other as &dyn Any).downcast_ref::<Self>() == Some(self)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ForeignWebpParams {
    sharp_yuv: bool,
}

impl CustomCodecParams for ForeignWebpParams {
    fn format(&self) -> ImageFormat {
        ImageFormat::WebP
    }

    fn type_name(&self) -> &'static str {
        "test::ForeignWebpParams"
    }

    fn dyn_eq(&self, other: &dyn CustomCodecParams) -> bool {
        (other as &dyn Any).downcast_ref::<Self>() == Some(self)
    }
}

// ===========================================================================
// Realistic JPEG-like codec model with custom pins + conflict policies
// ===========================================================================

static EFFORT_STEPS: [EffortStep; 3] = [
    EffortStep::new(Effort::FASTEST, "baseline").with_native_effort(0),
    EffortStep::new(Effort::BALANCED, "progressive").with_native_effort(1),
    EffortStep::new(Effort::MAX_PRACTICAL, "max").with_native_effort(2),
];

static ALL_DCX_OPTIONS: [DecodeComplexityOption; 2] = [
    DecodeComplexityOption::new(DecodeComplexity::Fast, "baseline SOF0")
        .with_decode_cost(1.0)
        .with_native_level(1),
    DecodeComplexityOption::default_combined("progressive")
        .with_decode_cost(1.5)
        .with_native_level(0),
];

static BASELINE_ONLY_DCX: [DecodeComplexityOption; 1] =
    [
        DecodeComplexityOption::new(DecodeComplexity::Fast, "baseline SOF0")
            .with_aliases(DecodeComplexitySet::ALL)
            .with_decode_cost(1.0)
            .with_native_level(1),
    ];

#[derive(Clone, Debug)]
struct CombinatorialCodecConfig {
    quality: f32,
    effort: Effort,
    dcx: DecodeComplexity,
    custom_progressive: Option<bool>,
    subsampling_420: bool,
    adjustments: Vec<ResolutionAdjustment>,
}

impl Default for CombinatorialCodecConfig {
    fn default() -> Self {
        Self {
            quality: 85.0,
            effort: Effort::BALANCED,
            dcx: DecodeComplexity::Unconstrained,
            custom_progressive: None,
            subsampling_420: true,
            adjustments: Vec::new(),
        }
    }
}

impl CombinatorialCodecConfig {
    fn resolve_tier(&self, image: &ImageCharacteristics) -> (i32, Effort) {
        let tier = match self.effort {
            Effort::Fixed(l) => Effort::map_level_to_range(l, [0, 2]),
            Effort::Adaptive(base) => {
                let eff = Effort::adaptive_level_for_image(base, image);
                Effort::map_level_to_range(eff, [0, 2])
            }
            Effort::CodecSpecific(n) => n.clamp(0, 2),
            _ => 1,
        };
        let snapped = match tier {
            0 => Effort::FASTEST,
            1 => Effort::BALANCED,
            _ => Effort::MAX_PRACTICAL,
        };
        (tier, snapped)
    }

    fn effective_is_progressive(&self, tier: i32) -> bool {
        if let Some(p) = self.custom_progressive {
            p
        } else {
            tier > 0 && self.dcx != DecodeComplexity::Fast
        }
    }

    fn peak_memory_for(tier: i32, progressive: bool) -> u64 {
        let base = match tier {
            0 => 4 * 1024 * 1024,
            1 => 16 * 1024 * 1024,
            _ => 64 * 1024 * 1024,
        };
        if progressive {
            base + 4 * 1024 * 1024
        } else {
            base
        }
    }

    fn relative_size_for(tier: i32, progressive: bool, content: Option<ContentClass>) -> f32 {
        let base = match (tier, progressive) {
            (0, false) => 1.07,
            (1, false) => 1.04,
            (1, true) => 1.00,
            (2, false) => 1.01,
            (2, true) => 0.96,
            _ => 1.00,
        };
        // Trellis tier 2 saves noticeably more on Graphic/UI content in this model.
        if tier == 2 && content == Some(ContentClass::Graphic) {
            base - 0.04
        } else {
            base
        }
    }
}

struct PlanningJob {
    config: CombinatorialCodecConfig,
    limits: ResourceLimits,
}

impl EncodeJob for PlanningJob {
    type Error = UnsupportedOperation;
    type Enc = DummyEnc;
    type RowEnc = Unsupported<UnsupportedOperation>;
    type AnimationFrameEnc = Unsupported<UnsupportedOperation>;

    fn with_pulse(self, _pulse: SharedPulse) -> Self {
        self
    }

    fn with_limits(mut self, limits: ResourceLimits) -> Self {
        self.limits = limits;
        self
    }

    fn with_unfiltered_metadata(self, _metadata: Metadata) -> Self {
        self
    }

    fn plan_encode(&self, declaration: &EncodeDeclaration) -> Result<EncodePlan, BoxedError> {
        let img = ImageCharacteristics::new(
            declaration.width,
            declaration.height,
            declaration.pixel_format.clone(),
        );
        let (tier, _) = self.config.resolve_tier(&img);
        let progressive = self.config.effective_is_progressive(tier);
        let mem = CombinatorialCodecConfig::peak_memory_for(tier, progressive);
        self.limits
            .check_memory(mem)
            .map_err(|e| Box::new(e) as BoxedError)?;

        let plan = if progressive {
            EncodePlan::whole_raster()
        } else {
            EncodePlan::rows(OutputTiming::streaming(16))
                .with_retention(InputRetention::BoundedStrip { max_rows: 16 })
        };
        Ok(plan)
    }

    fn encoder(self) -> Result<Self::Enc, Self::Error> {
        Ok(DummyEnc(u8::from(self.config.subsampling_420)))
    }

    fn row_encoder(self, _declaration: &EncodeDeclaration) -> Result<Self::RowEnc, Self::Error> {
        Err(UnsupportedOperation::RowLevelEncode)
    }

    fn animation_frame_encoder(self) -> Result<Self::AnimationFrameEnc, Self::Error> {
        Err(UnsupportedOperation::AnimationEncode)
    }
}

impl EncoderConfig for CombinatorialCodecConfig {
    type Error = UnsupportedOperation;
    type Job = PlanningJob;

    fn format() -> ImageFormat {
        ImageFormat::Jpeg
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        &RGB8_FORMATS
    }

    fn with_fidelity(mut self, fidelity: Fidelity) -> Self {
        if let Fidelity::Lossy(zencodec::encode::LossyTarget::CodecSpecificQuality(q)) = fidelity {
            self.quality = q.clamp(1.0, 100.0);
        }
        self
    }

    fn resolved_target_fidelity(&self) -> Option<Fidelity> {
        Some(Fidelity::codec_quality(self.quality))
    }

    fn try_with_effort(mut self, effort: Effort) -> Result<Self, EffortError> {
        effort.validate()?;
        match effort {
            Effort::Fixed(l) | Effort::Adaptive(l) if l <= 1.0 => {
                self.effort = effort;
                Ok(self)
            }
            Effort::CodecSpecific(n) if (0..=2).contains(&n) => {
                self.effort = effort;
                Ok(self)
            }
            _ => Err(EffortError::Unsupported),
        }
    }

    fn effort(&self) -> Option<Effort> {
        Some(self.effort)
    }

    fn supported_efforts(&self) -> EffortSupport {
        EffortSupport::from_static(&EFFORT_STEPS)
            .with_max_fixed(Some(1.0))
            .with_adaptive(true)
            .with_native_range([0, 2])
    }

    fn try_with_decode_complexity(
        mut self,
        complexity: DecodeComplexity,
    ) -> Result<Self, DecodeComplexityError> {
        match complexity {
            DecodeComplexity::Fast | DecodeComplexity::Normal | DecodeComplexity::Unconstrained => {
                self.dcx = complexity;
                Ok(self)
            }
            DecodeComplexity::Fastest => Err(DecodeComplexityError::Unsupported),
            _ => Err(DecodeComplexityError::Unsupported),
        }
    }

    fn decode_complexity(&self) -> Option<DecodeComplexity> {
        Some(self.dcx)
    }

    fn supported_decode_complexities(&self) -> Cow<'static, [DecodeComplexityOption]> {
        if matches!(self.effort, Effort::Fixed(l) if l < 0.25)
            || self.effort == Effort::CodecSpecific(0)
        {
            Cow::Borrowed(&BASELINE_ONLY_DCX)
        } else {
            Cow::Borrowed(&ALL_DCX_OPTIONS)
        }
    }

    fn try_with_params(mut self, params: &EncodeParams) -> Result<Self, EncodeParamsError> {
        let policy = params.conflict_policy();
        self.adjustments.clear();

        // 1. Custom codec params
        if let Some(custom) = params.custom() {
            if let Some(jp) = (custom as &dyn Any).downcast_ref::<JpegCustomParams>() {
                self.custom_progressive = Some(jp.progressive);
                self.subsampling_420 = jp.subsampling_420;
            } else {
                match policy {
                    ConflictPolicy::Strict | ConflictPolicy::PreferCustom => {
                        return Err(EncodeParamsError::Custom(CustomParamsError::ForeignType {
                            actual_type: custom.type_name(),
                        }));
                    }
                    ConflictPolicy::PreferStandard | ConflictPolicy::SnapToSupported => {
                        self.adjustments
                            .push(ResolutionAdjustment::IgnoredForeignCustom {
                                actual_type: custom.type_name(),
                            });
                    }
                    _ => {
                        return Err(EncodeParamsError::Custom(CustomParamsError::ForeignType {
                            actual_type: custom.type_name(),
                        }));
                    }
                }
            }
        }

        // 2. Effort (with SnapToSupported clamping >1.0 to 1.0)
        if let Some(effort) = params.effort() {
            effort.validate()?;
            match self.clone().try_with_effort(effort) {
                Ok(c) => self.effort = c.effort,
                Err(EffortError::Unsupported) if policy == ConflictPolicy::SnapToSupported => {
                    if let Effort::Fixed(l) = effort {
                        self.effort = Effort::Fixed(l.min(1.0));
                        self.adjustments.push(ResolutionAdjustment::Clamped {
                            axis: ResolutionAxis::Effort,
                            detail: "clamped archival effort > 1.0 to max practical 1.0",
                        });
                    } else {
                        self.effort = Effort::MAX_PRACTICAL;
                        self.adjustments.push(ResolutionAdjustment::Snapped {
                            axis: ResolutionAxis::Effort,
                            detail: "snapped unsupported effort mode to max practical 1.0",
                        });
                    }
                }
                Err(e) => return Err(EncodeParamsError::Effort(e)),
            }
        }

        // 3. DecodeComplexity (with SnapToSupported snapping Fastest -> Fast)
        if let Some(dcx) = params.decode_complexity() {
            match self.clone().try_with_decode_complexity(dcx) {
                Ok(c) => self.dcx = c.dcx,
                Err(DecodeComplexityError::Unsupported)
                    if policy == ConflictPolicy::SnapToSupported =>
                {
                    let opts = self.supported_decode_complexities();
                    if let Some(opt) = dcx.snap_to_supported(&opts) {
                        self.dcx = opt.tier();
                        self.adjustments.push(ResolutionAdjustment::Snapped {
                            axis: ResolutionAxis::DecodeComplexity,
                            detail: "snapped Fastest to closest supported Fast (baseline SOF0)",
                        });
                    }
                }
                Err(e) => return Err(EncodeParamsError::DecodeComplexity(e)),
            }
        }

        // 4. Optional superset knob unsupported by JPEG: alpha_quality
        if params.alpha_quality().is_some() {
            match policy {
                ConflictPolicy::SnapToSupported => {
                    self.adjustments
                        .push(ResolutionAdjustment::IgnoredUnsupported {
                            axis: ResolutionAxis::AlphaQuality,
                            detail: "JPEG has no alpha channel",
                        });
                }
                ConflictPolicy::Strict => {
                    return Err(EncodeParamsError::Custom(CustomParamsError::Conflict {
                        axis: ResolutionAxis::AlphaQuality,
                        detail: "JPEG does not support alpha_quality under Strict policy",
                    }));
                }
                _ => {}
            }
        }

        // 5. Cross-axis conflict: custom progressive=true vs DecodeComplexity::Fast
        if self.custom_progressive == Some(true) && self.dcx == DecodeComplexity::Fast {
            match policy {
                ConflictPolicy::Strict => {
                    return Err(EncodeParamsError::Custom(CustomParamsError::Conflict {
                        axis: ResolutionAxis::DecodeComplexity,
                        detail: "DecodeComplexity::Fast requires baseline SOF0, conflicts with progressive=true",
                    }));
                }
                ConflictPolicy::PreferStandard | ConflictPolicy::SnapToSupported => {
                    self.custom_progressive = Some(false);
                    self.adjustments
                        .push(ResolutionAdjustment::CustomOverridden {
                            axis: ResolutionAxis::DecodeComplexity,
                            field: "progressive",
                            detail: "disabled progressive scan to satisfy DecodeComplexity::Fast",
                        });
                }
                ConflictPolicy::PreferCustom => {
                    self.dcx = DecodeComplexity::Unconstrained;
                    self.adjustments
                        .push(ResolutionAdjustment::StandardOverridden {
                            axis: ResolutionAxis::DecodeComplexity,
                            detail: "kept custom progressive=true over DecodeComplexity::Fast",
                        });
                }
                _ => {
                    return Err(EncodeParamsError::Custom(CustomParamsError::Conflict {
                        axis: ResolutionAxis::DecodeComplexity,
                        detail: "unrecognized conflict policy",
                    }));
                }
            }
        }

        Ok(self)
    }

    fn try_resolve_operating_point(
        &self,
        image: &ImageCharacteristics,
    ) -> Result<OperatingPoint, EncodeParamsError> {
        let (tier, snapped_effort) = self.resolve_tier(image);
        let progressive = self.effective_is_progressive(tier);
        let effective_dcx = if progressive {
            DecodeComplexity::Unconstrained
        } else {
            DecodeComplexity::Fast
        };
        let cost = if progressive { 1.5 } else { 1.0 };
        let rel_size = Self::relative_size_for(tier, progressive, image.content_class());
        let q_rounded = self.quality.round() as u64;
        let fingerprint = (q_rounded << 8)
            | ((tier as u64) << 2)
            | (u64::from(progressive) << 1)
            | u64::from(self.subsampling_420);

        let mut adjustments = self.adjustments.clone();
        if let Effort::Fixed(l) = self.effort
            && let Effort::Fixed(snapped_l) = snapped_effort
            && (l - snapped_l).abs() > f32::EPSILON
        {
            adjustments.push(ResolutionAdjustment::Snapped {
                axis: ResolutionAxis::Effort,
                detail: "snapped continuous fixed effort to discrete preset tier",
            });
        }

        Ok(OperatingPoint::new(effective_dcx)
            .with_resolved_fingerprint(fingerprint)
            .with_requested_fidelity(Fidelity::codec_quality(self.quality))
            .with_effective_fidelity(Fidelity::codec_quality(q_rounded as f32))
            .with_requested_effort(self.effort)
            .with_effective_effort(snapped_effort)
            .with_effective_native_effort(tier)
            .with_requested_decode_complexity(self.dcx)
            .with_effective_decode_level(if progressive { 0 } else { 1 })
            .with_decode_cost(cost)
            .with_relative_file_size(rel_size)
            .with_resolved_custom(JpegCustomParams {
                progressive,
                subsampling_420: self.subsampling_420,
            })
            .with_adjustments(adjustments))
    }

    fn estimate_encode_resources(
        &self,
        image: &ImageCharacteristics,
        _compute: &ComputeEnvironment,
    ) -> ResourceEstimate {
        let (tier, _) = self.resolve_tier(image);
        let progressive = self.effective_is_progressive(tier);
        let mem = Self::peak_memory_for(tier, progressive);
        let wall_ms = match tier {
            0 => 5,
            1 => 20,
            _ => 80,
        };
        ResourceEstimate::new(mem, wall_ms).with_peak_memory_bytes_max(mem)
    }

    fn job(self) -> Self::Job {
        PlanningJob {
            config: self,
            limits: ResourceLimits::none(),
        }
    }
}

#[test]
fn combinatorial_collapsing_limits_resequencing_and_dyn_parity() {
    let cfg = CombinatorialCodecConfig::default();
    let image =
        ImageCharacteristics::new(1000, 1000, FMT_RGB8).with_content_class(ContentClass::Graphic);
    let compute = ComputeEnvironment::conservative();
    let limits = ResourceLimits::none().with_max_memory(24 * 1024 * 1024);
    let decl = EncodeDeclaration::new(1000, 1000, FMT_RGB8);

    // Concrete and erased grids must match identically (5 unique points:
    // tier 0 collapses onto single baseline SOF0 point).
    let concrete = enumerate_operating_points(&cfg, &image, &compute, Some(&limits), Some(&decl));
    let erased = enumerate_dyn_operating_points(
        &cfg as &dyn DynEncoderConfig,
        &image,
        &compute,
        Some(&limits),
        Some(&decl),
    );

    assert_eq!(concrete.len(), 5);
    assert_eq!(erased.len(), 5);

    for (c, d) in concrete.iter().zip(erased.iter()) {
        assert_eq!(c.operating_point(), d.operating_point());
        assert_eq!(c.collapsed_pairs(), d.collapsed_pairs());
        assert_eq!(c.estimate(), d.estimate());
        assert_eq!(c.fits_limits(), d.fits_limits());
    }

    // Point 0: tier 0 baseline (4 MiB) -> fits limits, streaming BoundedStrip(16)
    assert_eq!(
        concrete[0].operating_point().effective_native_effort(),
        Some(0)
    );
    assert_eq!(
        concrete[0].operating_point().effective_effort(),
        Some(Effort::FASTEST)
    );
    assert_eq!(concrete[0].operating_point().decode_cost(), Some(1.0));
    assert_eq!(
        concrete[0].operating_point().relative_file_size(),
        Some(1.07)
    );
    assert!(concrete[0].fits_limits());
    let plan0 = concrete[0].plan().unwrap().unwrap();
    assert_eq!(plan0.timing, OutputTiming::streaming(16));
    assert_eq!(
        plan0.retention,
        InputRetention::BoundedStrip { max_rows: 16 }
    );

    // Point 2: tier 1 progressive (20 MiB) -> fits limits, resequences to FullFrame
    let plan2 = concrete[2].plan().unwrap().unwrap();
    assert_eq!(plan2.timing, OutputTiming::AT_FINISH);
    assert_eq!(plan2.retention, InputRetention::FullFrame);
    assert_eq!(
        concrete[2].operating_point().relative_file_size(),
        Some(1.00)
    );

    // Points 3 & 4: tier 2 (64/68 MiB) -> FAIL 24 MiB ResourceLimits; Graphic gets extra savings
    let graphic_rel = concrete[4].operating_point().relative_file_size().unwrap();
    assert!((graphic_rel - 0.92).abs() < 1e-6, "got {graphic_rel}");
    for heavy in &concrete[3..5] {
        assert!(!heavy.fits_limits());
        assert!(matches!(
            heavy.limit_check(),
            Err(LimitExceeded::Memory { .. })
        ));
    }
}

#[test]
fn custom_codec_params_feedback_loop_and_all_four_conflict_policies() {
    let cfg = CombinatorialCodecConfig::default();
    let dyn_cfg: &dyn DynEncoderConfig = &cfg;
    let image = ImageCharacteristics::new(1000, 1000, FMT_RGB8);

    // Conflicting combo: custom progressive=true + standard DecodeComplexity::Fast
    let base_conflict = EncodeParams::new()
        .with_decode_complexity(DecodeComplexity::Fast)
        .with_custom(JpegCustomParams {
            progressive: true,
            subsampling_420: false,
        });

    // EncodeParams retains PartialEq across erased CustomCodecParams
    assert_eq!(base_conflict, base_conflict.clone());
    assert_ne!(
        base_conflict,
        EncodeParams::new()
            .with_decode_complexity(DecodeComplexity::Fast)
            .with_custom(JpegCustomParams {
                progressive: false,
                subsampling_420: false,
            })
    );

    // 1. Strict (default): refuses conflict with typed EncodeParamsError
    let strict_err = dyn_cfg
        .resolve_operating_point_with(&base_conflict, &image)
        .unwrap_err();
    assert!(matches!(
        strict_err,
        EncodeParamsError::Custom(CustomParamsError::Conflict {
            axis: ResolutionAxis::DecodeComplexity,
            ..
        })
    ));

    // 2. PreferStandard: Fast wins, custom progressive overridden & returned in resolved_custom!
    let standard_pt = dyn_cfg
        .resolve_operating_point_with(
            &base_conflict
                .clone()
                .with_conflict_policy(ConflictPolicy::PreferStandard),
            &image,
        )
        .unwrap();
    assert_eq!(
        standard_pt.effective_decode_complexity(),
        DecodeComplexity::Fast
    );
    assert_eq!(
        standard_pt.resolved_custom_as::<JpegCustomParams>(),
        Some(&JpegCustomParams {
            progressive: false,
            subsampling_420: false,
        })
    );
    // Erased router can replay resolved_custom_arc / apply_to_params into dyn_job_with!
    assert!(standard_pt.resolved_custom_arc().is_some());
    let replayed = standard_pt.apply_to_params(&EncodeParams::new());
    assert!(dyn_cfg.dyn_job_with(&replayed).is_ok());
    assert!(!standard_pt.is_exact());
    assert!(standard_pt.adjustments().iter().any(|a| matches!(
        a,
        ResolutionAdjustment::CustomOverridden {
            axis: ResolutionAxis::DecodeComplexity,
            field: "progressive",
            ..
        }
    )));

    // 3. PreferCustom: progressive=true wins, standard Fast overridden!
    let custom_pt = dyn_cfg
        .resolve_operating_point_with(
            &base_conflict
                .clone()
                .with_conflict_policy(ConflictPolicy::PreferCustom),
            &image,
        )
        .unwrap();
    assert_eq!(
        custom_pt.effective_decode_complexity(),
        DecodeComplexity::Unconstrained
    );
    assert_eq!(
        custom_pt.resolved_custom_as::<JpegCustomParams>(),
        Some(&JpegCustomParams {
            progressive: true,
            subsampling_420: false,
        })
    );
    assert!(custom_pt.adjustments().iter().any(|a| matches!(
        a,
        ResolutionAdjustment::StandardOverridden {
            axis: ResolutionAxis::DecodeComplexity,
            ..
        }
    )));

    // Custom subsampling_420=false must NOT falsely collapse with default subsampling_420=true!
    let default_pt = dyn_cfg
        .resolve_operating_point_with(&EncodeParams::new(), &image)
        .unwrap();
    assert!(!custom_pt.collapses_with(&default_pt));

    // 4. SnapToSupported ("snap to most possible"):
    //    - ARCHIVAL (1.5) clamps to Fixed(1.0)
    //    - Fastest snaps to Fast (NOT Unconstrained)
    //    - unsupported alpha_quality and foreign WebP custom params ignored & logged
    let snap_params = EncodeParams::new()
        .with_effort(Effort::ARCHIVAL)
        .with_decode_complexity(DecodeComplexity::Fastest)
        .with_alpha_quality(90.0)
        .with_custom(ForeignWebpParams { sharp_yuv: true })
        .with_conflict_policy(ConflictPolicy::SnapToSupported);
    let snap_pt = dyn_cfg
        .resolve_operating_point_with(&snap_params, &image)
        .unwrap();
    assert_eq!(snap_pt.effective_effort(), Some(Effort::MAX_PRACTICAL));
    assert_eq!(
        snap_pt.effective_decode_complexity(),
        DecodeComplexity::Fast
    );
    assert!(snap_pt.adjustments().iter().any(|a| matches!(
        a,
        ResolutionAdjustment::Clamped {
            axis: ResolutionAxis::Effort,
            ..
        }
    )));
    assert!(snap_pt.adjustments().iter().any(|a| matches!(
        a,
        ResolutionAdjustment::Snapped {
            axis: ResolutionAxis::DecodeComplexity,
            ..
        }
    )));
    assert!(snap_pt.adjustments().iter().any(|a| matches!(
        a,
        ResolutionAdjustment::IgnoredUnsupported {
            axis: ResolutionAxis::AlphaQuality,
            ..
        }
    )));
    assert!(snap_pt.adjustments().iter().any(|a| matches!(
        a,
        ResolutionAdjustment::IgnoredForeignCustom {
            actual_type: "test::ForeignWebpParams"
        }
    )));

    // Foreign custom params under Strict are refused cleanly with typed EncodeParamsError
    let foreign_strict = EncodeParams::new().with_custom(ForeignWebpParams { sharp_yuv: true });
    let foreign_err = dyn_cfg
        .resolve_operating_point_with(&foreign_strict, &image)
        .unwrap_err();
    assert!(matches!(
        foreign_err,
        EncodeParamsError::Custom(CustomParamsError::ForeignType {
            actual_type: "test::ForeignWebpParams"
        })
    ));
}

#[test]
fn select_encode_params_fallback_retains_rejections_and_picks_first_fitting() {
    let cfg = CombinatorialCodecConfig::default();
    let image =
        ImageCharacteristics::new(1000, 1000, FMT_RGB8).with_content_class(ContentClass::Photo);
    let compute = ComputeEnvironment::conservative();
    let limits = ResourceLimits::none().with_max_memory(24 * 1024 * 1024);
    let decl = EncodeDeclaration::new(1000, 1000, FMT_RGB8);

    let prefs = [
        // 0: fails Strict conflict (Fastest unsupported)
        EncodeParams::new().with_decode_complexity(DecodeComplexity::Fastest),
        // 1: fails 24 MiB ResourceLimits (tier 2 needs 68 MiB)
        EncodeParams::new().with_effort(Effort::MAX_PRACTICAL),
        // 2: succeeds (tier 1 + Fast = 16 MiB, streaming BoundedStrip)
        EncodeParams::new()
            .with_effort(Effort::fixed_percent(63)) // snaps to 0.5 / tier 1!
            .with_decode_complexity(DecodeComplexity::Fast),
    ];

    let sel =
        select_encode_params(&cfg, &prefs, &image, &compute, Some(&limits), Some(&decl)).unwrap();
    let idx = sel.index();
    let cand = sel.candidate().clone();
    assert_eq!(idx, 2);
    assert_eq!(sel.prior_rejections().len(), 2);
    assert_eq!(sel.prior_rejections()[0].stage, ParamsRejectionStage::Apply);
    assert!(matches!(
        sel.prior_rejections()[0].encode_params_error(),
        Some(EncodeParamsError::DecodeComplexity(
            DecodeComplexityError::Unsupported
        ))
    ));
    assert_eq!(
        sel.prior_rejections()[1].stage,
        ParamsRejectionStage::Limits
    );
    assert!(matches!(
        sel.prior_rejections()[1].limit_exceeded(),
        Some(LimitExceeded::Memory { .. })
    ));
    assert_eq!(
        cand.operating_point().effective_effort(),
        Some(Effort::BALANCED)
    );
    assert!(
        cand.operating_point()
            .adjustments()
            .iter()
            .any(|a| matches!(
                a,
                ResolutionAdjustment::Snapped {
                    axis: ResolutionAxis::Effort,
                    ..
                }
            ))
    );

    let dyn_sel = select_dyn_encode_params(
        &cfg as &dyn DynEncoderConfig,
        &prefs,
        &image,
        &compute,
        Some(&limits),
        Some(&decl),
    )
    .unwrap();
    let dyn_idx = dyn_sel.index();
    let dyn_cand = dyn_sel.candidate().clone();
    assert_eq!(dyn_idx, 2);
    assert!(dyn_sel.configured().is_some());
    assert_eq!(dyn_sel.prior_rejections().len(), 2);
    assert_eq!(cand.effort(), dyn_cand.effort());
    assert_eq!(cand.decode_complexity(), dyn_cand.decode_complexity());
    assert_eq!(cand.collapsed_pairs(), dyn_cand.collapsed_pairs());
    assert_eq!(cand.operating_point(), dyn_cand.operating_point());
    assert_eq!(cand.fits_limits(), dyn_cand.fits_limits());
    assert_eq!(
        cand.memory_limit_verified(),
        dyn_cand.memory_limit_verified()
    );
    // Erased selection converts directly to a job without re-applying params.
    let _job = dyn_sel
        .into_job(&cfg as &dyn DynEncoderConfig, &prefs[2])
        .unwrap();

    // Concrete vs dyn parity when params omits effort (uses template default).
    let no_effort_prefs = [EncodeParams::new().with_decode_complexity(DecodeComplexity::Fast)];
    let c_no_eff = select_encode_params(
        &cfg,
        &no_effort_prefs,
        &image,
        &compute,
        Some(&limits),
        Some(&decl),
    )
    .unwrap();
    let d_no_eff = select_dyn_encode_params(
        &cfg as &dyn DynEncoderConfig,
        &no_effort_prefs,
        &image,
        &compute,
        Some(&limits),
        Some(&decl),
    )
    .unwrap();
    assert_eq!(c_no_eff.candidate().effort(), d_no_eff.candidate().effort());
    assert_eq!(c_no_eff.operating_point(), d_no_eff.operating_point());

    // When all fail, every rejection stage and reason is preserved in order.
    let err = select_encode_params(
        &cfg,
        &prefs[..2],
        &image,
        &compute,
        Some(&limits),
        Some(&decl),
    )
    .unwrap_err();
    match err {
        ParamsSelectionError::Rejected(list) => {
            assert_eq!(list.len(), 2);
            assert_eq!(list[0].index, 0);
            assert_eq!(list[0].stage, ParamsRejectionStage::Apply);
            assert!(matches!(
                list[0].reason.downcast_ref::<EncodeParamsError>(),
                Some(EncodeParamsError::DecodeComplexity(
                    DecodeComplexityError::Unsupported
                ))
            ));
            assert_eq!(list[1].index, 1);
            assert_eq!(list[1].stage, ParamsRejectionStage::Limits);
            assert!(matches!(
                list[1].reason.downcast_ref::<LimitExceeded>(),
                Some(LimitExceeded::Memory { .. })
            ));
        }
        other => panic!("expected Rejected, got {other:?}"),
    }
}

// ===========================================================================
// Peer-review regression tests: default policy safety, evaluate-before-merge,
// frame/total-pixel/declaration checks, UnwindSafe, and zero-dep analysis slot
// ===========================================================================

#[derive(Clone, Debug, Default)]
struct DefaultPolicyLossyCodec {
    generic_effort: Option<i32>,
    quality: Option<f32>,
}

static LOSSY_CAPS: EncodeCapabilities = EncodeCapabilities::new()
    .with_lossy(true)
    .with_lossless(false)
    .with_effort_range(0, 10);

struct DefaultPolicyJob;

impl EncodeJob for DefaultPolicyJob {
    type Error = UnsupportedOperation;
    type Enc = DummyEnc;
    type RowEnc = Unsupported<UnsupportedOperation>;
    type AnimationFrameEnc = Unsupported<UnsupportedOperation>;

    fn with_pulse(self, _stop: SharedPulse) -> Self {
        self
    }
    fn with_unfiltered_metadata(self, _meta: Metadata) -> Self {
        self
    }
    fn with_limits(self, _limits: ResourceLimits) -> Self {
        self
    }
    fn encoder(self) -> Result<Self::Enc, Self::Error> {
        Ok(DummyEnc(0))
    }
    fn row_encoder(self, _declaration: &EncodeDeclaration) -> Result<Self::RowEnc, Self::Error> {
        Err(UnsupportedOperation::RowLevelEncode)
    }
    fn animation_frame_encoder(self) -> Result<Self::AnimationFrameEnc, Self::Error> {
        Err(UnsupportedOperation::AnimationEncode)
    }
}

impl EncoderConfig for DefaultPolicyLossyCodec {
    type Error = UnsupportedOperation;
    type Job = DefaultPolicyJob;

    fn format() -> ImageFormat {
        ImageFormat::Jpeg
    }
    fn supported_pixel_formats() -> &'static [PixelFormat] {
        &RGB8_FORMATS
    }
    fn capabilities() -> &'static EncodeCapabilities {
        &LOSSY_CAPS
    }
    fn with_generic_effort(mut self, effort: i32) -> Self {
        self.generic_effort = Some(effort);
        self
    }
    fn generic_effort(&self) -> Option<i32> {
        self.generic_effort
    }
    fn with_fidelity(mut self, target: Fidelity) -> Self {
        if let Fidelity::Lossy(zencodec::encode::LossyTarget::CodecSpecificQuality(q)) = target {
            self.quality = Some(q);
        }
        self
    }
    fn resolved_target_fidelity(&self) -> Option<Fidelity> {
        Some(Fidelity::codec_quality(self.quality.unwrap_or(85.0)))
    }
    fn job(self) -> Self::Job {
        DefaultPolicyJob
    }
}

#[test]
fn default_try_with_params_and_resolve_with_never_hide_failures_or_adjustments() {
    let cfg = DefaultPolicyLossyCodec::default();
    let image = ImageCharacteristics::new(800, 600, FMT_RGB8);

    // 1. Checked Lossless MUST NOT silently downgrade under SnapToSupported!
    let lossless_snap = EncodeParams::new()
        .with_fidelity(Fidelity::Lossless)
        .with_conflict_policy(ConflictPolicy::SnapToSupported);
    let err = cfg.clone().try_with_params(&lossless_snap).unwrap_err();
    assert!(matches!(
        err,
        EncodeParamsError::Fidelity(FidelityTargetError::Substituted { .. })
    ));

    // 2. Unsupported Work budget MUST NOT snap to slowest effort stop in default blanket!
    let work_snap = EncodeParams::new()
        .with_effort(Effort::work(1))
        .with_conflict_policy(ConflictPolicy::SnapToSupported);
    let err = cfg.clone().try_with_params(&work_snap).unwrap_err();
    assert!(matches!(
        err,
        EncodeParamsError::Effort(EffortError::Unsupported)
    ));

    // 3. Dual effort rejected under Strict with categorized Invalid(Parameters) error.
    let dual = EncodeParams::new()
        .with_generic_effort(4)
        .with_effort(Effort::BALANCED);
    let err = cfg.clone().try_with_params(&dual).unwrap_err();
    assert!(matches!(
        err,
        EncodeParamsError::Custom(CustomParamsError::Conflict {
            axis: ResolutionAxis::Effort,
            ..
        })
    ));
    assert_eq!(
        err.category(),
        ErrorCategory::Request(RequestError::Invalid(InvalidKind::Parameters))
    );

    // 4. Exact float clamp check: Fixed(1.0 + f32::EPSILON) MUST NOT report is_exact()!
    let tiny_over = EncodeParams::new()
        .with_effort(Effort::Fixed(1.0 + f32::EPSILON))
        .with_conflict_policy(ConflictPolicy::SnapToSupported);
    let tiny_pt = cfg
        .try_resolve_operating_point_with(&tiny_over, &image)
        .unwrap();
    assert!(!tiny_pt.is_exact());
    assert!(tiny_pt.adjustments().iter().any(|a| matches!(
        a,
        ResolutionAdjustment::Clamped {
            axis: ResolutionAxis::Effort,
            ..
        }
    )));
    // Omitted decode_complexity reports None on requested_decode_complexity()!
    assert_eq!(tiny_pt.requested_decode_complexity(), None);

    // 5. SnapToSupported clamps Fixed(1.5) -> Fixed(1.0), snaps Fastest -> Unconstrained,
    //    ignores foreign custom + unsupported alpha_quality, and reports ALL adjustments
    //    (is_exact() == false) on both concrete and dyn paths!
    let snap = EncodeParams::new()
        .with_effort(Effort::Fixed(1.5))
        .with_decode_complexity(DecodeComplexity::Fastest)
        .with_alpha_quality(90.0)
        .with_custom(ForeignWebpParams { sharp_yuv: true })
        .with_conflict_policy(ConflictPolicy::SnapToSupported);
    let concrete_pt = cfg.try_resolve_operating_point_with(&snap, &image).unwrap();
    let dyn_pt = (&cfg as &dyn DynEncoderConfig)
        .resolve_operating_point_with(&snap, &image)
        .unwrap();
    assert_eq!(concrete_pt, dyn_pt);
    assert!(!concrete_pt.is_exact());
    assert_eq!(concrete_pt.requested_effort(), Some(Effort::Fixed(1.5)));
    assert_eq!(concrete_pt.effective_effort(), Some(Effort::MAX_PRACTICAL));
    assert_eq!(
        concrete_pt.requested_decode_complexity(),
        Some(DecodeComplexity::Fastest)
    );
    assert_eq!(
        concrete_pt.effective_decode_complexity(),
        DecodeComplexity::Unconstrained
    );
    assert!(concrete_pt.adjustments().iter().any(|a| matches!(
        a,
        ResolutionAdjustment::Clamped {
            axis: ResolutionAxis::Effort,
            ..
        }
    )));
    assert!(concrete_pt.adjustments().iter().any(|a| matches!(
        a,
        ResolutionAdjustment::Snapped {
            axis: ResolutionAxis::DecodeComplexity,
            ..
        }
    )));
    assert!(
        concrete_pt
            .adjustments()
            .iter()
            .any(|a| matches!(a, ResolutionAdjustment::IgnoredForeignCustom { .. }))
    );
    assert!(concrete_pt.adjustments().iter().any(|a| matches!(
        a,
        ResolutionAdjustment::IgnoredUnsupported {
            axis: ResolutionAxis::AlphaQuality,
            ..
        }
    )));
}

#[derive(Clone, Debug)]
struct SameBytesDifferentRamCodec {
    effort: Effort,
}

impl Default for SameBytesDifferentRamCodec {
    fn default() -> Self {
        Self {
            effort: Effort::FASTEST,
        }
    }
}

static SAME_BYTES_STEPS: [EffortStep; 2] = [
    EffortStep::new(Effort::FASTEST, "whole-frame-64m"),
    EffortStep::new(Effort::BALANCED, "streaming-16m"),
];

impl EncoderConfig for SameBytesDifferentRamCodec {
    type Error = UnsupportedOperation;
    type Job = DefaultPolicyJob;

    fn format() -> ImageFormat {
        ImageFormat::Png
    }
    fn supported_pixel_formats() -> &'static [PixelFormat] {
        &RGB8_FORMATS
    }
    fn supported_efforts(&self) -> EffortSupport {
        EffortSupport::from_static(&SAME_BYTES_STEPS).with_max_fixed(Some(1.0))
    }
    fn try_with_effort(mut self, effort: Effort) -> Result<Self, EffortError> {
        effort.validate()?;
        self.effort = effort;
        Ok(self)
    }
    fn effort(&self) -> Option<Effort> {
        Some(self.effort)
    }
    fn try_resolve_operating_point(
        &self,
        _image: &ImageCharacteristics,
    ) -> Result<OperatingPoint, EncodeParamsError> {
        // Both routes emit byte-identical output (same resolved_fingerprint),
        // yet require very different RAM!
        Ok(OperatingPoint::new(DecodeComplexity::Unconstrained)
            .with_resolved_fingerprint(0x5A3E_B77E)
            .with_effective_effort(self.effort))
    }
    fn estimate_encode_resources(
        &self,
        _image: &ImageCharacteristics,
        _compute: &ComputeEnvironment,
    ) -> ResourceEstimate {
        let mib = if self.effort == Effort::FASTEST {
            64
        } else {
            16
        };
        let bytes = mib * 1024 * 1024;
        ResourceEstimate::new(bytes, 10).with_peak_memory_bytes_max(bytes)
    }
    fn job(self) -> Self::Job {
        DefaultPolicyJob
    }
}

#[test]
fn enumeration_evaluates_limits_before_merging_byte_identical_routes() {
    let cfg = SameBytesDifferentRamCodec::default();
    let image = ImageCharacteristics::new(1000, 1000, FMT_RGB8);
    let compute = ComputeEnvironment::conservative();
    let limits = ResourceLimits::none().with_max_memory(24 * 1024 * 1024);

    let concrete = enumerate_operating_points(&cfg, &image, &compute, Some(&limits), None);
    let erased = enumerate_dyn_operating_points(
        &cfg as &dyn DynEncoderConfig,
        &image,
        &compute,
        Some(&limits),
        None,
    );

    // Must NOT swallow the passing 16 MiB route behind the failing 64 MiB route!
    assert_eq!(concrete.len(), 2);
    assert_eq!(erased.len(), 2);
    assert!(!concrete[0].fits_limits());
    assert!(concrete[1].fits_limits());
    assert!(concrete[0].memory_limit_verified());
    assert!(concrete[1].memory_limit_verified());
    assert_eq!(concrete[0].fits_limits(), erased[0].fits_limits());
    assert_eq!(concrete[1].fits_limits(), erased[1].fits_limits());
}

#[test]
fn selection_checks_frame_limits_unknown_memory_and_declaration_mismatch() {
    let cfg = DefaultPolicyLossyCodec::default();
    let compute = ComputeEnvironment::conservative();
    let prefs = [EncodeParams::new()];

    // Frame count cap enforced even without an EncodeDeclaration.
    let anim20 = ImageCharacteristics::new(640, 480, FMT_RGB8).with_frame_count(20);
    let frame_lim = ResourceLimits::none().with_max_frames(10);
    let err =
        select_encode_params(&cfg, &prefs, &anim20, &compute, Some(&frame_lim), None).unwrap_err();
    match err {
        ParamsSelectionError::Rejected(list) => {
            assert_eq!(list[0].stage, ParamsRejectionStage::Limits);
            assert_eq!(
                list[0].reason.downcast_ref::<LimitExceeded>(),
                Some(&LimitExceeded::Frames {
                    actual: 20,
                    max: 10
                })
            );
        }
        other => panic!("expected Rejected, got {other:?}"),
    }

    // Total pixels cap enforced across frames.
    let total_lim = ResourceLimits::none().with_max_total_pixels(1_000_000);
    let err =
        select_encode_params(&cfg, &prefs, &anim20, &compute, Some(&total_lim), None).unwrap_err();
    match err {
        ParamsSelectionError::Rejected(list) => {
            assert_eq!(list[0].stage, ParamsRejectionStage::Limits);
            assert!(matches!(
                list[0].reason.downcast_ref::<LimitExceeded>(),
                Some(LimitExceeded::TotalPixels { .. })
            ));
        }
        other => panic!("expected Rejected, got {other:?}"),
    }

    // Unknown memory estimate under finite max_memory_bytes is marked unverified.
    let still = ImageCharacteristics::new(640, 480, FMT_RGB8);
    let mem_lim = ResourceLimits::none().with_max_memory(8 * 1024 * 1024);
    let sel = select_encode_params(&cfg, &prefs, &still, &compute, Some(&mem_lim), None).unwrap();
    assert!(!sel.candidate().memory_limit_verified());

    // Mismatched EncodeDeclaration dimensions rejected at Plan stage.
    let wrong_decl = EncodeDeclaration::new(1280, 720, FMT_RGB8);
    let err =
        select_encode_params(&cfg, &prefs, &still, &compute, None, Some(&wrong_decl)).unwrap_err();
    match err {
        ParamsSelectionError::Rejected(list) => {
            assert_eq!(list[0].stage, ParamsRejectionStage::Plan);
        }
        other => panic!("expected Rejected, got {other:?}"),
    }
}

#[test]
fn image_characteristics_zero_dep_analysis_attachment_and_unwind_safety() {
    #[derive(Debug, PartialEq)]
    struct MockSharedOffer {
        edge_density: f32,
        is_graphic: bool,
    }

    fn assert_unwind_safe<T: Send + Sync + UnwindSafe + RefUnwindSafe>() {}
    assert_unwind_safe::<ImageCharacteristics>();
    assert_unwind_safe::<EncodeParams>();
    assert_unwind_safe::<OperatingPoint>();

    let offer = Arc::new(MockSharedOffer {
        edge_density: 0.82,
        is_graphic: true,
    });
    let img_a = ImageCharacteristics::new(1920, 1080, FMT_RGB8)
        .with_content_class(ContentClass::Graphic)
        .with_analysis_arc(Arc::clone(&offer));
    let img_b = ImageCharacteristics::new(1920, 1080, FMT_RGB8)
        .with_content_class(ContentClass::Graphic)
        .with_analysis_arc(Arc::clone(&offer));
    let img_c = ImageCharacteristics::new(1920, 1080, FMT_RGB8)
        .with_content_class(ContentClass::Graphic)
        .with_analysis(MockSharedOffer {
            edge_density: 0.82,
            is_graphic: true,
        });

    assert!(img_a.has_analysis());
    assert_eq!(
        img_a.analysis::<MockSharedOffer>(),
        Some(&MockSharedOffer {
            edge_density: 0.82,
            is_graphic: true,
        })
    );
    let cloned_arc = img_a
        .analysis_arc::<MockSharedOffer>()
        .expect("zero-clone Arc downcast");
    assert!(Arc::ptr_eq(&offer, &cloned_arc));
    assert_eq!(img_a.analysis::<u32>(), None);
    assert!(img_a.analysis_arc::<u32>().is_none());
    // Equal when sharing the exact same Arc, distinct across separate Arc allocations.
    assert_eq!(img_a, img_b);
    assert_ne!(img_a, img_c);
}

#[test]
fn sol_max_regression_probes_erased_loop_u128_limits_plan_validation_and_stages() {
    let cfg = CombinatorialCodecConfig::default();
    let dyn_cfg: &dyn DynEncoderConfig = &cfg;
    let image = ImageCharacteristics::new(1000, 1000, FMT_RGB8);
    let compute = ComputeEnvironment::conservative();

    // 1. Erased enumeration with base EncodeParams (`dyn_with_params` / `enumerate_dyn_operating_points_with`)
    let base = EncodeParams::new().with_custom(JpegCustomParams {
        progressive: false,
        subsampling_420: false,
    });
    let concrete_w =
        enumerate_operating_points_with(&cfg, &base, &image, &compute, None, None).unwrap();
    let dyn_w =
        enumerate_dyn_operating_points_with(dyn_cfg, &base, &image, &compute, None, None).unwrap();
    assert_eq!(concrete_w.len(), dyn_w.len());
    assert!(dyn_w.iter().all(
        |c| c.operating_point().resolved_custom_as::<JpegCustomParams>()
            == Some(&JpegCustomParams {
                progressive: false,
                subsampling_420: false,
            })
    ));

    // 2. Concrete vs dyn rejection stage parity on unsupported Effort::Work -> both `Apply`!
    let work_prefs = [EncodeParams::new().with_effort(Effort::work(10))];
    let c_err = select_encode_params(&cfg, &work_prefs, &image, &compute, None, None).unwrap_err();
    let d_err =
        select_dyn_encode_params(dyn_cfg, &work_prefs, &image, &compute, None, None).unwrap_err();
    match (c_err, d_err) {
        (ParamsSelectionError::Rejected(c), ParamsSelectionError::Rejected(d)) => {
            assert_eq!(c[0].stage, ParamsRejectionStage::Apply);
            assert_eq!(d[0].stage, ParamsRejectionStage::Apply);
        }
        other => panic!("unexpected: {other:?}"),
    }

    // 3. u128 total-pixel overflow check: 2 frames of u32::MAX x u32::MAX exceeds Some(u64::MAX)!
    let huge = ImageCharacteristics::new(u32::MAX, u32::MAX, FMT_RGB8).with_frame_count(2);
    let lim_max_u64 = ResourceLimits::none().with_max_total_pixels(u64::MAX);
    let err = select_encode_params(
        &cfg,
        &[EncodeParams::new()],
        &huge,
        &compute,
        Some(&lim_max_u64),
        None,
    )
    .unwrap_err();
    match err {
        ParamsSelectionError::Rejected(list) => {
            assert_eq!(list[0].stage, ParamsRejectionStage::Limits);
            assert!(matches!(
                list[0].reason.downcast_ref::<LimitExceeded>(),
                Some(LimitExceeded::TotalPixels { .. })
            ));
        }
        other => panic!("expected Limits rejection, got {other:?}"),
    }

    // 4. Invalid EncodePlan (16-row lag on 8-row image) rejected at Plan stage via plan.validate!
    let tiny = ImageCharacteristics::new(64, 8, FMT_RGB8);
    let tiny_decl = EncodeDeclaration::new(64, 8, FMT_RGB8);
    let err = select_encode_params(
        &cfg,
        &[EncodeParams::new().with_decode_complexity(DecodeComplexity::Fast)],
        &tiny,
        &compute,
        None,
        Some(&tiny_decl),
    )
    .unwrap_err();
    match err {
        ParamsSelectionError::Rejected(list) => {
            assert_eq!(list[0].stage, ParamsRejectionStage::Plan);
        }
        other => panic!("expected Plan validation rejection, got {other:?}"),
    }
}

#[test]
fn strict_alpha_quality_validation_and_handwritten_dyn_mode_switch_discovery() {
    // 1. Concrete default try_with_params rejects unsupported alpha_quality under Strict,
    //    rejects invalid floats under every policy, and accepts + logs under SnapToSupported.
    let cfg = DefaultPolicyLossyCodec::default();
    let dyn_cfg: &dyn DynEncoderConfig = &cfg;

    let strict_alpha = EncodeParams::new().with_alpha_quality(90.0);
    assert!(matches!(
        cfg.clone().try_with_params(&strict_alpha),
        Err(EncodeParamsError::UnsupportedKnob {
            axis: ResolutionAxis::AlphaQuality,
            ..
        })
    ));
    // DynEncodeJob: Debug enables .unwrap_err() on dyn_job_with!
    assert!(matches!(
        dyn_cfg.dyn_job_with(&strict_alpha).unwrap_err(),
        EncodeParamsError::UnsupportedKnob {
            axis: ResolutionAxis::AlphaQuality,
            ..
        }
    ));

    for bad_q in [f32::NAN, f32::INFINITY, -1.0, 101.0] {
        let bad = EncodeParams::new()
            .with_alpha_quality(bad_q)
            .with_conflict_policy(ConflictPolicy::SnapToSupported);
        assert!(matches!(
            cfg.clone().try_with_params(&bad),
            Err(EncodeParamsError::InvalidValue {
                axis: ResolutionAxis::AlphaQuality,
                ..
            })
        ));
    }

    // Advisory prefer_streaming is NOT rejected under Strict.
    let adv_stream = EncodeParams::new().with_prefer_streaming(true);
    let pt = cfg
        .try_resolve_operating_point_with(&adv_stream, &ImageCharacteristics::new(64, 64, FMT_RGB8))
        .unwrap();
    assert!(pt.adjustments().iter().any(|a| matches!(
        a,
        ResolutionAdjustment::IgnoredUnsupported {
            axis: ResolutionAxis::Streaming,
            ..
        }
    )));

    // 2. Handwritten DynEncoderConfig that overrides `dyn_with_params` (mode switch)
    //    automatically gets live post-params metadata from default `dyn_supported_*_with`.
    struct ModeSwitchDyn {
        lossless: bool,
    }
    impl DynEncoderConfig for ModeSwitchDyn {
        fn format(&self) -> ImageFormat {
            ImageFormat::WebP
        }
        fn supported_pixel_formats(&self) -> &'static [PixelFormat] {
            &RGB8_FORMATS
        }
        fn capabilities(&self) -> &'static EncodeCapabilities {
            &EncodeCapabilities::EMPTY
        }
        fn as_any(&self) -> &(dyn Any + 'static) {
            self
        }
        fn dyn_job(&self) -> Box<dyn DynEncodeJob + 'static> {
            DefaultPolicyLossyCodec::default().dyn_job()
        }
        fn dyn_with_params(
            &self,
            params: &EncodeParams,
        ) -> Result<Box<dyn DynEncoderConfig>, EncodeParamsError> {
            let lossless = match params.fidelity() {
                Some(Fidelity::Lossless) => true,
                Some(_) => false,
                None => self.lossless,
            };
            Ok(Box::new(Self { lossless }))
        }
        fn dyn_supported_efforts(&self) -> EffortSupport {
            static LOSSY_STEPS: [EffortStep; 2] = [
                EffortStep::new(Effort::FASTEST, "fast"),
                EffortStep::new(Effort::MAX_PRACTICAL, "best"),
            ];
            static LOSSLESS_STEPS: [EffortStep; 1] = [EffortStep::new(Effort::BALANCED, "ll")];
            if self.lossless {
                EffortSupport::new(&LOSSLESS_STEPS)
            } else {
                EffortSupport::new(&LOSSY_STEPS)
            }
        }
        fn dyn_supported_decode_complexities(&self) -> Cow<'static, [DecodeComplexityOption]> {
            static LOSSY_DCX: [DecodeComplexityOption; 2] = [
                DecodeComplexityOption::new(DecodeComplexity::Fast, "fast"),
                DecodeComplexityOption::new(DecodeComplexity::Unconstrained, "full"),
            ];
            static LOSSLESS_DCX: [DecodeComplexityOption; 1] = [DecodeComplexityOption::new(
                DecodeComplexity::Unconstrained,
                "ll",
            )];
            if self.lossless {
                Cow::Borrowed(&LOSSLESS_DCX)
            } else {
                Cow::Borrowed(&LOSSY_DCX)
            }
        }
    }

    let mode_dyn = ModeSwitchDyn { lossless: false };
    assert_eq!(mode_dyn.dyn_supported_efforts().steps().len(), 2);
    assert_eq!(mode_dyn.dyn_supported_decode_complexities().len(), 2);
    let ll_params = EncodeParams::new().with_fidelity(Fidelity::Lossless);
    assert_eq!(
        mode_dyn
            .dyn_supported_efforts_with(&ll_params)
            .unwrap()
            .steps()
            .len(),
        1
    );
    assert_eq!(
        mode_dyn
            .dyn_supported_decode_complexities_with(&ll_params)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn apply_to_params_strict_replay_conflict_helpers_and_codec_set_provider_jobs() {
    // 1. ConflictPolicy helpers + custom_params_eq
    #[derive(Clone, Debug, PartialEq)]
    struct TinyCustom(u8);
    impl CustomCodecParams for TinyCustom {
        fn format(&self) -> ImageFormat {
            ImageFormat::Jpeg
        }
        fn dyn_eq(&self, other: &dyn CustomCodecParams) -> bool {
            custom_params_eq(self, other)
        }
    }
    let a = TinyCustom(3);
    let b = TinyCustom(3);
    let c = TinyCustom(4);
    assert!(a.dyn_eq(&b));
    assert!(!a.dyn_eq(&c));

    assert!(matches!(
        ConflictPolicy::Strict.resolve_conflict(ResolutionAxis::Effort, "speed", "conflict"),
        Err(CustomParamsError::Conflict {
            axis: ResolutionAxis::Effort,
            ..
        })
    ));
    let (winner, adj) = ConflictPolicy::PreferStandard
        .resolve_conflict(ResolutionAxis::Effort, "speed", "standard wins")
        .unwrap();
    assert_eq!(winner, ConflictResolution::UseStandard);
    assert!(matches!(
        adj,
        ResolutionAdjustment::CustomOverridden {
            axis: ResolutionAxis::Effort,
            field: "speed",
            ..
        }
    ));
    let (winner_c, adj_c) = ConflictPolicy::PreferCustom
        .resolve_conflict(ResolutionAxis::Effort, "speed", "custom wins")
        .unwrap();
    assert_eq!(winner_c, ConflictResolution::UseCustom);
    assert!(matches!(
        adj_c,
        ResolutionAdjustment::StandardOverridden {
            axis: ResolutionAxis::Effort,
            ..
        }
    ));

    let foreign = EncodeParams::new().with_custom(ForeignWebpParams { sharp_yuv: true });
    assert!(matches!(
        ConflictPolicy::Strict.extract_custom::<TinyCustom>(&foreign),
        Err(CustomParamsError::ForeignType { .. })
    ));
    let (extracted, foreign_adj) = ConflictPolicy::SnapToSupported
        .extract_custom::<TinyCustom>(&foreign)
        .unwrap();
    assert!(extracted.is_none());
    assert!(matches!(
        foreign_adj,
        Some(ResolutionAdjustment::IgnoredForeignCustom { .. })
    ));

    // 2. OperatingPoint::apply_to_params upgrades Strict -> PreferCustom when
    //    resolved_custom is present so exact picker replay does not self-conflict,
    //    while still rejecting foreign codecs with ForeignType!
    let custom_pt = OperatingPoint::new(DecodeComplexity::Unconstrained)
        .with_effective_effort(Effort::BALANCED)
        .with_resolved_custom(JpegCustomParams {
            progressive: true,
            subsampling_420: false,
        });
    let replayed = custom_pt.apply_to_params(&EncodeParams::new());
    assert_eq!(replayed.conflict_policy(), ConflictPolicy::PreferCustom);
    // Foreign codec still fails closed under PreferCustom!
    let legacy = DefaultPolicyLossyCodec::default();
    assert!(matches!(
        legacy.try_with_params(&replayed),
        Err(EncodeParamsError::Custom(
            CustomParamsError::ForeignType { .. }
        ))
    ));

    // 3. OperatingPointCandidate: Clone (even with a failed EncodePlan!)
    let cfg = CombinatorialCodecConfig::default();
    let tiny = ImageCharacteristics::new(64, 8, FMT_RGB8);
    let tiny_decl = EncodeDeclaration::new(64, 8, FMT_RGB8);
    let cands = enumerate_operating_points(
        &cfg,
        &tiny,
        &ComputeEnvironment::conservative(),
        None,
        Some(&tiny_decl),
    );
    let failed_plan_cand = cands
        .iter()
        .find(|c| matches!(c.plan(), Some(Err(_))))
        .expect("expected failed plan candidate")
        .clone();
    assert!(!failed_plan_cand.fits_limits());
    assert!(matches!(failed_plan_cand.plan(), Some(Err(_))));

    // 4. CodecSet::encode_job_from and encode_job_send_for_factory preserve
    //    non-first provider identity AND stamp CodecSet defaults!
    let prov1_id = RegistrationId::new("test.jpeg.first").unwrap();
    let prov2_id = RegistrationId::new("test.jpeg.second").unwrap();
    let prov1 = CombinatorialCodecConfig::default(); // subsampling_420 = true
    let prov2 = CombinatorialCodecConfig {
        subsampling_420: false,
        ..CombinatorialCodecConfig::default()
    };

    let codecs = CodecSet::new()
        .with_named_send_encoder(prov1_id.clone(), "v1", prov1)
        .unwrap()
        .with_named_send_encoder(prov2_id.clone(), "v2", prov2)
        .unwrap()
        .with_limits(ResourceLimits::none().with_max_width(32));

    let second_factory = codecs
        .factories::<ImageEncodeRole>(&ImageFormat::Jpeg)
        .nth(1)
        .expect("second provider");
    assert_eq!(second_factory.id, prov2_id);

    let pixels = PixelBuf::from_bytes(alloc::vec![0u8; 4 * 4 * 3], 4, 4, FMT_RGB8).unwrap();
    let params = EncodeParams::new().with_decode_complexity(DecodeComplexity::Fast);
    let out_from = codecs
        .encode_job_from(second_factory.factory.config(), Some(&params))
        .unwrap()
        .encode(pixels.as_view())
        .unwrap();
    // Byte 0 is subsampling_420 (0 for prov2 vs 1 for prov1).
    assert_eq!(out_from.data(), &[0]);

    let out_send = codecs
        .encode_job_send_for_factory(&*second_factory.factory, Some(&params))
        .unwrap()
        .encode(pixels.as_view())
        .unwrap();
    assert_eq!(out_send.data(), &[0]);

    // Registry defaults (e.g. checked EncodePolicy) ARE stamped by encode_job_from!
    let strict_policy_codecs = CodecSet::new()
        .with_named_send_encoder(prov1_id, "v1", CombinatorialCodecConfig::default())
        .unwrap()
        .with_encode_policy(
            zencodec::encode::EncodePolicy::none()
                .with_color(zencodec::ColorEmitPolicy::Compatibility),
        );
    let factory_ref = strict_policy_codecs
        .factories::<ImageEncodeRole>(&ImageFormat::Jpeg)
        .next()
        .unwrap();
    let policy_err = strict_policy_codecs
        .encode_job_from(factory_ref.factory.config(), Some(&params))
        .unwrap_err();
    assert!(matches!(policy_err, CodecSetError::Codec(_)));
}
