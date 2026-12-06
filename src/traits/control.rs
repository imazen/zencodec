//! Mandatory suspension, separate from ignorable decode notifications.

use super::{
    ErasedError, ErasedIncrementalDecoder, FusedIncrementalDecoder, IncrementalDecode, Input,
    Progress, StepError,
};
use crate::DecodeRowSink;
use alloc::{boxed::Box, sync::Arc};
use core::{
    fmt,
    sync::atomic::{AtomicUsize, Ordering},
};

use zenpixels::PixelFormat;

/// How much a decoder knows about the interpretation of its proposed pixels.
/// This does not describe metadata inventory or certify absence of private data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum InterpretationState {
    /// The information has not arrived yet.
    Pending,
    /// A later fact may still change the interpretation.
    Provisional,
    /// The decoder has established the interpretation for this image.
    Final,
    /// The decoder cannot establish the interpretation.
    Unavailable,
}

/// Why a decoder cannot establish the interpretation of its proposed output.
/// These codes carry no profile contents, names, paths or other input payloads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum InterpretationUnavailable {
    /// Relevant color metadata arrived outside this route's qualified scope.
    LateColorMetadata,
    /// The request forbids extracting metadata needed to interpret the samples.
    ForbiddenColorMetadata,
    /// A recognized color carrier is incomplete or malformed.
    IncompleteColorMetadata,
    /// This route cannot establish the source's color interpretation.
    UnsupportedColor,
    /// The selected sample path has not been qualified for this contract.
    UnqualifiedOutput,
}

/// Facts exposed before affected decode output. Contains no metadata payloads.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct InterpretationFacts {
    /// Proposed image width.
    pub width: u32,
    /// Proposed image height.
    pub height: u32,
    /// Proposed output layout and sample interpretation, when known.
    pub pixel_format: Option<PixelFormat>,
    /// Whether this interpretation can still change.
    pub state: InterpretationState,
    /// Structured explanation when interpretation is unavailable. Older adapters
    /// may leave this absent; absence never means the route is permitted.
    pub unavailable: Option<InterpretationUnavailable>,
}
impl InterpretationFacts {
    /// Describe the interpretation of one still image. Final facts require a
    /// pixel format; the controlled decoder rejects a missing one.
    pub const fn new(
        width: u32,
        height: u32,
        pixel_format: Option<PixelFormat>,
        state: InterpretationState,
    ) -> Self {
        Self {
            width,
            height,
            pixel_format,
            state,
            unavailable: None,
        }
    }

    /// Mark these facts unavailable and retain a payload-free explanation.
    pub const fn with_unavailable(mut self, reason: InterpretationUnavailable) -> Self {
        self.state = InterpretationState::Unavailable;
        self.unavailable = Some(reason);
        self
    }
}

/// Identity of one suspension. A reply cannot authorize another suspension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoundaryId(u64);

/// A mandatory suspension before affected conversion or output effects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodeBoundary {
    id: BoundaryId,
    facts: InterpretationFacts,
}
impl DecodeBoundary {
    /// Issue a fresh suspension. Codec authors use this before returning it;
    /// adapters cannot invent a matching identity for another boundary.
    pub fn new(facts: InterpretationFacts) -> Result<Self, ControlError> {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let mut current = NEXT.load(Ordering::Relaxed);
        let id = loop {
            let next = current
                .checked_add(1)
                .ok_or(ControlError::IdentityExhausted)?;
            match NEXT.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(id) => break id as u64,
                Err(actual) => current = actual,
            }
        };
        Ok(Self {
            id: BoundaryId(id),
            facts,
        })
    }
    /// Identity required when resuming this exact suspension.
    pub const fn id(&self) -> BoundaryId {
        self.id
    }
    /// Qualified facts supplied by the decoder.
    pub const fn facts(&self) -> &InterpretationFacts {
        &self.facts
    }
}

/// Mechanisms a controlled still decoder can execute after suspension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BoundaryAction {
    /// Continue discovering facts. Affected output remains forbidden. Any
    /// retained data still needs storage admission by its owning adapter.
    ContinueReading,
    /// Adopt final interpretation before starting affected output.
    AdoptInterpretation,
}
impl BoundaryAction {
    /// Whether the facts permit this mechanism. This does not admit storage or
    /// authorize a conversion/encode route on behalf of an application.
    pub const fn permits(self, facts: &InterpretationFacts) -> bool {
        match self {
            Self::ContinueReading => matches!(
                facts.state,
                InterpretationState::Pending | InterpretationState::Provisional
            ),
            Self::AdoptInterpretation => {
                matches!(facts.state, InterpretationState::Final)
                    && facts.pixel_format.is_some()
                    && facts.unavailable.is_none()
            }
        }
    }
}

/// A control-protocol failure; terminal like every other step error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ControlError {
    /// A legacy driver reached a mandatory suspension it cannot handle.
    UnhandledBoundary,
    /// This decoder was not constructed with controlled execution enabled.
    NotControlled,
    /// No matching pending boundary exists, or this action is not permitted.
    InvalidReply,
    /// Output was attempted before adoption of final interpretation.
    OutputBeforeInterpretation,
    /// Facts changed after final interpretation was adopted for this image.
    FinalInterpretationChanged,
    /// The facts do not agree with the image information or proposed output.
    InconsistentFacts,
    /// The finite process-wide identity space was exhausted.
    IdentityExhausted,
}
impl fmt::Display for ControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "decode control: {self:?}")
    }
}
impl core::error::Error for ControlError {}

/// The byte progress of a controlled step. A suspension is never an ignorable
/// metadata event and never a request for a byte range.
#[derive(Clone, Debug)]
pub enum ControlledProgress {
    /// Ordinary byte, row or informational progress.
    Decode(Progress),
    /// The decoder is suspended. Repeated steps return this same boundary with
    /// zero consumed bytes and no sink effects until a matching reply arrives.
    Suspended {
        /// Bytes consumed before suspending.
        consumed: usize,
        /// Facts and identity of the outstanding decision.
        boundary: DecodeBoundary,
    },
}
impl ControlledProgress {
    /// Bytes consumed from the offered input in this step.
    pub const fn consumed(&self) -> usize {
        match self {
            Self::Decode(p) => p.consumed,
            Self::Suspended { consumed, .. } => *consumed,
        }
    }
}
impl From<Progress> for ControlledProgress {
    fn from(progress: Progress) -> Self {
        Self::Decode(progress)
    }
}

/// Optional controlled protocol for decoders that can suspend before effects.
///
/// The legacy [`IncrementalDecode::step`] must refuse a mandatory boundary,
/// never acknowledge it automatically. A controlled still image starts with
/// output forbidden. `ContinueReading` permits discovery only; final facts must
/// be adopted before affected conversion or sink effects. Changing final
/// interpretation requires a new image/session, not reinterpretation of already
/// returned rows. Video epochs are a separate media contract.
///
/// The application policy belongs in the adapter. This trait exposes mechanisms
/// and facts; it never calls an application resolver from codec internals.
pub trait ControlledIncrementalDecode: IncrementalDecode {
    /// Advance or return a mandatory suspension.
    /// `None` adds no per-call control; retained job controls still apply.
    fn step_controlled(
        &mut self,
        input: Input<'_>,
        sink: &mut dyn DecodeRowSink,
        pulse: Option<&dyn crate::Pulse>,
    ) -> Result<ControlledProgress, StepError<Self::Error>>;
    /// Resume exactly one outstanding boundary. A stale, invalid or cancelled
    /// reply is terminal. This performs no sink work. `None` preserves the
    /// retained control and does not bypass cancellation at the boundary.
    fn resume(
        &mut self,
        boundary: BoundaryId,
        action: BoundaryAction,
        pulse: Option<&dyn crate::Pulse>,
    ) -> Result<(), StepError<Self::Error>>;
}

/// Erased controlled decoder, retaining native error causes.
pub type DynControlledDecoder = dyn ControlledIncrementalDecode<Error = ErasedError> + Send;

impl<D: ControlledIncrementalDecode + ?Sized> ControlledIncrementalDecode for Box<D> {
    fn step_controlled(
        &mut self,
        input: Input<'_>,
        sink: &mut dyn DecodeRowSink,
        pulse: Option<&dyn crate::Pulse>,
    ) -> Result<ControlledProgress, StepError<Self::Error>> {
        (**self).step_controlled(input, sink, pulse)
    }
    fn resume(
        &mut self,
        boundary: BoundaryId,
        action: BoundaryAction,
        pulse: Option<&dyn crate::Pulse>,
    ) -> Result<(), StepError<Self::Error>> {
        (**self).resume(boundary, action, pulse)
    }
}
impl<D: ControlledIncrementalDecode + ?Sized> ControlledIncrementalDecode for &mut D {
    fn step_controlled(
        &mut self,
        input: Input<'_>,
        sink: &mut dyn DecodeRowSink,
        pulse: Option<&dyn crate::Pulse>,
    ) -> Result<ControlledProgress, StepError<Self::Error>> {
        (**self).step_controlled(input, sink, pulse)
    }
    fn resume(
        &mut self,
        boundary: BoundaryId,
        action: BoundaryAction,
        pulse: Option<&dyn crate::Pulse>,
    ) -> Result<(), StepError<Self::Error>> {
        (**self).resume(boundary, action, pulse)
    }
}
impl<D: ControlledIncrementalDecode> ControlledIncrementalDecode for ErasedIncrementalDecoder<D> {
    fn step_controlled(
        &mut self,
        input: Input<'_>,
        sink: &mut dyn DecodeRowSink,
        pulse: Option<&dyn crate::Pulse>,
    ) -> Result<ControlledProgress, StepError<ErasedError>> {
        self.0
            .step_controlled(input, sink, pulse)
            .map_err(|e| e.map_codec(|c| ErasedError::new(Box::new(c))))
    }
    fn resume(
        &mut self,
        boundary: BoundaryId,
        action: BoundaryAction,
        pulse: Option<&dyn crate::Pulse>,
    ) -> Result<(), StepError<ErasedError>> {
        self.0
            .resume(boundary, action, pulse)
            .map_err(|e| e.map_codec(|c| ErasedError::new(Box::new(c))))
    }
}

/// Erase a controlled decoder and enforce terminal errors and cancellation.
pub fn erase_controlled<D: ControlledIncrementalDecode + Send + 'static>(
    decoder: D,
) -> Box<DynControlledDecoder> {
    Box::new(ErasedIncrementalDecoder(
        FusedIncrementalDecoder::controlled(decoder),
    ))
}

// Share an error only on failure: the codec receives it while the guard retains
// the same cause in case the codec ignores it. Successful buffers stay borrowed.
#[derive(Clone, Debug)]
struct RetainedSinkError(Arc<dyn core::error::Error + Send + Sync>);
impl fmt::Display for RetainedSinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}
impl core::error::Error for RetainedSinkError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}
fn retain_sink_failure<T>(
    retained: &mut Option<Arc<dyn core::error::Error + Send + Sync>>,
    result: Result<T, crate::sink::SinkError>,
) -> Result<T, crate::sink::SinkError> {
    result.map_err(|error| {
        let cause: Arc<dyn core::error::Error + Send + Sync> = Arc::from(error);
        *retained = Some(cause.clone());
        Box::new(RetainedSinkError(cause)) as crate::sink::SinkError
    })
}

/// No sink effects before adoption, even if a faulty codec ignores a refusal.
pub(super) struct GuardedSink<'a> {
    inner: &'a mut dyn DecodeRowSink,
    facts: Option<InterpretationFacts>,
    pub(super) refused: Option<ControlError>,
    sink_error: Option<Arc<dyn core::error::Error + Send + Sync>>,
}
impl<'a> GuardedSink<'a> {
    pub(super) fn new(
        inner: &'a mut dyn DecodeRowSink,
        facts: Option<InterpretationFacts>,
    ) -> Self {
        Self {
            inner,
            facts,
            refused: None,
            sink_error: None,
        }
    }
    pub(super) fn take_sink_error(&mut self) -> Option<crate::sink::SinkError> {
        self.sink_error
            .take()
            .map(|cause| Box::new(RetainedSinkError(cause)) as crate::sink::SinkError)
    }
    fn check(
        &mut self,
        width: Option<u32>,
        extent: Option<(u32, u32)>,
        descriptor: Option<&PixelFormat>,
    ) -> Result<(), crate::sink::SinkError> {
        if let Some(cause) = &self.sink_error {
            return Err(Box::new(RetainedSinkError(cause.clone())));
        }
        let error = match &self.facts {
            None => Some(ControlError::OutputBeforeInterpretation),
            Some(facts)
                if width.is_some_and(|w| w != facts.width)
                    || descriptor.is_some_and(|d| facts.pixel_format.as_ref() != Some(d))
                    || extent.is_some_and(|(y, rows)| {
                        y.checked_add(rows).is_none_or(|end| end > facts.height)
                    }) =>
            {
                Some(ControlError::InconsistentFacts)
            }
            _ => None,
        };
        if let Some(error) = self.refused.or(error) {
            self.refused = Some(error);
            return Err(Box::new(error));
        }
        Ok(())
    }
}
impl DecodeRowSink for GuardedSink<'_> {
    fn max_buffer_rows(&self) -> core::num::NonZeroU32 {
        self.inner.max_buffer_rows()
    }

    fn begin(
        &mut self,
        width: u32,
        height: u32,
        descriptor: PixelFormat,
    ) -> Result<(), crate::sink::SinkError> {
        self.check(Some(width), Some((0, height)), Some(&descriptor))?;
        if self
            .facts
            .as_ref()
            .is_some_and(|facts| facts.height != height)
        {
            self.refused = Some(ControlError::InconsistentFacts);
            return Err(Box::new(ControlError::InconsistentFacts));
        }
        retain_sink_failure(
            &mut self.sink_error,
            self.inner.begin(width, height, descriptor),
        )
    }
    fn provide_next_buffer(
        &mut self,
        strip: crate::sink::RowStrip,
        format: &PixelFormat,
    ) -> Result<zenpixels::PixelViewMut<'_>, crate::sink::SinkError> {
        self.check(
            Some(strip.width),
            Some((strip.y, strip.height)),
            Some(format),
        )?;
        retain_sink_failure(
            &mut self.sink_error,
            self.inner.provide_next_buffer(strip, format),
        )
    }
    fn provide_pass_buffer(
        &mut self,
        meta: super::BatchMeta,
        size: crate::sink::StripDimensions,
        format: &PixelFormat,
    ) -> Result<zenpixels::PixelViewMut<'_>, crate::sink::SinkError> {
        self.check(Some(size.width), Some((meta.y, size.height)), Some(format))?;
        retain_sink_failure(
            &mut self.sink_error,
            self.inner.provide_pass_buffer(meta, size, format),
        )
    }
    fn provide_buffer_with_metadata(
        &mut self,
        meta: super::BatchMeta,
        size: crate::sink::StripDimensions,
        format: &PixelFormat,
        metadata: &crate::sink::RowMetadata,
    ) -> Result<zenpixels::PixelViewMut<'_>, crate::sink::SinkError> {
        self.check(Some(size.width), Some((meta.y, size.height)), Some(format))?;
        retain_sink_failure(
            &mut self.sink_error,
            self.inner
                .provide_buffer_with_metadata(meta, size, format, metadata),
        )
    }
    fn push_rows(
        &mut self,
        meta: super::BatchMeta,
        rows: zenpixels::PixelView<'_>,
    ) -> Result<(), crate::sink::SinkError> {
        self.check(
            Some(rows.width()),
            Some((meta.y, rows.height())),
            Some(rows.format()),
        )?;
        retain_sink_failure(&mut self.sink_error, self.inner.push_rows(meta, rows))
    }

    fn accepts_provisional(&self) -> bool {
        self.facts.is_some()
            && self.refused.is_none()
            && self.sink_error.is_none()
            && self.inner.accepts_provisional()
    }
    fn finish(&mut self) -> Result<(), crate::sink::SinkError> {
        self.check(None, None, None)?;
        retain_sink_failure(&mut self.sink_error, self.inner.finish())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ImageInfo;
    use crate::decode::{Event, InputRequest, OutputInfo, SinkError};
    use alloc::sync::Arc;
    use zenpixels::PixelViewMut;

    struct Hostile {
        calls: Arc<AtomicUsize>,
        boundary: DecodeBoundary,
        early_output: u8,
        late_output: u8,
    }
    impl IncrementalDecode for Hostile {
        type Error = core::fmt::Error;
        fn step(
            &mut self,
            _: Input<'_>,
            sink: &mut dyn DecodeRowSink,
            _: Option<&dyn crate::Pulse>,
        ) -> Result<Progress, StepError<Self::Error>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            sink.begin(1, 1, PixelFormat::RGBA8_SRGB)
                .map_err(StepError::Sink)?;
            Ok(Progress::new(
                0,
                Event::Done(OutputInfo::full_decode(1, 1, PixelFormat::RGBA8_SRGB)),
            ))
        }
        fn requested(&self) -> &[InputRequest] {
            &[]
        }
        fn info(&self) -> Option<&ImageInfo> {
            None
        }
    }
    impl ControlledIncrementalDecode for Hostile {
        fn step_controlled(
            &mut self,
            _: Input<'_>,
            sink: &mut dyn DecodeRowSink,
            _: Option<&dyn crate::Pulse>,
        ) -> Result<ControlledProgress, StepError<Self::Error>> {
            let calls = self.calls.fetch_add(1, Ordering::SeqCst);
            let late = calls >= 2 && self.late_output != 0;
            match if late {
                self.late_output
            } else {
                self.early_output
            } {
                1 => {
                    let _ = sink.begin(1, 1, PixelFormat::RGBA8_SRGB);
                }
                2 => {
                    let _ = sink.provide_next_buffer(
                        crate::sink::RowStrip::new(0, 1, 1),
                        &PixelFormat::RGBA8_SRGB,
                    );
                }
                3 => {
                    let _ = sink.provide_pass_buffer(
                        super::super::BatchMeta::new(0, false),
                        crate::sink::StripDimensions::new(1, 1),
                        &PixelFormat::RGBA8_SRGB,
                    );
                }
                4 => {
                    let _ = sink.finish();
                }
                5 => {
                    let px = [0u8; 4];
                    let fmt = PixelFormat::RGBA8_SRGB;
                    let view = zenpixels::PixelView::new(&px, 1, 1, 4, &fmt).unwrap();
                    let _ = sink.push_rows(super::super::BatchMeta::final_rows(0), view);
                }
                _ => {}
            }
            if late {
                let _ = sink.finish(); // A swallowed failure must block later effects too.
                return Ok(Progress::new(
                    0,
                    Event::Done(OutputInfo::full_decode(1, 1, PixelFormat::RGBA8_SRGB)),
                )
                .into());
            }
            Ok(ControlledProgress::Suspended {
                consumed: 0,
                boundary: self.boundary.clone(),
            })
        }
        fn resume(
            &mut self,
            _: BoundaryId,
            _: BoundaryAction,
            _: Option<&dyn crate::Pulse>,
        ) -> Result<(), StepError<Self::Error>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(()) // Intentionally accepts every reply: the framework must check.
        }
    }
    struct NoEffects;
    impl DecodeRowSink for NoEffects {
        fn finish(&mut self) -> Result<(), SinkError> {
            panic!("unexpected finish")
        }
        fn provide_pass_buffer(
            &mut self,
            _: super::super::BatchMeta,
            _: crate::sink::StripDimensions,
            _: &PixelFormat,
        ) -> Result<PixelViewMut<'_>, SinkError> {
            panic!("unexpected provisional rows")
        }
        fn begin(&mut self, _: u32, _: u32, _: PixelFormat) -> Result<(), SinkError> {
            panic!("unexpected sink effect")
        }
        fn provide_next_buffer(
            &mut self,
            _: crate::sink::RowStrip,
            _: &PixelFormat,
        ) -> Result<PixelViewMut<'_>, SinkError> {
            panic!("unexpected rows")
        }
        fn push_rows(
            &mut self,
            _: super::super::BatchMeta,
            _: zenpixels::PixelView<'_>,
        ) -> Result<(), SinkError> {
            panic!("unexpected pushed rows")
        }
    }
    fn fixture() -> (
        Arc<AtomicUsize>,
        FusedIncrementalDecoder<Hostile>,
        DecodeBoundary,
    ) {
        let calls = Arc::new(AtomicUsize::new(0));
        let boundary = DecodeBoundary::new(InterpretationFacts::new(
            1,
            1,
            Some(PixelFormat::RGBA8_SRGB),
            InterpretationState::Final,
        ))
        .unwrap();
        (
            calls.clone(),
            FusedIncrementalDecoder::new(Hostile {
                calls,
                boundary: boundary.clone(),
                early_output: 0,
                late_output: 0,
            }),
            boundary,
        )
    }
    #[test]
    fn fused_control_checks_replies_and_blocks_uncooperative_native_progress() {
        for invalid in [false, true] {
            let (calls, mut dec, boundary) = fixture();
            let mut sink = NoEffects;
            for _ in 0..3 {
                assert!(
                    matches!(dec.step_controlled(Input::empty(), &mut sink, Some(&crate::how_far::NoPulse)).unwrap(), ControlledProgress::Suspended { consumed: 0, boundary: b } if b == boundary)
                );
            }
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            if invalid {
                assert!(matches!(
                    dec.resume(
                        boundary.id(),
                        BoundaryAction::ContinueReading,
                        Some(&crate::how_far::NoPulse)
                    ),
                    Err(StepError::Control(ControlError::InvalidReply))
                ));
            } else {
                assert!(matches!(
                    dec.step(Input::empty(), &mut sink, Some(&crate::how_far::NoPulse)),
                    Err(StepError::Control(ControlError::UnhandledBoundary))
                ));
            }
            assert!(matches!(
                dec.step_controlled(Input::empty(), &mut sink, Some(&crate::how_far::NoPulse)),
                Err(StepError::Finished)
            ));
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
        let (calls, mut dec, boundary) = fixture();
        dec.step_controlled(
            Input::empty(),
            &mut NoEffects,
            Some(&crate::how_far::NoPulse),
        )
        .unwrap();
        dec.resume(
            boundary.id(),
            BoundaryAction::AdoptInterpretation,
            Some(&crate::how_far::NoPulse),
        )
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
    #[test]
    fn controlled_wrapper_blocks_early_effects_even_when_native_swallows_the_error() {
        for effect in 1..=5 {
            let (calls, dec, _) = fixture();
            let mut inner = dec.into_inner();
            inner.early_output = effect;
            let mut dec = FusedIncrementalDecoder::new(inner);
            assert!(matches!(
                dec.step_controlled(
                    Input::empty(),
                    &mut NoEffects,
                    Some(&crate::how_far::NoPulse)
                ),
                Err(StepError::Control(ControlError::OutputBeforeInterpretation))
            ));
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
    }
    #[derive(Debug, PartialEq)]
    struct DestinationFailure(u8);
    impl fmt::Display for DestinationFailure {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "destination failure {}", self.0)
        }
    }
    impl core::error::Error for DestinationFailure {}
    struct RefusingSink {
        effects: usize,
    }
    impl RefusingSink {
        fn fail<T>(&mut self, kind: u8) -> Result<T, SinkError> {
            self.effects += 1;
            Err(Box::new(DestinationFailure(kind)))
        }
    }
    impl DecodeRowSink for RefusingSink {
        fn begin(&mut self, _: u32, _: u32, _: PixelFormat) -> Result<(), SinkError> {
            self.fail(1)
        }
        fn provide_next_buffer(
            &mut self,
            _: crate::sink::RowStrip,
            _: &PixelFormat,
        ) -> Result<PixelViewMut<'_>, SinkError> {
            self.fail(2)
        }
        fn provide_pass_buffer(
            &mut self,
            _: super::super::BatchMeta,
            _: crate::sink::StripDimensions,
            _: &PixelFormat,
        ) -> Result<PixelViewMut<'_>, SinkError> {
            self.fail(3)
        }
        fn finish(&mut self) -> Result<(), SinkError> {
            self.fail(4)
        }
        fn push_rows(
            &mut self,
            _: super::super::BatchMeta,
            _: zenpixels::PixelView<'_>,
        ) -> Result<(), SinkError> {
            self.fail(5)
        }
    }
    #[test]
    fn adopted_decoder_cannot_swallow_destination_failures() {
        for effect in 1..=5 {
            let (calls, dec, boundary) = fixture();
            let mut inner = dec.into_inner();
            inner.late_output = effect;
            let mut decoder = FusedIncrementalDecoder::new(inner);
            let mut sink = RefusingSink { effects: 0 };
            decoder
                .step_controlled(Input::empty(), &mut sink, None)
                .unwrap();
            decoder
                .resume(boundary.id(), BoundaryAction::AdoptInterpretation, None)
                .unwrap();
            let error = decoder
                .step_controlled(Input::empty(), &mut sink, None)
                .unwrap_err();
            assert!(matches!(error, StepError::Sink(_)));
            assert_eq!(
                crate::find_cause::<DestinationFailure>(&error),
                Some(&DestinationFailure(effect))
            );
            assert_eq!(sink.effects, 1, "later sink effects must be blocked");
            assert!(matches!(
                decoder.step_controlled(Input::empty(), &mut sink, None),
                Err(StepError::Finished)
            ));
            assert_eq!(calls.load(Ordering::SeqCst), 3);
            assert_eq!(sink.effects, 1);
        }
    }
    #[test]
    fn guarded_sink_does_not_forward_deferred_color_admission() {
        struct OptIn {
            starts: usize,
        }
        impl DecodeRowSink for OptIn {
            fn begin_deferred_color(
                &mut self,
                _: u32,
                _: u32,
                _: crate::decode::DeferredColorDelivery,
                _: PixelFormat,
                _: &ImageInfo,
            ) -> Result<bool, SinkError> {
                self.starts += 1;
                Ok(true)
            }
            fn provide_next_buffer(
                &mut self,
                _: crate::decode::RowStrip,
                _: &PixelFormat,
            ) -> Result<zenpixels::PixelViewMut<'_>, SinkError> {
                panic!("no loan before admission")
            }
        }
        let mut inner = OptIn { starts: 0 };
        let info = ImageInfo::new(1, 1, crate::ImageFormat::Jpeg);
        let facts = InterpretationFacts::new(
            1,
            1,
            Some(PixelFormat::RGB8_SRGB),
            InterpretationState::Final,
        );
        let mut guarded = GuardedSink::new(&mut inner, Some(facts));
        let sink: &mut dyn DecodeRowSink = &mut guarded;
        assert!(
            !sink
                .begin_deferred_color(
                    1,
                    1,
                    crate::decode::DeferredColorDelivery::Packed,
                    PixelFormat::RGB8_SRGB,
                    &info
                )
                .unwrap()
        );
        assert!(
            sink.finish_deferred_color(
                &OutputInfo::full_decode(1, 1, PixelFormat::RGB8_SRGB),
                &info
            )
            .is_err()
        );
        assert_eq!(inner.starts, 0);
        assert!(
            inner
                .begin_deferred_color(
                    1,
                    1,
                    crate::decode::DeferredColorDelivery::Packed,
                    PixelFormat::RGB8_SRGB,
                    &info
                )
                .unwrap()
        );
        assert_eq!(inner.starts, 1);
    }
}
