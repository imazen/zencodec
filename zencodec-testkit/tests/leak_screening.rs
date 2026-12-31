//! Runtime allocation-delta, thread-count, and panic-unwind leak verification
//! using `zencodec_testkit::leak::CountingAlloc`.
//!
//! Runs inside a single test entrypoint so `#[global_allocator]` counts are not
//! perturbed by unrelated parallel test threads.

use zencodec_testkit::leak::{CountingAlloc, LeakCheck};
use zencodec_testkit::{ReferenceDecoderConfig, ReferenceEncoderConfig, TestImage};

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc::new();

#[test]
fn leak_screening_suite() {
    // 1. Reference codec end-to-end: still, animation flatness, corrupt/truncated,
    //    cancellation, and panicking sink unwind.
    let img = TestImage::rgba8_gradient(24, 16);
    LeakCheck::new()
        .with_warmup(2)
        .with_iterations(6)
        .check_codec(
            &ALLOC,
            ReferenceEncoderConfig::new(),
            ReferenceDecoderConfig,
            &img,
        )
        .expect("reference codec must pass full leak check with zero delta");

    // 2. Positive control: a retained allocation inside the measured loop MUST
    //    be caught with exact byte & block deltas (cleaned up afterward so the
    //    test binary itself remains leak-free under LSan).
    let mut retained: Vec<Vec<u8>> = Vec::new();
    let leak_err = LeakCheck::new()
        .with_warmup(1)
        .with_iterations(4)
        .check(&ALLOC, "positive_control", || {
            retained.push(vec![42u8; 256]);
        })
        .expect_err("retained allocations must fail LeakCheck");
    assert_eq!(leak_err.check, "positive_control");
    assert!(
        leak_err.detail.contains("delta_live_bytes=")
            && !leak_err.detail.contains("delta_live_bytes=0,"),
        "unexpected detail: {}",
        leak_err.detail
    );
    drop(retained);

    // 3. Panic-unwind check with heap allocations dropped on unwind.
    let delta = LeakCheck::new()
        .with_warmup(2)
        .with_iterations(5)
        .check_unwind(&ALLOC, "heap_unwind", || {
            let mut buf = Vec::with_capacity(1024);
            buf.push(7u8);
            std::hint::black_box(buf);
            panic!("deliberate unwind");
        })
        .expect("unwound heap buffers must report zero delta");
    assert!(delta.is_clean());
}
