//! Dynamic parameter maps and static schema introspection for codec configuration.
//!
//! This module provides a `no_std + alloc`, zero-dependency representation for
//! dynamic key-value parameter bags ([`ParamMap`] / [`ParamValue`]), `const`-constructible
//! static parameter schemas ([`ParamDescriptor`] / [`ParamKind`] / [`ParamScalar`]),
//! and structured validation errors ([`ParamParseError`]).
//!
//! # Two-layer parsing
//!
//! 1. **Standard & format-namespaced split** ([`EncodeParams::split_param_map`],
//!    [`DecodeParams::from_param_map`]): extracts codec-agnostic standard keys
//!    (`quality`, `lossless`, `approx_zensim_a`, `effort`, `decode_complexity`,
//!    `conflict_policy`, etc.), strips matching `"<fmt>.<subkey>"` namespaces for
//!    the target [`ImageFormat`], and enforces [`ConflictPolicy`] on foreign
//!    format namespaces (rejecting under `Strict`/`PreferCustom`, skipping and
//!    reporting under `PreferStandard`/`SnapToSupported`).
//! 2. **Codec-specific custom schema validation**
//!    ([`EncoderConfig::custom_param_schema`](crate::encode::EncoderConfig::custom_param_schema),
//!    [`EncoderConfig::parse_custom_params`](crate::encode::EncoderConfig::parse_custom_params)):
//!    validates every remaining custom key strictly against the codec's static
//!    `&'static [ParamDescriptor]` schema, rejecting typos, wrong types,
//!    out-of-range values, and unknown enum variants before any encoder is
//!    constructed.

use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use crate::decode_complexity::DecodeComplexity;
use crate::effort::Effort;
use crate::error::{CategorizedError, ErrorCategory, InvalidKind, RequestError};
use crate::fidelity::Fidelity;
use crate::format::ImageFormat;
use crate::gainmap::GainMapRender;
use crate::operating_point::ConflictPolicy;
use crate::orientation::{Orientation, OrientationHint};
use crate::traits::{DecodeParams, EncodeParams};

// ===========================================================================
// ParamValue & ParamScalar
// ===========================================================================

/// Dynamic value stored in a [`ParamMap`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum ParamValue {
    /// Boolean flag.
    Bool(bool),
    /// Signed 64-bit integer.
    Int(i64),
    /// 64-bit IEEE-754 floating-point number.
    Float(f64),
    /// Static or owned UTF-8 string (also used for enum variant names).
    Str(Cow<'static, str>),
}

impl ParamValue {
    /// Short lowercase type name (`"bool"`, `"int"`, `"float"`, or `"str"`).
    #[inline]
    #[must_use]
    pub const fn type_name(&self) -> &'static str {
        match self {
            Self::Bool(_) => "bool",
            Self::Int(_) => "int",
            Self::Float(_) => "float",
            Self::Str(_) => "str",
        }
    }

    /// Extract the boolean value if this is [`ParamValue::Bool`].
    #[inline]
    #[must_use]
    pub const fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(v) => Some(*v),
            _ => None,
        }
    }

    /// Extract the integer value if this is [`ParamValue::Int`].
    #[inline]
    #[must_use]
    pub const fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(v) => Some(*v),
            _ => None,
        }
    }

    /// Extract a finite floating-point value from [`ParamValue::Float`] or
    /// widened from [`ParamValue::Int`].
    ///
    /// Returns `None` for non-numeric variants and for `NaN` / infinite floats.
    #[inline]
    #[must_use]
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Float(v) if v.is_finite() => Some(*v),
            Self::Int(i) => Some(*i as f64),
            _ => None,
        }
    }

    /// Extract the string slice if this is [`ParamValue::Str`].
    #[inline]
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_ref()),
            _ => None,
        }
    }
}

impl fmt::Display for ParamValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bool(v) => write!(f, "{v}"),
            Self::Int(v) => write!(f, "{v}"),
            Self::Float(v) => write!(f, "{v}"),
            Self::Str(v) => write!(f, "{v:?}"),
        }
    }
}

impl From<bool> for ParamValue {
    #[inline]
    fn from(v: bool) -> Self {
        Self::Bool(v)
    }
}

impl From<i32> for ParamValue {
    #[inline]
    fn from(v: i32) -> Self {
        Self::Int(i64::from(v))
    }
}

impl From<i64> for ParamValue {
    #[inline]
    fn from(v: i64) -> Self {
        Self::Int(v)
    }
}

impl From<u32> for ParamValue {
    #[inline]
    fn from(v: u32) -> Self {
        Self::Int(i64::from(v))
    }
}

impl From<f32> for ParamValue {
    #[inline]
    fn from(v: f32) -> Self {
        Self::Float(f64::from(v))
    }
}

impl From<f64> for ParamValue {
    #[inline]
    fn from(v: f64) -> Self {
        Self::Float(v)
    }
}

impl From<&'static str> for ParamValue {
    #[inline]
    fn from(v: &'static str) -> Self {
        Self::Str(Cow::Borrowed(v))
    }
}

impl From<String> for ParamValue {
    #[inline]
    fn from(v: String) -> Self {
        Self::Str(Cow::Owned(v))
    }
}

impl From<Cow<'static, str>> for ParamValue {
    #[inline]
    fn from(v: Cow<'static, str>) -> Self {
        Self::Str(v)
    }
}

impl From<ParamScalar> for ParamValue {
    #[inline]
    fn from(v: ParamScalar) -> Self {
        v.to_value()
    }
}

/// `Copy + 'static`, `const`-constructible counterpart of [`ParamValue`] for
/// static [`ParamDescriptor`] default values.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum ParamScalar {
    /// Boolean default.
    Bool(bool),
    /// Signed 64-bit integer default.
    Int(i64),
    /// 64-bit floating-point default.
    Float(f64),
    /// Static UTF-8 string default.
    Str(&'static str),
}

impl ParamScalar {
    /// Convert this static scalar into a [`ParamValue`].
    #[inline]
    #[must_use]
    pub const fn to_value(self) -> ParamValue {
        match self {
            Self::Bool(v) => ParamValue::Bool(v),
            Self::Int(v) => ParamValue::Int(v),
            Self::Float(v) => ParamValue::Float(v),
            Self::Str(v) => ParamValue::Str(Cow::Borrowed(v)),
        }
    }

    /// Short lowercase type name (`"bool"`, `"int"`, `"float"`, or `"str"`).
    #[inline]
    #[must_use]
    pub const fn type_name(self) -> &'static str {
        match self {
            Self::Bool(_) => "bool",
            Self::Int(_) => "int",
            Self::Float(_) => "float",
            Self::Str(_) => "str",
        }
    }
}

impl fmt::Display for ParamScalar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bool(v) => write!(f, "{v}"),
            Self::Int(v) => write!(f, "{v}"),
            Self::Float(v) => write!(f, "{v}"),
            Self::Str(v) => write!(f, "{v:?}"),
        }
    }
}

// ===========================================================================
// ParamKind & ParamDescriptor
// ===========================================================================

/// Domain and type constraint for a [`ParamDescriptor`].
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum ParamKind {
    /// Boolean flag (`ParamValue::Bool`).
    Bool,
    /// Signed integer within inclusive `[min, max]` (`ParamValue::Int`).
    Int {
        /// Inclusive minimum value.
        min: i64,
        /// Inclusive maximum value.
        max: i64,
    },
    /// Finite floating-point number within inclusive `[min, max]`
    /// (`ParamValue::Float`, or widened from `ParamValue::Int`).
    Float {
        /// Inclusive minimum value.
        min: f64,
        /// Inclusive maximum value.
        max: f64,
    },
    /// String restricted to one of the listed static variants (`ParamValue::Str`).
    Enum(&'static [&'static str]),
    /// Arbitrary UTF-8 string (`ParamValue::Str`).
    Str,
}

impl ParamKind {
    /// Expected [`ParamValue::type_name`] string for this kind.
    #[inline]
    #[must_use]
    pub const fn expected_type_name(&self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::Int { .. } => "int",
            Self::Float { .. } => "float",
            Self::Enum(_) | Self::Str => "str",
        }
    }
}

/// Static schema metadata for a single codec or standard parameter.
///
/// Construct in `static` slices using the `const` constructors and builder
/// helpers (`with_default*`), and expose via
/// [`EncoderConfig::custom_param_schema`](crate::encode::EncoderConfig::custom_param_schema).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ParamDescriptor {
    key: &'static str,
    kind: ParamKind,
    default_value: Option<ParamScalar>,
    description: &'static str,
}

impl ParamDescriptor {
    /// Describe a boolean parameter.
    #[must_use]
    pub const fn bool(key: &'static str, description: &'static str) -> Self {
        Self {
            key,
            kind: ParamKind::Bool,
            default_value: None,
            description,
        }
    }

    /// Describe an integer parameter bounded to inclusive `[min, max]`.
    #[must_use]
    pub const fn int(key: &'static str, min: i64, max: i64, description: &'static str) -> Self {
        Self {
            key,
            kind: ParamKind::Int { min, max },
            default_value: None,
            description,
        }
    }

    /// Describe a finite floating-point parameter bounded to inclusive `[min, max]`.
    #[must_use]
    pub const fn float(key: &'static str, min: f64, max: f64, description: &'static str) -> Self {
        Self {
            key,
            kind: ParamKind::Float { min, max },
            default_value: None,
            description,
        }
    }

    /// Describe a string-enum parameter accepting only values in `variants`.
    #[must_use]
    pub const fn enumeration(
        key: &'static str,
        variants: &'static [&'static str],
        description: &'static str,
    ) -> Self {
        Self {
            key,
            kind: ParamKind::Enum(variants),
            default_value: None,
            description,
        }
    }

    /// Describe a free-form string parameter.
    #[must_use]
    pub const fn str(key: &'static str, description: &'static str) -> Self {
        Self {
            key,
            kind: ParamKind::Str,
            default_value: None,
            description,
        }
    }

    /// Attach an explicit default value to this descriptor.
    #[must_use]
    pub const fn with_default(mut self, default: ParamScalar) -> Self {
        self.default_value = Some(default);
        self
    }

    /// Attach a boolean default value.
    #[must_use]
    pub const fn with_default_bool(self, default: bool) -> Self {
        self.with_default(ParamScalar::Bool(default))
    }

    /// Attach an integer default value.
    #[must_use]
    pub const fn with_default_int(self, default: i64) -> Self {
        self.with_default(ParamScalar::Int(default))
    }

    /// Attach a floating-point default value.
    #[must_use]
    pub const fn with_default_float(self, default: f64) -> Self {
        self.with_default(ParamScalar::Float(default))
    }

    /// Attach a string default value.
    #[must_use]
    pub const fn with_default_str(self, default: &'static str) -> Self {
        self.with_default(ParamScalar::Str(default))
    }

    /// Canonical parameter key name.
    #[inline]
    #[must_use]
    pub const fn key(&self) -> &'static str {
        self.key
    }

    /// Expected type and domain constraint.
    #[inline]
    #[must_use]
    pub const fn kind(&self) -> ParamKind {
        self.kind
    }

    /// Documented default value, if fixed and statically known.
    #[inline]
    #[must_use]
    pub const fn default_value(&self) -> Option<ParamScalar> {
        self.default_value
    }

    /// Concise human-readable description for UIs, CLIs, and documentation.
    #[inline]
    #[must_use]
    pub const fn description(&self) -> &'static str {
        self.description
    }

    /// Validate `value` against this descriptor's [`ParamKind`].
    ///
    /// Enforces exact type matching (with `Int -> Float` widening for
    /// [`ParamKind::Float`]), rejects `NaN` and infinity, checks `[min, max]`
    /// bounds, and checks [`ParamKind::Enum`] membership.
    pub fn validate(&self, value: &ParamValue) -> Result<(), ParamParseError> {
        match self.kind {
            ParamKind::Bool => match value {
                ParamValue::Bool(_) => Ok(()),
                _ => Err(ParamParseError::WrongType {
                    key: self.key.into(),
                    expected: "bool",
                    actual: value.type_name(),
                }),
            },
            ParamKind::Int { min, max } => match value {
                ParamValue::Int(v) => {
                    if *v < min || *v > max {
                        Err(ParamParseError::OutOfRange {
                            key: self.key.into(),
                            detail: Cow::Owned(format!("value {v} is outside [{min}, {max}]")),
                        })
                    } else {
                        Ok(())
                    }
                }
                _ => Err(ParamParseError::WrongType {
                    key: self.key.into(),
                    expected: "int",
                    actual: value.type_name(),
                }),
            },
            ParamKind::Float { min, max } => match value {
                ParamValue::Float(v) => {
                    if !v.is_finite() {
                        Err(ParamParseError::InvalidValue {
                            key: self.key.into(),
                            detail: Cow::Borrowed("floating-point value must be finite"),
                        })
                    } else if *v < min || *v > max {
                        Err(ParamParseError::OutOfRange {
                            key: self.key.into(),
                            detail: Cow::Owned(format!("value {v} is outside [{min}, {max}]")),
                        })
                    } else {
                        Ok(())
                    }
                }
                ParamValue::Int(i) => {
                    let v = *i as f64;
                    if v < min || v > max {
                        Err(ParamParseError::OutOfRange {
                            key: self.key.into(),
                            detail: Cow::Owned(format!("value {i} is outside [{min}, {max}]")),
                        })
                    } else {
                        Ok(())
                    }
                }
                _ => Err(ParamParseError::WrongType {
                    key: self.key.into(),
                    expected: "float",
                    actual: value.type_name(),
                }),
            },
            ParamKind::Enum(allowed) => match value {
                ParamValue::Str(s) => {
                    if allowed.contains(&s.as_ref()) {
                        Ok(())
                    } else {
                        Err(ParamParseError::InvalidEnumVariant {
                            key: self.key.into(),
                            value: s.as_ref().into(),
                            allowed,
                        })
                    }
                }
                _ => Err(ParamParseError::WrongType {
                    key: self.key.into(),
                    expected: "str",
                    actual: value.type_name(),
                }),
            },
            ParamKind::Str => match value {
                ParamValue::Str(_) => Ok(()),
                _ => Err(ParamParseError::WrongType {
                    key: self.key.into(),
                    expected: "str",
                    actual: value.type_name(),
                }),
            },
        }
    }
}

// ===========================================================================
// ParamMap
// ===========================================================================

/// Deterministic, ordered dynamic parameter map (`no_std + alloc`, zero `serde`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParamMap {
    entries: BTreeMap<Box<str>, ParamValue>,
}

impl ParamMap {
    /// Construct an empty parameter map.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
        }
    }

    /// Number of entries in this map.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether this map contains no entries.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Look up the value stored for `key`.
    #[inline]
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&ParamValue> {
        self.entries.get(key)
    }

    /// Look up a boolean parameter by `key`.
    #[inline]
    #[must_use]
    pub fn get_bool(&self, key: &str) -> Option<bool> {
        self.get(key).and_then(ParamValue::as_bool)
    }

    /// Look up an integer parameter by `key`.
    #[inline]
    #[must_use]
    pub fn get_i64(&self, key: &str) -> Option<i64> {
        self.get(key).and_then(ParamValue::as_i64)
    }

    /// Look up a finite floating-point parameter (or widened integer) by `key`.
    #[inline]
    #[must_use]
    pub fn get_f64(&self, key: &str) -> Option<f64> {
        self.get(key).and_then(ParamValue::as_f64)
    }

    /// Look up a string parameter by `key`.
    #[inline]
    #[must_use]
    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(ParamValue::as_str)
    }

    /// Whether `key` is present in this map.
    #[inline]
    #[must_use]
    pub fn contains_key(&self, key: &str) -> bool {
        self.entries.contains_key(key)
    }

    /// Insert or replace `key` with `value`, returning any previous value.
    pub fn insert(
        &mut self,
        key: impl Into<Box<str>>,
        value: impl Into<ParamValue>,
    ) -> Option<ParamValue> {
        self.entries.insert(key.into(), value.into())
    }

    /// Remove and return the value for `key`, if present.
    pub fn remove(&mut self, key: &str) -> Option<ParamValue> {
        self.entries.remove(key)
    }

    /// Iterate over all `(key, value)` pairs in sorted key order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &ParamValue)> {
        self.entries.iter().map(|(k, v)| (k.as_ref(), v))
    }

    /// Builder-style insertion of a `(key, value)` entry.
    #[must_use]
    pub fn with(mut self, key: impl Into<Box<str>>, value: impl Into<ParamValue>) -> Self {
        self.insert(key, value);
        self
    }

    /// Validate every entry in this map against `schema`.
    ///
    /// Fails closed on any unknown key (reporting all valid schema keys in
    /// [`ParamParseError::UnknownKey`]) and validates every present value via
    /// [`ParamDescriptor::validate`].
    pub fn validate_against_schema(
        &self,
        schema: &[ParamDescriptor],
    ) -> Result<(), ParamParseError> {
        for (key, value) in &self.entries {
            let Some(descriptor) = schema.iter().find(|d| d.key() == key.as_ref()) else {
                return Err(ParamParseError::UnknownKey {
                    key: key.clone(),
                    known_keys: schema.iter().map(ParamDescriptor::key).collect(),
                });
            };
            descriptor.validate(value)?;
        }
        Ok(())
    }
}

impl<K, V> FromIterator<(K, V)> for ParamMap
where
    K: Into<Box<str>>,
    V: Into<ParamValue>,
{
    fn from_iter<T: IntoIterator<Item = (K, V)>>(iter: T) -> Self {
        let mut map = Self::new();
        for (k, v) in iter {
            map.insert(k, v);
        }
        map
    }
}

// ===========================================================================
// ParamParseError
// ===========================================================================

/// Structured error returned when parsing or validating a [`ParamMap`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum ParamParseError {
    /// A parameter key was not recognized by the target schema.
    UnknownKey {
        /// The unrecognized key supplied by the caller.
        key: Box<str>,
        /// Valid keys accepted by the schema.
        known_keys: Vec<&'static str>,
    },
    /// A parameter value had an incompatible [`ParamValue`] variant.
    WrongType {
        /// Parameter key.
        key: Box<str>,
        /// Expected value type name (`"bool"`, `"int"`, `"float"`, `"str"`).
        expected: &'static str,
        /// Actual supplied value type name.
        actual: &'static str,
    },
    /// A numeric parameter value fell outside its allowed range.
    OutOfRange {
        /// Parameter key.
        key: Box<str>,
        /// Range violation explanation.
        detail: Cow<'static, str>,
    },
    /// A string-enum parameter value was not one of the allowed variants.
    InvalidEnumVariant {
        /// Parameter key.
        key: Box<str>,
        /// The unrecognized variant value supplied by the caller.
        value: Box<str>,
        /// Allowed variant names.
        allowed: &'static [&'static str],
    },
    /// A parameter value was invalid (e.g. `NaN`, `lossless=false`, empty subkey,
    /// or duplicate namespaced/unprefixed custom key).
    InvalidValue {
        /// Parameter key.
        key: Box<str>,
        /// Explanation of why the value was rejected.
        detail: Cow<'static, str>,
    },
    /// Two mutually exclusive standard keys were supplied in the same map.
    ConflictingKeys {
        /// First conflicting key.
        first: &'static str,
        /// Second conflicting key.
        second: &'static str,
    },
    /// A format-namespaced key targeted a different format under a strict
    /// [`ConflictPolicy`] (`Strict` or `PreferCustom`).
    ForeignNamespace {
        /// The foreign format prefix (e.g. `"webp"`).
        prefix: Box<str>,
        /// The actual target format being configured.
        target_format: ImageFormat,
    },
}

impl fmt::Display for ParamParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownKey { key, known_keys } => {
                if known_keys.is_empty() {
                    write!(
                        f,
                        "unknown parameter `{key}` (codec accepts no custom parameters)"
                    )
                } else {
                    write!(f, "unknown parameter `{key}` (known keys: ")?;
                    for (i, k) in known_keys.iter().enumerate() {
                        if i > 0 {
                            f.write_str(", ")?;
                        }
                        write!(f, "`{k}`")?;
                    }
                    f.write_str(")")
                }
            }
            Self::WrongType {
                key,
                expected,
                actual,
            } => write!(f, "parameter `{key}` expected {expected}, got {actual}"),
            Self::OutOfRange { key, detail } => {
                write!(f, "parameter `{key}` out of range: {detail}")
            }
            Self::InvalidEnumVariant {
                key,
                value,
                allowed,
            } => {
                write!(
                    f,
                    "parameter `{key}` has invalid variant `{value}` (allowed: "
                )?;
                for (i, v) in allowed.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "`{v}`")?;
                }
                f.write_str(")")
            }
            Self::InvalidValue { key, detail } => {
                write!(f, "invalid value for parameter `{key}`: {detail}")
            }
            Self::ConflictingKeys { first, second } => {
                write!(
                    f,
                    "conflicting parameters `{first}` and `{second}` cannot both be set"
                )
            }
            Self::ForeignNamespace {
                prefix,
                target_format,
            } => write!(
                f,
                "parameter namespace `{prefix}.*` targets a different format than `{target_format}`"
            ),
        }
    }
}

impl core::error::Error for ParamParseError {}

impl CategorizedError for ParamParseError {
    fn codec_name(&self) -> Option<&'static str> {
        None
    }

    fn category(&self) -> ErrorCategory {
        ErrorCategory::Request(RequestError::Invalid(InvalidKind::Parameters))
    }
}

// ===========================================================================
// SplitEncodeMap & standard EncodeParams / DecodeParams parsing
// ===========================================================================

/// Result of splitting a [`ParamMap`] into standard [`EncodeParams`], target
/// codec custom parameters, and any foreign-format namespaced keys skipped
/// under a permissive [`ConflictPolicy`].
#[derive(Clone, Debug, PartialEq)]
pub struct SplitEncodeMap {
    standard: EncodeParams,
    custom: ParamMap,
    ignored_foreign_namespaces: Vec<Box<str>>,
}

impl SplitEncodeMap {
    /// Parsed standard [`EncodeParams`] overrides.
    #[inline]
    #[must_use]
    pub const fn standard(&self) -> &EncodeParams {
        &self.standard
    }

    /// Remaining codec-specific custom parameters (with matching `<fmt>.`
    /// prefixes stripped when `target_format` was supplied).
    #[inline]
    #[must_use]
    pub const fn custom(&self) -> &ParamMap {
        &self.custom
    }

    /// Full foreign-namespaced keys (e.g. `"webp.sns"`) skipped because the
    /// active [`ConflictPolicy`] was [`ConflictPolicy::PreferStandard`] or
    /// [`ConflictPolicy::SnapToSupported`].
    #[inline]
    #[must_use]
    pub fn ignored_foreign_namespaces(&self) -> &[Box<str>] {
        &self.ignored_foreign_namespaces
    }

    /// Consume this split result into `(standard, custom, ignored_foreign_namespaces)`.
    #[inline]
    #[must_use]
    pub fn into_parts(self) -> (EncodeParams, ParamMap, Vec<Box<str>>) {
        (self.standard, self.custom, self.ignored_foreign_namespaces)
    }
}

const DECODE_COMPLEXITY_VARIANTS: &[&str] = &["fastest", "fast", "normal", "unconstrained"];
const CONFLICT_POLICY_VARIANTS: &[&str] = &[
    "strict",
    "prefer_standard",
    "prefer_custom",
    "snap_to_supported",
];
const FIDELITY_VARIANTS: &[&str] = &["lossless"];
const ORIENTATION_VARIANTS: &[&str] = &["preserve", "correct", "apply", "ignore"];
const GAIN_MAP_RENDER_VARIANTS: &[&str] = &["base_only", "reconstruct_hdr", "components"];

static STANDARD_ENCODE_PARAM_SCHEMA: [ParamDescriptor; 14] = [
    ParamDescriptor::bool(
        "lossless",
        "Request mathematically lossless encoding (must be true)",
    ),
    ParamDescriptor::enumeration(
        "fidelity",
        FIDELITY_VARIANTS,
        "Named fidelity mode (`lossless`)",
    ),
    ParamDescriptor::float(
        "quality",
        f64::NEG_INFINITY,
        f64::INFINITY,
        "Codec-native quality dial (alias for `codec_quality`)",
    ),
    ParamDescriptor::float(
        "codec_quality",
        f64::NEG_INFINITY,
        f64::INFINITY,
        "Codec-native quality dial",
    ),
    ParamDescriptor::float(
        "approx_zensim_a",
        f64::NEG_INFINITY,
        f64::INFINITY,
        "One-shot calibrated Zensim-A score target",
    ),
    ParamDescriptor::float(
        "approx_zensim_b",
        f64::NEG_INFINITY,
        f64::INFINITY,
        "One-shot calibrated Zensim-B score target",
    ),
    ParamDescriptor::float(
        "approx_ssim2",
        f64::NEG_INFINITY,
        f64::INFINITY,
        "One-shot calibrated SSIMULACRA2 score target",
    ),
    ParamDescriptor::float(
        "approx_butteraugli",
        f64::NEG_INFINITY,
        f64::INFINITY,
        "One-shot calibrated Butteraugli max-norm distance target",
    ),
    ParamDescriptor::float(
        "effort",
        0.0,
        f64::INFINITY,
        "Algebraic fixed effort (`0.0` fastest, `0.5` balanced, `1.0` max practical, `>1.0` archival)",
    ),
    ParamDescriptor::int(
        "generic_effort",
        i32::MIN as i64,
        i32::MAX as i64,
        "Legacy codec-agnostic integer effort knob",
    ),
    ParamDescriptor::enumeration(
        "decode_complexity",
        DECODE_COMPLEXITY_VARIANTS,
        "Target decoder complexity tier",
    )
    .with_default_str("unconstrained"),
    ParamDescriptor::float(
        "alpha_quality",
        0.0,
        100.0,
        "Independent alpha channel quality (0.0..=100.0)",
    ),
    ParamDescriptor::bool("prefer_streaming", "Prefer streaming output when supported"),
    ParamDescriptor::enumeration(
        "conflict_policy",
        CONFLICT_POLICY_VARIANTS,
        "Policy for resolving conflicts, unsupported knobs, and foreign namespaces",
    )
    .with_default_str("strict"),
];

static STANDARD_DECODE_PARAM_SCHEMA: [ParamDescriptor; 5] = [
    ParamDescriptor::bool(
        "prefer_streaming",
        "Prefer quality-preserving streaming decode when supported",
    ),
    ParamDescriptor::enumeration(
        "orientation",
        ORIENTATION_VARIANTS,
        "EXIF/container orientation handling strategy",
    )
    .with_default_str("preserve"),
    ParamDescriptor::int(
        "start_frame_index",
        0,
        u32::MAX as i64,
        "Starting 0-based animation frame index",
    ),
    ParamDescriptor::enumeration(
        "gain_map_render",
        GAIN_MAP_RENDER_VARIANTS,
        "Gain-map rendering intent",
    )
    .with_default_str("base_only"),
    ParamDescriptor::float(
        "gain_map_target_headroom",
        f64::MIN_POSITIVE,
        f64::INFINITY,
        "Target HDR display headroom (linear multiple of SDR white) for `reconstruct_hdr`",
    ),
];

/// Map a canonical lowercase format namespace prefix to its built-in [`ImageFormat`].
fn known_format_from_prefix(prefix: &str) -> Option<ImageFormat> {
    match prefix {
        "jpeg" | "jpg" => Some(ImageFormat::Jpeg),
        "png" => Some(ImageFormat::Png),
        "webp" => Some(ImageFormat::WebP),
        "gif" => Some(ImageFormat::Gif),
        "avif" => Some(ImageFormat::Avif),
        "jxl" => Some(ImageFormat::Jxl),
        "heic" | "heif" => Some(ImageFormat::Heic),
        "tiff" | "tif" => Some(ImageFormat::Tiff),
        "bmp" => Some(ImageFormat::Bmp),
        "ico" => Some(ImageFormat::Ico),
        "qoi" => Some(ImageFormat::Qoi),
        "tga" => Some(ImageFormat::Tga),
        "pnm" => Some(ImageFormat::Pnm),
        "farbfeld" => Some(ImageFormat::Farbfeld),
        "exr" => Some(ImageFormat::Exr),
        "hdr" => Some(ImageFormat::Hdr),
        "jp2" => Some(ImageFormat::Jp2),
        "dng" => Some(ImageFormat::Dng),
        "svg" => Some(ImageFormat::Svg),
        "pdf" => Some(ImageFormat::Pdf),
        "raw" => Some(ImageFormat::Raw),
        _ => None,
    }
}

/// Whether `prefix` matches a [`ImageFormat::Custom`] format definition.
fn matches_custom_format_prefix(prefix: &str, format: ImageFormat) -> bool {
    match format {
        ImageFormat::Custom(def) => {
            prefix == def.name
                || prefix == def.preferred_extension
                || def.extensions.contains(&prefix)
        }
        _ => false,
    }
}

fn parse_finite_f32(key: &str, value: &ParamValue) -> Result<f32, ParamParseError> {
    let raw = match value {
        ParamValue::Float(v) => *v,
        ParamValue::Int(i) => *i as f64,
        _ => {
            return Err(ParamParseError::WrongType {
                key: key.into(),
                expected: "float",
                actual: value.type_name(),
            });
        }
    };
    if !raw.is_finite() {
        return Err(ParamParseError::InvalidValue {
            key: key.into(),
            detail: Cow::Borrowed("floating-point value must be finite"),
        });
    }
    let narrowed = raw as f32;
    if !narrowed.is_finite() {
        return Err(ParamParseError::OutOfRange {
            key: key.into(),
            detail: Cow::Owned(format!("value {raw} overflows finite f32 range")),
        });
    }
    Ok(narrowed)
}

fn parse_conflict_policy(value: &ParamValue) -> Result<ConflictPolicy, ParamParseError> {
    let Some(s) = value.as_str() else {
        return Err(ParamParseError::WrongType {
            key: "conflict_policy".into(),
            expected: "str",
            actual: value.type_name(),
        });
    };
    match s {
        "strict" => Ok(ConflictPolicy::Strict),
        "prefer_standard" => Ok(ConflictPolicy::PreferStandard),
        "prefer_custom" => Ok(ConflictPolicy::PreferCustom),
        "snap_to_supported" => Ok(ConflictPolicy::SnapToSupported),
        _ => Err(ParamParseError::InvalidEnumVariant {
            key: "conflict_policy".into(),
            value: s.into(),
            allowed: CONFLICT_POLICY_VARIANTS,
        }),
    }
}

impl EncodeParams {
    /// Static schema describing the standard encode parameter keys recognized
    /// by [`split_param_map`](Self::split_param_map).
    #[must_use]
    pub const fn standard_param_schema() -> &'static [ParamDescriptor] {
        &STANDARD_ENCODE_PARAM_SCHEMA
    }

    /// Split a dynamic [`ParamMap`] into standard [`EncodeParams`], remaining
    /// target-codec custom parameters, and any ignored foreign-format
    /// namespaced keys.
    ///
    /// # Standard keys
    ///
    /// - **Fidelity** (mutually exclusive — setting more than one returns
    ///   [`ParamParseError::ConflictingKeys`]):
    ///   - `"lossless"`: `Bool(true)` → [`Fidelity::Lossless`] (`Bool(false)` is
    ///     rejected as ambiguous).
    ///   - `"fidelity"`: `"lossless"` → [`Fidelity::Lossless`].
    ///   - `"quality"` / `"codec_quality"`: finite number → [`Fidelity::codec_quality`].
    ///   - `"approx_zensim_a"`: finite number → [`Fidelity::zensim_a`].
    ///   - `"approx_zensim_b"`: finite number → [`Fidelity::zensim_b`].
    ///   - `"approx_ssim2"`: finite number → [`Fidelity::ssim2`].
    ///   - `"approx_butteraugli"`: finite number → [`Fidelity::butteraugli`].
    /// - **Effort**:
    ///   - `"effort"`: finite non-negative number → [`Effort::Fixed`].
    ///   - `"generic_effort"`: `i32` integer → [`EncodeParams::with_generic_effort`].
    /// - **Decode complexity**:
    ///   - `"decode_complexity"`: `"fastest" | "fast" | "normal" | "unconstrained"`.
    /// - **Other standard knobs**:
    ///   - `"alpha_quality"`: finite number in `0.0..=100.0`.
    ///   - `"prefer_streaming"`: `Bool`.
    ///   - `"conflict_policy"`: `"strict" | "prefer_standard" | "prefer_custom" | "snap_to_supported"`.
    ///
    /// # Format-namespaced custom keys (`"<fmt>.<subkey>"`)
    ///
    /// When `target_format` is `Some(fmt)`:
    /// - If `<fmt>` matches `fmt` (canonical lowercase name or alias such as
    ///   `jpeg`/`jpg`, `tiff`/`tif`, `heic`/`heif`, or a custom format's
    ///   name/extension), the prefix is stripped and `<subkey>` is placed in the
    ///   custom map (rejecting collisions if both `<subkey>` and `<fmt>.<subkey>`
    ///   were supplied).
    /// - If `<fmt>` names a different known format:
    ///   - Under [`ConflictPolicy::Strict`] or [`ConflictPolicy::PreferCustom`],
    ///     returns [`ParamParseError::ForeignNamespace`].
    ///   - Under [`ConflictPolicy::PreferStandard`] or
    ///     [`ConflictPolicy::SnapToSupported`], skips the key and records it in
    ///     [`SplitEncodeMap::ignored_foreign_namespaces`].
    /// - All other non-standard keys are passed through into the custom map for
    ///   strict schema validation by the target codec.
    pub fn split_param_map(
        map: &ParamMap,
        target_format: Option<ImageFormat>,
    ) -> Result<SplitEncodeMap, ParamParseError> {
        // Pass 1: parse `conflict_policy` first so foreign-namespace handling
        // is independent of alphabetical key order.
        let policy = match map.get("conflict_policy") {
            Some(val) => parse_conflict_policy(val)?,
            None => ConflictPolicy::Strict,
        };

        let mut standard = EncodeParams::new().with_conflict_policy(policy);
        let mut custom = ParamMap::new();
        let mut ignored_foreign_namespaces: Vec<Box<str>> = Vec::new();
        let mut fidelity_key: Option<&'static str> = None;
        let mut fidelity_value: Option<Fidelity> = None;

        let mut set_fidelity =
            |key: &'static str, target: Fidelity| -> Result<(), ParamParseError> {
                if let Some(first) = fidelity_key {
                    return Err(ParamParseError::ConflictingKeys { first, second: key });
                }
                fidelity_key = Some(key);
                fidelity_value = Some(target);
                Ok(())
            };

        for (key, value) in map.iter() {
            match key {
                "conflict_policy" => {}
                "lossless" => match value {
                    ParamValue::Bool(true) => set_fidelity("lossless", Fidelity::Lossless)?,
                    ParamValue::Bool(false) => {
                        return Err(ParamParseError::InvalidValue {
                            key: "lossless".into(),
                            detail: Cow::Borrowed(
                                "lossless=false is ambiguous; omit `lossless` and set a lossy target",
                            ),
                        });
                    }
                    _ => {
                        return Err(ParamParseError::WrongType {
                            key: "lossless".into(),
                            expected: "bool",
                            actual: value.type_name(),
                        });
                    }
                },
                "fidelity" => match value {
                    ParamValue::Str(s) if s.as_ref() == "lossless" => {
                        set_fidelity("fidelity", Fidelity::Lossless)?;
                    }
                    ParamValue::Str(s) => {
                        return Err(ParamParseError::InvalidEnumVariant {
                            key: "fidelity".into(),
                            value: s.as_ref().into(),
                            allowed: FIDELITY_VARIANTS,
                        });
                    }
                    _ => {
                        return Err(ParamParseError::WrongType {
                            key: "fidelity".into(),
                            expected: "str",
                            actual: value.type_name(),
                        });
                    }
                },
                "quality" => {
                    let q = parse_finite_f32("quality", value)?;
                    set_fidelity("quality", Fidelity::codec_quality(q))?;
                }
                "codec_quality" => {
                    let q = parse_finite_f32("codec_quality", value)?;
                    set_fidelity("codec_quality", Fidelity::codec_quality(q))?;
                }
                "approx_zensim_a" => {
                    let s = parse_finite_f32("approx_zensim_a", value)?;
                    set_fidelity("approx_zensim_a", Fidelity::zensim_a(s))?;
                }
                "approx_zensim_b" => {
                    let s = parse_finite_f32("approx_zensim_b", value)?;
                    set_fidelity("approx_zensim_b", Fidelity::zensim_b(s))?;
                }
                "approx_ssim2" => {
                    let s = parse_finite_f32("approx_ssim2", value)?;
                    set_fidelity("approx_ssim2", Fidelity::ssim2(s))?;
                }
                "approx_butteraugli" => {
                    let d = parse_finite_f32("approx_butteraugli", value)?;
                    set_fidelity("approx_butteraugli", Fidelity::butteraugli(d))?;
                }
                "effort" => {
                    let level = parse_finite_f32("effort", value)?;
                    let effort = Effort::Fixed(level);
                    if effort.validate().is_err() {
                        return Err(ParamParseError::OutOfRange {
                            key: "effort".into(),
                            detail: Cow::Owned(format!("effort {level} must be >= 0.0")),
                        });
                    }
                    standard = standard.with_effort(effort);
                }
                "generic_effort" => match value {
                    ParamValue::Int(i) => {
                        let Ok(eff) = i32::try_from(*i) else {
                            return Err(ParamParseError::OutOfRange {
                                key: "generic_effort".into(),
                                detail: Cow::Owned(format!(
                                    "value {i} is outside [{}, {}]",
                                    i32::MIN,
                                    i32::MAX
                                )),
                            });
                        };
                        standard = standard.with_generic_effort(eff);
                    }
                    _ => {
                        return Err(ParamParseError::WrongType {
                            key: "generic_effort".into(),
                            expected: "int",
                            actual: value.type_name(),
                        });
                    }
                },
                "decode_complexity" => {
                    let Some(s) = value.as_str() else {
                        return Err(ParamParseError::WrongType {
                            key: "decode_complexity".into(),
                            expected: "str",
                            actual: value.type_name(),
                        });
                    };
                    let dcx = match s {
                        "fastest" => DecodeComplexity::Fastest,
                        "fast" => DecodeComplexity::Fast,
                        "normal" => DecodeComplexity::Normal,
                        "unconstrained" => DecodeComplexity::Unconstrained,
                        _ => {
                            return Err(ParamParseError::InvalidEnumVariant {
                                key: "decode_complexity".into(),
                                value: s.into(),
                                allowed: DECODE_COMPLEXITY_VARIANTS,
                            });
                        }
                    };
                    standard = standard.with_decode_complexity(dcx);
                }
                "alpha_quality" => {
                    let aq = parse_finite_f32("alpha_quality", value)?;
                    if !(0.0..=100.0).contains(&aq) {
                        return Err(ParamParseError::OutOfRange {
                            key: "alpha_quality".into(),
                            detail: Cow::Owned(format!(
                                "alpha_quality {aq} is outside [0.0, 100.0]"
                            )),
                        });
                    }
                    standard = standard.with_alpha_quality(aq);
                }
                "prefer_streaming" => match value {
                    ParamValue::Bool(b) => {
                        standard = standard.with_prefer_streaming(*b);
                    }
                    _ => {
                        return Err(ParamParseError::WrongType {
                            key: "prefer_streaming".into(),
                            expected: "bool",
                            actual: value.type_name(),
                        });
                    }
                },
                _ => {
                    if let Some(target_fmt) = target_format
                        && let Some((prefix, subkey)) = key.split_once('.')
                    {
                        let matched_target = known_format_from_prefix(prefix) == Some(target_fmt)
                            || matches_custom_format_prefix(prefix, target_fmt);
                        if matched_target {
                            if subkey.is_empty() {
                                return Err(ParamParseError::InvalidValue {
                                    key: key.into(),
                                    detail: Cow::Borrowed(
                                        "format-namespaced key must have a non-empty subkey after '.'",
                                    ),
                                });
                            }
                            if custom.contains_key(subkey) {
                                return Err(ParamParseError::InvalidValue {
                                    key: key.into(),
                                    detail: Cow::Owned(format!(
                                        "duplicate custom key `{subkey}` provided more than once"
                                    )),
                                });
                            }
                            custom.insert(subkey, value.clone());
                            continue;
                        }
                        if known_format_from_prefix(prefix).is_some() {
                            match policy {
                                ConflictPolicy::Strict | ConflictPolicy::PreferCustom => {
                                    return Err(ParamParseError::ForeignNamespace {
                                        prefix: prefix.into(),
                                        target_format: target_fmt,
                                    });
                                }
                                ConflictPolicy::PreferStandard
                                | ConflictPolicy::SnapToSupported => {
                                    ignored_foreign_namespaces.push(key.into());
                                    continue;
                                }
                            }
                        }
                    }
                    if custom.contains_key(key) {
                        return Err(ParamParseError::InvalidValue {
                            key: key.into(),
                            detail: Cow::Owned(format!(
                                "duplicate custom key `{key}` provided both with and without format namespace"
                            )),
                        });
                    }
                    custom.insert(key, value.clone());
                }
            }
        }

        if let Some(target) = fidelity_value {
            standard = standard.with_fidelity(target);
        }

        Ok(SplitEncodeMap {
            standard,
            custom,
            ignored_foreign_namespaces,
        })
    }
}

impl DecodeParams {
    /// Static schema describing the standard decode parameter keys recognized
    /// by [`from_param_map`](Self::from_param_map).
    #[must_use]
    pub const fn standard_param_schema() -> &'static [ParamDescriptor] {
        &STANDARD_DECODE_PARAM_SCHEMA
    }

    /// Parse standard decode hints from `map`, returning `(DecodeParams, remaining_custom_map)`.
    ///
    /// # Standard keys
    ///
    /// - `"prefer_streaming"`: `Bool`.
    /// - `"orientation"`:
    ///   - `"preserve"` → [`OrientationHint::Preserve`]
    ///   - `"correct"` / `"apply"` → [`OrientationHint::Correct`]
    ///   - `"ignore"` → [`OrientationHint::ExactTransform`]`(`[`Orientation::Identity`]`)`
    /// - `"start_frame_index"`: non-negative `u32` integer.
    /// - `"gain_map_render"`:
    ///   - `"base_only"` → [`GainMapRender::BaseOnly`]
    ///   - `"reconstruct_hdr"` → [`GainMapRender::ReconstructHdr`]
    ///   - `"components"` → [`GainMapRender::Components`]
    /// - `"gain_map_target_headroom"`: optional positive finite number attached
    ///   as `target_headroom` for [`GainMapRender::ReconstructHdr`] (conflicts
    ///   with `"base_only"` or `"components"`).
    ///
    /// Any unrecognized key is preserved in the returned [`ParamMap`].
    pub fn from_param_map(map: &ParamMap) -> Result<(DecodeParams, ParamMap), ParamParseError> {
        let mut params = DecodeParams::new();
        let mut custom = ParamMap::new();
        let mut gain_map_render: Option<GainMapRender> = None;
        let mut target_headroom: Option<f32> = None;

        for (key, value) in map.iter() {
            match key {
                "prefer_streaming" => match value {
                    ParamValue::Bool(b) => {
                        params = params.with_prefer_streaming(*b);
                    }
                    _ => {
                        return Err(ParamParseError::WrongType {
                            key: "prefer_streaming".into(),
                            expected: "bool",
                            actual: value.type_name(),
                        });
                    }
                },
                "orientation" => {
                    let Some(s) = value.as_str() else {
                        return Err(ParamParseError::WrongType {
                            key: "orientation".into(),
                            expected: "str",
                            actual: value.type_name(),
                        });
                    };
                    let hint = match s {
                        "preserve" => OrientationHint::Preserve,
                        "correct" | "apply" => OrientationHint::Correct,
                        "ignore" => OrientationHint::ExactTransform(Orientation::Identity),
                        _ => {
                            return Err(ParamParseError::InvalidEnumVariant {
                                key: "orientation".into(),
                                value: s.into(),
                                allowed: ORIENTATION_VARIANTS,
                            });
                        }
                    };
                    params = params.with_orientation(hint);
                }
                "start_frame_index" => match value {
                    ParamValue::Int(i) => {
                        let Ok(idx) = u32::try_from(*i) else {
                            return Err(ParamParseError::OutOfRange {
                                key: "start_frame_index".into(),
                                detail: Cow::Owned(format!(
                                    "start_frame_index {i} must be in 0..={}",
                                    u32::MAX
                                )),
                            });
                        };
                        params = params.with_start_frame_index(idx);
                    }
                    _ => {
                        return Err(ParamParseError::WrongType {
                            key: "start_frame_index".into(),
                            expected: "int",
                            actual: value.type_name(),
                        });
                    }
                },
                "gain_map_render" => {
                    let Some(s) = value.as_str() else {
                        return Err(ParamParseError::WrongType {
                            key: "gain_map_render".into(),
                            expected: "str",
                            actual: value.type_name(),
                        });
                    };
                    let render = match s {
                        "base_only" => GainMapRender::BaseOnly,
                        "reconstruct_hdr" => GainMapRender::ReconstructHdr {
                            target_headroom: None,
                        },
                        "components" => GainMapRender::Components,
                        _ => {
                            return Err(ParamParseError::InvalidEnumVariant {
                                key: "gain_map_render".into(),
                                value: s.into(),
                                allowed: GAIN_MAP_RENDER_VARIANTS,
                            });
                        }
                    };
                    gain_map_render = Some(render);
                }
                "gain_map_target_headroom" => {
                    let headroom = parse_finite_f32("gain_map_target_headroom", value)?;
                    if headroom <= 0.0 {
                        return Err(ParamParseError::OutOfRange {
                            key: "gain_map_target_headroom".into(),
                            detail: Cow::Owned(format!(
                                "gain_map_target_headroom {headroom} must be > 0.0"
                            )),
                        });
                    }
                    target_headroom = Some(headroom);
                }
                _ => {
                    custom.insert(key, value.clone());
                }
            }
        }

        match (gain_map_render, target_headroom) {
            (Some(GainMapRender::ReconstructHdr { .. }), headroom) => {
                params = params.with_gain_map_render(GainMapRender::ReconstructHdr {
                    target_headroom: headroom,
                });
            }
            (Some(other), Some(_)) => {
                let _ = other;
                return Err(ParamParseError::ConflictingKeys {
                    first: "gain_map_render",
                    second: "gain_map_target_headroom",
                });
            }
            (Some(other), None) => {
                params = params.with_gain_map_render(other);
            }
            (None, Some(headroom)) => {
                params = params.with_gain_map_render(GainMapRender::ReconstructHdr {
                    target_headroom: Some(headroom),
                });
            }
            (None, None) => {}
        }

        Ok((params, custom))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn standard_schemas_are_unique_and_non_empty() {
        let enc_schema = EncodeParams::standard_param_schema();
        assert_eq!(enc_schema.len(), 14);
        let mut keys = Vec::new();
        for desc in enc_schema {
            assert!(!keys.contains(&desc.key()), "duplicate key {}", desc.key());
            keys.push(desc.key());
            assert!(!desc.description().is_empty());
        }

        let dec_schema = DecodeParams::standard_param_schema();
        assert_eq!(dec_schema.len(), 5);
        let mut dkeys = Vec::new();
        for desc in dec_schema {
            assert!(!dkeys.contains(&desc.key()), "duplicate key {}", desc.key());
            dkeys.push(desc.key());
            assert!(!desc.description().is_empty());
        }
    }

    #[test]
    fn all_builtin_format_prefixes_resolve() {
        let cases = [
            ("jpeg", ImageFormat::Jpeg),
            ("jpg", ImageFormat::Jpeg),
            ("png", ImageFormat::Png),
            ("webp", ImageFormat::WebP),
            ("gif", ImageFormat::Gif),
            ("avif", ImageFormat::Avif),
            ("jxl", ImageFormat::Jxl),
            ("heic", ImageFormat::Heic),
            ("heif", ImageFormat::Heic),
            ("tiff", ImageFormat::Tiff),
            ("tif", ImageFormat::Tiff),
            ("bmp", ImageFormat::Bmp),
            ("ico", ImageFormat::Ico),
            ("qoi", ImageFormat::Qoi),
            ("tga", ImageFormat::Tga),
            ("pnm", ImageFormat::Pnm),
            ("farbfeld", ImageFormat::Farbfeld),
            ("exr", ImageFormat::Exr),
            ("hdr", ImageFormat::Hdr),
            ("jp2", ImageFormat::Jp2),
            ("dng", ImageFormat::Dng),
            ("svg", ImageFormat::Svg),
            ("pdf", ImageFormat::Pdf),
            ("raw", ImageFormat::Raw),
        ];
        for (prefix, fmt) in cases {
            assert_eq!(
                known_format_from_prefix(prefix),
                Some(fmt),
                "prefix={prefix}"
            );
            let map = ParamMap::new().with(format!("{prefix}.opt"), 1);
            let split = EncodeParams::split_param_map(&map, Some(fmt)).unwrap();
            assert_eq!(split.custom().get_i64("opt"), Some(1));
        }
    }

    #[test]
    fn display_and_edge_errors_for_parse_error_and_values() {
        assert_eq!(format!("{}", ParamValue::Bool(true)), "true");
        assert_eq!(format!("{}", ParamValue::Int(-5)), "-5");
        assert_eq!(format!("{}", ParamValue::Float(1.5)), "1.5");
        assert_eq!(format!("{}", ParamValue::from("hi")), "\"hi\"");

        assert_eq!(format!("{}", ParamScalar::Bool(false)), "false");
        assert_eq!(format!("{}", ParamScalar::Int(7)), "7");
        assert_eq!(format!("{}", ParamScalar::Float(2.25)), "2.25");
        assert_eq!(format!("{}", ParamScalar::Str("ok")), "\"ok\"");
        assert_eq!(ParamScalar::Bool(true).type_name(), "bool");
        assert_eq!(ParamScalar::Int(0).type_name(), "int");
        assert_eq!(ParamScalar::Float(0.0).type_name(), "float");
        assert_eq!(ParamScalar::Str("").type_name(), "str");

        assert_eq!(ParamKind::Bool.expected_type_name(), "bool");
        assert_eq!(
            ParamKind::Int { min: 0, max: 1 }.expected_type_name(),
            "int"
        );
        assert_eq!(
            ParamKind::Float { min: 0.0, max: 1.0 }.expected_type_name(),
            "float"
        );
        assert_eq!(ParamKind::Enum(&["a"]).expected_type_name(), "str");
        assert_eq!(ParamKind::Str.expected_type_name(), "str");

        let errs = [
            ParamParseError::UnknownKey {
                key: "x".into(),
                known_keys: vec![],
            },
            ParamParseError::UnknownKey {
                key: "x".into(),
                known_keys: vec!["a", "b"],
            },
            ParamParseError::WrongType {
                key: "x".into(),
                expected: "int",
                actual: "str",
            },
            ParamParseError::OutOfRange {
                key: "x".into(),
                detail: Cow::Borrowed("too big"),
            },
            ParamParseError::InvalidEnumVariant {
                key: "x".into(),
                value: "z".into(),
                allowed: &["a", "b"],
            },
            ParamParseError::InvalidValue {
                key: "x".into(),
                detail: Cow::Borrowed("bad"),
            },
            ParamParseError::ConflictingKeys {
                first: "a",
                second: "b",
            },
            ParamParseError::ForeignNamespace {
                prefix: "webp".into(),
                target_format: ImageFormat::Jxl,
            },
        ];
        for e in &errs {
            assert!(!format!("{e}").is_empty());
            assert_eq!(
                e.category(),
                ErrorCategory::Request(RequestError::Invalid(InvalidKind::Parameters))
            );
        }

        // generic_effort overflow
        assert!(matches!(
            EncodeParams::split_param_map(&ParamMap::new().with("generic_effort", i64::MAX), None),
            Err(ParamParseError::OutOfRange { ref key, .. }) if key.as_ref() == "generic_effort"
        ));

        // start_frame_index overflow
        assert!(matches!(
            DecodeParams::from_param_map(
                &ParamMap::new().with("start_frame_index", i64::from(u32::MAX) + 1)
            ),
            Err(ParamParseError::OutOfRange { ref key, .. }) if key.as_ref() == "start_frame_index"
        ));

        // gain_map_target_headroom alone sets ReconstructHdr and rejects <= 0.0
        let (dp, _) =
            DecodeParams::from_param_map(&ParamMap::new().with("gain_map_target_headroom", 2.5))
                .unwrap();
        assert_eq!(
            dp.gain_map_render(),
            Some(GainMapRender::ReconstructHdr {
                target_headroom: Some(2.5),
            })
        );
        assert!(matches!(
            DecodeParams::from_param_map(&ParamMap::new().with("gain_map_target_headroom", 0.0)),
            Err(ParamParseError::OutOfRange { ref key, .. })
                if key.as_ref() == "gain_map_target_headroom"
        ));

        // SplitEncodeMap::into_parts
        let split = EncodeParams::split_param_map(
            &ParamMap::new()
                .with("quality", 85)
                .with("jxl.epf", 2)
                .with("webp.sns", 50)
                .with("conflict_policy", "snap_to_supported"),
            Some(ImageFormat::Jxl),
        )
        .unwrap();
        let (std_p, custom_p, ignored) = split.into_parts();
        assert_eq!(std_p.fidelity(), Some(Fidelity::codec_quality(85.0)));
        assert_eq!(custom_p.get_i64("epf"), Some(2));
        assert_eq!(ignored, vec![Box::<str>::from("webp.sns")]);
    }
}
