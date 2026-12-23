//! Integer code representation and exact sample-depth evidence.
//!
//! Native storage, code depth and padding are independent. Use
//! `zenpixels_convert::codes` to convert native codes to canonical samples.

pub use zenpixels::sample::{
    ChromaSiting, ChromaSubsampling, CodePlane, CodePlaneError, ExactDepth, ExactDepthError,
    SampleEncoding, SampleEncodingError, full_range_grid_nests, narrow_range_grid_nests,
};

/// Changing integer signedness requires a value mapping, even when widening.
/// Float conversions have separate precision and range checks.
pub(crate) fn changes_integer_signedness(
    from: zenpixels::SampleType,
    to: zenpixels::SampleType,
) -> bool {
    from.is_integer() && to.is_integer() && from.is_signed() != to.is_signed()
}
