//! Source-only draft: the existing shims must retain evidence for each object form.
use super::*;
use crate::UnsupportedOperation;
use crate::encode::{EncodeDeclaration, EncodePlan, OutputTiming};
use crate::helpers::codec_spec;
use crate::sample::ExactDepth;
use zenpixels::{SampleType, SignalRange};

struct Job(ExactDepth);
impl EncodeJob for Job {
    type Error = UnsupportedOperation;
    type Enc = Declared;
    type RowEnc = DeclaredRow;
    type AnimationFrameEnc = crate::traits::Unsupported<UnsupportedOperation>;
    fn with_pulse(self, _: how_far::SharedPulse) -> Self {
        self
    }
    fn with_limits(self, _: ResourceLimits) -> Self {
        self
    }
    fn with_unfiltered_metadata(self, _: Metadata) -> Self {
        self
    }
    fn plan_encode(&self, declaration: &EncodeDeclaration) -> Result<EncodePlan, BoxedError> {
        assert_eq!(declaration.exact_depth, Some(self.0));
        Ok(EncodePlan::rows(OutputTiming::AT_FINISH))
    }
    fn encoder(self) -> Result<Declared, Self::Error> {
        Ok(Declared)
    }
    fn row_encoder(self, declaration: &EncodeDeclaration) -> Result<DeclaredRow, Self::Error> {
        assert_eq!(declaration.exact_depth, Some(self.0));
        Ok(DeclaredRow {
            plan: EncodePlan::rows(OutputTiming::AT_FINISH),
        })
    }
    fn animation_frame_encoder(self) -> Result<Self::AnimationFrameEnc, Self::Error> {
        panic!("no fallback")
    }
}
struct Declared;
impl Encoder for Declared {
    type Error = UnsupportedOperation;
    fn reject(error: Self::Error) -> Self::Error {
        error
    }
    fn encode(self, _: PixelView<'_>) -> Result<EncodeOutput, Self::Error> {
        panic!("no fallback")
    }
}
struct DeclaredRow {
    plan: EncodePlan,
}
impl RowEncoder for DeclaredRow {
    type Error = UnsupportedOperation;
    fn reject(error: Self::Error) -> Self::Error {
        error
    }
    fn plan(&self) -> &EncodePlan {
        &self.plan
    }
    fn finish_output(self) -> Result<crate::output_patch::OutputFinish<EncodeOutput>, Self::Error> {
        panic!("no fallback")
    }
}

#[test]
fn evidence_survives_plain_send_and_send_sync_erased_jobs_and_row_encoders() {
    let exact = ExactDepth::new(SampleType::U16, SignalRange::Full, 8, 16).unwrap();
    let declaration = EncodeDeclaration::new(2, 3, codec_spec(zenpixels::SampleLayout::RGB16))
        .with_exact_depth(exact);
    let jobs: [Box<dyn DynEncodeJob>; 3] = [
        Box::new(EncodeJobShim::new(Job(exact))),
        {
            let job: Box<dyn DynEncodeJob + Send> = Box::new(EncodeJobShim::new(Job(exact)));
            job
        },
        {
            let job: Box<dyn DynEncodeJob + Send + Sync> =
                Box::new(EncodeJobShim::new(Job(exact)));
            job
        },
    ];
    for job in jobs {
        let plan = job.plan_encode(&declaration).unwrap();
        plan.validate(&declaration).unwrap();
        let encoder = job.into_row_encoder(&declaration).unwrap();
        assert_eq!(&plan, encoder.plan());
    }
    // Direct DynRowEncoder objects have Send as a supertrait; exercise explicit
    // auto-trait spellings as well as the bare object produced by the job.
    let encoders: [Box<dyn DynRowEncoder>; 3] = [
        Box::new(RowEncoderShim(DeclaredRow {
            plan: EncodePlan::rows(OutputTiming::AT_FINISH),
        })),
        {
            let encoder: Box<dyn DynRowEncoder + Send> = Box::new(RowEncoderShim(DeclaredRow {
                plan: EncodePlan::rows(OutputTiming::AT_FINISH),
            }));
            encoder
        },
        {
            let encoder: Box<dyn DynRowEncoder + Send + Sync> =
                Box::new(RowEncoderShim(DeclaredRow {
                    plan: EncodePlan::rows(OutputTiming::AT_FINISH),
                }));
            encoder
        },
    ];
    for encoder in encoders {
        assert_eq!(encoder.plan(), &EncodePlan::rows(OutputTiming::AT_FINISH));
    }
}
