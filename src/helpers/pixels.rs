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
        ColorSpace::Rgb {
            primaries: Primaries::Bt709,
            transfer: Transfer::Unknown,
            range: SignalRange::Full,
            alpha,
            diffuse_white: None,
        }
    } else if order.is_gray_family() {
        ColorSpace::Gray {
            transfer: Transfer::Unknown,
            range: SignalRange::Full,
            alpha,
            diffuse_white: None,
        }
    } else if order.is_cmyk_family() {
        ColorSpace::Cmyk {
            inverted: matches!(
                order,
                ChannelOrder::CmykInverted | ChannelOrder::CmykaInverted
            ),
            alpha,
            icc: None,
        }
    } else if order.is_oklab_family() {
        ColorSpace::Oklab { alpha }
    } else {
        ColorSpace::Untagged {
            total_channels: order.channels() as u8,
            alpha,
        }
    };
    PixelFormat::new_const(layout, color)
}

#[cfg(test)]
pub(crate) fn signal_range(spec: &PixelFormat) -> SignalRange {
    match *spec.color() {
        ColorSpace::Rgb { range, .. } | ColorSpace::Gray { range, .. } => range,
        _ => SignalRange::Full,
    }
}

pub(crate) fn has_alpha(spec: &PixelFormat) -> bool {
    spec.layout().order().has_alpha_slot()
}

// Copy interpretation into a diagnostic without retaining profile bytes.
// A class-valid ICC remains in the actual operation's spec.
pub(crate) fn redacted_spec(spec: &PixelFormat) -> PixelFormat {
    let color = match *spec.color() {
        ColorSpace::Icc { alpha, .. } => ColorSpace::Untagged {
            total_channels: spec.layout().channels() as u8,
            alpha,
        },
        ColorSpace::Cmyk {
            inverted, alpha, ..
        } => ColorSpace::Cmyk {
            inverted,
            alpha,
            icc: None,
        },
        _ => return spec.clone(),
    };
    PixelFormat::new_const(spec.layout(), color)
}
