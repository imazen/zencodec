//! Runtime allocation-delta, thread-count, and panic-unwind leak screening.
//!
//! Static screening (`check-leaks.py` / `clippy.toml` `disallowed-methods`)
//! catches explicit leak APIs and structural smells; this module provides the
//! runtime half: warm up global caches once, snapshot `(live_bytes,
//! live_blocks, linux_thread_count)`, run `N` iterations, and assert zero net
//! growth across normal decode/encode, animation multi-frame flatness,
//! corrupt-input error paths, cancellation, and `catch_unwind` panic unwinding.
//!
//! # Zero-`unsafe` default build
//!
//! The core types ([`AllocSnapshot`], [`LeakDelta`], [`LeakCheck`]) are Pure
//! safe-Rust and compile under `#![forbid(unsafe_code)]`. Global allocator
//! interception ([`CountingAlloc`]) requires `unsafe impl GlobalAlloc` and is
//! gated behind the opt-in `alloc-counter` crate feature so default builds of
//! `zencodec-testkit` (and `zencodec` itself) remain `#![forbid(unsafe_code)]`.
//!
//! # Usage in a downstream codec test binary
//!
//! Install [`CountingAlloc`] in a dedicated integration test binary (so
//! unrelated parallel tests do not perturb process-wide allocation counts),
//! enable `features = ["alloc-counter"]`, and call [`LeakCheck::check_codec`]:
//!
//! ```rust,ignore
//! use zencodec_testkit::TestImage;
//! use zencodec_testkit::leak::{CountingAlloc, LeakCheck};
//!
//! #[global_allocator]
//! static ALLOC: CountingAlloc = CountingAlloc::new();
//!
//! #[test]
//! fn codec_has_no_leaks() {
//!     let img = TestImage::rgba8_gradient(32, 24);
//!     LeakCheck::new()
//!         .check_codec(&ALLOC, MyEncoderConfig::new(), MyDecoderConfig::new(), &img)
//!         .expect("leak detected");
//! }
//! ```

use std::borrow::Cow;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Mutex, PoisonError};

use enough::{Stop, StopReason};
use zencodec::decode::{
    AnimationFrameDecoder, Decode, DecodeJob, DecodeRowSink, DecoderConfig, RowStrip, SinkError,
    StreamingDecode,
};
use zencodec::encode::{AnimationFrameEncoder, EncodeJob, Encoder, EncoderConfig};
use zencodec::{Metadata, SharedPulse};
use zenpixels::{PixelFormat, PixelViewMut};

use crate::{Conformance, Failure, TestImage, fail};

/// Serializes leak checks within the same process so two concurrent
/// [`LeakCheck`] calls cannot observe each other's transient allocations.
static LEAK_CHECK_LOCK: Mutex<()> = Mutex::new(());

/// Point-in-time snapshot of live allocations and OS thread count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct AllocSnapshot {
    live_bytes: isize,
    live_blocks: isize,
    threads: Option<usize>,
}

impl AllocSnapshot {
    /// Construct a snapshot from explicit counters.
    pub const fn new(live_bytes: isize, live_blocks: isize, threads: Option<usize>) -> Self {
        Self {
            live_bytes,
            live_blocks,
            threads,
        }
    }

    /// Net currently live heap bytes recorded by the allocator.
    pub const fn live_bytes(&self) -> isize {
        self.live_bytes
    }

    /// Net currently live heap allocation blocks recorded by the allocator.
    pub const fn live_blocks(&self) -> isize {
        self.live_blocks
    }

    /// Current OS thread count if available on this platform.
    pub const fn threads(&self) -> Option<usize> {
        self.threads
    }

    /// Compute the signed delta (`self - earlier`).
    pub const fn delta_since(&self, earlier: Self) -> LeakDelta {
        let threads = match (self.threads, earlier.threads) {
            (Some(after), Some(before)) => Some(after as isize - before as isize),
            _ => None,
        };
        LeakDelta {
            live_bytes: self.live_bytes - earlier.live_bytes,
            live_blocks: self.live_blocks - earlier.live_blocks,
            threads,
        }
    }

    /// Read the current process's OS thread count from `/proc/self/status` on
    /// Linux without heap allocation. Returns `None` on non-Linux targets or if
    /// `/proc/self/status` is unavailable.
    pub fn linux_thread_count() -> Option<usize> {
        #[cfg(all(target_os = "linux", not(miri)))]
        {
            use std::fs::File;
            use std::io::Read;

            let mut file = File::open("/proc/self/status").ok()?;
            let mut buf = [0u8; 4096];
            let n = file.read(&mut buf).ok()?;
            parse_proc_status_threads(&buf[..n])
        }
        #[cfg(not(all(target_os = "linux", not(miri))))]
        {
            None
        }
    }
}

#[cfg(any(all(target_os = "linux", not(miri)), test))]
fn parse_proc_status_threads(bytes: &[u8]) -> Option<usize> {
    let text = core::str::from_utf8(bytes).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Threads:") {
            return rest.trim().parse::<usize>().ok();
        }
    }
    None
}

/// Signed difference between two [`AllocSnapshot`]s.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct LeakDelta {
    live_bytes: isize,
    live_blocks: isize,
    threads: Option<isize>,
}

impl LeakDelta {
    /// Net change in live bytes (`after - before`).
    pub const fn live_bytes(&self) -> isize {
        self.live_bytes
    }

    /// Net change in live allocation blocks (`after - before`).
    pub const fn live_blocks(&self) -> isize {
        self.live_blocks
    }

    /// Net change in OS threads (`after - before`), if sampled on this host.
    pub const fn threads(&self) -> Option<isize> {
        self.threads
    }

    /// Returns `true` when bytes, blocks, and (when measured) thread count
    /// deltas are all zero.
    pub const fn is_clean(&self) -> bool {
        let threads_ok = match self.threads {
            Some(dt) => dt == 0,
            None => true,
        };
        self.live_bytes == 0 && self.live_blocks == 0 && threads_ok
    }
}

impl fmt::Display for LeakDelta {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.threads {
            Some(dt) => write!(
                f,
                "delta_live_bytes={}, delta_live_blocks={}, delta_threads={}",
                self.live_bytes, self.live_blocks, dt
            ),
            None => write!(
                f,
                "delta_live_bytes={}, delta_live_blocks={}, delta_threads=n/a",
                self.live_bytes, self.live_blocks
            ),
        }
    }
}

/// Thin [`std::alloc::System`] wrapper that counts live heap bytes and blocks.
///
/// Requires the `alloc-counter` crate feature. Install once at crate root in a
/// dedicated test binary with `#[global_allocator]`.
#[cfg(feature = "alloc-counter")]
pub struct CountingAlloc {
    live_bytes: core::sync::atomic::AtomicIsize,
    live_blocks: core::sync::atomic::AtomicIsize,
}

#[cfg(feature = "alloc-counter")]
impl CountingAlloc {
    /// Create a zero-initialized allocator counter.
    pub const fn new() -> Self {
        Self {
            live_bytes: core::sync::atomic::AtomicIsize::new(0),
            live_blocks: core::sync::atomic::AtomicIsize::new(0),
        }
    }

    /// Sample `(live_bytes, live_blocks, linux_thread_count)` without allocating.
    pub fn snapshot(&self) -> AllocSnapshot {
        use core::sync::atomic::{Ordering, fence};

        fence(Ordering::SeqCst);
        let live_bytes = self.live_bytes.load(Ordering::Acquire);
        let live_blocks = self.live_blocks.load(Ordering::Acquire);
        let threads = AllocSnapshot::linux_thread_count();
        AllocSnapshot::new(live_bytes, live_blocks, threads)
    }
}

#[cfg(feature = "alloc-counter")]
impl Default for CountingAlloc {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "alloc-counter")]
#[allow(unsafe_code)]
// SAFETY: Every method delegates directly to `std::alloc::System` with the
// exact `Layout` and pointer preconditions required by `GlobalAlloc`, updating
// only relaxed atomic counters on successful allocation/deallocation.
unsafe impl std::alloc::GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        use core::sync::atomic::Ordering;

        // SAFETY: Caller upholds `GlobalAlloc::alloc` preconditions.
        let ptr = unsafe { std::alloc::System.alloc(layout) };
        if !ptr.is_null() {
            self.live_bytes
                .fetch_add(layout.size() as isize, Ordering::Relaxed);
            self.live_blocks.fetch_add(1, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
        use core::sync::atomic::Ordering;

        // SAFETY: Caller upholds `GlobalAlloc::alloc_zeroed` preconditions.
        let ptr = unsafe { std::alloc::System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            self.live_bytes
                .fetch_add(layout.size() as isize, Ordering::Relaxed);
            self.live_blocks.fetch_add(1, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        use core::sync::atomic::Ordering;

        self.live_bytes
            .fetch_sub(layout.size() as isize, Ordering::Relaxed);
        self.live_blocks.fetch_sub(1, Ordering::Relaxed);
        // SAFETY: Caller upholds `GlobalAlloc::dealloc` preconditions.
        unsafe { std::alloc::System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
        use core::sync::atomic::Ordering;

        // SAFETY: Caller upholds `GlobalAlloc::realloc` preconditions.
        let new_ptr = unsafe { std::alloc::System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            let diff = new_size as isize - layout.size() as isize;
            self.live_bytes.fetch_add(diff, Ordering::Relaxed);
        }
        new_ptr
    }
}

/// Configurable warm-up + steady-state allocation-delta harness.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct LeakCheck {
    warmup: usize,
    iterations: usize,
    check_threads: bool,
}

impl Default for LeakCheck {
    fn default() -> Self {
        Self::new()
    }
}

impl LeakCheck {
    /// Create a harness with default warm-up (`2`), measured iterations (`8`),
    /// and thread-count checking enabled.
    pub const fn new() -> Self {
        Self {
            warmup: 2,
            iterations: 8,
            check_threads: true,
        }
    }

    /// Set how many warm-up iterations run before the baseline snapshot to
    /// settle one-time global caches (`OnceLock`, LUTs, TLS).
    pub const fn with_warmup(mut self, warmup: usize) -> Self {
        self.warmup = warmup;
        self
    }

    /// Set how many measured iterations run between snapshots.
    pub const fn with_iterations(mut self, iterations: usize) -> Self {
        self.iterations = iterations;
        self
    }

    /// Enable or disable asserting constant OS thread count across iterations.
    pub const fn with_check_threads(mut self, enabled: bool) -> Self {
        self.check_threads = enabled;
        self
    }

    /// Warm up `op`, snapshot with `snapshot`, run measured iterations, and
    /// assert zero net growth in live bytes, live blocks, and (when enabled)
    /// OS thread count.
    pub fn check_with(
        &self,
        name: &'static str,
        snapshot: impl Fn() -> AllocSnapshot,
        op: impl FnMut(),
    ) -> Result<LeakDelta, Failure> {
        let _guard = LEAK_CHECK_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.check_with_locked(name, snapshot, op)
    }

    fn check_with_locked(
        &self,
        name: &'static str,
        snapshot: impl Fn() -> AllocSnapshot,
        mut op: impl FnMut(),
    ) -> Result<LeakDelta, Failure> {
        for _ in 0..self.warmup {
            op();
        }
        let before = snapshot();
        for _ in 0..self.iterations {
            op();
        }
        let after = snapshot();
        let delta = after.delta_since(before);
        let thread_leak = self.check_threads && delta.threads().is_some_and(|dt| dt != 0);
        if delta.live_bytes() != 0 || delta.live_blocks() != 0 || thread_leak {
            return Err(fail(
                name,
                format!(
                    "leak detected over {} iterations (after {} warmup): {delta}",
                    self.iterations, self.warmup
                ),
            ));
        }
        Ok(delta)
    }

    /// Convenience wrapper around [`Self::check_with`] using [`CountingAlloc`].
    #[cfg(feature = "alloc-counter")]
    pub fn check(
        &self,
        alloc: &CountingAlloc,
        name: &'static str,
        op: impl FnMut(),
    ) -> Result<LeakDelta, Failure> {
        self.check_with(name, || alloc.snapshot(), op)
    }

    /// Run a closure that may panic inside [`std::panic::catch_unwind`],
    /// dropping the caught panic payload on every iteration, and assert zero
    /// net leaked bytes, blocks, or threads after warm-up.
    ///
    /// Temporarily installs a silent panic hook while holding the internal
    /// serialization lock so test-harness output capture buffers do not grow
    /// across measured panic iterations.
    pub fn check_unwind_with(
        &self,
        name: &'static str,
        snapshot: impl Fn() -> AllocSnapshot,
        mut op: impl FnMut(),
    ) -> Result<LeakDelta, Failure> {
        type PanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send>;
        struct PanicHookGuard(Option<PanicHook>);
        impl Drop for PanicHookGuard {
            fn drop(&mut self) {
                if let Some(prev) = self.0.take() {
                    std::panic::set_hook(prev);
                }
            }
        }

        let _lock = LEAK_CHECK_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let _hook_guard = PanicHookGuard(Some(prev));

        self.check_with_locked(name, snapshot, || {
            let res = catch_unwind(AssertUnwindSafe(&mut op));
            drop(res);
        })
    }

    /// Convenience wrapper around [`Self::check_unwind_with`] using
    /// [`CountingAlloc`].
    #[cfg(feature = "alloc-counter")]
    pub fn check_unwind(
        &self,
        alloc: &CountingAlloc,
        name: &'static str,
        op: impl FnMut(),
    ) -> Result<LeakDelta, Failure> {
        self.check_unwind_with(name, || alloc.snapshot(), op)
    }

    /// Run a full codec leak-screening sweep covering:
    ///
    /// 1. Still encode + one-shot decode (and streaming decode if advertised).
    /// 2. Animation multi-frame flatness (when both ends advertise animation):
    ///    4-frame and 12-frame encode/decode cycles via borrowed and owned
    ///    frame APIs.
    /// 3. Corrupt and truncated input error paths.
    /// 4. Pre-cancelled encode and decode paths via [`SharedPulse`].
    /// 5. Panic-unwind safety when a [`DecodeRowSink`] panics mid-decode.
    pub fn check_codec_with<E, D>(
        &self,
        snapshot: impl Fn() -> AllocSnapshot,
        enc: E,
        dec: D,
        img: &TestImage,
    ) -> Conformance
    where
        E: EncoderConfig,
        D: DecoderConfig,
        <E::Job as EncodeJob>::Enc: Encoder<Error = E::Error>,
        <E::Job as EncodeJob>::AnimationFrameEnc: AnimationFrameEncoder,
    {
        // Pre-encode one canonical payload outside the measured window so
        // decode, truncation, cancel, and unwind tests reuse it deterministically.
        let encoded = enc
            .clone()
            .job()
            .with_unfiltered_metadata(Metadata::none())
            .encoder()
            .map_err(|e| fail("leak_codec_setup", format!("encoder init: {e}")))?
            .encode(img.as_slice())
            .map_err(|e| fail("leak_codec_setup", format!("encode: {e}")))?
            .into_vec();

        // 1. Normal still encode + decode (+ streaming decode if supported).
        self.check_with("leak_still_roundtrip", &snapshot, || {
            if let Ok(encoder) = enc
                .clone()
                .job()
                .with_unfiltered_metadata(Metadata::none())
                .encoder()
                && let Ok(out) = encoder.encode(img.as_slice())
            {
                let bytes = out.into_vec();
                if let Ok(decoder) = dec.clone().job().decoder(Cow::Borrowed(&bytes), &[]) {
                    let _ = decoder.decode();
                }
                if D::capabilities().streaming()
                    && let Ok(mut sd) = dec
                        .clone()
                        .job()
                        .streaming_decoder(Cow::Borrowed(&bytes), &[])
                {
                    while let Ok(Some(_)) = sd.next_batch() {}
                }
            }
        })?;

        // 2. Animation multi-frame flatness (4 frames & 12 frames).
        if E::capabilities().animation() && D::capabilities().animation() {
            let frames_4: Vec<TestImage> = (0..4u8)
                .map(|s| TestImage::rgba8_gradient_seeded(img.width, img.height, s))
                .collect();
            let frames_12: Vec<TestImage> = (0..12u8)
                .map(|s| TestImage::rgba8_gradient_seeded(img.width, img.height, s))
                .collect();

            self.check_with("leak_animation_flatness", &snapshot, || {
                for frames in [&frames_4, &frames_12] {
                    if let Ok(mut a) = enc
                        .clone()
                        .job()
                        .with_unfiltered_metadata(Metadata::none())
                        .with_loop_count(Some(0))
                        .animation_frame_encoder()
                    {
                        let mut ok = true;
                        for (i, f) in frames.iter().enumerate() {
                            if a.push_frame(
                                f.as_slice(),
                                zencodec::animation::FrameDuration::from_millis(40 + i as u32 * 10),
                                None,
                            )
                            .is_err()
                            {
                                ok = false;
                                break;
                            }
                        }
                        if ok && let Ok(anim_bytes) = a.finish(None) {
                            let raw = anim_bytes.into_vec();
                            if let Ok(mut d) = dec
                                .clone()
                                .job()
                                .animation_frame_decoder(Cow::Borrowed(&raw), &[])
                            {
                                while let Ok(Some(_)) = d.render_next_frame(None) {}
                            }
                            if let Ok(mut d) = dec
                                .clone()
                                .job()
                                .animation_frame_decoder(Cow::Borrowed(&raw), &[])
                            {
                                while let Ok(Some(_)) = d.render_next_frame_owned(None) {}
                            }
                        }
                    }
                }
            })?;
        }

        // 3. Corrupt / truncated input error paths.
        let mut corrupt = encoded.clone();
        for b in corrupt.iter_mut().step_by(3) {
            *b ^= 0xA5;
        }
        let trunc_lens = [
            0,
            1.min(encoded.len()),
            encoded.len() / 4,
            encoded.len() / 2,
            encoded.len().saturating_sub(1),
        ];
        self.check_with("leak_corrupt_and_truncated", &snapshot, || {
            for &len in &trunc_lens {
                let slice = &encoded[..len];
                if let Ok(d) = dec.clone().job().decoder(Cow::Borrowed(slice), &[]) {
                    let _ = d.decode();
                }
            }
            if let Ok(d) = dec.clone().job().decoder(Cow::Borrowed(&corrupt), &[]) {
                let _ = d.decode();
            }
            let garbage = [0xFFu8; 64];
            if let Ok(d) = dec.clone().job().decoder(Cow::Borrowed(&garbage), &[]) {
                let _ = d.decode();
            }
        })?;

        // 4. Cancellation paths.
        struct AlwaysCancelled;
        impl Stop for AlwaysCancelled {
            fn check(&self) -> Result<(), StopReason> {
                Err(StopReason::Cancelled)
            }
        }
        self.check_with("leak_cancellation", &snapshot, || {
            let pulse = SharedPulse::new(zencodec::how_far::StopOnly::new(AlwaysCancelled));
            if let Ok(encoder) = enc
                .clone()
                .job()
                .with_pulse(pulse.clone())
                .with_unfiltered_metadata(Metadata::none())
                .encoder()
            {
                let _ = encoder.encode(img.as_slice());
            }
            if let Ok(decoder) = dec
                .clone()
                .job()
                .with_pulse(pulse)
                .decoder(Cow::Borrowed(&encoded), &[])
            {
                let _ = decoder.decode();
            }
        })?;

        // 5. Panic-unwind safety when a DecodeRowSink panics mid-decode.
        struct PanickingSink;
        impl DecodeRowSink for PanickingSink {
            fn begin(&mut self, _w: u32, _h: u32, _desc: PixelFormat) -> Result<(), SinkError> {
                Ok(())
            }
            fn provide_next_buffer(
                &mut self,
                _strip: RowStrip,
                _desc: &PixelFormat,
            ) -> Result<PixelViewMut<'_>, SinkError> {
                panic!("simulated sink panic for unwind leak check");
            }
        }
        self.check_unwind_with("leak_panic_unwind", &snapshot, || {
            let mut sink = PanickingSink;
            let _ = dec
                .clone()
                .job()
                .push_decoder(Cow::Borrowed(&encoded), &mut sink, &[]);
        })?;

        Ok(())
    }

    /// Convenience wrapper around [`Self::check_codec_with`] using
    /// [`CountingAlloc`].
    #[cfg(feature = "alloc-counter")]
    pub fn check_codec<E, D>(
        &self,
        alloc: &CountingAlloc,
        enc: E,
        dec: D,
        img: &TestImage,
    ) -> Conformance
    where
        E: EncoderConfig,
        D: DecoderConfig,
        <E::Job as EncodeJob>::Enc: Encoder<Error = E::Error>,
        <E::Job as EncodeJob>::AnimationFrameEnc: AnimationFrameEncoder,
    {
        self.check_codec_with(|| alloc.snapshot(), enc, dec, img)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;

    #[test]
    fn parse_proc_status_threads_extracts_count() {
        let sample = b"Name:\ttest\nState:\tR (running)\nThreads:\t7\nSigQ:\t0/123\n";
        assert_eq!(parse_proc_status_threads(sample), Some(7));
        assert_eq!(parse_proc_status_threads(b"Name:\tno-threads\n"), None);
    }

    #[test]
    fn delta_detects_clean_and_leaking_snapshots() {
        let a = AllocSnapshot::new(100, 3, Some(1));
        let b = AllocSnapshot::new(100, 3, Some(1));
        let clean = b.delta_since(a);
        assert!(clean.is_clean());
        assert_eq!(clean.live_bytes(), 0);
        assert_eq!(clean.live_blocks(), 0);
        assert_eq!(clean.threads(), Some(0));

        let c = AllocSnapshot::new(164, 4, Some(2));
        let dirty = c.delta_since(a);
        assert!(!dirty.is_clean());
        assert_eq!(dirty.live_bytes(), 64);
        assert_eq!(dirty.live_blocks(), 1);
        assert_eq!(dirty.threads(), Some(1));
    }

    #[test]
    fn check_with_catches_simulated_growth() {
        let bytes = Cell::new(0isize);
        let err = LeakCheck::new()
            .with_warmup(1)
            .with_iterations(4)
            .with_check_threads(false)
            .check_with(
                "simulated",
                || AllocSnapshot::new(bytes.get(), bytes.get() / 8, None),
                || bytes.set(bytes.get() + 64),
            )
            .expect_err("growing live bytes must fail");
        assert_eq!(err.check, "simulated");
        assert!(err.detail.contains("delta_live_bytes=256"));
    }

    #[test]
    fn check_unwind_with_passes_when_counters_stay_flat() {
        let delta = LeakCheck::new()
            .with_warmup(1)
            .with_iterations(3)
            .check_unwind_with(
                "unwind_flat",
                || AllocSnapshot::new(0, 0, Some(1)),
                || {
                    let mut v = Vec::with_capacity(64);
                    v.push(1u8);
                    std::hint::black_box(v);
                    panic!("expected test unwind");
                },
            )
            .expect("flat unwind must pass");
        assert!(delta.is_clean());
    }
}
