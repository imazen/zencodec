//! `no_std + alloc` sans-I/O still-image streaming pump.
//!
//! [`StillStreamPump`] drives any [`IncrementalDecode`] directly into any
//! [`OutputSink`] (such as [`EncoderSink`](crate::EncoderSink) or a custom
//! row-transforming pipeline) without `std::io`, threads, or an async runtime.
//!
//! Designed for C/C# FFI sessions, WASM hosts, embedded targets, and custom
//! HTTP/async loops:
//!
//! - **Chunked streaming:** call [`StillStreamPump::step`], feed the bytes
//!   named by [`StillStreamPump::requested`] via
//!   [`StillStreamPump::supply_input`], and drain
//!   [`StillStreamPump::pending_output`] on `NeedInput`, `OutputReady`, and
//!   `Done`.
//! - **Zero-copy borrowed memory:** when the entire input is already resident
//!   in memory (for example a pinned C# `ReadOnlySpan<byte>` or `byte[]`), call
//!   [`StillStreamPump::step_slice`] directly — zero input copies and zero
//!   driver-owned input allocations, even under `IoLimits::new(0, 0, 0)`.

use alloc::vec::Vec;
use core::fmt;

use how_far::Pulse;
use zencodec::decode::{
    Event, IncrementalDecode, Input, InputRequest, OutputInfo, SinkError, StepError,
};
use zencodec::encode::{EncodeOutput, InputRetention, OutputTiming};

use crate::admission::InputError;
use crate::drive::{DriveOptions, DriveStats, Progressor};
use crate::encoder_sink::OutputSink;
use crate::stepper::slice_span;
use crate::window::{IoScratch, ProtocolViolation, Window, check_consumed, check_need};

/// Event returned by [`StillStreamPump::step`] or [`StillStreamPump::step_slice`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StillPumpEvent {
    /// The decoder needs more input. Inspect [`StillStreamPump::requested`],
    /// supply bytes via [`StillStreamPump::supply_input`] (or
    /// [`StillStreamPump::set_total_len`]), and step again. Pending encoded
    /// bytes may also be drained before reading more input.
    NeedInput,
    /// Pending encoded output reached the configured
    /// [`DriveOptions::output_flush_bytes`] threshold. Drain via
    /// [`StillStreamPump::pending_output`] / [`StillStreamPump::consume_output`]
    /// (or [`StillStreamPump::take_output`]) before stepping again.
    OutputReady,
    /// The configured [`WorkQuota`](crate::WorkQuota) step budget was reached.
    /// Call `step` again when ready to resume CPU work.
    Yield,
    /// Decoding finished and every row was delivered to the sink. Drain any
    /// remaining pending bytes and call [`StillStreamPump::finish`] to finalize
    /// the encoder.
    Done(OutputInfo),
}

/// Failure of [`StillStreamPump::step`] or [`StillStreamPump::step_slice`].
#[derive(Debug)]
#[non_exhaustive]
pub enum StillPumpError<CE> {
    /// The decoder, sink, or cancellation pulse failed.
    Step(StepError<CE>),
    /// The decoder violated the [`IncrementalDecode`] protocol.
    Protocol(ProtocolViolation),
    /// Input admission or allocation failed.
    Input(InputError),
    /// `step` or `step_slice` was called after [`StillPumpEvent::Done`].
    AlreadyFinished,
}

impl<CE: fmt::Display> fmt::Display for StillPumpError<CE> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Step(e) => write!(f, "{e}"),
            Self::Protocol(e) => write!(f, "protocol: {e}"),
            Self::Input(e) => write!(f, "input: {e}"),
            Self::AlreadyFinished => write!(f, "still stream pump already finished"),
        }
    }
}

impl<CE: core::error::Error + 'static> core::error::Error for StillPumpError<CE> {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Step(e) => Some(e),
            Self::Protocol(e) => Some(e),
            Self::Input(e) => Some(e),
            Self::AlreadyFinished => None,
        }
    }
}

/// Failure of [`StillStreamPump::finish`].
#[derive(Debug)]
#[non_exhaustive]
pub enum StillPumpFinishError<SE> {
    /// [`StillStreamPump::finish`] was called before [`StillPumpEvent::Done`].
    NotFinished,
    /// The sink rejected the decoder's completion metadata.
    Validation(SinkError),
    /// Finalizing the sink/encoder failed.
    Finish(SE),
}

impl<SE: fmt::Display> fmt::Display for StillPumpFinishError<SE> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFinished => write!(f, "still stream pump finished before decoding completed"),
            Self::Validation(e) => write!(f, "completion validation failed: {e}"),
            Self::Finish(e) => write!(f, "output finish failed: {e}"),
        }
    }
}

impl<SE: core::error::Error + 'static> core::error::Error for StillPumpFinishError<SE> {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::NotFinished => None,
            Self::Validation(e) => Some(e.as_ref()),
            Self::Finish(e) => Some(e),
        }
    }
}

/// `no_std + alloc` sans-I/O pump that drives an [`IncrementalDecode`] directly
/// into an [`OutputSink`] with bounded input and output memory.
pub struct StillStreamPump<D, S> {
    decoder: D,
    sink: S,
    opts: DriveOptions,
    window: Window,
    skip_until: Option<u64>,
    slice_start: usize,
    slice_end: usize,
    stats: DriveStats,
    told_total: bool,
    done_info: Option<OutputInfo>,
}

impl<D, S> fmt::Debug for StillStreamPump<D, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StillStreamPump")
            .field("stats", &self.stats)
            .field("window_base", &self.window.base())
            .field("window_len", &self.window.len())
            .field("done", &self.done_info.is_some())
            .finish_non_exhaustive()
    }
}

impl<D, S> StillStreamPump<D, S>
where
    D: IncrementalDecode,
    S: OutputSink,
{
    /// Create a new still-image streaming pump with a fresh input buffer.
    pub fn new(decoder: D, sink: S, opts: DriveOptions) -> Self {
        Self::with_scratch(decoder, sink, opts, IoScratch::new())
    }

    /// Create a new still-image streaming pump reusing an [`IoScratch`] input
    /// window allocation.
    pub fn with_scratch(decoder: D, sink: S, opts: DriveOptions, scratch: IoScratch) -> Self {
        let limit = opts.limits.max_input_bytes();
        Self {
            decoder,
            sink,
            opts,
            window: Window::from_scratch(scratch, limit),
            skip_until: None,
            slice_start: 0,
            slice_end: 0,
            stats: DriveStats::default(),
            told_total: false,
            done_info: None,
        }
    }

    /// What input the decoder requested on its last [`StillPumpEvent::NeedInput`].
    pub fn requested(&self) -> &[InputRequest] {
        self.decoder.requested()
    }

    /// Inform the pump of the exact total input byte length when known ahead of
    /// time (for example from an HTTP `Content-Length` header or file stat).
    ///
    /// Allows `Window` growth to stop at the remaining source size and satisfies
    /// [`InputRequest::Len`] without an extra round trip.
    pub fn set_total_len(&mut self, total: u64) {
        self.window.total = Some(total);
    }

    /// Feed bytes starting at absolute stream `offset` into the driver's input
    /// window. Set `is_eof = true` when `offset + bytes.len()` is the end of
    /// the input stream (including an empty `bytes` slice to signal EOF).
    ///
    /// Supports both sequential pipe chunks (automatically discarding bytes
    /// skipped ahead of by the decoder without buffering them) and random-access
    /// range replies at arbitrary offsets.
    pub fn supply_input(
        &mut self,
        offset: u64,
        bytes: &[u8],
        is_eof: bool,
    ) -> Result<(), InputError> {
        let mut slice = bytes;
        let mut pos = offset;
        let chunk_end = pos.saturating_add(slice.len() as u64);

        if let Some(target) = self.skip_until {
            if chunk_end <= target {
                if is_eof {
                    self.window.total = Some(chunk_end);
                }
                self.window.reset_to(chunk_end);
                self.stats.reads += 1;
                self.stats.bytes_read += bytes.len() as u64;
                return Ok(());
            }
            if pos < target {
                let drop_n = (target - pos) as usize;
                slice = &slice[drop_n..];
                pos = target;
            }
            self.skip_until = None;
        }

        let limit = self.opts.limits.max_input_bytes();
        if self.window.len() == 0 {
            self.window.reset_to(pos);
        } else if pos >= self.window.base() && pos <= self.window.end() {
            let overlap = (self.window.end() - pos) as usize;
            if overlap >= slice.len() {
                slice = &[];
            } else {
                slice = &slice[overlap..];
            }
        } else {
            self.window.reset_to(pos);
        }

        if !slice.is_empty() {
            self.opts.limits.reading()?;
            let spare = self.window.try_spare(slice.len(), limit)?;
            spare.copy_from_slice(slice);
            self.window.commit(slice.len());
        }
        if is_eof {
            self.window.total = Some(chunk_end);
        }
        self.stats.reads += 1;
        self.stats.bytes_read += bytes.len() as u64;
        Ok(())
    }

    /// Advance the decoder over bytes supplied through [`supply_input`](Self::supply_input)
    /// until it needs more input, reaches [`DriveOptions::output_flush_bytes`],
    /// hits [`WorkQuota`](crate::WorkQuota), or finishes.
    pub fn step(
        &mut self,
        pulse: Option<&dyn Pulse>,
    ) -> Result<StillPumpEvent, StillPumpError<D::Error>> {
        if self.done_info.is_some() {
            return Err(StillPumpError::AlreadyFinished);
        }
        let max_steps = self.opts.work_quota.max_steps();
        let flush_bytes = self.opts.output_flush_bytes();
        let mut steps = 0usize;
        let mut progress = Progressor::new(pulse);
        if self.told_total {
            // Progressor tracks total-reported per call; advance rows only once total was told.
            progress = Progressor::new(None);
        }

        loop {
            if steps == max_steps {
                return Ok(StillPumpEvent::Yield);
            }
            if let Some(p) = pulse
                && let Err(reason) = p.check()
            {
                return Err(StillPumpError::Step(StepError::Cancelled(reason)));
            }
            let input = self.window.input();
            let p = self
                .decoder
                .step(input, &mut self.sink, pulse)
                .map_err(StillPumpError::Step)?;
            steps += 1;
            self.stats.steps += 1;
            check_consumed(p.consumed, input.bytes.len()).map_err(StillPumpError::Protocol)?;
            if !self.told_total {
                progress.observe(&self.decoder, &p.event);
                if self.decoder.info().is_some() {
                    self.told_total = true;
                }
            } else if let (Some(pulse), Event::Rows { rows, .. }) = (pulse, &p.event) {
                pulse.advance(*rows as u64);
            }
            if p.event == Event::Need {
                check_need(self.decoder.requested(), &input, p.consumed)
                    .map_err(StillPumpError::Protocol)?;
            }
            self.window.consume(p.consumed);

            match p.event {
                Event::Done(info) => {
                    self.done_info = Some(info.clone());
                    return Ok(StillPumpEvent::Done(info));
                }
                Event::Need => {
                    // Trim already-buffered bytes behind a forward request so
                    // sequential pipes discard skipped regions without buffering.
                    if let Some(first) = self.decoder.requested().first()
                        && let Some(req_off) = first.offset()
                    {
                        if req_off > self.window.base() && req_off < self.window.end() {
                            self.window.consume((req_off - self.window.base()) as usize);
                        } else if req_off >= self.window.end() {
                            let end = self.window.end();
                            self.window.reset_to(end);
                            if req_off > end {
                                self.skip_until = Some(req_off);
                            }
                        }
                    }
                    return Ok(StillPumpEvent::NeedInput);
                }
                Event::Rows { rows, .. } => {
                    self.stats.rows += rows as u64;
                    self.sink
                        .flush_pending_rows()
                        .map_err(|e| StillPumpError::Step(StepError::Sink(e)))?;
                }
                _ => {}
            }

            if let Some(limit) = flush_bytes
                && self.sink.pending_output().len() >= limit
            {
                return Ok(StillPumpEvent::OutputReady);
            }
        }
    }

    /// Advance the decoder zero-copy over an in-memory byte slice.
    ///
    /// Never allocates a driver input window (works even under
    /// `IoLimits::new(0, 0, 0)`). Pass the same `bytes` slice on every call
    /// until [`StillPumpEvent::Done`] is returned. Honors both
    /// [`DriveOptions::output_flush_bytes`] (`StillPumpEvent::OutputReady`) and
    /// [`DriveOptions::work_quota`] (`StillPumpEvent::Yield`).
    pub fn step_slice(
        &mut self,
        bytes: &[u8],
        pulse: Option<&dyn Pulse>,
    ) -> Result<StillPumpEvent, StillPumpError<D::Error>> {
        if self.done_info.is_some() {
            return Err(StillPumpError::AlreadyFinished);
        }
        let total = bytes.len() as u64;
        let window_step = self.opts.read_size.max(1);
        let max_steps = self.opts.work_quota.max_steps();
        let flush_bytes = self.opts.output_flush_bytes();
        let mut steps = 0usize;
        let mut progress = if self.told_total {
            Progressor::new(None)
        } else {
            Progressor::new(pulse)
        };

        loop {
            if steps == max_steps {
                return Ok(StillPumpEvent::Yield);
            }
            if let Some(p) = pulse
                && let Err(reason) = p.check()
            {
                return Err(StillPumpError::Step(StepError::Cancelled(reason)));
            }
            self.slice_end = self.slice_end.min(bytes.len());
            self.slice_start = self.slice_start.min(self.slice_end);
            let input = Input::new(
                self.slice_start as u64,
                &bytes[self.slice_start..self.slice_end],
            )
            .with_total_len(total);
            let p = self
                .decoder
                .step(input, &mut self.sink, pulse)
                .map_err(StillPumpError::Step)?;
            steps += 1;
            self.stats.steps += 1;
            check_consumed(p.consumed, input.bytes.len()).map_err(StillPumpError::Protocol)?;
            self.slice_start += p.consumed;
            if !self.told_total {
                progress.observe(&self.decoder, &p.event);
                if self.decoder.info().is_some() {
                    self.told_total = true;
                }
            } else if let (Some(pulse), Event::Rows { rows, .. }) = (pulse, &p.event) {
                pulse.advance(*rows as u64);
            }
            match p.event {
                Event::Done(info) => {
                    self.done_info = Some(info.clone());
                    return Ok(StillPumpEvent::Done(info));
                }
                Event::Need => {
                    let requests = self.decoder.requested();
                    check_need(requests, &input, p.consumed).map_err(StillPumpError::Protocol)?;
                    let (s, e) = slice_span(
                        self.slice_start,
                        self.slice_end,
                        window_step,
                        bytes.len(),
                        requests,
                    );
                    self.slice_start = s;
                    self.slice_end = e;
                    self.stats.reads += 1;
                    self.stats.bytes_read += (e - s) as u64;
                }
                Event::Rows { rows, .. } => {
                    self.stats.rows += rows as u64;
                    self.sink
                        .flush_pending_rows()
                        .map_err(|e| StillPumpError::Step(StepError::Sink(e)))?;
                }
                _ => {}
            }

            if let Some(limit) = flush_bytes
                && self.sink.pending_output().len() >= limit
            {
                return Ok(StillPumpEvent::OutputReady);
            }
        }
    }

    /// Output timing reported by the sink once the image header has been decoded.
    pub fn output_timing(&self) -> Option<OutputTiming> {
        self.sink.output_timing()
    }

    /// Input-retention policy reported by the sink once the image header has been decoded.
    pub fn input_retention(&self) -> Option<InputRetention> {
        self.sink.input_retention()
    }

    /// Whether the underlying decoder confirmed incremental row emission before EOF.
    /// See [`IncrementalDecode::streams_before_eof`].
    pub fn streams_before_eof(&self) -> Option<bool> {
        self.decoder.streams_before_eof()
    }

    /// Encoded bytes ready to send or flush downstream.
    pub fn pending_output(&self) -> &[u8] {
        self.sink.pending_output()
    }

    /// Mark the first `n` pending encoded bytes as sent.
    pub fn consume_output(&mut self, n: usize) {
        self.sink.consume_output(n);
    }

    /// Append every pending encoded byte to `into` and consume it.
    pub fn take_output(&mut self, into: &mut Vec<u8>) {
        self.sink.take_output(into);
    }

    /// Counters observed so far.
    pub fn stats(&self) -> DriveStats {
        self.stats
    }

    /// Retained driver-owned input allocation capacity in bytes.
    pub fn retained_input_capacity(&self) -> usize {
        self.window.capacity()
    }

    /// Borrow the underlying sink.
    pub fn sink(&self) -> &S {
        &self.sink
    }

    /// Mutably borrow the underlying sink.
    pub fn sink_mut(&mut self) -> &mut S {
        &mut self.sink
    }

    /// Borrow the underlying decoder.
    pub fn decoder(&self) -> &D {
        &self.decoder
    }

    /// Drop the pump early (for example after an error or cancellation) while
    /// reclaiming its [`IoScratch`] input window buffer.
    pub fn into_scratch(self) -> IoScratch {
        self.window.into_scratch()
    }

    /// Validate completion, finalize the sink/encoder, and return the remaining
    /// encoded output bytes, decoded [`OutputInfo`], [`DriveStats`], and
    /// reusable [`IoScratch`].
    #[allow(clippy::type_complexity)]
    pub fn finish(
        self,
    ) -> Result<
        (EncodeOutput, OutputInfo, DriveStats, IoScratch),
        StillPumpFinishError<S::FinishError>,
    > {
        let Some(info) = self.done_info else {
            return Err(StillPumpFinishError::NotFinished);
        };
        self.sink
            .validate_completion(&info)
            .map_err(StillPumpFinishError::Validation)?;
        let output = self
            .sink
            .finish_output()
            .map_err(StillPumpFinishError::Finish)?;
        Ok((output, info, self.stats, self.window.into_scratch()))
    }
}
