#![cfg(feature = "std")]
//! Temporal admission controls for the shared job-to-destination adapter.
//! The scripted encoder exposes construction/start/read/write boundaries;
//! native codec qualification lives in the pinned integration harnesses.
use std::{
    io,
    sync::{Arc, Mutex, PoisonError},
};
use zencodec::enough::Stop as _;
use zencodec::{
    At, ImageFormat, Metadata, ResourceLimits, SharedPulse, UnsupportedOperation,
    encode::{
        BoxedError, DynEncoderConfig, EncodeDeclaration, EncodeJob, EncodeOutput, EncodePlan,
        EncodePlanError, Encoder, EncoderConfig, OutputTiming, RowEncoder,
    },
    operation::{BoundPolicy, Decision, OperationPolicy, PolicyResolver, PolicySet, Question},
    storage::StorageBudget,
};
use zencodec_io::row_encode::{self, Description, Options, Source, Stage};
use zenpixels::{ColorSpace, PixelFormat, PixelView, PixelViewMut};

type Events = Arc<Mutex<Vec<&'static str>>>;
fn event(events: &Events, name: &'static str) {
    events
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(name);
}

#[derive(Clone)]
struct Job {
    events: Events,
    pulse: SharedPulse,
    plan: EncodePlan,
    drift: bool,
    fail_start: bool,
    patches: bool,
    row_pointers: Option<Arc<Mutex<Vec<usize>>>>,
}
impl EncodeJob for Job {
    type Error = io::Error;
    type Enc = OneShotEnc;
    type RowEnc = Enc;
    type AnimationFrameEnc = zencodec::advanced::Unsupported<io::Error>;
    fn with_pulse(mut self, pulse: SharedPulse) -> Self {
        self.pulse = pulse;
        self
    }
    fn with_limits(self, _: ResourceLimits) -> Self {
        self
    }
    fn with_unfiltered_metadata(self, _: Metadata) -> Self {
        self
    }
    fn plan_encode(&self, declaration: &EncodeDeclaration) -> Result<EncodePlan, BoxedError> {
        event(&self.events, "plan");
        if declaration.pixel_format.layout().order().is_rgb_family() {
            assert!(matches!(
                declaration.pixel_format.color(),
                ColorSpace::Rgb {
                    primaries: zenpixels::Primaries::DisplayP3,
                    ..
                }
            ));
        }
        Ok(self.plan.clone())
    }
    fn encoder(self) -> Result<OneShotEnc, Self::Error> {
        Ok(OneShotEnc)
    }
    fn row_encoder(self, declaration: &EncodeDeclaration) -> Result<Enc, Self::Error> {
        event(&self.events, "construct");
        self.pulse
            .check()
            .map_err(|reason| io::Error::other(zencodec::CodecError::new(None, reason.into())))?;
        event(&self.events, "start");
        if declaration.pixel_format.layout().order().is_rgb_family() {
            assert!(matches!(
                declaration.pixel_format.color(),
                ColorSpace::Rgb {
                    primaries: zenpixels::Primaries::DisplayP3,
                    ..
                }
            ));
        }
        if self.fail_start {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "native-start-control",
            ));
        }
        let plan = if self.drift {
            EncodePlan::rows(OutputTiming::AT_FINISH)
        } else {
            self.plan
        };
        Ok(Enc {
            events: self.events,
            pulse: self.pulse,
            plan,
            patches: self.patches,
            row_pointers: self.row_pointers,
            pending: vec![80],
        })
    }
    fn animation_frame_encoder(
        self,
    ) -> Result<zencodec::advanced::Unsupported<io::Error>, Self::Error> {
        Err(io::Error::other("no animation"))
    }
}
struct OneShotEnc;
impl Encoder for OneShotEnc {
    type Error = io::Error;
    fn reject(op: UnsupportedOperation) -> Self::Error {
        io::Error::other(op)
    }
    fn encode(self, _: PixelView<'_>) -> Result<EncodeOutput, Self::Error> {
        panic!("no fallback")
    }
}
#[derive(Clone)]
struct Config(Job);
impl EncoderConfig for Config {
    type Error = io::Error;
    type Job = Job;
    fn format() -> ImageFormat {
        ImageFormat::Pnm
    }
    fn supported_pixel_formats() -> &'static [PixelFormat] {
        static SUPPORTED: &[PixelFormat] = &[PixelFormat::RGB8_SRGB];
        SUPPORTED
    }
    fn job(self) -> Job {
        self.0
    }
}

fn run_job(
    erased: bool,
    job: Job,
    rows: Rows,
    writer: Writer,
    resolver: impl OperationPolicy,
    options: Options,
    pulse: &dyn zencodec::Pulse,
) -> Result<row_encode::Completed, At<row_encode::Failure>> {
    if erased {
        row_encode::encode_dyn_job(
            Config(job).dyn_job(),
            rows,
            writer,
            resolver,
            options,
            Some(pulse),
        )
    } else {
        row_encode::encode_job(job, rows, writer, resolver, options, Some(pulse))
    }
}
struct Enc {
    events: Events,
    pulse: SharedPulse,
    plan: EncodePlan,
    patches: bool,
    row_pointers: Option<Arc<Mutex<Vec<usize>>>>,
    pending: Vec<u8>,
}
impl RowEncoder for Enc {
    type Error = io::Error;
    fn reject(op: UnsupportedOperation) -> Self::Error {
        io::Error::other(op)
    }
    fn plan(&self) -> &EncodePlan {
        &self.plan
    }
    fn pending_output(&self) -> &[u8] {
        &self.pending
    }
    fn consume_output(&mut self, n: usize) {
        self.pending.drain(..n);
    }
    fn push_rows(&mut self, pixels: PixelView<'_>) -> Result<(), Self::Error> {
        self.pulse
            .check()
            .map_err(|reason| io::Error::other(zencodec::CodecError::new(None, reason.into())))?;
        event(&self.events, "push");
        if pixels.format().layout().order().is_rgb_family() {
            assert!(matches!(
                pixels.format().color(),
                ColorSpace::Rgb {
                    primaries: zenpixels::Primaries::DisplayP3,
                    ..
                }
            ));
        }
        for row in 0..pixels.height() {
            if let Some(pointers) = &self.row_pointers {
                pointers
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(pixels.row(row).as_ptr() as usize);
            }
            self.pending.extend_from_slice(pixels.row(row));
        }
        Ok(())
    }
    fn finish_output(
        mut self,
    ) -> Result<zencodec::output_patch::OutputFinish<EncodeOutput>, Self::Error> {
        self.pulse
            .check()
            .map_err(|reason| io::Error::other(zencodec::CodecError::new(None, reason.into())))?;
        event(&self.events, "finish");
        self.pending.push(90);
        let patches = if self.patches {
            vec![zencodec::output_patch::Patch {
                offset: 0,
                bytes: vec![81],
            }]
        } else {
            vec![]
        };
        Ok(zencodec::output_patch::OutputFinish::new(
            EncodeOutput::new(self.pending, ImageFormat::Unknown),
            patches,
        ))
    }
}
struct Rows {
    events: Events,
    description: Arc<Mutex<Description>>,
    require_absent_pulse: bool,
}
impl Source for Rows {
    type Error = io::Error;
    fn description(&self) -> Description {
        self.description
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
    fn read_rows(
        &mut self,
        _: u32,
        mut pixels: PixelViewMut<'_>,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), Self::Error> {
        if self.require_absent_pulse {
            assert!(pulse.is_none(), "source keeps the absent per-call control");
        }
        event(&self.events, "read");
        for row in 0..pixels.height() {
            pixels.row_mut(row).fill(7);
        }
        Ok(())
    }
}
struct Writer {
    events: Events,
    bytes: Arc<Mutex<Vec<u8>>>,
}
impl io::Write for Writer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        event(&self.events, "write");
        self.bytes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
struct Resolver<F>(F);
impl<F: FnMut()> PolicyResolver for Resolver<F> {
    type Error = std::convert::Infallible;
    fn resolve(&mut self, question: Question<'_>) -> Result<Decision, At<Self::Error>> {
        (self.0)();
        let Question::EncodeRoute { choices, .. } = question else {
            panic!("unexpected question")
        };
        Ok(Decision::Choose(choices.first().unwrap().id()))
    }
}
struct Setup {
    events: Events,
    bytes: Arc<Mutex<Vec<u8>>>,
    description: Arc<Mutex<Description>>,
}
impl Setup {
    fn new() -> Self {
        Self {
            events: Arc::default(),
            bytes: Arc::default(),
            description: Arc::new(Mutex::new(
                Description::new(2, 2, PixelFormat::RGB8_SRGB)
                    .with_color(ColorSpace::DISPLAY_P3)
                    .unwrap(),
            )),
        }
    }
    fn job(&self) -> Job {
        Job {
            events: self.events.clone(),
            pulse: SharedPulse::default(),
            plan: EncodePlan::rows(OutputTiming::streaming(0)),
            drift: false,
            fail_start: false,
            patches: false,
            row_pointers: None,
        }
    }
    fn rows(&self) -> Rows {
        Rows {
            events: self.events.clone(),
            description: self.description.clone(),
            require_absent_pulse: false,
        }
    }
    fn writer(&self) -> Writer {
        Writer {
            events: self.events.clone(),
            bytes: self.bytes.clone(),
        }
    }
    fn options(&self) -> Options {
        Options::new(StorageBudget::new(4096, 16), 4096)
    }
}

#[test]
fn no_per_call_pulse_keeps_retained_job_cancellation_on_typed_and_erased_routes() {
    for erased in [false, true] {
        for cancelled in [false, true] {
            let s = Setup::new();
            let stopper = almost_enough::Stopper::new();
            let retained = SharedPulse::new(zencodec::how_far::StopOnly::new(
                almost_enough::StopToken::new(stopper.clone()),
            ));
            let job = s.job().with_pulse(retained);
            let policy = BoundPolicy::new(
                PolicySet::new(),
                Resolver(|| {
                    if cancelled {
                        stopper.cancel();
                    }
                }),
            );
            let storage = StorageBudget::new(4096, 16);
            let options = Options::new(storage.clone(), 4096);
            let mut rows = s.rows();
            rows.require_absent_pulse = true;
            let result = if erased {
                row_encode::encode_dyn_job(
                    Config(job).dyn_job(),
                    rows,
                    s.writer(),
                    policy,
                    options,
                    None,
                )
            } else {
                row_encode::encode_job(job, rows, s.writer(), policy, options, None)
            };
            if cancelled {
                let error = result.unwrap_err();
                assert_eq!(error.error().stage, Stage::Start);
                assert_eq!(error.error().emitted, 0);
                assert_eq!(
                    zencodec::find_cause::<zencodec::CodecError>(&error)
                        .expect("retained cancellation keeps its typed cause")
                        .category(),
                    zencodec::ErrorCategory::Stopped(zencodec::enough::StopReason::Cancelled)
                );
                assert_eq!(
                    *s.events.lock().unwrap_or_else(PoisonError::into_inner),
                    ["plan", "construct"]
                );
                assert!(
                    s.bytes
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .is_empty()
                );
            } else {
                assert_eq!(result.unwrap().emitted, 14);
                assert_eq!(
                    *s.bytes.lock().unwrap_or_else(PoisonError::into_inner),
                    [80, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 90]
                );
            }
            assert_eq!(storage.reserved_bytes(), 0);
            assert_eq!(storage.reserved_objects(), 0);
        }
    }
}

#[test]
fn no_per_call_pulse_keeps_strict_workspace_admission_before_planning() {
    use zencodec::operation::{PolicyRequirement, RequirementEvidence, UnmetRequirements};
    for erased in [false, true] {
        let s = Setup::new();
        let policy = PolicySet::new().with_workspace_limit(0);
        let result = if erased {
            row_encode::encode_dyn_job(
                Config(s.job()).dyn_job(),
                s.rows(),
                s.writer(),
                policy,
                s.options(),
                None,
            )
        } else {
            row_encode::encode_job(s.job(), s.rows(), s.writer(), policy, s.options(), None)
        };
        let error = result.unwrap_err();
        assert_eq!(error.error().stage, Stage::Policy);
        assert_eq!(error.error().emitted, 0);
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
        assert_eq!(
            zencodec::find_cause::<UnmetRequirements>(&error)
                .unwrap()
                .iter()
                .collect::<Vec<_>>(),
            [(PolicyRequirement::Workspace, RequirementEvidence::Unknown)]
        );
    }
}

#[test]
fn policy_precedes_construction_and_finish_precedes_destination_waits() {
    for erased in [false, true] {
        let s = Setup::new();
        let storage = StorageBudget::new(4096, 16);
        let completed = run_job(
            erased,
            s.job(),
            s.rows(),
            s.writer(),
            BoundPolicy::new(
                PolicySet::new(),
                Resolver(|| {
                    assert_eq!(storage.reserved_bytes(), 0);
                    assert_eq!(
                        *s.events.lock().unwrap_or_else(PoisonError::into_inner),
                        ["plan"]
                    );
                    event(&s.events, "policy");
                }),
            ),
            Options::new(storage.clone(), 4096),
            &zencodec::NoPulse,
        )
        .unwrap();
        assert_eq!(
            &s.events.lock().unwrap_or_else(PoisonError::into_inner)[..6],
            ["plan", "policy", "construct", "start", "read", "push"]
        );
        let events = s.events.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(
            events.iter().position(|e| *e == "finish").unwrap()
                < events.iter().position(|e| *e == "write").unwrap()
        );
        assert_eq!(
            *s.bytes.lock().unwrap_or_else(PoisonError::into_inner),
            [80, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 90]
        );
        assert_eq!(completed.emitted, 14);
        assert_eq!(storage.reserved_bytes(), 0);
    }
}

#[test]
fn strict_unknown_workspace_refuses_before_planning_or_any_effect() {
    use zencodec::operation::{PolicyRequirement, RequirementEvidence, UnmetRequirements};
    for erased in [false, true] {
        for limit in [0, u64::MAX] {
            let s = Setup::new();
            let storage = StorageBudget::new(4096, 16);
            let options = Options::new(storage.clone(), 4096);
            let requirements = PolicySet::new().with_workspace_limit(limit);
            let error = run_job(
                erased,
                s.job(),
                s.rows(),
                s.writer(),
                BoundPolicy::new(
                    requirements,
                    Resolver(|| panic!("inadmissible route reached callback")),
                ),
                options,
                &zencodec::NoPulse,
            )
            .unwrap_err();
            assert_eq!(error.error().stage, Stage::Policy);
            assert!(
                s.events
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_empty(),
                "no planning/construction/read/publication before admission"
            );
            assert_eq!(storage.reserved_bytes(), 0);
            assert!(
                s.bytes
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_empty()
            );
            let cause =
                zencodec::find_cause::<UnmetRequirements>(&error).expect("typed admission cause");
            assert_eq!(
                cause.iter().collect::<Vec<_>>(),
                [(PolicyRequirement::Workspace, RequirementEvidence::Unknown)]
            );
        }
    }
}

#[test]
fn source_changed_by_policy_refuses_before_native_startup() {
    for erased in [false, true] {
        let s = Setup::new();
        let error = run_job(
            erased,
            s.job(),
            s.rows(),
            s.writer(),
            BoundPolicy::new(
                PolicySet::new(),
                Resolver(|| {
                    s.description
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .width = 3;
                }),
            ),
            s.options(),
            &zencodec::NoPulse,
        )
        .unwrap_err();
        assert_eq!(error.error().stage, Stage::Read);
        assert_eq!(
            zencodec::find_cause::<row_encode::Refusal>(&error),
            Some(&row_encode::Refusal::SourceChanged)
        );
        assert_eq!(
            *s.events.lock().unwrap_or_else(PoisonError::into_inner),
            ["plan"]
        );
    }
}

#[test]
fn unsupported_input_and_storage_refuse_before_construction() {
    for erased in [false, true] {
        for raster in [true, false] {
            let s = Setup::new();
            let mut job = s.job();
            if raster {
                job.plan = EncodePlan::whole_raster();
            }
            let error = run_job(
                erased,
                job,
                s.rows(),
                s.writer(),
                PolicySet::new(),
                Options::new(StorageBudget::new(0, 0), 4096),
                &zencodec::NoPulse,
            )
            .unwrap_err();
            assert_eq!(error.error().stage, Stage::Prepare);
            assert_eq!(
                *s.events.lock().unwrap_or_else(PoisonError::into_inner),
                ["plan"]
            );
            if raster {
                assert_eq!(
                    zencodec::find_cause::<EncodePlanError>(&error),
                    Some(&EncodePlanError::InputProtocol)
                );
            }
        }
    }
}

#[test]
fn startup_drift_or_native_failure_preserves_cause_and_publishes_nothing() {
    for erased in [false, true] {
        for drift in [true, false] {
            let s = Setup::new();
            let mut job = s.job();
            job.drift = drift;
            job.fail_start = !drift;
            let error = run_job(
                erased,
                job,
                s.rows(),
                s.writer(),
                PolicySet::new(),
                s.options(),
                &zencodec::NoPulse,
            )
            .unwrap_err();
            assert_eq!(error.error().stage, Stage::Start);
            assert_eq!(error.error().emitted, 0);
            assert_eq!(
                *s.events.lock().unwrap_or_else(PoisonError::into_inner),
                ["plan", "construct", "start"]
            );
            assert!(
                s.bytes
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_empty()
            );
            if drift {
                assert_eq!(
                    zencodec::find_cause::<EncodePlanError>(&error),
                    Some(&EncodePlanError::Changed)
                );
            } else {
                assert_eq!(
                    zencodec::find_cause::<io::Error>(&error).unwrap().kind(),
                    io::ErrorKind::InvalidData
                );
            }
        }
    }
}

#[test]
fn erased_destination_preserves_negotiated_patches_and_forward_refusal() {
    let s = Setup::new();
    let mut job = s.job();
    job.patches = true;
    job.plan = EncodePlan::rows(OutputTiming::streaming(0).with_patches());
    let error = row_encode::encode_dyn_job(
        Config(job.clone()).dyn_job(),
        s.rows(),
        s.writer(),
        PolicySet::new(),
        s.options(),
        Some(&zencodec::NoPulse),
    )
    .unwrap_err();
    assert_eq!(error.error().stage, Stage::Prepare);
    assert_eq!(
        zencodec::find_cause::<EncodePlanError>(&error),
        Some(&EncodePlanError::DestinationAccess)
    );
    assert_eq!(
        *s.events.lock().unwrap_or_else(PoisonError::into_inner),
        ["plan"]
    );
    assert!(
        s.bytes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    );
    s.events
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
    let mut writer = io::Cursor::new(Vec::new());
    let completed = row_encode::encode_dyn_job_to_destination(
        Config(job).dyn_job(),
        s.rows(),
        zencodec_io::destination::SeekBack::new(&mut writer).unwrap(),
        PolicySet::new(),
        s.options(),
        Some(&zencodec::NoPulse),
    )
    .unwrap();
    assert_eq!(completed.emitted, 14);
    assert_eq!(completed.patched_bytes, 1);
    assert_eq!(
        writer.into_inner(),
        [81, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 90]
    );
}

// The small application-facing path shown in the source guide. Registry jobs
// retain their configured controls; the row driver gets current pixel color.
fn registry_job_to_writer<W: io::Write>(
    codecs: &zencodec::CodecSet,
    pixels: PixelView<'_>,
    writer: W,
    storage: StorageBudget,
    pulse: &dyn zencodec::Pulse,
) -> Result<row_encode::Completed, BoxedError> {
    let job = codecs.encode_job(ImageFormat::Pnm)?;
    Ok(row_encode::encode_dyn_job(
        job,
        row_encode::Raster::new(pixels),
        writer,
        PolicySet::new(),
        Options::new(storage, 4096),
        Some(pulse),
    )?)
}

#[test]
fn registry_job_uses_the_shared_planned_driver_without_a_caller_bridge() {
    let s = Setup::new();
    let codecs = zencodec::CodecSet::new().with_encoder(Config(s.job()));
    let bytes = [7; 12];
    let pixels = PixelView::new(&bytes, 2, 2, 6, PixelFormat::RGB8_DISPLAY_P3).unwrap();
    let mut output = Vec::new();
    let done = registry_job_to_writer(
        &codecs,
        pixels,
        &mut output,
        StorageBudget::new(4096, 16),
        &zencodec::NoPulse,
    )
    .unwrap();
    assert_eq!(done.emitted, 14);
    assert_eq!(output, [80, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 90]);
    assert_eq!(
        *s.events.lock().unwrap_or_else(PoisonError::into_inner),
        ["plan", "construct", "start", "push", "finish"]
    );
}

// Additive draft controls: reuse the existing recording encoders and assertions.
#[path = "planned_row_encode/exact_depth.rs"]
mod exact_depth_tests;

#[path = "planned_row_encode/replay.rs"]
mod replay_tests;

#[test]
fn retained_raster_rows_reach_native_push_without_copying_or_padding_changes() {
    for erased in [false, true] {
        for batch in [1, 2] {
            let setup = Setup::new();
            let bytes = [1, 2, 3, 4, 5, 6, 99, 98, 97, 7, 8, 9, 10, 11, 12];
            let pixels = PixelView::new(&bytes, 2, 2, 9, PixelFormat::RGB8_DISPLAY_P3).unwrap();
            let expected = (0..2)
                .map(|row| pixels.row(row).as_ptr() as usize)
                .collect::<Vec<_>>();
            let pointers = Arc::new(Mutex::new(Vec::new()));
            let mut job = setup.job();
            job.row_pointers = Some(pointers.clone());
            let source = row_encode::Raster::new(pixels);
            let options = setup
                .options()
                .with_batch_rows(std::num::NonZeroU32::new(batch).unwrap());
            if erased {
                row_encode::encode_dyn_job(
                    Config(job).dyn_job(),
                    source,
                    setup.writer(),
                    PolicySet::new(),
                    options,
                    None,
                )
                .unwrap();
            } else {
                row_encode::encode_job(
                    job,
                    source,
                    setup.writer(),
                    PolicySet::new(),
                    options,
                    None,
                )
                .unwrap();
            }
            assert_eq!(
                *pointers.lock().unwrap_or_else(PoisonError::into_inner),
                expected
            );
            assert_eq!(
                *setup.bytes.lock().unwrap_or_else(PoisonError::into_inner),
                [80, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 90]
            );
        }
    }
}

#[test]
fn borrowed_raster_cannot_hide_conflicting_hdr_behind_description() {
    struct Conflict;
    impl Source for Conflict {
        type Error = io::Error;
        fn description(&self) -> Description {
            let mut metadata = zencodec::decode::RowMetadata::default();
            metadata.hdr.content_light_level = Some(zenpixels::ContentLightLevel::new(1000, 250));
            Description::new(2, 2, PixelFormat::RGB8_DISPLAY_P3).with_pixel_metadata(metadata)
        }
        fn borrowed_pixels(&self) -> Option<PixelView<'_>> {
            Some(
                PixelView::from_bytes(&[1; 12], 2, 2, PixelFormat::RGB8_DISPLAY_P3)
                    .unwrap()
                    .with_hdr(zenpixels::HdrMetadata::new(
                        Some(zenpixels::ContentLightLevel::new(900, 250)),
                        None,
                    )),
            )
        }
        fn read_rows(
            &mut self,
            _: u32,
            _: PixelViewMut<'_>,
            _: Option<&dyn zencodec::Pulse>,
        ) -> Result<(), Self::Error> {
            panic!("conflicting borrowed input must fail before reads")
        }
    }
    let s = Setup::new();
    let error = row_encode::encode_job(
        s.job(),
        Conflict,
        s.writer(),
        PolicySet::new(),
        s.options(),
        None,
    )
    .unwrap_err();
    assert_eq!(
        zencodec::find_cause::<row_encode::Refusal>(&error),
        Some(&row_encode::Refusal::SourceChanged)
    );
    assert_eq!(
        *s.events.lock().unwrap_or_else(PoisonError::into_inner),
        ["plan"]
    );
    assert!(
        s.bytes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    );
}
