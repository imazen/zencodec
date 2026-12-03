//! Mandatory admission shared by built-in and application resolvers.
use super::{BoundaryAction, Fidelity, PolicySet, Question};
use core::fmt;

/// A mandatory constraint on a prepared operation route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PolicyRequirement {
    /// Descriptive metadata treatment.
    Metadata,
    /// Exclusion of retained opaque source profiles.
    OpaqueProfiles,
    /// Qualified additional codec/conversion workspace limit.
    Workspace,
    /// Qualified extended-range preservation.
    ExtendedRange,
    /// Required final destination schedule.
    OutputSchedule,
    /// Qualified retained memory bound during output waits.
    OutputWait,
    /// Maximum external source traversals, not internal staged replays.
    SourcePasses,
    /// No native replay is needed, or exact retained immutable replay evidence.
    ExactReplay,
    /// Exclusion of private raw RAM staging.
    RawMemoryStaging,
    /// Executable route consistent with the retained declaration and plan.
    EncodeRoute,
    /// Prohibition on assuming an undeclared chroma siting location.
    AssumedChromaSiting,
}
const REQUIREMENTS: [PolicyRequirement; 11] = [
    PolicyRequirement::Metadata,
    PolicyRequirement::OpaqueProfiles,
    PolicyRequirement::Workspace,
    PolicyRequirement::ExtendedRange,
    PolicyRequirement::OutputSchedule,
    PolicyRequirement::OutputWait,
    PolicyRequirement::SourcePasses,
    PolicyRequirement::ExactReplay,
    PolicyRequirement::RawMemoryStaging,
    PolicyRequirement::EncodeRoute,
    PolicyRequirement::AssumedChromaSiting,
];

/// Why an alternative cannot establish a requirement. No payloads are retained.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RequirementEvidence {
    /// This question/route does not provide the necessary evidence.
    Unknown,
    /// Available evidence does not satisfy the required value or bound.
    Contradicted,
}

/// Bounded union of failures across excluded alternatives. Different alternatives
/// may fail different requirements; an entry need not apply to every alternative.
/// Contains only enum bits, with no allocations or input payloads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UnmetRequirements {
    unknown: u16,
    contradicted: u16,
}
impl UnmetRequirements {
    /// No alternatives were excluded for mandatory requirements.
    pub const fn is_empty(self) -> bool {
        self.unknown == 0 && self.contradicted == 0
    }
    /// Distinct requirement/evidence pairs, in stable requirement order.
    pub fn iter(self) -> impl Iterator<Item = (PolicyRequirement, RequirementEvidence)> {
        REQUIREMENTS
            .into_iter()
            .enumerate()
            .flat_map(move |(index, requirement)| {
                let bit = 1 << index;
                [
                    (self.unknown & bit != 0)
                        .then_some((requirement, RequirementEvidence::Unknown)),
                    (self.contradicted & bit != 0)
                        .then_some((requirement, RequirementEvidence::Contradicted)),
                ]
                .into_iter()
                .flatten()
            })
    }
    pub(super) fn merge(&mut self, other: Self) {
        self.unknown |= other.unknown;
        self.contradicted |= other.contradicted;
    }
    fn check(&mut self, index: usize, required: bool, evidence: Option<bool>) {
        if !required {
            return;
        }
        match evidence {
            Some(true) => {}
            Some(false) => self.contradicted |= 1 << index,
            None => self.unknown |= 1 << index,
        }
    }
}
impl fmt::Display for UnmetRequirements {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("unmet requirements")?;
        for (requirement, evidence) in self.iter() {
            write!(f, " {requirement:?}({evidence:?})")?;
        }
        Ok(())
    }
}
impl core::error::Error for UnmetRequirements {}

impl PolicySet {
    /// Check the qualified additional codec/conversion workspace bound before
    /// preparing or running native code that uses that workspace.
    ///
    /// Adapter authors call this on each operation-entry snapshot (including
    /// both legacy and bound requirements) before the first covered allocation.
    /// `None` means unknown, not zero: it refuses every configured limit, even
    /// [`u64::MAX`]. With no workspace requirement, unknown is permitted.
    ///
    /// The bound must cover the same scope as [`Self::with_workspace_limit`],
    /// including preparation and verification workspace. A per-stage estimate
    /// or managed-buffer limit is not a qualified bound for that scope.
    ///
    /// Success checks only workspace. It does not discharge other requirements,
    /// select a route, or authorize publication. Keep the unchanged requirements
    /// for the later joint decision; do not manufacture an offer to run this
    /// early check. This method allocates nothing and invokes no callback.
    pub fn check_workspace(
        self,
        qualified_upper_bound: Option<u64>,
    ) -> Result<(), UnmetRequirements> {
        let mut unmet = UnmetRequirements::default();
        unmet.check(
            2,
            self.workspace_limit.is_some(),
            self.workspace_limit
                .zip(qualified_upper_bound)
                .map(|(limit, bound)| bound <= limit),
        );
        if unmet.is_empty() { Ok(()) } else { Err(unmet) }
    }

    pub(super) const fn has_requirements(self) -> bool {
        self.metadata.is_some()
            || !self.allow_opaque_profiles
            || self.workspace_limit.is_some()
            || self.require_extended_range
            || self.output_schedule.is_some()
            || self.output_wait_limit.is_some()
            || self.max_source_passes.is_some()
            || self.exact_replay
            || !self.allow_raw_memory_staging
    }

    /// Evaluate one original-index choice. Discovery is the only deferred case:
    /// it cannot itself publish affected output, and adoption asks again.
    pub(super) fn unmet(self, question: Question<'_>) -> UnmetRequirements {
        let mut metadata = None;
        let mut opaque = None;
        let mut workspace = None;
        let mut range = None;
        let mut schedule = None;
        let mut passes = None;
        let mut exact = None;
        let mut no_raw_staging = None;
        let mut route = None;
        let mut assumed_siting_ok = None;
        let check_assumed_siting =
            !self.allow_assumed_siting && matches!(question, Question::FrameRoute { .. });
        match question {
            Question::EncodeRoute {
                plan,
                facts,
                choices,
                ..
            } => {
                let offer = choices.first().expect("one admission candidate").value();
                metadata = facts.evidence.metadata;
                opaque = facts
                    .evidence
                    .retains_opaque_profile
                    .map(|retained| !retained);
                workspace = offer.workspace_upper_bound;
                range = offer.preserves_extended_range.and_then(|preserves| {
                    if preserves {
                        facts
                            .evidence
                            .encoder
                            .fidelity
                            .map(|f| f == Fidelity::Lossless)
                    } else {
                        Some(false)
                    }
                });
                schedule = Some(offer.output);
                passes = offer.external_source_passes(plan).and_then(|p| p.max());
                exact = offer.exact_replay(plan);
                no_raw_staging = offer.no_raw_memory_staging();
                route = Some(offer.compatible(plan));
            }
            Question::Transcode { choices, .. } => {
                let offer = choices.first().expect("one admission candidate").value();
                schedule = offer.output_schedule;
                metadata = Some(offer.metadata);
                opaque = offer.retains_opaque_profile.map(|retained| !retained);
                workspace = offer.workspace_upper_bound;
            }
            Question::FrameRoute { choices, .. } => {
                let offer = choices.first().expect("one admission candidate").value();
                workspace = offer.workspace_upper_bound;
                range = offer.conversion.and_then(|c| {
                    if c.preserves_extended_range {
                        offer.fidelity.map(|f| f == Fidelity::Lossless)
                    } else {
                        Some(false)
                    }
                });
                assumed_siting_ok = Some(
                    offer
                        .conversion
                        .is_none_or(|c| c.assumed_chroma_siting.is_none()),
                );
                schedule = offer.output_schedule;
            }
            Question::OutputSchedule { choices, .. } => {
                schedule = Some(*choices.first().expect("one admission candidate").value());
            }
            Question::Boundary { choices, .. } => {
                if choices
                    .first()
                    .expect("one admission candidate")
                    .value()
                    .action
                    == BoundaryAction::ContinueReading
                {
                    return UnmetRequirements::default();
                }
            }
            Question::Encode { .. } | Question::Image { .. } | Question::Frame { .. } => {}
        }
        let mut unmet = UnmetRequirements::default();
        unmet.check(
            0,
            self.metadata.is_some(),
            self.metadata.zip(metadata).map(|(a, b)| a == b),
        );
        unmet.check(1, !self.allow_opaque_profiles, opaque);
        if let Err(workspace) = self.check_workspace(workspace) {
            unmet.merge(workspace);
        }
        unmet.check(3, self.require_extended_range, range);
        unmet.check(
            4,
            self.output_schedule.is_some(),
            self.output_schedule
                .zip(schedule)
                .map(|(a, b)| a == b.schedule),
        );
        unmet.check(
            5,
            self.output_wait_limit.is_some(),
            self.output_wait_limit
                .zip(schedule.and_then(|s| s.wait_retained_upper_bound))
                .map(|(limit, bound)| bound <= limit),
        );
        unmet.check(
            6,
            self.max_source_passes.is_some(),
            self.max_source_passes
                .zip(passes)
                .map(|(limit, max)| max <= limit),
        );
        unmet.check(7, self.exact_replay, exact);
        unmet.check(8, !self.allow_raw_memory_staging, no_raw_staging);
        unmet.check(9, route.is_some(), route);
        unmet.check(10, check_assumed_siting, assumed_siting_ok);
        unmet
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        At, ImageFormat,
        decode::{DecodeBoundary, InterpretationFacts, InterpretationState},
        operation::{
            BoundPolicy, Decision, EncodeOffer, MetadataTransfer, TranscodeOffer, resolve_transcode,
        },
    };
    use core::convert::Infallible;
    use zenpixels::PixelFormat;

    fn boundary() -> DecodeBoundary {
        DecodeBoundary::new(InterpretationFacts::new(
            3,
            2,
            Some(PixelFormat::RGB8_SRGB),
            InterpretationState::Final,
        ))
        .unwrap()
    }
    fn offer() -> TranscodeOffer {
        let mut offer = TranscodeOffer::new(
            EncodeOffer {
                format: ImageFormat::Png,
                fidelity: Some(Fidelity::Lossless),
                preference_index: 0,
                resolution: None,
            },
            PixelFormat::RGB8_SRGB,
            MetadataTransfer::DiscardDescriptive,
        );
        offer.retains_opaque_profile = Some(false);
        offer.workspace_upper_bound = Some(8);
        offer
    }
    fn requirements() -> PolicySet {
        PolicySet::new()
            .require_metadata(MetadataTransfer::DiscardDescriptive)
            .allow_opaque_profiles(false)
            .with_workspace_limit(8)
    }
    #[test]
    fn early_workspace_admission_agrees_with_joint_selection() {
        for limit in [None, Some(0), Some(8), Some(u64::MAX)] {
            let preset = limit.map_or(PolicySet::new(), |limit| {
                PolicySet::new().with_workspace_limit(limit)
            });
            for bound in [None, Some(0), Some(8), Some(9), Some(u64::MAX)] {
                let early = preset.check_workspace(bound);
                let mut candidate = offer();
                candidate.workspace_upper_bound = bound;
                for use_preset in [false, true] {
                    let mut callbacks = 0;
                    let mut policy = BoundPolicy::new(
                        preset,
                        |question: Question<'_>| -> Result<Decision, At<Infallible>> {
                            callbacks += 1;
                            let Question::Transcode { choices, .. } = question else {
                                panic!()
                            };
                            Ok(if use_preset {
                                Decision::UsePreset
                            } else {
                                Decision::choose(choices.first().unwrap())
                            })
                        },
                    );
                    let joint = resolve_transcode(
                        boundary(),
                        &[candidate.clone()],
                        &mut policy,
                        Some(&crate::how_far::NoPulse),
                    );
                    match (early, joint) {
                        (Ok(()), Ok(_)) => assert_eq!(callbacks, 1),
                        (Err(early), Err(joint)) => {
                            assert_eq!(callbacks, 0);
                            assert_eq!(early, joint.error().record().unmet_requirements);
                        }
                        _ => panic!("early and joint workspace admission differ"),
                    }
                }
            }
        }
        let unknown = PolicySet::new()
            .with_workspace_limit(u64::MAX)
            .check_workspace(None)
            .unwrap_err();
        assert_eq!(
            unknown.iter().collect::<alloc::vec::Vec<_>>(),
            [(PolicyRequirement::Workspace, RequirementEvidence::Unknown)]
        );
        let exceeded = PolicySet::new()
            .with_workspace_limit(0)
            .check_workspace(Some(1))
            .unwrap_err();
        assert_eq!(
            exceeded.iter().collect::<alloc::vec::Vec<_>>(),
            [(
                PolicyRequirement::Workspace,
                RequirementEvidence::Contradicted
            )]
        );
    }

    #[test]
    fn early_workspace_success_does_not_discharge_metadata_or_final_adoption() {
        let preset = requirements();
        preset.check_workspace(Some(8)).unwrap();
        let mut candidate = offer();
        candidate.metadata = MetadataTransfer::PreserveReported;
        let mut policy = BoundPolicy::new(
            preset,
            |_: Question<'_>| -> Result<Decision, At<Infallible>> {
                panic!("workspace success must not clear metadata requirements")
            },
        );
        let error = resolve_transcode(
            boundary(),
            &[candidate.clone()],
            &mut policy,
            Some(&crate::how_far::NoPulse),
        )
        .unwrap_err();
        assert_eq!(
            error
                .error()
                .record()
                .unmet_requirements
                .iter()
                .collect::<alloc::vec::Vec<_>>(),
            [(
                PolicyRequirement::Metadata,
                RequirementEvidence::Contradicted
            )]
        );
        let mut boundary_policy = BoundPolicy::new(
            preset,
            |_: Question<'_>| -> Result<Decision, At<Infallible>> {
                panic!("standalone final adoption must remain refused")
            },
        );
        let error = super::super::super::resolve_boundary(
            boundary(),
            &mut boundary_policy,
            Some(&crate::how_far::NoPulse),
        )
        .unwrap_err();
        assert!(
            error
                .error()
                .record()
                .unmet_requirements
                .iter()
                .any(|(requirement, _)| { requirement == PolicyRequirement::Workspace })
        );
    }

    #[test]
    fn early_workspace_refusal_retains_typed_cause() {
        let error = PolicySet::new()
            .with_workspace_limit(1)
            .check_workspace(None)
            .unwrap_err();
        let cause: alloc::boxed::Box<dyn core::error::Error + Send + Sync> =
            alloc::boxed::Box::new(At::wrap(error));
        assert_eq!(
            crate::find_cause::<UnmetRequirements>(cause.as_ref()),
            Some(&error)
        );
        assert!(alloc::format!("{cause}").contains("Workspace(Unknown)"));
    }
    #[test]
    fn callback_only_sees_admitted_original_indices_including_bit_63() {
        let mut offers: [_; 64] = core::array::from_fn(|_| offer());
        for offer in &mut offers[..63] {
            offer.retains_opaque_profile = None;
        }
        let mut policy = BoundPolicy::new(
            requirements(),
            |q: Question<'_>| -> Result<Decision, At<Infallible>> {
                let Question::Transcode { choices, .. } = q else {
                    panic!()
                };
                assert_eq!(choices.len(), 1);
                let mut iter = choices.iter();
                assert_eq!(iter.len(), 1);
                let choice = iter.next().unwrap();
                assert_eq!(iter.len(), 0);
                assert!(iter.next().is_none());
                assert!(core::ptr::eq(choice.value(), &offers[63]));
                Ok(Decision::choose(choice))
            },
        );
        let (index, record) = resolve_transcode(
            boundary(),
            &offers,
            &mut policy,
            Some(&crate::how_far::NoPulse),
        )
        .unwrap();
        assert_eq!(index, 63);
        assert_eq!((record.offered, record.admitted), (64, 1));
        assert!(!record.used_preset);
        assert_eq!(
            record
                .unmet_requirements
                .iter()
                .collect::<alloc::vec::Vec<_>>(),
            [(
                PolicyRequirement::OpaqueProfiles,
                RequirementEvidence::Unknown
            )]
        );
    }
    #[test]
    fn all_excluded_refuses_before_callback_and_names_competing_failures() {
        let mut offers: [_; 2] = core::array::from_fn(|_| offer());
        offers[0].metadata = MetadataTransfer::PreserveReported;
        offers[0].workspace_upper_bound = None;
        offers[1].retains_opaque_profile = None;
        offers[1].workspace_upper_bound = Some(9);
        let mut policy = BoundPolicy::new(
            requirements(),
            |_: Question<'_>| -> Result<Decision, At<Infallible>> {
                panic!("requirements must precede callback")
            },
        );
        let error = resolve_transcode(
            boundary(),
            &offers,
            &mut policy,
            Some(&crate::how_far::NoPulse),
        )
        .unwrap_err();
        let record = error.error().record();
        assert_eq!((record.offered, record.admitted), (2, 0));
        assert_eq!(
            record
                .unmet_requirements
                .iter()
                .collect::<alloc::vec::Vec<_>>(),
            [
                (
                    PolicyRequirement::Metadata,
                    RequirementEvidence::Contradicted
                ),
                (
                    PolicyRequirement::OpaqueProfiles,
                    RequirementEvidence::Unknown
                ),
                (PolicyRequirement::Workspace, RequirementEvidence::Unknown),
                (
                    PolicyRequirement::Workspace,
                    RequirementEvidence::Contradicted
                ),
            ]
        );
        let text = alloc::format!("{}", error.error());
        assert!(text.contains("Metadata(Contradicted)"));
        assert!(text.contains("Workspace(Unknown)"));
        assert!(!record.used_preset);
    }
    #[test]
    fn lossless_preference_does_not_constrain_direct_selection() {
        let mut offers: [_; 2] = core::array::from_fn(|_| offer());
        offers[0].encoder.fidelity = Some(Fidelity::codec_quality(80.0));
        let preset = requirements().prefer_lossless(true);
        let mut direct_policy = BoundPolicy::new(
            preset,
            |q: Question<'_>| -> Result<Decision, At<Infallible>> {
                let Question::Transcode { choices, .. } = q else {
                    panic!()
                };
                Ok(Decision::choose(choices.first().unwrap()))
            },
        );
        let (index, _) = resolve_transcode(
            boundary(),
            &offers,
            &mut direct_policy,
            Some(&crate::how_far::NoPulse),
        )
        .unwrap();
        assert_eq!(index, 0);
        let mut preset_policy = BoundPolicy::new(
            preset,
            |_: Question<'_>| -> Result<Decision, At<Infallible>> { Ok(Decision::UsePreset) },
        );
        let (index, _) = resolve_transcode(
            boundary(),
            &offers,
            &mut preset_policy,
            Some(&crate::how_far::NoPulse),
        )
        .unwrap();
        assert_eq!(index, 1);
    }

    #[test]
    fn allow_assumed_chroma_siting_false_excludes_before_callback_and_extended_range_reports_contradicted()
    {
        use crate::frame::{FrameGeometry, FrameInterpretation, FrameTiming};
        use crate::operation::{
            FrameConversionOffer, FrameRoute, FrameRouteOffer, FrameRouteState, FrameSummary,
            resolve_frame_route,
        };
        use crate::plane::{PlanarLayout, PlaneEncoding, PlaneRole, PlaneSpec};
        use crate::sample::{ChromaSiting, ChromaSubsampling, SampleEncoding};
        use zenpixels::SampleType;

        let u8_codes = PlaneEncoding::Code(SampleEncoding::new(SampleType::U8, 8, 0).unwrap());
        let layout = PlanarLayout::new(
            alloc::vec![
                PlaneSpec::new(PlaneRole::Luma, u8_codes),
                PlaneSpec::new(PlaneRole::Cb, u8_codes),
                PlaneSpec::new(PlaneRole::Cr, u8_codes),
            ],
            ChromaSubsampling::Yuv420,
            ChromaSiting::Unknown,
        )
        .unwrap();
        let interpretation = FrameInterpretation::new(FrameGeometry::full(4, 4), layout);
        let timing = FrameTiming::default();
        let mut conv = FrameConversionOffer::new(FrameSummary::new(&interpretation, timing));
        conv.assumed_chroma_siting = Some(ChromaSiting::Center);
        conv.preserves_extended_range = false;
        let mut offer = FrameRouteOffer::new(FrameRoute::Continue);
        offer.conversion = Some(conv);

        // 1. allow_assumed_chroma_siting(false) must exclude BEFORE callback runs.
        let mut strict_siting = BoundPolicy::new(
            PolicySet::new().allow_assumed_chroma_siting(false),
            |_: Question<'_>| -> Result<Decision, At<Infallible>> {
                panic!("assumed siting must be filtered before callback")
            },
        );
        let err = resolve_frame_route(
            &interpretation,
            timing,
            FrameRouteState::default(),
            &[offer],
            &mut strict_siting,
            Some(&crate::how_far::NoPulse),
        )
        .unwrap_err();
        assert_eq!(
            err.error()
                .record()
                .unmet_requirements
                .iter()
                .collect::<alloc::vec::Vec<_>>(),
            [(
                PolicyRequirement::AssumedChromaSiting,
                RequirementEvidence::Contradicted
            )]
        );

        // 2. require_extended_range(true) with preserves_extended_range = false must report Contradicted (not Unknown).
        let mut strict_range = BoundPolicy::new(
            PolicySet::new()
                .allow_assumed_chroma_siting(true)
                .require_extended_range(true),
            |_: Question<'_>| -> Result<Decision, At<Infallible>> {
                panic!("clipped range must be filtered before callback")
            },
        );
        let err = resolve_frame_route(
            &interpretation,
            timing,
            FrameRouteState::default(),
            &[offer],
            &mut strict_range,
            Some(&crate::how_far::NoPulse),
        )
        .unwrap_err();
        assert_eq!(
            err.error()
                .record()
                .unmet_requirements
                .iter()
                .collect::<alloc::vec::Vec<_>>(),
            [(
                PolicyRequirement::ExtendedRange,
                RequirementEvidence::Contradicted
            )]
        );
    }
}
