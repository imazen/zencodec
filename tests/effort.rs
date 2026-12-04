//! Integration tests for the simplified algebraic `Effort` MVP:
//! minimal/legacy/native configs, `EncodeParams::with_effort`, `DynEncoderConfig`,
//! and `CodecSet` error propagation.

use zencodec::encode::{
    DynEncoderConfig, Effort, EffortError, EncodeCapabilities, EncodeDeclaration, EncodeJob,
    EncodeOutput, EncodeParams, EncodeParamsError, Encoder, EncoderConfig, Unsupported, WorkBudget,
};
use zencodec::errors::{CategorizedError, ErrorCategory, RequestError};
use zencodec::estimate::{ComputeEnvironment, ImageCharacteristics, ResourceEstimate};
use zencodec::helpers::codec_spec;
use zencodec::{
    CodecSet, CodecSetError, ImageFormat, Metadata, ResourceLimits, SharedPulse,
    UnsupportedOperation,
};
use zenpixels::{PixelBuf, PixelFormat, PixelView, SampleLayout};

static RGB8_FORMATS: [PixelFormat; 1] = [codec_spec(SampleLayout::RGB8)];

#[derive(Clone, Copy)]
struct DummyEnc {
    effort: Effort,
}

impl Encoder for DummyEnc {
    type Error = UnsupportedOperation;

    fn reject(op: UnsupportedOperation) -> Self::Error {
        op
    }

    fn encode(self, pixels: PixelView<'_>) -> Result<EncodeOutput, Self::Error> {
        let tag = match self.effort {
            Effort::Fixed(x) => (x * 10.0) as u8,
            Effort::Adaptive(x) => 100 + (x * 10.0) as u8,
            Effort::Work(WorkBudget::PerImage(u)) => 200 + (u.min(20) as u8),
            Effort::Work(WorkBudget::PerMegapixel(u)) => 220 + (u.min(20) as u8),
            Effort::CodecSpecific(n) => (n + 50).clamp(0, 255) as u8,
            _ => 255,
        };
        let mut out = vec![tag];
        out.extend_from_slice(pixels.row(0));
        Ok(EncodeOutput::new(out, ImageFormat::Png))
    }
}

struct RecordingJob {
    effort: Effort,
}

impl EncodeJob for RecordingJob {
    type Error = UnsupportedOperation;
    type Enc = DummyEnc;
    type RowEnc = Unsupported<UnsupportedOperation>;
    type AnimationFrameEnc = Unsupported<UnsupportedOperation>;

    fn with_pulse(self, _pulse: SharedPulse) -> Self {
        self
    }

    fn with_limits(self, _limits: ResourceLimits) -> Self {
        self
    }

    fn with_unfiltered_metadata(self, _metadata: Metadata) -> Self {
        self
    }

    fn encoder(self) -> Result<Self::Enc, Self::Error> {
        Ok(DummyEnc {
            effort: self.effort,
        })
    }

    fn row_encoder(self, _declaration: &EncodeDeclaration) -> Result<Self::RowEnc, Self::Error> {
        Err(UnsupportedOperation::RowLevelEncode)
    }

    fn animation_frame_encoder(self) -> Result<Self::AnimationFrameEnc, Self::Error> {
        Err(UnsupportedOperation::AnimationEncode)
    }
}

// ===========================================================================
// 1. Minimal config (`effort_range: None`)
// ===========================================================================

#[derive(Clone, Default)]
struct MinimalConfig;

impl EncoderConfig for MinimalConfig {
    type Error = UnsupportedOperation;
    type Job = RecordingJob;

    fn format() -> ImageFormat {
        ImageFormat::Pnm
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        &RGB8_FORMATS
    }

    fn job(self) -> Self::Job {
        RecordingJob {
            effort: Effort::BALANCED,
        }
    }
}

// ===========================================================================
// 2. Legacy config (`effort_range(0, 10)`)
// ===========================================================================

static LEGACY_CAPS: EncodeCapabilities = EncodeCapabilities::new().with_effort_range(0, 10);

#[derive(Clone)]
struct LegacyConfig {
    effort: i32,
}

impl Default for LegacyConfig {
    fn default() -> Self {
        Self { effort: 5 }
    }
}

impl EncoderConfig for LegacyConfig {
    type Error = UnsupportedOperation;
    type Job = RecordingJob;

    fn format() -> ImageFormat {
        ImageFormat::Png
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        &RGB8_FORMATS
    }

    fn capabilities() -> &'static EncodeCapabilities {
        &LEGACY_CAPS
    }

    fn with_generic_effort(mut self, effort: i32) -> Self {
        self.effort = effort;
        self
    }

    fn generic_effort(&self) -> Option<i32> {
        Some(self.effort)
    }

    fn job(self) -> Self::Job {
        RecordingJob {
            effort: Effort::CodecSpecific(self.effort),
        }
    }
}

// ===========================================================================
// 3. Native config (supports >1.0 up to 2.0, Adaptive, Work, CodecSpecific -3..=13)
// ===========================================================================

static NATIVE_CAPS: EncodeCapabilities = EncodeCapabilities::new().with_effort_range(-3, 13);

#[derive(Clone)]
struct NativeEffortConfig {
    effort: Effort,
}

impl Default for NativeEffortConfig {
    fn default() -> Self {
        Self {
            effort: Effort::BALANCED,
        }
    }
}

impl EncoderConfig for NativeEffortConfig {
    type Error = UnsupportedOperation;
    type Job = RecordingJob;

    fn format() -> ImageFormat {
        ImageFormat::Png
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        &RGB8_FORMATS
    }

    fn capabilities() -> &'static EncodeCapabilities {
        &NATIVE_CAPS
    }

    fn try_with_effort(mut self, effort: Effort) -> Result<Self, EffortError> {
        effort.validate()?;
        match effort {
            Effort::Fixed(lvl) if lvl <= 2.0 => self.effort = Effort::Fixed(lvl),
            Effort::Adaptive(base) if base <= 1.5 => self.effort = Effort::Adaptive(base),
            Effort::Work(budget) => self.effort = Effort::Work(budget),
            Effort::CodecSpecific(n) if (-3..=13).contains(&n) => {
                self.effort = Effort::CodecSpecific(n);
            }
            _ => return Err(EffortError::Unsupported),
        }
        Ok(self)
    }

    fn effort(&self) -> Option<Effort> {
        Some(self.effort)
    }

    fn estimate_encode_resources(
        &self,
        _image: &ImageCharacteristics,
        _compute: &ComputeEnvironment,
    ) -> ResourceEstimate {
        let wall_ms = match self.effort {
            Effort::Fixed(x) => (x * 100.0) as u64,
            Effort::Adaptive(x) => (x * 120.0) as u64,
            Effort::Work(WorkBudget::PerImage(u)) => u,
            Effort::Work(WorkBudget::PerMegapixel(u)) => u * 2,
            Effort::CodecSpecific(n) => (n + 10).max(1) as u64 * 10,
            _ => 50,
        };
        ResourceEstimate::new(4 << 20, wall_ms)
    }

    fn job(self) -> Self::Job {
        RecordingJob {
            effort: self.effort,
        }
    }
}

// ===========================================================================
// Tests
// ===========================================================================

#[test]
fn minimal_config_rejects_effort_and_validates_inputs() {
    let cfg = MinimalConfig;
    assert_eq!(cfg.effort(), None);
    assert_eq!(
        cfg.clone().try_with_effort(Effort::BALANCED).err(),
        Some(EffortError::Unsupported)
    );
    assert_eq!(
        cfg.clone().try_with_effort(Effort::Fixed(f32::NAN)).err(),
        Some(EffortError::InvalidValue)
    );
    assert_eq!(
        cfg.clone().try_with_effort(Effort::Fixed(-0.1)).err(),
        Some(EffortError::InvalidValue)
    );
    assert_eq!(
        cfg.try_with_effort(Effort::Adaptive(f32::INFINITY)).err(),
        Some(EffortError::InvalidValue)
    );
}

#[test]
fn legacy_config_bridges_practical_fixed_and_rejects_codec_specific_or_unsupported() {
    let cfg = LegacyConfig::default();
    let img = ImageCharacteristics::new(16, 16, codec_spec(SampleLayout::RGB8));

    let support = cfg.supported_efforts();
    assert_eq!(support.max_fixed(), Some(1.0));
    assert!(!support.supports_adaptive());
    assert!(!support.supports_work_budget());
    assert_eq!(support.native_range(), None);

    assert_eq!(Effort::fixed_percent(50), Effort::BALANCED);
    assert_eq!(Effort::fixed_percent(150), Effort::ARCHIVAL);
    assert_eq!(Effort::adaptive_percent(25), Effort::adaptive(0.25));

    assert!(cfg.check_effort(Effort::FASTEST).is_ok());
    let fast = cfg.clone().try_with_effort(Effort::FASTEST).unwrap();
    assert_eq!(fast.generic_effort(), Some(0));
    let p_fast = fast.try_resolve_operating_point(&img).unwrap();
    assert_eq!(p_fast.effective_native_effort(), Some(0));
    assert_eq!(p_fast.resolved_fingerprint(), None); // row-safe default

    let bal = cfg.clone().try_with_effort(Effort::BALANCED).unwrap();
    assert_eq!(bal.generic_effort(), Some(5));
    assert_eq!(
        bal.try_resolve_operating_point(&img)
            .unwrap()
            .effective_native_effort(),
        Some(5)
    );

    for unsupported in [
        Effort::ARCHIVAL,
        Effort::CodecSpecific(8),
        Effort::CodecSpecific(11),
        Effort::adaptive(0.5),
        Effort::work(200),
        Effort::work_per_megapixel(100),
    ] {
        assert_eq!(cfg.check_effort(unsupported), Err(EffortError::Unsupported));
        assert_eq!(
            cfg.clone().try_with_effort(unsupported).err(),
            Some(EffortError::Unsupported)
        );
    }
}

#[test]
fn native_config_plumbs_through_encode_params_dyn_and_codec_set() {
    let cfg = NativeEffortConfig::default();

    // Concrete config accepts >1.0 archival, adaptive, work, and native preset.
    let archival = cfg.clone().try_with_effort(Effort::ARCHIVAL).unwrap();
    assert_eq!(archival.effort(), Some(Effort::ARCHIVAL));
    assert_eq!(
        cfg.clone().try_with_effort(Effort::Fixed(2.5)).err(),
        Some(EffortError::Unsupported)
    );
    assert_eq!(
        cfg.clone().try_with_effort(Effort::CodecSpecific(-9)).err(),
        Some(EffortError::Unsupported)
    );

    let pixels = PixelBuf::from_bytes(vec![9, 8, 7], 1, 1, codec_spec(SampleLayout::RGB8)).unwrap();
    let img = ImageCharacteristics::new(16, 16, codec_spec(SampleLayout::RGB8));
    let compute = ComputeEnvironment::conservative();

    // Plumb through DynEncoderConfig::dyn_job_with & estimate_encode_resources_with
    let dyn_cfg: &dyn DynEncoderConfig = &cfg;
    let params = EncodeParams::new().with_effort(Effort::ARCHIVAL);
    assert_eq!(params.effort(), Some(Effort::ARCHIVAL));
    assert!(!params.is_empty());

    let est = dyn_cfg
        .estimate_encode_resources_with(&params, &img, &compute)
        .unwrap();
    assert_eq!(est.wall_ms(), Some(150));

    let out = dyn_cfg
        .dyn_job_with(&params)
        .unwrap()
        .encode(pixels.as_view())
        .unwrap();
    assert_eq!(out.data(), &[15, 9, 8, 7]);

    // Plumb through CodecSet::encode_with_params (including WorkBudget & rejection).
    let codecs = CodecSet::new().with_send_encoder(cfg);
    let work_params = EncodeParams::new().with_effort(Effort::work(7));
    let work_out = codecs
        .encode_with_params(ImageFormat::Png, &work_params, pixels.as_view())
        .unwrap();
    assert_eq!(work_out.data(), &[207, 9, 8, 7]);

    let bad_params = EncodeParams::new().with_effort(Effort::Fixed(3.0));
    let err = codecs
        .encode_with_params(ImageFormat::Png, &bad_params, pixels.as_view())
        .unwrap_err();
    match err {
        CodecSetError::Codec(inner) => {
            let typed = inner
                .downcast_ref::<EncodeParamsError>()
                .expect("EncodeParamsError");
            assert!(matches!(
                typed,
                EncodeParamsError::Effort(EffortError::Unsupported)
            ));
            assert_eq!(
                typed.category(),
                ErrorCategory::Request(RequestError::Unsupported(UnsupportedOperation::Effort))
            );
        }
        other => panic!("unexpected CodecSetError: {other:?}"),
    }
}

#[test]
fn error_categories_match_contract() {
    assert_eq!(
        EffortError::InvalidValue.category(),
        ErrorCategory::Request(RequestError::Invalid(
            zencodec::errors::InvalidKind::Parameters
        ))
    );
    assert_eq!(
        EffortError::Unsupported.category(),
        ErrorCategory::Request(RequestError::Unsupported(UnsupportedOperation::Effort))
    );
}

#[test]
fn normalize_from_range_inverts_ascending_and_inverted_scales() {
    // Ascending [0, 10]
    assert_eq!(Effort::normalize_from_range(0, [0, 10]), 0.0);
    assert_eq!(Effort::normalize_from_range(5, [0, 10]), 0.5);
    assert_eq!(Effort::normalize_from_range(10, [0, 10]), 1.0);
    assert_eq!(Effort::normalize_from_range(-5, [0, 10]), 0.0);
    assert_eq!(Effort::normalize_from_range(99, [0, 10]), 1.0);

    // Inverted AV1 [10, 0] (10 = fastest, 0 = slowest)
    assert_eq!(Effort::normalize_from_range(10, [10, 0]), 0.0);
    assert_eq!(Effort::normalize_from_range(6, [10, 0]), 0.4);
    assert_eq!(Effort::normalize_from_range(5, [10, 0]), 0.5);
    assert_eq!(Effort::normalize_from_range(0, [10, 0]), 1.0);
    for speed in 0..=10 {
        let level = Effort::normalize_from_range(speed, [10, 0]);
        assert_eq!(Effort::map_level_to_range(level, [10, 0]), speed);
    }

    // Degenerate and extreme i32 bounds (no overflow)
    assert_eq!(Effort::normalize_from_range(5, [5, 5]), 0.0);
    assert_eq!(
        Effort::normalize_from_range(i32::MIN, [i32::MIN, i32::MAX]),
        0.0
    );
    assert_eq!(
        Effort::normalize_from_range(i32::MAX, [i32::MIN, i32::MAX]),
        1.0
    );
    assert_eq!(
        Effort::normalize_from_range(i32::MAX, [i32::MAX, i32::MIN]),
        0.0
    );
    assert_eq!(
        Effort::normalize_from_range(i32::MIN, [i32::MAX, i32::MIN]),
        1.0
    );
}
