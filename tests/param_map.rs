//! Unit and integration tests for dynamic `ParamMap`, `ParamDescriptor` schemas,
//! resolve-first `EncoderConfig`/`DynEncoderConfig`/`DecoderConfig`/`DynDecoderConfig`
//! param-map methods, 3-stage validation (early schema / mid application + deferred
//! decode job error / late execution), multi-layer merging, and optional `zennode-01`
//! zero-drift schema synchronization.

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
    Decode, DecodeCapabilities, DecodeJob, DecodeOutput, DecodeParams, DecodeParamsError,
    DecoderConfig, DynDecoderConfig, GainMapRender,
};
use zencodec::encode::{
    BoxedError, ConflictPolicy, CustomCodecParams, CustomParamsError, DecodeComplexity,
    DynEncodeJob, DynEncoderConfig, Effort, EncodeCapabilities, EncodeDeclaration, EncodeJob,
    EncodeOutput, EncodeParams, EncodeParamsError, Encoder, EncoderConfig, Fidelity,
    OperatingPoint, Unsupported, custom_params_eq,
};
use zencodec::errors::{CategorizedError, ErrorCategory, InvalidKind, RequestError};
use zencodec::estimate::ImageCharacteristics;
use zencodec::params::{
    NamespacePolicy, ParamDescriptor, ParamKind, ParamMap, ParamParseError, ParamScalar,
    ParamValue, SplitDecodeMap,
};
use zencodec::{
    CodecSet, CodecSetError, ImageFormat, Metadata, Orientation, OrientationHint, ResourceLimits,
    SharedPulse, UnsupportedOperation, find_cause,
};
use zenpixels::{PixelBuf, PixelFormat, PixelView};

const FMT_RGB8: PixelFormat = PixelFormat::RGB8_SRGB;
const FMT_GRAY8: PixelFormat = PixelFormat::GRAY8_SRGB;
static RGB8_FORMATS: [PixelFormat; 1] = [FMT_RGB8];
static RGB8_AND_GRAY8_FORMATS: [PixelFormat; 2] = [FMT_RGB8, FMT_GRAY8];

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
    assert!(format!("{err}").contains("epff"));
    assert!(format!("{err}").contains("epf"));

    let boxed: BoxedError = Box::new(err.clone());
    assert_eq!(find_cause::<ParamParseError>(boxed.as_ref()), Some(&err));

    // DecodeParamsError re-exported in both zencodec::decode and zencodec::errors
    let derr: zencodec::errors::DecodeParamsError =
        DecodeParamsError::Custom(CustomParamsError::ForeignType {
            actual_type: "test::Foreign",
        });
    assert_eq!(
        derr.category(),
        ErrorCategory::Request(RequestError::Unsupported(
            UnsupportedOperation::DecodePolicy
        ))
    );
    assert!(derr.source().is_some());
    assert!(format!("{derr}").contains("test::Foreign"));

    let derr_knob = DecodeParamsError::UnsupportedKnob {
        knob: "fancy_upsampling",
    };
    assert_eq!(
        derr_knob.category(),
        ErrorCategory::Request(RequestError::Unsupported(
            UnsupportedOperation::DecodePolicy
        ))
    );
    assert!(derr_knob.source().is_none());

    let derr_invalid = DecodeParamsError::InvalidValue {
        knob: "max_megapixels",
        detail: Cow::Borrowed("must be positive"),
    };
    assert_eq!(
        derr_invalid.category(),
        ErrorCategory::Request(RequestError::Invalid(InvalidKind::Parameters))
    );
    assert!(format!("{derr_invalid}").contains("max_megapixels"));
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

    // Schema introspection via existing 0.2.0 CodecSet::encoder_for
    let jxl_enc = set.encoder_for(ImageFormat::Jxl).unwrap();
    let jxl_schema = jxl_enc.dyn_custom_param_schema();
    assert_eq!(jxl_schema.len(), 4);
    assert_eq!(jxl_schema[0].key(), "epf");
    assert_eq!(jxl_schema[0].default_value(), Some(ParamScalar::Int(2)));

    let webp_enc = set.encoder_for(ImageFormat::WebP).unwrap();
    let webp_schema = webp_enc.dyn_custom_param_schema();
    assert_eq!(webp_schema.len(), 3);
    assert_eq!(webp_schema[0].key(), "sns");

    assert!(set.encoder_for(ImageFormat::Avif).is_none());

    let img = ImageCharacteristics::new(64, 64, FMT_RGB8);
    let pixels = PixelBuf::new(4, 4, FMT_RGB8).unwrap();

    // Typo rejection: unprefixed "epff" (Stage 1: ParamParseError)
    let typo_bare = ParamMap::new().with("epff", 2);
    let err = jxl_enc.dyn_encode_params_from_map(&typo_bare).unwrap_err();
    assert_eq!(
        err,
        ParamParseError::UnknownKey {
            key: "epff".into(),
            known_keys: vec!["epf", "butteraugli_distance", "modular", "photon_noise"],
        }
    );

    // Typo rejection: namespaced "jxl.epff"
    let typo_ns = ParamMap::new().with("jxl.epff", 2);
    let err = jxl_enc.dyn_encode_params_from_map(&typo_ns).unwrap_err();
    assert_eq!(
        err,
        ParamParseError::UnknownKey {
            key: "epff".into(),
            known_keys: vec!["epf", "butteraugli_distance", "modular", "photon_noise"],
        }
    );

    // Shared multi-codec map: fails under RejectForeign, succeeds for BOTH JXL & WebP under IgnoreForeign
    let shared_strict = ParamMap::new()
        .with("quality", 90)
        .with("jxl.epf", 3)
        .with("jxl.butteraugli_distance", 1) // int -> float widening
        .with("jxl.modular", true)
        .with("jxl.photon_noise", "iso1600")
        .with("webp.sns", 80)
        .with("webp.preset", "photo");

    assert_eq!(
        jxl_enc.dyn_encode_params_from_map(&shared_strict),
        Err(ParamParseError::ForeignNamespace {
            prefix: "webp".into(),
            target_format: ImageFormat::Jxl,
        })
    );
    assert_eq!(
        webp_enc.dyn_encode_params_from_map(&shared_strict),
        Err(ParamParseError::ForeignNamespace {
            prefix: "jxl".into(),
            target_format: ImageFormat::WebP,
        })
    );

    // Flip NamespacePolicy to IgnoreForeign: same map resolves & drives BOTH JXL and WebP
    // through existing 0.2.0 resolve_operating_point_with & CodecSet::encode_with_params!
    let shared_ignore = shared_strict.with_namespace_policy(NamespacePolicy::IgnoreForeign);

    let jxl_params = jxl_enc.dyn_encode_params_from_map(&shared_ignore).unwrap();
    let jxl_op = jxl_enc
        .resolve_operating_point_with(&jxl_params, &img)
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

    let jxl_out = set
        .encode_with_params(ImageFormat::Jxl, &jxl_params, pixels.as_view())
        .unwrap();
    assert_eq!(
        core::str::from_utf8(jxl_out.data()).unwrap(),
        "jxl:epf=3;dist=1.00;mod=true;noise=iso1600"
    );

    let webp_params = webp_enc.dyn_encode_params_from_map(&shared_ignore).unwrap();
    let webp_op = webp_enc
        .resolve_operating_point_with(&webp_params, &img)
        .unwrap();
    let resolved_webp = webp_op.resolved_custom_as::<WebpCustomParams>().unwrap();
    assert_eq!(resolved_webp.sns, 80);
    assert_eq!(resolved_webp.preset.as_ref(), "photo");

    let webp_out = set
        .encode_with_params(ImageFormat::WebP, &webp_params, pixels.as_view())
        .unwrap();
    assert_eq!(
        core::str::from_utf8(webp_out.data()).unwrap(),
        "webp:sns=80;preset=photo"
    );

    // Unregistered format returns CodecSetError::NoEncoder on existing encode_with_params
    let no_enc = set
        .encode_with_params(ImageFormat::Avif, &EncodeParams::new(), pixels.as_view())
        .unwrap_err();
    assert!(matches!(
        no_enc,
        CodecSetError::NoEncoder(ImageFormat::Avif)
    ));
}

#[test]
fn concrete_and_dyn_encoder_config_resolve_first_and_manual_dyn() {
    let jxl = MockJxlEncoderConfig::default();
    let map = ParamMap::new()
        .with("quality", 80)
        .with("epf", 1)
        .with("butteraugli_distance", 2.5);

    // Concrete resolve-first: encode_params_from_map -> try_with_params
    let params = jxl.encode_params_from_map(&map).unwrap();
    let configured = jxl.clone().try_with_params(&params).unwrap();
    assert_eq!(configured.fidelity, Fidelity::codec_quality(80.0));
    assert_eq!(configured.custom.epf, 1);
    assert_eq!(configured.custom.butteraugli_distance, 2.5);

    // Erased resolve-first: dyn_encode_params_from_map -> dyn_with_params
    let dyn_ref: &dyn DynEncoderConfig = &jxl;
    assert_eq!(dyn_ref.dyn_custom_param_schema().len(), 4);
    let dyn_params = dyn_ref.dyn_encode_params_from_map(&map).unwrap();
    assert_eq!(dyn_params, params);
    let dyn_configured = dyn_ref.dyn_with_params(&dyn_params).unwrap();
    let downcast = dyn_configured
        .as_any()
        .downcast_ref::<MockJxlEncoderConfig>()
        .unwrap();
    assert_eq!(downcast.custom.epf, 1);
    assert_eq!(downcast.custom.butteraugli_distance, 2.5);

    // Manual DynEncoderConfig default impls work without overriding new methods
    let manual = ManualDynConfig;
    assert!(manual.dyn_custom_param_schema().is_empty());
    assert_eq!(
        manual
            .dyn_encode_params_from_map(&ParamMap::new().with("quality", 85))
            .unwrap()
            .fidelity(),
        Some(Fidelity::codec_quality(85.0))
    );
    let err = manual
        .dyn_encode_params_from_map(&ParamMap::new().with("anything", 1))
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

static JPEG_ENC_SCHEMA: [ParamDescriptor; 3] = [
    ParamDescriptor::bool("progressive", "Enable progressive JPEG scans")
        .with_default_bool(true)
        .with_section("Main"),
    ParamDescriptor::enumeration(
        "subsampling",
        &["4:4:4", "4:2:2", "4:2:0"],
        "Chroma subsampling mode",
    )
    .with_default_str("4:2:0")
    .with_section("Chroma"),
    ParamDescriptor::int("restart_interval", 0, 65535, "MCU restart interval")
        .with_default_int(0)
        .with_unit("MCU")
        .with_section("Advanced")
        .with_step(1.0),
];

#[derive(Clone, Debug, Default, PartialEq)]
struct JpegCustomParams {
    progressive: Option<bool>,
    subsampling: Option<Cow<'static, str>>,
    restart_interval: Option<i64>,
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

    fn merge_override(
        &self,
        overrides: &dyn CustomCodecParams,
    ) -> Option<Arc<dyn CustomCodecParams>> {
        let over = (overrides as &dyn Any).downcast_ref::<Self>()?;
        Some(Arc::new(Self {
            progressive: over.progressive.or(self.progressive),
            subsampling: over
                .subsampling
                .clone()
                .or_else(|| self.subsampling.clone()),
            restart_interval: over.restart_interval.or(self.restart_interval),
        }))
    }
}

#[derive(Clone, Debug)]
struct MockJpegEncoderConfig {
    fidelity: Fidelity,
    generic_effort: Option<i32>,
    effort: Option<Effort>,
    alpha_quality: Option<f32>,
    progressive: bool,
    subsampling: Cow<'static, str>,
    restart_interval: i64,
}

impl Default for MockJpegEncoderConfig {
    fn default() -> Self {
        Self {
            fidelity: Fidelity::codec_quality(85.0),
            generic_effort: None,
            effort: None,
            alpha_quality: None,
            progressive: false,
            subsampling: Cow::Borrowed("4:4:4"),
            restart_interval: 0,
        }
    }
}

struct MockJpegJob(MockJpegEncoderConfig);
struct MockJpegEnc(MockJpegEncoderConfig);

impl Encoder for MockJpegEnc {
    type Error = UnsupportedOperation;

    fn reject(op: UnsupportedOperation) -> Self::Error {
        op
    }

    fn encode(self, pixels: PixelView<'_>) -> Result<EncodeOutput, Self::Error> {
        // Stage 3 late execution-time failure: chroma subsampling is invalid for grayscale pixels.
        if self.0.subsampling.as_ref() == "4:2:0" && *pixels.format() == FMT_GRAY8 {
            return Err(UnsupportedOperation::PixelFormat);
        }
        let payload = format!(
            "jpeg:prog={};sub={};ri={}",
            self.0.progressive, self.0.subsampling, self.0.restart_interval
        );
        Ok(EncodeOutput::new(payload.into_bytes(), ImageFormat::Jpeg))
    }
}

impl EncodeJob for MockJpegJob {
    type Error = UnsupportedOperation;
    type Enc = MockJpegEnc;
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
        Ok(MockJpegEnc(self.0))
    }

    fn row_encoder(self, _: &EncodeDeclaration) -> Result<Self::RowEnc, Self::Error> {
        Err(UnsupportedOperation::RowLevelEncode)
    }

    fn animation_frame_encoder(self) -> Result<Self::AnimationFrameEnc, Self::Error> {
        Err(UnsupportedOperation::AnimationEncode)
    }
}

impl EncoderConfig for MockJpegEncoderConfig {
    type Error = UnsupportedOperation;
    type Job = MockJpegJob;

    fn format() -> ImageFormat {
        ImageFormat::Jpeg
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        &RGB8_AND_GRAY8_FORMATS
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
        let parsed = JpegCustomParams {
            progressive: map.get_bool("progressive"),
            subsampling: map
                .get_str("subsampling")
                .map(|s| Cow::Owned(String::from(s))),
            restart_interval: map.get_i64("restart_interval"),
        };
        if parsed == JpegCustomParams::default() {
            return Ok(None);
        }
        Ok(Some(Arc::new(parsed)))
    }

    fn try_with_params(mut self, params: &EncodeParams) -> Result<Self, EncodeParamsError> {
        let policy = params.conflict_policy();
        let (custom, _) = policy.extract_custom::<JpegCustomParams>(params)?;
        if let Some(c) = custom {
            if let Some(p) = c.progressive {
                self.progressive = p;
            }
            if let Some(sub) = &c.subsampling {
                self.subsampling = sub.clone();
            }
            if let Some(ri) = c.restart_interval {
                self.restart_interval = ri;
            }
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
        MockJpegJob(self)
    }
}

static JPEG_DEC_SCHEMA: [ParamDescriptor; 2] = [
    ParamDescriptor::enumeration(
        "strictness",
        &["strict", "balanced", "permissive"],
        "JPEG bitstream strictness",
    )
    .with_default_str("balanced"),
    ParamDescriptor::float("max_megapixels", 0.1, 1000.0, "Maximum allowed megapixels")
        .with_unit("MP")
        .with_section("Limits")
        .with_step(1.0),
];

static JPEG_FORMATS: [ImageFormat; 1] = [ImageFormat::Jpeg];
static PNG_FORMATS: [ImageFormat; 1] = [ImageFormat::Png];

#[derive(Clone, Debug, Default, PartialEq)]
struct JpegDecodeCustomParams {
    strictness: Option<String>,
    max_megapixels: Option<f64>,
}

impl CustomCodecParams for JpegDecodeCustomParams {
    fn format(&self) -> ImageFormat {
        ImageFormat::Jpeg
    }

    fn type_name(&self) -> &'static str {
        "test::JpegDecodeCustomParams"
    }

    fn dyn_eq(&self, other: &dyn CustomCodecParams) -> bool {
        custom_params_eq(self, other)
    }

    fn merge_override(
        &self,
        overrides: &dyn CustomCodecParams,
    ) -> Option<Arc<dyn CustomCodecParams>> {
        let over = (overrides as &dyn Any).downcast_ref::<Self>()?;
        Some(Arc::new(Self {
            strictness: over.strictness.clone().or_else(|| self.strictness.clone()),
            max_megapixels: over.max_megapixels.or(self.max_megapixels),
        }))
    }
}

#[derive(Clone, Debug)]
struct MockJpegDecoderConfig {
    prefer_streaming: Option<bool>,
    strictness: String,
    max_megapixels: Option<f64>,
}

impl Default for MockJpegDecoderConfig {
    fn default() -> Self {
        Self {
            prefer_streaming: None,
            strictness: String::from("strict"),
            max_megapixels: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct MockJpegDecJobState {
    prefer_streaming: Option<bool>,
    strictness: String,
    max_megapixels: Option<f64>,
    orientation: Option<OrientationHint>,
}

struct MockJpegDecJob(MockJpegDecJobState);
struct MockJpegDec;

impl Decode for MockJpegDec {
    type Error = UnsupportedOperation;
    fn decode(self) -> Result<DecodeOutput, Self::Error> {
        let buf = PixelBuf::new(2, 2, FMT_RGB8).unwrap();
        Ok(DecodeOutput::new(
            buf,
            zencodec::ImageInfo::new(2, 2, ImageFormat::Jpeg),
        ))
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
        Ok(zencodec::ImageInfo::new(2, 2, ImageFormat::Jpeg))
    }
    fn output_info(&self, _: &[u8]) -> Result<zencodec::decode::OutputInfo, Self::Error> {
        Ok(zencodec::decode::OutputInfo::full_decode(2, 2, FMT_RGB8))
    }
    fn decoder(self, data: Cow<'a, [u8]>, _: &[PixelFormat]) -> Result<Self::Dec, Self::Error> {
        // Stage 3 late execution-time failure: mock bitstream first byte carries megapixels count.
        if let Some(limit_mp) = self.0.max_megapixels
            && let Some(&header_mp) = data.first()
            && f64::from(header_mp) > limit_mp
        {
            return Err(UnsupportedOperation::DecodePolicy);
        }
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

    fn parse_custom_params(
        &self,
        map: &ParamMap,
    ) -> Result<Option<Arc<dyn CustomCodecParams>>, ParamParseError> {
        map.validate_against_schema(self.custom_param_schema())?;
        let parsed = JpegDecodeCustomParams {
            strictness: map.get_str("strictness").map(String::from),
            max_megapixels: map.get_f64("max_megapixels"),
        };
        if parsed == JpegDecodeCustomParams::default() {
            return Ok(None);
        }
        Ok(Some(Arc::new(parsed)))
    }

    fn try_with_custom_params(
        mut self,
        custom: &dyn CustomCodecParams,
    ) -> Result<Self, CustomParamsError> {
        let Some(typed) = (custom as &dyn Any).downcast_ref::<JpegDecodeCustomParams>() else {
            return Err(CustomParamsError::ForeignType {
                actual_type: custom.type_name(),
            });
        };
        if let Some(s) = &typed.strictness {
            self.strictness = s.clone();
        }
        if let Some(mp) = typed.max_megapixels {
            self.max_megapixels = Some(mp);
        }
        Ok(self)
    }

    fn job<'a>(self) -> Self::Job<'a> {
        MockJpegDecJob(MockJpegDecJobState {
            prefer_streaming: self.prefer_streaming,
            strictness: self.strictness,
            max_megapixels: self.max_megapixels,
            orientation: None,
        })
    }
}

/// Minimal PNG decoder (no custom params) to test CodecSet::decode_job_with
/// format mismatch and deferred FailedDecodeJobShim.
#[derive(Clone, Debug, Default)]
struct MockPngDecoderConfig {
    prefer_streaming: Option<bool>,
}

struct MockPngDecJob {
    prefer_streaming: Option<bool>,
    orientation: Option<OrientationHint>,
}

struct MockPngDec;

impl Decode for MockPngDec {
    type Error = UnsupportedOperation;
    fn decode(self) -> Result<DecodeOutput, Self::Error> {
        let buf = PixelBuf::new(2, 2, FMT_RGB8).unwrap();
        Ok(DecodeOutput::new(
            buf,
            zencodec::ImageInfo::new(2, 2, ImageFormat::Png),
        ))
    }
}

impl<'a> DecodeJob<'a> for MockPngDecJob {
    type Error = UnsupportedOperation;
    type Dec = MockPngDec;
    type StreamDec = Unsupported<UnsupportedOperation>;
    type AnimationFrameDec = Unsupported<UnsupportedOperation>;

    fn with_pulse(self, _: SharedPulse) -> Self {
        self
    }
    fn with_limits(self, _: ResourceLimits) -> Self {
        self
    }
    fn with_orientation(mut self, hint: OrientationHint) -> Self {
        self.orientation = Some(hint);
        self
    }
    fn extensions(&self) -> Option<&dyn Any> {
        Some(&self.prefer_streaming)
    }
    fn probe(&self, _: &[u8]) -> Result<zencodec::ImageInfo, Self::Error> {
        Ok(zencodec::ImageInfo::new(2, 2, ImageFormat::Png))
    }
    fn output_info(&self, _: &[u8]) -> Result<zencodec::decode::OutputInfo, Self::Error> {
        Ok(zencodec::decode::OutputInfo::full_decode(2, 2, FMT_RGB8))
    }
    fn decoder(self, _: Cow<'a, [u8]>, _: &[PixelFormat]) -> Result<Self::Dec, Self::Error> {
        Ok(MockPngDec)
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

impl DecoderConfig for MockPngDecoderConfig {
    type Error = UnsupportedOperation;
    type Job<'a> = MockPngDecJob;

    fn formats() -> &'static [ImageFormat] {
        &PNG_FORMATS
    }
    fn supported_pixel_formats() -> &'static [PixelFormat] {
        &RGB8_FORMATS
    }
    fn with_prefer_streaming(mut self, prefer: bool) -> Self {
        self.prefer_streaming = Some(prefer);
        self
    }
    fn prefers_streaming(&self) -> Option<bool> {
        self.prefer_streaming
    }
    fn job<'a>(self) -> Self::Job<'a> {
        MockPngDecJob {
            prefer_streaming: self.prefer_streaming,
            orientation: None,
        }
    }
}

// ===========================================================================
// Tests: Canonical schema-aware splitting, NamespacePolicy, decode symmetry
// ===========================================================================

fn apply_encode_str_pairs<C: EncoderConfig>(
    cfg: C,
    pairs: impl IntoIterator<Item = (&'static str, &'static str)>,
    policy: NamespacePolicy,
) -> Result<C, ParamParseError> {
    let map = ParamMap::from_str_pairs_for_encode(
        pairs,
        Some(C::format()),
        cfg.custom_param_schema(),
        policy,
    )?;
    assert_eq!(map.namespace_policy(), policy);
    let params = cfg.encode_params_from_map(&map)?;
    Ok(cfg.try_with_params(&params).expect("apply valid params"))
}

#[test]
fn format_scoped_standard_overrides_and_lossless_bool() {
    // webp.lossless=true
    let webp = apply_encode_str_pairs(
        MockWebpEncoderConfig::default(),
        [("webp.lossless", "true")],
        NamespacePolicy::IgnoreForeign,
    )
    .unwrap();
    assert_eq!(webp.fidelity, Fidelity::Lossless);

    // {"quality": 85.0, "webp.lossless": true} -> Lossless on WebP, q85 on JPEG
    let pairs = [("quality", "85"), ("webp.lossless", "true")];
    let webp = apply_encode_str_pairs(
        MockWebpEncoderConfig::default(),
        pairs,
        NamespacePolicy::IgnoreForeign,
    )
    .unwrap();
    assert_eq!(webp.fidelity, Fidelity::Lossless);
    let jpeg = apply_encode_str_pairs(
        MockJpegEncoderConfig::default(),
        pairs,
        NamespacePolicy::IgnoreForeign,
    )
    .unwrap();
    assert_eq!(jpeg.fidelity, Fidelity::codec_quality(85.0));

    // {"quality": 85.0, "webp.quality": 78.0} -> format-scoped quality overrides global without ConflictingKeys
    let webp = apply_encode_str_pairs(
        MockWebpEncoderConfig::default(),
        [("quality", "85"), ("webp.quality", "78")],
        NamespacePolicy::IgnoreForeign,
    )
    .unwrap();
    assert_eq!(webp.fidelity, Fidelity::codec_quality(78.0));

    // {"lossless": true, "webp.lossless": false} -> clears inherited global lossless, keeps WebP lossy default
    let webp_default = MockWebpEncoderConfig::default();
    let webp = apply_encode_str_pairs(
        webp_default.clone(),
        [("lossless", "true"), ("webp.lossless", "false")],
        NamespacePolicy::IgnoreForeign,
    )
    .unwrap();
    assert_eq!(webp.fidelity, webp_default.fidelity);

    // {"quality": 85.0, "webp.lossless": false} -> preserves global lossy target
    let webp = apply_encode_str_pairs(
        MockWebpEncoderConfig::default(),
        [("quality", "85"), ("webp.lossless", "false")],
        NamespacePolicy::IgnoreForeign,
    )
    .unwrap();
    assert_eq!(webp.fidelity, Fidelity::codec_quality(85.0));

    // {"webp.lossless": false, "webp.quality": 80.0} -> coexists cleanly
    let webp = apply_encode_str_pairs(
        MockWebpEncoderConfig::default(),
        [("webp.lossless", "false"), ("webp.quality", "80")],
        NamespacePolicy::IgnoreForeign,
    )
    .unwrap();
    assert_eq!(webp.fidelity, Fidelity::codec_quality(80.0));

    // Same-scope conflict: webp.lossless=true + webp.quality=78 -> ConflictingKeys
    let err = apply_encode_str_pairs(
        MockWebpEncoderConfig::default(),
        [("webp.lossless", "true"), ("webp.quality", "78")],
        NamespacePolicy::IgnoreForeign,
    )
    .unwrap_err();
    assert_eq!(
        err,
        ParamParseError::ConflictingKeys {
            first: "lossless",
            second: "quality",
        }
    );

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
    )
    .unwrap();
    assert_eq!(split_eff.standard().effort(), Some(Effort::Fixed(0.75)));
    assert_eq!(split_eff.standard().generic_effort(), None);

    // Format-scoped `<fmt>.effort` with Int widens to Effort::Fixed(f32), NOT generic_effort!
    let split_int_eff = EncodeParams::split_param_map_for_schema(
        &ParamMap::new().with("webp.effort", 1),
        Some(ImageFormat::WebP),
        &WEBP_SCHEMA,
    )
    .unwrap();
    assert_eq!(split_int_eff.standard().effort(), Some(Effort::Fixed(1.0)));
    assert_eq!(split_int_eff.standard().generic_effort(), None);
}

#[test]
fn namespace_policy_orthogonal_to_conflict_policy() {
    let map_reject = ParamMap::new().with("jpeg.quality", 50);
    assert_eq!(
        map_reject.namespace_policy(),
        NamespacePolicy::RejectForeign
    );

    // RejectForeign rejects jpeg.* when encoding PNG
    let err = MockPngEncoderConfig::default()
        .encode_params_from_map(&map_reject)
        .unwrap_err();
    assert_eq!(
        err,
        ParamParseError::ForeignNamespace {
            prefix: "jpeg".into(),
            target_format: ImageFormat::Png,
        }
    );

    // IgnoreForeign set on ParamMap skips jpeg.* cleanly and records it in ignored_foreign_namespaces
    let mut map_ignore = map_reject.clone();
    map_ignore.set_namespace_policy(NamespacePolicy::IgnoreForeign);
    assert_eq!(
        map_ignore.namespace_policy(),
        NamespacePolicy::IgnoreForeign
    );

    let split =
        EncodeParams::split_param_map_for_schema(&map_ignore, Some(ImageFormat::Png), &PNG_SCHEMA)
            .unwrap();
    assert_eq!(
        split.ignored_foreign_namespaces(),
        &[Box::<str>::from("jpeg.quality")]
    );
    assert_eq!(split.standard().conflict_policy(), ConflictPolicy::Strict);
    let params = MockPngEncoderConfig::default()
        .encode_params_from_map(&map_ignore)
        .unwrap();
    let _png = MockPngEncoderConfig::default()
        .try_with_params(&params)
        .unwrap();

    // png.bogus=1 STILL catches UnknownKey("bogus") under IgnoreForeign (Strict preserved!)
    let bogus_err = apply_encode_str_pairs(
        MockPngEncoderConfig::default(),
        [("jpeg.quality", "50"), ("png.bogus", "1")],
        NamespacePolicy::IgnoreForeign,
    )
    .unwrap_err();
    assert_eq!(
        bogus_err,
        ParamParseError::UnknownKey {
            key: "bogus".into(),
            known_keys: vec!["quality", "min_quality"],
        }
    );

    // DynEncoderConfig::dyn_encode_params_from_map honors map.namespace_policy()
    let png = MockPngEncoderConfig::default();
    let dyn_png: &dyn DynEncoderConfig = &png;
    assert!(dyn_png.dyn_encode_params_from_map(&map_reject).is_err());
    let dyn_params = dyn_png.dyn_encode_params_from_map(&map_ignore).unwrap();
    let dyn_ok = dyn_png.dyn_with_params(&dyn_params).unwrap();
    assert_eq!(dyn_ok.format(), ImageFormat::Png);
}

#[test]
fn custom_schema_priority_over_format_scoped_standard() {
    // When PNG declares "quality" in custom_param_schema(), `png.quality` routes to custom!
    let png = apply_encode_str_pairs(
        MockPngEncoderConfig::default(),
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
    let split = EncodeParams::split_param_map_for_schema(&map, Some(ImageFormat::Png), &PNG_SCHEMA)
        .unwrap();
    assert_eq!(split.standard().fidelity(), None);
    assert_eq!(split.custom().get_i64("quality"), Some(80));
}

#[test]
fn decode_schema_param_map_and_codec_set_symmetry() {
    // Concrete DecoderConfig resolve-first flow:
    // from_str_pairs_for_decode -> decode_params_from_map -> try_with_params
    let dec_template = MockJpegDecoderConfig::default();
    let str_map = ParamMap::from_str_pairs_for_decode(
        [
            ("orientation", "preserve"),
            ("jpeg.orientation", "correct"),
            ("jpeg.strictness", "balanced"),
            ("jpeg.prefer_streaming", "true"),
            ("webp.foo", "ignored"),
        ],
        Some(ImageFormat::Jpeg),
        dec_template.custom_param_schema(),
        NamespacePolicy::IgnoreForeign,
    )
    .unwrap();
    assert_eq!(str_map.namespace_policy(), NamespacePolicy::IgnoreForeign);
    let dp = dec_template.decode_params_from_map(&str_map).unwrap();
    let dec = dec_template.clone().try_with_params(&dp).unwrap();
    assert_eq!(dec.strictness, "balanced");
    assert_eq!(dec.prefers_streaming(), Some(true));
    assert_eq!(dp.orientation(), Some(OrientationHint::Correct));
    assert_eq!(dp.prefer_streaming(), Some(true));
    assert_eq!(
        dp.custom_as::<JpegDecodeCustomParams>(),
        Some(&JpegDecodeCustomParams {
            strictness: Some(String::from("balanced")),
            max_megapixels: None,
        })
    );

    // RejectForeign rejects foreign webp.*
    let foreign_map = ParamMap::new().with("webp.something", "1");
    let err_foreign = dec_template
        .decode_params_from_map(&foreign_map)
        .unwrap_err();
    assert_eq!(
        err_foreign,
        ParamParseError::ForeignNamespace {
            prefix: "webp".into(),
            target_format: ImageFormat::Jpeg,
        }
    );

    // Unknown JPEG key still fails closed under IgnoreForeign
    let unknown_map = ParamMap::new()
        .with_namespace_policy(NamespacePolicy::IgnoreForeign)
        .with("webp.foo", "1")
        .with("jpeg.bogus", "2");
    let err_unknown = dec_template
        .decode_params_from_map(&unknown_map)
        .unwrap_err();
    assert_eq!(
        err_unknown,
        ParamParseError::UnknownKey {
            key: "bogus".into(),
            known_keys: vec!["strictness", "max_megapixels"],
        }
    );

    // SplitDecodeMap accessors & into_parts
    let map = ParamMap::new()
        .with_namespace_policy(NamespacePolicy::IgnoreForeign)
        .with("prefer_streaming", false)
        .with("jpeg.prefer_streaming", true)
        .with("jpeg.orientation", "correct")
        .with("jpeg.strictness", "permissive")
        .with("png.ignore_me", 42);
    let split: SplitDecodeMap =
        DecodeParams::split_param_map_for_schema(&map, Some(ImageFormat::Jpeg), &JPEG_DEC_SCHEMA)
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

    // DynDecoderConfig::{dyn_custom_param_schema, dyn_decode_params_from_map} -> existing CodecSet::decode_job_with
    let set = CodecSet::new()
        .with_decoder(MockJpegDecoderConfig::default())
        .with_decoder(MockPngDecoderConfig::default());
    let dyn_dec = set.decoder_for(ImageFormat::Jpeg).unwrap();
    assert_eq!(dyn_dec.dyn_custom_param_schema().len(), 2);
    assert_eq!(dyn_dec.dyn_custom_param_schema()[0].key(), "strictness");
    assert!(set.decoder_for(ImageFormat::Avif).is_none());

    let strict_map = map
        .clone()
        .with_namespace_policy(NamespacePolicy::RejectForeign);
    assert!(dyn_dec.dyn_decode_params_from_map(&strict_map).is_err());

    let resolved_dp = dyn_dec.dyn_decode_params_from_map(&map).unwrap();
    let job = set
        .decode_job_with(ImageFormat::Jpeg, &resolved_dp)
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
            max_megapixels: None,
            orientation: Some(OrientationHint::Correct),
        }
    );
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
    let err = apply_encode_str_pairs(
        MockJpegEncoderConfig::default(),
        [("JPEG.PROGRESSIVE", "true")],
        NamespacePolicy::RejectForeign,
    )
    .unwrap_err();
    match err {
        ParamParseError::UnknownKey { key, .. } => {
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
    let mut map = ParamMap::new().with_namespace_policy(NamespacePolicy::IgnoreForeign);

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
    let mut map = ParamMap::new().with_namespace_policy(NamespacePolicy::IgnoreForeign);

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
    let params = webp_dyn.dyn_encode_params_from_map(&map).unwrap();
    let applied = webp_dyn.dyn_with_params(&params).unwrap();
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
    let params_lossy = webp_dyn.dyn_encode_params_from_map(&map_lossy).unwrap();
    let applied_lossy = webp_dyn.dyn_with_params(&params_lossy).unwrap();
    let resolved_lossy = applied_lossy
        .as_any()
        .downcast_ref::<MockWebpEncoderConfig>()
        .unwrap();
    assert_eq!(resolved_lossy.fidelity, Fidelity::zensim_a(85.0));

    // 3. JXL: jxl.d=1.0 -> approx_butteraugli(1.0)
    let jxl_dyn: &dyn DynEncoderConfig = &jxl_cfg;
    let map_jxl = translate_riapi_to_encode_param_map([("jxl.d", "1.0")], jxl_dyn, false).unwrap();
    let params_jxl = jxl_dyn.dyn_encode_params_from_map(&map_jxl).unwrap();
    let applied_jxl = jxl_dyn.dyn_with_params(&params_jxl).unwrap();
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
    let params_png = png_dyn.dyn_encode_params_from_map(&map_png).unwrap();
    let applied_png = png_dyn.dyn_with_params(&params_png).unwrap();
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
        .dyn_encode_params_from_map(&map_png_bogus)
        .unwrap_err();
    assert_eq!(
        err_bogus,
        ParamParseError::UnknownKey {
            key: "bogus".into(),
            known_keys: vec!["quality", "min_quality"],
        }
    );

    // 5. JPEG encode: JPEG.PROGRESSIVE=1 + q=82
    let jpeg_dyn: &dyn DynEncoderConfig = &jpeg_enc_cfg;
    let map_jpeg = translate_riapi_to_encode_param_map(
        [("JPEG.PROGRESSIVE", "1"), ("q", "82")],
        jpeg_dyn,
        false,
    )
    .unwrap();
    let params_jpeg = jpeg_dyn.dyn_encode_params_from_map(&map_jpeg).unwrap();
    let applied_jpeg = jpeg_dyn.dyn_with_params(&params_jpeg).unwrap();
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
    let dp = jpeg_dec_dyn.dyn_decode_params_from_map(&map_dec).unwrap();
    let job = jpeg_dec_dyn.dyn_job_with(&dp);
    let dec_state = job
        .extensions()
        .unwrap()
        .downcast_ref::<MockJpegDecJobState>()
        .unwrap();
    assert_eq!(dec_state.orientation, Some(OrientationHint::Correct));
    assert_eq!(dec_state.strictness, "balanced");
}

// ===========================================================================
// Tests: 3-stage validation lifecycle (early schema / mid application + deferred
// DynDecodeJob error / late execution-time failures)
// ===========================================================================

struct DummySink;
impl zencodec::decode::DecodeRowSink for DummySink {
    fn begin(&mut self, _: u32, _: u32, _: PixelFormat) -> Result<(), zencodec::decode::SinkError> {
        Ok(())
    }
    fn provide_next_buffer(
        &mut self,
        _: zencodec::decode::RowStrip,
        _: &PixelFormat,
    ) -> Result<zenpixels::PixelViewMut<'_>, zencodec::decode::SinkError> {
        Err(Box::new(UnsupportedOperation::RowLevelDecode))
    }
    fn finish(&mut self) -> Result<(), zencodec::decode::SinkError> {
        Ok(())
    }
}

struct DummySource;
impl zencodec::source::DynReadAt for DummySource {
    fn len(&mut self) -> Result<u64, BoxedError> {
        Ok(0)
    }
    fn read_at(&mut self, _: u64, _: &mut [u8]) -> Result<usize, BoxedError> {
        Ok(0)
    }
    fn read_exact_at(&mut self, _: u64, _: &mut [u8]) -> Result<(), BoxedError> {
        Ok(())
    }
}

#[test]
fn three_stage_validation_early_mid_deferred_and_late_execution_failures() {
    let set = CodecSet::new()
        .with_encoder(MockJpegEncoderConfig::default())
        .with_encoder(MockPngEncoderConfig::default())
        .with_decoder(MockJpegDecoderConfig::default())
        .with_decoder(MockPngDecoderConfig::default());

    // --- Stage 1: Early schema validation (ParamParseError) ---
    let jpeg_enc = set.encoder_for(ImageFormat::Jpeg).unwrap();
    assert_eq!(
        jpeg_enc.dyn_encode_params_from_map(&ParamMap::new().with("subsampling", "4:1:1")),
        Err(ParamParseError::InvalidEnumVariant {
            key: "subsampling".into(),
            value: "4:1:1".into(),
            allowed: &["4:4:4", "4:2:2", "4:2:0"],
        })
    );
    let jpeg_dec = set.decoder_for(ImageFormat::Jpeg).unwrap();
    assert!(matches!(
        jpeg_dec.dyn_decode_params_from_map(&ParamMap::new().with("max_megapixels", -5.0)),
        Err(ParamParseError::OutOfRange { ref key, .. }) if key.as_ref() == "max_megapixels"
    ));

    // --- Stage 2: Mid application validation (EncodeParamsError / DecodeParamsError) ---
    // Encode: JPEG custom params passed to PNG encoder under Strict fails at apply time
    let jpeg_params = jpeg_enc
        .dyn_encode_params_from_map(&ParamMap::new().with("progressive", true))
        .unwrap();
    let png_apply_err = set
        .encode_job_with_params(ImageFormat::Png, &jpeg_params)
        .unwrap_err();
    assert!(matches!(
        find_cause::<EncodeParamsError>(&png_apply_err),
        Some(EncodeParamsError::Custom(CustomParamsError::ForeignType {
            actual_type: "test::JpegCustomParams",
        }))
    ));

    // Decode: JPEG custom decode params passed to PNG decoder via CodecSet::decode_job_with:
    // Under Strict (default), dyn_job_with returns a deferred FailedDecodeJobShim whose
    // setters are no-ops and ALL 11 execution methods deterministically return DecodeParamsError!
    let jpeg_dec_params = jpeg_dec
        .dyn_decode_params_from_map(
            &ParamMap::new()
                .with("prefer_streaming", true)
                .with("strictness", "permissive")
                .with("max_megapixels", 16.0),
        )
        .unwrap();
    assert!(!jpeg_dec_params.is_empty());
    assert_eq!(jpeg_dec_params.conflict_policy(), ConflictPolicy::Strict);

    // Concrete try_with_params rejects immediately
    let direct_err = MockPngDecoderConfig::default()
        .try_with_params(&jpeg_dec_params)
        .unwrap_err();
    assert_eq!(
        direct_err,
        DecodeParamsError::Custom(CustomParamsError::ForeignType {
            actual_type: "test::JpegDecodeCustomParams",
        })
    );

    // Erased CodecSet::decode_job_with defers failure cleanly across all setters & executors
    let expected_err = DecodeParamsError::Custom(CustomParamsError::ForeignType {
        actual_type: "test::JpegDecodeCustomParams",
    });

    // Check non-consuming methods + setters on a single FailedDecodeJobShim
    let mut deferred = set
        .decode_job_with(ImageFormat::Png, &jpeg_dec_params)
        .unwrap();
    deferred.set_limits(ResourceLimits::none());
    deferred.set_orientation(OrientationHint::Correct);
    deferred.set_crop_hint(zencodec::PixelRect::new(0, 0, 1, 1));
    deferred.set_start_frame_index(1);
    deferred.set_extract_gain_map(true);
    deferred.set_gain_map_render(GainMapRender::BaseOnly);
    assert!(
        deferred
            .try_set_policy(zencodec::decode::DecodePolicy::none())
            .is_ok()
    );
    assert!(deferred.extensions().is_none());
    assert!(deferred.extensions_mut().is_none());

    assert_eq!(
        deferred
            .probe(b"png")
            .unwrap_err()
            .downcast_ref::<DecodeParamsError>(),
        Some(&expected_err)
    );
    assert_eq!(
        deferred
            .probe_full(b"png")
            .unwrap_err()
            .downcast_ref::<DecodeParamsError>(),
        Some(&expected_err)
    );
    assert_eq!(
        deferred
            .inventory(b"png")
            .unwrap_err()
            .downcast_ref::<DecodeParamsError>(),
        Some(&expected_err)
    );
    assert_eq!(
        deferred
            .output_info(b"png")
            .unwrap_err()
            .downcast_ref::<DecodeParamsError>(),
        Some(&expected_err)
    );
    assert_eq!(
        deferred
            .into_decoder(Cow::Borrowed(b"png"), &[])
            .unwrap_err()
            .downcast_ref::<DecodeParamsError>(),
        Some(&expected_err)
    );

    // Check remaining consuming execution methods on FailedDecodeJobShim
    let mut sink = DummySink;
    assert_eq!(
        set.decode_job_with(ImageFormat::Png, &jpeg_dec_params)
            .unwrap()
            .push_decode(Cow::Borrowed(b"png"), &mut sink, &[])
            .unwrap_err()
            .downcast_ref::<DecodeParamsError>(),
        Some(&expected_err)
    );
    assert_eq!(
        set.decode_job_with(ImageFormat::Png, &jpeg_dec_params)
            .unwrap()
            .into_streaming_decoder(Cow::Borrowed(b"png"), &[])
            .unwrap_err()
            .downcast_ref::<DecodeParamsError>(),
        Some(&expected_err)
    );
    assert_eq!(
        set.decode_job_with(ImageFormat::Png, &jpeg_dec_params)
            .unwrap()
            .into_animation_frame_decoder(Cow::Borrowed(b"png"), &[])
            .unwrap_err()
            .downcast_ref::<DecodeParamsError>(),
        Some(&expected_err)
    );
    let inc_err = set
        .decode_job_with(ImageFormat::Png, &jpeg_dec_params)
        .unwrap()
        .into_incremental_decoder(&[])
        .err()
        .expect("expected deferred DecodeParamsError");
    assert_eq!(
        inc_err.downcast_ref::<DecodeParamsError>(),
        Some(&expected_err)
    );

    let ctrl_err = set
        .decode_job_with(ImageFormat::Png, &jpeg_dec_params)
        .unwrap()
        .into_controlled_decoder(
            &[],
            zencodec::storage::StorageBudget::new(usize::MAX, usize::MAX),
        )
        .err()
        .expect("expected deferred DecodeParamsError");
    assert_eq!(
        ctrl_err.downcast_ref::<DecodeParamsError>(),
        Some(&expected_err)
    );
    let mut src = DummySource;
    assert_eq!(
        set.decode_job_with(ImageFormat::Png, &jpeg_dec_params)
            .unwrap()
            .push_decoder_from_source(&mut src, &mut sink, &[])
            .unwrap_err()
            .downcast_ref::<DecodeParamsError>(),
        Some(&expected_err)
    );

    // Under PreferStandard (or SnapToSupported), foreign JPEG decode custom params are
    // cleanly skipped on PNG while standard prefer_streaming still applies!
    for policy in [
        ConflictPolicy::PreferStandard,
        ConflictPolicy::SnapToSupported,
    ] {
        let relaxed_dp = jpeg_dec_params.clone().with_conflict_policy(policy);
        let job = set.decode_job_with(ImageFormat::Png, &relaxed_dp).unwrap();
        assert_eq!(
            job.extensions().unwrap().downcast_ref::<Option<bool>>(),
            Some(&Some(true))
        );
        let out = job
            .into_decoder(Cow::Borrowed(b"png"), &[])
            .unwrap()
            .decode()
            .unwrap();
        assert_eq!(out.info().format, ImageFormat::Png);
    }

    // --- Stage 3: Late execution-time failures (pixel format / bitstream dimensions) ---
    // Encode: subsampling = "4:2:0" succeeds on RGB8, fails late on GRAY8 at encode(pixels)
    let sub420 = jpeg_enc
        .dyn_encode_params_from_map(&ParamMap::new().with("subsampling", "4:2:0"))
        .unwrap();
    let rgb_pixels = PixelBuf::new(4, 4, FMT_RGB8).unwrap();
    let gray_pixels = PixelBuf::new(4, 4, FMT_GRAY8).unwrap();
    assert!(
        set.encode_with_params(ImageFormat::Jpeg, &sub420, rgb_pixels.as_view())
            .is_ok()
    );
    let late_enc_err = set
        .encode_with_params(ImageFormat::Jpeg, &sub420, gray_pixels.as_view())
        .unwrap_err();
    assert_eq!(
        find_cause::<UnsupportedOperation>(&late_enc_err),
        Some(&UnsupportedOperation::PixelFormat)
    );

    // Decode: max_megapixels = 16.0 succeeds on 12 MP bitstream, fails late on 24 MP bitstream at decoder(bytes)
    let ok_job = set
        .decode_job_with(ImageFormat::Jpeg, &jpeg_dec_params)
        .unwrap();
    assert!(ok_job.into_decoder(Cow::Borrowed(&[12u8]), &[]).is_ok());

    let fail_job = set
        .decode_job_with(ImageFormat::Jpeg, &jpeg_dec_params)
        .unwrap();
    let late_dec_err = fail_job
        .into_decoder(Cow::Borrowed(&[24u8]), &[])
        .unwrap_err();
    assert_eq!(
        late_dec_err.downcast_ref::<UnsupportedOperation>(),
        Some(&UnsupportedOperation::DecodePolicy)
    );
}

// ===========================================================================
// Tests: Multi-layer parameter merging (ParamMap, EncodeParams, DecodeParams,
// ParamValue::None, CustomCodecParams::merge_override)
// ===========================================================================

#[test]
fn multi_layer_param_map_and_typed_params_merging() {
    // 1. ParamValue::None accessors, Display, validation & unknown-key rejection
    assert!(ParamValue::None.is_none());
    assert!(!ParamValue::None.is_some());
    assert_eq!(ParamValue::None.type_name(), "none");
    assert_eq!(format!("{}", ParamValue::None), "none");
    assert!(!ParamValue::Bool(true).is_none());
    assert!(ParamValue::Bool(true).is_some());

    // Valid key with ParamValue::None passes schema validation & acts as unset no-op
    let unset_known = ParamMap::new()
        .with("quality", ParamValue::None)
        .with("jpeg.subsampling", ParamValue::None)
        .with("progressive", ParamValue::None);
    let jpeg_cfg = MockJpegEncoderConfig::default();
    let resolved_unset = jpeg_cfg.encode_params_from_map(&unset_known).unwrap();
    assert!(resolved_unset.is_empty());

    // Unknown key with ParamValue::None MUST still fail with UnknownKey!
    let unset_unknown = ParamMap::new().with("bogus", ParamValue::None);
    assert_eq!(
        jpeg_cfg.encode_params_from_map(&unset_unknown),
        Err(ParamParseError::UnknownKey {
            key: "bogus".into(),
            known_keys: vec!["progressive", "subsampling", "restart_interval"],
        })
    );
    let unset_ns_unknown = ParamMap::new().with("jpeg.bogus", ParamValue::None);
    assert_eq!(
        jpeg_cfg.encode_params_from_map(&unset_ns_unknown),
        Err(ParamParseError::UnknownKey {
            key: "bogus".into(),
            known_keys: vec!["progressive", "subsampling", "restart_interval"],
        })
    );

    // Same for decode
    let jpeg_dec = MockJpegDecoderConfig::default();
    let dec_unset = ParamMap::new()
        .with("orientation", ParamValue::None)
        .with("jpeg.strictness", ParamValue::None);
    assert!(
        jpeg_dec
            .decode_params_from_map(&dec_unset)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        jpeg_dec.decode_params_from_map(&ParamMap::new().with("bogus", ParamValue::None)),
        Err(ParamParseError::UnknownKey {
            key: "bogus".into(),
            known_keys: vec!["strictness", "max_megapixels"],
        })
    );

    // 2. ParamMap::merged_with: fidelity group replacement (lossless -> quality & back)
    let base_lossless = ParamMap::new()
        .with("lossless", true)
        .with("effort", 0.5)
        .with("jpg.subsampling", "4:2:0");
    let req_override = ParamMap::new()
        .with_namespace_policy(NamespacePolicy::IgnoreForeign)
        .with("quality", 85.0)
        .with("generic_effort", 4)
        .with("jpeg.subsampling", "4:4:4");

    let merged = base_lossless.merged_with(&req_override);
    assert_eq!(merged.namespace_policy(), NamespacePolicy::IgnoreForeign);
    assert!(!merged.contains_key("lossless"));
    assert_eq!(merged.get_f64("quality"), Some(85.0));
    assert!(!merged.contains_key("effort"));
    assert_eq!(merged.get_i64("generic_effort"), Some(4));
    // Canonical jpg. <-> jpeg. collision removed jpg.subsampling cleanly!
    assert!(!merged.contains_key("jpg.subsampling"));
    assert_eq!(merged.get_str("jpeg.subsampling"), Some("4:4:4"));

    // Merged map splits without any ConflictingKeys or duplicate alias errors!
    let split = EncodeParams::split_param_map_for_schema(
        &merged,
        Some(ImageFormat::Jpeg),
        &JPEG_ENC_SCHEMA,
    )
    .unwrap();
    assert_eq!(
        split.standard().fidelity(),
        Some(Fidelity::codec_quality(85.0))
    );
    assert_eq!(split.standard().generic_effort(), Some(4));
    assert_eq!(split.standard().effort(), None);
    assert_eq!(split.custom().get_str("subsampling"), Some("4:4:4"));

    // lossless = false clears earlier lossless=true/fidelity="lossless" while keeping lossy target in overrides
    let m_lossy = ParamMap::new().with("fidelity", "lossless").merged_with(
        &ParamMap::new()
            .with("lossless", false)
            .with("approx_ssim2", 82.0),
    );
    assert!(!m_lossy.contains_key("fidelity"));
    assert_eq!(m_lossy.get_bool("lossless"), Some(false));
    assert_eq!(m_lossy.get_f64("approx_ssim2"), Some(82.0));
    let split_lossy = EncodeParams::split_param_map(&m_lossy, None).unwrap();
    assert_eq!(
        split_lossy.standard().fidelity(),
        Some(Fidelity::ssim2(82.0))
    );

    // ParamValue::None removes key and clears mutually-exclusive group peers at same scope
    let m_cleared = ParamMap::new()
        .with("lossless", true)
        .with("effort", 0.9)
        .with("jpeg.subsampling", "4:2:0")
        .merged_with(
            &ParamMap::new()
                .with("quality", ParamValue::None)
                .with("generic_effort", ParamValue::None)
                .with("jpg.subsampling", ParamValue::None),
        );
    assert!(m_cleared.is_empty());

    // Decode gain-map mutual exclusion on merge
    let gm_base = ParamMap::new()
        .with("gain_map_render", "reconstruct_hdr")
        .with("gain_map_target_headroom", 2.5);
    let gm_to_base = gm_base.merged_with(&ParamMap::new().with("gain_map_render", "base_only"));
    assert_eq!(gm_to_base.get_str("gain_map_render"), Some("base_only"));
    assert!(!gm_to_base.contains_key("gain_map_target_headroom"));

    let gm_back_to_hdr =
        gm_to_base.merged_with(&ParamMap::new().with("gain_map_target_headroom", 3.0));
    assert!(!gm_back_to_hdr.contains_key("gain_map_render"));
    assert_eq!(
        gm_back_to_hdr.get_f64("gain_map_target_headroom"),
        Some(3.0)
    );

    // namespace_policy monotone merge: IgnoreForeign preserved even when override is RejectForeign
    let m_pol = ParamMap::new()
        .with_namespace_policy(NamespacePolicy::IgnoreForeign)
        .merged_with(&ParamMap::new().with("quality", 80));
    assert_eq!(m_pol.namespace_policy(), NamespacePolicy::IgnoreForeign);

    // 3. EncodeParams::merged_with + CustomCodecParams::merge_override (field-level merge!)
    let enc_base = EncodeParams::new()
        .with_fidelity(Fidelity::Lossless)
        .with_effort(Effort::Fixed(0.5))
        .with_custom(JpegCustomParams {
            progressive: Some(true),
            subsampling: Some(Cow::Borrowed("4:2:0")),
            restart_interval: Some(16),
        });
    let enc_over = EncodeParams::new()
        .with_fidelity(Fidelity::codec_quality(88.0))
        .with_generic_effort(5)
        .with_conflict_policy(ConflictPolicy::PreferStandard)
        .with_custom(JpegCustomParams {
            progressive: None,
            subsampling: Some(Cow::Borrowed("4:4:4")),
            restart_interval: None,
        });
    let enc_merged = enc_base.merged_with(&enc_over);
    assert_eq!(enc_merged.fidelity(), Some(Fidelity::codec_quality(88.0)));
    assert_eq!(enc_merged.effort(), None);
    assert_eq!(enc_merged.generic_effort(), Some(5));
    assert_eq!(enc_merged.conflict_policy(), ConflictPolicy::PreferStandard);
    // Field-level merge preserved progressive=Some(true) and restart_interval=Some(16), updated subsampling!
    assert_eq!(
        enc_merged.custom_as::<JpegCustomParams>(),
        Some(&JpegCustomParams {
            progressive: Some(true),
            subsampling: Some(Cow::Borrowed("4:4:4")),
            restart_interval: Some(16),
        })
    );

    // Wholesale replacement fallback when merge_override returns None (different or non-merging type)
    let jxl_base = EncodeParams::new().with_custom(JxlCustomParams {
        epf: 1,
        ..Default::default()
    });
    let jxl_over = EncodeParams::new().with_custom(JxlCustomParams {
        epf: 3,
        modular: true,
        ..Default::default()
    });
    let jxl_merged = jxl_base.merged_with(&jxl_over);
    assert_eq!(
        jxl_merged.custom_as::<JxlCustomParams>(),
        Some(&JxlCustomParams {
            epf: 3,
            modular: true,
            ..Default::default()
        })
    );

    // 4. DecodeParams::merged_with + CustomCodecParams::merge_override + PartialEq via dyn_eq
    let dec_base = DecodeParams::new()
        .with_prefer_streaming(true)
        .with_orientation(OrientationHint::Preserve)
        .with_custom(JpegDecodeCustomParams {
            strictness: Some(String::from("balanced")),
            max_megapixels: Some(50.0),
        });
    let dec_over = DecodeParams::new()
        .with_orientation(OrientationHint::Correct)
        .with_conflict_policy(ConflictPolicy::SnapToSupported)
        .with_custom(JpegDecodeCustomParams {
            strictness: None,
            max_megapixels: Some(12.0),
        });
    let dec_merged = dec_base.merged_with(&dec_over);
    assert_eq!(dec_merged.prefer_streaming(), Some(true));
    assert_eq!(dec_merged.orientation(), Some(OrientationHint::Correct));
    assert_eq!(
        dec_merged.conflict_policy(),
        ConflictPolicy::SnapToSupported
    );
    assert_eq!(
        dec_merged.custom_as::<JpegDecodeCustomParams>(),
        Some(&JpegDecodeCustomParams {
            strictness: Some(String::from("balanced")),
            max_megapixels: Some(12.0),
        })
    );
    let dec_expected = DecodeParams::new()
        .with_prefer_streaming(true)
        .with_orientation(OrientationHint::Correct)
        .with_conflict_policy(ConflictPolicy::SnapToSupported)
        .with_custom(JpegDecodeCustomParams {
            strictness: Some(String::from("balanced")),
            max_megapixels: Some(12.0),
        });
    assert_eq!(dec_merged, dec_expected);
}

#[test]
fn param_descriptor_metadata_const_accessors() {
    const DESC: ParamDescriptor =
        ParamDescriptor::int("restart_interval", 0, 65535, "MCU interval")
            .with_default_int(0)
            .with_unit("MCU")
            .with_section("Advanced")
            .with_step(1.0);
    assert_eq!(DESC.unit(), "MCU");
    assert_eq!(DESC.section(), "Advanced");
    assert_eq!(DESC.step(), Some(1.0));

    const BARE: ParamDescriptor = ParamDescriptor::bool("flag", "Flag");
    assert_eq!(BARE.unit(), "");
    assert_eq!(BARE.section(), "");
    assert_eq!(BARE.step(), None);
}

// ===========================================================================
// Tests: Optional `zennode-01` zero-drift schema sync & NodeInstance bridge
// ===========================================================================

#[cfg(feature = "zennode-01")]
mod zennode_sync_tests {
    use super::*;
    use zencodec::params::{SchemaSyncError, verify_zennode_schema_sync};

    static SUBSAMPLING_VARIANTS: [zennode_01::EnumVariant; 3] = [
        zennode_01::EnumVariant {
            name: "4:4:4",
            label: "4:4:4",
            description: "No chroma subsampling",
        },
        zennode_01::EnumVariant {
            name: "4:2:2",
            label: "4:2:2",
            description: "Horizontal 2x subsampling",
        },
        zennode_01::EnumVariant {
            name: "4:2:0",
            label: "4:2:0",
            description: "2x2 chroma subsampling",
        },
    ];

    const fn make_param(
        name: &'static str,
        kind: zennode_01::ParamKind,
        optional: bool,
    ) -> zennode_01::ParamDesc {
        zennode_01::ParamDesc {
            name,
            label: name,
            description: name,
            kind,
            unit: "",
            section: "Main",
            slider: zennode_01::SliderMapping::Linear,
            kv_keys: &[],
            since_version: 1,
            visible_when: "",
            optional,
            json_name: "",
            json_aliases: &[],
        }
    }

    static ENCODE_JPEG_PARAMS: [zennode_01::ParamDesc; 5] = [
        make_param(
            "quality",
            zennode_01::ParamKind::Float {
                min: 0.0,
                max: 100.0,
                default: 85.0,
                identity: 85.0,
                step: 1.0,
            },
            true,
        ),
        make_param(
            "effort",
            zennode_01::ParamKind::Float {
                min: 0.0,
                max: 1.0,
                default: 0.5,
                identity: 0.5,
                step: 0.1,
            },
            true,
        ),
        make_param(
            "progressive",
            zennode_01::ParamKind::Bool { default: true },
            false,
        ),
        make_param(
            "subsampling",
            zennode_01::ParamKind::Enum {
                variants: &SUBSAMPLING_VARIANTS,
                default: "4:2:0",
            },
            false,
        ),
        make_param(
            "restart_interval",
            zennode_01::ParamKind::U32 {
                min: 0,
                max: 65535,
                default: 0,
            },
            true,
        ),
    ];

    const fn make_node_schema(params: &'static [zennode_01::ParamDesc]) -> zennode_01::NodeSchema {
        zennode_01::NodeSchema {
            id: "zenjpeg.encode",
            label: "Encode JPEG",
            description: "Encode pixels to JPEG",
            group: zennode_01::NodeGroup::Encode,
            role: zennode_01::NodeRole::Encode,
            params,
            tags: &["jpeg", "encode"],
            coalesce: None,
            format: zennode_01::FormatHint {
                preferred: zennode_01::PixelFormatPreference::Any,
                alpha: zennode_01::AlphaHandling::Process,
                changes_dimensions: false,
                is_neighborhood: false,
            },
            version: 1,
            compat_version: 1,
            json_key: "encode_jpeg",
            deny_unknown_fields: true,
            inputs: &[],
        }
    }

    static ENCODE_JPEG_NODE_SCHEMA: zennode_01::NodeSchema = make_node_schema(&ENCODE_JPEG_PARAMS);

    #[derive(Clone, Debug)]
    struct EncodeJpegNode {
        quality: Option<f32>,
        effort: Option<f32>,
        progressive: bool,
        subsampling: String,
        restart_interval: Option<u32>,
    }

    impl zennode_01::NodeInstance for EncodeJpegNode {
        fn schema(&self) -> &'static zennode_01::NodeSchema {
            &ENCODE_JPEG_NODE_SCHEMA
        }

        fn to_params(&self) -> zennode_01::ParamMap {
            let mut m = zennode_01::ParamMap::new();
            m.insert(
                String::from("quality"),
                self.quality
                    .map_or(zennode_01::ParamValue::None, zennode_01::ParamValue::F32),
            );
            m.insert(
                String::from("effort"),
                self.effort
                    .map_or(zennode_01::ParamValue::None, zennode_01::ParamValue::F32),
            );
            m.insert(
                String::from("progressive"),
                zennode_01::ParamValue::Bool(self.progressive),
            );
            m.insert(
                String::from("subsampling"),
                zennode_01::ParamValue::Enum(self.subsampling.clone()),
            );
            m.insert(
                String::from("restart_interval"),
                self.restart_interval
                    .map_or(zennode_01::ParamValue::None, zennode_01::ParamValue::U32),
            );
            m
        }

        fn get_param(&self, name: &str) -> Option<zennode_01::ParamValue> {
            self.to_params().remove(name)
        }

        fn set_param(&mut self, name: &str, value: zennode_01::ParamValue) -> bool {
            match (name, value) {
                ("quality", zennode_01::ParamValue::F32(v)) => {
                    self.quality = Some(v);
                    true
                }
                ("progressive", zennode_01::ParamValue::Bool(v)) => {
                    self.progressive = v;
                    true
                }
                _ => false,
            }
        }

        fn as_any(&self) -> &dyn Any {
            self
        }

        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }

        fn clone_boxed(&self) -> Box<dyn zennode_01::NodeInstance> {
            Box::new(self.clone())
        }
    }

    #[test]
    fn zennode_value_conversions_bounds_and_unsupported_variants() {
        assert_eq!(
            ParamValue::try_from_zennode(&zennode_01::ParamValue::None),
            Ok(ParamValue::None)
        );
        assert_eq!(
            ParamValue::try_from_zennode(&zennode_01::ParamValue::Bool(true)),
            Ok(ParamValue::Bool(true))
        );
        assert_eq!(
            ParamValue::try_from_zennode(&zennode_01::ParamValue::I32(-42)),
            Ok(ParamValue::Int(-42))
        );
        assert_eq!(
            ParamValue::try_from_zennode(&zennode_01::ParamValue::U32(u32::MAX)),
            Ok(ParamValue::Int(i64::from(u32::MAX)))
        );
        assert_eq!(
            ParamValue::try_from_zennode(&zennode_01::ParamValue::F32(1.5)),
            Ok(ParamValue::Float(1.5))
        );
        assert_eq!(
            ParamValue::try_from_zennode(&zennode_01::ParamValue::Enum(String::from("4:4:4"))),
            Ok(ParamValue::from("4:4:4"))
        );
        assert!(ParamValue::try_from_zennode(&zennode_01::ParamValue::F32(f32::NAN)).is_err());
        assert!(
            ParamValue::try_from_zennode(&zennode_01::ParamValue::F32Array(vec![1.0])).is_err()
        );
        assert!(ParamValue::try_from_zennode(&zennode_01::ParamValue::Color([1.0; 4])).is_err());
        assert!(
            ParamValue::try_from_zennode(&zennode_01::ParamValue::Json(String::from("{}")))
                .is_err()
        );

        // Round-trip try_to_zennode with checked i32/u32/f32 bounds
        assert_eq!(
            ParamValue::None.try_to_zennode(),
            Ok(zennode_01::ParamValue::None)
        );
        assert_eq!(
            ParamValue::Int(-5).try_to_zennode(),
            Ok(zennode_01::ParamValue::I32(-5))
        );
        assert_eq!(
            ParamValue::Int(i64::from(u32::MAX)).try_to_zennode(),
            Ok(zennode_01::ParamValue::U32(u32::MAX))
        );
        assert!(ParamValue::Int(i64::MAX).try_to_zennode().is_err());
        assert!(ParamValue::Int(i64::MIN).try_to_zennode().is_err());
        assert!(ParamValue::Float(f64::NAN).try_to_zennode().is_err());
        assert!(ParamValue::Float(f64::MAX).try_to_zennode().is_err());
    }

    #[test]
    fn zennode_schema_sync_passes_on_aligned_and_catches_all_drift_kinds() {
        // Aligned schema passes!
        verify_zennode_schema_sync(
            &JPEG_ENC_SCHEMA,
            EncodeParams::standard_param_schema(),
            &ENCODE_JPEG_NODE_SCHEMA,
        )
        .expect("aligned EncodeJpegNode schema must pass zero-drift verification");

        // 1. MissingInCodecSchema
        static MISSING_PARAMS: [zennode_01::ParamDesc; 1] = [make_param(
            "phantom_knob",
            zennode_01::ParamKind::Bool { default: false },
            false,
        )];
        let missing_schema = make_node_schema(&MISSING_PARAMS);
        assert_eq!(
            verify_zennode_schema_sync(
                &JPEG_ENC_SCHEMA,
                EncodeParams::standard_param_schema(),
                &missing_schema,
            ),
            Err(SchemaSyncError::MissingInCodecSchema {
                node_id: "zenjpeg.encode",
                param: "phantom_knob",
            })
        );

        // 2. KindMismatch (progressive bool declared as int in node)
        static KIND_PARAMS: [zennode_01::ParamDesc; 1] = [make_param(
            "progressive",
            zennode_01::ParamKind::Int {
                min: 0,
                max: 1,
                default: 1,
            },
            false,
        )];
        let kind_schema = make_node_schema(&KIND_PARAMS);
        assert_eq!(
            verify_zennode_schema_sync(
                &JPEG_ENC_SCHEMA,
                EncodeParams::standard_param_schema(),
                &kind_schema,
            ),
            Err(SchemaSyncError::KindMismatch {
                node_id: "zenjpeg.encode",
                param: "progressive",
                codec_kind: "bool",
                node_kind: "int",
            })
        );

        // 3. BoundsMismatch on custom param (restart_interval max drifted from 65535 -> 1024)
        static BOUNDS_PARAMS: [zennode_01::ParamDesc; 1] = [make_param(
            "restart_interval",
            zennode_01::ParamKind::U32 {
                min: 0,
                max: 1024,
                default: 0,
            },
            false,
        )];
        let bounds_schema = make_node_schema(&BOUNDS_PARAMS);
        assert!(matches!(
            verify_zennode_schema_sync(
                &JPEG_ENC_SCHEMA,
                EncodeParams::standard_param_schema(),
                &bounds_schema,
            ),
            Err(SchemaSyncError::BoundsMismatch {
                node_id: "zenjpeg.encode",
                param: "restart_interval",
                ..
            })
        ));

        // 4. BoundsMismatch on standard param (effort min < 0.0)
        static STD_BOUNDS_PARAMS: [zennode_01::ParamDesc; 1] = [make_param(
            "effort",
            zennode_01::ParamKind::Float {
                min: -1.0,
                max: 1.0,
                default: 0.5,
                identity: 0.5,
                step: 0.1,
            },
            false,
        )];
        let std_bounds_schema = make_node_schema(&STD_BOUNDS_PARAMS);
        assert!(matches!(
            verify_zennode_schema_sync(
                &JPEG_ENC_SCHEMA,
                EncodeParams::standard_param_schema(),
                &std_bounds_schema,
            ),
            Err(SchemaSyncError::BoundsMismatch {
                node_id: "zenjpeg.encode",
                param: "effort",
                ..
            })
        ));

        // 5. EnumVariantsMismatch (missing "4:2:2")
        static BAD_ENUM_VARIANTS: [zennode_01::EnumVariant; 2] = [
            zennode_01::EnumVariant {
                name: "4:4:4",
                label: "4:4:4",
                description: "",
            },
            zennode_01::EnumVariant {
                name: "4:2:0",
                label: "4:2:0",
                description: "",
            },
        ];
        static ENUM_PARAMS: [zennode_01::ParamDesc; 1] = [make_param(
            "subsampling",
            zennode_01::ParamKind::Enum {
                variants: &BAD_ENUM_VARIANTS,
                default: "4:2:0",
            },
            false,
        )];
        let enum_schema = make_node_schema(&ENUM_PARAMS);
        assert!(matches!(
            verify_zennode_schema_sync(
                &JPEG_ENC_SCHEMA,
                EncodeParams::standard_param_schema(),
                &enum_schema,
            ),
            Err(SchemaSyncError::EnumVariantsMismatch {
                node_id: "zenjpeg.encode",
                param: "subsampling",
                ..
            })
        ));
    }

    #[test]
    fn zennode_instance_to_param_map_to_codec_set_encode_pipeline() {
        let set = CodecSet::new().with_encoder(MockJpegEncoderConfig::default());
        let jpeg_dyn = set.encoder_for(ImageFormat::Jpeg).unwrap();

        // Sync check against the registered DynEncoderConfig's schema!
        verify_zennode_schema_sync(
            jpeg_dyn.dyn_custom_param_schema(),
            EncodeParams::standard_param_schema(),
            &ENCODE_JPEG_NODE_SCHEMA,
        )
        .unwrap();

        // NodeInstance with optional `effort: None` -> ParamValue::None (handled as unset!)
        let node = EncodeJpegNode {
            quality: Some(92.0),
            effort: None,
            progressive: true,
            subsampling: String::from("4:4:4"),
            restart_interval: Some(32),
        };

        let map = ParamMap::from_zennode_instance(&node).unwrap();
        assert_eq!(map.get("effort"), Some(&ParamValue::None));
        let params = jpeg_dyn.dyn_encode_params_from_map(&map).unwrap();
        assert_eq!(params.fidelity(), Some(Fidelity::codec_quality(92.0)));
        assert_eq!(params.effort(), None);

        let pixels = PixelBuf::new(4, 4, FMT_RGB8).unwrap();
        let out = set
            .encode_with_params(ImageFormat::Jpeg, &params, pixels.as_view())
            .unwrap();
        assert_eq!(
            core::str::from_utf8(out.data()).unwrap(),
            "jpeg:prog=true;sub=4:4:4;ri=32"
        );
    }
}
