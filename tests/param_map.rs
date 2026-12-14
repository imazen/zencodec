//! Unit and integration tests for dynamic `ParamMap`, `ParamDescriptor` schemas,
//! standard & format-namespaced map splitting, `DecodeParams::from_param_map`,
//! `EncoderConfig` / `DynEncoderConfig` defaulted param-map methods, and
//! `CodecSet::{encoder_param_schema, resolve_operating_point_with_map, encode_with_map}`.

extern crate alloc;
use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use core::any::Any;
use core::error::Error;

use zencodec::decode::{
    Decode, DecodeCapabilities, DecodeJob, DecodeOutput, DecodeParams, DecoderConfig,
    DynDecoderConfig, GainMapRender, SplitDecodeMap,
};
use zencodec::encode::{
    BoxedError, ConflictPolicy, CustomCodecParams, CustomParamsError, DecodeComplexity,
    DynEncodeJob, DynEncoderConfig, Effort, EncodeCapabilities, EncodeDeclaration, EncodeJob,
    EncodeOutput, EncodeParams, EncodeParamsError, Encoder, EncoderConfig, Fidelity,
    NamespacePolicy, OperatingPoint, ParamDescriptor, ParamKind, ParamMap, ParamParseError,
    ParamScalar, ParamValue, ResolutionAdjustment, ResolutionAxis, Unsupported, custom_params_eq,
};
use zencodec::errors::{CategorizedError, ErrorCategory, InvalidKind, RequestError};
use zencodec::estimate::ImageCharacteristics;
use zencodec::{
    CodecSet, CodecSetError, ImageFormat, Metadata, Orientation, OrientationHint, ResourceLimits,
    SharedPulse, UnsupportedOperation, find_cause,
};
use zenpixels::{PixelBuf, PixelFormat, PixelView};

const FMT_RGB8: PixelFormat = PixelFormat::RGB8_SRGB;
static RGB8_FORMATS: [PixelFormat; 1] = [FMT_RGB8];

// ===========================================================================
// Mock JXL & WebP codecs with static schemas & custom params
// ===========================================================================

static JXL_SCHEMA: [ParamDescriptor; 4] = [
    ParamDescriptor::int("epf", 0, 3, "Edge-preserving filter strength (0..=3)")
        .with_default_int(2),
    ParamDescriptor::float(
        "butteraugli_distance",
        0.0,
        15.0,
        "Target Butteraugli distance",
    )
    .with_default_float(1.0),
    ParamDescriptor::bool("modular", "Use modular mode instead of VarDCT").with_default_bool(false),
    ParamDescriptor::enumeration(
        "photon_noise",
        &["off", "iso400", "iso1600"],
        "Synthetic photon noise preset",
    )
    .with_default_str("off"),
];

#[derive(Clone, Debug, PartialEq)]
struct JxlCustomParams {
    epf: i64,
    butteraugli_distance: f64,
    modular: bool,
    photon_noise: Cow<'static, str>,
}

impl Default for JxlCustomParams {
    fn default() -> Self {
        Self {
            epf: 2,
            butteraugli_distance: 1.0,
            modular: false,
            photon_noise: Cow::Borrowed("off"),
        }
    }
}

impl CustomCodecParams for JxlCustomParams {
    fn format(&self) -> ImageFormat {
        ImageFormat::Jxl
    }

    fn type_name(&self) -> &'static str {
        "test::JxlCustomParams"
    }

    fn dyn_eq(&self, other: &dyn CustomCodecParams) -> bool {
        custom_params_eq(self, other)
    }
}

#[derive(Clone, Debug)]
struct MockJxlEncoderConfig {
    fidelity: Fidelity,
    effort: Effort,
    dcx: DecodeComplexity,
    custom: JxlCustomParams,
}

impl Default for MockJxlEncoderConfig {
    fn default() -> Self {
        Self {
            fidelity: Fidelity::codec_quality(85.0),
            effort: Effort::BALANCED,
            dcx: DecodeComplexity::Unconstrained,
            custom: JxlCustomParams::default(),
        }
    }
}

struct MockJxlJob(MockJxlEncoderConfig);
struct MockJxlEnc(MockJxlEncoderConfig);

impl Encoder for MockJxlEnc {
    type Error = UnsupportedOperation;

    fn reject(op: UnsupportedOperation) -> Self::Error {
        op
    }

    fn encode(self, _pixels: PixelView<'_>) -> Result<EncodeOutput, Self::Error> {
        let payload = format!(
            "jxl:epf={};dist={:.2};mod={};noise={}",
            self.0.custom.epf,
            self.0.custom.butteraugli_distance,
            self.0.custom.modular,
            self.0.custom.photon_noise
        );
        Ok(EncodeOutput::new(payload.into_bytes(), ImageFormat::Jxl))
    }
}

impl EncodeJob for MockJxlJob {
    type Error = UnsupportedOperation;
    type Enc = MockJxlEnc;
    type RowEnc = Unsupported<UnsupportedOperation>;
    type AnimationFrameEnc = Unsupported<UnsupportedOperation>;

    fn with_pulse(self, _: SharedPulse) -> Self {
        self
    }

    fn with_limits(self, _: ResourceLimits) -> Self {
        self
    }

    fn with_unfiltered_metadata(self, _: Metadata) -> Self {
        self
    }

    fn encoder(self) -> Result<Self::Enc, Self::Error> {
        Ok(MockJxlEnc(self.0))
    }

    fn row_encoder(self, _: &EncodeDeclaration) -> Result<Self::RowEnc, Self::Error> {
        Err(UnsupportedOperation::RowLevelEncode)
    }

    fn animation_frame_encoder(self) -> Result<Self::AnimationFrameEnc, Self::Error> {
        Err(UnsupportedOperation::AnimationEncode)
    }
}

impl EncoderConfig for MockJxlEncoderConfig {
    type Error = UnsupportedOperation;
    type Job = MockJxlJob;

    fn format() -> ImageFormat {
        ImageFormat::Jxl
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        &RGB8_FORMATS
    }

    fn with_fidelity(mut self, fidelity: Fidelity) -> Self {
        self.fidelity = fidelity;
        self
    }

    fn resolved_target_fidelity(&self) -> Option<Fidelity> {
        Some(self.fidelity)
    }

    fn try_with_effort(mut self, effort: Effort) -> Result<Self, zencodec::encode::EffortError> {
        effort.validate()?;
        self.effort = effort;
        Ok(self)
    }

    fn effort(&self) -> Option<Effort> {
        Some(self.effort)
    }

    fn try_with_decode_complexity(
        mut self,
        complexity: DecodeComplexity,
    ) -> Result<Self, zencodec::encode::DecodeComplexityError> {
        self.dcx = complexity;
        Ok(self)
    }

    fn decode_complexity(&self) -> Option<DecodeComplexity> {
        Some(self.dcx)
    }

    fn custom_param_schema(&self) -> &'static [ParamDescriptor] {
        &JXL_SCHEMA
    }

    fn parse_custom_params(
        &self,
        map: &ParamMap,
    ) -> Result<Option<Arc<dyn CustomCodecParams>>, ParamParseError> {
        map.validate_against_schema(self.custom_param_schema())?;
        if map.is_empty() {
            return Ok(None);
        }
        let mut parsed = self.custom.clone();
        if let Some(epf) = map.get_i64("epf") {
            parsed.epf = epf;
        }
        if let Some(dist) = map.get_f64("butteraugli_distance") {
            parsed.butteraugli_distance = dist;
        }
        if let Some(modular) = map.get_bool("modular") {
            parsed.modular = modular;
        }
        if let Some(noise) = map.get_str("photon_noise") {
            parsed.photon_noise = Cow::Owned(String::from(noise));
        }
        Ok(Some(Arc::new(parsed)))
    }

    fn try_with_params(mut self, params: &EncodeParams) -> Result<Self, EncodeParamsError> {
        let policy = params.conflict_policy();
        let (custom, _) = policy.extract_custom::<JxlCustomParams>(params)?;
        if let Some(c) = custom {
            self.custom = c.clone();
        }
        if let Some(fidelity) = params.fidelity() {
            self = self.try_with_fidelity(fidelity)?;
        }
        if let Some(effort) = params.effort() {
            self = self.try_with_effort(effort)?;
        }
        if let Some(dcx) = params.decode_complexity() {
            self = self.try_with_decode_complexity(dcx)?;
        }
        Ok(self)
    }

    fn try_resolve_operating_point(
        &self,
        _image: &ImageCharacteristics,
    ) -> Result<OperatingPoint, EncodeParamsError> {
        Ok(OperatingPoint::new(self.dcx)
            .with_requested_fidelity(self.fidelity)
            .with_effective_fidelity(self.fidelity)
            .with_requested_effort(self.effort)
            .with_effective_effort(self.effort)
            .with_resolved_custom(self.custom.clone()))
    }

    fn job(self) -> Self::Job {
        MockJxlJob(self)
    }
}

static WEBP_SCHEMA: [ParamDescriptor; 3] = [
    ParamDescriptor::int("sns", 0, 100, "Spatial noise shaping strength (0..=100)")
        .with_default_int(50),
    ParamDescriptor::enumeration(
        "preset",
        &["default", "photo", "drawing", "icon"],
        "Tuning preset",
    )
    .with_default_str("default"),
    ParamDescriptor::str("note", "Free-form diagnostic note"),
];

#[derive(Clone, Debug, PartialEq)]
struct WebpCustomParams {
    sns: i64,
    preset: Cow<'static, str>,
    note: Option<String>,
}

impl Default for WebpCustomParams {
    fn default() -> Self {
        Self {
            sns: 50,
            preset: Cow::Borrowed("default"),
            note: None,
        }
    }
}

impl CustomCodecParams for WebpCustomParams {
    fn format(&self) -> ImageFormat {
        ImageFormat::WebP
    }

    fn type_name(&self) -> &'static str {
        "test::WebpCustomParams"
    }

    fn dyn_eq(&self, other: &dyn CustomCodecParams) -> bool {
        custom_params_eq(self, other)
    }
}

static WEBP_CAPS: EncodeCapabilities = EncodeCapabilities::new()
    .with_lossy(true)
    .with_lossless(true)
    .with_effort_range(0, 6);

#[derive(Clone, Debug)]
struct MockWebpEncoderConfig {
    fidelity: Fidelity,
    generic_effort: Option<i32>,
    alpha_quality: Option<f32>,
    custom: WebpCustomParams,
}

impl Default for MockWebpEncoderConfig {
    fn default() -> Self {
        Self {
            fidelity: Fidelity::codec_quality(75.0),
            generic_effort: None,
            alpha_quality: None,
            custom: WebpCustomParams::default(),
        }
    }
}

struct MockWebpJob(MockWebpEncoderConfig);
struct MockWebpEnc(MockWebpEncoderConfig);

impl Encoder for MockWebpEnc {
    type Error = UnsupportedOperation;

    fn reject(op: UnsupportedOperation) -> Self::Error {
        op
    }

    fn encode(self, _pixels: PixelView<'_>) -> Result<EncodeOutput, Self::Error> {
        let payload = format!(
            "webp:sns={};preset={}",
            self.0.custom.sns, self.0.custom.preset
        );
        Ok(EncodeOutput::new(payload.into_bytes(), ImageFormat::WebP))
    }
}

impl EncodeJob for MockWebpJob {
    type Error = UnsupportedOperation;
    type Enc = MockWebpEnc;
    type RowEnc = Unsupported<UnsupportedOperation>;
    type AnimationFrameEnc = Unsupported<UnsupportedOperation>;

    fn with_pulse(self, _: SharedPulse) -> Self {
        self
    }

    fn with_limits(self, _: ResourceLimits) -> Self {
        self
    }

    fn with_unfiltered_metadata(self, _: Metadata) -> Self {
        self
    }

    fn encoder(self) -> Result<Self::Enc, Self::Error> {
        Ok(MockWebpEnc(self.0))
    }

    fn row_encoder(self, _: &EncodeDeclaration) -> Result<Self::RowEnc, Self::Error> {
        Err(UnsupportedOperation::RowLevelEncode)
    }

    fn animation_frame_encoder(self) -> Result<Self::AnimationFrameEnc, Self::Error> {
        Err(UnsupportedOperation::AnimationEncode)
    }
}

impl EncoderConfig for MockWebpEncoderConfig {
    type Error = UnsupportedOperation;
    type Job = MockWebpJob;

    fn format() -> ImageFormat {
        ImageFormat::WebP
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        &RGB8_FORMATS
    }

    fn capabilities() -> &'static EncodeCapabilities {
        &WEBP_CAPS
    }

    fn with_fidelity(mut self, fidelity: Fidelity) -> Self {
        self.fidelity = fidelity;
        self
    }

    fn resolved_target_fidelity(&self) -> Option<Fidelity> {
        Some(self.fidelity)
    }

    fn with_generic_effort(mut self, effort: i32) -> Self {
        self.generic_effort = Some(effort);
        self
    }

    fn generic_effort(&self) -> Option<i32> {
        self.generic_effort
    }

    fn with_alpha_quality(mut self, quality: f32) -> Self {
        self.alpha_quality = Some(quality);
        self
    }

    fn alpha_quality(&self) -> Option<f32> {
        self.alpha_quality
    }

    fn custom_param_schema(&self) -> &'static [ParamDescriptor] {
        &WEBP_SCHEMA
    }

    fn parse_custom_params(
        &self,
        map: &ParamMap,
    ) -> Result<Option<Arc<dyn CustomCodecParams>>, ParamParseError> {
        map.validate_against_schema(self.custom_param_schema())?;
        if map.is_empty() {
            return Ok(None);
        }
        let mut parsed = self.custom.clone();
        if let Some(sns) = map.get_i64("sns") {
            parsed.sns = sns;
        }
        if let Some(preset) = map.get_str("preset") {
            parsed.preset = Cow::Owned(String::from(preset));
        }
        if let Some(note) = map.get_str("note") {
            parsed.note = Some(String::from(note));
        }
        Ok(Some(Arc::new(parsed)))
    }

    fn try_with_params(mut self, params: &EncodeParams) -> Result<Self, EncodeParamsError> {
        let policy = params.conflict_policy();
        let (custom, _) = policy.extract_custom::<WebpCustomParams>(params)?;
        if let Some(c) = custom {
            self.custom = c.clone();
        }
        if let Some(fidelity) = params.fidelity() {
            self = self.try_with_fidelity(fidelity)?;
        }
        if let Some(ge) = params.generic_effort() {
            self = self.with_generic_effort(ge);
        }
        if let Some(aq) = params.alpha_quality() {
            self = self.with_alpha_quality(aq);
        }
        Ok(self)
    }

    fn try_resolve_operating_point(
        &self,
        _image: &ImageCharacteristics,
    ) -> Result<OperatingPoint, EncodeParamsError> {
        Ok(OperatingPoint::new(DecodeComplexity::Unconstrained)
            .with_requested_fidelity(self.fidelity)
            .with_effective_fidelity(self.fidelity)
            .with_resolved_custom(self.custom.clone()))
    }

    fn job(self) -> Self::Job {
        MockWebpJob(self)
    }
}

/// Minimal manual `DynEncoderConfig` proving every new method has a default
/// implementation and zero existing manual implementors break.
struct ManualDynConfig;

impl DynEncoderConfig for ManualDynConfig {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn format(&self) -> ImageFormat {
        ImageFormat::Png
    }

    fn supported_pixel_formats(&self) -> &'static [PixelFormat] {
        &RGB8_FORMATS
    }

    fn capabilities(&self) -> &'static EncodeCapabilities {
        &EncodeCapabilities::EMPTY
    }

    fn dyn_job(&self) -> Box<dyn DynEncodeJob + 'static> {
        unimplemented!("not called in schema/param parsing test")
    }
}

// ===========================================================================
// Tests: Value / Scalar / Descriptor / ParamMap fundamentals
// ===========================================================================

#[test]
fn custom_params_error_remains_copy_and_param_error_categorized() {
    fn assert_copy<T: Copy>() {}
    assert_copy::<CustomParamsError>();
    assert_copy::<ParamScalar>();
    assert_copy::<ParamKind>();
    assert_copy::<ParamDescriptor>();

    let err = ParamParseError::UnknownKey {
        key: "epff".into(),
        known_keys: vec!["epf"],
    };
    assert_eq!(
        err.category(),
        ErrorCategory::Request(RequestError::Invalid(InvalidKind::Parameters))
    );
    let wrapped: EncodeParamsError = err.clone().into();
    assert_eq!(
        wrapped.category(),
        ErrorCategory::Request(RequestError::Invalid(InvalidKind::Parameters))
    );
    assert!(wrapped.source().is_some());
    assert!(format!("{wrapped}").contains("epff"));
    assert!(format!("{wrapped}").contains("epf"));

    let boxed: BoxedError = Box::new(wrapped);
    assert_eq!(find_cause::<ParamParseError>(boxed.as_ref()), Some(&err));
}

#[test]
fn param_value_and_scalar_conversions_and_accessors() {
    let b = ParamValue::from(true);
    assert_eq!(b.type_name(), "bool");
    assert_eq!(b.as_bool(), Some(true));
    assert_eq!(b.as_i64(), None);
    assert_eq!(b.as_f64(), None);
    assert_eq!(b.as_str(), None);

    let i32_v = ParamValue::from(-7i32);
    assert_eq!(i32_v.type_name(), "int");
    assert_eq!(i32_v.as_i64(), Some(-7));
    assert_eq!(i32_v.as_f64(), Some(-7.0));

    let u32_v = ParamValue::from(42u32);
    assert_eq!(u32_v, ParamValue::Int(42));

    let f32_v = ParamValue::from(2.5f32);
    assert_eq!(f32_v.type_name(), "float");
    assert_eq!(f32_v.as_f64(), Some(2.5));
    assert_eq!(f32_v.as_i64(), None);

    // Non-finite floats return None from as_f64()
    assert_eq!(ParamValue::from(f64::NAN).as_f64(), None);
    assert_eq!(ParamValue::from(f64::INFINITY).as_f64(), None);
    assert_eq!(ParamValue::from(f64::NEG_INFINITY).as_f64(), None);

    let s_static = ParamValue::from("photo");
    let s_owned = ParamValue::from(String::from("photo"));
    let s_cow = ParamValue::from(Cow::Borrowed("photo"));
    assert_eq!(s_static, s_owned);
    assert_eq!(s_static, s_cow);
    assert_eq!(s_static.type_name(), "str");
    assert_eq!(s_static.as_str(), Some("photo"));

    // ParamScalar const conversion
    const SCALAR_I: ParamScalar = ParamScalar::Int(9);
    const SCALAR_S: ParamScalar = ParamScalar::Str("fast");
    assert_eq!(SCALAR_I.to_value(), ParamValue::Int(9));
    assert_eq!(SCALAR_S.to_value(), ParamValue::from("fast"));
    assert_eq!(
        ParamValue::from(ParamScalar::Bool(false)),
        ParamValue::Bool(false)
    );
    assert_eq!(
        ParamValue::from(ParamScalar::Float(1.5)),
        ParamValue::Float(1.5)
    );
}

#[test]
fn descriptor_validation_widening_ranges_enums_and_non_finite() {
    let d_float = ParamDescriptor::float("dist", 0.0, 10.0, "distance").with_default_float(1.0);
    assert_eq!(d_float.key(), "dist");
    assert_eq!(d_float.default_value(), Some(ParamScalar::Float(1.0)));
    assert_eq!(d_float.description(), "distance");
    assert_eq!(
        d_float.kind(),
        ParamKind::Float {
            min: 0.0,
            max: 10.0
        }
    );

    // Int -> Float widening accepted when in bounds
    assert_eq!(d_float.validate(&ParamValue::Int(5)), Ok(()));
    assert_eq!(d_float.validate(&ParamValue::Float(0.0)), Ok(()));
    assert_eq!(d_float.validate(&ParamValue::Float(10.0)), Ok(()));

    // Out-of-range for both Float and widened Int
    assert!(matches!(
        d_float.validate(&ParamValue::Float(10.1)),
        Err(ParamParseError::OutOfRange { ref key, .. }) if key.as_ref() == "dist"
    ));
    assert!(matches!(
        d_float.validate(&ParamValue::Int(-1)),
        Err(ParamParseError::OutOfRange { ref key, .. }) if key.as_ref() == "dist"
    ));

    // NaN / Inf rejected
    assert!(matches!(
        d_float.validate(&ParamValue::Float(f64::NAN)),
        Err(ParamParseError::InvalidValue { ref key, .. }) if key.as_ref() == "dist"
    ));
    assert!(matches!(
        d_float.validate(&ParamValue::Float(f64::INFINITY)),
        Err(ParamParseError::InvalidValue { ref key, .. }) if key.as_ref() == "dist"
    ));

    // Wrong type for float
    assert_eq!(
        d_float.validate(&ParamValue::from("5.0")),
        Err(ParamParseError::WrongType {
            key: "dist".into(),
            expected: "float",
            actual: "str",
        })
    );

    // Int rejects float (no implicit float->int narrowing)
    let d_int = ParamDescriptor::int("epf", 0, 3, "epf");
    assert_eq!(
        d_int.validate(&ParamValue::Float(2.0)),
        Err(ParamParseError::WrongType {
            key: "epf".into(),
            expected: "int",
            actual: "float",
        })
    );
    assert!(matches!(
        d_int.validate(&ParamValue::Int(4)),
        Err(ParamParseError::OutOfRange { ref key, .. }) if key.as_ref() == "epf"
    ));

    // Enum membership & wrong type
    let d_enum = ParamDescriptor::enumeration("mode", &["a", "b"], "mode");
    assert_eq!(d_enum.validate(&ParamValue::from("a")), Ok(()));
    assert_eq!(
        d_enum.validate(&ParamValue::from("c")),
        Err(ParamParseError::InvalidEnumVariant {
            key: "mode".into(),
            value: "c".into(),
            allowed: &["a", "b"],
        })
    );
    assert_eq!(
        d_enum.validate(&ParamValue::Bool(true)),
        Err(ParamParseError::WrongType {
            key: "mode".into(),
            expected: "str",
            actual: "bool",
        })
    );
}

#[test]
fn param_map_crud_from_iter_and_schema_validation() {
    let mut map: ParamMap = [
        ("epf", ParamValue::from(3i32)),
        ("butteraugli_distance", ParamValue::from(2i32)), // int widened to float
        ("modular", ParamValue::from(true)),
        ("photon_noise", ParamValue::from("iso400")),
    ]
    .into_iter()
    .collect();

    assert_eq!(map.len(), 4);
    assert!(!map.is_empty());
    assert!(map.contains_key("epf"));
    assert_eq!(map.get_i64("epf"), Some(3));
    assert_eq!(map.validate_against_schema(&JXL_SCHEMA), Ok(()));

    assert_eq!(map.remove("modular"), Some(ParamValue::Bool(true)));
    assert_eq!(map.len(), 3);

    // Typo rejected with known keys listed
    let bad = map.with("epff", 2);
    let err = bad.validate_against_schema(&JXL_SCHEMA).unwrap_err();
    assert_eq!(
        err,
        ParamParseError::UnknownKey {
            key: "epff".into(),
            known_keys: vec!["epf", "butteraugli_distance", "modular", "photon_noise"],
        }
    );
}

// ===========================================================================
// Tests: EncodeParams::split_param_map & DecodeParams::from_param_map
// ===========================================================================

#[test]
fn split_param_map_standard_keys_and_conflicts() {
    let map = ParamMap::new()
        .with("quality", 88)
        .with("effort", 0.75)
        .with("decode_complexity", "fast")
        .with("alpha_quality", 95)
        .with("prefer_streaming", true)
        .with("conflict_policy", "prefer_standard");

    let split = EncodeParams::split_param_map(&map, Some(ImageFormat::Jpeg)).unwrap();
    assert_eq!(
        split.standard().fidelity(),
        Some(Fidelity::codec_quality(88.0))
    );
    assert_eq!(split.standard().effort(), Some(Effort::Fixed(0.75)));
    assert_eq!(
        split.standard().decode_complexity(),
        Some(DecodeComplexity::Fast)
    );
    assert_eq!(split.standard().alpha_quality(), Some(95.0));
    assert_eq!(split.standard().prefer_streaming(), Some(true));
    assert_eq!(
        split.standard().conflict_policy(),
        ConflictPolicy::PreferStandard
    );
    assert!(split.custom().is_empty());
    assert!(split.ignored_foreign_namespaces().is_empty());

    // All fidelity targets
    for (key, expected) in [
        ("approx_zensim_a", Fidelity::zensim_a(85.0)),
        ("approx_zensim_b", Fidelity::zensim_b(82.5)),
        ("approx_ssim2", Fidelity::ssim2(80.0)),
        ("approx_butteraugli", Fidelity::butteraugli(1.25)),
        ("codec_quality", Fidelity::codec_quality(77.0)),
    ] {
        let m = ParamMap::new().with(
            key,
            match expected {
                Fidelity::Lossy(zencodec::encode::LossyTarget::ApproxZensimA(v))
                | Fidelity::Lossy(zencodec::encode::LossyTarget::ApproxZensimB(v))
                | Fidelity::Lossy(zencodec::encode::LossyTarget::ApproxSsim2(v))
                | Fidelity::Lossy(zencodec::encode::LossyTarget::ApproxButteraugli(v))
                | Fidelity::Lossy(zencodec::encode::LossyTarget::CodecSpecificQuality(v)) => {
                    f64::from(v)
                }
                _ => unreachable!(),
            },
        );
        let s = EncodeParams::split_param_map(&m, None).unwrap();
        assert_eq!(s.standard().fidelity(), Some(expected));
    }

    // Lossless forms
    let s_l1 =
        EncodeParams::split_param_map(&ParamMap::new().with("lossless", true), None).unwrap();
    assert_eq!(s_l1.standard().fidelity(), Some(Fidelity::Lossless));

    let s_l2 =
        EncodeParams::split_param_map(&ParamMap::new().with("fidelity", "lossless"), None).unwrap();
    assert_eq!(s_l2.standard().fidelity(), Some(Fidelity::Lossless));

    // lossless=false leaves lossy template default intact (fidelity = None)
    let s_l_false =
        EncodeParams::split_param_map(&ParamMap::new().with("lossless", false), None).unwrap();
    assert_eq!(s_l_false.standard().fidelity(), None);

    // lossless=false coexists with same-scope lossy target, conflicts with fidelity="lossless"
    let s_l_coexist = EncodeParams::split_param_map(
        &ParamMap::new().with("lossless", false).with("quality", 80),
        None,
    )
    .unwrap();
    assert_eq!(
        s_l_coexist.standard().fidelity(),
        Some(Fidelity::codec_quality(80.0))
    );
    assert_eq!(
        EncodeParams::split_param_map(
            &ParamMap::new()
                .with("lossless", false)
                .with("fidelity", "lossless"),
            None
        ),
        Err(ParamParseError::ConflictingKeys {
            first: "fidelity",
            second: "lossless",
        })
    );

    // Mutually exclusive fidelity keys rejected with ConflictingKeys
    assert_eq!(
        EncodeParams::split_param_map(
            &ParamMap::new().with("lossless", true).with("quality", 90),
            None
        ),
        Err(ParamParseError::ConflictingKeys {
            first: "lossless",
            second: "quality",
        })
    );
    assert_eq!(
        EncodeParams::split_param_map(
            &ParamMap::new()
                .with("approx_zensim_a", 85.0)
                .with("approx_ssim2", 80.0),
            None
        ),
        Err(ParamParseError::ConflictingKeys {
            first: "approx_ssim2",
            second: "approx_zensim_a",
        })
    );

    // Negative effort & out-of-range alpha_quality rejected
    assert!(matches!(
        EncodeParams::split_param_map(&ParamMap::new().with("effort", -0.1), None),
        Err(ParamParseError::OutOfRange { ref key, .. }) if key.as_ref() == "effort"
    ));
    assert!(matches!(
        EncodeParams::split_param_map(&ParamMap::new().with("alpha_quality", 101.0), None),
        Err(ParamParseError::OutOfRange { ref key, .. }) if key.as_ref() == "alpha_quality"
    ));
    assert!(matches!(
        EncodeParams::split_param_map(&ParamMap::new().with("decode_complexity", "turbo"), None),
        Err(ParamParseError::InvalidEnumVariant {
            ref key,
            ref value,
            ..
        }) if key.as_ref() == "decode_complexity" && value.as_ref() == "turbo"
    ));
}

#[test]
fn split_param_map_namespaces_foreign_policy_and_collisions() {
    // Alphabetical order check: "avif.speed" sorts BEFORE "conflict_policy"!
    let multi_strict = ParamMap::new()
        .with("avif.speed", 4)
        .with("jxl.epf", 2)
        .with("webp.sns", 60);

    // Under Strict (default): foreign namespace rejected immediately
    let err = EncodeParams::split_param_map(&multi_strict, Some(ImageFormat::Jxl)).unwrap_err();
    assert_eq!(
        err,
        ParamParseError::ForeignNamespace {
            prefix: "avif".into(),
            target_format: ImageFormat::Jxl,
        }
    );

    // Under PreferCustom: foreign namespace still rejected
    let multi_prefer_custom = multi_strict
        .clone()
        .with("conflict_policy", "prefer_custom");
    let err =
        EncodeParams::split_param_map(&multi_prefer_custom, Some(ImageFormat::Jxl)).unwrap_err();
    assert_eq!(
        err,
        ParamParseError::ForeignNamespace {
            prefix: "avif".into(),
            target_format: ImageFormat::Jxl,
        }
    );

    // Under SnapToSupported / PreferStandard: foreign namespaces skipped & recorded
    for policy_name in ["snap_to_supported", "prefer_standard"] {
        let m = multi_strict.clone().with("conflict_policy", policy_name);
        let split = EncodeParams::split_param_map(&m, Some(ImageFormat::Jxl)).unwrap();
        assert_eq!(split.custom().len(), 1);
        assert_eq!(split.custom().get_i64("epf"), Some(2));
        assert_eq!(
            split.ignored_foreign_namespaces(),
            &[Box::<str>::from("avif.speed"), Box::<str>::from("webp.sns")]
        );
    }

    // Alias matching (jpg -> Jpeg) & duplicate collision detection
    let jpg_alias = ParamMap::new().with("jpg.progressive", true);
    let split = EncodeParams::split_param_map(&jpg_alias, Some(ImageFormat::Jpeg)).unwrap();
    assert_eq!(split.custom().get_bool("progressive"), Some(true));

    // Collision: both unprefixed and prefixed
    let dup1 = ParamMap::new().with("epf", 1).with("jxl.epf", 2);
    assert!(matches!(
        EncodeParams::split_param_map(&dup1, Some(ImageFormat::Jxl)),
        Err(ParamParseError::InvalidValue { .. })
    ));
    // Collision in reverse alphabetical order ("jxl.zzz" before "zzz")
    let dup2 = ParamMap::new().with("jxl.zzz", 2).with("zzz", 1);
    assert!(matches!(
        EncodeParams::split_param_map(&dup2, Some(ImageFormat::Jxl)),
        Err(ParamParseError::InvalidValue { .. })
    ));
    // Collision between aliases ("jpeg.progressive" and "jpg.progressive")
    let dup3 = ParamMap::new()
        .with("jpeg.progressive", true)
        .with("jpg.progressive", false);
    assert!(matches!(
        EncodeParams::split_param_map(&dup3, Some(ImageFormat::Jpeg)),
        Err(ParamParseError::InvalidValue { .. })
    ));
    // Empty subkey rejected
    let empty_sub = ParamMap::new().with("jxl.", 1);
    assert!(matches!(
        EncodeParams::split_param_map(&empty_sub, Some(ImageFormat::Jxl)),
        Err(ParamParseError::InvalidValue { .. })
    ));

    // Custom ImageFormat namespace stripping
    static ACME_FMT: zencodec::advanced::ImageFormatDefinition =
        zencodec::advanced::ImageFormatDefinition::new(
            "acme",
            None,
            "ACME",
            "acm",
            &["acm", "acme"],
            "image/x-acme",
            &["image/x-acme"],
            true,
            false,
            true,
            true,
            4,
            |_| false,
        );
    let custom_fmt = ImageFormat::Custom(&ACME_FMT);
    let acme_map = ParamMap::new()
        .with("acm.level", 7)
        .with("webp.sns", 50)
        .with("conflict_policy", "snap_to_supported");
    let split = EncodeParams::split_param_map(&acme_map, Some(custom_fmt)).unwrap();
    assert_eq!(split.custom().get_i64("level"), Some(7));
    assert_eq!(
        split.ignored_foreign_namespaces(),
        &[Box::<str>::from("webp.sns")]
    );
}

#[test]
fn decode_params_from_param_map_standard_and_custom_keys() {
    let map = ParamMap::new()
        .with("prefer_streaming", true)
        .with("orientation", "apply")
        .with("start_frame_index", 3)
        .with("gain_map_render", "reconstruct_hdr")
        .with("gain_map_target_headroom", 4)
        .with("custom_flag", "kept");

    let (params, custom) = DecodeParams::from_param_map(&map).unwrap();
    assert_eq!(params.prefer_streaming(), Some(true));
    assert_eq!(params.orientation(), Some(OrientationHint::Correct));
    assert_eq!(params.start_frame_index(), Some(3));
    assert_eq!(
        params.gain_map_render(),
        Some(GainMapRender::ReconstructHdr {
            target_headroom: Some(4.0),
        })
    );
    assert_eq!(custom.len(), 1);
    assert_eq!(custom.get_str("custom_flag"), Some("kept"));

    // Orientation variants
    let (p_pres, _) =
        DecodeParams::from_param_map(&ParamMap::new().with("orientation", "preserve")).unwrap();
    assert_eq!(p_pres.orientation(), Some(OrientationHint::Preserve));

    let (p_corr, _) =
        DecodeParams::from_param_map(&ParamMap::new().with("orientation", "correct")).unwrap();
    assert_eq!(p_corr.orientation(), Some(OrientationHint::Correct));

    let (p_ign, _) =
        DecodeParams::from_param_map(&ParamMap::new().with("orientation", "ignore")).unwrap();
    assert_eq!(
        p_ign.orientation(),
        Some(OrientationHint::ExactTransform(Orientation::Identity))
    );

    // GainMapRender variants
    let (p_base, _) =
        DecodeParams::from_param_map(&ParamMap::new().with("gain_map_render", "base_only"))
            .unwrap();
    assert_eq!(p_base.gain_map_render(), Some(GainMapRender::BaseOnly));

    let (p_comp, _) =
        DecodeParams::from_param_map(&ParamMap::new().with("gain_map_render", "components"))
            .unwrap();
    assert_eq!(p_comp.gain_map_render(), Some(GainMapRender::Components));

    // Error cases
    assert!(matches!(
        DecodeParams::from_param_map(&ParamMap::new().with("start_frame_index", -1)),
        Err(ParamParseError::OutOfRange { ref key, .. }) if key.as_ref() == "start_frame_index"
    ));
    assert!(matches!(
        DecodeParams::from_param_map(&ParamMap::new().with("orientation", "flip_diagonal")),
        Err(ParamParseError::InvalidEnumVariant { ref key, .. }) if key.as_ref() == "orientation"
    ));
    assert_eq!(
        DecodeParams::from_param_map(
            &ParamMap::new()
                .with("gain_map_render", "base_only")
                .with("gain_map_target_headroom", 2.0)
        ),
        Err(ParamParseError::ConflictingKeys {
            first: "gain_map_render",
            second: "gain_map_target_headroom",
        })
    );
}

// ===========================================================================
// Tests: End-to-end CodecSet, EncoderConfig, and DynEncoderConfig integration
// ===========================================================================

#[test]
fn end_to_end_jxl_and_webp_schema_typos_multicodec_and_encode() {
    let set = CodecSet::new()
        .with_encoder(MockJxlEncoderConfig::default())
        .with_encoder(MockWebpEncoderConfig::default());

    // Schema introspection via CodecSet
    let jxl_schema = set.encoder_param_schema(ImageFormat::Jxl).unwrap();
    assert_eq!(jxl_schema.len(), 4);
    assert_eq!(jxl_schema[0].key(), "epf");
    assert_eq!(jxl_schema[0].default_value(), Some(ParamScalar::Int(2)));

    let webp_schema = set.encoder_param_schema(ImageFormat::WebP).unwrap();
    assert_eq!(webp_schema.len(), 3);
    assert_eq!(webp_schema[0].key(), "sns");

    assert!(set.encoder_param_schema(ImageFormat::Avif).is_none());

    let img = ImageCharacteristics::new(64, 64, FMT_RGB8);
    let pixels = PixelBuf::new(4, 4, FMT_RGB8).unwrap();

    // Typo rejection: unprefixed "epff"
    let typo_bare = ParamMap::new().with("epff", 2);
    let err = set
        .resolve_operating_point_with_map(ImageFormat::Jxl, &typo_bare, &img)
        .unwrap_err();
    assert_eq!(
        find_cause::<ParamParseError>(err.as_ref()),
        Some(&ParamParseError::UnknownKey {
            key: "epff".into(),
            known_keys: vec!["epf", "butteraugli_distance", "modular", "photon_noise"],
        })
    );

    // Typo rejection: namespaced "jxl.epff"
    let typo_ns = ParamMap::new().with("jxl.epff", 2);
    let err = set
        .encode_with_map(ImageFormat::Jxl, pixels.as_view(), &typo_ns)
        .unwrap_err();
    assert_eq!(
        find_cause::<ParamParseError>(err.as_ref()),
        Some(&ParamParseError::UnknownKey {
            key: "epff".into(),
            known_keys: vec!["epf", "butteraugli_distance", "modular", "photon_noise"],
        })
    );

    // Shared multi-codec map: fails under Strict, succeeds for BOTH JXL & WebP under SnapToSupported
    let shared_strict = ParamMap::new()
        .with("quality", 90)
        .with("jxl.epf", 3)
        .with("jxl.butteraugli_distance", 1) // int -> float widening
        .with("jxl.modular", true)
        .with("jxl.photon_noise", "iso1600")
        .with("webp.sns", 80)
        .with("webp.preset", "photo");

    let err_jxl = set
        .resolve_operating_point_with_map(ImageFormat::Jxl, &shared_strict, &img)
        .unwrap_err();
    assert_eq!(
        find_cause::<ParamParseError>(err_jxl.as_ref()),
        Some(&ParamParseError::ForeignNamespace {
            prefix: "webp".into(),
            target_format: ImageFormat::Jxl,
        })
    );

    let err_webp = set
        .encode_with_map(ImageFormat::WebP, pixels.as_view(), &shared_strict)
        .unwrap_err();
    assert_eq!(
        find_cause::<ParamParseError>(err_webp.as_ref()),
        Some(&ParamParseError::ForeignNamespace {
            prefix: "jxl".into(),
            target_format: ImageFormat::WebP,
        })
    );

    // Flip to SnapToSupported: same map drives both JXL and WebP!
    let shared_snap = shared_strict.with("conflict_policy", "snap_to_supported");

    let jxl_op = set
        .resolve_operating_point_with_map(ImageFormat::Jxl, &shared_snap, &img)
        .unwrap();
    assert_eq!(
        jxl_op.effective_fidelity(),
        Some(Fidelity::codec_quality(90.0))
    );
    let resolved_jxl = jxl_op.resolved_custom_as::<JxlCustomParams>().unwrap();
    assert_eq!(resolved_jxl.epf, 3);
    assert_eq!(resolved_jxl.butteraugli_distance, 1.0);
    assert!(resolved_jxl.modular);
    assert_eq!(resolved_jxl.photon_noise.as_ref(), "iso1600");
    assert!(!jxl_op.is_exact());
    assert!(jxl_op.adjustments().iter().any(|a| matches!(
        a,
        ResolutionAdjustment::IgnoredUnsupported {
            axis: ResolutionAxis::Custom,
            ..
        }
    )));

    let jxl_out = set
        .encode_with_map(ImageFormat::Jxl, pixels.as_view(), &shared_snap)
        .unwrap();
    assert_eq!(
        core::str::from_utf8(jxl_out.data()).unwrap(),
        "jxl:epf=3;dist=1.00;mod=true;noise=iso1600"
    );

    let webp_op = set
        .resolve_operating_point_with_map(ImageFormat::WebP, &shared_snap, &img)
        .unwrap();
    let resolved_webp = webp_op.resolved_custom_as::<WebpCustomParams>().unwrap();
    assert_eq!(resolved_webp.sns, 80);
    assert_eq!(resolved_webp.preset.as_ref(), "photo");
    assert!(!webp_op.is_exact());

    let webp_out = set
        .encode_with_map(ImageFormat::WebP, pixels.as_view(), &shared_snap)
        .unwrap();
    assert_eq!(
        core::str::from_utf8(webp_out.data()).unwrap(),
        "webp:sns=80;preset=photo"
    );

    // Unregistered format returns CodecSetError::NoEncoder
    let no_enc = set
        .encode_with_map(ImageFormat::Avif, pixels.as_view(), &ParamMap::new())
        .unwrap_err();
    assert!(matches!(
        no_enc.downcast_ref::<CodecSetError>(),
        Some(CodecSetError::NoEncoder(ImageFormat::Avif))
    ));
}

#[test]
fn concrete_and_dyn_encoder_config_with_param_map_and_manual_dyn() {
    let jxl = MockJxlEncoderConfig::default();
    let map = ParamMap::new()
        .with("quality", 80)
        .with("epf", 1)
        .with("butteraugli_distance", 2.5);

    // Concrete EncoderConfig::try_with_param_map
    let configured = jxl.clone().try_with_param_map(&map).unwrap();
    assert_eq!(configured.fidelity, Fidelity::codec_quality(80.0));
    assert_eq!(configured.custom.epf, 1);
    assert_eq!(configured.custom.butteraugli_distance, 2.5);

    // Erased DynEncoderConfig::dyn_with_param_map
    let dyn_ref: &dyn DynEncoderConfig = &jxl;
    assert_eq!(dyn_ref.dyn_custom_param_schema().len(), 4);
    let dyn_configured = dyn_ref.dyn_with_param_map(&map).unwrap();
    let downcast = dyn_configured
        .as_any()
        .downcast_ref::<MockJxlEncoderConfig>()
        .unwrap();
    assert_eq!(downcast.custom.epf, 1);
    assert_eq!(downcast.custom.butteraugli_distance, 2.5);

    // Manual DynEncoderConfig default impls work without overriding new methods
    let manual = ManualDynConfig;
    assert!(manual.dyn_custom_param_schema().is_empty());
    assert!(
        manual
            .dyn_parse_custom_params(&ParamMap::new())
            .unwrap()
            .is_none()
    );
    let err = manual
        .dyn_parse_custom_params(&ParamMap::new().with("anything", 1))
        .unwrap_err();
    assert_eq!(
        err,
        ParamParseError::UnknownKey {
            key: "anything".into(),
            known_keys: vec![],
        }
    );
}

// ===========================================================================
// Mock PNG / JPEG / WebP (extended) codecs & JPEG decoder for RIAPI tests
// ===========================================================================

static PNG_SCHEMA: [ParamDescriptor; 2] = [
    ParamDescriptor::int("quality", 0, 100, "Lossy palette quantization quality")
        .with_default_int(80),
    ParamDescriptor::int(
        "min_quality",
        0,
        100,
        "Minimum palette quantization quality",
    )
    .with_default_int(0),
];

#[derive(Clone, Debug, PartialEq)]
struct PngCustomParams {
    quality: Option<i64>,
    min_quality: Option<i64>,
}

impl CustomCodecParams for PngCustomParams {
    fn format(&self) -> ImageFormat {
        ImageFormat::Png
    }

    fn type_name(&self) -> &'static str {
        "test::PngCustomParams"
    }

    fn dyn_eq(&self, other: &dyn CustomCodecParams) -> bool {
        custom_params_eq(self, other)
    }
}

#[derive(Clone, Debug, Default)]
struct MockPngEncoderConfig {
    fidelity: Option<Fidelity>,
    generic_effort: Option<i32>,
    custom: Option<PngCustomParams>,
}

struct MockPngJob;
struct MockPngEnc;

impl Encoder for MockPngEnc {
    type Error = UnsupportedOperation;
    fn reject(op: UnsupportedOperation) -> Self::Error {
        op
    }
    fn encode(self, _pixels: PixelView<'_>) -> Result<EncodeOutput, Self::Error> {
        Ok(EncodeOutput::new(Vec::new(), ImageFormat::Png))
    }
}

impl EncodeJob for MockPngJob {
    type Error = UnsupportedOperation;
    type Enc = MockPngEnc;
    type RowEnc = Unsupported<UnsupportedOperation>;
    type AnimationFrameEnc = Unsupported<UnsupportedOperation>;
    fn with_pulse(self, _: SharedPulse) -> Self {
        self
    }
    fn with_limits(self, _: ResourceLimits) -> Self {
        self
    }
    fn with_unfiltered_metadata(self, _: Metadata) -> Self {
        self
    }
    fn encoder(self) -> Result<Self::Enc, Self::Error> {
        Ok(MockPngEnc)
    }
    fn row_encoder(self, _: &EncodeDeclaration) -> Result<Self::RowEnc, Self::Error> {
        Err(UnsupportedOperation::RowLevelEncode)
    }
    fn animation_frame_encoder(self) -> Result<Self::AnimationFrameEnc, Self::Error> {
        Err(UnsupportedOperation::AnimationEncode)
    }
}

impl EncoderConfig for MockPngEncoderConfig {
    type Error = UnsupportedOperation;
    type Job = MockPngJob;

    fn format() -> ImageFormat {
        ImageFormat::Png
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        &RGB8_FORMATS
    }

    fn with_fidelity(mut self, fidelity: Fidelity) -> Self {
        self.fidelity = Some(fidelity);
        self
    }

    fn resolved_target_fidelity(&self) -> Option<Fidelity> {
        self.fidelity
    }

    fn with_generic_effort(mut self, effort: i32) -> Self {
        self.generic_effort = Some(effort);
        self
    }

    fn generic_effort(&self) -> Option<i32> {
        self.generic_effort
    }

    fn custom_param_schema(&self) -> &'static [ParamDescriptor] {
        &PNG_SCHEMA
    }

    fn parse_custom_params(
        &self,
        map: &ParamMap,
    ) -> Result<Option<Arc<dyn CustomCodecParams>>, ParamParseError> {
        map.validate_against_schema(self.custom_param_schema())?;
        if map.is_empty() {
            return Ok(None);
        }
        Ok(Some(Arc::new(PngCustomParams {
            quality: map.get_i64("quality"),
            min_quality: map.get_i64("min_quality"),
        })))
    }

    fn try_with_params(mut self, params: &EncodeParams) -> Result<Self, EncodeParamsError> {
        let policy = params.conflict_policy();
        let (custom, _) = policy.extract_custom::<PngCustomParams>(params)?;
        if let Some(c) = custom {
            self.custom = Some(c.clone());
        }
        if let Some(fidelity) = params.fidelity() {
            self = self.try_with_fidelity(fidelity)?;
        }
        if let Some(ge) = params.generic_effort() {
            self = self.with_generic_effort(ge);
        }
        Ok(self)
    }

    fn job(self) -> Self::Job {
        MockPngJob
    }
}

static JPEG_ENC_SCHEMA: [ParamDescriptor; 1] =
    [
        ParamDescriptor::bool("progressive", "Enable progressive JPEG scans")
            .with_default_bool(true),
    ];

#[derive(Clone, Debug, PartialEq)]
struct JpegCustomParams {
    progressive: bool,
}

impl CustomCodecParams for JpegCustomParams {
    fn format(&self) -> ImageFormat {
        ImageFormat::Jpeg
    }

    fn type_name(&self) -> &'static str {
        "test::JpegCustomParams"
    }

    fn dyn_eq(&self, other: &dyn CustomCodecParams) -> bool {
        custom_params_eq(self, other)
    }
}

#[derive(Clone, Debug)]
struct MockJpegEncoderConfig {
    fidelity: Fidelity,
    generic_effort: Option<i32>,
    effort: Option<Effort>,
    alpha_quality: Option<f32>,
    progressive: bool,
}

impl Default for MockJpegEncoderConfig {
    fn default() -> Self {
        Self {
            fidelity: Fidelity::codec_quality(85.0),
            generic_effort: None,
            effort: None,
            alpha_quality: None,
            progressive: false,
        }
    }
}

impl EncoderConfig for MockJpegEncoderConfig {
    type Error = UnsupportedOperation;
    type Job = MockPngJob;

    fn format() -> ImageFormat {
        ImageFormat::Jpeg
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        &RGB8_FORMATS
    }

    fn with_fidelity(mut self, fidelity: Fidelity) -> Self {
        self.fidelity = fidelity;
        self
    }

    fn resolved_target_fidelity(&self) -> Option<Fidelity> {
        Some(self.fidelity)
    }

    fn with_generic_effort(mut self, effort: i32) -> Self {
        self.generic_effort = Some(effort);
        self
    }

    fn generic_effort(&self) -> Option<i32> {
        self.generic_effort
    }

    fn try_with_effort(mut self, effort: Effort) -> Result<Self, zencodec::encode::EffortError> {
        effort.validate()?;
        self.effort = Some(effort);
        Ok(self)
    }

    fn effort(&self) -> Option<Effort> {
        self.effort
    }

    fn with_alpha_quality(mut self, quality: f32) -> Self {
        self.alpha_quality = Some(quality);
        self
    }

    fn alpha_quality(&self) -> Option<f32> {
        self.alpha_quality
    }

    fn custom_param_schema(&self) -> &'static [ParamDescriptor] {
        &JPEG_ENC_SCHEMA
    }

    fn parse_custom_params(
        &self,
        map: &ParamMap,
    ) -> Result<Option<Arc<dyn CustomCodecParams>>, ParamParseError> {
        map.validate_against_schema(self.custom_param_schema())?;
        if let Some(p) = map.get_bool("progressive") {
            return Ok(Some(Arc::new(JpegCustomParams { progressive: p })));
        }
        Ok(None)
    }

    fn try_with_params(mut self, params: &EncodeParams) -> Result<Self, EncodeParamsError> {
        let policy = params.conflict_policy();
        let (custom, _) = policy.extract_custom::<JpegCustomParams>(params)?;
        if let Some(c) = custom {
            self.progressive = c.progressive;
        }
        if let Some(fidelity) = params.fidelity() {
            self = self.try_with_fidelity(fidelity)?;
        }
        if let Some(ge) = params.generic_effort() {
            self = self.with_generic_effort(ge);
        }
        if let Some(e) = params.effort() {
            self = self.try_with_effort(e)?;
        }
        if let Some(aq) = params.alpha_quality() {
            self = self.with_alpha_quality(aq);
        }
        Ok(self)
    }

    fn job(self) -> Self::Job {
        MockPngJob
    }
}

static JPEG_DEC_SCHEMA: [ParamDescriptor; 1] = [ParamDescriptor::enumeration(
    "strictness",
    &["strict", "balanced", "permissive"],
    "JPEG bitstream strictness",
)
.with_default_str("balanced")];

static JPEG_FORMATS: [ImageFormat; 1] = [ImageFormat::Jpeg];

#[derive(Clone, Debug)]
struct MockJpegDecoderConfig {
    prefer_streaming: Option<bool>,
    strictness: String,
}

impl Default for MockJpegDecoderConfig {
    fn default() -> Self {
        Self {
            prefer_streaming: None,
            strictness: String::from("strict"),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct MockJpegDecJobState {
    prefer_streaming: Option<bool>,
    strictness: String,
    orientation: Option<OrientationHint>,
}

struct MockJpegDecJob(MockJpegDecJobState);
struct MockJpegDec;

impl Decode for MockJpegDec {
    type Error = UnsupportedOperation;
    fn decode(self) -> Result<DecodeOutput, Self::Error> {
        Err(UnsupportedOperation::DecodePolicy)
    }
}

impl<'a> DecodeJob<'a> for MockJpegDecJob {
    type Error = UnsupportedOperation;
    type Dec = MockJpegDec;
    type StreamDec = Unsupported<UnsupportedOperation>;
    type AnimationFrameDec = Unsupported<UnsupportedOperation>;

    fn with_pulse(self, _: SharedPulse) -> Self {
        self
    }
    fn with_limits(self, _: ResourceLimits) -> Self {
        self
    }
    fn with_orientation(mut self, hint: OrientationHint) -> Self {
        self.0.orientation = Some(hint);
        self
    }
    fn extensions(&self) -> Option<&dyn Any> {
        Some(&self.0)
    }
    fn probe(&self, _: &[u8]) -> Result<zencodec::ImageInfo, Self::Error> {
        Err(UnsupportedOperation::DecodePolicy)
    }
    fn output_info(&self, _: &[u8]) -> Result<zencodec::decode::OutputInfo, Self::Error> {
        Err(UnsupportedOperation::DecodePolicy)
    }
    fn decoder(self, _: Cow<'a, [u8]>, _: &[PixelFormat]) -> Result<Self::Dec, Self::Error> {
        Ok(MockJpegDec)
    }
    fn wrap_sink_error(_: zencodec::decode::SinkError) -> Self::Error {
        UnsupportedOperation::DecodePolicy
    }
    fn streaming_decoder(
        self,
        _: Cow<'a, [u8]>,
        _: &[PixelFormat],
    ) -> Result<Self::StreamDec, Self::Error> {
        Err(UnsupportedOperation::RowLevelDecode)
    }
    fn animation_frame_decoder(
        self,
        _: Cow<'a, [u8]>,
        _: &[PixelFormat],
    ) -> Result<Self::AnimationFrameDec, Self::Error> {
        Err(UnsupportedOperation::AnimationDecode)
    }
}

impl DecoderConfig for MockJpegDecoderConfig {
    type Error = UnsupportedOperation;
    type Job<'a> = MockJpegDecJob;

    fn formats() -> &'static [ImageFormat] {
        &JPEG_FORMATS
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        &RGB8_FORMATS
    }

    fn capabilities() -> &'static DecodeCapabilities {
        &DecodeCapabilities::EMPTY
    }

    fn with_prefer_streaming(mut self, prefer: bool) -> Self {
        self.prefer_streaming = Some(prefer);
        self
    }

    fn prefers_streaming(&self) -> Option<bool> {
        self.prefer_streaming
    }

    fn custom_param_schema(&self) -> &'static [ParamDescriptor] {
        &JPEG_DEC_SCHEMA
    }

    fn try_apply_custom_params(mut self, map: &ParamMap) -> Result<Self, ParamParseError> {
        map.validate_against_schema(self.custom_param_schema())?;
        if let Some(s) = map.get_str("strictness") {
            self.strictness = String::from(s);
        }
        Ok(self)
    }

    fn job<'a>(self) -> Self::Job<'a> {
        MockJpegDecJob(MockJpegDecJobState {
            prefer_streaming: self.prefer_streaming,
            strictness: self.strictness,
            orientation: None,
        })
    }
}

// ===========================================================================
// Tests: Canonical schema-aware splitting, NamespacePolicy, decode symmetry
// ===========================================================================

#[test]
fn format_scoped_standard_overrides_and_lossless_bool() {
    // webp.lossless=true
    let webp = MockWebpEncoderConfig::default()
        .try_with_str_params_policy([("webp.lossless", "true")], NamespacePolicy::IgnoreForeign)
        .unwrap();
    assert_eq!(webp.fidelity, Fidelity::Lossless);

    // {"quality": 85.0, "webp.lossless": true} -> Lossless on WebP, q85 on JPEG
    let pairs = [("quality", "85"), ("webp.lossless", "true")];
    let webp = MockWebpEncoderConfig::default()
        .try_with_str_params_policy(pairs, NamespacePolicy::IgnoreForeign)
        .unwrap();
    assert_eq!(webp.fidelity, Fidelity::Lossless);
    let jpeg = MockJpegEncoderConfig::default()
        .try_with_str_params_policy(pairs, NamespacePolicy::IgnoreForeign)
        .unwrap();
    assert_eq!(jpeg.fidelity, Fidelity::codec_quality(85.0));

    // {"quality": 85.0, "webp.quality": 78.0} -> format-scoped quality overrides global without ConflictingKeys
    let webp = MockWebpEncoderConfig::default()
        .try_with_str_params_policy(
            [("quality", "85"), ("webp.quality", "78")],
            NamespacePolicy::IgnoreForeign,
        )
        .unwrap();
    assert_eq!(webp.fidelity, Fidelity::codec_quality(78.0));

    // {"lossless": true, "webp.lossless": false} -> clears inherited global lossless, keeps WebP lossy default
    let webp_default = MockWebpEncoderConfig::default();
    let webp = webp_default
        .clone()
        .try_with_str_params_policy(
            [("lossless", "true"), ("webp.lossless", "false")],
            NamespacePolicy::IgnoreForeign,
        )
        .unwrap();
    assert_eq!(webp.fidelity, webp_default.fidelity);

    // {"quality": 85.0, "webp.lossless": false} -> preserves global lossy target
    let webp = MockWebpEncoderConfig::default()
        .try_with_str_params_policy(
            [("quality", "85"), ("webp.lossless", "false")],
            NamespacePolicy::IgnoreForeign,
        )
        .unwrap();
    assert_eq!(webp.fidelity, Fidelity::codec_quality(85.0));

    // {"webp.lossless": false, "webp.quality": 80.0} -> coexists cleanly
    let webp = MockWebpEncoderConfig::default()
        .try_with_str_params_policy(
            [("webp.lossless", "false"), ("webp.quality", "80")],
            NamespacePolicy::IgnoreForeign,
        )
        .unwrap();
    assert_eq!(webp.fidelity, Fidelity::codec_quality(80.0));

    // Same-scope conflict: webp.lossless=true + webp.quality=78 -> ConflictingKeys
    let err = MockWebpEncoderConfig::default()
        .try_with_str_params_policy(
            [("webp.lossless", "true"), ("webp.quality", "78")],
            NamespacePolicy::IgnoreForeign,
        )
        .unwrap_err();
    assert!(matches!(
        err,
        EncodeParamsError::ParamMap(ParamParseError::ConflictingKeys {
            first: "lossless",
            second: "quality",
        })
    ));

    // Non-bool value on lossless is rejected with WrongType (no magic strings in zencodec)
    assert_eq!(
        EncodeParams::split_param_map(&ParamMap::new().with("lossless", "keep"), None),
        Err(ParamParseError::WrongType {
            key: "lossless".into(),
            expected: "bool",
            actual: "str",
        })
    );

    // Canonical effort separation: `<fmt>.effort` is strictly Effort::Fixed(f32),
    // `<fmt>.generic_effort` is strictly i32, and format-scoped effort overrides global effort
    // without triggering Strict dual-effort conflict.
    let split_ge = EncodeParams::split_param_map_for_schema(
        &ParamMap::new()
            .with("effort", 0.5)
            .with("webp.generic_effort", 6),
        Some(ImageFormat::WebP),
        &WEBP_SCHEMA,
        NamespacePolicy::RejectForeign,
    )
    .unwrap();
    assert_eq!(split_ge.standard().generic_effort(), Some(6));
    assert_eq!(split_ge.standard().effort(), None);

    let split_eff = EncodeParams::split_param_map_for_schema(
        &ParamMap::new()
            .with("generic_effort", 4)
            .with("webp.effort", 0.75),
        Some(ImageFormat::WebP),
        &WEBP_SCHEMA,
        NamespacePolicy::RejectForeign,
    )
    .unwrap();
    assert_eq!(split_eff.standard().effort(), Some(Effort::Fixed(0.75)));
    assert_eq!(split_eff.standard().generic_effort(), None);

    // Format-scoped `<fmt>.effort` with Int widens to Effort::Fixed(f32), NOT generic_effort!
    let split_int_eff = EncodeParams::split_param_map_for_schema(
        &ParamMap::new().with("webp.effort", 1),
        Some(ImageFormat::WebP),
        &WEBP_SCHEMA,
        NamespacePolicy::RejectForeign,
    )
    .unwrap();
    assert_eq!(split_int_eff.standard().effort(), Some(Effort::Fixed(1.0)));
    assert_eq!(split_int_eff.standard().generic_effort(), None);
}

#[test]
fn namespace_policy_orthogonal_to_conflict_policy() {
    let map = ParamMap::new().with("jpeg.quality", 50);

    // RejectForeign rejects jpeg.* when encoding PNG
    let err = MockPngEncoderConfig::default()
        .try_with_param_map_policy(&map, NamespacePolicy::RejectForeign)
        .unwrap_err();
    match err {
        EncodeParamsError::ParamMap(e) => assert_eq!(
            e,
            ParamParseError::ForeignNamespace {
                prefix: "jpeg".into(),
                target_format: ImageFormat::Png,
            }
        ),
        other => panic!("expected ParamMap(ForeignNamespace), got {other:?}"),
    }

    // IgnoreForeign skips jpeg.* cleanly and records it in ignored_foreign_namespaces
    let split = EncodeParams::split_param_map_for_schema(
        &map,
        Some(ImageFormat::Png),
        &PNG_SCHEMA,
        NamespacePolicy::IgnoreForeign,
    )
    .unwrap();
    assert_eq!(
        split.ignored_foreign_namespaces(),
        &[Box::<str>::from("jpeg.quality")]
    );
    assert_eq!(split.standard().conflict_policy(), ConflictPolicy::Strict);
    let _png = MockPngEncoderConfig::default()
        .try_with_param_map_policy(&map, NamespacePolicy::IgnoreForeign)
        .unwrap();

    // png.bogus=1 STILL catches UnknownKey("bogus") under IgnoreForeign (Strict preserved!)
    let bogus_err = MockPngEncoderConfig::default()
        .try_with_str_params_policy(
            [("jpeg.quality", "50"), ("png.bogus", "1")],
            NamespacePolicy::IgnoreForeign,
        )
        .unwrap_err();
    match bogus_err {
        EncodeParamsError::ParamMap(e) => assert_eq!(
            e,
            ParamParseError::UnknownKey {
                key: "bogus".into(),
                known_keys: vec!["quality", "min_quality"],
            }
        ),
        other => panic!("expected ParamMap(UnknownKey), got {other:?}"),
    }

    // DynEncoderConfig::dyn_with_param_map_policy forwards IgnoreForeign cleanly
    let png = MockPngEncoderConfig::default();
    let dyn_png: &dyn DynEncoderConfig = &png;
    assert!(dyn_png.dyn_with_param_map(&map).is_err());
    let dyn_ok = dyn_png
        .dyn_with_param_map_policy(&map, NamespacePolicy::IgnoreForeign)
        .unwrap();
    assert_eq!(dyn_ok.format(), ImageFormat::Png);
}

#[test]
fn custom_schema_priority_over_format_scoped_standard() {
    // When PNG declares "quality" in custom_param_schema(), `png.quality` routes to custom!
    let png = MockPngEncoderConfig::default()
        .try_with_str_params_policy(
            [("png.quality", "80"), ("png.min_quality", "50")],
            NamespacePolicy::RejectForeign,
        )
        .unwrap();
    assert_eq!(png.fidelity, None);
    assert_eq!(
        png.custom,
        Some(PngCustomParams {
            quality: Some(80),
            min_quality: Some(50),
        })
    );

    let map = ParamMap::from_str_pairs_for_encode(
        [("png.quality", "80")],
        Some(ImageFormat::Png),
        &PNG_SCHEMA,
        NamespacePolicy::RejectForeign,
    )
    .unwrap();
    assert_eq!(map.get("png.quality"), Some(&ParamValue::Int(80)));
    let split = EncodeParams::split_param_map_for_schema(
        &map,
        Some(ImageFormat::Png),
        &PNG_SCHEMA,
        NamespacePolicy::RejectForeign,
    )
    .unwrap();
    assert_eq!(split.standard().fidelity(), None);
    assert_eq!(split.custom().get_i64("quality"), Some(80));
}

#[test]
fn decode_schema_param_map_and_codec_set_symmetry() {
    // Concrete DecoderConfig::try_with_str_params_policy
    let (dec, dp) = MockJpegDecoderConfig::default()
        .try_with_str_params_policy(
            [
                ("orientation", "preserve"),
                ("jpeg.orientation", "correct"),
                ("jpeg.strictness", "balanced"),
                ("jpeg.prefer_streaming", "true"),
                ("webp.foo", "ignored"),
            ],
            NamespacePolicy::IgnoreForeign,
        )
        .unwrap();
    assert_eq!(dec.strictness, "balanced");
    assert_eq!(dec.prefers_streaming(), Some(true));
    assert_eq!(dp.orientation(), Some(OrientationHint::Correct));
    assert_eq!(dp.prefer_streaming(), Some(true));

    // RejectForeign rejects foreign webp.*
    let err_foreign = MockJpegDecoderConfig::default()
        .try_with_str_params([("webp.something", "1")])
        .unwrap_err();
    assert_eq!(
        err_foreign,
        ParamParseError::ForeignNamespace {
            prefix: "webp".into(),
            target_format: ImageFormat::Jpeg,
        }
    );

    // Unknown JPEG key still fails closed under IgnoreForeign
    let err_unknown = MockJpegDecoderConfig::default()
        .try_with_str_params_policy(
            [("webp.foo", "1"), ("jpeg.bogus", "2")],
            NamespacePolicy::IgnoreForeign,
        )
        .unwrap_err();
    assert_eq!(
        err_unknown,
        ParamParseError::UnknownKey {
            key: "bogus".into(),
            known_keys: vec!["strictness"],
        }
    );

    // SplitDecodeMap accessors & into_parts
    let map = ParamMap::new()
        .with("prefer_streaming", false)
        .with("jpeg.prefer_streaming", true)
        .with("jpeg.orientation", "correct")
        .with("jpeg.strictness", "permissive")
        .with("png.ignore_me", 42);
    let split: SplitDecodeMap = DecodeParams::split_param_map_for_schema(
        &map,
        Some(ImageFormat::Jpeg),
        &JPEG_DEC_SCHEMA,
        NamespacePolicy::IgnoreForeign,
    )
    .unwrap();
    assert_eq!(split.standard().prefer_streaming(), Some(true));
    assert_eq!(
        split.standard().orientation(),
        Some(OrientationHint::Correct)
    );
    assert_eq!(split.custom().get_str("strictness"), Some("permissive"));
    assert_eq!(
        split.ignored_foreign_namespaces(),
        &[Box::<str>::from("png.ignore_me")]
    );
    let (std_d, cust_d, ign_d) = split.into_parts();
    assert_eq!(std_d.prefer_streaming(), Some(true));
    assert_eq!(cust_d.get_str("strictness"), Some("permissive"));
    assert_eq!(ign_d, vec![Box::<str>::from("png.ignore_me")]);

    // DynDecoderConfig::{dyn_custom_param_schema, dyn_job_with_param_map_policy}
    let dec_cfg = MockJpegDecoderConfig::default();
    let dyn_dec: &dyn DynDecoderConfig = &dec_cfg;
    assert_eq!(dyn_dec.dyn_custom_param_schema().len(), 1);
    assert_eq!(dyn_dec.dyn_custom_param_schema()[0].key(), "strictness");
    assert!(dyn_dec.dyn_job_with_param_map(&map).is_err());
    let job = dyn_dec
        .dyn_job_with_param_map_policy(&map, NamespacePolicy::IgnoreForeign)
        .unwrap();
    let state = job
        .extensions()
        .unwrap()
        .downcast_ref::<MockJpegDecJobState>()
        .unwrap();
    assert_eq!(
        state,
        &MockJpegDecJobState {
            prefer_streaming: Some(true),
            strictness: String::from("permissive"),
            orientation: Some(OrientationHint::Correct),
        }
    );

    // CodecSet::decoder_param_schema mirrors encoder_param_schema
    let set = CodecSet::new().with_decoder(MockJpegDecoderConfig::default());
    let dec_schema = set.decoder_param_schema(ImageFormat::Jpeg).unwrap();
    assert_eq!(dec_schema.len(), 1);
    assert_eq!(dec_schema[0].key(), "strictness");
    assert!(set.decoder_param_schema(ImageFormat::Png).is_none());
}

#[test]
fn canonical_str_parsing_rejects_slang_and_preserves_case() {
    // Strictly canonical "true" / "false" only (no boolean slang in zencodec)
    assert_eq!(
        ParamKind::Bool.parse_str("true"),
        Ok(ParamValue::Bool(true))
    );
    assert_eq!(
        ParamKind::Bool.parse_str(" false "),
        Ok(ParamValue::Bool(false))
    );
    for rejected in ["TRUE", "False", "1", "0", "yes", "no", "on", "off", "keep"] {
        assert!(
            ParamKind::Bool.parse_str(rejected).is_err(),
            "expected `{rejected}` to be rejected as non-canonical bool"
        );
    }

    // No implicit case-folding magic on keys (uppercase key stays unknown)
    let err = MockJpegEncoderConfig::default()
        .try_with_str_params([("JPEG.PROGRESSIVE", "true")])
        .unwrap_err();
    match err {
        EncodeParamsError::ParamMap(ParamParseError::UnknownKey { key, .. }) => {
            assert_eq!(key.as_ref(), "JPEG.PROGRESSIVE");
        }
        other => panic!("expected UnknownKey for non-canonical uppercase key, got {other:?}"),
    }

    // Int descriptor parse_str: valid, invalid syntax, out-of-range
    let d_int = ParamDescriptor::int("epf", 0, 3, "epf");
    assert_eq!(d_int.parse_str(" 2 "), Ok(ParamValue::Int(2)));
    assert!(matches!(
        d_int.parse_str("abc"),
        Err(ParamParseError::InvalidValue { ref key, .. }) if key.as_ref() == "epf"
    ));
    assert!(matches!(
        d_int.parse_str("9"),
        Err(ParamParseError::OutOfRange { ref key, .. }) if key.as_ref() == "epf"
    ));

    // Float descriptor parse_str: valid, NaN/Inf, out-of-range
    let d_float = ParamDescriptor::float("dist", 0.0, 15.0, "dist");
    assert_eq!(d_float.parse_str("1.25"), Ok(ParamValue::Float(1.25)));
    assert!(matches!(
        d_float.parse_str("NaN"),
        Err(ParamParseError::InvalidValue { ref key, .. }) if key.as_ref() == "dist"
    ));
    assert!(matches!(
        d_float.parse_str("inf"),
        Err(ParamParseError::InvalidValue { ref key, .. }) if key.as_ref() == "dist"
    ));
    assert!(matches!(
        d_float.parse_str("20.0"),
        Err(ParamParseError::OutOfRange { ref key, .. }) if key.as_ref() == "dist"
    ));

    // Enum & Str descriptors parse_str
    let d_enum = ParamDescriptor::enumeration("mode", &["fast", "best"], "mode");
    assert_eq!(d_enum.parse_str("fast"), Ok(ParamValue::from("fast")));
    assert_eq!(
        d_enum.parse_str("turbo"),
        Err(ParamParseError::InvalidEnumVariant {
            key: "mode".into(),
            value: "turbo".into(),
            allowed: &["fast", "best"],
        })
    );
    let d_str = ParamDescriptor::str("note", "note");
    assert_eq!(d_str.parse_str("hello"), Ok(ParamValue::from("hello")));
}

// ===========================================================================
// Proof test: External RIAPI -> zencodec translation is 100% deterministically
// computable from zencodec's canonical public schemas & capabilities alone.
// ===========================================================================

/// External RIAPI boolean parser (lives outside zencodec, e.g. zencodecs).
fn parse_riapi_bool(raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        other => Err(format!("invalid RIAPI bool `{other}`")),
    }
}

fn format_prefix(fmt: ImageFormat) -> &'static str {
    match fmt {
        ImageFormat::Jpeg => "jpeg",
        ImageFormat::Png => "png",
        ImageFormat::WebP => "webp",
        ImageFormat::Jxl => "jxl",
        _ => "unknown",
    }
}

/// Simulates an external `zencodecs` RIAPI -> `ParamMap` translator that relies
/// ONLY on `DynEncoderConfig::{format, capabilities, dyn_custom_param_schema}`,
/// `EncodeParams::standard_param_schema()`, and `ParamDescriptor::parse_str`.
fn translate_riapi_to_encode_param_map<'a>(
    pairs: impl IntoIterator<Item = (&'a str, &'a str)>,
    config: &dyn DynEncoderConfig,
    is_lossless_source: bool,
) -> Result<ParamMap, String> {
    let target_prefix = format_prefix(config.format());
    let custom_schema = config.dyn_custom_param_schema();
    let std_schema = EncodeParams::standard_param_schema();
    let mut map = ParamMap::new();

    for (raw_k, raw_v) in pairs {
        let key = raw_k.to_ascii_lowercase();
        if key == "format" {
            continue;
        }

        // Format-scoped keys `<fmt>.<subkey>`
        if let Some((prefix, subkey)) = key.split_once('.') {
            if prefix == "a" && subkey == "quality" {
                let desc = std_schema
                    .iter()
                    .find(|d| d.key() == "alpha_quality")
                    .unwrap();
                let val = desc.parse_str(raw_v).map_err(|e| format!("{e}"))?;
                map.insert("alpha_quality", val);
                continue;
            }

            let is_target = prefix == target_prefix || (target_prefix == "jpeg" && prefix == "jpg");
            if !is_target {
                // Keep foreign format keys intact; NamespacePolicy::IgnoreForeign skips them!
                map.insert(key, ParamValue::from(String::from(raw_v)));
                continue;
            }

            // Priority 1: codec custom schema (e.g. png.quality, jpeg.progressive)
            if let Some(desc) = custom_schema.iter().find(|d| d.key() == subkey) {
                let val = if desc.kind() == ParamKind::Bool {
                    ParamValue::Bool(parse_riapi_bool(raw_v)?)
                } else {
                    desc.parse_str(raw_v).map_err(|e| format!("{e}"))?
                };
                map.insert(format!("{target_prefix}.{subkey}"), val);
                continue;
            }

            // Priority 2: RIAPI format-scoped standard translations
            match subkey {
                "lossless" => {
                    let b = if raw_v.trim().eq_ignore_ascii_case("keep") {
                        is_lossless_source
                    } else {
                        parse_riapi_bool(raw_v)?
                    };
                    map.insert(format!("{target_prefix}.lossless"), b);
                }
                "effort" | "e" => {
                    // Integer RIAPI effort maps to `<fmt>.generic_effort` checked against capabilities!
                    let eff: i32 = raw_v
                        .trim()
                        .parse()
                        .map_err(|_| format!("invalid integer effort `{raw_v}`"))?;
                    if let Some([min, max]) = config.capabilities().effort_range()
                        && (eff < min || eff > max)
                    {
                        return Err(format!(
                            "{target_prefix}.effort={eff} outside capabilities range [{min}, {max}]"
                        ));
                    }
                    map.insert(format!("{target_prefix}.generic_effort"), eff);
                }
                "d" | "distance" => {
                    let desc = std_schema
                        .iter()
                        .find(|d| d.key() == "approx_butteraugli")
                        .unwrap();
                    let val = desc.parse_str(raw_v).map_err(|e| format!("{e}"))?;
                    map.insert(format!("{target_prefix}.approx_butteraugli"), val);
                }
                "q" | "quality" => {
                    let desc = std_schema.iter().find(|d| d.key() == "quality").unwrap();
                    let val = desc.parse_str(raw_v).map_err(|e| format!("{e}"))?;
                    map.insert(format!("{target_prefix}.quality"), val);
                }
                other => {
                    // Pass unknown `<fmt>.<other>` through so zencodec rejects it with UnknownKey.
                    map.insert(
                        format!("{target_prefix}.{other}"),
                        ParamValue::from(String::from(raw_v)),
                    );
                }
            }
            continue;
        }

        // Global RIAPI translations
        match key.as_str() {
            "qp" => {
                // Perceptual quality calibration -> canonical `approx_zensim_a`
                let desc = std_schema
                    .iter()
                    .find(|d| d.key() == "approx_zensim_a")
                    .unwrap();
                let val = desc.parse_str(raw_v).map_err(|e| format!("{e}"))?;
                map.insert("approx_zensim_a", val);
            }
            "q" | "quality" => {
                let desc = std_schema.iter().find(|d| d.key() == "quality").unwrap();
                let val = desc.parse_str(raw_v).map_err(|e| format!("{e}"))?;
                map.insert("quality", val);
            }
            "lossless" => {
                let b = if raw_v.trim().eq_ignore_ascii_case("keep") {
                    is_lossless_source
                } else {
                    parse_riapi_bool(raw_v)?
                };
                map.insert("lossless", b);
            }
            other => {
                map.insert(other, ParamValue::from(String::from(raw_v)));
            }
        }
    }

    Ok(map)
}

/// Simulates an external `zencodecs` RIAPI -> decode `ParamMap` translator using
/// ONLY `DynDecoderConfig::{formats, dyn_custom_param_schema}`,
/// `DecodeParams::standard_param_schema()`, and `ParamDescriptor::parse_str`.
fn translate_riapi_to_decode_param_map<'a>(
    pairs: impl IntoIterator<Item = (&'a str, &'a str)>,
    config: &dyn DynDecoderConfig,
) -> Result<ParamMap, String> {
    let target_prefix = format_prefix(config.formats()[0]);
    let custom_schema = config.dyn_custom_param_schema();
    let std_schema = DecodeParams::standard_param_schema();
    let mut map = ParamMap::new();

    for (raw_k, raw_v) in pairs {
        let key = raw_k.to_ascii_lowercase();
        if let Some((prefix, subkey)) = key.split_once('.') {
            let is_target = prefix == target_prefix || (target_prefix == "jpeg" && prefix == "jpg");
            if !is_target {
                map.insert(key, ParamValue::from(String::from(raw_v)));
                continue;
            }
            if let Some(desc) = custom_schema.iter().find(|d| d.key() == subkey) {
                let val = desc.parse_str(raw_v).map_err(|e| format!("{e}"))?;
                map.insert(format!("{target_prefix}.{subkey}"), val);
                continue;
            }
            match subkey {
                "orient" | "auto_orient" | "autorotate" => {
                    let hint = if parse_riapi_bool(raw_v)? {
                        "correct"
                    } else {
                        "preserve"
                    };
                    let desc = std_schema
                        .iter()
                        .find(|d| d.key() == "orientation")
                        .unwrap();
                    let val = desc.parse_str(hint).map_err(|e| format!("{e}"))?;
                    map.insert(format!("{target_prefix}.orientation"), val);
                }
                other => {
                    map.insert(
                        format!("{target_prefix}.{other}"),
                        ParamValue::from(String::from(raw_v)),
                    );
                }
            }
        } else if matches!(key.as_str(), "orient" | "auto_orient" | "autorotate") {
            let hint = if parse_riapi_bool(raw_v)? {
                "correct"
            } else {
                "preserve"
            };
            let desc = std_schema
                .iter()
                .find(|d| d.key() == "orientation")
                .unwrap();
            let val = desc.parse_str(hint).map_err(|e| format!("{e}"))?;
            map.insert("orientation", val);
        } else {
            map.insert(key, ParamValue::from(String::from(raw_v)));
        }
    }

    Ok(map)
}

#[test]
fn external_riapi_translation_is_deterministically_computable_from_public_schemas() {
    let webp_cfg = MockWebpEncoderConfig::default();
    let jxl_cfg = MockJxlEncoderConfig::default();
    let png_cfg = MockPngEncoderConfig::default();
    let jpeg_enc_cfg = MockJpegEncoderConfig::default();
    let jpeg_dec_cfg = MockJpegDecoderConfig::default();

    // 1. WebP: lossless=keep (with lossless source -> true) + webp.effort=6 + a.quality=90
    let webp_dyn: &dyn DynEncoderConfig = &webp_cfg;
    let map = translate_riapi_to_encode_param_map(
        [
            ("format", "webp"),
            ("lossless", "keep"),
            ("webp.effort", "6"),
            ("a.quality", "90"),
            ("JPEG.PROGRESSIVE", "1"),
        ],
        webp_dyn,
        true,
    )
    .unwrap();
    let applied = webp_dyn
        .dyn_with_param_map_policy(&map, NamespacePolicy::IgnoreForeign)
        .unwrap();
    let resolved = applied
        .as_any()
        .downcast_ref::<MockWebpEncoderConfig>()
        .unwrap();
    assert_eq!(resolved.fidelity, Fidelity::Lossless);
    assert_eq!(resolved.generic_effort, Some(6));
    assert_eq!(resolved.alpha_quality, Some(90.0));

    // Capabilities check catches out-of-range webp.effort=9 deterministically
    assert!(translate_riapi_to_encode_param_map([("webp.effort", "9")], webp_dyn, false).is_err());

    // 2. WebP with lossless=keep on lossy source + qp=85 -> lossy Zensim-A 85.0
    let map_lossy =
        translate_riapi_to_encode_param_map([("qp", "85"), ("lossless", "keep")], webp_dyn, false)
            .unwrap();
    let applied_lossy = webp_dyn
        .dyn_with_param_map_policy(&map_lossy, NamespacePolicy::IgnoreForeign)
        .unwrap();
    let resolved_lossy = applied_lossy
        .as_any()
        .downcast_ref::<MockWebpEncoderConfig>()
        .unwrap();
    assert_eq!(resolved_lossy.fidelity, Fidelity::zensim_a(85.0));

    // 3. JXL: jxl.d=1.0 -> approx_butteraugli(1.0)
    let jxl_dyn: &dyn DynEncoderConfig = &jxl_cfg;
    let map_jxl = translate_riapi_to_encode_param_map([("jxl.d", "1.0")], jxl_dyn, false).unwrap();
    let applied_jxl = jxl_dyn
        .dyn_with_param_map_policy(&map_jxl, NamespacePolicy::IgnoreForeign)
        .unwrap();
    let resolved_jxl = applied_jxl
        .as_any()
        .downcast_ref::<MockJxlEncoderConfig>()
        .unwrap();
    assert_eq!(resolved_jxl.fidelity, Fidelity::butteraugli(1.0));

    // 4. PNG: format=png&jpeg.quality=50&png.quality=80 -> jpeg ignored, png.quality -> custom PNG quality!
    let png_dyn: &dyn DynEncoderConfig = &png_cfg;
    let map_png = translate_riapi_to_encode_param_map(
        [
            ("format", "png"),
            ("jpeg.quality", "50"),
            ("png.quality", "80"),
        ],
        png_dyn,
        false,
    )
    .unwrap();
    let applied_png = png_dyn
        .dyn_with_param_map_policy(&map_png, NamespacePolicy::IgnoreForeign)
        .unwrap();
    let resolved_png = applied_png
        .as_any()
        .downcast_ref::<MockPngEncoderConfig>()
        .unwrap();
    assert_eq!(resolved_png.fidelity, None);
    assert_eq!(
        resolved_png.custom,
        Some(PngCustomParams {
            quality: Some(80),
            min_quality: None,
        })
    );

    // Unknown png.bogus=1 still rejected by zencodec under IgnoreForeign
    let map_png_bogus = translate_riapi_to_encode_param_map(
        [
            ("format", "png"),
            ("jpeg.quality", "50"),
            ("png.bogus", "1"),
        ],
        png_dyn,
        false,
    )
    .unwrap();
    let err_bogus = png_dyn
        .dyn_with_param_map_policy(&map_png_bogus, NamespacePolicy::IgnoreForeign)
        .err()
        .expect("expected UnknownKey error");
    match err_bogus {
        EncodeParamsError::ParamMap(e) => assert_eq!(
            e,
            ParamParseError::UnknownKey {
                key: "bogus".into(),
                known_keys: vec!["quality", "min_quality"],
            }
        ),
        other => panic!("expected UnknownKey, got {other:?}"),
    }

    // 5. JPEG encode: JPEG.PROGRESSIVE=1 + q=82
    let jpeg_dyn: &dyn DynEncoderConfig = &jpeg_enc_cfg;
    let map_jpeg = translate_riapi_to_encode_param_map(
        [("JPEG.PROGRESSIVE", "1"), ("q", "82")],
        jpeg_dyn,
        false,
    )
    .unwrap();
    let applied_jpeg = jpeg_dyn
        .dyn_with_param_map_policy(&map_jpeg, NamespacePolicy::IgnoreForeign)
        .unwrap();
    let resolved_jpeg = applied_jpeg
        .as_any()
        .downcast_ref::<MockJpegEncoderConfig>()
        .unwrap();
    assert!(resolved_jpeg.progressive);
    assert_eq!(resolved_jpeg.fidelity, Fidelity::codec_quality(82.0));

    // 6. JPEG decode: jpeg.orient=true + jpeg.strictness=balanced + autorotate=0 (overridden by jpeg.orient)
    let jpeg_dec_dyn: &dyn DynDecoderConfig = &jpeg_dec_cfg;
    let map_dec = translate_riapi_to_decode_param_map(
        [
            ("autorotate", "0"),
            ("JPEG.ORIENT", "yes"),
            ("jpeg.strictness", "balanced"),
            ("webp.lossless", "true"),
        ],
        jpeg_dec_dyn,
    )
    .unwrap();
    let job = jpeg_dec_dyn
        .dyn_job_with_param_map_policy(&map_dec, NamespacePolicy::IgnoreForeign)
        .unwrap();
    let dec_state = job
        .extensions()
        .unwrap()
        .downcast_ref::<MockJpegDecJobState>()
        .unwrap();
    assert_eq!(dec_state.orientation, Some(OrientationHint::Correct));
    assert_eq!(dec_state.strictness, "balanced");
}
