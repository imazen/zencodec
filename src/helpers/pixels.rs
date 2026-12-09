//! Bridges between codec declarations and zenpixels' algebraic image spec.

use zenpixels::{
    AlphaMode, ChannelOrder, ColorSpace, PixelFormat, Primaries, SampleLayout, SignalRange,
    Transfer,
};

/// Declare a physical layout before transfer information is available.
///
/// RGB describes BT.709 primaries and unknown transfer. Gray has no primaries.
/// The layout determines alpha and padding. Other channel families retain
/// their native interpretation where layout alone determines it.
pub const fn codec_spec(layout: SampleLayout) -> PixelFormat {
    let order = layout.order();
    let alpha = if order.has_padding_slot() {
        AlphaMode::Undefined
    } else if order.has_alpha_slot() {
        AlphaMode::Straight
    } else {
        AlphaMode::None
    };
    let color = if order.is_rgb_family() {
        ColorSpace::rgb(
            Primaries::Bt709,
            Transfer::Unknown,
            SignalRange::Full,
            alpha,
            None,
        )
    } else if order.is_gray_family() {
        ColorSpace::gray(Transfer::Unknown, SignalRange::Full, alpha, None)
    } else if order.is_cmyk_family() {
        ColorSpace::cmyk(
            matches!(
                order,
                ChannelOrder::CmykInverted | ChannelOrder::CmykaInverted
            ),
            alpha,
            None,
        )
    } else if order.is_oklab_family() {
        ColorSpace::oklab(alpha)
    } else {
        ColorSpace::untagged(order.channels() as u8, alpha)
    };
    PixelFormat::new_const(layout, color)
}

#[cfg(test)]
pub(crate) fn signal_range(spec: &PixelFormat) -> SignalRange {
    spec.range().unwrap_or(SignalRange::Full)
}

pub(crate) fn has_alpha(spec: &PixelFormat) -> bool {
    spec.layout().order().has_alpha_slot()
}

// Copy interpretation into a diagnostic without retaining profile bytes.
// A class-valid ICC remains in the actual operation's spec.
pub(crate) fn redacted_spec(spec: &PixelFormat) -> PixelFormat {
    let color = match *spec.color() {
        ColorSpace::Icc { alpha, .. } => {
            ColorSpace::untagged(spec.layout().channels() as u8, alpha)
        }
        ColorSpace::Cmyk {
            inverted, alpha, ..
        } => ColorSpace::cmyk(inverted, alpha, None),
        _ => return spec.clone(),
    };
    PixelFormat::new_const(spec.layout(), color)
}
