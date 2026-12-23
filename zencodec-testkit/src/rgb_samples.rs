//! Compare actual decoded samples independently of the negotiation code.

use super::{Conformance, fail};
use zenpixels::{AlphaMode, BitPacking, ChannelOrder, PixelView, SampleType, SignalRange};

const CHECK: &str = "lossless RGB decode";

/// Compare native and negotiated RGB pixels, including synthesized alpha.
///
/// Accept full-width U8 or native-endian U16 RGB, BGR, RGBA and BGRA.
/// Full-range U8 and alpha widen by replication (multiply by 257). Narrow
/// color codes shift left by eight bits. Adding alpha requires every
/// stored value to be maximal, regardless of the reported association. Removing
/// alpha or changing its association requires full opacity across the image.
/// Color interpretation must otherwise match. Compare active rows only.
///
/// Check the requested layout separately if the codec must honor it. This
/// helper accepts a native fallback and does not validate metadata or origin.
pub fn check_lossless_rgb_samples(native: PixelView<'_>, actual: PixelView<'_>) -> Conformance {
    let src = native.format();
    let dst = actual.format();
    if native.size() != actual.size() || native.width() == 0 || native.height() == 0 {
        return Err(fail(CHECK, "expected equal, nonempty images"));
    }
    for format in [src, dst] {
        if !matches!(
            format.order(),
            ChannelOrder::Rgb | ChannelOrder::Bgr | ChannelOrder::Rgba | ChannelOrder::Bgra
        ) || !matches!(format.layout().sample(), SampleType::U8 | SampleType::U16)
            || format.layout().packing() != BitPacking::Full
        {
            return Err(fail(
                CHECK,
                "expected full-width U8 or U16 RGB(A) or BGR(A)",
            ));
        }
    }
    if src.layout().sample().byte_size() > dst.layout().sample().byte_size()
        || src.color().clone().with_alpha(dst.alpha()) != *dst.color()
    {
        return Err(fail(
            CHECK,
            "precision reduced or color interpretation changed",
        ));
    }
    let narrow = src.range() == Some(SignalRange::Narrow);
    for y in 0..native.height() {
        let before = native.row(y).chunks_exact(src.layout().bytes_per_pixel());
        let after = actual.row(y).chunks_exact(dst.layout().bytes_per_pixel());
        for (x, (left, right)) in before.zip(after).enumerate() {
            let a = rgba16(left, src.order(), narrow);
            let b = rgba16(right, dst.order(), narrow);
            if a != b {
                return Err(fail(
                    CHECK,
                    format!("pixel ({x}, {y}) changed from {a:?} to {b:?}"),
                ));
            }
            if b[3] != u16::MAX && (src.alpha() != dst.alpha() || dst.alpha() == AlphaMode::Opaque)
            {
                return Err(fail(
                    CHECK,
                    format!("nonopaque alpha at ({x}, {y}) conflicts with the reported mode"),
                ));
            }
        }
    }
    Ok(())
}

fn rgba16(pixel: &[u8], order: ChannelOrder, narrow: bool) -> [u16; 4] {
    let mut result = [u16::MAX; 4];
    let width = pixel.len() / order.channels();
    for (i, (out, bytes)) in result.iter_mut().zip(pixel.chunks_exact(width)).enumerate() {
        *out = if width == 1 {
            u16::from(bytes[0]) * if narrow && i < 3 { 256 } else { 257 }
        } else {
            u16::from_ne_bytes([bytes[0], bytes[1]])
        };
    }
    if order.is_bgr() {
        result.swap(0, 2);
    }
    result
}
