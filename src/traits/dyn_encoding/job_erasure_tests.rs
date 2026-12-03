//! Configured erasure must move the retained operation before native startup.
use super::*;
use crate::UnsupportedOperation;
use crate::encode::{EncodeDeclaration, EncodePlan, OutputTiming};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};

struct Owned {
    drops: Arc<AtomicUsize>,
    plans: AtomicUsize,
}
impl Drop for Owned {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}
// Deliberately not Clone: erasure must consume the exact configured operation.
struct Job {
    owned: Box<Owned>,
    starts: Arc<AtomicUsize>,
}
impl EncodeJob for Job {
    type Error = UnsupportedOperation;
    type Enc = Started;
    type RowEnc = crate::traits::Unsupported<UnsupportedOperation>;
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
    fn extensions(&self) -> Option<&dyn Any> {
        Some(self.owned.as_ref())
    }
    fn plan_encode(&self, _: &EncodeDeclaration) -> Result<EncodePlan, BoxedError> {
        self.owned.plans.fetch_add(1, Ordering::SeqCst);
        Ok(EncodePlan::rows(OutputTiming::AT_FINISH))
    }
    fn encoder(self) -> Result<Started, Self::Error> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        Ok(Started(self.owned))
    }
    fn row_encoder(
        self,
        _: &EncodeDeclaration,
    ) -> Result<crate::traits::Unsupported<UnsupportedOperation>, Self::Error> {
        Err(UnsupportedOperation::RowLevelEncode)
    }
    fn animation_frame_encoder(self) -> Result<Self::AnimationFrameEnc, Self::Error> {
        Err(UnsupportedOperation::AnimationEncode)
    }
}
struct Started(Box<Owned>);
impl Encoder for Started {
    type Error = UnsupportedOperation;
    fn reject(error: Self::Error) -> Self::Error {
        error
    }
    fn encode(self, _: PixelView<'_>) -> Result<EncodeOutput, Self::Error> {
        assert_eq!(self.0.plans.load(Ordering::SeqCst), 1);
        Err(UnsupportedOperation::RowLevelEncode)
    }
}
fn job() -> (Job, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let drops = Arc::new(AtomicUsize::new(0));
    let starts = Arc::new(AtomicUsize::new(0));
    (
        Job {
            owned: Box::new(Owned {
                drops: drops.clone(),
                plans: AtomicUsize::new(0),
            }),
            starts: starts.clone(),
        },
        drops,
        starts,
    )
}
#[test]
fn configured_job_erasure_keeps_prepared_owner_without_startup_or_clone() {
    let (job, drops, starts) = job();
    let address = job.owned.as_ref() as *const Owned;
    job.plan_encode(&EncodeDeclaration::new(1, 1, PixelFormat::RGB8_SRGB))
        .unwrap();
    let erased: Box<dyn DynEncodeJob + Send> = job.into_dyn_job();
    let retained = erased
        .extensions()
        .unwrap()
        .downcast_ref::<Owned>()
        .unwrap();
    assert_eq!(retained as *const Owned, address);
    assert_eq!(retained.plans.load(Ordering::SeqCst), 1);
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    let encoder = erased.into_encoder().unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    drop(encoder);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}
#[test]
fn dropping_erased_job_releases_owner_without_native_startup() {
    let (job, drops, starts) = job();
    drop(job.into_dyn_job());
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

#[test]
fn unsupported_orientation_refuses_without_starting_or_losing_the_job() {
    use crate::encode::EncodeOrientation;
    let (mut job, drops, starts) = job();
    for mode in [EncodeOrientation::PreserveStored, EncodeOrientation::Bake] {
        assert_eq!(
            job.try_set_orientation_mode(mode),
            Err(UnsupportedOperation::EncodeOrientation)
        );
    }
    let address = job.owned.as_ref() as *const Owned;
    let mut erased = job.into_dyn_job();
    for mode in [EncodeOrientation::PreserveStored, EncodeOrientation::Bake] {
        let error = erased.try_set_orientation_mode(mode).unwrap_err();
        assert_eq!(
            error.downcast_ref::<UnsupportedOperation>(),
            Some(&UnsupportedOperation::EncodeOrientation)
        );
    }
    assert_eq!(
        erased
            .extensions()
            .unwrap()
            .downcast_ref::<Owned>()
            .unwrap() as *const Owned,
        address
    );
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    drop(erased.into_encoder().unwrap());
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

#[test]
fn metadata_admission_default_refuses_even_clearing_without_losing_owner() {
    let (mut job, drops, starts) = job();
    for meta in [
        Metadata::none(),
        Metadata::none().with_xmp(&b"required"[..]),
    ] {
        let error = job
            .try_set_metadata_policy(meta.clone(), crate::MetadataPolicy::PreserveExact)
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<UnsupportedOperation>(),
            Some(&UnsupportedOperation::MetadataRetention)
        );
    }
    let address = job.owned.as_ref() as *const Owned;
    let mut erased = job.into_dyn_job();
    for meta in [
        Metadata::none(),
        Metadata::none().with_xmp(&b"required"[..]),
    ] {
        let error = erased
            .try_set_metadata_policy(meta, crate::MetadataPolicy::PreserveExact)
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<UnsupportedOperation>(),
            Some(&UnsupportedOperation::MetadataRetention)
        );
    }
    assert_eq!(
        erased
            .extensions()
            .unwrap()
            .downcast_ref::<Owned>()
            .unwrap() as *const Owned,
        address
    );
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    drop(erased);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

struct CheckedMetadataJob {
    inner: Job,
    metadata: Metadata,
}
#[derive(Debug)]
struct MetadataRefusal;
impl core::fmt::Display for MetadataRefusal {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("fixture metadata refusal")
    }
}
impl core::error::Error for MetadataRefusal {}
impl EncodeJob for CheckedMetadataJob {
    type Error = UnsupportedOperation;
    type Enc = Started;
    type RowEnc = crate::traits::Unsupported<UnsupportedOperation>;
    type AnimationFrameEnc = crate::traits::Unsupported<UnsupportedOperation>;
    fn with_pulse(self, _: how_far::SharedPulse) -> Self {
        self
    }
    fn with_limits(self, _: ResourceLimits) -> Self {
        self
    }
    fn with_unfiltered_metadata(self, _: Metadata) -> Self {
        panic!("checked path called unfiltered setter")
    }
    fn try_set_metadata_policy(
        &mut self,
        meta: Metadata,
        policy: crate::MetadataPolicy,
    ) -> Result<(), BoxedError> {
        if meta.content_light_level.is_some() {
            return Err(Box::new(MetadataRefusal));
        }
        self.metadata = if matches!(policy, crate::MetadataPolicy::PreserveExact) {
            meta
        } else {
            Metadata::none()
        };
        Ok(())
    }
    fn extensions(&self) -> Option<&dyn Any> {
        Some(&self.metadata)
    }
    fn encoder(self) -> Result<Started, Self::Error> {
        self.inner.encoder()
    }
    fn row_encoder(
        self,
        _: &EncodeDeclaration,
    ) -> Result<crate::traits::Unsupported<UnsupportedOperation>, Self::Error> {
        Err(UnsupportedOperation::RowLevelEncode)
    }
    fn animation_frame_encoder(self) -> Result<Self::AnimationFrameEnc, Self::Error> {
        Err(UnsupportedOperation::AnimationEncode)
    }
}

#[test]
fn metadata_checked_builder_and_erasure_retain_atomic_state_and_native_cause() {
    let (inner, drops, starts) = job();
    let expected = Metadata::none().with_xmp(&b"retain exactly"[..]);
    let job = CheckedMetadataJob {
        inner,
        metadata: Metadata::none(),
    }
    .try_with_metadata_policy(expected.clone(), crate::MetadataPolicy::PreserveExact)
    .unwrap();
    let mut erased = job.into_dyn_job();
    assert_eq!(
        erased.extensions().unwrap().downcast_ref::<Metadata>(),
        Some(&expected)
    );
    let mut rejected = Metadata::none();
    rejected.content_light_level = Some(crate::ContentLightLevel {
        max_content_light_level: 1000,
        max_frame_average_light_level: 400,
    });
    let error = erased
        .try_set_metadata_policy(rejected, crate::MetadataPolicy::PreserveExact)
        .unwrap_err();
    assert!(error.downcast_ref::<MetadataRefusal>().is_some());
    assert_eq!(
        erased.extensions().unwrap().downcast_ref::<Metadata>(),
        Some(&expected)
    );
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    erased
        .try_set_metadata_policy(Metadata::none(), crate::MetadataPolicy::PreserveExact)
        .unwrap();
    assert_eq!(
        erased.extensions().unwrap().downcast_ref::<Metadata>(),
        Some(&Metadata::none())
    );
    drop(erased.into_encoder().unwrap());
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}
