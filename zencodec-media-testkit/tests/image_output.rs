//! Check `ImageOutput` placement, ownership, and publication policy contracts.
use std::sync::Arc;
use zencodec::helpers::codec_spec;
use zencodec::{
    At, PixelRect,
    frame::MapError,
    image::{ImageGeometry, ImageInterpretation, ImageOutput, OutputError, PackedImageOwner},
    storage::StorageBudget,
};
use zenpixels::{Orientation, PixelBuf, PixelFormat};

#[derive(Debug)]
struct NativeError(u32);
impl std::fmt::Display for NativeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "native mapping {}", self.0)
    }
}
impl std::error::Error for NativeError {}

struct RgbOwner {
    storage: zencodec::storage::SharedStorage<u8>,
    _marker: Arc<()>,
    width: u32,
    height: u32,
    stride: usize,
}
impl PackedImageOwner for RgbOwner {
    fn pixels(&self) -> Result<zenpixels::PixelView<'_>, At<OutputError>> {
        zenpixels::PixelView::new(
            self.storage.as_slice(),
            self.width,
            self.height,
            self.stride,
            &zenpixels::formats::RGB8_SRGB,
        )
        .map_err(|e| At::wrap(OutputError::Mapping(MapError::Backend(Box::new(e)))))
    }
}

fn packed_image(pool: &StorageBudget, width: u32) -> (ImageOutput, Arc<()>) {
    let marker = Arc::new(());
    let owner = RgbOwner {
        storage: pool.bytes(24).unwrap().freeze(),
        _marker: Arc::clone(&marker),
        width,
        height: 2,
        stride: 12,
    };
    let geometry = ImageGeometry {
        canvas_width: width,
        canvas_height: 2,
        region: PixelRect::new(0, 0, width, 2),
    };
    let interpretation = ImageInterpretation::packed(geometry, Orientation::Identity);
    let image = ImageOutput::from_packed_owner(owner, vec![], interpretation).unwrap();
    (image, marker)
}

#[test]
fn placement_is_validated_with_owner_without_clipping_hidden_samples() {
    use zencodec::image::{Placement, PlacementError};

    let geometry = ImageGeometry {
        canvas_width: 3,
        canvas_height: 2,
        region: PixelRect {
            x: 0,
            y: 0,
            width: 3,
            height: 2,
        },
    };
    let open = |placement| {
        let pixels = PixelBuf::from_bytes(
            vec![1, 2, 3, 4, 5, 6],
            3,
            2,
            codec_spec(zenpixels::SampleLayout::GRAY8),
        )
        .unwrap();
        let mut interpretation = ImageInterpretation::packed(geometry, Orientation::Identity);
        interpretation.placement = Some(placement);
        ImageOutput::packed(pixels, vec![], interpretation)
    };
    let invalid = open(Placement {
        canvas: (0, 2),
        origin: (0, 0),
    })
    .unwrap_err();
    assert!(matches!(
        invalid.error(),
        OutputError::Placement(PlacementError::EmptyCanvas)
    ));
    assert!(zencodec::find_cause::<PlacementError>(&invalid).is_some());
    let overflow = open(Placement {
        canvas: (2, 2),
        origin: (i64::MAX, 0),
    })
    .unwrap_err();
    assert!(matches!(
        overflow.error(),
        OutputError::Placement(PlacementError::CoordinateOverflow)
    ));

    let placement = Placement {
        canvas: (2, 2),
        origin: (-10, 0),
    };
    let image = open(placement).unwrap();
    assert_eq!(placement.visible(geometry).unwrap(), None);
    assert_eq!(image.interpretation().placement, Some(placement));
    assert_eq!(
        zencodec::operation::ImageSummary::new(&image).placement,
        Some(placement)
    );
    image
        .with_pixels(|pixels| {
            assert_eq!(pixels.row(0), &[1, 2, 3]);
            assert_eq!(pixels.row(1), &[4, 5, 6]);
            assert_eq!(pixels.as_strided().unwrap().1, 3);
        })
        .unwrap();
    let mut detached = image.interpretation().clone();
    detached.placement = None;
    assert_eq!(image.interpretation().placement, Some(placement));
}

mod publication {
    use super::*;
    use enough::{Stop, StopReason};
    use std::{
        convert::Infallible,
        sync::atomic::{AtomicBool, Ordering},
    };
    use zencodec::how_far::NoPulse;
    use zencodec::operation::{
        BoundPolicy, Decision, DecisionCode, DecisionContext, Decline, MetadataTransfer, PolicySet,
        Question, Selection, resolve_image,
    };

    #[test]
    fn selected_image_policy_returns_the_same_owner_and_bounded_facts() {
        let pool = StorageBudget::new(48, 2);
        let (image, marker) = packed_image(&pool, 3);
        let owner = Arc::downgrade(&marker);
        drop(marker);
        let facts_address = image.interpretation() as *const _;
        let outcome = resolve_image(
            image,
            &mut |question: Question<'_>| -> Result<Decision, At<Infallible>> {
                let Question::Image {
                    image,
                    facts,
                    choices,
                } = question
                else {
                    panic!("wrong domain")
                };
                assert_eq!(image.interpretation() as *const _, facts_address);
                assert_eq!(facts.planes, 1);
                assert_eq!(facts.auxiliaries, 0);
                assert_eq!(facts.source_details, 0);
                assert_eq!(facts.packed, Some(PixelFormat::RGB8_SRGB));
                Ok(Decision::choose(choices.first().unwrap()))
            },
            Some(&NoPulse),
        )
        .unwrap();
        assert!(owner.upgrade().is_some());
        assert_eq!(outcome.interpretation() as *const _, facts_address);
        let records: Vec<_> = outcome.report().decisions().collect();
        assert_eq!(records.len(), 1);
        assert!(matches!(records[0].selected, Some(Selection::Image(_))));
        drop(outcome);
        assert!(owner.upgrade().is_none());
        assert_eq!(pool.reserved_bytes(), 0);
    }

    #[test]
    fn all_unsuccessful_decisions_drop_the_unpublished_image() {
        let pool = StorageBudget::new(48, 2);
        let mut stale = None;
        let (img0, _) = packed_image(&pool, 3);
        let first = resolve_image(
            img0,
            &mut |question: Question<'_>| -> Result<Decision, At<Infallible>> {
                let Question::Image { choices, .. } = question else {
                    panic!("wrong domain")
                };
                stale = Some(choices.first().unwrap().id());
                Ok(Decision::UsePreset)
            },
            Some(&NoPulse),
        )
        .unwrap();
        drop(first);
        for mode in 0..4 {
            let (image, marker) = packed_image(&pool, 3);
            let owner = Arc::downgrade(&marker);
            drop(marker);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                resolve_image(
                    image,
                    &mut |_: Question<'_>| -> Result<Decision, At<NativeError>> {
                        match mode {
                            0 => Ok(Decision::decline(Decline::ApplicationRule)),
                            1 => Err(At::wrap(NativeError(99)).at_named("private-source-name")),
                            2 => Ok(Decision::Choose(stale.unwrap())),
                            _ => panic!("authored callback panic"),
                        }
                    },
                    Some(&NoPulse),
                )
            }));
            assert!(owner.upgrade().is_none());
            assert_eq!(pool.reserved_bytes(), 0);
            if mode == 3 {
                assert!(result.is_err());
            } else {
                let error = result.unwrap().unwrap_err();
                assert_eq!(
                    error.error().record().code,
                    [
                        DecisionCode::Declined,
                        DecisionCode::CallbackFailed,
                        DecisionCode::InvalidChoice
                    ][mode]
                );
                assert!(matches!(
                    error.error().record().context,
                    DecisionContext::Image(_)
                ));
                assert!(!format!("{:?}", error.error()).contains("private-source-name"));
                if mode == 1 {
                    assert_eq!(zencodec::find_cause::<NativeError>(&error).unwrap().0, 99);
                    assert!(zencodec::find_cause::<At<NativeError>>(&error).is_some());
                }
            }
        }
    }

    struct Cancel(AtomicBool);
    impl Stop for Cancel {
        fn check(&self) -> Result<(), StopReason> {
            if self.0.load(Ordering::SeqCst) {
                Err(StopReason::Cancelled)
            } else {
                Ok(())
            }
        }
    }
    #[test]
    fn cancellation_before_and_after_callback_prevents_publication() {
        let pool = StorageBudget::new(48, 2);
        for pre_cancelled in [false, true] {
            let stop = Cancel(AtomicBool::new(pre_cancelled));
            let (image, marker) = packed_image(&pool, 3);
            let owner = Arc::downgrade(&marker);
            drop(marker);
            let mut called = false;
            let error = resolve_image(
                image,
                &mut |_: Question<'_>| -> Result<Decision, At<Infallible>> {
                    called = true;
                    stop.0.store(true, Ordering::SeqCst);
                    Ok(Decision::UsePreset)
                },
                Some(&zencodec::how_far::StopOnly::borrowed(&stop)),
            )
            .unwrap_err();
            assert_eq!(called, !pre_cancelled);
            assert!(owner.upgrade().is_none());
            assert_eq!(pool.reserved_bytes(), 0);
            assert_eq!(error.error().record().code, DecisionCode::Stopped);
            assert_eq!(error.error().stop_reason(), Some(StopReason::Cancelled));
        }
    }

    #[test]
    fn presets_refuse_unproven_metadata_and_workspace_requirements() {
        let pool = StorageBudget::new(48, 2);
        for preset in [
            PolicySet::new().allow_opaque_profiles(false),
            PolicySet::new().with_workspace_limit(u64::MAX),
            PolicySet::new().require_metadata(MetadataTransfer::DiscardDescriptive),
            PolicySet::new().require_extended_range(true),
        ] {
            let (image, marker) = packed_image(&pool, 3);
            let owner = Arc::downgrade(&marker);
            drop(marker);
            let mut bound = BoundPolicy::new(
                preset,
                |_: Question<'_>| -> Result<Decision, At<Infallible>> {
                    panic!("mandatory admission must refuse before callback")
                },
            );
            let error = resolve_image(image, &mut bound, Some(&NoPulse)).unwrap_err();
            assert!(owner.upgrade().is_none());
            assert_eq!(pool.reserved_bytes(), 0);
            assert_eq!(
                zencodec::find_cause::<Decline>(&error),
                Some(&Decline::UnsupportedQuestion)
            );
            let record = error.error().record();
            assert!(!record.used_preset);
            assert_eq!(record.admitted, 0);
            assert!(!record.unmet_requirements.is_empty());
        }
    }
}
