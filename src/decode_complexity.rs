//! Target decoder complexity for emitted bitstreams.
//!
//! [`DecodeComplexity`] expresses an ordered fast-decode preference from
//! [`Fastest`](DecodeComplexity::Fastest) to
//! [`Unconstrained`](DecodeComplexity::Unconstrained), orthogonally to
//! encode effort, [`Fidelity`](crate::encode::Fidelity),
//! [`with_prefer_streaming`](crate::encode::EncoderConfig::with_prefer_streaming),
//! and [`ResourceLimits::threading`](crate::ResourceLimits::threading).
//!
//! Apply with [`EncoderConfig::try_with_decode_complexity`](crate::encode::EncoderConfig::try_with_decode_complexity)
//! or [`EncodeParams::with_decode_complexity`](crate::encode::EncodeParams::with_decode_complexity),
//! and inspect with [`EncoderConfig::decode_complexity`](crate::encode::EncoderConfig::decode_complexity).
//!
//! # Scope and interaction with [`ResourceLimits`](crate::ResourceLimits)
//!
//! - **Parallel chunking is separate:** multi-threaded decode framing (JPEG
//!   sequential restart markers `DRI`/`RSTn`, AV1 tile grids, JXL groups, PNG
//!   decode segments) is an independent axis from single-stream tool
//!   complexity and is deferred to its own control.
//! - **Independent of [`ResourceLimits::threading`](crate::ResourceLimits::threading):**
//!   encoder thread count controls how encoding runs now, never the decoder-side
//!   complexity profile requested here.
//! - **Fail-closed:** checked `DecodeComplexity` targets must never be silently
//!   dropped to satisfy `ResourceLimits` (refuse with `LimitExceeded` or
//!   [`DecodeComplexityError::Unsupported`]).

use core::fmt;

use crate::capabilities::UnsupportedOperation;
use crate::error::{CategorizedError, ErrorCategory, RequestError};

/// Ordered target decoder complexity profile for an encode operation.
///
/// Orthogonal to encode effort, [`Fidelity`](crate::encode::Fidelity),
/// [`with_prefer_streaming`](crate::encode::EncoderConfig::with_prefer_streaming),
/// and [`ResourceLimits::threading`](crate::ResourceLimits::threading).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum DecodeComplexity {
    /// Aggressive decode-speed optimization prioritizing minimum decoder CPU
    /// and memory over compression ratio (e.g. JXL tier 4, minimal AV1 loop
    /// filters, fastest PNG filtering).
    Fastest,
    /// Significant decode speedup with modest file-size overhead (e.g. AV1
    /// fast-decode profile, JXL `faster_decoding` 1–2, sequential baseline
    /// JPEG, lighter PNG filters).
    Fast,
    /// Moderate, balanced decode-speed vs compression trade-off.
    Balanced,
    /// Typical codec default tools keeping decode cost normal without restricting
    /// standard coding features.
    Normal,
    /// No decoder complexity restriction; maximize compression or fidelity
    /// freely (e.g. progressive JPEG, full AV1 loop filters, JXL tier `0`).
    #[default]
    Unconstrained,
}

/// Why a [`DecodeComplexity`] request was rejected by a configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DecodeComplexityError {
    /// This encoder does not support the requested [`DecodeComplexity`] tier.
    Unsupported,
}

impl fmt::Display for DecodeComplexityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => f.write_str("requested decode complexity tier is not supported"),
        }
    }
}

impl core::error::Error for DecodeComplexityError {}

impl CategorizedError for DecodeComplexityError {
    fn codec_name(&self) -> Option<&'static str> {
        None
    }

    fn category(&self) -> ErrorCategory {
        match self {
            Self::Unsupported => ErrorCategory::Request(RequestError::Unsupported(
                UnsupportedOperation::DecodeComplexity,
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordering_default_and_error_category() {
        assert_eq!(DecodeComplexity::default(), DecodeComplexity::Unconstrained);
        assert!(DecodeComplexity::Fastest < DecodeComplexity::Fast);
        assert!(DecodeComplexity::Fast < DecodeComplexity::Balanced);
        assert!(DecodeComplexity::Balanced < DecodeComplexity::Normal);
        assert!(DecodeComplexity::Normal < DecodeComplexity::Unconstrained);

        assert_eq!(
            DecodeComplexityError::Unsupported.category(),
            ErrorCategory::Request(RequestError::Unsupported(
                UnsupportedOperation::DecodeComplexity,
            ))
        );
    }
}
