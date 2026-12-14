//! Dynamic parameter maps and static schema introspection for codec configuration.
//!
//! This module provides a `no_std + alloc`, zero-dependency representation for
//! dynamic key-value parameter bags ([`ParamMap`] / [`ParamValue`]), `const`-constructible
//! static parameter schemas ([`ParamDescriptor`] / [`ParamKind`] / [`ParamScalar`]),
//! and structured validation errors ([`ParamParseError`]).
//!
//! # Three-stage validation lifecycle
//!
//! 1. **Resolution**
//!    ([`EncoderConfig::encode_params_from_map`](crate::encode::EncoderConfig::encode_params_from_map),
//!    [`DynEncoderConfig::dyn_encode_params_from_map`](crate::encode::DynEncoderConfig::dyn_encode_params_from_map),
//!    [`DecoderConfig::decode_params_from_map`](crate::decode::DecoderConfig::decode_params_from_map),
//!    [`DynDecoderConfig::dyn_decode_params_from_map`](crate::decode::DynDecoderConfig::dyn_decode_params_from_map)
//!    → [`ParamParseError`]): splits canonical standard keys, resolves
//!    `<fmt>.<subkey>` format-scoped overrides with codec custom schema priority,
//!    enforces [`ParamMap::namespace_policy`] (and [`ConflictPolicy`]) on foreign
//!    namespaces, validates remaining custom keys strictly against the codec's
//!    static `&'static [ParamDescriptor]` schema, and produces typed
//!    [`EncodeParams`] / [`DecodeParams`] before touching any codec config.
//! 2. **Application**
//!    ([`EncoderConfig::try_with_params`](crate::encode::EncoderConfig::try_with_params),
//!    [`DynEncoderConfig::dyn_job_with`](crate::encode::DynEncoderConfig::dyn_job_with),
//!    [`DecoderConfig::try_with_params`](crate::decode::DecoderConfig::try_with_params),
//!    [`DynDecoderConfig::dyn_job_with`](crate::decode::DynDecoderConfig::dyn_job_with)
//!    → [`EncodeParamsError`](crate::encode::EncodeParamsError) /
//!    [`DecodeParamsError`](crate::decode::DecodeParamsError)): atomically applies
//!    resolved parameters to a concrete codec config, honoring [`ConflictPolicy`].
//!    When [`CodecSet::decode_job_with`](crate::CodecSet::decode_job_with)
//!    dispatches to an auto-detected format whose decoder rejects foreign
//!    [`CustomCodecParams`](crate::encode::CustomCodecParams) under
//!    `Strict` / `PreferCustom`, `dyn_job_with` returns a deferred-failure
//!    [`DynDecodeJob`](crate::decode::DynDecodeJob) whose execution methods
//!    deterministically surface that [`DecodeParamsError`](crate::decode::DecodeParamsError).
//! 3. **Execution**
//!    (`into_encoder` / `encode(pixels)` / `into_decoder(bytes, preferred)` →
//!    codec error): enforces late input-dependent constraints that cannot be known
//!    until pixels or bitstream bytes arrive (such as pixel-format incompatibility
//!    for chroma subsampling or bitstream dimensions exceeding resource limits).
//!
//! # Multi-layer merging
//!
//! Callers with stacked presets (server defaults → profile → per-request overrides)
//! can merge either before resolution via [`ParamMap::merge`] /
//! [`ParamMap::merged_with`] (respecting canonical format aliases like `jpg.` /
//! `jpeg.`, mutually-exclusive standard parameter groups, and [`ParamValue::None`]
//! unsets) or after resolution via [`EncodeParams::merge`] /
//! [`DecodeParams::merge`] (with optional field-level
//! [`CustomCodecParams::merge_override`](crate::encode::CustomCodecParams::merge_override)).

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
    /// Explicitly absent — unsets an inherited parameter during
    /// [`ParamMap::merge`] and is treated as unset (no-op) for known keys
    /// during validation and splitting.
    None,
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
    /// Returns `true` if this value is [`ParamValue::None`].
    #[inline]
    #[must_use]
    pub const fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    /// Returns `true` if this value is not [`ParamValue::None`].
    #[inline]
    #[must_use]
    pub const fn is_some(&self) -> bool {
        !self.is_none()
    }

    /// Short lowercase type name (`"none"`, `"bool"`, `"int"`, `"float"`, or `"str"`).
    #[inline]
    #[must_use]
    pub const fn type_name(&self) -> &'static str {
        match self {
            Self::None => "none",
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

    /// Convert a `zennode` 0.1 [`zennode_01::ParamValue`] into a [`ParamValue`].
    ///
    /// Rejects non-finite `F32` values and non-scalar `zennode` variants
    /// (`F32Array`, `Color`, `Json`) with a descriptive error message.
    #[cfg(feature = "zennode-01")]
    pub fn try_from_zennode(value: &zennode_01::ParamValue) -> Result<Self, Cow<'static, str>> {
        match value {
            zennode_01::ParamValue::None => Ok(Self::None),
            zennode_01::ParamValue::Bool(b) => Ok(Self::Bool(*b)),
            zennode_01::ParamValue::I32(v) => Ok(Self::Int(i64::from(*v))),
            zennode_01::ParamValue::U32(v) => Ok(Self::Int(i64::from(*v))),
            zennode_01::ParamValue::F32(v) => {
                if !v.is_finite() {
                    Err(Cow::Borrowed("zennode F32 value must be finite"))
                } else {
                    Ok(Self::Float(f64::from(*v)))
                }
            }
            zennode_01::ParamValue::Str(s) | zennode_01::ParamValue::Enum(s) => {
                Ok(Self::Str(Cow::Owned(s.clone())))
            }
            zennode_01::ParamValue::F32Array(_) => Err(Cow::Borrowed(
                "zennode ParamValue::F32Array is not supported in zencodec::params::ParamValue",
            )),
            zennode_01::ParamValue::Color(_) => Err(Cow::Borrowed(
                "zennode ParamValue::Color is not supported in zencodec::params::ParamValue",
            )),
            zennode_01::ParamValue::Json(_) => Err(Cow::Borrowed(
                "zennode ParamValue::Json is not supported in zencodec::params::ParamValue",
            )),
            other => Err(Cow::Owned(format!(
                "unsupported zennode ParamValue variant: {other:?}"
            ))),
        }
    }

    /// Convert this [`ParamValue`] into a `zennode` 0.1 [`zennode_01::ParamValue`].
    ///
    /// Checks integer (`i32` / `u32`) and finite `f32` bounds instead of
    /// silently truncating or clamping.
    #[cfg(feature = "zennode-01")]
    pub fn try_to_zennode(&self) -> Result<zennode_01::ParamValue, Cow<'static, str>> {
        match self {
            Self::None => Ok(zennode_01::ParamValue::None),
            Self::Bool(b) => Ok(zennode_01::ParamValue::Bool(*b)),
            Self::Int(v) => {
                if let Ok(i) = i32::try_from(*v) {
                    Ok(zennode_01::ParamValue::I32(i))
                } else if let Ok(u) = u32::try_from(*v) {
                    Ok(zennode_01::ParamValue::U32(u))
                } else {
                    Err(Cow::Owned(format!(
                        "integer {v} is outside zennode i32/u32 range"
                    )))
                }
            }
            Self::Float(v) => {
                if !v.is_finite() {
                    return Err(Cow::Borrowed("floating-point value must be finite"));
                }
                let narrowed = *v as f32;
                if !narrowed.is_finite() {
                    return Err(Cow::Owned(format!("float {v} overflows finite f32 range")));
                }
                Ok(zennode_01::ParamValue::F32(narrowed))
            }
            Self::Str(s) => Ok(zennode_01::ParamValue::Str(String::from(s.as_ref()))),
        }
    }
}

impl fmt::Display for ParamValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => f.write_str("none"),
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

    /// Parse a canonical string representation into a typed [`ParamValue`]
    /// matching this kind.
    ///
    /// - [`ParamKind::Bool`]: strictly `"true"` → `Bool(true)`, `"false"` →
    ///   `Bool(false)` (whitespace trimmed).
    /// - [`ParamKind::Int`]: trimmed signed 64-bit integer (`i64`).
    /// - [`ParamKind::Float`]: trimmed finite 64-bit float (`f64`).
    /// - [`ParamKind::Str`] / [`ParamKind::Enum`]: owned string preserved verbatim.
    ///
    /// Bounds and enum variant membership are checked by
    /// [`ParamDescriptor::parse_str`] / [`ParamDescriptor::validate`].
    pub fn parse_str(&self, raw: &str) -> Result<ParamValue, Cow<'static, str>> {
        match self {
            Self::Bool => match raw.trim() {
                "true" => Ok(ParamValue::Bool(true)),
                "false" => Ok(ParamValue::Bool(false)),
                _ => Err(Cow::Owned(format!(
                    "cannot parse `{raw}` as bool (expected `true` or `false`)"
                ))),
            },
            Self::Int { .. } => raw
                .trim()
                .parse::<i64>()
                .map(ParamValue::Int)
                .map_err(|_| Cow::Owned(format!("cannot parse `{raw}` as integer"))),
            Self::Float { .. } => match raw.trim().parse::<f64>() {
                Ok(v) if v.is_finite() => Ok(ParamValue::Float(v)),
                Ok(_) => Err(Cow::Borrowed("floating-point value must be finite")),
                Err(_) => Err(Cow::Owned(format!("cannot parse `{raw}` as finite float"))),
            },
            Self::Enum(_) | Self::Str => Ok(ParamValue::Str(Cow::Owned(String::from(raw)))),
        }
    }
}

/// Static schema metadata for a single codec or standard parameter.
///
/// Construct in `static` slices using the `const` constructors and builder
/// helpers (`with_default*`, `with_unit`, `with_section`, `with_step`), and
/// expose via
/// [`EncoderConfig::custom_param_schema`](crate::encode::EncoderConfig::custom_param_schema)
/// or [`DecoderConfig::custom_param_schema`](crate::decode::DecoderConfig::custom_param_schema).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ParamDescriptor {
    key: &'static str,
    kind: ParamKind,
    default_value: Option<ParamScalar>,
    description: &'static str,
    unit: &'static str,
    section: &'static str,
    step: Option<f64>,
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
            unit: "",
            section: "",
            step: None,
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
            unit: "",
            section: "",
            step: None,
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
            unit: "",
            section: "",
            step: None,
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
            unit: "",
            section: "",
            step: None,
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
            unit: "",
            section: "",
            step: None,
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

    /// Attach a display unit string (e.g. `"%"`, `"px"`, `"MP"`, or `""`).
    #[must_use]
    pub const fn with_unit(mut self, unit: &'static str) -> Self {
        self.unit = unit;
        self
    }

    /// Attach a UI / documentation section name (e.g. `"Main"`, `"Advanced"`).
    #[must_use]
    pub const fn with_section(mut self, section: &'static str) -> Self {
        self.section = section;
        self
    }

    /// Attach a suggested numeric UI step increment.
    #[must_use]
    pub const fn with_step(mut self, step: f64) -> Self {
        self.step = Some(step);
        self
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

    /// Display unit string (`""` if unset).
    #[inline]
    #[must_use]
    pub const fn unit(&self) -> &'static str {
        self.unit
    }

    /// UI / documentation section name (`""` if unset).
    #[inline]
    #[must_use]
    pub const fn section(&self) -> &'static str {
        self.section
    }

    /// Suggested numeric UI step increment, if any.
    #[inline]
    #[must_use]
    pub const fn step(&self) -> Option<f64> {
        self.step
    }

    /// Parse a raw string value using this descriptor's [`ParamKind`] and
    /// validate bounds / enum variants via [`validate`](Self::validate).
    pub fn parse_str(&self, raw: &str) -> Result<ParamValue, ParamParseError> {
        let value = self
            .kind
            .parse_str(raw)
            .map_err(|detail| ParamParseError::InvalidValue {
                key: self.key.into(),
                detail,
            })?;
        self.validate(&value)?;
        Ok(value)
    }

    /// Validate `value` against this descriptor's [`ParamKind`].
    ///
    /// [`ParamValue::None`] is accepted as explicitly unset (inherit default).
    /// Enforces exact type matching (with `Int -> Float` widening for
    /// [`ParamKind::Float`]), rejects `NaN` and infinity, checks `[min, max]`
    /// bounds, and checks [`ParamKind::Enum`] membership.
    pub fn validate(&self, value: &ParamValue) -> Result<(), ParamParseError> {
        if value.is_none() {
            return Ok(());
        }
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
    namespace_policy: NamespacePolicy,
}

impl ParamMap {
    /// Construct an empty parameter map with
    /// [`NamespacePolicy::RejectForeign`].
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            namespace_policy: NamespacePolicy::RejectForeign,
        }
    }

    /// Builder-style setter for the [`NamespacePolicy`] governing foreign
    /// `<other_fmt>.*` keys when splitting this map.
    #[inline]
    #[must_use]
    pub const fn with_namespace_policy(mut self, policy: NamespacePolicy) -> Self {
        self.namespace_policy = policy;
        self
    }

    /// Update the [`NamespacePolicy`] governing foreign `<other_fmt>.*` keys.
    #[inline]
    pub fn set_namespace_policy(&mut self, policy: NamespacePolicy) {
        self.namespace_policy = policy;
    }

    /// Active [`NamespacePolicy`] (default: [`NamespacePolicy::RejectForeign`]).
    #[inline]
    #[must_use]
    pub const fn namespace_policy(&self) -> NamespacePolicy {
        self.namespace_policy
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

    /// Merge `overrides` on top of `self` in place.
    ///
    /// - **Canonical format-prefix deduplication:** keys referencing the same
    ///   canonical format + subkey (e.g. `"jpg.subsampling"` and
    ///   `"jpeg.subsampling"`) replace the earlier alias.
    /// - **[`ParamValue::None`] unset:** removes the key from `self`; if the
    ///   key belongs to a mutually-exclusive standard parameter group at scope
    ///   `S` (global or canonical `<fmt>.`), clears peer keys in that group at
    ///   scope `S`.
    /// - **Mutually-exclusive standard groups at scope `S`:**
    ///   - Encode fidelity (`lossless`, `fidelity`, `quality`, `codec_quality`,
    ///     `approx_zensim_a`, `approx_zensim_b`, `approx_ssim2`,
    ///     `approx_butteraugli`): setting a new target clears earlier
    ///     conflicting fidelity keys in `self` at scope `S`. Setting
    ///     `lossless = false` clears only earlier `lossless` / `fidelity`
    ///     entries while preserving lossy targets.
    ///   - Encode effort (`effort`, `generic_effort`): setting either clears
    ///     the other in `self` at scope `S`.
    ///   - Decode gain map (`gain_map_render`, `gain_map_target_headroom`):
    ///     setting `gain_map_render` to `"base_only"` or `"components"` clears
    ///     earlier `gain_map_target_headroom` at scope `S`, and setting
    ///     `gain_map_target_headroom` clears earlier `"base_only"` or
    ///     `"components"` `gain_map_render` at scope `S`.
    /// - **`namespace_policy` merge rule:** monotone join — if either `self` or
    ///   `overrides` has [`NamespacePolicy::IgnoreForeign`], the merged map
    ///   uses [`NamespacePolicy::IgnoreForeign`]; otherwise it remains
    ///   [`NamespacePolicy::RejectForeign`].
    pub fn merge(&mut self, overrides: &ParamMap) {
        let mut to_remove: Vec<Box<str>> = Vec::new();

        for (ok, ov) in overrides.iter() {
            let (o_scope, o_subkey) = parse_key_scope(ok);
            for (ek, ev) in &self.entries {
                let (e_scope, e_subkey) = parse_key_scope(ek.as_ref());
                if e_scope != o_scope {
                    continue;
                }
                let should_remove = e_subkey == o_subkey
                    || (matches!(o_scope, KeyScope::Global | KeyScope::Format(_))
                        && if ov.is_none() {
                            (is_fidelity_group_key(o_subkey) && is_fidelity_group_key(e_subkey))
                                || (is_effort_group_key(o_subkey) && is_effort_group_key(e_subkey))
                                || (o_subkey == "gain_map_render"
                                    && e_subkey == "gain_map_target_headroom")
                        } else if o_subkey == "lossless" {
                            if ov.as_bool() == Some(false) {
                                e_subkey == "fidelity"
                                    || (e_subkey == "lossless" && ev.as_bool() == Some(true))
                            } else {
                                is_fidelity_group_key(e_subkey)
                            }
                        } else {
                            (is_fidelity_group_key(o_subkey) && is_fidelity_group_key(e_subkey))
                                || (is_effort_group_key(o_subkey) && is_effort_group_key(e_subkey))
                                || (o_subkey == "gain_map_render"
                                    && matches!(ov.as_str(), Some("base_only" | "components"))
                                    && e_subkey == "gain_map_target_headroom")
                                || (o_subkey == "gain_map_target_headroom"
                                    && e_subkey == "gain_map_render"
                                    && matches!(ev.as_str(), Some("base_only" | "components")))
                        });

                if should_remove {
                    to_remove.push(ek.clone());
                }
            }
        }

        for k in to_remove {
            self.entries.remove(k.as_ref());
        }

        for (ok, ov) in overrides.iter() {
            if ov.is_some() {
                self.entries.insert(ok.into(), ov.clone());
            }
        }

        if overrides.namespace_policy == NamespacePolicy::IgnoreForeign {
            self.namespace_policy = NamespacePolicy::IgnoreForeign;
        }
    }

    /// Return a copy of `self` with `overrides` merged on top (see [`merge`](Self::merge)).
    #[must_use]
    pub fn merged_with(&self, overrides: &ParamMap) -> ParamMap {
        let mut merged = self.clone();
        merged.merge(overrides);
        merged
    }

    /// Convert a `zennode` 0.1 [`zennode_01::ParamMap`] into a [`ParamMap`].
    #[cfg(feature = "zennode-01")]
    pub fn try_from_zennode(map: &zennode_01::ParamMap) -> Result<Self, ParamParseError> {
        let mut out = Self::new();
        for (key, value) in map {
            let converted = ParamValue::try_from_zennode(value).map_err(|detail| {
                ParamParseError::InvalidValue {
                    key: key.as_str().into(),
                    detail,
                }
            })?;
            out.insert(key.as_str(), converted);
        }
        Ok(out)
    }

    /// Extract all parameters from a `zennode` 0.1 [`zennode_01::NodeInstance`]
    /// into a [`ParamMap`].
    #[cfg(feature = "zennode-01")]
    pub fn from_zennode_instance(
        node: &dyn zennode_01::NodeInstance,
    ) -> Result<Self, ParamParseError> {
        let map = node.to_params();
        Self::try_from_zennode(&map)
    }

    /// Parse canonical `(key, value)` string pairs into a typed [`ParamMap`]
    /// guided by `custom_schema` and [`EncodeParams::standard_param_schema`].
    ///
    /// Sets the returned map's [`namespace_policy`](Self::namespace_policy) to
    /// `namespace_policy`.
    ///
    /// - Keys are preserved verbatim (canonical `snake_case`, with optional
    ///   `<fmt>.` prefix).
    /// - Looks up the expected [`ParamKind`] with codec `custom_schema` taking
    ///   priority over format-scoped standard keys.
    /// - Parses booleans strictly as `"true"` / `"false"`, integers as `i64`,
    ///   and floats as finite `f64` via [`ParamKind::parse_str`].
    /// - Under [`NamespacePolicy::IgnoreForeign`], skips foreign `<other_fmt>.*`
    ///   keys before type coercion.
    /// - Leaves unrecognized keys as [`ParamValue::Str`] so downstream schema
    ///   validation reports [`ParamParseError::UnknownKey`] cleanly.
    pub fn from_str_pairs_for_encode<'a, I>(
        pairs: I,
        target_format: Option<ImageFormat>,
        custom_schema: &[ParamDescriptor],
        namespace_policy: NamespacePolicy,
    ) -> Result<Self, ParamParseError>
    where
        I: IntoIterator<Item = (&'a str, &'a str)>,
    {
        let mut map = Self::new().with_namespace_policy(namespace_policy);
        for (key, raw_val) in pairs {
            let Some(val) = coerce_encode_str_pair(
                key,
                raw_val,
                target_format,
                custom_schema,
                namespace_policy,
            )?
            else {
                continue;
            };
            map.insert(key, val);
        }
        Ok(map)
    }

    /// Parse canonical `(key, value)` string pairs into a typed [`ParamMap`]
    /// guided by `custom_schema` and [`DecodeParams::standard_param_schema`].
    ///
    /// Follows the same canonical key matching, custom-schema priority,
    /// foreign-namespace skipping under [`NamespacePolicy::IgnoreForeign`], and
    /// pass-through of unrecognized keys as
    /// [`from_str_pairs_for_encode`](Self::from_str_pairs_for_encode).
    pub fn from_str_pairs_for_decode<'a, I>(
        pairs: I,
        target_format: Option<ImageFormat>,
        custom_schema: &[ParamDescriptor],
        namespace_policy: NamespacePolicy,
    ) -> Result<Self, ParamParseError>
    where
        I: IntoIterator<Item = (&'a str, &'a str)>,
    {
        let targets = target_format.as_slice();
        from_str_pairs_for_decode_formats(pairs, targets, custom_schema, namespace_policy)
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
    /// A parameter value was invalid (e.g. `NaN`, empty subkey, string parse
    /// failure, or duplicate namespaced/unprefixed custom key).
    InvalidValue {
        /// Parameter key.
        key: Box<str>,
        /// Explanation of why the value was rejected.
        detail: Cow<'static, str>,
    },
    /// Two mutually exclusive standard keys were supplied in the same scope.
    ConflictingKeys {
        /// First conflicting key.
        first: &'static str,
        /// Second conflicting key.
        second: &'static str,
    },
    /// A format-namespaced key targeted a different format under
    /// [`NamespacePolicy::RejectForeign`] with a strict [`ConflictPolicy`]
    /// (`Strict` or `PreferCustom`).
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
// NamespacePolicy, SplitEncodeMap, SplitDecodeMap & standard parsing
// ===========================================================================

/// Policy for handling format-namespaced keys (`"<other_fmt>.<subkey>"`) that
/// target a different format than the active target codec.
///
/// Orthogonal to [`ConflictPolicy`]: setting [`NamespacePolicy::IgnoreForeign`]
/// skips foreign format prefixes (such as `jpeg.*` and `webp.*` when encoding
/// PNG from a shared multi-codec preset) without weakening
/// [`ConflictPolicy::Strict`] validation on the active target codec.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum NamespacePolicy {
    /// Reject keys prefixed with a different known format (returns
    /// [`ParamParseError::ForeignNamespace`], unless encode [`ConflictPolicy`]
    /// is [`ConflictPolicy::PreferStandard`] or
    /// [`ConflictPolicy::SnapToSupported`]).
    #[default]
    RejectForeign,
    /// Skip keys prefixed with a different known format and record them in
    /// `ignored_foreign_namespaces`, while keeping strict validation on the
    /// active codec.
    IgnoreForeign,
}

/// Result of splitting a [`ParamMap`] into standard [`EncodeParams`], target
/// codec custom parameters, and any foreign-format namespaced keys skipped
/// under [`NamespacePolicy::IgnoreForeign`] or a permissive [`ConflictPolicy`].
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

    /// Full foreign-namespaced keys (e.g. `"webp.sns"`) skipped under
    /// [`NamespacePolicy::IgnoreForeign`] or because the active
    /// [`ConflictPolicy`] was [`ConflictPolicy::PreferStandard`] or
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

/// Result of splitting a [`ParamMap`] into standard [`DecodeParams`], target
/// codec custom parameters, and any foreign-format namespaced keys skipped
/// under [`NamespacePolicy::IgnoreForeign`].
#[derive(Clone, Debug, PartialEq)]
pub struct SplitDecodeMap {
    standard: DecodeParams,
    custom: ParamMap,
    ignored_foreign_namespaces: Vec<Box<str>>,
}

impl SplitDecodeMap {
    /// Parsed standard [`DecodeParams`] overrides.
    #[inline]
    #[must_use]
    pub const fn standard(&self) -> &DecodeParams {
        &self.standard
    }

    /// Remaining codec-specific custom parameters (with matching `<fmt>.`
    /// prefixes stripped when a target format was supplied).
    #[inline]
    #[must_use]
    pub const fn custom(&self) -> &ParamMap {
        &self.custom
    }

    /// Full foreign-namespaced keys skipped under
    /// [`NamespacePolicy::IgnoreForeign`].
    #[inline]
    #[must_use]
    pub fn ignored_foreign_namespaces(&self) -> &[Box<str>] {
        &self.ignored_foreign_namespaces
    }

    /// Consume this split result into `(standard, custom, ignored_foreign_namespaces)`.
    #[inline]
    #[must_use]
    pub fn into_parts(self) -> (DecodeParams, ParamMap, Vec<Box<str>>) {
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
        "Request mathematically lossless encoding (`true` for lossless, `false` to override lossless)",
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

static STANDARD_DECODE_PARAM_SCHEMA: [ParamDescriptor; 6] = [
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
    ParamDescriptor::enumeration(
        "conflict_policy",
        CONFLICT_POLICY_VARIANTS,
        "Policy for resolving foreign custom params and foreign namespaces",
    )
    .with_default_str("strict"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyScope<'a> {
    Global,
    Format(ImageFormat),
    OtherPrefix(&'a str),
}

fn parse_key_scope(key: &str) -> (KeyScope<'_>, &str) {
    if let Some((prefix, subkey)) = key.split_once('.') {
        if let Some(fmt) = known_format_from_prefix(prefix) {
            (KeyScope::Format(fmt), subkey)
        } else {
            (KeyScope::OtherPrefix(prefix), subkey)
        }
    } else {
        (KeyScope::Global, key)
    }
}

const fn is_fidelity_group_key(subkey: &str) -> bool {
    matches!(
        subkey.as_bytes(),
        b"lossless"
            | b"fidelity"
            | b"quality"
            | b"codec_quality"
            | b"approx_zensim_a"
            | b"approx_zensim_b"
            | b"approx_ssim2"
            | b"approx_butteraugli"
    )
}

const fn is_effort_group_key(subkey: &str) -> bool {
    matches!(subkey.as_bytes(), b"effort" | b"generic_effort")
}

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
        "pnm" | "pam" | "ppm" | "pgm" | "pbm" => Some(ImageFormat::Pnm),
        "farbfeld" | "ff" => Some(ImageFormat::Farbfeld),
        "exr" | "openexr" => Some(ImageFormat::Exr),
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

/// Whether `prefix` matches `format` (either built-in alias or custom format).
fn prefix_matches_format(prefix: &str, format: ImageFormat) -> bool {
    known_format_from_prefix(prefix) == Some(format) || matches_custom_format_prefix(prefix, format)
}

fn find_descriptor<'a>(schema: &'a [ParamDescriptor], key: &str) -> Option<&'a ParamDescriptor> {
    schema.iter().find(|d| d.key() == key)
}

fn parse_kind_for_key(
    key: &str,
    kind: ParamKind,
    raw: &str,
) -> Result<ParamValue, ParamParseError> {
    kind.parse_str(raw)
        .map_err(|detail| ParamParseError::InvalidValue {
            key: key.into(),
            detail,
        })
}

fn coerce_encode_str_pair(
    key: &str,
    raw: &str,
    target_format: Option<ImageFormat>,
    custom_schema: &[ParamDescriptor],
    namespace_policy: NamespacePolicy,
) -> Result<Option<ParamValue>, ParamParseError> {
    // Format-scoped keys `<prefix>.<subkey>` when target_format is known.
    if let Some(target_fmt) = target_format
        && let Some((prefix, subkey)) = key.split_once('.')
    {
        if prefix_matches_format(prefix, target_fmt) {
            if subkey.is_empty() {
                return Ok(Some(ParamValue::Str(Cow::Owned(String::from(raw)))));
            }
            // Priority 1: codec custom schema wins.
            if let Some(desc) = find_descriptor(custom_schema, subkey) {
                return parse_kind_for_key(key, desc.kind(), raw).map(Some);
            }
            // Priority 2: canonical format-scoped standard encode keys (excluding global `conflict_policy`).
            if subkey != "conflict_policy"
                && let Some(desc) = find_descriptor(&STANDARD_ENCODE_PARAM_SCHEMA, subkey)
            {
                return parse_kind_for_key(key, desc.kind(), raw).map(Some);
            }
            // Priority 3: unknown custom subkey -> keep as Str for UnknownKey reporting.
            return Ok(Some(ParamValue::Str(Cow::Owned(String::from(raw)))));
        }
        if known_format_from_prefix(prefix).is_some() {
            if namespace_policy == NamespacePolicy::IgnoreForeign {
                return Ok(None);
            }
            // Keep as raw Str so split_param_map_for_schema reports ForeignNamespace cleanly.
            return Ok(Some(ParamValue::Str(Cow::Owned(String::from(raw)))));
        }
    }

    // Unprefixed canonical standard encode keys.
    if let Some(desc) = find_descriptor(&STANDARD_ENCODE_PARAM_SCHEMA, key) {
        return parse_kind_for_key(key, desc.kind(), raw).map(Some);
    }

    // Codec custom schema.
    if let Some(desc) = find_descriptor(custom_schema, key) {
        return parse_kind_for_key(key, desc.kind(), raw).map(Some);
    }

    // Unrecognized key -> preserve as Str so validate_against_schema reports UnknownKey.
    Ok(Some(ParamValue::Str(Cow::Owned(String::from(raw)))))
}

fn coerce_decode_str_pair(
    key: &str,
    raw: &str,
    target_formats: &[ImageFormat],
    custom_schema: &[ParamDescriptor],
    namespace_policy: NamespacePolicy,
) -> Result<Option<ParamValue>, ParamParseError> {
    if !target_formats.is_empty()
        && let Some((prefix, subkey)) = key.split_once('.')
    {
        let matched_target = target_formats
            .iter()
            .any(|&fmt| prefix_matches_format(prefix, fmt));
        if matched_target {
            if subkey.is_empty() {
                return Ok(Some(ParamValue::Str(Cow::Owned(String::from(raw)))));
            }
            // Priority 1: codec custom schema wins.
            if let Some(desc) = find_descriptor(custom_schema, subkey) {
                return parse_kind_for_key(key, desc.kind(), raw).map(Some);
            }
            // Priority 2: canonical format-scoped standard decode keys (excluding global `conflict_policy`).
            if subkey != "conflict_policy"
                && let Some(desc) = find_descriptor(&STANDARD_DECODE_PARAM_SCHEMA, subkey)
            {
                return parse_kind_for_key(key, desc.kind(), raw).map(Some);
            }
            // Priority 3: unknown custom subkey.
            return Ok(Some(ParamValue::Str(Cow::Owned(String::from(raw)))));
        }
        if known_format_from_prefix(prefix).is_some() {
            if namespace_policy == NamespacePolicy::IgnoreForeign {
                return Ok(None);
            }
            return Ok(Some(ParamValue::Str(Cow::Owned(String::from(raw)))));
        }
    }

    // Unprefixed canonical standard decode keys.
    if let Some(desc) = find_descriptor(&STANDARD_DECODE_PARAM_SCHEMA, key) {
        return parse_kind_for_key(key, desc.kind(), raw).map(Some);
    }

    // Codec custom schema.
    if let Some(desc) = find_descriptor(custom_schema, key) {
        return parse_kind_for_key(key, desc.kind(), raw).map(Some);
    }

    Ok(Some(ParamValue::Str(Cow::Owned(String::from(raw)))))
}

pub(crate) fn from_str_pairs_for_decode_formats<'a, I>(
    pairs: I,
    target_formats: &[ImageFormat],
    custom_schema: &[ParamDescriptor],
    namespace_policy: NamespacePolicy,
) -> Result<ParamMap, ParamParseError>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let mut map = ParamMap::new().with_namespace_policy(namespace_policy);
    for (key, raw_val) in pairs {
        let Some(val) = coerce_decode_str_pair(
            key,
            raw_val,
            target_formats,
            custom_schema,
            namespace_policy,
        )?
        else {
            continue;
        };
        map.insert(key, val);
    }
    Ok(map)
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

fn parse_decode_complexity(
    key: &str,
    value: &ParamValue,
) -> Result<DecodeComplexity, ParamParseError> {
    let Some(s) = value.as_str() else {
        return Err(ParamParseError::WrongType {
            key: key.into(),
            expected: "str",
            actual: value.type_name(),
        });
    };
    match s {
        "fastest" => Ok(DecodeComplexity::Fastest),
        "fast" => Ok(DecodeComplexity::Fast),
        "normal" => Ok(DecodeComplexity::Normal),
        "unconstrained" => Ok(DecodeComplexity::Unconstrained),
        _ => Err(ParamParseError::InvalidEnumVariant {
            key: key.into(),
            value: s.into(),
            allowed: DECODE_COMPLEXITY_VARIANTS,
        }),
    }
}

fn parse_alpha_quality(key: &str, value: &ParamValue) -> Result<f32, ParamParseError> {
    let aq = parse_finite_f32(key, value)?;
    if !(0.0..=100.0).contains(&aq) {
        return Err(ParamParseError::OutOfRange {
            key: key.into(),
            detail: Cow::Owned(format!("alpha_quality {aq} is outside [0.0, 100.0]")),
        });
    }
    Ok(aq)
}

fn parse_generic_effort_i32(key: &str, value: &ParamValue) -> Result<i32, ParamParseError> {
    match value {
        ParamValue::Int(i) => i32::try_from(*i).map_err(|_| ParamParseError::OutOfRange {
            key: key.into(),
            detail: Cow::Owned(format!("value {i} is outside [{}, {}]", i32::MIN, i32::MAX)),
        }),
        _ => Err(ParamParseError::WrongType {
            key: key.into(),
            expected: "int",
            actual: value.type_name(),
        }),
    }
}

fn parse_fixed_effort(key: &str, value: &ParamValue) -> Result<Effort, ParamParseError> {
    let level = parse_finite_f32(key, value)?;
    let effort = Effort::Fixed(level);
    if effort.validate().is_err() {
        return Err(ParamParseError::OutOfRange {
            key: key.into(),
            detail: Cow::Owned(format!("effort {level} must be >= 0.0")),
        });
    }
    Ok(effort)
}

fn parse_bool_param(key: &str, value: &ParamValue) -> Result<bool, ParamParseError> {
    match value {
        ParamValue::Bool(b) => Ok(*b),
        _ => Err(ParamParseError::WrongType {
            key: key.into(),
            expected: "bool",
            actual: value.type_name(),
        }),
    }
}

fn parse_orientation_enum(
    key: &str,
    value: &ParamValue,
) -> Result<OrientationHint, ParamParseError> {
    let Some(s) = value.as_str() else {
        return Err(ParamParseError::WrongType {
            key: key.into(),
            expected: "str",
            actual: value.type_name(),
        });
    };
    match s {
        "preserve" => Ok(OrientationHint::Preserve),
        "correct" | "apply" => Ok(OrientationHint::Correct),
        "ignore" => Ok(OrientationHint::ExactTransform(Orientation::Identity)),
        _ => Err(ParamParseError::InvalidEnumVariant {
            key: key.into(),
            value: s.into(),
            allowed: ORIENTATION_VARIANTS,
        }),
    }
}

fn parse_start_frame_index(key: &str, value: &ParamValue) -> Result<u32, ParamParseError> {
    match value {
        ParamValue::Int(i) => u32::try_from(*i).map_err(|_| ParamParseError::OutOfRange {
            key: key.into(),
            detail: Cow::Owned(format!("start_frame_index {i} must be in 0..={}", u32::MAX)),
        }),
        _ => Err(ParamParseError::WrongType {
            key: key.into(),
            expected: "int",
            actual: value.type_name(),
        }),
    }
}

fn parse_gain_map_render(key: &str, value: &ParamValue) -> Result<GainMapRender, ParamParseError> {
    let Some(s) = value.as_str() else {
        return Err(ParamParseError::WrongType {
            key: key.into(),
            expected: "str",
            actual: value.type_name(),
        });
    };
    match s {
        "base_only" => Ok(GainMapRender::BaseOnly),
        "reconstruct_hdr" => Ok(GainMapRender::ReconstructHdr {
            target_headroom: None,
        }),
        "components" => Ok(GainMapRender::Components),
        _ => Err(ParamParseError::InvalidEnumVariant {
            key: key.into(),
            value: s.into(),
            allowed: GAIN_MAP_RENDER_VARIANTS,
        }),
    }
}

fn parse_gain_map_headroom(key: &str, value: &ParamValue) -> Result<f32, ParamParseError> {
    let headroom = parse_finite_f32(key, value)?;
    if headroom <= 0.0 {
        return Err(ParamParseError::OutOfRange {
            key: key.into(),
            detail: Cow::Owned(format!("gain_map_target_headroom {headroom} must be > 0.0")),
        });
    }
    Ok(headroom)
}

#[derive(Default)]
struct ScopeFidelity {
    lossless_false_key: Option<&'static str>,
    target_key: Option<&'static str>,
    target: Option<Fidelity>,
}

impl ScopeFidelity {
    fn set_target(&mut self, key: &'static str, target: Fidelity) -> Result<(), ParamParseError> {
        if let Some(first) = self.target_key {
            return Err(ParamParseError::ConflictingKeys { first, second: key });
        }
        if matches!(target, Fidelity::Lossless)
            && let Some(first) = self.lossless_false_key
        {
            return Err(ParamParseError::ConflictingKeys { first, second: key });
        }
        self.target_key = Some(key);
        self.target = Some(target);
        Ok(())
    }

    fn set_explicit_lossy(&mut self, key: &'static str) -> Result<(), ParamParseError> {
        if let Some(first) = self.lossless_false_key {
            return Err(ParamParseError::ConflictingKeys { first, second: key });
        }
        if matches!(self.target, Some(Fidelity::Lossless))
            && let Some(first) = self.target_key
        {
            return Err(ParamParseError::ConflictingKeys { first, second: key });
        }
        self.lossless_false_key = Some(key);
        Ok(())
    }
}

fn resolve_gain_map_scope(
    render: Option<GainMapRender>,
    headroom: Option<f32>,
) -> Result<Option<GainMapRender>, ParamParseError> {
    match (render, headroom) {
        (Some(GainMapRender::ReconstructHdr { .. }), h) => {
            Ok(Some(GainMapRender::ReconstructHdr { target_headroom: h }))
        }
        (Some(_), Some(_)) => Err(ParamParseError::ConflictingKeys {
            first: "gain_map_render",
            second: "gain_map_target_headroom",
        }),
        (Some(other), None) => Ok(Some(other)),
        (None, Some(h)) => Ok(Some(GainMapRender::ReconstructHdr {
            target_headroom: Some(h),
        })),
        (None, None) => Ok(None),
    }
}

impl EncodeParams {
    /// Static schema describing the standard encode parameter keys recognized
    /// by [`split_param_map`](Self::split_param_map) and
    /// [`split_param_map_for_schema`](Self::split_param_map_for_schema).
    #[must_use]
    pub const fn standard_param_schema() -> &'static [ParamDescriptor] {
        &STANDARD_ENCODE_PARAM_SCHEMA
    }

    /// Split a dynamic [`ParamMap`] into standard [`EncodeParams`], remaining
    /// target-codec custom parameters, and any ignored foreign-format
    /// namespaced keys.
    ///
    /// Delegates to [`split_param_map_for_schema`](Self::split_param_map_for_schema)
    /// with an empty custom schema (`&[]`), honoring `map.namespace_policy()`
    /// (and [`ConflictPolicy::PreferStandard`] / [`ConflictPolicy::SnapToSupported`]
    /// to ignore foreign namespaces).
    pub fn split_param_map(
        map: &ParamMap,
        target_format: Option<ImageFormat>,
    ) -> Result<SplitEncodeMap, ParamParseError> {
        Self::split_param_map_for_schema(map, target_format, &[])
    }

    /// Schema-aware split of a dynamic [`ParamMap`] into standard [`EncodeParams`],
    /// remaining target-codec custom parameters, and any ignored foreign-format
    /// namespaced keys.
    ///
    /// Honors [`ParamMap::namespace_policy`]. Any known key whose value is
    /// [`ParamValue::None`] is treated as unset (no-op / inherit template
    /// default); unknown keys with [`ParamValue::None`] are passed through to
    /// `custom` so schema validation rejects them with
    /// [`ParamParseError::UnknownKey`].
    ///
    /// # Standard keys
    ///
    /// - **Fidelity** (mutually exclusive at the same scope; format-scoped
    ///   `<fmt>.*` overrides global scope):
    ///   - `"lossless"`: `Bool(true)` → [`Fidelity::Lossless`]; `Bool(false)` →
    ///     explicit lossy override (clears inherited global `lossless=true`,
    ///     coexists with same-scope lossy targets, conflicts only with
    ///     same-scope `lossless=true` or `fidelity="lossless"`).
    ///   - `"fidelity"`: `"lossless"` → [`Fidelity::Lossless`].
    ///   - `"quality"` / `"codec_quality"`: finite number → [`Fidelity::codec_quality`].
    ///   - `"approx_zensim_a"`: finite number → [`Fidelity::zensim_a`].
    ///   - `"approx_zensim_b"`: finite number → [`Fidelity::zensim_b`].
    ///   - `"approx_ssim2"`: finite number → [`Fidelity::ssim2`].
    ///   - `"approx_butteraugli"`: finite number → [`Fidelity::butteraugli`].
    /// - **Effort** (format-scoped `<fmt>.effort` / `<fmt>.generic_effort`
    ///   overrides global effort):
    ///   - `"effort"`: finite non-negative number → [`Effort::Fixed`].
    ///   - `"generic_effort"`: `i32` integer → [`EncodeParams::with_generic_effort`].
    /// - **Decode complexity**:
    ///   - `"decode_complexity"`: `"fastest" | "fast" | "normal" | "unconstrained"`.
    /// - **Other standard knobs**:
    ///   - `"alpha_quality"`: finite number in `0.0..=100.0`.
    ///   - `"prefer_streaming"`: `Bool`.
    ///   - `"conflict_policy"`: `"strict" | "prefer_standard" | "prefer_custom" | "snap_to_supported"`.
    ///
    /// # Format-scoped priority (`"<fmt>.<subkey>"`)
    ///
    /// When `target_format` is `Some(fmt)` and `<fmt>` matches `fmt`:
    /// 1. **Codec custom schema wins:** if `custom_schema` declares `subkey`,
    ///    it routes to `custom` (for example, `png.quality` when a PNG encoder
    ///    declares `"quality"` in its custom schema).
    /// 2. **Format-scoped standard override:** else if `subkey` is a canonical
    ///    standard encode key (excluding global `conflict_policy`), it
    ///    overrides any unprefixed global key in the same parameter group.
    /// 3. **Unknown custom key:** otherwise `subkey` routes to `custom` so
    ///    downstream schema validation reports [`ParamParseError::UnknownKey`].
    ///
    /// Foreign `<other_fmt>.*` keys are skipped and recorded in
    /// [`SplitEncodeMap::ignored_foreign_namespaces`] under
    /// [`NamespacePolicy::IgnoreForeign`] (without weakening [`ConflictPolicy::Strict`]
    /// on the active codec) or under [`ConflictPolicy::PreferStandard`] /
    /// [`ConflictPolicy::SnapToSupported`], and rejected with
    /// [`ParamParseError::ForeignNamespace`] otherwise.
    pub fn split_param_map_for_schema(
        map: &ParamMap,
        target_format: Option<ImageFormat>,
        custom_schema: &[ParamDescriptor],
    ) -> Result<SplitEncodeMap, ParamParseError> {
        // Pass 1: parse `conflict_policy` first so foreign-namespace handling
        // is independent of alphabetical key order.
        let policy = match map.get("conflict_policy") {
            Some(val) if val.is_some() => parse_conflict_policy(val)?,
            _ => ConflictPolicy::Strict,
        };
        let ignore_foreign = map.namespace_policy() == NamespacePolicy::IgnoreForeign
            || matches!(
                policy,
                ConflictPolicy::PreferStandard | ConflictPolicy::SnapToSupported
            );

        let mut standard = EncodeParams::new().with_conflict_policy(policy);
        let mut custom = ParamMap::new();
        let mut ignored_foreign_namespaces: Vec<Box<str>> = Vec::new();

        // Global scope accumulators
        let mut global_fidelity = ScopeFidelity::default();
        let mut global_effort: Option<Effort> = None;
        let mut global_generic_effort: Option<i32> = None;
        let mut global_decode_complexity: Option<DecodeComplexity> = None;
        let mut global_alpha_quality: Option<f32> = None;
        let mut global_prefer_streaming: Option<bool> = None;

        // Format-scoped override accumulators (win over global scope)
        let mut fmt_fidelity = ScopeFidelity::default();
        let mut fmt_effort_key: Option<&'static str> = None;
        let mut fmt_effort: Option<Effort> = None;
        let mut fmt_generic_effort: Option<i32> = None;
        let mut fmt_dcx_key: Option<&'static str> = None;
        let mut fmt_decode_complexity: Option<DecodeComplexity> = None;
        let mut fmt_alpha_key: Option<&'static str> = None;
        let mut fmt_alpha_quality: Option<f32> = None;
        let mut fmt_streaming_key: Option<&'static str> = None;
        let mut fmt_prefer_streaming: Option<bool> = None;

        for (key, value) in map.iter() {
            match key {
                "conflict_policy" => {}
                "lossless" => {
                    if value.is_none() {
                        continue;
                    }
                    if parse_bool_param("lossless", value)? {
                        global_fidelity.set_target("lossless", Fidelity::Lossless)?;
                    } else {
                        global_fidelity.set_explicit_lossy("lossless")?;
                    }
                }
                "fidelity" => {
                    if value.is_none() {
                        continue;
                    }
                    match value {
                        ParamValue::Str(s) if s.as_ref() == "lossless" => {
                            global_fidelity.set_target("fidelity", Fidelity::Lossless)?;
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
                    }
                }
                "quality" => {
                    if value.is_none() {
                        continue;
                    }
                    let q = parse_finite_f32("quality", value)?;
                    global_fidelity.set_target("quality", Fidelity::codec_quality(q))?;
                }
                "codec_quality" => {
                    if value.is_none() {
                        continue;
                    }
                    let q = parse_finite_f32("codec_quality", value)?;
                    global_fidelity.set_target("codec_quality", Fidelity::codec_quality(q))?;
                }
                "approx_zensim_a" => {
                    if value.is_none() {
                        continue;
                    }
                    let s = parse_finite_f32("approx_zensim_a", value)?;
                    global_fidelity.set_target("approx_zensim_a", Fidelity::zensim_a(s))?;
                }
                "approx_zensim_b" => {
                    if value.is_none() {
                        continue;
                    }
                    let s = parse_finite_f32("approx_zensim_b", value)?;
                    global_fidelity.set_target("approx_zensim_b", Fidelity::zensim_b(s))?;
                }
                "approx_ssim2" => {
                    if value.is_none() {
                        continue;
                    }
                    let s = parse_finite_f32("approx_ssim2", value)?;
                    global_fidelity.set_target("approx_ssim2", Fidelity::ssim2(s))?;
                }
                "approx_butteraugli" => {
                    if value.is_none() {
                        continue;
                    }
                    let d = parse_finite_f32("approx_butteraugli", value)?;
                    global_fidelity.set_target("approx_butteraugli", Fidelity::butteraugli(d))?;
                }
                "effort" => {
                    if value.is_none() {
                        continue;
                    }
                    global_effort = Some(parse_fixed_effort("effort", value)?);
                }
                "generic_effort" => {
                    if value.is_none() {
                        continue;
                    }
                    global_generic_effort =
                        Some(parse_generic_effort_i32("generic_effort", value)?);
                }
                "decode_complexity" => {
                    if value.is_none() {
                        continue;
                    }
                    global_decode_complexity =
                        Some(parse_decode_complexity("decode_complexity", value)?);
                }
                "alpha_quality" => {
                    if value.is_none() {
                        continue;
                    }
                    global_alpha_quality = Some(parse_alpha_quality("alpha_quality", value)?);
                }
                "prefer_streaming" => {
                    if value.is_none() {
                        continue;
                    }
                    global_prefer_streaming = Some(parse_bool_param("prefer_streaming", value)?);
                }
                _ => {
                    if let Some(target_fmt) = target_format
                        && let Some((prefix, subkey)) = key.split_once('.')
                    {
                        if prefix_matches_format(prefix, target_fmt) {
                            if subkey.is_empty() {
                                return Err(ParamParseError::InvalidValue {
                                    key: key.into(),
                                    detail: Cow::Borrowed(
                                        "format-namespaced key must have a non-empty subkey after '.'",
                                    ),
                                });
                            }
                            // Priority 1: codec custom schema wins over format-scoped standard keys.
                            if find_descriptor(custom_schema, subkey).is_some() {
                                if value.is_none() {
                                    continue;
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
                            // Priority 2: canonical format-scoped standard encode keys.
                            match subkey {
                                "lossless" => {
                                    if value.is_none() {
                                        continue;
                                    }
                                    if parse_bool_param(key, value)? {
                                        fmt_fidelity.set_target("lossless", Fidelity::Lossless)?;
                                    } else {
                                        fmt_fidelity.set_explicit_lossy("lossless")?;
                                    }
                                    continue;
                                }
                                "fidelity" => {
                                    if value.is_none() {
                                        continue;
                                    }
                                    match value {
                                        ParamValue::Str(s) if s.as_ref() == "lossless" => {
                                            fmt_fidelity
                                                .set_target("fidelity", Fidelity::Lossless)?;
                                        }
                                        ParamValue::Str(s) => {
                                            return Err(ParamParseError::InvalidEnumVariant {
                                                key: key.into(),
                                                value: s.as_ref().into(),
                                                allowed: FIDELITY_VARIANTS,
                                            });
                                        }
                                        _ => {
                                            return Err(ParamParseError::WrongType {
                                                key: key.into(),
                                                expected: "str",
                                                actual: value.type_name(),
                                            });
                                        }
                                    }
                                    continue;
                                }
                                "quality" => {
                                    if value.is_none() {
                                        continue;
                                    }
                                    let q = parse_finite_f32(key, value)?;
                                    fmt_fidelity
                                        .set_target("quality", Fidelity::codec_quality(q))?;
                                    continue;
                                }
                                "codec_quality" => {
                                    if value.is_none() {
                                        continue;
                                    }
                                    let q = parse_finite_f32(key, value)?;
                                    fmt_fidelity
                                        .set_target("codec_quality", Fidelity::codec_quality(q))?;
                                    continue;
                                }
                                "approx_butteraugli" => {
                                    if value.is_none() {
                                        continue;
                                    }
                                    let d = parse_finite_f32(key, value)?;
                                    fmt_fidelity.set_target(
                                        "approx_butteraugli",
                                        Fidelity::butteraugli(d),
                                    )?;
                                    continue;
                                }
                                "approx_ssim2" => {
                                    if value.is_none() {
                                        continue;
                                    }
                                    let s = parse_finite_f32(key, value)?;
                                    fmt_fidelity.set_target("approx_ssim2", Fidelity::ssim2(s))?;
                                    continue;
                                }
                                "approx_zensim_a" => {
                                    if value.is_none() {
                                        continue;
                                    }
                                    let s = parse_finite_f32(key, value)?;
                                    fmt_fidelity
                                        .set_target("approx_zensim_a", Fidelity::zensim_a(s))?;
                                    continue;
                                }
                                "approx_zensim_b" => {
                                    if value.is_none() {
                                        continue;
                                    }
                                    let s = parse_finite_f32(key, value)?;
                                    fmt_fidelity
                                        .set_target("approx_zensim_b", Fidelity::zensim_b(s))?;
                                    continue;
                                }
                                "effort" => {
                                    if value.is_none() {
                                        continue;
                                    }
                                    if let Some(first) = fmt_effort_key {
                                        return Err(ParamParseError::ConflictingKeys {
                                            first,
                                            second: "effort",
                                        });
                                    }
                                    fmt_effort_key = Some("effort");
                                    fmt_effort = Some(parse_fixed_effort(key, value)?);
                                    continue;
                                }
                                "generic_effort" => {
                                    if value.is_none() {
                                        continue;
                                    }
                                    if let Some(first) = fmt_effort_key {
                                        return Err(ParamParseError::ConflictingKeys {
                                            first,
                                            second: "generic_effort",
                                        });
                                    }
                                    fmt_effort_key = Some("generic_effort");
                                    fmt_generic_effort =
                                        Some(parse_generic_effort_i32(key, value)?);
                                    continue;
                                }
                                "alpha_quality" => {
                                    if value.is_none() {
                                        continue;
                                    }
                                    if let Some(first) = fmt_alpha_key {
                                        return Err(ParamParseError::ConflictingKeys {
                                            first,
                                            second: "alpha_quality",
                                        });
                                    }
                                    fmt_alpha_key = Some("alpha_quality");
                                    fmt_alpha_quality = Some(parse_alpha_quality(key, value)?);
                                    continue;
                                }
                                "decode_complexity" => {
                                    if value.is_none() {
                                        continue;
                                    }
                                    if let Some(first) = fmt_dcx_key {
                                        return Err(ParamParseError::ConflictingKeys {
                                            first,
                                            second: "decode_complexity",
                                        });
                                    }
                                    fmt_dcx_key = Some("decode_complexity");
                                    fmt_decode_complexity =
                                        Some(parse_decode_complexity(key, value)?);
                                    continue;
                                }
                                "prefer_streaming" => {
                                    if value.is_none() {
                                        continue;
                                    }
                                    if let Some(first) = fmt_streaming_key {
                                        return Err(ParamParseError::ConflictingKeys {
                                            first,
                                            second: "prefer_streaming",
                                        });
                                    }
                                    fmt_streaming_key = Some("prefer_streaming");
                                    fmt_prefer_streaming = Some(parse_bool_param(key, value)?);
                                    continue;
                                }
                                _ => {}
                            }
                            // Priority 3: unknown custom subkey -> pass through for schema validation.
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
                            if ignore_foreign {
                                ignored_foreign_namespaces.push(key.into());
                                continue;
                            }
                            return Err(ParamParseError::ForeignNamespace {
                                prefix: prefix.into(),
                                target_format: target_fmt,
                            });
                        }
                    }
                    if find_descriptor(custom_schema, key).is_some() && value.is_none() {
                        continue;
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

        // Merge format-scoped overrides over global scope.
        let final_fidelity = match (fmt_fidelity.target, fmt_fidelity.lossless_false_key) {
            (Some(target), _) => Some(target),
            (None, Some(_)) => match global_fidelity.target {
                Some(Fidelity::Lossless) | None => None,
                Some(lossy) => Some(lossy),
            },
            (None, None) => global_fidelity.target,
        };
        if let Some(target) = final_fidelity {
            standard = standard.with_fidelity(target);
        }

        if fmt_effort_key.is_some() {
            if let Some(eff) = fmt_effort {
                standard = standard.with_effort(eff);
            }
            if let Some(ge) = fmt_generic_effort {
                standard = standard.with_generic_effort(ge);
            }
        } else {
            if let Some(eff) = global_effort {
                standard = standard.with_effort(eff);
            }
            if let Some(ge) = global_generic_effort {
                standard = standard.with_generic_effort(ge);
            }
        }

        if let Some(dcx) = fmt_decode_complexity.or(global_decode_complexity) {
            standard = standard.with_decode_complexity(dcx);
        }
        if let Some(aq) = fmt_alpha_quality.or(global_alpha_quality) {
            standard = standard.with_alpha_quality(aq);
        }
        if let Some(ps) = fmt_prefer_streaming.or(global_prefer_streaming) {
            standard = standard.with_prefer_streaming(ps);
        }

        Ok(SplitEncodeMap {
            standard,
            custom,
            ignored_foreign_namespaces,
        })
    }
}

pub(crate) fn split_decode_param_map_for_formats(
    map: &ParamMap,
    target_formats: &[ImageFormat],
    custom_schema: &[ParamDescriptor],
) -> Result<SplitDecodeMap, ParamParseError> {
    let policy = match map.get("conflict_policy") {
        Some(val) if val.is_some() => parse_conflict_policy(val)?,
        _ => ConflictPolicy::Strict,
    };
    let ignore_foreign = map.namespace_policy() == NamespacePolicy::IgnoreForeign
        || matches!(
            policy,
            ConflictPolicy::PreferStandard | ConflictPolicy::SnapToSupported
        );

    let mut params = DecodeParams::new().with_conflict_policy(policy);
    let mut custom = ParamMap::new();
    let mut ignored_foreign_namespaces: Vec<Box<str>> = Vec::new();

    // Global scope accumulators
    let mut global_prefer_streaming: Option<bool> = None;
    let mut global_orientation: Option<OrientationHint> = None;
    let mut global_start_frame: Option<u32> = None;
    let mut global_gain_map_render: Option<GainMapRender> = None;
    let mut global_target_headroom: Option<f32> = None;

    // Format-scoped override accumulators
    let mut fmt_streaming_key: Option<&'static str> = None;
    let mut fmt_prefer_streaming: Option<bool> = None;
    let mut fmt_orient_key: Option<&'static str> = None;
    let mut fmt_orientation: Option<OrientationHint> = None;
    let mut fmt_start_frame_key: Option<&'static str> = None;
    let mut fmt_start_frame: Option<u32> = None;
    let mut fmt_gm_render_key: Option<&'static str> = None;
    let mut fmt_gain_map_render: Option<GainMapRender> = None;
    let mut fmt_gm_headroom_key: Option<&'static str> = None;
    let mut fmt_target_headroom: Option<f32> = None;

    for (key, value) in map.iter() {
        match key {
            "conflict_policy" => {}
            "prefer_streaming" => {
                if value.is_none() {
                    continue;
                }
                global_prefer_streaming = Some(parse_bool_param("prefer_streaming", value)?);
            }
            "orientation" => {
                if value.is_none() {
                    continue;
                }
                global_orientation = Some(parse_orientation_enum("orientation", value)?);
            }
            "start_frame_index" => {
                if value.is_none() {
                    continue;
                }
                global_start_frame = Some(parse_start_frame_index("start_frame_index", value)?);
            }
            "gain_map_render" => {
                if value.is_none() {
                    continue;
                }
                global_gain_map_render = Some(parse_gain_map_render("gain_map_render", value)?);
            }
            "gain_map_target_headroom" => {
                if value.is_none() {
                    continue;
                }
                global_target_headroom =
                    Some(parse_gain_map_headroom("gain_map_target_headroom", value)?);
            }
            _ => {
                if !target_formats.is_empty()
                    && let Some((prefix, subkey)) = key.split_once('.')
                {
                    let matched_target = target_formats
                        .iter()
                        .any(|&fmt| prefix_matches_format(prefix, fmt));
                    if matched_target {
                        if subkey.is_empty() {
                            return Err(ParamParseError::InvalidValue {
                                key: key.into(),
                                detail: Cow::Borrowed(
                                    "format-namespaced key must have a non-empty subkey after '.'",
                                ),
                            });
                        }
                        // Priority 1: codec custom schema wins.
                        if find_descriptor(custom_schema, subkey).is_some() {
                            if value.is_none() {
                                continue;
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
                        // Priority 2: canonical format-scoped standard decode keys.
                        match subkey {
                            "prefer_streaming" => {
                                if value.is_none() {
                                    continue;
                                }
                                if let Some(first) = fmt_streaming_key {
                                    return Err(ParamParseError::ConflictingKeys {
                                        first,
                                        second: "prefer_streaming",
                                    });
                                }
                                fmt_streaming_key = Some("prefer_streaming");
                                fmt_prefer_streaming = Some(parse_bool_param(key, value)?);
                                continue;
                            }
                            "orientation" => {
                                if value.is_none() {
                                    continue;
                                }
                                if let Some(first) = fmt_orient_key {
                                    return Err(ParamParseError::ConflictingKeys {
                                        first,
                                        second: "orientation",
                                    });
                                }
                                fmt_orient_key = Some("orientation");
                                fmt_orientation = Some(parse_orientation_enum(key, value)?);
                                continue;
                            }
                            "start_frame_index" => {
                                if value.is_none() {
                                    continue;
                                }
                                if let Some(first) = fmt_start_frame_key {
                                    return Err(ParamParseError::ConflictingKeys {
                                        first,
                                        second: "start_frame_index",
                                    });
                                }
                                fmt_start_frame_key = Some("start_frame_index");
                                fmt_start_frame = Some(parse_start_frame_index(key, value)?);
                                continue;
                            }
                            "gain_map_render" => {
                                if value.is_none() {
                                    continue;
                                }
                                if let Some(first) = fmt_gm_render_key {
                                    return Err(ParamParseError::ConflictingKeys {
                                        first,
                                        second: "gain_map_render",
                                    });
                                }
                                fmt_gm_render_key = Some("gain_map_render");
                                fmt_gain_map_render = Some(parse_gain_map_render(key, value)?);
                                continue;
                            }
                            "gain_map_target_headroom" => {
                                if value.is_none() {
                                    continue;
                                }
                                if let Some(first) = fmt_gm_headroom_key {
                                    return Err(ParamParseError::ConflictingKeys {
                                        first,
                                        second: "gain_map_target_headroom",
                                    });
                                }
                                fmt_gm_headroom_key = Some("gain_map_target_headroom");
                                fmt_target_headroom = Some(parse_gain_map_headroom(key, value)?);
                                continue;
                            }
                            _ => {}
                        }
                        // Priority 3: unknown custom subkey -> pass through for schema validation.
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
                        if ignore_foreign {
                            ignored_foreign_namespaces.push(key.into());
                            continue;
                        }
                        return Err(ParamParseError::ForeignNamespace {
                            prefix: prefix.into(),
                            target_format: target_formats[0],
                        });
                    }
                }
                if find_descriptor(custom_schema, key).is_some() && value.is_none() {
                    continue;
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

    if let Some(ps) = fmt_prefer_streaming.or(global_prefer_streaming) {
        params = params.with_prefer_streaming(ps);
    }
    if let Some(orient) = fmt_orientation.or(global_orientation) {
        params = params.with_orientation(orient);
    }
    if let Some(idx) = fmt_start_frame.or(global_start_frame) {
        params = params.with_start_frame_index(idx);
    }

    let global_gm = resolve_gain_map_scope(global_gain_map_render, global_target_headroom)?;
    let fmt_gm = resolve_gain_map_scope(fmt_gain_map_render, fmt_target_headroom)?;
    if let Some(gm) = fmt_gm.or(global_gm) {
        params = params.with_gain_map_render(gm);
    }

    Ok(SplitDecodeMap {
        standard: params,
        custom,
        ignored_foreign_namespaces,
    })
}

impl DecodeParams {
    /// Static schema describing the standard decode parameter keys recognized
    /// by [`from_param_map`](Self::from_param_map) and
    /// [`split_param_map_for_schema`](Self::split_param_map_for_schema).
    #[must_use]
    pub const fn standard_param_schema() -> &'static [ParamDescriptor] {
        &STANDARD_DECODE_PARAM_SCHEMA
    }

    /// Schema-aware split of a dynamic [`ParamMap`] into standard [`DecodeParams`],
    /// remaining target-codec custom parameters, and any ignored foreign-format
    /// namespaced keys.
    ///
    /// Honors [`ParamMap::namespace_policy`]. Supports canonical format-scoped
    /// standard decode overrides (`<fmt>.prefer_streaming`,
    /// `<fmt>.orientation`, `<fmt>.start_frame_index`,
    /// `<fmt>.gain_map_render`, `<fmt>.gain_map_target_headroom`). Codec
    /// `custom_schema` keys take priority over format-scoped standard keys.
    pub fn split_param_map_for_schema(
        map: &ParamMap,
        target_format: Option<ImageFormat>,
        custom_schema: &[ParamDescriptor],
    ) -> Result<SplitDecodeMap, ParamParseError> {
        split_decode_param_map_for_formats(map, target_format.as_slice(), custom_schema)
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
    /// - `"conflict_policy"`: `"strict" | "prefer_standard" | "prefer_custom" | "snap_to_supported"`.
    ///
    /// Any unrecognized key is preserved in the returned [`ParamMap`].
    pub fn from_param_map(map: &ParamMap) -> Result<(DecodeParams, ParamMap), ParamParseError> {
        let split = Self::split_param_map_for_schema(map, None, &[])?;
        Ok((split.standard, split.custom))
    }
}

// ===========================================================================
// Optional zennode 0.1 schema synchronization (`feature = "zennode-01"`)
// ===========================================================================

/// Error returned by [`verify_zennode_schema_sync`] when a
/// [`zennode_01::NodeSchema`] drifts from a codec's [`ParamDescriptor`] custom
/// and standard schemas.
#[cfg(feature = "zennode-01")]
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum SchemaSyncError {
    /// A parameter declared in `node_schema` is missing from both
    /// `codec_custom_schema` and `standard_schema`.
    MissingInCodecSchema {
        /// Node schema identifier (`node_schema.id`).
        node_id: &'static str,
        /// Parameter name from `node_schema.params`.
        param: &'static str,
    },
    /// The parameter's kind in `node_schema` is incompatible with the matching
    /// [`ParamDescriptor`] (or uses a non-scalar `zennode` kind).
    KindMismatch {
        /// Node schema identifier (`node_schema.id`).
        node_id: &'static str,
        /// Parameter name.
        param: &'static str,
        /// Expected kind in the `zencodec` schema.
        codec_kind: &'static str,
        /// Actual kind in the `zennode` schema.
        node_kind: &'static str,
    },
    /// Numeric `[min, max]` bounds in `node_schema` mismatch or exceed the
    /// matching [`ParamDescriptor`] bounds.
    BoundsMismatch {
        /// Node schema identifier (`node_schema.id`).
        node_id: &'static str,
        /// Parameter name.
        param: &'static str,
        /// Human-readable bounds comparison detail.
        detail: Cow<'static, str>,
    },
    /// Enum variants in `node_schema` do not match the matching
    /// [`ParamKind::Enum`] variants.
    EnumVariantsMismatch {
        /// Node schema identifier (`node_schema.id`).
        node_id: &'static str,
        /// Parameter name.
        param: &'static str,
        /// Allowed variants in the `zencodec` schema.
        codec_variants: &'static [&'static str],
        /// Variant names declared in the `zennode` schema.
        node_variants: Vec<&'static str>,
    },
}

#[cfg(feature = "zennode-01")]
impl fmt::Display for SchemaSyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingInCodecSchema { node_id, param } => write!(
                f,
                "zennode `{node_id}` parameter `{param}` is not declared in codec custom or standard schema"
            ),
            Self::KindMismatch {
                node_id,
                param,
                codec_kind,
                node_kind,
            } => write!(
                f,
                "zennode `{node_id}` parameter `{param}` has kind `{node_kind}`, expected `{codec_kind}`"
            ),
            Self::BoundsMismatch {
                node_id,
                param,
                detail,
            } => write!(
                f,
                "zennode `{node_id}` parameter `{param}` bounds mismatch: {detail}"
            ),
            Self::EnumVariantsMismatch {
                node_id,
                param,
                codec_variants,
                node_variants,
            } => write!(
                f,
                "zennode `{node_id}` parameter `{param}` enum variants {node_variants:?} do not match codec variants {codec_variants:?}"
            ),
        }
    }
}

#[cfg(feature = "zennode-01")]
impl core::error::Error for SchemaSyncError {}

#[cfg(feature = "zennode-01")]
fn zennode_kind_name(kind: &zennode_01::ParamKind) -> &'static str {
    match kind {
        zennode_01::ParamKind::Float { .. } => "float",
        zennode_01::ParamKind::Int { .. } => "int",
        zennode_01::ParamKind::U32 { .. } => "u32",
        zennode_01::ParamKind::Bool { .. } => "bool",
        zennode_01::ParamKind::Str { .. } => "str",
        zennode_01::ParamKind::Enum { .. } => "enum",
        zennode_01::ParamKind::FloatArray { .. } => "f32_array",
        zennode_01::ParamKind::Color { .. } => "color",
        zennode_01::ParamKind::Json { .. } => "json",
        zennode_01::ParamKind::Object { .. } => "object",
        zennode_01::ParamKind::TaggedUnion { .. } => "tagged_union",
        _ => "unknown",
    }
}

#[cfg(feature = "zennode-01")]
const fn codec_kind_name(kind: ParamKind) -> &'static str {
    match kind {
        ParamKind::Bool => "bool",
        ParamKind::Int { .. } => "int",
        ParamKind::Float { .. } => "float",
        ParamKind::Enum(_) => "enum",
        ParamKind::Str => "str",
    }
}

/// Verify that every parameter in `node_schema.params` stays synchronized with
/// `codec_custom_schema` or `standard_schema` (zero-drift check).
///
/// Lookup follows custom-wins-over-standard priority:
/// - **Matched in `codec_custom_schema`:** requires matching key name,
///   compatible scalar/enum kind, exact numeric bounds (with infinite codec
///   bounds checked as containment), and exact enum variant set equality.
/// - **Matched in `standard_schema`:** requires matching key name, compatible
///   scalar/enum kind, valid node numeric bounds contained within the standard
///   schema bounds (allowing e.g. `quality: 0.0..=100.0` within standard
///   `[-inf, +inf]`), and every node enum variant present in the standard enum.
#[cfg(feature = "zennode-01")]
pub fn verify_zennode_schema_sync(
    codec_custom_schema: &[ParamDescriptor],
    standard_schema: &[ParamDescriptor],
    node_schema: &zennode_01::NodeSchema,
) -> Result<(), SchemaSyncError> {
    let node_id = node_schema.id;
    for np in node_schema.params {
        let (desc, is_custom) = if let Some(d) = find_descriptor(codec_custom_schema, np.name) {
            (d, true)
        } else if let Some(d) = find_descriptor(standard_schema, np.name) {
            (d, false)
        } else {
            return Err(SchemaSyncError::MissingInCodecSchema {
                node_id,
                param: np.name,
            });
        };

        match (desc.kind(), &np.kind) {
            (ParamKind::Bool, zennode_01::ParamKind::Bool { .. })
            | (ParamKind::Str, zennode_01::ParamKind::Str { .. }) => {}
            (
                ParamKind::Int {
                    min: c_min,
                    max: c_max,
                },
                zennode_01::ParamKind::Int {
                    min: n_min,
                    max: n_max,
                    ..
                },
            ) => {
                let n_min = i64::from(*n_min);
                let n_max = i64::from(*n_max);
                let ok = if is_custom {
                    n_min == c_min && n_max == c_max
                } else {
                    n_min <= n_max && n_min >= c_min && n_max <= c_max
                };
                if !ok {
                    return Err(SchemaSyncError::BoundsMismatch {
                        node_id,
                        param: np.name,
                        detail: Cow::Owned(format!(
                            "node [{n_min}, {n_max}] vs codec [{c_min}, {c_max}]"
                        )),
                    });
                }
            }
            (
                ParamKind::Int {
                    min: c_min,
                    max: c_max,
                },
                zennode_01::ParamKind::U32 {
                    min: n_min,
                    max: n_max,
                    ..
                },
            ) => {
                let n_min = i64::from(*n_min);
                let n_max = i64::from(*n_max);
                let ok = if is_custom {
                    n_min == c_min && n_max == c_max
                } else {
                    n_min <= n_max && n_min >= c_min && n_max <= c_max
                };
                if !ok {
                    return Err(SchemaSyncError::BoundsMismatch {
                        node_id,
                        param: np.name,
                        detail: Cow::Owned(format!(
                            "node [{n_min}, {n_max}] vs codec [{c_min}, {c_max}]"
                        )),
                    });
                }
            }
            (
                ParamKind::Float {
                    min: c_min,
                    max: c_max,
                },
                zennode_01::ParamKind::Float {
                    min: n_min,
                    max: n_max,
                    ..
                },
            ) => {
                let n_min_f64 = f64::from(*n_min);
                let n_max_f64 = f64::from(*n_max);
                let ok = if !n_min.is_finite() || !n_max.is_finite() || n_min > n_max {
                    false
                } else if is_custom {
                    let min_ok = if c_min.is_finite() {
                        (c_min as f32) == *n_min
                    } else {
                        n_min_f64 >= c_min
                    };
                    let max_ok = if c_max.is_finite() {
                        (c_max as f32) == *n_max
                    } else {
                        n_max_f64 <= c_max
                    };
                    min_ok && max_ok
                } else {
                    n_min_f64 >= c_min && n_max_f64 <= c_max
                };
                if !ok {
                    return Err(SchemaSyncError::BoundsMismatch {
                        node_id,
                        param: np.name,
                        detail: Cow::Owned(format!(
                            "node [{n_min}, {n_max}] vs codec [{c_min}, {c_max}]"
                        )),
                    });
                }
            }
            (ParamKind::Enum(codec_variants), zennode_01::ParamKind::Enum { variants, .. }) => {
                let node_variants: Vec<&'static str> = variants.iter().map(|v| v.name).collect();
                let all_node_in_codec = node_variants.iter().all(|v| codec_variants.contains(v));
                let all_codec_in_node =
                    !is_custom || codec_variants.iter().all(|v| node_variants.contains(v));
                if !all_node_in_codec || !all_codec_in_node {
                    return Err(SchemaSyncError::EnumVariantsMismatch {
                        node_id,
                        param: np.name,
                        codec_variants,
                        node_variants,
                    });
                }
            }
            (codec_kind, node_kind) => {
                return Err(SchemaSyncError::KindMismatch {
                    node_id,
                    param: np.name,
                    codec_kind: codec_kind_name(codec_kind),
                    node_kind: zennode_kind_name(node_kind),
                });
            }
        }
    }
    Ok(())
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
        assert_eq!(dec_schema.len(), 6);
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
            ("pam", ImageFormat::Pnm),
            ("ppm", ImageFormat::Pnm),
            ("pgm", ImageFormat::Pnm),
            ("pbm", ImageFormat::Pnm),
            ("farbfeld", ImageFormat::Farbfeld),
            ("ff", ImageFormat::Farbfeld),
            ("exr", ImageFormat::Exr),
            ("openexr", ImageFormat::Exr),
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
