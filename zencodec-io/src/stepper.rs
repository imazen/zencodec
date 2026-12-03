//! The byte-stepping dialogue every driver serves.
//!
//! An image decoder ([`IncrementalDecode`]) and a container demuxer speak the
//! same protocol: the driver offers an [`Input`] at some offset, the stage
//! takes a prefix and either produces something or names the bytes it
//! [`requested`](ByteStepper::requested) next. [`ByteStepper`] is that
//! protocol with the stage's output left abstract, so one set of drivers
//! (slice, [`ReadAt`], `std::io::Read`, async) serves both.
//!
//! The drivers here are cursors: each call to `next` services `Need`s until
//! the stage produces one output, and returns it. A loop over a cursor is a
//! complete drive; a pull-style adapter (an animation view over a demuxer)
//! calls `next` once per item it needs.

use alloc::vec::Vec;
use core::convert::Infallible;
use core::fmt;

use zencodec::decode::{ByteRange, Input, InputRequest};
use zencodec::source::ReadAt;

use crate::admission::{self, InputError};
use crate::drive::{DriveOptions, DriveStats};
use crate::window::{
    IoScratch, ProtocolViolation, Window, check_consumed, check_need, read_target,
};

/// A stage that consumes bytes through the sans-I/O dialogue.
pub trait ByteStepper {
    /// What a productive step yields: an image decode event, a demuxed
    /// packet.
    type Output;
    /// The stage's error.
    type Error;

    /// Take a prefix of `input` and report what happened. `None` adds no
    /// per-call control; any control retained by the stage remains active.
    fn step(
        &mut self,
        input: Input<'_>,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Stepped<Self::Output>, Self::Error>;

    /// What the stage needs next, after a [`Step::Need`]. Never empty then.
    fn requested(&self) -> &[InputRequest];
}

/// The result of one [`ByteStepper::step`].
#[derive(Debug)]
pub struct Stepped<O> {
    /// Bytes taken from the front of the input.
    pub consumed: usize,
    /// What the step produced.
    pub step: Step<O>,
}

/// What a step produced.
#[derive(Debug)]
pub enum Step<O> {
    /// Nothing until one of [`requested`](ByteStepper::requested) is met.
    Need,
    /// An output; the stage has more to do.
    Output(O),
    /// The last output: the stage is done.
    Finished(O),
}

/// What a cursor's `next` returns: an output, or the last one.
#[derive(Debug)]
pub enum Yield<O> {
    /// An output; call `next` again for more.
    Output(O),
    /// The last output.
    Finished(O),
}

impl<O> Yield<O> {
    /// The output, either way.
    #[inline]
    pub fn into_inner(self) -> O {
        match self {
            Self::Output(o) | Self::Finished(o) => o,
        }
    }

    /// Whether this was the last output.
    #[inline]
    pub fn is_finished(&self) -> bool {
        matches!(self, Self::Finished(_))
    }
}

/// Failure of a drive over any [`ByteStepper`].
#[derive(Debug)]
#[non_exhaustive]
pub enum DriveFailure<E, SE> {
    /// The stage failed (for an image decoder: the decoder, its sink or the
    /// pulse).
    Step(E),
    /// The source failed.
    Source(SE),
    /// The stage broke the protocol.
    Protocol(ProtocolViolation),
    /// Input admission or allocation failed before a source read.
    Input(InputError),
}

impl<E: fmt::Display, SE: fmt::Display> fmt::Display for DriveFailure<E, SE> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Step(e) => write!(f, "{e}"),
            Self::Source(e) => write!(f, "source: {e}"),
            Self::Protocol(e) => write!(f, "protocol: {e}"),
            Self::Input(e) => write!(f, "input: {e}"),
        }
    }
}

impl<E: core::error::Error + 'static, SE: core::error::Error + 'static> core::error::Error
    for DriveFailure<E, SE>
{
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Step(e) => Some(e),
            Self::Source(e) => Some(e),
            Self::Protocol(e) => Some(e),
            Self::Input(e) => Some(e),
        }
    }
}

impl<E> DriveFailure<E, Infallible> {
    /// Widen a source-free failure to any source error.
    pub fn widen<SE>(self) -> DriveFailure<E, SE> {
        match self {
            Self::Step(e) => DriveFailure::Step(e),
            Self::Protocol(p) => DriveFailure::Protocol(p),
            Self::Input(e) => DriveFailure::Input(e),
            Self::Source(never) => match never {},
        }
    }
}

/// What a cursor's `next` returns for stage `S` over a source failing with
/// `SE`.
type Next<S, SE> =
    Result<Yield<<S as ByteStepper>::Output>, DriveFailure<<S as ByteStepper>::Error, SE>>;

/// The `start..end` a slice drive offers next, for `requests` (post
/// [`check_need`], so `requests` is never empty) over `total` bytes; a
/// sequential request gets at least its minimum and up to `window` more, a
/// range exactly its span.
pub(crate) fn slice_span(
    start: usize,
    end: usize,
    window: usize,
    total: usize,
    requests: &[InputRequest],
) -> (usize, usize) {
    match requests[0] {
        InputRequest::AtLeast { offset, min_len } => {
            let s = offset as usize;
            (s, s.saturating_add(min_len.max(window)).min(total))
        }
        InputRequest::Range(r) => (r.offset as usize, r.end() as usize),
        // Every input carries the total; `check_need` reports a stage that
        // keeps asking.
        _ => (start, end),
    }
}

/// Drives a stage over bytes already in memory, without copying them.
///
/// Every input is a sub-slice carrying the total length. A sequential
/// request gets at least its minimum and up to `window` bytes (a small
/// window exercises boundaries); a range gets exactly its span.
#[derive(Debug)]
pub struct SliceCursor {
    start: usize,
    end: usize,
    window: usize,
    stats: DriveStats,
}

impl SliceCursor {
    /// A cursor offering at most `window` bytes beyond each request's
    /// minimum (at least 1).
    pub fn new(window: usize) -> Self {
        Self {
            start: 0,
            end: 0,
            window: window.max(1),
            stats: DriveStats::default(),
        }
    }

    /// Steps, reads and bytes offered so far.
    pub fn stats(&self) -> DriveStats {
        self.stats
    }

    /// The input to offer the stage next: `bytes[start..end]` clamped to
    /// `bytes` (the clamps also keep a stage's over-consumption or a past
    /// range from slicing out of bounds).
    #[inline]
    pub(crate) fn offer<'b>(&mut self, bytes: &'b [u8]) -> Input<'b> {
        self.end = self.end.min(bytes.len());
        self.start = self.start.min(self.end);
        Input::new(self.start as u64, &bytes[self.start..self.end])
            .with_total_len(bytes.len() as u64)
    }

    /// Record a step and drop `consumed` bytes from the offered front.
    #[inline]
    pub(crate) fn take(&mut self, consumed: usize) {
        self.stats.steps += 1;
        self.start += consumed.min(self.end - self.start);
    }

    /// Point the next offer at the first of `requests` (post
    /// [`check_need`], so `requests` is never empty).
    pub(crate) fn serve(&mut self, bytes: &[u8], requests: &[InputRequest]) {
        let (s, e) = slice_span(self.start, self.end, self.window, bytes.len(), requests);
        self.start = s;
        self.end = e;
        self.stats.reads += 1;
        self.stats.bytes_read += (e - s) as u64;
    }

    /// Step `stage` over `bytes` until it produces an output. Pass the same
    /// `bytes` on every call.
    #[inline]
    pub fn next<S: ByteStepper + ?Sized>(
        &mut self,
        bytes: &[u8],
        stage: &mut S,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Next<S, Infallible> {
        loop {
            let input = self.offer(bytes);
            let p = stage.step(input, pulse).map_err(DriveFailure::Step)?;
            check_consumed(p.consumed, input.bytes.len()).map_err(DriveFailure::Protocol)?;
            self.take(p.consumed);
            if matches!(p.step, Step::Need) {
                check_need(stage.requested(), &input, p.consumed)
                    .map_err(DriveFailure::Protocol)?;
            }
            match p.step {
                Step::Output(o) => return Ok(Yield::Output(o)),
                Step::Finished(o) => return Ok(Yield::Finished(o)),
                Step::Need => self.serve(bytes, stage.requested()),
            }
        }
    }
}

/// Drives a stage over a random-access source.
///
/// Sequential requests read forward into a driver-owned window (a short
/// read marks the end of the source; [`ReadAt::len`] is called only when the
/// stage asks for the length). Range requests are coalesced
/// ([`DriveOptions::max_gap`]) and fetched with one
/// [`read_many_at`](ReadAt::read_many_at) per round, so a concurrent source
/// overlaps their round trips; later ranges of the same round are served
/// from the fetched buffers. A source already in memory
/// ([`ReadAt::as_slice`]) is driven without copying.
#[derive(Debug)]
pub struct ReadAtCursor {
    opts: DriveOptions,
    stats: DriveStats,
    window: Window,
    started: bool,
    /// Buffers fetched by the last range round, by absolute offset.
    fetched: Vec<(u64, Vec<u8>)>,
    coalesced: Vec<ByteRange>,
    /// Which input to offer next: the window, or a fetched buffer from `at`.
    from_fetched: Option<(usize, usize)>,
    /// Set once the source turned out to be in memory.
    slice: Option<SliceCursor>,
    /// Exact first post-seek request bound by [`bind_reposition`](Self::bind_reposition),
    /// fulfilled before the next stage step.
    pending_request: Option<InputRequest>,
}

impl ReadAtCursor {
    /// A cursor with the given read sizes.
    pub fn new(opts: DriveOptions) -> Self {
        Self::with_scratch(opts, IoScratch::new())
    }

    /// A cursor reusing an existing [`IoScratch`] input window buffer.
    pub fn with_scratch(opts: DriveOptions, scratch: IoScratch) -> Self {
        let limit = opts.limits.max_input_bytes();
        Self {
            opts,
            stats: DriveStats::default(),
            window: Window::from_scratch(scratch, limit),
            started: false,
            fetched: Vec::new(),
            coalesced: Vec::new(),
            from_fetched: None,
            slice: None,
            pending_request: None,
        }
    }

    /// Reclaim the cursor's input window allocation for reuse on another drive.
    pub fn into_scratch(self) -> IoScratch {
        self.window.into_scratch()
    }

    /// Steps, reads and bytes read so far.
    pub fn stats(&self) -> DriveStats {
        match &self.slice {
            Some(s) => s.stats(),
            None => self.stats,
        }
    }

    /// Retained driver-owned payload capacity; borrowed source bytes are excluded.
    pub fn retained_input_capacity(&self) -> usize {
        self.window
            .capacity()
            .saturating_add(admission::capacity(&self.fetched))
    }

    /// The input to offer the stage next: the fetched buffer in play, or
    /// the window. The first call detects an in-memory source and starts
    /// the length hint.
    pub(crate) fn offer<'a, Src: ReadAt + ?Sized>(&'a mut self, source: &'a Src) -> Input<'a> {
        if !self.started {
            self.started = true;
            if source.as_slice().is_some() {
                self.slice = Some(SliceCursor::new(self.opts.read_size));
            } else {
                self.window.total = source.len_hint();
            }
        }
        if let Some(cursor) = &mut self.slice {
            let bytes = source.as_slice().expect("the source stays in memory");
            return cursor.offer(bytes);
        }
        match self.from_fetched {
            Some((i, at)) => {
                let (off, buf) = &self.fetched[i];
                Input::new(off + at as u64, &buf[at..]).with_total_len_opt(self.window.total)
            }
            None => self.window.input(),
        }
    }

    /// Record a step and drop `consumed` bytes from the offered front.
    #[inline]
    pub(crate) fn take(&mut self, consumed: usize) {
        if let Some(cursor) = &mut self.slice {
            return cursor.take(consumed);
        }
        self.stats.steps += 1;
        match &mut self.from_fetched {
            // Clamped like the window and slice paths: a decoder that
            // claims more than it was offered must not move the offset past
            // the fetched buffer.
            Some((i, at)) => {
                let len = self.fetched.get(*i).map_or(0, |(_, b)| b.len());
                *at = at.saturating_add(consumed).min(len);
            }
            None => self.window.consume(consumed),
        }
    }

    /// Validate that `access` can satisfy a reposition requiring `required` access
    /// and starting at `first_request`, preserving usable unread buffered bytes on
    /// forward/in-window repositions, retaining `first_request` to be fulfilled before
    /// the next stage step, and refusing before mutating state if the underlying
    /// source cannot satisfy the target or any missing tail.
    pub fn bind_reposition(
        &mut self,
        access: &zencodec::source::SourceAccess,
        required: zencodec::source::AccessPattern,
        first_request: InputRequest,
    ) -> Result<(), InputError> {
        if !access.satisfies(required) {
            return Err(InputError::Limit {
                needed: 1,
                limit: 0,
            });
        }
        let known_total = self.window.total.or(access.known_len);
        let (target_offset, needed_end) = match first_request {
            InputRequest::Len => {
                if known_total.is_none()
                    && !access.satisfies(zencodec::source::AccessPattern::RandomAccess)
                {
                    return Err(InputError::Limit {
                        needed: 1,
                        limit: 0,
                    });
                }
                if self.window.total.is_none() {
                    self.window.total = access.known_len;
                }
                self.pending_request = Some(InputRequest::Len);
                return Ok(());
            }
            InputRequest::AtLeast { offset, min_len } => {
                let req_len = min_len.max(1) as u64;
                let end = offset.checked_add(req_len).ok_or(InputError::Limit {
                    needed: u64::MAX,
                    limit: usize::MAX,
                })?;
                if let Some(total) = known_total
                    && offset > total
                {
                    return Err(InputError::Limit {
                        needed: offset,
                        limit: usize::try_from(total).unwrap_or(usize::MAX),
                    });
                }
                (offset, end)
            }
            InputRequest::Range(r) => {
                let end = r.offset.checked_add(r.length).ok_or(InputError::Limit {
                    needed: u64::MAX,
                    limit: usize::MAX,
                })?;
                if let Some(total) = known_total
                    && end > total
                {
                    return Err(InputError::Limit {
                        needed: end,
                        limit: usize::try_from(total).unwrap_or(usize::MAX),
                    });
                }
                (r.offset, end)
            }
            _ => {
                return Err(InputError::Limit {
                    needed: 1,
                    limit: 0,
                });
            }
        };

        if let Some(cursor) = &mut self.slice {
            let cur_start = cursor.start as u64;
            if target_offset < cur_start {
                let back = cur_start - target_offset;
                if !access.satisfies(zencodec::source::AccessPattern::BoundedBacktrack {
                    window_bytes: back,
                }) {
                    return Err(InputError::Limit {
                        needed: back,
                        limit: 0,
                    });
                }
            }
            let off_usize = usize::try_from(target_offset).map_err(|_| InputError::Limit {
                needed: target_offset,
                limit: usize::MAX,
            })?;
            if off_usize >= cursor.start && off_usize <= cursor.end {
                cursor.start = off_usize;
            } else {
                cursor.start = off_usize;
                cursor.end = off_usize;
            }
            self.pending_request = Some(first_request);
            return Ok(());
        }

        let mut high_water = self.window.end();
        for (off, buf) in &self.fetched {
            high_water = high_water.max(off.saturating_add(buf.len() as u64));
        }

        // Longest contiguous buffered prefix that `window.position(target_offset, ..)`
        // will actually retain (matching `window.position`'s precedence: `window` first,
        // otherwise the first matching `fetched` buffer).
        let retained_end =
            if target_offset >= self.window.base() && target_offset < self.window.end() {
                self.window.end()
            } else if let Some((off, buf)) = self.fetched.iter().find(|(off, buf)| {
                target_offset >= *off && target_offset < off.saturating_add(buf.len() as u64)
            }) {
                off.saturating_add(buf.len() as u64)
            } else {
                target_offset
            };

        // If fulfilling `first_request` must read bytes starting behind `high_water`,
        // verify the source can backtrack that far BEFORE mutating cursor buffers.
        if retained_end < needed_end && retained_end < high_water {
            let back = high_water - retained_end;
            if !access
                .satisfies(zencodec::source::AccessPattern::BoundedBacktrack { window_bytes: back })
            {
                return Err(InputError::Limit {
                    needed: back,
                    limit: 0,
                });
            }
        }

        if retained_end > target_offset {
            self.window.position(target_offset, &mut self.fetched);
            self.from_fetched = None;
            self.fetched.clear();
        } else {
            self.from_fetched = None;
            self.fetched.clear();
            self.window.reset_to(target_offset);
        }
        if self.window.total.is_none() {
            self.window.total = access.known_len;
        }
        self.pending_request = Some(first_request);
        Ok(())
    }

    /// Step `stage` over `source` until it produces an output. Pass the same
    /// source on every call.
    #[inline]
    pub fn next<S, Src>(
        &mut self,
        source: &mut Src,
        stage: &mut S,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Next<S, Src::Error>
    where
        S: ByteStepper + ?Sized,
        Src: ReadAt + ?Sized,
    {
        if !self.started && source.as_slice().is_some() {
            self.started = true;
            self.slice = Some(SliceCursor::new(self.opts.read_size));
        }
        if let Some(cursor) = &mut self.slice {
            let bytes = source.as_slice().expect("the source stays in memory");
            if let Some(req) = self.pending_request {
                let total = bytes.len() as u64;
                let past = match req {
                    InputRequest::AtLeast { offset, .. } => offset > total,
                    InputRequest::Range(r) => r.end() > total,
                    _ => false,
                };
                if past {
                    return Err(DriveFailure::Protocol(ProtocolViolation::NeedPastEnd {
                        request: req,
                        total,
                    }));
                }
                cursor.serve(bytes, &[req]);
                self.pending_request = None;
            }
            return cursor
                .next(bytes, stage, pulse)
                .map_err(DriveFailure::widen);
        }
        if !self.started {
            self.started = true;
            if self.window.total.is_none() {
                self.window.total = source.len_hint();
            }
        }
        if let Some(req) = self.pending_request {
            self.serve(&[req], source)?;
            self.pending_request = None;
        }
        loop {
            let input = self.offer(source);
            let p = stage.step(input, pulse).map_err(DriveFailure::Step)?;
            check_consumed(p.consumed, input.bytes.len()).map_err(DriveFailure::Protocol)?;
            if matches!(p.step, Step::Need) {
                check_need(stage.requested(), &input, p.consumed)
                    .map_err(DriveFailure::Protocol)?;
            }
            self.take(p.consumed);
            match p.step {
                Step::Output(o) => return Ok(Yield::Output(o)),
                Step::Finished(o) => return Ok(Yield::Finished(o)),
                Step::Need => self.serve(stage.requested(), source)?,
            }
        }
    }

    /// Make the input for the first of `requests` available.
    pub(crate) fn serve<E, Src: ReadAt + ?Sized>(
        &mut self,
        requests: &[InputRequest],
        source: &mut Src,
    ) -> Result<(), DriveFailure<E, Src::Error>> {
        let window = &mut self.window;
        let limits = self.opts.limits;
        let request = admission::select(requests, limits).map_err(DriveFailure::Input)?;
        match request {
            InputRequest::AtLeast { offset, min_len } => {
                self.from_fetched = None;
                window.position(offset, &mut self.fetched);
                // Held bytes already satisfy the request; do not turn a cache
                // hit into another read merely to refill the prefetch target.
                if window.len() >= min_len.max(1) {
                    return Ok(());
                }
                // Read until the window holds a whole number of requests at
                // least `read_size` long, or the source ends (a short read
                // marks the end).
                limits.reading().map_err(DriveFailure::Input)?;
                let target = read_target(min_len, self.opts.read_size)
                    .min(limits.max_input_bytes())
                    .min(usize::try_from(u64::MAX - offset).unwrap_or(usize::MAX));
                admission::make_room(window, &mut self.fetched, target, limits);
                while window.len() < target && window.total != Some(window.end()) {
                    let end = window.end();
                    let n_want = (target - window.len())
                        .min(usize::try_from(u64::MAX - end).unwrap_or(usize::MAX));
                    let spare = window
                        .try_spare(
                            n_want,
                            limits.max_input_bytes() - admission::capacity(&self.fetched),
                        )
                        .map_err(DriveFailure::Input)?;
                    let n = source.read_at(end, spare).map_err(DriveFailure::Source)?;
                    window.commit(n);
                    self.stats.reads += 1;
                    self.stats.bytes_read += n as u64;
                    if n < n_want {
                        window.total = Some(end + n as u64);
                    }
                }
            }
            InputRequest::Range(first) => {
                if first.offset >= window.base() && first.end() <= window.end() {
                    self.from_fetched = None;
                    window.consume((first.offset - window.base()) as usize);
                    return Ok(());
                }
                let holds = |(off, buf): &(u64, Vec<u8>)| {
                    first.offset >= *off && first.end() <= off + buf.len() as u64
                };
                // Serve from the last round's buffers if one holds it.
                if let Some(i) = self.fetched.iter().position(holds) {
                    self.from_fetched = Some((i, (first.offset - self.fetched[i].0) as usize));
                    return Ok(());
                }
                self.from_fetched = None;
                if window.position(first.offset, &mut self.fetched) {
                    // A prefix was prefetched. Read only its missing tail:
                    // refetching the prefix would break a forward-only source.
                    let missing = (first.end() - window.end()) as usize;
                    let offset = window.end();
                    limits.reading().map_err(DriveFailure::Input)?;
                    admission::make_room(window, &mut self.fetched, first.length as usize, limits);
                    let spare = window
                        .try_spare(
                            missing,
                            limits.max_input_bytes() - admission::capacity(&self.fetched),
                        )
                        .map_err(DriveFailure::Input)?;
                    source
                        .read_exact_at(offset, spare)
                        .map_err(DriveFailure::Source)?;
                    window.commit(missing);
                    self.stats.reads += 1;
                    self.stats.bytes_read += missing as u64;
                    return Ok(());
                }
                // New round: every range request, coalesced, one batch.
                admission::plan(
                    first,
                    requests,
                    self.opts.max_gap,
                    limits,
                    &mut self.coalesced,
                )
                .map_err(DriveFailure::Input)?;
                window.release();
                let mut pending = core::mem::take(&mut self.fetched);
                admission::allocate_ranges(&self.coalesced, limits, &mut pending)
                    .map_err(DriveFailure::Input)?;
                {
                    let mut reqs = Vec::new();
                    admission::reserve(&mut reqs, pending.len()).map_err(DriveFailure::Input)?;
                    reqs.extend(pending.iter_mut().map(|(off, buf)| (*off, &mut buf[..])));
                    for batch in reqs.chunks_mut(limits.max_in_flight()) {
                        source.read_many_at(batch).map_err(DriveFailure::Source)?;
                        self.stats.reads += 1;
                    }
                }
                // Publish only complete reads; an error leaves no partial cache.
                self.fetched = pending;
                self.stats.bytes_read += self.coalesced.iter().map(|r| r.length).sum::<u64>();
                let i = self
                    .fetched
                    .iter()
                    .position(holds)
                    .expect("coalesced ranges cover every request");
                self.from_fetched = Some((i, (first.offset - self.fetched[i].0) as usize));
            }
            InputRequest::Len => {
                self.from_fetched = None;
                if window.total.is_none() {
                    limits.reading().map_err(DriveFailure::Input)?;
                    window.total = Some(source.len().map_err(DriveFailure::Source)?);
                }
            }
            _ => return Err(DriveFailure::Protocol(ProtocolViolation::EmptyRequest)),
        }
        Ok(())
    }
}

#[cfg(feature = "std")]
pub use read::{PumpFailure, ReadCursor};

#[cfg(feature = "std")]
mod read {
    use super::*;

    /// Failure of a drive over a sequential `std::io::Read` stream.
    #[derive(Debug)]
    #[non_exhaustive]
    pub enum PumpFailure<E> {
        /// The stage failed.
        Step(E),
        /// Reading the stream failed.
        Io(std::io::Error),
        /// The stage asked for bytes behind the stream position, or for the
        /// total length before the stream ended. A stream cannot serve
        /// either; wrap it in [`BufferedReadAt`](crate::BufferedReadAt) and
        /// use a [`ReadAtCursor`].
        NeedsRandomAccess(InputRequest),
        /// The stage needs more contiguous bytes than `max_window` allows.
        WindowLimit {
            /// Bytes the stage asked for in one input.
            needed: usize,
            /// The configured limit.
            limit: usize,
        },
        /// The stage broke the protocol.
        Protocol(ProtocolViolation),
        /// Fallible input allocation or address admission failed.
        Input(InputError),
    }

    impl<E: fmt::Display> fmt::Display for PumpFailure<E> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Step(e) => write!(f, "{e}"),
                Self::Io(e) => write!(f, "reading the stream: {e}"),
                Self::NeedsRandomAccess(r) => write!(
                    f,
                    "decoder needs random access ({r:?}); a sequential stream cannot serve it"
                ),
                Self::WindowLimit { needed, limit } => write!(
                    f,
                    "decoder needs {needed} contiguous bytes, over the {limit}-byte window limit"
                ),
                Self::Protocol(e) => write!(f, "protocol: {e}"),
                Self::Input(e) => write!(f, "input: {e}"),
            }
        }
    }

    impl<E: core::error::Error + 'static> core::error::Error for PumpFailure<E> {
        fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
            match self {
                Self::Step(e) => Some(e),
                Self::Io(e) => Some(e),
                Self::Protocol(e) => Some(e),
                Self::Input(e) => Some(e),
                _ => None,
            }
        }
    }

    /// Drives a stage over a sequential stream.
    ///
    /// The cursor owns one window over the stream. It reads `read_size`
    /// bytes at a time (more when a request needs a larger contiguous span,
    /// up to `max_window`), offers the window, and drops what the stage
    /// took. Bytes the stage skips ahead over are read and discarded; a
    /// request behind the stream position is
    /// [`PumpFailure::NeedsRandomAccess`].
    #[derive(Debug)]
    pub struct ReadCursor {
        read_size: usize,
        max_window: usize,
        window: Window,
    }

    impl ReadCursor {
        /// A cursor reading `read_size` bytes at a time (at least 512) and
        /// holding at most `max_window` contiguous bytes for one request.
        pub fn new(read_size: usize, max_window: usize) -> Self {
            Self::with_scratch(read_size, max_window, IoScratch::new())
        }

        /// A cursor reusing an existing [`IoScratch`] input window buffer.
        pub fn with_scratch(read_size: usize, max_window: usize, scratch: IoScratch) -> Self {
            Self {
                read_size: read_size.max(512),
                max_window,
                window: Window::from_scratch(scratch, max_window),
            }
        }

        /// Reclaim the cursor's input window allocation for reuse on another drive.
        pub fn into_scratch(self) -> IoScratch {
            self.window.into_scratch()
        }

        /// Retained input allocation capacity, excluding the reader's own buffers.
        pub fn retained_input_capacity(&self) -> usize {
            self.window.capacity()
        }

        /// The input to offer the stage next: the whole window.
        #[inline]
        pub(crate) fn offer(&self) -> Input<'_> {
            self.window.input()
        }

        /// Drop `consumed` bytes from the offered front.
        #[inline]
        pub(crate) fn take(&mut self, consumed: usize) {
            self.window.consume(consumed);
        }

        /// Read from `reader` until the first of `requests` the stream can
        /// serve is met (post [`check_need`], so `requests` is never empty).
        pub(crate) fn serve<R, E>(
            &mut self,
            reader: &mut R,
            requests: &[InputRequest],
        ) -> Result<(), PumpFailure<E>>
        where
            R: std::io::Read + ?Sized,
        {
            let window = &mut self.window;
            // Prefer a request the stream can serve: at or ahead of the
            // window.
            let request = requests
                .iter()
                .copied()
                .find(|r| r.offset().is_some_and(|o| o >= window.base()))
                .unwrap_or(requests[0]);
            let (offset, min_len) = match request {
                InputRequest::AtLeast { offset, min_len } => (offset, min_len),
                InputRequest::Range(r) => (
                    r.offset,
                    usize::try_from(r.length).map_err(|_| {
                        PumpFailure::Input(InputError::Limit {
                            needed: r.length,
                            limit: self.max_window,
                        })
                    })?,
                ),
                _ => return Err(PumpFailure::NeedsRandomAccess(request)),
            };
            if offset < window.base() {
                return Err(PumpFailure::NeedsRandomAccess(request));
            }
            if min_len.max(1) > self.max_window {
                return Err(PumpFailure::WindowLimit {
                    needed: min_len.max(1),
                    limit: self.max_window,
                });
            }
            // Skip forward to `offset`, reading and discarding.
            while offset > window.end() && window.total.is_none() {
                let end = window.end();
                window.reset_to(end);
                let want = usize::try_from(offset - end)
                    .unwrap_or(usize::MAX)
                    .min(self.read_size)
                    .min(self.max_window);
                let spare = window
                    .try_spare(want, self.max_window)
                    .map_err(PumpFailure::Input)?;
                let n = reader.read(spare).map_err(PumpFailure::Io)?;
                window.commit(n);
                if n == 0 {
                    window.total = Some(end);
                }
            }
            if offset <= window.end() {
                window.consume((offset - window.base()) as usize);
            }
            // Read until `min_len` bytes from `offset` are held, or the
            // end.
            let target = read_target(min_len, self.read_size)
                .min(self.max_window)
                .min(usize::try_from(u64::MAX - offset).unwrap_or(usize::MAX));
            while window.len() < min_len.max(1) && window.total.is_none() {
                let end = window.end();
                let want = target - window.len().min(target);
                let spare = window
                    .try_spare(want, self.max_window)
                    .map_err(PumpFailure::Input)?;
                let n = reader.read(spare).map_err(PumpFailure::Io)?;
                window.commit(n);
                if n == 0 {
                    window.total = Some(end);
                }
            }
            Ok(())
        }

        /// Step `stage` over `reader` until it produces an output. Pass the
        /// same reader on every call.
        #[inline]
        pub fn next<S, R>(
            &mut self,
            reader: &mut R,
            stage: &mut S,
            pulse: Option<&dyn zencodec::Pulse>,
        ) -> Result<Yield<S::Output>, PumpFailure<S::Error>>
        where
            S: ByteStepper + ?Sized,
            R: std::io::Read + ?Sized,
        {
            loop {
                let input = self.offer();
                let p = stage.step(input, pulse).map_err(PumpFailure::Step)?;
                check_consumed(p.consumed, input.bytes.len()).map_err(PumpFailure::Protocol)?;
                if matches!(p.step, Step::Need) {
                    check_need(stage.requested(), &input, p.consumed)
                        .map_err(PumpFailure::Protocol)?;
                }
                self.take(p.consumed);
                match p.step {
                    Step::Output(o) => return Ok(Yield::Output(o)),
                    Step::Finished(o) => return Ok(Yield::Finished(o)),
                    Step::Need => self.serve(reader, stage.requested())?,
                }
            }
        }
    }
}
