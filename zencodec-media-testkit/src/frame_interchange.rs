//! Reusable native-frame interchange checks, independent of a codec factory.
use crate::{Conformance, Failure};
use alloc::{string::ToString, vec::Vec};
use zencodec::{frame::Frame, plane::PlaneView};

fn fail(detail: &str) -> Failure {
    Failure {
        check: "frame interchange",
        detail: detail.into(),
    }
}

/// Compare direct mapping and canonical planar lending.
/// Checks every active sample bit, per-plane extent/stride/format/role, current
/// color/alpha, timing and interpretation retention. Padding is not pixel data.
///
/// Run on native decoded outputs, including padded/odd/deep/float cases; a pass
/// establishes agreement across these access paths, not independent decoding
/// correctness or a codec workspace bound. Mapping must be repeatable.
pub fn check_frame_interchange(frame: &Frame) -> Conformance {
    let direct = frame.map().map_err(|e| fail(&e.to_string()))?;
    let mut expected = Vec::new();
    for index in 0..direct.plane_count() {
        let plane = direct
            .plane(index)
            .ok_or_else(|| fail("direct plane disappeared"))?;
        let (_, stride) = plane
            .as_strided()
            .ok_or_else(|| fail("mapped plane must be contiguous"))?;
        expected.push((
            plane.width(),
            plane.height(),
            stride,
            plane.format(),
            bytes(plane),
        ));
    }
    drop(direct);
    frame
        .with_planar(None, |view| -> Conformance {
            let signal = frame.interpretation();
            if view.chroma_siting() != signal.layout.siting()
                || view.effective_alpha() != signal.alpha_mode
                || view.color() != signal.color_space.as_ref()
                || (view.width(), view.height())
                    != (signal.geometry.coded_width, signal.geometry.coded_height)
                || view.planes().len() != expected.len()
            {
                return Err(fail("lent interpretation changed"));
            }
            for (index, plane) in view.planes().iter().copied().enumerate() {
                let (w, h, stride, format, data) = &expected[index];
                let Some((_, p_stride)) = plane.as_strided() else {
                    return Err(fail("lent plane must be contiguous"));
                };
                if (plane.width(), plane.height(), p_stride) != (*w, *h, *stride)
                    || plane.format() != *format
                    || plane.format() != signal.layout.planes()[index]
                    || bytes(plane) != *data
                {
                    return Err(fail("lent samples or format changed"));
                }
            }
            Ok(())
        })
        .map_err(|e| fail(&e.to_string()))??;
    Ok(())
}

fn bytes(plane: PlaneView<'_>) -> Vec<u8> {
    let mut out = Vec::new();
    for y in 0..plane.height() {
        out.extend_from_slice(plane.row(y));
    }
    out
}
