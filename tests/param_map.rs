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

use zencodec::decode::{DecodeParams, GainMapRender};
use zencodec::encode::{
    BoxedError, ConflictPolicy, CustomCodecParams, CustomParamsError, DecodeComplexity,
    DynEncodeJob, DynEncoderConfig, Effort, EncodeCapabilities, EncodeDeclaration, EncodeJob,
    EncodeOutput, EncodeParams, EncodeParamsError, Encoder, EncoderConfig, Fidelity,
    OperatingPoint, ParamDescriptor, ParamKind, ParamMap, ParamParseError, ParamScalar, ParamValue,
    ResolutionAdjustment, ResolutionAxis, Unsupported, custom_params_eq,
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

#[derive(Clone, Debug)]
struct MockWebpEncoderConfig {
    fidelity: Fidelity,
    custom: WebpCustomParams,
}

impl Default for MockWebpEncoderConfig {
    fn default() -> Self {
        Self {
            fidelity: Fidelity::codec_quality(75.0),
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

    fn with_fidelity(mut self, fidelity: Fidelity) -> Self {
        self.fidelity = fidelity;
        self
    }

    fn resolved_target_fidelity(&self) -> Option<Fidelity> {
        Some(self.fidelity)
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

    // lossless=false rejected
    assert!(matches!(
        EncodeParams::split_param_map(&ParamMap::new().with("lossless", false), None),
        Err(ParamParseError::InvalidValue { ref key, .. }) if key.as_ref() == "lossless"
    ));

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
