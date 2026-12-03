//! Checked synchronous container output for forward writers and seekable files.
//!
//! [`PreparedOutput::new`](crate::output::PreparedOutput::new) requires exact packet timing and owns the actual begun
//! muxer and destination without publishing its header. [`PreparedOutput::publish`](crate::output::PreparedOutput::publish)
//! consumes that preparation. [`Output::new`](crate::output::Output::new) combines those steps for callers
//! that do not need a policy decision between them. Unsupported timing is an
//! error, never a fallback to container-chosen timing.
//!
//! ```
//! use zencodec_media::{container::Muxer, output::{Failure, Forward, Output, Stats},
//!     packet::Packet, track::TrackInfo};
//! fn write<M: Muxer, W: std::io::Write>(
//!     muxer: M, writer: W, tracks: &[TrackInfo], packets: impl IntoIterator<Item = Packet>,
//! ) -> Result<Stats, Failure> {
//!     let mut output = Output::new(muxer, Forward(writer), tracks, None)?;
//!     for packet in packets { output.send(packet, None)?; }
//!     output.finish(None)
//! }
//! ```
//!
//! To ask policy before any write, replace `Output::new` with
//! [`PreparedOutput::new`](crate::output::PreparedOutput::new), retain the result while deciding, then call
//! [`PreparedOutput::publish`](crate::output::PreparedOutput::publish). Use [`SeekBack::new`](crate::output::SeekBack::new) instead of [`Forward`](crate::output::Forward) for
//! a file whose current position is the start of this output.
//!
//! These drivers may block on `Write`. Byte availability does not establish safe
//! encoder backpressure: finish or separately qualify upstream raw-buffer retention
//! before sending packets to a slow writer. No whole-operation memory bound is
//! implied. Dropping either state does not implicitly finish or publish.
//! `None` for a borrowed Pulse adds no per-call control and preserves native
//! retained controls, timing validation and destination checks.

use crate::{
    container::{MuxHint, MuxTiming, Muxer},
    packet::Packet,
    session::{ErasedError, ProtocolViolation, SessionError, UnsupportedMedia},
    track::TrackInfo,
};
use alloc::{boxed::Box, vec::Vec};

use std::{
    error::Error,
    fmt,
    io::{self, Write},
};
use zencodec::operation::DestinationFacts;

type Cause = Box<dyn Error + Send + Sync>;

/// Shared destination wrappers; media and raster routes use the same origin rules.
pub use zencodec_io::destination::{Destination, Forward, SeekBack};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
/// Stage at which output stopped.
pub enum Stage {
    /// Validate and begin the retained muxer before publication.
    Prepare,
    /// Validate or process a packet, including draining its output.
    Packet,
    /// Publish the prepared header.
    Drain,
    /// Release a ready fragment or flush the destination before completion.
    Flush,
    /// Finalize, append the tail or flush.
    Finish,
    /// Apply or seek around a final patch.
    Patch,
}

#[derive(Debug)]
#[non_exhaustive]
/// Terminal failure with original cause and confirmed append progress.
/// `emitted` excludes overwrites; a failed patch may have partial effects.
pub struct Failure {
    /// Stage of the failure.
    pub stage: Stage,
    /// Confirmed appended bytes, including any partial failed write.
    pub emitted: u64,
    /// Original I/O, native codec, cancellation or protocol error.
    pub cause: Cause,
}
impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "mux {:?} failed after {} appended bytes",
            self.stage, self.emitted
        )
    }
}
impl Error for Failure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&*self.cause)
    }
}

#[derive(Default, Debug)]
#[non_exhaustive]
/// Successful output progress; byte counts are not memory measurements.
pub struct Stats {
    /// Confirmed appended bytes, including any partial failed write.
    pub emitted: u64,
    /// Number of completed finish patches.
    pub patches: usize,
    /// Total bytes overwritten by finish patches.
    pub patch_bytes: usize,
    /// Largest observed pending byte slice, not an allocation or RSS bound.
    pub max_pending: usize,
}

/// Active output driver. Any `send` failure or unwind makes further sends fail.
/// `finish` consumes the driver; dropping it never retries effects.
pub struct Output<M, D> {
    mux: Option<M>,
    destination: D,
    tracks: Vec<TrackInfo>,
    timing: MuxTiming,
    exact_timing: bool,
    exact_presentation: bool,
    stats: Stats,
}

/// Owns the actual begun muxer and destination without publishing its header.
/// Dropping it abandons only private preparation. Publication consumes the token.
pub struct PreparedOutput<M, D>(Output<M, D>);
impl<M: Muxer, D: Destination> PreparedOutput<M, D> {
    /// Require exact packet timing from the actual muxer, or fail before writing.
    pub fn new(
        mux: M,
        destination: D,
        tracks: &[TrackInfo],
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Self, Failure> {
        let pulse = pulse.unwrap_or(&zencodec::NoPulse);
        Output::prepare_unpublished(
            mux,
            destination,
            tracks,
            pulse,
            true,
            false,
            M::begin_exact_timing,
        )
        .map(Self)
    }

    /// Require complete presentation preservation (edit programs, priming delay,
    /// and seek pre-roll) in addition to exact packet timing, before native
    /// preparation or header publication.
    ///
    /// Tracks with incomplete legacy scalar edit-delay markers (`edits` empty
    /// while `legacy_edit_delay_ticks` is `Some`) refuse with
    /// [`UnsupportedMedia::PresentationTimeline`]. This does not certify a
    /// workspace bound or execute the presentation.
    pub fn preserving_presentation(
        mux: M,
        destination: D,
        tracks: &[TrackInfo],
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Self, Failure> {
        let pulse = pulse.unwrap_or(&zencodec::NoPulse);
        Output::prepare_unpublished(
            mux,
            destination,
            tracks,
            pulse,
            true,
            true,
            M::begin_exact_presentation,
        )
        .map(Self)
    }
    /// Timing/layout of the retained muxer. Streaming bytes do not certify safe
    /// backpressure against an upstream encoder's raw-buffer ownership.
    pub const fn timing(&self) -> MuxTiming {
        self.0.timing
    }
    /// Facts of this exact preparation for policy and diagnostics. No bytes are
    /// written, and the prepared muxer/writer remain owned by this object.
    pub fn facts(&self) -> DestinationFacts {
        self.0.facts()
    }
    pub(crate) fn validate_packet(&self, packet: &Packet) -> Result<(), Cause> {
        self.0.validate_packet(packet)
    }
    /// Publish the retained header; any failure consumes the preparation.
    pub fn publish(self, pulse: Option<&dyn zencodec::Pulse>) -> Result<Output<M, D>, Failure> {
        let pulse = pulse.unwrap_or(&zencodec::NoPulse);
        let mut output = self.0;
        let mut mux = output.mux.take().expect("prepared muxer is retained");
        output
            .drain(&mut mux, pulse)
            .map_err(|cause| output.failure(Stage::Drain, cause))?;
        output.mux = Some(mux);
        Ok(output)
    }
}

fn stopped(pulse: &dyn zencodec::Pulse) -> Result<(), Cause> {
    pulse
        .check()
        .map_err(|reason| Box::new(SessionError::<ErasedError>::Cancelled(reason)) as Cause)
}
fn protocol(kind: ProtocolViolation) -> Cause {
    Box::new(SessionError::<ErasedError>::Protocol(kind))
}

fn write_all(
    writer: &mut impl Write,
    mut bytes: &[u8],
    count: &mut u64,
    pulse: &dyn zencodec::Pulse,
) -> Result<(), Cause> {
    while !bytes.is_empty() {
        stopped(pulse)?;
        match writer.write(bytes) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero).into()),
            Ok(n) if n <= bytes.len() => {
                *count = count
                    .checked_add(n as u64)
                    .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
                bytes = &bytes[n..];
            }
            Ok(_) => return Err(io::Error::from(io::ErrorKind::InvalidData).into()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    stopped(pulse)
}

impl<M: Muxer, D: Destination> Output<M, D> {
    /// Explicitly allow the muxer's ordinary timing behavior, then publish.
    /// This does not guarantee exact packet durations. Prefer [`Output::new`](crate::output::Output::new).
    pub fn with_container_timing(
        mux: M,
        destination: D,
        tracks: &[TrackInfo],
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Self, Failure> {
        Self::prepare(mux, destination, tracks, pulse, false, false, M::begin)
    }

    /// Require exact packet timing from the actual muxer, or fail before writing.
    pub fn new(
        mux: M,
        destination: D,
        tracks: &[TrackInfo],
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Self, Failure> {
        Self::prepare(
            mux,
            destination,
            tracks,
            pulse,
            true,
            false,
            M::begin_exact_timing,
        )
    }

    /// Require complete declared presentation preservation before publishing.
    /// Use [`PreparedOutput::preserving_presentation`] when publication must
    /// remain under a later policy decision.
    pub fn preserving_presentation(
        mux: M,
        destination: D,
        tracks: &[TrackInfo],
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Self, Failure> {
        PreparedOutput::preserving_presentation(mux, destination, tracks, pulse)?.publish(pulse)
    }

    fn prepare(
        mux: M,
        destination: D,
        tracks: &[TrackInfo],
        pulse: Option<&dyn zencodec::Pulse>,
        exact_timing: bool,
        require_presentation: bool,
        begin: impl FnOnce(&mut M, &[TrackInfo], MuxHint) -> Result<MuxTiming, SessionError<M::Error>>,
    ) -> Result<Self, Failure> {
        PreparedOutput(Self::prepare_unpublished(
            mux,
            destination,
            tracks,
            pulse.unwrap_or(&zencodec::NoPulse),
            exact_timing,
            require_presentation,
            begin,
        )?)
        .publish(pulse)
    }

    fn prepare_unpublished(
        mut mux: M,
        destination: D,
        tracks: &[TrackInfo],
        pulse: &dyn zencodec::Pulse,
        exact_timing: bool,
        require_presentation: bool,
        begin: impl FnOnce(&mut M, &[TrackInfo], MuxHint) -> Result<MuxTiming, SessionError<M::Error>>,
    ) -> Result<Self, Failure> {
        let prepare = || -> Result<_, Cause> {
            stopped(pulse)?;
            let hint = if destination.can_patch() {
                MuxHint::default()
            } else {
                MuxHint::forward_only()
            };
            let has_timeline = tracks.iter().any(|t| !t.timing().is_empty());
            let has_incomplete_legacy_edit = tracks.iter().any(|t| {
                let timing = t.timing();
                timing.edits.is_empty() && timing.legacy_edit_delay_ticks.is_some()
            });
            let exact_presentation = require_presentation || has_timeline;
            let timing = if exact_presentation {
                if !exact_timing || has_incomplete_legacy_edit {
                    return Err(Box::new(SessionError::<ErasedError>::Unsupported(
                        UnsupportedMedia::PresentationTimeline,
                    )));
                }
                mux.begin_exact_presentation(tracks, hint)?
            } else {
                begin(&mut mux, tracks, hint)?
            };
            if timing.patches_at_finish() && !destination.can_patch() {
                return Err(Box::new(SessionError::<ErasedError>::Unsupported(
                    UnsupportedMedia::ForwardOnlyLayout,
                )));
            }
            stopped(pulse)?;
            Ok((timing, exact_presentation))
        };
        let (timing, exact_presentation) = prepare().map_err(|cause| Failure {
            stage: Stage::Prepare,
            emitted: 0,
            cause,
        })?;
        Ok(Self {
            mux: Some(mux),
            destination,
            tracks: tracks.to_vec(),
            timing,
            exact_timing,
            exact_presentation,
            stats: Stats::default(),
        })
    }
    /// Facts of the retained container/writer, unchanged by publication.
    /// Progress and partial effects are reported separately through stats/errors.
    pub fn facts(&self) -> DestinationFacts {
        let mut facts = DestinationFacts::new(
            self.destination.can_patch(),
            self.timing.streams(),
            self.timing.patches_at_finish(),
            self.exact_timing,
        );
        facts.exact_presentation = self.exact_presentation;
        facts
    }
    fn validate_packet(&self, packet: &Packet) -> Result<(), Cause> {
        let track = self
            .tracks
            .iter()
            .find(|track| track.index() == packet.track())
            .ok_or_else(|| protocol(ProtocolViolation::NotConfigured))?;
        if packet.config_epoch() != track.config_epoch() {
            return Err(protocol(ProtocolViolation::EpochMismatch));
        }
        for timestamp in [packet.pts(), packet.dts()].into_iter().flatten() {
            if timestamp.base() != track.time_base() {
                return Err(protocol(ProtocolViolation::ClockMismatch));
            }
        }
        Ok(())
    }
    fn failure(&self, stage: Stage, cause: Cause) -> Failure {
        Failure {
            stage,
            emitted: self.stats.emitted,
            cause,
        }
    }
    fn drain(&mut self, mux: &mut M, pulse: &dyn zencodec::Pulse) -> Result<(), Cause> {
        let bytes = mux.pending_output();
        self.stats.max_pending = self.stats.max_pending.max(bytes.len());
        write_all(&mut self.destination, bytes, &mut self.stats.emitted, pulse)?;
        mux.consume_output(bytes.len());
        Ok(())
    }
    /// Confirmed progress so far, including before a terminal failure.
    pub const fn stats(&self) -> &Stats {
        &self.stats
    }
    /// Whether a prior failure or unwind made this driver terminal.
    pub fn is_failed(&self) -> bool {
        self.mux.is_none()
    }
    /// Validate and write one packet. Failure is terminal and preserves its cause.
    pub fn send(
        &mut self,
        packet: Packet,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), Failure> {
        let local_pulse = pulse.unwrap_or(&zencodec::NoPulse);
        let mut mux = self.mux.take().ok_or_else(|| {
            self.failure(
                Stage::Packet,
                Box::new(SessionError::<ErasedError>::Finished),
            )
        })?;
        let work = || -> Result<(), Cause> {
            stopped(local_pulse)?;
            self.validate_packet(&packet)?;
            mux.write_packet(packet, pulse)?;
            self.drain(&mut mux, local_pulse)?;
            Ok(())
        };
        work().map_err(|cause| self.failure(Stage::Packet, cause))?;
        self.mux = Some(mux);
        Ok(())
    }
    /// Flush buffered destination writes without sealing a muxer fragment or
    /// finalizing the container.
    ///
    /// Failure is terminal: the retained muxer is dropped so later calls fail
    /// with [`SessionError::Finished`], while [`Failure::emitted`] and
    /// [`Failure::cause`] preserve confirmed bytes and the original error.
    pub fn flush_destination(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), Failure> {
        let local_pulse = pulse.unwrap_or(&zencodec::NoPulse);
        let mux = self.mux.take().ok_or_else(|| {
            self.failure(
                Stage::Flush,
                Box::new(SessionError::<ErasedError>::Finished),
            )
        })?;
        let mut work = || -> Result<(), Cause> {
            stopped(local_pulse)?;
            self.destination.flush()?;
            stopped(local_pulse)?;
            Ok(())
        };
        work().map_err(|cause| self.failure(Stage::Flush, cause))?;
        self.mux = Some(mux);
        Ok(())
    }
    /// Release any complete buffered fragment from the muxer, drain its bytes
    /// into the destination, and flush the destination so live consumers can
    /// read the fragment before later packets or [`finish`](Self::finish).
    ///
    /// Failure at any step (including [`UnsupportedMedia::ReadyFragmentRelease`],
    /// write/flush I/O error, or cancellation) is terminal: the retained muxer
    /// is dropped while [`Failure::emitted`] and [`Failure::cause`] preserve
    /// exact confirmed bytes and the original error.
    pub fn publish_ready_fragment(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), Failure> {
        let local_pulse = pulse.unwrap_or(&zencodec::NoPulse);
        let mut mux = self.mux.take().ok_or_else(|| {
            self.failure(
                Stage::Flush,
                Box::new(SessionError::<ErasedError>::Finished),
            )
        })?;
        let mut work = || -> Result<(), Cause> {
            stopped(local_pulse)?;
            mux.release_ready_fragment(pulse)?;
            self.drain(&mut mux, local_pulse)?;
            stopped(local_pulse)?;
            self.destination.flush()?;
            stopped(local_pulse)?;
            Ok(())
        };
        work().map_err(|cause| self.failure(Stage::Flush, cause))?;
        self.mux = Some(mux);
        Ok(())
    }
    /// Preflight final patches, append the tail, apply patches and flush.
    /// A patch I/O failure can leave partial overwrites; it is not a transaction.
    pub fn finish(mut self, pulse: Option<&dyn zencodec::Pulse>) -> Result<Stats, Failure> {
        let local_pulse = pulse.unwrap_or(&zencodec::NoPulse);
        let mux = self.mux.take().ok_or_else(|| {
            self.failure(
                Stage::Finish,
                Box::new(SessionError::<ErasedError>::Finished),
            )
        })?;
        stopped(local_pulse).map_err(|cause| self.failure(Stage::Finish, cause))?;
        let finish = mux
            .finish(pulse)
            .map_err(|e| self.failure(Stage::Finish, Box::new(e)))?;
        let total = finish
            .validate(self.stats.emitted)
            .map_err(|e| self.failure(Stage::Finish, Box::new(e)))?;
        if !finish.patches.is_empty()
            && (!self.destination.can_patch() || !self.timing.patches_at_finish())
        {
            return Err(self.failure(
                Stage::Finish,
                Box::new(SessionError::<ErasedError>::Unsupported(
                    UnsupportedMedia::ForwardOnlyLayout,
                )),
            ));
        }
        self.stats.max_pending = self.stats.max_pending.max(finish.tail.len());
        write_all(
            &mut self.destination,
            &finish.tail,
            &mut self.stats.emitted,
            local_pulse,
        )
        .map_err(|cause| self.failure(Stage::Finish, cause))?;
        self.stats.patches = finish.patches.len();
        for patch in finish.patches {
            self.destination
                .position(patch.offset)
                .map_err(|e| self.failure(Stage::Patch, Box::new(e)))?;
            let mut written = 0;
            write_all(
                &mut self.destination,
                &patch.bytes,
                &mut written,
                local_pulse,
            )
            .map_err(|cause| self.failure(Stage::Patch, cause))?;
            self.stats.patch_bytes += patch.bytes.len();
        }
        if self.stats.patches > 0 {
            self.destination
                .position(total)
                .map_err(|e| self.failure(Stage::Patch, Box::new(e)))?;
        }
        // Restoring the final seek position may itself signal cancellation.
        // Do not turn that completed effect into permission to flush.
        stopped(local_pulse).map_err(|cause| self.failure(Stage::Finish, cause))?;
        self.destination
            .flush()
            .map_err(|e| self.failure(Stage::Finish, Box::new(e)))?;
        stopped(local_pulse).map_err(|cause| self.failure(Stage::Finish, cause))?;
        Ok(self.stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::{DynMuxer, MuxFinish, MuxerShim};
    use crate::track::{CodecId, VideoTrackInfo};
    use std::io::BufWriter;
    use std::sync::{Arc, Mutex};
    use zencodec::time::{TimeBase, Timestamp};

    fn video_track() -> TrackInfo {
        TrackInfo::video(
            0,
            CodecId::Av1,
            TimeBase::new(1, 90_000).unwrap(),
            VideoTrackInfo::new(16, 16),
        )
        .build()
        .unwrap()
    }

    fn sample_packet(pts: i64, dts: i64, duration: u64, payload: &[u8]) -> Packet {
        let tb = TimeBase::new(1, 90_000).unwrap();
        Packet::from_vec(payload.to_vec())
            .unwrap()
            .with_track(0)
            .with_pts(Timestamp::new(pts, tb))
            .with_dts(Timestamp::new(dts, tb))
            .with_duration_ticks(duration)
    }

    struct DefaultNoFragmentMux {
        pending: Vec<u8>,
    }
    impl Muxer for DefaultNoFragmentMux {
        type Error = io::Error;
        fn begin(
            &mut self,
            _: &[TrackInfo],
            _: MuxHint,
        ) -> Result<MuxTiming, SessionError<Self::Error>> {
            self.pending.extend_from_slice(b"HDR!");
            Ok(MuxTiming::streaming())
        }
        fn begin_exact_timing(
            &mut self,
            tracks: &[TrackInfo],
            hint: MuxHint,
        ) -> Result<MuxTiming, SessionError<Self::Error>> {
            self.begin(tracks, hint)
        }
        fn write_packet(
            &mut self,
            packet: Packet,
            _: Option<&dyn zencodec::Pulse>,
        ) -> Result<(), SessionError<Self::Error>> {
            self.pending.extend_from_slice(packet.bytes());
            Ok(())
        }
        fn pending_output(&self) -> &[u8] {
            &self.pending
        }
        fn consume_output(&mut self, n: usize) {
            let n = n.min(self.pending.len());
            self.pending.drain(..n);
        }
        fn take_output(&mut self, into: &mut Vec<u8>) {
            into.append(&mut self.pending);
        }
        fn finish(
            mut self,
            _: Option<&dyn zencodec::Pulse>,
        ) -> Result<MuxFinish, SessionError<Self::Error>> {
            self.pending.extend_from_slice(b"END");
            Ok(MuxFinish::new(self.pending, Vec::new()))
        }
    }

    struct BufferedPacket {
        track: u32,
        pts: Option<i64>,
        dts: Option<i64>,
        duration: Option<u64>,
        payload: Vec<u8>,
    }

    struct FragmentedMux {
        buffered: Vec<BufferedPacket>,
        pending: Vec<u8>,
        releases: usize,
    }
    impl FragmentedMux {
        fn new() -> Self {
            Self {
                buffered: Vec::new(),
                pending: Vec::new(),
                releases: 0,
            }
        }
        fn flush_fragment(&mut self) {
            if self.buffered.is_empty() {
                return;
            }
            self.pending.extend_from_slice(b"FRAG[");
            for BufferedPacket {
                track,
                pts,
                dts,
                duration,
                payload,
            } in self.buffered.drain(..)
            {
                self.pending.extend_from_slice(&track.to_le_bytes());
                self.pending
                    .extend_from_slice(&pts.unwrap_or(-1).to_le_bytes());
                self.pending
                    .extend_from_slice(&dts.unwrap_or(-1).to_le_bytes());
                self.pending
                    .extend_from_slice(&duration.unwrap_or(0).to_le_bytes());
                self.pending
                    .extend_from_slice(&(payload.len() as u32).to_le_bytes());
                self.pending.extend_from_slice(&payload);
            }
            self.pending.extend_from_slice(b"]");
        }
    }
    impl Muxer for FragmentedMux {
        type Error = io::Error;
        fn begin(
            &mut self,
            _: &[TrackInfo],
            _: MuxHint,
        ) -> Result<MuxTiming, SessionError<Self::Error>> {
            self.pending.extend_from_slice(b"INIT");
            Ok(MuxTiming::streaming())
        }
        fn begin_exact_timing(
            &mut self,
            tracks: &[TrackInfo],
            hint: MuxHint,
        ) -> Result<MuxTiming, SessionError<Self::Error>> {
            self.begin(tracks, hint)
        }
        fn write_packet(
            &mut self,
            packet: Packet,
            _: Option<&dyn zencodec::Pulse>,
        ) -> Result<(), SessionError<Self::Error>> {
            self.buffered.push(BufferedPacket {
                track: packet.track(),
                pts: packet.pts().map(|t| t.ticks()),
                dts: packet.dts().map(|t| t.ticks()),
                duration: packet.duration_ticks(),
                payload: packet.bytes().to_vec(),
            });
            Ok(())
        }
        fn release_ready_fragment(
            &mut self,
            pulse: Option<&dyn zencodec::Pulse>,
        ) -> Result<(), SessionError<Self::Error>> {
            if let Some(p) = pulse {
                p.check()?;
            }
            self.releases += 1;
            self.flush_fragment();
            Ok(())
        }
        fn pending_output(&self) -> &[u8] {
            &self.pending
        }
        fn consume_output(&mut self, n: usize) {
            let n = n.min(self.pending.len());
            self.pending.drain(..n);
        }
        fn take_output(&mut self, into: &mut Vec<u8>) {
            into.append(&mut self.pending);
        }
        fn finish(
            mut self,
            _: Option<&dyn zencodec::Pulse>,
        ) -> Result<MuxFinish, SessionError<Self::Error>> {
            self.flush_fragment();
            self.pending.extend_from_slice(b"TAIL");
            Ok(MuxFinish::new(self.pending, Vec::new()))
        }
    }

    struct SharedSink {
        bytes: Arc<Mutex<Vec<u8>>>,
        fail_flush: bool,
    }
    impl Write for SharedSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.bytes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            if self.fail_flush {
                Err(io::Error::from(io::ErrorKind::BrokenPipe))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn default_release_ready_fragment_refuses_and_poisons_output() {
        let track = video_track();
        let mut shim = MuxerShim(DefaultNoFragmentMux {
            pending: Vec::new(),
        });
        assert!(matches!(
            shim.release_ready_fragment(None),
            Err(SessionError::Unsupported(
                UnsupportedMedia::ReadyFragmentRelease
            ))
        ));

        let mut sink = Vec::new();
        let mut output = Output::new(
            DefaultNoFragmentMux {
                pending: Vec::new(),
            },
            Forward(&mut sink),
            &[track],
            None,
        )
        .unwrap();
        let err = output.publish_ready_fragment(None).unwrap_err();
        assert_eq!(err.stage, Stage::Flush);
        assert_eq!(err.emitted, 4);
        assert!(output.is_failed());
        let session_err = err
            .cause
            .downcast_ref::<SessionError<io::Error>>()
            .expect("preserves original muxer SessionError");
        assert!(matches!(
            session_err,
            SessionError::Unsupported(UnsupportedMedia::ReadyFragmentRelease)
        ));

        let later = output.send(sample_packet(0, 0, 1, b"x"), None).unwrap_err();
        assert!(matches!(
            later.cause.downcast_ref::<SessionError<ErasedError>>(),
            Some(SessionError::Finished)
        ));
    }

    #[test]
    fn publish_ready_fragment_flushes_buffered_writer_midstream_with_exact_timing() {
        let track = video_track();
        let shared = Arc::new(Mutex::new(Vec::new()));
        let writer = BufWriter::with_capacity(
            4096,
            SharedSink {
                bytes: Arc::clone(&shared),
                fail_flush: false,
            },
        );
        let mut output =
            Output::new(FragmentedMux::new(), Forward(writer), &[track], None).unwrap();

        // Header is still buffered in BufWriter; nothing visible to downstream yet.
        assert!(
            shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );

        output
            .send(sample_packet(3000, 1000, 3000, b"keyframe-0"), None)
            .unwrap();
        assert!(
            shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );

        // Publish fragment 1 mid-stream: sealed, drained, and flushed out of BufWriter.
        output.publish_ready_fragment(None).unwrap();
        let after_frag1 = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert!(after_frag1.starts_with(b"INITFRAG["));
        assert!(after_frag1.ends_with(b"]"));
        assert_eq!(output.stats().emitted, after_frag1.len() as u64);
        // Verify exact pts/dts/duration/payload inside fragment 1.
        let body1 = &after_frag1[b"INITFRAG[".len()..after_frag1.len() - 1];
        assert_eq!(u32::from_le_bytes(body1[0..4].try_into().unwrap()), 0);
        assert_eq!(i64::from_le_bytes(body1[4..12].try_into().unwrap()), 3000);
        assert_eq!(i64::from_le_bytes(body1[12..20].try_into().unwrap()), 1000);
        assert_eq!(u64::from_le_bytes(body1[20..28].try_into().unwrap()), 3000);
        assert_eq!(&body1[32..], b"keyframe-0");

        // Continue with packet 2 and finish cleanly.
        output
            .send(sample_packet(6000, 4000, 3000, b"delta-1"), None)
            .unwrap();
        output.publish_ready_fragment(None).unwrap();
        let after_frag2_len = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        assert!(after_frag2_len > after_frag1.len());

        let stats = output.finish(None).unwrap();
        let final_bytes = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(stats.emitted, final_bytes.len() as u64);
        assert!(final_bytes.ends_with(b"TAIL"));
        let frag2 = &final_bytes[after_frag1.len()..after_frag2_len];
        assert!(frag2.starts_with(b"FRAG[") && frag2.ends_with(b"]"));
        let body2 = &frag2[b"FRAG[".len()..frag2.len() - 1];
        assert_eq!(i64::from_le_bytes(body2[4..12].try_into().unwrap()), 6000);
        assert_eq!(i64::from_le_bytes(body2[12..20].try_into().unwrap()), 4000);
        assert_eq!(u64::from_le_bytes(body2[20..28].try_into().unwrap()), 3000);
        assert_eq!(&body2[32..], b"delta-1");
    }

    #[test]
    fn flush_destination_and_publish_poison_on_flush_failure_and_cancellation() {
        let track = video_track();
        let shared = Arc::new(Mutex::new(Vec::new()));
        let writer = BufWriter::with_capacity(
            4096,
            SharedSink {
                bytes: Arc::clone(&shared),
                fail_flush: false,
            },
        );
        let mut output = Output::new(
            FragmentedMux::new(),
            Forward(writer),
            core::slice::from_ref(&track),
            None,
        )
        .unwrap();
        output.flush_destination(None).unwrap();
        assert_eq!(
            *shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            b"INIT"
        );
        assert!(!output.is_failed());
        output.finish(None).unwrap();

        // Flush failure during publish_ready_fragment preserves exact emitted bytes & io::Error.
        let shared2 = Arc::new(Mutex::new(Vec::new()));
        let mut output2 = Output::new(
            FragmentedMux::new(),
            Forward(SharedSink {
                bytes: Arc::clone(&shared2),
                fail_flush: true,
            }),
            core::slice::from_ref(&track),
            None,
        )
        .unwrap();
        output2
            .send(sample_packet(0, 0, 1000, b"frag"), None)
            .unwrap();
        let err = output2.publish_ready_fragment(None).unwrap_err();
        assert_eq!(err.stage, Stage::Flush);
        let written_len = shared2
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len() as u64;
        assert_eq!(err.emitted, written_len);
        assert!(written_len > 4);
        assert_eq!(
            err.cause.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::BrokenPipe
        );
        assert!(output2.is_failed());

        // Pre-cancelled pulse aborts before release/flush and poisons output.
        struct CancelledPulse;
        impl zencodec::enough::Stop for CancelledPulse {
            fn check(&self) -> Result<(), zencodec::enough::StopReason> {
                Err(zencodec::enough::StopReason::Cancelled)
            }
        }
        impl zencodec::how_far::Report for CancelledPulse {
            fn advance(&self, _: u64) {}
        }
        impl zencodec::Pulse for CancelledPulse {
            fn split(
                &self,
                _: zencodec::how_far::Execution,
                _: &[zencodec::how_far::PhaseSpec<'_>],
            ) -> Result<Vec<zencodec::how_far::Child<'_>>, zencodec::how_far::PlanError>
            {
                Err(zencodec::how_far::PlanError::Unsupported)
            }
        }
        let mut sink3 = Vec::new();
        let mut output3 =
            Output::new(FragmentedMux::new(), Forward(&mut sink3), &[track], None).unwrap();
        let err = output3
            .publish_ready_fragment(Some(&CancelledPulse))
            .unwrap_err();
        assert_eq!(err.stage, Stage::Flush);
        assert_eq!(err.emitted, 4);
        assert!(matches!(
            err.cause.downcast_ref::<SessionError<ErasedError>>(),
            Some(SessionError::Cancelled(
                zencodec::enough::StopReason::Cancelled
            ))
        ));
        assert!(output3.is_failed());
    }
}
