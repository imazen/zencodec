//! Contract tests for `JobResources` and `ComposedPulse` in `zencodec-media`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use enough::{Stop, StopReason};
use zencodec::how_far::{Execution, PhaseSpec, Report, StopOnly, Total};
use zencodec::resources::AllocPreference;
use zencodec::storage::StorageBudget;
use zencodec::{LimitExceeded, Pulse, ResourceLimits, SharedPulse, ThreadingPolicy};
use zencodec_media::resources::JobResources;

struct ReasonStop {
    tripped: Arc<AtomicBool>,
    reason: StopReason,
}
impl Stop for ReasonStop {
    fn check(&self) -> Result<(), StopReason> {
        if self.tripped.load(Ordering::SeqCst) {
            Err(self.reason)
        } else {
            Ok(())
        }
    }
}

struct MeterPulse {
    tripped: Arc<AtomicBool>,
    reason: StopReason,
    units: Arc<AtomicU64>,
}
impl Stop for MeterPulse {
    fn check(&self) -> Result<(), StopReason> {
        if self.tripped.load(Ordering::SeqCst) {
            Err(self.reason)
        } else {
            Ok(())
        }
    }
}
impl Report for MeterPulse {
    fn advance(&self, n: u64) {
        self.units.fetch_add(n, Ordering::SeqCst);
    }
}
impl Pulse for MeterPulse {
    fn split(
        &self,
        e: Execution,
        parts: &[PhaseSpec<'_>],
    ) -> Result<Vec<zencodec::how_far::Child<'_>>, zencodec::how_far::PlanError> {
        zencodec::NoPulse.split(e, parts)
    }
    fn share(&self) -> Result<SharedPulse, zencodec::how_far::PlanError> {
        Ok(SharedPulse::new(Self {
            tripped: Arc::clone(&self.tripped),
            reason: self.reason,
            units: Arc::clone(&self.units),
        }))
    }
}

#[test]
fn job_resources_counters_tightening_alloc_merge_and_composed_pulse() {
    let host_tripped = Arc::new(AtomicBool::new(false));
    let host_units = Arc::new(AtomicU64::new(0));
    let host_pulse = SharedPulse::new(MeterPulse {
        tripped: Arc::clone(&host_tripped),
        reason: StopReason::TimedOut,
        units: Arc::clone(&host_units),
    });
    let host_limits = ResourceLimits::none()
        .with_max_width(4096)
        .with_max_input_bytes(1000)
        .with_max_output(500)
        .with_max_frames(10)
        .with_max_total_pixels(10_000)
        .with_prefer_fallible_allocations(AllocPreference::CodecDefault);
    let budget = StorageBudget::new(4096, 8);
    let host = JobResources::new(host_limits, budget, host_pulse);

    // Tighten may only narrow limits and shares counters/storage/pulse.
    let mut loose_or_tight = ResourceLimits::none()
        .with_max_width(8192) // looser than host -> host 4096 must win
        .with_max_height(2048) // new tighter bound -> adopted
        .with_max_input_bytes(600) // tighter -> adopted
        .with_max_output(2000) // looser -> host 500 must win
        .with_prefer_fallible_allocations(AllocPreference::Infallible); // looser -> CodecDefault wins
    loose_or_tight.threading = ThreadingPolicy::Sequential;
    let derived = host.tighten_limits(loose_or_tight);

    assert_eq!(derived.limits().max_width, Some(4096));
    assert_eq!(derived.limits().max_height, Some(2048));
    assert_eq!(derived.limits().max_input_bytes, Some(600));
    assert_eq!(derived.limits().max_output_bytes, Some(500));
    assert_eq!(derived.limits().threading, ThreadingPolicy::Sequential);
    assert_eq!(
        derived.limits().prefer_fallible_allocations,
        AllocPreference::CodecDefault
    );

    // Fallible beats CodecDefault and Infallible monotonically.
    let fallible = derived.tighten_limits(
        ResourceLimits::none().with_prefer_fallible_allocations(AllocPreference::Fallible),
    );
    assert_eq!(
        fallible.limits().prefer_fallible_allocations,
        AllocPreference::Fallible
    );
    let still_fallible = fallible.tighten_limits(
        ResourceLimits::none().with_prefer_fallible_allocations(AllocPreference::Infallible),
    );
    assert_eq!(
        still_fallible.limits().prefer_fallible_allocations,
        AllocPreference::Fallible
    );

    // Shared atomic counters observe updates across host and derived handles,
    // while tightened numeric caps stay handle-local.
    assert_eq!(derived.record_input_bytes(400).unwrap(), 400);
    assert_eq!(host.recorded_input_bytes(), 400);
    assert!(matches!(
        derived.record_input_bytes(201),
        Err(LimitExceeded::InputSize {
            actual: 601,
            max: 600
        })
    ));
    // Failed charge leaves counter untouched.
    assert_eq!(derived.recorded_input_bytes(), 400);
    // Overflow is rejected without mutating the counter.
    assert!(matches!(
        host.record_input_bytes(u64::MAX),
        Err(LimitExceeded::InputSize { .. })
    ));
    assert_eq!(host.recorded_input_bytes(), 400);

    assert_eq!(derived.record_output_bytes(500).unwrap(), 500);
    assert!(matches!(
        derived.record_output_bytes(1),
        Err(LimitExceeded::OutputSize {
            actual: 501,
            max: 500
        })
    ));

    assert_eq!(derived.record_frames(10).unwrap(), 10);
    assert!(matches!(
        derived.record_frames(1),
        Err(LimitExceeded::Frames {
            actual: 11,
            max: 10
        })
    ));

    assert_eq!(derived.record_pixels(10_000).unwrap(), 10_000);
    assert!(matches!(
        derived.record_pixels(1),
        Err(LimitExceeded::TotalPixels {
            actual: 10_001,
            max: 10_000
        })
    ));

    // Composing a default/child pulse NEVER drops host cancellation, preserves host
    // StopReason, forwards progress, and survives split() & share().
    let child_tripped = Arc::new(AtomicBool::new(false));
    let child_pulse = SharedPulse::new(StopOnly::new(ReasonStop {
        tripped: Arc::clone(&child_tripped),
        reason: StopReason::Cancelled,
    }));
    let with_default = host.with_child_pulse(SharedPulse::default());
    let with_child = host.with_child_pulse(child_pulse);
    let shared_child_pulse = with_default.pulse().share().unwrap();
    let split_children = with_default
        .pulse()
        .split(
            Execution::Unspecified,
            &[PhaseSpec::new("stage", 1, Total::Exact(10))],
        )
        .unwrap();

    with_default.pulse().advance(7);
    split_children[0].advance(3);
    assert_eq!(host_units.load(Ordering::SeqCst), 10);

    // Child-only trip stops derived handle without cancelling host.
    child_tripped.store(true, Ordering::SeqCst);
    assert_eq!(with_child.check_stop(), Err(StopReason::Cancelled));
    assert!(host.check_stop().is_ok());
    assert!(with_default.check_stop().is_ok());
    child_tripped.store(false, Ordering::SeqCst);

    // Host-only trip stops EVERY derived handle (including SharedPulse::default(),
    // shared clones, and split children) with host's exact StopReason::TimedOut!
    host_tripped.store(true, Ordering::SeqCst);
    assert_eq!(host.check_stop(), Err(StopReason::TimedOut));
    assert_eq!(derived.check_stop(), Err(StopReason::TimedOut));
    assert_eq!(with_default.check_stop(), Err(StopReason::TimedOut));
    assert_eq!(with_child.check_stop(), Err(StopReason::TimedOut));
    assert_eq!(shared_child_pulse.check(), Err(StopReason::TimedOut));
    assert_eq!(split_children[0].check(), Err(StopReason::TimedOut));
}
