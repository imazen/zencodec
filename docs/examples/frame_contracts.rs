//! Executable core-contract guide. Included by the media testkit.
#![allow(dead_code)]
use std::sync::Arc;
use zencodec::{
    At,
    frame::{Frame, FrameInterpretation, MapError},
    operation::{Decision, FrameConversionOffer, FrameSummary, Question},
};

// EXAMPLE: frame_inspect

// ANCHOR: frame_inspect
pub fn inspect(frame: &Frame) -> Result<usize, MapError> {
    // Current color, native word layout and alpha association travel together.
    // This borrows sample storage; it does not crop, convert, resize or render.
    frame.with_planar(None, |view| view.planes().len())
}
// END: frame_inspect
// END EXAMPLE: frame_inspect

// EXAMPLE: frame_policy_target

// ANCHOR: frame_policy_target
#[derive(Debug)]
pub struct MissingCurrentColor;
impl std::fmt::Display for MissingCurrentColor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("this conversion requires known current color")
    }
}
impl std::error::Error for MissingCurrentColor {}

pub fn choose_current_target(question: Question<'_>) -> Result<Decision, At<MissingCurrentColor>> {
    let Question::FrameRoute { choices, .. } = question else {
        return Ok(Decision::UsePreset);
    };
    for choice in choices.iter() {
        let Some(conversion) = &choice.value().conversion else {
            continue;
        };
        if conversion.encoder_input.color.resolved.is_some() {
            return Ok(Decision::choose(choice));
        }
    }
    Err(At::wrap(MissingCurrentColor))
}
// END: frame_policy_target
// END EXAMPLE: frame_policy_target

// EXAMPLE: frame_conversion

// ANCHOR: frame_conversion
pub fn conversion(input: &Frame, target: &FrameInterpretation) -> FrameConversionOffer {
    // Bind this to the actual prepared converter, held through policy/execution.
    // Defaults make no sample/range-preservation or workspace guarantee.
    FrameConversionOffer::new(FrameSummary::new(target, input.timing()))
}
// END: frame_conversion
// END EXAMPLE: frame_conversion

mod implementor {
    // EXAMPLE: frame_native_loan
    // ANCHOR: frame_native_loan
    use zencodec::frame::MappedPlanes;
    use zencodec::plane::{PlaneFormat, PlaneRole, PlaneView, SampleStride};
    use zenpixels::{BitPacking, SampleType};
    pub struct Gray10Loan<'a> {
        pub samples: &'a [u16],
        pub width: u32,
        pub height: u32,
        pub stride_words: usize,
    }
    impl MappedPlanes for Gray10Loan<'_> {
        fn plane_count(&self) -> usize {
            1
        }
        fn plane(&self, index: usize) -> Option<PlaneView<'_>> {
            if index != 0 {
                return None;
            }
            let fmt = PlaneFormat::new(PlaneRole::Y, SampleType::U16)
                .try_with_packing(BitPacking::U10_LSB)
                .ok()?;
            PlaneView::from_samples_strided(
                self.samples,
                self.width,
                self.height,
                SampleStride(self.stride_words),
                fmt,
            )
            .ok()
        }
    }
    // END: frame_native_loan
    // END EXAMPLE: frame_native_loan
}

#[test]
fn ordinary_use_and_prepared_conversion_share_the_exact_target() {
    use zencodec::frame::{FrameGeometry, FrameTiming, Presentation};
    use zencodec::plane::{PlanarLayout, PlaneBuf, PlaneFormat, PlaneRole};
    use zencodec::sample::{ChromaSiting, ChromaSubsampling};
    use zencodec_media::frame::OwnedPlanes;
    use zenpixels::{BitPacking, ColorSpace, SampleType};
    let fmt = PlaneFormat::new(PlaneRole::Y, SampleType::U16)
        .try_with_packing(BitPacking::U10_LSB)
        .unwrap();
    let signal = Arc::new(
        FrameInterpretation::new(
            FrameGeometry::full(3, 1),
            PlanarLayout::new(&[fmt], ChromaSubsampling::Mono, ChromaSiting::Unknown).unwrap(),
        )
        .with_color_space(ColorSpace::SRGB),
    );
    let frame = Frame::new(
        Arc::new(OwnedPlanes::new(vec![
            PlaneBuf::from_samples(vec![0u16, 577, 1023], 3, 1, fmt).unwrap(),
        ])),
        signal.clone(),
        FrameTiming::default(),
        Presentation::default(),
    );
    assert_eq!(inspect(&frame).unwrap(), 1);
    assert_eq!(
        conversion(&frame, &signal).encoder_input,
        FrameSummary::new(&signal, frame.timing())
    );
    zencodec_media_testkit::check_frame_interchange(&frame).unwrap();
}
