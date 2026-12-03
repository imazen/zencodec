//! Production resolver behavior, with an instrumented configuration control.
//! This control tests route execution and ownership, not lossy image quality.
use std::{
    convert::Infallible,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use zencodec::{
    At, CodecSet, ImageFormat, Metadata, ResourceLimits, SharedPulse, UnsupportedOperation,
    encode::{EncodeJob, EncodeOutput, Encoder, EncoderConfig, Fidelity},
    operation::{
        Decision, DecisionCode, Decline, EncodeOptions, OperationError, PolicyFailure, PolicySet,
        Question, Selection,
    },
};
use zencodec_testkit::{
    ReferenceEncoderConfig, TestImage,
    reference::{RefEnc, RefEncodeJob, RefError},
};
use zenpixels::{PixelFormat, PixelView};

#[derive(Default)]
struct Counts {
    made: AtomicUsize,
    dropped: AtomicUsize,
    executed: AtomicUsize,
    last_id: AtomicUsize,
    live_at_encode: AtomicUsize,
    fail: AtomicBool,
    stop: AtomicBool,
}
#[derive(Clone)]
struct Control {
    counts: Arc<Counts>,
    target: Option<Fidelity>,
}
impl EncoderConfig for Control {
    type Error = RefError;
    type Job = Job;
    fn format() -> ImageFormat {
        ImageFormat::Pnm
    }
    fn supported_pixel_formats() -> &'static [PixelFormat] {
        static SUPPORTED: &[PixelFormat] = &[PixelFormat::RGB8_SRGB];
        SUPPORTED
    }
    fn with_fidelity(mut self, target: Fidelity) -> Self {
        self.target = Some(if target == Fidelity::codec_quality(80.0) {
            target
        } else {
            Fidelity::Lossless
        });
        self
    }
    fn resolved_target_fidelity(&self) -> Option<Fidelity> {
        self.target
    }
    fn job(self) -> Job {
        let id = self.counts.made.fetch_add(1, Ordering::SeqCst) + 1;
        Job {
            counts: self.counts,
            inner: Some(ReferenceEncoderConfig::new().job()),
            id,
        }
    }
}
struct Job {
    counts: Arc<Counts>,
    inner: Option<RefEncodeJob>,
    id: usize,
}
impl Drop for Job {
    fn drop(&mut self) {
        self.counts.dropped.fetch_add(1, Ordering::SeqCst);
    }
}
impl EncodeJob for Job {
    type Error = RefError;
    type Enc = Enc;
    type RowEnc = zencodec::advanced::Unsupported<RefError>;
    type AnimationFrameEnc = zencodec::advanced::Unsupported<RefError>;
    // Deliberately uncooperative: the outer operation must check cancellation.
    fn with_pulse(self, _: SharedPulse) -> Self {
        self
    }
    fn with_limits(self, _: ResourceLimits) -> Self {
        self
    }
    fn with_unfiltered_metadata(mut self, metadata: Metadata) -> Self {
        self.inner = Some(
            self.inner
                .take()
                .unwrap()
                .with_unfiltered_metadata(metadata),
        );
        self
    }
    fn encoder(mut self) -> Result<Enc, RefError> {
        Ok(Enc {
            counts: self.counts.clone(),
            inner: self.inner.take().unwrap().encoder()?,
            id: self.id,
        })
    }
    fn row_encoder(
        self,
        _: &zencodec::encode::EncodeDeclaration,
    ) -> Result<zencodec::advanced::Unsupported<RefError>, RefError> {
        Err(RefError::Unsupported(UnsupportedOperation::RowLevelEncode))
    }
    fn animation_frame_encoder(
        self,
    ) -> Result<zencodec::advanced::Unsupported<RefError>, RefError> {
        Err(RefError::Unsupported(UnsupportedOperation::AnimationEncode))
    }
}
struct Enc {
    counts: Arc<Counts>,
    inner: RefEnc,
    id: usize,
}
impl Encoder for Enc {
    type Error = RefError;
    fn reject(op: UnsupportedOperation) -> RefError {
        RefError::Unsupported(op)
    }
    fn encode(self, pixels: PixelView<'_>) -> Result<EncodeOutput, RefError> {
        self.counts.executed.fetch_add(1, Ordering::SeqCst);
        self.counts.last_id.store(self.id, Ordering::SeqCst);
        self.counts.live_at_encode.store(
            self.counts.made.load(Ordering::SeqCst) - self.counts.dropped.load(Ordering::SeqCst),
            Ordering::SeqCst,
        );
        if self.counts.fail.load(Ordering::SeqCst) {
            return Err(RefError::Invalid("native execution failure".into()));
        }
        self.inner.encode(pixels)
    }
}
#[derive(Clone)]
struct Stop(Arc<Counts>);
impl enough::Stop for Stop {
    fn check(&self) -> Result<(), enough::StopReason> {
        if self.0.stop.load(Ordering::SeqCst) {
            Err(enough::StopReason::Cancelled)
        } else {
            Ok(())
        }
    }
}
fn setup() -> (Arc<Counts>, CodecSet, TestImage) {
    let counts = Arc::new(Counts::default());
    let set = CodecSet::new()
        .with_encoder(Control {
            counts: counts.clone(),
            target: None,
        })
        .with_pulse(SharedPulse::new(zencodec::how_far::StopOnly::new(Stop(
            counts.clone(),
        ))));
    (counts, set, TestImage::rgb8_gradient(3, 2))
}

#[test]
fn transferable_preparation_keeps_identity_fidelity_and_registration_on_clone() {
    let counts = Arc::new(Counts::default());
    let set = CodecSet::new().with_send_encoder(Control {
        counts: counts.clone(),
        target: None,
    });
    let jobs = request().prepare_send(&set.clone()).unwrap();
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0].offer().preference_index, 1);
    assert_eq!(jobs[1].offer().preference_index, 2);
    assert_eq!(counts.made.load(Ordering::SeqCst), 2);
    assert_eq!(counts.executed.load(Ordering::SeqCst), 0);
    let actual = std::thread::spawn(move || {
        let mut jobs = jobs;
        let selected = jobs.remove(1);
        assert_eq!(selected.offer().fidelity, Some(Fidelity::Lossless));
        drop(jobs);
        selected
            .into_job()
            .into_encoder()
            .unwrap()
            .encode(TestImage::rgb8_gradient(3, 2).as_slice())
            .unwrap()
            .into_vec()
    })
    .join()
    .unwrap();
    assert_eq!(counts.made.load(Ordering::SeqCst), 2, "no reconstruction");
    assert_eq!(counts.last_id.load(Ordering::SeqCst), 2);
    assert_eq!(counts.dropped.load(Ordering::SeqCst), 2);
    assert_eq!(counts.executed.load(Ordering::SeqCst), 1);
    assert_eq!(
        actual,
        ReferenceEncoderConfig::new()
            .encode(TestImage::rgb8_gradient(3, 2).as_slice())
            .unwrap()
            .into_vec()
    );
    // A transferable registration also serves the existing synchronous path.
    request().prepare(&set).unwrap();
}

#[test]
fn transferable_preparation_checks_required_policy_and_cancellation() {
    use zencodec::encode::EncodePolicy;
    let (counts, _, _) = setup();
    let set = CodecSet::new()
        .with_send_encoder(Control {
            counts: counts.clone(),
            target: None,
        })
        .with_pulse(SharedPulse::new(zencodec::how_far::StopOnly::new(Stop(
            counts.clone(),
        ))))
        .with_encode_policy(EncodePolicy::none().with_strict(true));
    let error = EncodeOptions::new(ImageFormat::Pnm)
        .require_fidelity(Fidelity::Lossless)
        .prepare_send(&set)
        .unwrap_err();
    assert_eq!(
        zencodec::find_cause::<UnsupportedOperation>(&error),
        Some(&UnsupportedOperation::EncodePolicy)
    );
    assert_eq!(counts.executed.load(Ordering::SeqCst), 0);
    assert_eq!(
        counts.made.load(Ordering::SeqCst),
        counts.dropped.load(Ordering::SeqCst)
    );
    request()
        .require_policy(EncodePolicy::none())
        .prepare_send(&set)
        .unwrap();
    let made = counts.made.load(Ordering::SeqCst);
    counts.stop.store(true, Ordering::SeqCst);
    assert!(matches!(
        request().prepare_send(&set).unwrap_err().error(),
        OperationError::Stopped(_)
    ));
    assert_eq!(counts.made.load(Ordering::SeqCst), made);
}

// The configuration is transferable; its freshly created job deliberately is not.
#[derive(Clone)]
struct ThreadAffine(Control);
struct ThreadAffineJob {
    inner: Job,
    _local: std::rc::Rc<()>,
}
impl EncoderConfig for ThreadAffine {
    type Error = RefError;
    type Job = ThreadAffineJob;
    fn format() -> ImageFormat {
        ImageFormat::Pnm
    }
    fn supported_pixel_formats() -> &'static [PixelFormat] {
        Control::supported_pixel_formats()
    }
    fn job(self) -> Self::Job {
        ThreadAffineJob {
            inner: self.0.job(),
            _local: std::rc::Rc::new(()),
        }
    }
}
impl EncodeJob for ThreadAffineJob {
    type Error = RefError;
    type Enc = Enc;
    type RowEnc = zencodec::advanced::Unsupported<RefError>;
    type AnimationFrameEnc = zencodec::advanced::Unsupported<RefError>;
    fn with_pulse(self, _: SharedPulse) -> Self {
        self
    }
    fn with_limits(self, _: ResourceLimits) -> Self {
        self
    }
    fn with_unfiltered_metadata(mut self, metadata: Metadata) -> Self {
        self.inner = self.inner.with_unfiltered_metadata(metadata);
        self
    }
    fn encoder(self) -> Result<Enc, RefError> {
        self.inner.encoder()
    }
    fn row_encoder(
        self,
        _: &zencodec::encode::EncodeDeclaration,
    ) -> Result<zencodec::advanced::Unsupported<RefError>, RefError> {
        Err(RefError::Unsupported(UnsupportedOperation::RowLevelEncode))
    }
    fn animation_frame_encoder(
        self,
    ) -> Result<zencodec::advanced::Unsupported<RefError>, RefError> {
        Err(RefError::Unsupported(UnsupportedOperation::AnimationEncode))
    }
}

#[test]
fn thread_affine_jobs_remain_supported_and_first_registration_still_wins() {
    let counts = Arc::new(Counts::default());
    let control = Control {
        counts: counts.clone(),
        target: None,
    };
    let set = CodecSet::new()
        .with_encoder(ThreadAffine(control.clone()))
        .with_send_encoder(control);
    let req = EncodeOptions::new(ImageFormat::Pnm);
    for set in [&set, &set.clone()] {
        let error = req.prepare_send(set).unwrap_err();
        assert!(matches!(
            zencodec::find_cause::<zencodec::CodecSetError>(&error),
            Some(zencodec::CodecSetError::EncoderJobNotSend(ImageFormat::Pnm))
        ));
    }
    assert_eq!(
        counts.made.load(Ordering::SeqCst),
        0,
        "refusal precedes job creation"
    );
    req.encode(&set, TestImage::rgb8_gradient(3, 2).as_slice())
        .unwrap();
    assert_eq!(counts.executed.load(Ordering::SeqCst), 1);
}
fn request() -> EncodeOptions {
    EncodeOptions::new(ImageFormat::Pnm).prefer_fidelities(vec![
        Fidelity::codec_quality(25.0),
        Fidelity::codec_quality(80.0),
        Fidelity::Lossless,
    ])
}
fn selected(report: &zencodec::operation::OperationReport) -> zencodec::operation::EncodeOffer {
    let record = report.decisions().last().unwrap();
    match record.selected.as_ref().unwrap() {
        Selection::Encode(offer) => *offer,
        _ => panic!("unexpected domain"),
    }
}

#[test]
fn prepared_choices_are_filtered_but_the_selected_job_and_original_index_survive() {
    let (counts, set, pixels) = setup();
    let mut calls = 0;
    let output = request()
        .encode_with(
            &set,
            pixels.as_slice(),
            &mut |question: Question<'_>| -> Result<_, At<Infallible>> {
                calls += 1;
                let Question::Encode { facts, choices } = question else {
                    panic!("unexpected question")
                };
                assert_eq!(
                    (facts.width, facts.height, &facts.pixel_format),
                    (3, 2, &PixelFormat::RGB8_SRGB)
                );
                assert_eq!(counts.executed.load(Ordering::SeqCst), 0);
                assert_eq!(counts.made.load(Ordering::SeqCst), 2);
                assert_eq!(counts.dropped.load(Ordering::SeqCst), 0);
                assert_eq!(choices.len(), 2);
                let choice = choices
                    .iter()
                    .find(|c| c.value().fidelity == Some(Fidelity::Lossless))
                    .unwrap();
                assert_eq!(choice.value().preference_index, 2);
                Ok(Decision::choose(choice))
            },
        )
        .unwrap();
    assert_eq!(calls, 1);
    assert_eq!(counts.executed.load(Ordering::SeqCst), 1);
    assert_eq!(counts.last_id.load(Ordering::SeqCst), 2);
    assert_eq!(
        counts.live_at_encode.load(Ordering::SeqCst),
        0,
        "unselected jobs must be released before the chosen encoder runs"
    );
    assert_eq!(selected(output.report()).preference_index, 2);
    assert_eq!(selected(output.report()).fidelity, Some(Fidelity::Lossless));
    assert_eq!(
        output.data(),
        ReferenceEncoderConfig::new()
            .encode(pixels.as_slice())
            .unwrap()
            .data()
    );
}

#[test]
fn builtin_policy_is_configurable_directly() {
    let (_, set, pixels) = setup();
    let first = request().encode(&set, pixels.as_slice()).unwrap();
    assert_eq!(selected(first.report()).preference_index, 1);
    let direct = request()
        .encode_with(
            &set,
            pixels.as_slice(),
            &mut PolicySet::new().prefer_lossless(true),
        )
        .unwrap();
    assert_eq!(selected(direct.report()).preference_index, 2);
    assert!(!direct.report().decisions().next().unwrap().used_preset);
}

#[test]
fn invalid_requests_refuse_before_preparing_any_job_or_calling_policy() {
    let (counts, set, pixels) = setup();
    let mut calls = 0;
    let mut resolver = |_: Question<'_>| -> Result<_, At<Infallible>> {
        calls += 1;
        Ok(Decision::UsePreset)
    };
    for targets in [
        vec![],
        vec![Fidelity::Lossless; 65],
        vec![Fidelity::Lossless, Fidelity::codec_quality(f32::NAN)],
    ] {
        assert!(
            EncodeOptions::new(ImageFormat::Pnm)
                .prefer_fidelities(targets)
                .encode_with(&set, pixels.as_slice(), &mut resolver)
                .is_err()
        );
    }
    assert_eq!(calls, 0);
    assert_eq!(counts.made.load(Ordering::SeqCst), 0);
    // The inclusive bound succeeds; only one prepared job is executed.
    EncodeOptions::new(ImageFormat::Pnm)
        .prefer_fidelities(vec![Fidelity::Lossless; 64])
        .encode(&set, pixels.as_slice())
        .unwrap();
    assert_eq!(counts.executed.load(Ordering::SeqCst), 1);
}

#[test]
fn old_tokens_and_tokens_from_nested_operations_cannot_authorize_another_job() {
    let (counts, set, pixels) = setup();
    let mut token = None;
    request()
        .encode_with(&set, pixels.as_slice(), &mut |q: Question<'_>| -> Result<
            _,
            At<Infallible>,
        > {
            let Question::Encode { choices, .. } = q else {
                panic!()
            };
            token = Some(choices.first().unwrap().id());
            Ok(Decision::UsePreset)
        })
        .unwrap();
    let error = request()
        .encode_with(&set, pixels.as_slice(), &mut |_: Question<'_>| -> Result<
            _,
            At<Infallible>,
        > {
            Ok(Decision::Choose(token.unwrap()))
        })
        .unwrap_err();
    assert_eq!(
        zencodec::find_cause::<PolicyFailure>(&error)
            .unwrap()
            .record()
            .code,
        DecisionCode::InvalidChoice
    );
    assert_eq!(counts.executed.load(Ordering::SeqCst), 1);
    let error = request()
        .encode_with(&set, pixels.as_slice(), &mut |_: Question<'_>| -> Result<
            _,
            At<Infallible>,
        > {
            // The nested operation is independent; only its own selected job runs.
            request()
                .encode_with(&set, pixels.as_slice(), &mut |q: Question<'_>| -> Result<
                    _,
                    At<Infallible>,
                > {
                    let Question::Encode { choices, .. } = q else {
                        panic!()
                    };
                    token = Some(choices.first().unwrap().id());
                    Ok(Decision::UsePreset)
                })
                .unwrap();
            Ok(Decision::Choose(token.unwrap()))
        })
        .unwrap_err();
    assert_eq!(
        zencodec::find_cause::<PolicyFailure>(&error)
            .unwrap()
            .record()
            .code,
        DecisionCode::InvalidChoice
    );
    assert_eq!(counts.executed.load(Ordering::SeqCst), 2);
}

#[derive(Debug)]
struct AppError(&'static str);
impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for AppError {}

#[test]
fn callback_errors_keep_native_trace_without_leaking_payload_in_default_formatting() {
    let (counts, set, pixels) = setup();
    let error = request()
        .encode_with(&set, pixels.as_slice(), &mut |_: Question<'_>| -> Result<
            Decision,
            At<AppError>,
        > {
            Err(At::wrap(AppError("private-policy-payload")).at_named("entitlement lookup"))
        })
        .unwrap_err();
    assert_eq!(
        zencodec::find_cause::<AppError>(&error).unwrap().0,
        "private-policy-payload"
    );
    let original = zencodec::find_cause::<At<AppError>>(&error).unwrap();
    assert!(
        original
            .full_trace()
            .to_string()
            .contains("entitlement lookup")
    );
    assert!(!format!("{error:?} {error}").contains("private-policy-payload"));
    assert_eq!(
        zencodec::find_cause::<PolicyFailure>(&error)
            .unwrap()
            .record()
            .code,
        DecisionCode::CallbackFailed
    );
    assert_eq!(counts.executed.load(Ordering::SeqCst), 0);
    assert_eq!(
        counts.made.load(Ordering::SeqCst),
        counts.dropped.load(Ordering::SeqCst)
    );
}

#[test]
fn predefined_decline_and_native_execution_failure_have_distinct_inspectable_causes() {
    let (counts, set, pixels) = setup();
    let error = request()
        .encode_with(&set, pixels.as_slice(), &mut |_: Question<'_>| -> Result<
            _,
            At<Infallible>,
        > {
            Ok(Decision::decline(Decline::ApplicationRule))
        })
        .unwrap_err();
    assert_eq!(
        zencodec::find_cause::<Decline>(&error),
        Some(&Decline::ApplicationRule)
    );
    assert_eq!(
        zencodec::find_cause::<PolicyFailure>(&error)
            .unwrap()
            .record()
            .code,
        DecisionCode::Declined
    );
    counts.fail.store(true, Ordering::SeqCst);
    let error = request().encode(&set, pixels.as_slice()).unwrap_err();
    assert!(
        matches!(zencodec::find_cause::<RefError>(&error), Some(RefError::Invalid(text)) if text == "native execution failure")
    );
    let Some(OperationError::Execution { report, .. }) =
        zencodec::find_cause::<OperationError>(&error)
    else {
        panic!()
    };
    assert_eq!(selected(report).preference_index, 1);
    assert_eq!(counts.executed.load(Ordering::SeqCst), 1);
}

#[test]
fn cancellation_before_preparation_or_after_callback_prevents_uncooperative_encode() {
    let (counts, set, pixels) = setup();
    counts.stop.store(true, Ordering::SeqCst);
    let error = request().encode(&set, pixels.as_slice()).unwrap_err();
    assert!(matches!(
        zencodec::find_cause::<OperationError>(&error),
        Some(OperationError::Stopped(enough::StopReason::Cancelled))
    ));
    assert_eq!(counts.made.load(Ordering::SeqCst), 0);
    counts.stop.store(false, Ordering::SeqCst);
    let error = request()
        .encode_with(&set, pixels.as_slice(), &mut |_: Question<'_>| -> Result<
            _,
            At<Infallible>,
        > {
            counts.stop.store(true, Ordering::SeqCst);
            Ok(Decision::UsePreset)
        })
        .unwrap_err();
    let failure = zencodec::find_cause::<PolicyFailure>(&error).unwrap();
    assert_eq!(failure.record().code, DecisionCode::Stopped);
    assert_eq!(failure.stop_reason(), Some(enough::StopReason::Cancelled));
    assert_eq!(counts.executed.load(Ordering::SeqCst), 0);
    assert_eq!(
        counts.made.load(Ordering::SeqCst),
        counts.dropped.load(Ordering::SeqCst)
    );
}

#[test]
fn a_caught_callback_panic_drops_prepared_jobs_without_encoding() {
    let (counts, set, pixels) = setup();
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        request().encode_with(&set, pixels.as_slice(), &mut |_: Question<'_>| -> Result<
            Decision,
            At<Infallible>,
        > {
            panic!("callback unwind control")
        })
    }));
    assert!(panic.is_err());
    assert_eq!(counts.executed.load(Ordering::SeqCst), 0);
    assert_eq!(
        counts.made.load(Ordering::SeqCst),
        counts.dropped.load(Ordering::SeqCst)
    );
    request().encode(&set, pixels.as_slice()).unwrap(); // a fresh operation
    assert_eq!(counts.executed.load(Ordering::SeqCst), 1);
}

#[test]
fn adapters_retain_the_same_checked_jobs_without_running_a_resolver_or_encoder() {
    let (counts, set, pixels) = setup();
    let mut prepared = request().prepare(&set).unwrap();
    assert_eq!(prepared.len(), 2);
    assert_eq!(prepared[0].offer().preference_index, 1);
    assert_eq!(prepared[1].offer().preference_index, 2);
    assert_eq!(counts.made.load(Ordering::SeqCst), 2);
    assert_eq!(counts.executed.load(Ordering::SeqCst), 0);
    assert_eq!(counts.dropped.load(Ordering::SeqCst), 0);
    let chosen = prepared.swap_remove(1).into_job();
    drop(prepared);
    assert_eq!(counts.dropped.load(Ordering::SeqCst), 1);
    let output = chosen.encode(pixels.as_slice()).unwrap();
    assert_eq!(counts.last_id.load(Ordering::SeqCst), 2);
    assert_eq!(counts.executed.load(Ordering::SeqCst), 1);
    assert_eq!(counts.dropped.load(Ordering::SeqCst), 2);
    assert_eq!(
        output.data(),
        ReferenceEncoderConfig::new()
            .encode(pixels.as_slice())
            .unwrap()
            .data()
    );

    let abandoned = request().prepare(&set).unwrap();
    drop(abandoned);
    assert_eq!(
        counts.made.load(Ordering::SeqCst),
        counts.dropped.load(Ordering::SeqCst)
    );
    assert_eq!(counts.executed.load(Ordering::SeqCst), 1);
}

#[test]
fn required_metadata_refuses_before_execution_for_normal_and_send_jobs() {
    let counts = Arc::new(Counts::default());
    let set = CodecSet::new().with_send_encoder(Control {
        counts: counts.clone(),
        target: None,
    });
    for metadata in [
        Metadata::none(),
        Metadata::none().with_xmp(&b"required"[..]),
    ] {
        let request = EncodeOptions::new(ImageFormat::Pnm)
            .require_metadata_policy(metadata, zencodec::MetadataPolicy::PreserveExact);
        for error in [
            request.prepare(&set).unwrap_err(),
            request.prepare_send(&set).unwrap_err(),
        ] {
            let OperationError::NoEncodeRoute(rejections) = error.error() else {
                panic!("expected admission refusal: {error:?}");
            };
            assert_eq!(rejections.len(), 1);
            assert_eq!(
                zencodec::find_cause::<UnsupportedOperation>(&rejections[0].cause),
                Some(&UnsupportedOperation::MetadataRetention)
            );
        }
    }
    assert_eq!(counts.executed.load(Ordering::SeqCst), 0);
    assert_eq!(counts.made.load(Ordering::SeqCst), 4);
    assert_eq!(counts.dropped.load(Ordering::SeqCst), 4);
    EncodeOptions::new(ImageFormat::Pnm)
        .encode(&set, TestImage::rgb8_gradient(3, 2).as_slice())
        .unwrap();
    assert_eq!(counts.executed.load(Ordering::SeqCst), 1);
}
