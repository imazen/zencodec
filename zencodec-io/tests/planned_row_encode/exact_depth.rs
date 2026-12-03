//! Draft regressions; these reuse the parent's recording job/encoder, unchanged.
use super::*;
use row_encode::{ExactDepthContradiction, Raster, Refusal};
use std::num::NonZeroU32;
use zencodec::helpers::codec_spec;
use zencodec::operation::{OutputSchedule, Selection};
use zencodec::sample::{ExactDepth, ExactDepthError};
use zenpixels::{SampleType, SignalRange};

fn claim() -> ExactDepth {
    ExactDepth::new(SampleType::U16, SignalRange::Full, 8, 16).unwrap()
}

#[derive(Clone)]
struct ClaimJob {
    inner: Job,
    expected: Option<ExactDepth>,
    interpretation: Option<(PixelFormat, zencodec::decode::RowMetadata)>,
}
impl EncodeJob for ClaimJob {
    type Error = io::Error;
    type Enc = OneShotEnc;
    type RowEnc = ClaimEncoder;
    type AnimationFrameEnc = zencodec::advanced::Unsupported<io::Error>;
    fn with_pulse(self, _: SharedPulse) -> Self {
        self
    }
    fn with_limits(self, _: ResourceLimits) -> Self {
        self
    }
    fn with_unfiltered_metadata(self, _: Metadata) -> Self {
        self
    }
    fn plan_encode(&self, declaration: &EncodeDeclaration) -> Result<EncodePlan, BoxedError> {
        assert_eq!(declaration.exact_depth, self.expected);
        if let Some((spec, metadata)) = &self.interpretation {
            assert_eq!(&declaration.pixel_format, spec);
            assert_eq!(declaration.pixel_metadata.as_ref(), Some(metadata));
        }
        self.inner.plan_encode(declaration)
    }
    fn encoder(self) -> Result<Self::Enc, Self::Error> {
        self.inner.encoder()
    }
    fn row_encoder(self, declaration: &EncodeDeclaration) -> Result<Self::RowEnc, Self::Error> {
        assert_eq!(declaration.exact_depth, self.expected);
        if let Some((spec, metadata)) = &self.interpretation {
            assert_eq!(&declaration.pixel_format, spec);
            assert_eq!(declaration.pixel_metadata.as_ref(), Some(metadata));
        }
        Ok(ClaimEncoder {
            inner: self.inner.row_encoder(declaration)?,
            expected: self.expected,
            interpretation: self.interpretation,
        })
    }
    fn animation_frame_encoder(
        self,
    ) -> Result<zencodec::advanced::Unsupported<io::Error>, Self::Error> {
        panic!("no fallback")
    }
}
#[derive(Clone)]
struct ClaimConfig(ClaimJob);
impl EncoderConfig for ClaimConfig {
    type Error = io::Error;
    type Job = ClaimJob;
    fn format() -> ImageFormat {
        ImageFormat::Pnm
    }
    fn supported_pixel_formats() -> &'static [PixelFormat] {
        static SUPPORTED: &[PixelFormat] = &[codec_spec(zenpixels::SampleLayout::RGB16)];
        SUPPORTED
    }
    fn job(self) -> Self::Job {
        self.0
    }
}
struct ClaimEncoder {
    inner: Enc,
    expected: Option<ExactDepth>,
    interpretation: Option<(PixelFormat, zencodec::decode::RowMetadata)>,
}
impl RowEncoder for ClaimEncoder {
    type Error = io::Error;
    fn reject(op: UnsupportedOperation) -> Self::Error {
        io::Error::other(op)
    }
    fn plan(&self) -> &EncodePlan {
        self.inner.plan()
    }
    fn pending_output(&self) -> &[u8] {
        self.inner.pending_output()
    }
    fn consume_output(&mut self, n: usize) {
        self.inner.consume_output(n);
    }
    fn push_rows(&mut self, pixels: PixelView<'_>) -> Result<(), Self::Error> {
        assert_eq!(
            pixels.attached_claims().depth,
            self.expected,
            "driver must preserve all verified depth evidence"
        );
        if let Some((spec, metadata)) = &self.interpretation {
            let mut observed = zencodec::decode::RowMetadata::from_view(&pixels);
            observed.claims.depth = None;
            assert_eq!(pixels.format(), spec);
            assert_eq!(&observed, metadata);
        }
        if let Some(exact) = self.expected {
            assert!(
                exact.holds_for(&pixels).unwrap(),
                "bad strip reached encoder"
            );
        }
        self.inner.push_rows(pixels)
    }
    fn finish_output(
        self,
    ) -> Result<zencodec::output_patch::OutputFinish<EncodeOutput>, Self::Error> {
        self.inner.finish_output()
    }
}

#[derive(Clone, Copy)]
enum Route {
    Legacy,
    Typed,
    Erased,
    ErasedDestination,
}
const ROUTES: [Route; 4] = [
    Route::Legacy,
    Route::Typed,
    Route::Erased,
    Route::ErasedDestination,
];
fn run<S: Source, W: io::Write, R: OperationPolicy>(
    route: Route,
    job: ClaimJob,
    source: S,
    writer: W,
    policy: R,
    options: Options,
) -> Result<row_encode::Completed, At<row_encode::Failure>> {
    run_with_pulse(
        route,
        job,
        source,
        writer,
        policy,
        options,
        &zencodec::NoPulse,
    )
}
fn run_with_pulse<S: Source, W: io::Write, R: OperationPolicy>(
    route: Route,
    job: ClaimJob,
    source: S,
    writer: W,
    policy: R,
    options: Options,
    pulse: &dyn zencodec::Pulse,
) -> Result<row_encode::Completed, At<row_encode::Failure>> {
    match route {
        Route::Legacy => row_encode::encode(job, source, writer, policy, options, Some(pulse)),
        Route::Typed => row_encode::encode_job(job, source, writer, policy, options, Some(pulse)),
        Route::Erased => row_encode::encode_dyn_job(
            ClaimConfig(job).dyn_job(),
            source,
            writer,
            policy,
            options,
            Some(pulse),
        ),
        Route::ErasedDestination => row_encode::encode_dyn_job_to_destination(
            ClaimConfig(job).dyn_job(),
            source,
            zencodec_io::destination::Forward(writer),
            policy,
            options,
            Some(pulse),
        ),
    }
}
fn options(storage: StorageBudget) -> Options {
    Options::new(storage, 4096).with_batch_rows(NonZeroU32::new(2).unwrap())
}
fn setup(descriptor: PixelFormat, height: u32, exact: Option<ExactDepth>) -> Setup {
    let s = Setup::new();
    let mut description = Description::new(
        2,
        height,
        descriptor
            .with_primaries(zenpixels::Primaries::DisplayP3)
            .unwrap(),
    );
    description.exact_depth = exact;
    *s.description.lock().unwrap_or_else(PoisonError::into_inner) = description;
    s
}
fn job(s: &Setup) -> ClaimJob {
    ClaimJob {
        inner: s.job(),
        expected: s
            .description
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .exact_depth,
        interpretation: None,
    }
}
struct Samples {
    inner: Rows,
    bad_row: Option<u32>,
    change_after_read: bool,
}
impl Source for Samples {
    type Error = io::Error;
    fn description(&self) -> Description {
        self.inner.description()
    }
    fn read_rows(
        &mut self,
        first: u32,
        mut rows: PixelViewMut<'_>,
        _: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), Self::Error> {
        event(&self.inner.events, "read");
        for row in 0..rows.height() {
            // Repeated byte 7 is canonical eight-bit U16 value 7 * 257.
            rows.row_mut(row).fill(7);
            if self.bad_row == Some(first + row) {
                rows.row_mut(row)[..2].copy_from_slice(&1u16.to_ne_bytes());
            }
        }
        if self.change_after_read {
            self.inner
                .description
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .exact_depth = None;
        }
        Ok(())
    }
}
fn samples(s: &Setup, bad_row: Option<u32>) -> Samples {
    Samples {
        inner: s.rows(),
        bad_row,
        change_after_read: false,
    }
}

#[test]
fn description_defaults_builders_debug_and_eq_include_evidence() {
    let plain = Description::new(2, 3, codec_spec(zenpixels::SampleLayout::RGB16));
    let claimed = plain.clone().with_exact_depth(claim());
    assert_eq!(plain.exact_depth, None);
    assert_ne!(plain, claimed);
    assert_eq!(claimed, claimed.clone());
    assert!(format!("{claimed:?}").contains("exact_depth: Some"));
}

#[test]
fn claims_reach_typed_erased_and_legacy_consumers_without_creating_a_fidelity_requirement() {
    for route in ROUTES {
        for exact in [None, Some(claim())] {
            let s = setup(codec_spec(zenpixels::SampleLayout::RGB16), 2, exact);
            let done = run(
                route,
                job(&s),
                samples(&s, None),
                s.writer(),
                PolicySet::new(),
                options(StorageBudget::new(4096, 16)),
            )
            .unwrap();
            assert_eq!(done.emitted, 26); // header + two 12-byte rows + tail
            assert_eq!(done.schedule, OutputSchedule::FinishFirst);
            assert_eq!(
                s.events
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .filter(|e| **e == "push")
                    .count(),
                1
            );
        }
    }
}

#[test]
fn inconsistent_claims_refuse_before_native_start_source_reads_or_publication() {
    let cases = [
        (
            codec_spec(zenpixels::SampleLayout::RGB8),
            claim(),
            ExactDepthError::FormatMismatch,
        ),
        (
            codec_spec(zenpixels::SampleLayout::RGB16)
                .with_range(SignalRange::Narrow)
                .unwrap(),
            claim(),
            ExactDepthError::FormatMismatch,
        ),
        (
            codec_spec(zenpixels::SampleLayout::CMYK8),
            ExactDepth::new(SampleType::U8, SignalRange::Full, 8, 8).unwrap(),
            ExactDepthError::UnsupportedLayout,
        ),
    ];
    for route in ROUTES {
        for (descriptor, exact, expected) in cases.clone() {
            let s = setup(descriptor, 2, Some(exact));
            let storage = StorageBudget::new(4096, 16);
            let error = run(
                route,
                job(&s),
                samples(&s, None),
                s.writer(),
                PolicySet::new(),
                options(storage.clone()),
            )
            .unwrap_err();
            assert_eq!(error.error().stage, Stage::Prepare);
            assert_eq!(
                zencodec::find_cause::<ExactDepthError>(&error),
                Some(&expected)
            );
            assert_eq!(error.error().emitted, 0);
            assert!(
                s.bytes
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_empty()
            );
            assert!(
                !s.events
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .any(|e| ["plan", "start", "read", "push", "write", "finish"].contains(e))
            );
            assert_eq!(storage.reserved_bytes(), 0);
        }
    }
}

#[test]
fn false_initial_and_later_claims_never_push_a_partial_bad_strip_or_retry() {
    for route in ROUTES {
        for schedule in [OutputSchedule::Live, OutputSchedule::FinishFirst] {
            for first_bad in [0, 5] {
                let s = setup(codec_spec(zenpixels::SampleLayout::RGB16), 6, Some(claim()));
                let storage = StorageBudget::new(4096, 16);
                let error = run(
                    route,
                    job(&s),
                    samples(&s, Some(first_bad)),
                    s.writer(),
                    PolicySet::new().require_output_schedule(schedule),
                    options(storage.clone()),
                )
                .unwrap_err();
                assert_eq!(error.error().stage, Stage::Encode);
                let detail = zencodec::find_cause::<ExactDepthContradiction>(&error).unwrap();
                assert_eq!(detail.first_row, first_bad);
                assert_eq!(detail.claim, claim());
                let good_strips = if first_bad == 0 { 0 } else { 2 };
                let events = s.events.lock().unwrap_or_else(PoisonError::into_inner);
                assert_eq!(events.iter().filter(|e| **e == "push").count(), good_strips);
                assert_eq!(
                    events.iter().filter(|e| **e == "read").count(),
                    good_strips + 1
                );
                assert_eq!(events.iter().filter(|e| **e == "start").count(), 1);
                assert!(!events.contains(&"finish"));
                let emitted = if schedule == OutputSchedule::Live {
                    1 + good_strips * 24
                } else {
                    0
                };
                assert_eq!(error.error().emitted, emitted as u64);
                assert_eq!(error.error().patched_bytes, 0);
                let mut expected = if emitted == 0 { vec![] } else { vec![80] };
                if emitted != 0 {
                    expected.extend(vec![7; good_strips * 24]);
                }
                assert_eq!(
                    *s.bytes.lock().unwrap_or_else(PoisonError::into_inner),
                    expected
                );
                let records: Vec<_> = error.error().report.decisions().collect();
                assert_eq!(records.len(), 1);
                assert!(match records[0].selected {
                    Some(Selection::OutputSchedule(offer)) if matches!(route, Route::Legacy) =>
                        offer.schedule == schedule,
                    Some(Selection::EncodeRoute(offer)) if !matches!(route, Route::Legacy) =>
                        offer.output.schedule == schedule,
                    _ => false,
                });
                assert_eq!(storage.reserved_bytes(), 0);
            }
        }
    }
}

#[test]
fn changing_only_evidence_in_policy_or_source_read_is_terminal() {
    for route in [Route::Typed, Route::Erased, Route::ErasedDestination] {
        for during_read in [false, true] {
            let s = setup(codec_spec(zenpixels::SampleLayout::RGB16), 2, Some(claim()));
            let mut input = samples(&s, None);
            input.change_after_read = during_read;
            let error = run(
                route,
                job(&s),
                input,
                s.writer(),
                BoundPolicy::new(
                    PolicySet::new(),
                    Resolver(|| {
                        if !during_read {
                            s.description
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .exact_depth = None;
                        }
                    }),
                ),
                options(StorageBudget::new(4096, 16)),
            )
            .unwrap_err();
            assert_eq!(error.error().stage, Stage::Read);
            assert_eq!(
                zencodec::find_cause::<Refusal>(&error),
                Some(&Refusal::SourceChanged)
            );
            assert_eq!(error.error().emitted, 0);
            assert!(
                s.bytes
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_empty()
            );
            let events = s.events.lock().unwrap_or_else(PoisonError::into_inner);
            assert!(!events.contains(&"push"));
            assert!(!events.contains(&"finish"));
            assert_eq!(events.contains(&"start"), during_read);
        }
    }
}

#[test]
fn raster_copies_the_claim_but_not_stride_or_rgbx_padding_into_the_verifier() {
    for route in ROUTES {
        // Undefined X bytes and row padding deliberately contradict the 1-bit
        // assertion; only real RGB values may be checked. Final row has no pad.
        let bytes = [0, 255, 0, 7, 3, 4, 5, 6, 255, 0, 255, 9];
        let exact = ExactDepth::new(SampleType::U8, SignalRange::Full, 1, 8).unwrap();
        let pixels = PixelView::new_with_format_cow(
            &bytes,
            1,
            2,
            8,
            zenpixels::FormatCow::from_owned(
                codec_spec(zenpixels::SampleLayout::RGBX8)
                    .with_primaries(zenpixels::Primaries::DisplayP3)
                    .unwrap(),
            ),
        )
        .unwrap();
        let raster = Raster::new(pixels).with_exact_depth(exact);
        assert_eq!(raster.description().exact_depth, Some(exact));
        let s = setup(codec_spec(zenpixels::SampleLayout::RGBX8), 2, Some(exact));
        let done = run(
            route,
            job(&s),
            raster,
            s.writer(),
            PolicySet::new(),
            options(StorageBudget::new(4096, 16)),
        )
        .unwrap();
        assert_eq!(done.emitted, 10);
        assert_eq!(
            *s.bytes.lock().unwrap_or_else(PoisonError::into_inner),
            [80, 0, 255, 0, 7, 255, 0, 255, 9, 90]
        );
    }
}

#[repr(align(2))]
struct Aligned<const N: usize>([u8; N]);

#[test]
fn strided_u16_narrow_color_checks_full_scale_alpha_and_excludes_row_padding() {
    for route in ROUTES {
        for bad_alpha in [false, true] {
            let descriptor = codec_spec(zenpixels::SampleLayout::GRAYA16)
                .with_range(SignalRange::Narrow)
                .unwrap();
            let exact = ExactDepth::new(SampleType::U16, SignalRange::Narrow, 10, 10).unwrap();
            let mut bytes = Aligned([1; 12]);
            for (offset, value) in [
                (0, 64u16),
                (2, 65535),
                (8, 128),
                (10, if bad_alpha { 32768 } else { 65535 }),
            ] {
                bytes.0[offset..offset + 2].copy_from_slice(&value.to_ne_bytes());
            }
            let pixels = PixelView::new_with_format_cow(
                &bytes.0,
                1,
                2,
                8,
                zenpixels::FormatCow::from_owned(descriptor.clone()),
            )
            .unwrap();
            let s = setup(descriptor, 2, Some(exact));
            let result = run(
                route,
                job(&s),
                Raster::new(pixels).with_exact_depth(exact),
                s.writer(),
                PolicySet::new(),
                options(StorageBudget::new(4096, 16)),
            );
            if bad_alpha {
                let error = result.unwrap_err();
                assert_eq!(
                    zencodec::find_cause::<ExactDepthContradiction>(&error)
                        .unwrap()
                        .first_row,
                    1
                );
                assert_eq!(error.error().emitted, 0);
                assert!(
                    !s.events
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .contains(&"push")
                );
                assert!(
                    !s.events
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .contains(&"finish")
                );
            } else {
                assert_eq!(result.unwrap().emitted, 10);
                let mut expected = vec![80];
                expected.extend_from_slice(&bytes.0[..4]);
                expected.extend_from_slice(&bytes.0[8..]);
                expected.push(90);
                assert_eq!(
                    *s.bytes.lock().unwrap_or_else(PoisonError::into_inner),
                    expected
                );
            }
        }
    }
}

#[test]
fn live_writer_mutation_of_only_the_claim_retains_header_count_and_prevents_read() {
    struct MutatingWriter<'a>(&'a Setup);
    impl io::Write for MutatingWriter<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0
                .description
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .exact_depth = None;
            self.0
                .bytes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    for route in ROUTES {
        let s = setup(codec_spec(zenpixels::SampleLayout::RGB16), 2, Some(claim()));
        let error = run(
            route,
            job(&s),
            samples(&s, None),
            MutatingWriter(&s),
            PolicySet::new().require_output_schedule(OutputSchedule::Live),
            options(StorageBudget::new(4096, 16)),
        )
        .unwrap_err();
        assert_eq!(error.error().stage, Stage::Read);
        assert_eq!(error.error().emitted, 1);
        assert_eq!(
            *s.bytes.lock().unwrap_or_else(PoisonError::into_inner),
            [80]
        );
        assert_eq!(
            zencodec::find_cause::<Refusal>(&error),
            Some(&Refusal::SourceChanged)
        );
        let events = s.events.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(!events.contains(&"read"));
        assert!(!events.contains(&"push"));
        assert!(!events.contains(&"finish"));
    }
}

#[test]
fn raster_false_assertion_is_checked_and_absent_evidence_does_not_ban_the_samples() {
    for route in ROUTES {
        for stated in [false, true] {
            let mut pixels =
                zenpixels::PixelBuf::new(1, 2, codec_spec(zenpixels::SampleLayout::GRAY16))
                    .unwrap();
            pixels
                .as_view_mut()
                .row_mut(1)
                .copy_from_slice(&1u16.to_ne_bytes());
            let raster = Raster::new(pixels.as_view());
            let raster = if stated {
                raster.with_exact_depth(claim())
            } else {
                raster
            };
            let exact = if stated { Some(claim()) } else { None };
            let s = setup(codec_spec(zenpixels::SampleLayout::GRAY16), 2, exact);
            let result = run(
                route,
                job(&s),
                raster,
                s.writer(),
                PolicySet::new(),
                options(StorageBudget::new(4096, 16)),
            );
            if stated {
                let error = result.unwrap_err();
                assert_eq!(
                    zencodec::find_cause::<ExactDepthContradiction>(&error)
                        .unwrap()
                        .first_row,
                    1
                );
                assert_eq!(error.error().emitted, 0);
                assert!(
                    !s.events
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .contains(&"push")
                );
                assert!(
                    !s.events
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .contains(&"finish")
                );
            } else {
                assert_eq!(result.unwrap().emitted, 6);
                assert!(
                    s.events
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .contains(&"push")
                );
                assert!(
                    s.events
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .contains(&"finish")
                );
            }
        }
    }
}

// Activate from source events, not from an operation-wide poll number. The
// post-read check is followed by checks for each verification row; trigger on
// the second row of the second strip, after one strip has reached the encoder.
struct DuringVerification {
    events: Events,
    description: Arc<Mutex<Description>>,
    checks: std::sync::atomic::AtomicUsize,
    mutate: bool,
}
impl enough::Stop for DuringVerification {
    fn check(&self) -> Result<(), enough::StopReason> {
        use std::sync::atomic::Ordering;
        let reads = self
            .events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|e| **e == "read")
            .count();
        if reads == 2 && self.checks.fetch_add(1, Ordering::SeqCst) == 2 {
            if self.mutate {
                self.description
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .exact_depth = None;
            } else {
                return Err(enough::StopReason::TimedOut);
            }
        }
        Ok(())
    }
}

#[test]
fn verification_pulse_cancellation_or_claim_change_withholds_the_entire_strip() {
    for route in ROUTES {
        for schedule in [OutputSchedule::Live, OutputSchedule::FinishFirst] {
            for mutate in [false, true] {
                let s = setup(codec_spec(zenpixels::SampleLayout::RGB16), 6, Some(claim()));
                let storage = StorageBudget::new(4096, 16);
                let control = zencodec::how_far::StopOnly::new(DuringVerification {
                    events: s.events.clone(),
                    description: s.description.clone(),
                    checks: std::sync::atomic::AtomicUsize::new(0),
                    mutate,
                });
                let failure = run_with_pulse(
                    route,
                    job(&s),
                    samples(&s, None),
                    s.writer(),
                    PolicySet::new().require_output_schedule(schedule),
                    options(storage.clone()),
                    &control,
                )
                .unwrap_err();
                if mutate {
                    assert_eq!(failure.error().stage, Stage::Read);
                    assert_eq!(
                        zencodec::find_cause::<Refusal>(&failure),
                        Some(&Refusal::SourceChanged)
                    );
                } else {
                    assert_eq!(failure.error().stage, Stage::Encode);
                    let cause = zencodec::find_cause::<zencodec::CodecError>(&failure).unwrap();
                    assert_eq!(
                        cause.category(),
                        zencodec::ErrorCategory::Stopped(enough::StopReason::TimedOut)
                    );
                }
                let events = s.events.lock().unwrap_or_else(PoisonError::into_inner);
                assert_eq!(events.iter().filter(|e| **e == "push").count(), 1);
                assert_eq!(events.iter().filter(|e| **e == "read").count(), 2);
                assert!(!events.contains(&"finish"));
                let emitted = if schedule == OutputSchedule::Live {
                    25
                } else {
                    0
                };
                assert_eq!(failure.error().emitted, emitted);
                assert_eq!(
                    s.bytes.lock().unwrap_or_else(PoisonError::into_inner).len(),
                    emitted as usize
                );
                assert_eq!(failure.error().report.decisions().count(), 1);
                assert_eq!(storage.reserved_bytes(), 0);
            }
        }
    }
}

struct OneShotOnly;
impl Encoder for OneShotOnly {
    type Error = UnsupportedOperation;
    fn reject(op: UnsupportedOperation) -> Self::Error {
        op
    }
    fn encode(self, _: PixelView<'_>) -> Result<EncodeOutput, Self::Error> {
        panic!("row execution must not fall back to one-shot encoding")
    }
}
struct Unplanned;
impl EncodeJob for Unplanned {
    type Error = UnsupportedOperation;
    type Enc = OneShotOnly;
    type RowEnc = zencodec::advanced::Unsupported<UnsupportedOperation>;
    type AnimationFrameEnc = zencodec::advanced::Unsupported<UnsupportedOperation>;
    fn with_pulse(self, _: SharedPulse) -> Self {
        self
    }
    fn with_limits(self, _: ResourceLimits) -> Self {
        self
    }
    fn with_unfiltered_metadata(self, _: Metadata) -> Self {
        self
    }
    fn encoder(self) -> Result<Self::Enc, Self::Error> {
        Ok(OneShotOnly)
    }
    fn row_encoder(
        self,
        _: &EncodeDeclaration,
    ) -> Result<zencodec::advanced::Unsupported<UnsupportedOperation>, Self::Error> {
        Err(UnsupportedOperation::RowLevelEncode)
    }
    fn animation_frame_encoder(
        self,
    ) -> Result<zencodec::advanced::Unsupported<UnsupportedOperation>, Self::Error> {
        panic!("no fallback")
    }
}
struct PlannedButNoDeclaredStart;
impl EncodeJob for PlannedButNoDeclaredStart {
    type Error = UnsupportedOperation;
    type Enc = OneShotOnly;
    type RowEnc = zencodec::advanced::Unsupported<UnsupportedOperation>;
    type AnimationFrameEnc = zencodec::advanced::Unsupported<UnsupportedOperation>;
    fn with_pulse(self, _: SharedPulse) -> Self {
        self
    }
    fn with_limits(self, _: ResourceLimits) -> Self {
        self
    }
    fn with_unfiltered_metadata(self, _: Metadata) -> Self {
        self
    }
    fn plan_encode(&self, _: &EncodeDeclaration) -> Result<EncodePlan, BoxedError> {
        Ok(EncodePlan::rows(OutputTiming::AT_FINISH))
    }
    fn encoder(self) -> Result<Self::Enc, Self::Error> {
        Ok(OneShotOnly)
    }
    fn row_encoder(
        self,
        _: &EncodeDeclaration,
    ) -> Result<zencodec::advanced::Unsupported<UnsupportedOperation>, Self::Error> {
        Err(UnsupportedOperation::EncodePlanning)
    }
    fn animation_frame_encoder(
        self,
    ) -> Result<zencodec::advanced::Unsupported<UnsupportedOperation>, Self::Error> {
        panic!("no fallback")
    }
}

#[test]
fn supported_claims_preserve_inherited_startup_refusals_without_fallback() {
    for exact in [None, Some(claim())] {
        for seam in 0..3 {
            let s = setup(codec_spec(zenpixels::SampleLayout::RGB16), 2, exact);
            let storage = StorageBudget::new(4096, 16);
            let source = samples(&s, None);
            let writer = s.writer();
            let options = options(storage.clone());
            let error = match seam {
                0 => row_encode::encode(
                    Unplanned,
                    source,
                    writer,
                    PolicySet::new(),
                    options,
                    Some(&zencodec::NoPulse),
                ),
                1 => row_encode::encode_job(
                    Unplanned,
                    source,
                    writer,
                    PolicySet::new(),
                    options,
                    Some(&zencodec::NoPulse),
                ),
                2 => row_encode::encode_job(
                    PlannedButNoDeclaredStart,
                    source,
                    writer,
                    PolicySet::new(),
                    options,
                    Some(&zencodec::NoPulse),
                ),
                _ => unreachable!(),
            }
            .unwrap_err();
            let expected = if seam == 0 {
                UnsupportedOperation::RowLevelEncode
            } else {
                UnsupportedOperation::EncodePlanning
            };
            assert_eq!(
                zencodec::find_cause::<UnsupportedOperation>(&error),
                Some(&expected)
            );
            assert!(
                s.events
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_empty()
            );
            assert!(
                s.bytes
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_empty()
            );
            assert_eq!(error.error().emitted, 0);
            assert_eq!(
                error.error().report.decisions().count(),
                usize::from(seam == 2)
            );
            assert_eq!(storage.reserved_bytes(), 0);
        }
    }
}

#[test]
fn full_range_color_and_alpha_depth_reach_native_begin_and_rows_independently() {
    use zenpixels::{ColorOrigin, PixelBuf, SampleClaims, SampleLayout};
    let spec = codec_spec(SampleLayout::GRAYA16);
    let exact = ExactDepth::new(SampleType::U16, SignalRange::Full, 5, 3).unwrap();
    // round(65535/31) and round(65535/7) are independent authored code values.
    let samples = [2114u16, 9362, 4228, 18724];
    let mut pixels = PixelBuf::from_typed(samples.to_vec(), 2, 1, spec.clone()).unwrap();
    let measured = ExactDepth::measure(&pixels.as_view()).unwrap();
    assert_eq!((measured.color_bits(), measured.alpha_bits()), (5, 3));
    let wrong = ExactDepth::new(SampleType::U16, SignalRange::Full, 5, 5).unwrap();
    assert!(!wrong.holds_for(&pixels.as_view()).unwrap());
    let mut claims = SampleClaims::NONE.with_depth(exact);
    claims.all_grayscale = true;
    pixels.assume_claims(claims);
    let origin = ColorOrigin::from_cicp(zencodec::Cicp::DISPLAY_P3);
    let hdr = zenpixels::HdrMetadata::new(Some(zencodec::ContentLightLevel::new(997, 197)), None);
    let pixels = pixels.with_origin(origin).with_hdr(hdr);
    for route in ROUTES {
        let s = setup(spec.clone(), 1, Some(exact));
        let raster = Raster::new(pixels.as_view());
        let declaration = raster.description();
        assert_eq!(declaration.exact_depth, Some(exact));
        let mut job = job(&s);
        job.interpretation = Some((
            declaration.pixel_format,
            declaration.pixel_metadata.unwrap(),
        ));
        run(
            route,
            job,
            raster,
            s.writer(),
            PolicySet::new(),
            options(StorageBudget::new(4096, 16)),
        )
        .unwrap();
        let mut expected = vec![80];
        expected.extend(samples.into_iter().flat_map(u16::to_ne_bytes));
        expected.push(90);
        assert_eq!(*s.bytes.lock().unwrap(), expected);
    }
}

#[test]
fn contradictory_layout_alpha_or_range_refused_at_format_construction() {
    use zenpixels::{AlphaMode, ColorError, ColorSpace, SampleLayout, Transfer};
    let gray = ColorSpace::Gray {
        transfer: Transfer::Srgb,
        range: SignalRange::Full,
        alpha: AlphaMode::None,
        diffuse_white: None,
    };
    for (result, expected) in [
        (
            PixelFormat::new(SampleLayout::RGB8, gray),
            ColorError::ColorLayoutMismatch,
        ),
        (
            PixelFormat::new(SampleLayout::RGBA8, ColorSpace::SRGB),
            ColorError::AlphaLayoutMismatch,
        ),
        (
            PixelFormat::RGBAF32_LINEAR.with_range(SignalRange::Narrow),
            ColorError::NarrowRangeRequiresInteger,
        ),
    ] {
        assert_eq!(*result.unwrap_err().error(), expected);
    }
}
