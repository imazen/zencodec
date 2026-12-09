//! Finite video encoding without final-destination waits while the encoder is alive.
//!
//! The operation owns the encoder and actual prepared container/destination.
//! Every frame is resolved through policy before conversion and native input.
//! Encoded payloads use explicit memory or disk staging. Disk writes may block
//! while the encoder owns raw state. Finish drains and drops
//! the encoder before publishing any bytes. This intentionally stages the full
//! compressed sequence; it is not a live streaming/backpressure mechanism.
//! Caller-held pictures, codec/CMS workspace and bookkeeping are outside the
//! payload budget. Unsupported timing/layout fails before the first frame.
//! Optional borrowed Pulse arguments add per-call control. `None` leaves retained
//! native controls, storage admission and required policy checks in force.
//! ```
//! use zencodec::{frame::Frame, operation::PolicySet, storage::StorageBudget};
//! use zencodec_media::{container::Muxer, output::Forward, session::VideoEncoder,
//!     staged::StagedEncode};
//! fn encode<E: VideoEncoder, M: Muxer, W: std::io::Write>(
//!     encoder: E, mux: M, writer: W, frames: impl IntoIterator<Item = Frame>,
//! ) -> Result<(), Box<dyn core::error::Error>> {
//!     let mut job = StagedEncode::new(encoder, mux, Forward(writer),
//!         PolicySet::new(), StorageBudget::new(64 * 1024 * 1024, 4096), None)?;
//!     for frame in frames { job.push(frame, None)?; }
//!     let completed = job.finish(None)?;
//!     let _ = (completed.stats, completed.report);
//!     Ok(())
//! }
//! ```
use crate::staging::Staging;
use crate::{
    container::Muxer,
    output::{Destination, PreparedOutput, Stats},
    packet::Packet,
    session::{CodecConfig, Receive, SendStatus, VideoEncoder},
    track::TrackInfo,
};
use alloc::boxed::Box;
use core::{error::Error as StdError, fmt};

use zencodec::{
    At,
    frame::{Frame, FrameInterpretation},
    operation::{
        FrameConversionOffer, FrameRoute, FrameRouteOffer, FrameRouteState, FrameSummary,
        OperationPolicy, OperationReport, resolve_frame_route,
    },
    storage::StorageBudget,
};

/// Concrete source, native codec, conversion, policy or destination failure.
pub type Cause = Box<dyn StdError + Send + Sync>;

/// Boundary at which the owned operation stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Stage {
    /// Prepare the container from the actual encoder configuration.
    Prepare,
    /// Resolve the held frame and conversion through application policy.
    Policy,
    /// Execute and validate the selected conversion.
    Convert,
    /// Send, receive or stage native encoded packets.
    Encode,
    /// Drain and release the encoder.
    Finish,
    /// Publish the container; partial effects remain in the cause.
    Publish,
    /// An operation already failed or unwound.
    Terminal,
}
/// Failure with bounded policy history and a retained concrete cause.
/// Default formatting omits arbitrary backend and application payloads.
pub struct Failure {
    /// Failed boundary.
    pub stage: Stage,
    /// Confirmed destination appends, excluding spool writes and patch overwrites.
    /// Failed final patches can also leave partial overwrites; inspect the cause.
    pub emitted: u64,
    /// Decisions up to this failure.
    pub report: Box<OperationReport>,
    cause: Cause,
}
impl fmt::Debug for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StagedEncodeFailure")
            .field("stage", &self.stage)
            .field("emitted", &self.emitted)
            .field("report", &self.report)
            .finish_non_exhaustive()
    }
}
impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "staged encode failed during {:?}", self.stage)
    }
}
impl StdError for Failure {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(self.cause.as_ref())
    }
}
/// Typed refusal of the fixed-configuration staging contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Refusal {
    /// Encoder cannot declare its container configuration before input.
    ConfigurationUnavailable,
    /// Configuration does not describe video.
    VideoConfigurationRequired,
    /// Conversion's bounded facts disagree with its full target.
    OfferMismatch,
    /// Conversion returned different interpretation or timing.
    ConversionMismatch,
    /// Encoder promised pending output but did not return a packet.
    ReceivePendingWithoutPacket,
    /// Encoder ended before the caller finished input.
    EarlyEnd,
    /// Encoder changed the configuration or fidelity bound at preparation.
    ConfigurationChanged,
    /// Encoder requested input after end_input.
    InputAfterEnd,
    /// Encoder returned an empty or taken packet.
    EmptyPacket,
    /// Operation previously failed or unwound.
    Terminal,
    /// No input frame completed policy admission. Empty output is unsupported.
    NoAdmittedFrames,
    /// Encoder reported consecutive `Receive::Progress` steps past the bounded
    /// progress allowance without emitting a packet or transitioning state.
    ProgressLimitExceeded,
}
impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "staged encode refusal: {self:?}")
    }
}
impl StdError for Refusal {}
fn invalid(reason: Refusal) -> Cause {
    Box::new(reason)
}
fn check(pulse: &dyn zencodec::Pulse) -> Result<(), Cause> {
    pulse
        .check()
        .map_err(|reason| At::wrap(zencodec::CodecError::new(None, reason.into())).into())
}
fn account_staged_progress(
    steps: &mut u32,
    work_units: core::num::NonZeroU32,
    pulse: &dyn zencodec::Pulse,
) -> Result<(), Cause> {
    pulse.advance(u64::from(work_units.get()));
    check(pulse)?;
    *steps = steps.saturating_add(1);
    if *steps > crate::session::DEFAULT_MAX_CONSECUTIVE_PROGRESS_STEPS {
        return Err(invalid(Refusal::ProgressLimitExceeded));
    }
    Ok(())
}
fn same_config(a: &CodecConfig, b: &CodecConfig) -> bool {
    a.codec == b.codec
        && a.private == b.private
        && a.epoch == b.epoch
        && a.time_base == b.time_base
        && a.video == b.video
        && a.timing == b.timing
}
struct State<E, M, D> {
    encoder: E,
    output: PreparedOutput<M, D>,
    config: CodecConfig,
    fidelity: Option<zencodec::encode::Fidelity>,
    packets: Staging,
    previous: Option<FrameSummary>,
}
/// Completed output and its bounded application decision history.
#[derive(Debug)]
pub struct Completed {
    /// Confirmed destination effects.
    pub stats: Stats,
    /// Decisions made before accepting frames.
    pub report: OperationReport,
}

/// An owned, fixed-configuration video-to-container operation.
///
/// Failure or unwind makes it terminal and drops encoder, staged packets and
/// private destination preparation. Push may write an explicit disk spool, but
/// neither push nor drop writes the final destination. Finish
/// consumes the operation and releases native state before the first destination write.
/// No implicit segmentation, timing rewrite or fallback is performed.
pub struct StagedEncode<E, M, D, R> {
    state: Option<State<E, M, D>>,
    resolver: R,
    report: OperationReport,
}
impl<E: VideoEncoder, M: Muxer, D: Destination, R: OperationPolicy> StagedEncode<E, M, D, R> {
    /// Retain the encoder and prepare exact-timing output from its actual config.
    /// This single-video-track operation requires configuration before input.
    /// Unknown explicit workspace bounds refuse before reading encoder config or
    /// preparing the muxer. Supplied encoder/mux/store construction has already
    /// happened and is outside this admission boundary.
    pub fn new(
        encoder: E,
        mux: M,
        destination: D,
        resolver: R,
        storage: StorageBudget,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Self, At<Failure>> {
        Self::with_staging(
            encoder,
            mux,
            destination,
            resolver,
            Staging::memory(storage),
            pulse,
        )
    }
    /// Retain an explicit compressed store. Disk staging may block while the
    /// encoder is alive; policy sees the selected mechanism before accepting each frame.
    pub fn with_staging(
        encoder: E,
        mux: M,
        destination: D,
        resolver: R,
        staging: Staging,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Self, At<Failure>> {
        let local_pulse = pulse.unwrap_or(&zencodec::NoPulse);
        let mut stage = Stage::Prepare;
        let prepare = || -> Result<_, Cause> {
            check(local_pulse)?;
            stage = Stage::Policy;
            if let Some(required) = resolver.requirements() {
                // No native/mux preparation bound is available. A later frame
                // decision cannot authorize the allocations about to happen.
                required.check_workspace(None)?;
            }
            stage = Stage::Prepare;
            let config = encoder
                .output_config()
                .ok_or_else(|| invalid(Refusal::ConfigurationUnavailable))?
                .clone();
            let video = config
                .video
                .as_ref()
                .ok_or_else(|| invalid(Refusal::VideoConfigurationRequired))?;
            let mut track =
                TrackInfo::video(0, config.codec.clone(), config.time_base, video.clone())
                    .with_config_epoch(config.epoch)
                    .with_timing((*config.timing).clone());
            if let Some(private) = &config.private {
                track = track.with_codec_private(private.clone());
            }
            let output = PreparedOutput::new(mux, destination, &[track.build()?], pulse)?;
            let fidelity = encoder.output_fidelity();
            Ok(State {
                encoder,
                fidelity,
                output,
                config,
                packets: staging,
                previous: None,
            })
        };
        let state = prepare().map_err(|cause| {
            At::wrap(Failure {
                stage,
                emitted: 0,
                report: Box::default(),
                cause,
            })
        })?;
        Ok(Self {
            state: Some(state),
            resolver,
            report: OperationReport::default(),
        })
    }
    /// Bounded decisions, including after a terminal failure.
    pub fn report(&self) -> &OperationReport {
        &self.report
    }
    /// Whether failure or unwind has made this operation unusable.
    pub fn is_failed(&self) -> bool {
        self.state.is_none()
    }
    fn failure(&self, stage: Stage, cause: Cause) -> At<Failure> {
        self.failure_after(stage, cause, 0)
    }
    fn failure_after(&self, stage: Stage, cause: Cause, emitted: u64) -> At<Failure> {
        let emitted = zencodec::find_cause::<crate::output::Failure>(cause.as_ref())
            .map_or(emitted, |failure| failure.emitted);
        At::wrap(Failure {
            stage,
            emitted,
            report: Box::new(self.report.clone()),
            cause,
        })
    }
    /// Send the exact held picture without conversion or timing changes.
    /// Prepared encoder fidelity is disclosed; native workspace remains unqualified.
    pub fn push(
        &mut self,
        input: Frame,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), At<Failure>> {
        let target = input.interpretation().clone();
        let mut offer = FrameConversionOffer::new(FrameSummary::new(&target, input.timing()));
        offer.preserves_samples = true;
        offer.preserves_extended_range = true;
        self.push_converted(input, &target, offer, Ok, pulse)
    }
    /// Retain this input and selected converter through policy, then execute once.
    /// `target` is the complete required interpretation; timing comes from the
    /// offer. Output must match both exactly before reaching the encoder. The
    /// closure owns its prepared conversion/reservations; it must not publish.
    pub fn push_converted(
        &mut self,
        input: Frame,
        target: &FrameInterpretation,
        conversion: FrameConversionOffer,
        execute: impl FnOnce(Frame) -> Result<Frame, Cause>,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), At<Failure>> {
        let local_pulse = pulse.unwrap_or(&zencodec::NoPulse);
        let mut state = self
            .state
            .take()
            .ok_or_else(|| self.failure(Stage::Terminal, invalid(Refusal::Terminal)))?;
        let mut stage = Stage::Policy;
        let run = || -> Result<(), Cause> {
            check(local_pulse)?;
            if state.encoder.output_fidelity() != state.fidelity {
                return Err(invalid(Refusal::ConfigurationChanged));
            }
            if conversion.encoder_input
                != FrameSummary::new(target, conversion.encoder_input.timing)
            {
                return Err(invalid(Refusal::OfferMismatch));
            }
            let mut offer = FrameRouteOffer::new(if state.previous.is_none() {
                FrameRoute::BeginSegment
            } else {
                FrameRoute::Continue
            });
            offer.conversion = Some(conversion);
            offer.fidelity = state.fidelity;
            offer.destination = Some(state.output.facts());
            offer.admitted_encoded_bytes = state.packets.admitted_memory();
            offer.staging = Some(state.packets.facts());
            offer.output_schedule = Some(zencodec::operation::OutputScheduleOffer::new(
                zencodec::operation::OutputSchedule::FinishFirst,
            ));
            let mut progress = FrameRouteState::default();
            progress.previous = state.previous;
            match resolve_frame_route(
                input.interpretation(),
                input.timing(),
                progress,
                &[offer],
                &mut self.resolver,
                pulse,
            ) {
                Ok((_, record)) => self.report.record(record),
                Err(error) => {
                    self.report.record(error.error().record());
                    return Err(error.into());
                }
            }
            stage = Stage::Convert;
            let previous = FrameSummary::new(input.interpretation(), input.timing());
            let converted = execute(input)?;
            check(local_pulse)?;
            if converted.interpretation().as_ref() != target
                || converted.timing() != conversion.encoder_input.timing
            {
                return Err(invalid(Refusal::ConversionMismatch));
            }
            stage = Stage::Encode;
            loop {
                check(local_pulse)?;
                match state.encoder.send(&converted, pulse)? {
                    SendStatus::Accepted => break,
                    SendStatus::ReceivePending => {
                        let mut progress_steps = 0u32;
                        loop {
                            check(local_pulse)?;
                            match state.encoder.receive(pulse)? {
                                Receive::Ready(packet) => {
                                    stage_packet(
                                        &mut state.packets,
                                        packet,
                                        &state.output,
                                        local_pulse,
                                    )?;
                                    check(local_pulse)?;
                                    break;
                                }
                                Receive::Progress { work_units } => {
                                    account_staged_progress(
                                        &mut progress_steps,
                                        work_units,
                                        local_pulse,
                                    )?;
                                }
                                _ => return Err(invalid(Refusal::ReceivePendingWithoutPacket)),
                            }
                        }
                    }
                }
            }
            let mut progress_steps = 0u32;
            loop {
                check(local_pulse)?;
                match state.encoder.receive(pulse)? {
                    Receive::Ready(packet) => {
                        progress_steps = 0;
                        stage_packet(&mut state.packets, packet, &state.output, local_pulse)?;
                        check(local_pulse)?;
                    }
                    Receive::Progress { work_units } => {
                        account_staged_progress(&mut progress_steps, work_units, local_pulse)?;
                    }
                    Receive::NeedInput => break,
                    Receive::EndOfStream => return Err(invalid(Refusal::EarlyEnd)),
                }
            }
            if !state
                .encoder
                .output_config()
                .is_some_and(|config| same_config(config, &state.config))
                || state.encoder.output_fidelity() != state.fidelity
            {
                return Err(invalid(Refusal::ConfigurationChanged));
            }
            state.previous = Some(previous);
            check(local_pulse)
        };
        run().map_err(|cause| self.failure(stage, cause))?;
        self.state = Some(state);
        Ok(())
    }
    /// Drain, release all owned encoder state, then publish the retained output.
    /// Writer failure may leave partial bytes; its concrete output failure and
    /// confirmed append count remain in the error chain. No retry is performed.
    /// An operation with no admitted input frames refuses before draining;
    /// empty-container publication has no supported admission route.
    pub fn finish(mut self, pulse: Option<&dyn zencodec::Pulse>) -> Result<Completed, At<Failure>> {
        let local_pulse = pulse.unwrap_or(&zencodec::NoPulse);
        let mut state = self
            .state
            .take()
            .ok_or_else(|| self.failure(Stage::Terminal, invalid(Refusal::Terminal)))?;
        let mut drain = || -> Result<(), Cause> {
            check(local_pulse)?;
            if state.previous.is_none() {
                return Err(invalid(Refusal::NoAdmittedFrames));
            }
            state.encoder.end_input(pulse)?;
            let mut progress_steps = 0u32;
            loop {
                check(local_pulse)?;
                match state.encoder.receive(pulse)? {
                    Receive::Ready(packet) => {
                        progress_steps = 0;
                        stage_packet(&mut state.packets, packet, &state.output, local_pulse)?;
                        check(local_pulse)?;
                    }
                    Receive::Progress { work_units } => {
                        account_staged_progress(&mut progress_steps, work_units, local_pulse)?;
                    }
                    Receive::EndOfStream => break,
                    Receive::NeedInput => {
                        return Err(invalid(Refusal::InputAfterEnd));
                    }
                }
            }
            if !state
                .encoder
                .output_config()
                .is_some_and(|config| same_config(config, &state.config))
                || state.encoder.output_fidelity() != state.fidelity
            {
                return Err(invalid(Refusal::ConfigurationChanged));
            }
            check(local_pulse)
        };
        drain().map_err(|cause| self.failure(Stage::Finish, cause))?;
        let State {
            encoder,
            output,
            mut packets,
            ..
        } = state;
        drop(encoder);
        let mut emitted = 0;
        let publish = || -> Result<Stats, Cause> {
            packets.begin_replay(local_pulse)?;
            // Admit/read the first packet before any final destination effects.
            let mut packet = packets.next(local_pulse)?;
            let mut output = output.publish(pulse)?;
            emitted = output.stats().emitted;
            while let Some(held) = packet {
                output.send(held, pulse)?;
                emitted = output.stats().emitted;
                packet = packets.next(local_pulse)?;
            }
            Ok(output.finish(pulse)?)
        };
        let stats =
            publish().map_err(|cause| self.failure_after(Stage::Publish, cause, emitted))?;
        Ok(Completed {
            stats,
            report: self.report,
        })
    }
}
fn stage_packet<M: Muxer, D: Destination>(
    packets: &mut Staging,
    packet: Packet,
    output: &PreparedOutput<M, D>,
    pulse: &dyn zencodec::Pulse,
) -> Result<(), Cause> {
    output.validate_packet(&packet)?;
    if packet.is_empty() {
        return Err(invalid(Refusal::EmptyPacket));
    }
    packets.push(packet, pulse)
}
