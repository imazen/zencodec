//! Stored options bind configuration before starting a controlled native job.
use super::{DecodeOptions, OperationError, Output};
use crate::{
    CodecSet, CodecSetError, ImageFormat, ImageInfo, decode::*, source::AccessPattern,
    storage::StorageBudget,
};
use alloc::boxed::Box;

use zenpixels::{ColorSpace, PixelFormat, SampleClaims, SampleLayout, Transfer};

pub(super) fn pending_color(source: &PixelFormat) -> bool {
    source.transfer() == Some(Transfer::Unknown)
        || source.primaries() == Some(zenpixels::Primaries::Unknown)
        || matches!(source.color(), ColorSpace::Untagged { .. })
}

pub(super) fn layout_offers<'a>(
    source: &'a PixelFormat,
    layouts: &'a [SampleLayout],
) -> impl Iterator<Item = PixelFormat> + 'a {
    // Late color metadata cannot safely be bound to a concrete hint.
    let pending_color = pending_color(source);
    // Once native wins, later entries must not displace it.
    layouts
        .iter()
        .take_while(move |&&layout| !pending_color && layout != source.layout())
        .filter_map(move |&layout| {
            crate::negotiate::layout_target(source, layout, SampleClaims::NONE)
        })
        .filter(move |candidate| can_represent_losslessly(source, candidate, SampleClaims::NONE))
}

pub(super) struct CheckedDecoder {
    request: DecodeOptions,
    codecs: CodecSet,
    storage: StorageBudget,
    inner: Option<Box<DynControlledDecoder>>,
    probe: [InputRequest; 1],
}
impl CheckedDecoder {
    pub(super) fn new(
        request: DecodeOptions,
        codecs: CodecSet,
        storage: StorageBudget,
    ) -> Result<Self, OperationError> {
        codecs
            .check_operation_stop()
            .map_err(OperationError::Stopped)?;
        let mut session = Self {
            request,
            codecs,
            storage,
            inner: None,
            probe: [InputRequest::at_least(
                0,
                ImageFormat::RECOMMENDED_PROBE_BYTES,
            )],
        };
        if let Some(format) = session.request.format {
            session.prepare(format)?;
        }
        Ok(session)
    }
    fn prepare(&mut self, format: ImageFormat) -> Result<(), OperationError> {
        let preferred = match &self.request.output {
            Output::Native | Output::Layouts(_) => &[][..],
            Output::Prefer(list) => list,
            Output::Require(descriptor) => core::slice::from_ref(descriptor),
        };
        let job = self
            .codecs
            .checked_decode_job(format, self.request.policy)
            .map_err(OperationError::Codec)?;
        self.inner = Some(
            job.into_controlled_decoder(preferred, self.storage.clone())
                .map_err(|e| OperationError::Codec(CodecSetError::Codec(e)))?,
        );
        Ok(())
    }
}
impl IncrementalDecode for CheckedDecoder {
    type Error = OperationError;
    fn step(
        &mut self,
        _: Input<'_>,
        _: &mut dyn DecodeRowSink,
        _: Option<&dyn crate::Pulse>,
    ) -> Result<Progress, StepError<Self::Error>> {
        Err(StepError::Control(ControlError::UnhandledBoundary))
    }
    fn requested(&self) -> &[InputRequest] {
        self.inner.as_ref().map_or(&self.probe, |d| d.requested())
    }
    fn info(&self) -> Option<&ImageInfo> {
        self.inner.as_ref().and_then(|d| d.info())
    }
    fn take_details(&mut self) -> Option<DecodeDetails> {
        self.inner.as_mut().and_then(|d| d.take_details())
    }
    fn output_pixel_format(&self) -> Option<PixelFormat> {
        self.inner.as_ref().and_then(|d| d.output_pixel_format())
    }
    fn access_pattern(&self) -> AccessPattern {
        self.inner.as_ref().map_or_else(
            || self.codecs.operation_access_pattern(),
            |d| d.access_pattern(),
        )
    }
    fn streams_before_eof(&self) -> Option<bool> {
        self.inner.as_ref().and_then(|d| d.streams_before_eof())
    }
}
impl ControlledIncrementalDecode for CheckedDecoder {
    fn step_controlled(
        &mut self,
        input: Input<'_>,
        sink: &mut dyn DecodeRowSink,
        pulse: Option<&dyn crate::Pulse>,
    ) -> Result<ControlledProgress, StepError<Self::Error>> {
        self.codecs.check_operation_stop()?;
        if self.inner.is_none() {
            let Some(format) = self
                .codecs
                .detect_incremental(&input)
                .map_err(|e| StepError::Codec(OperationError::Codec(e)))?
            else {
                return Ok(ControlledProgress::Decode(Progress::need(0)));
            };
            self.prepare(format).map_err(StepError::Codec)?;
        }
        let progress = self
            .inner
            .as_mut()
            .expect("prepared above")
            .step_controlled(input, sink, pulse)
            .map_err(|e| {
                e.map_codec(|e| OperationError::Codec(CodecSetError::Codec(e.into_inner())))
            })?;
        if let ControlledProgress::Suspended { boundary, .. } = &progress
            && boundary.facts().state == InterpretationState::Final
            && let Output::Require(requested) = &self.request.output
            && let Some(actual) = &boundary.facts().pixel_format
            && super::admit_required_alpha(actual, requested).is_none()
        {
            return Err(StepError::Codec(OperationError::OutputPixelFormat {
                requested: Box::new(requested.clone()),
                actual: Box::new(actual.clone()),
            }));
        }
        Ok(progress)
    }
    fn resume(
        &mut self,
        boundary: BoundaryId,
        action: BoundaryAction,
        pulse: Option<&dyn crate::Pulse>,
    ) -> Result<(), StepError<Self::Error>> {
        self.codecs.check_operation_stop()?;
        self.inner
            .as_mut()
            .ok_or(StepError::Control(ControlError::InvalidReply))?
            .resume(boundary, action, pulse)
            .map_err(|e| {
                e.map_codec(|e| OperationError::Codec(CodecSetError::Codec(e.into_inner())))
            })
    }
}

/// Preparation and execution use the same owner. Final validation remains
/// authoritative even when a native implementation supplies incorrect facts.
pub(super) fn decode_owned(
    mut decoder: Box<dyn DynDecoder + '_>,
    required: Option<PixelFormat>,
    pulse: &dyn crate::Pulse,
) -> Result<crate::DecodeOutput, OperationError> {
    pulse.check().map_err(OperationError::Stopped)?;
    // Preserve native failures, then observe cancellation before interpreting
    // successful facts (including facts that would reject the requested output).
    let prepared = if required.is_some() {
        decoder
            .prepare_output()
            .map_err(|e| OperationError::Codec(e.into()))?
    } else {
        None
    };
    pulse.check().map_err(OperationError::Stopped)?;
    if let (Some(requested), Some(actual)) = (required.as_ref(), prepared)
        && super::admit_required_alpha(&actual, requested).is_none()
    {
        return Err(OperationError::OutputPixelFormat {
            requested: Box::new(requested.clone()),
            actual: Box::new(actual),
        });
    }
    let output = decoder
        .decode()
        .map_err(|e| OperationError::Codec(e.into()))?;
    pulse.check().map_err(OperationError::Stopped)?;
    if let Some(requested) = required {
        let actual = output.pixels().format().clone();
        match super::admit_required_alpha(&actual, &requested) {
            Some(super::RequiredAlphaAction::Exact) => return Ok(output),
            Some(super::RequiredAlphaAction::FillOpaqueThenRelabel) => {
                let proven_opaque = output.pixels().attached_claims().all_opaque;
                let (mut buf, details) = output.into_parts();
                if !proven_opaque {
                    buf = buf
                        .into_opaque_filled()
                        .map_err(|e| OperationError::Codec(CodecSetError::Codec(Box::new(e))))?;
                }
                let buf = buf
                    .with_format(requested)
                    .map_err(|e| OperationError::Codec(CodecSetError::Codec(Box::new(e))))?;
                return Ok(crate::DecodeOutput::from_parts(buf, details));
            }
            Some(super::RequiredAlphaAction::RequireAllOpaqueClaim) => {
                if output.pixels().attached_claims().all_opaque {
                    let (buf, details) = output.into_parts();
                    let buf = buf
                        .with_format(requested)
                        .map_err(|e| OperationError::Codec(CodecSetError::Codec(Box::new(e))))?;
                    return Ok(crate::DecodeOutput::from_parts(buf, details));
                }
                return Err(OperationError::OutputPixelFormat {
                    requested: Box::new(requested),
                    actual: Box::new(actual),
                });
            }
            None => {
                return Err(OperationError::OutputPixelFormat {
                    requested: Box::new(requested),
                    actual: Box::new(actual),
                });
            }
        }
    }
    Ok(output)
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    use crate::{DecodeOutput, ImageFormat, NoPulse};
    use alloc::{rc::Rc, sync::Arc, vec};
    use core::cell::Cell;
    use core::sync::atomic::{AtomicBool, Ordering};
    use zenpixels::PixelBuf;

    struct Native {
        prepared: Option<PixelFormat>,
        fail: bool,
        cancel: Option<Arc<AtomicBool>>,
        preparations: Rc<Cell<usize>>,
        executions: Rc<Cell<usize>>,
        drops: Rc<Cell<usize>>,
    }
    impl Drop for Native {
        fn drop(&mut self) {
            self.drops.set(self.drops.get() + 1);
        }
    }
    impl DynDecoder for Native {
        fn prepare_output(&mut self) -> Result<Option<PixelFormat>, BoxedError> {
            self.preparations.set(self.preparations.get() + 1);
            if let Some(cancel) = &self.cancel {
                cancel.store(true, Ordering::SeqCst);
            }
            if self.fail {
                return Err(Box::new(core::fmt::Error));
            }
            Ok(self.prepared.clone())
        }
        fn decode(self: Box<Self>) -> Result<DecodeOutput, BoxedError> {
            self.executions.set(self.executions.get() + 1);
            Ok(DecodeOutput::new(
                PixelBuf::from_bytes(vec![1, 2, 3], 1, 1, PixelFormat::RGB8_SRGB).unwrap(),
                ImageInfo::new(1, 1, ImageFormat::Jpeg),
            ))
        }
    }
    #[test]
    fn layout_hints_do_not_grant_narrowing_or_color_changes() {
        let gray = PixelFormat::GRAY8_SRGB;
        let hints = [SampleLayout::RGBA8, SampleLayout::RGB8];
        let mut neutral = layout_offers(&gray, &hints);
        assert_eq!(
            neutral.next(),
            Some(
                PixelFormat::RGBA8_SRGB
                    .with_alpha(zenpixels::AlphaMode::Opaque)
                    .unwrap()
            )
        );
        assert_eq!(neutral.next(), Some(PixelFormat::RGB8_SRGB));
        let deep = PixelFormat::RGBA16_SRGB;
        assert_eq!(
            layout_offers(&deep, &[SampleLayout::RGBA8, SampleLayout::RGB16]).count(),
            0
        );
        let p3 = PixelFormat::RGB8_DISPLAY_P3;
        let hints = [SampleLayout::BGR8, SampleLayout::RGB8, SampleLayout::RGBA8];
        let mut offers = layout_offers(&p3, &hints);
        let offered = offers.next().unwrap();
        assert_eq!(offered.layout(), SampleLayout::BGR8);
        assert_eq!(offered.color(), p3.color());
        assert!(offers.next().is_none());
    }

    #[test]
    fn preparation_is_optional_but_actual_output_is_always_checked() {
        let rgb = PixelFormat::RGB8_SRGB;
        let rgba = PixelFormat::RGBA8_SRGB;
        for (required, prepared, fail, prepares, executes, succeeds) in [
            (None, Some(rgba.clone()), true, 0, 1, true),
            (Some(rgb.clone()), Some(rgb.clone()), false, 1, 1, true),
            (Some(rgba.clone()), Some(rgb.clone()), false, 1, 0, false),
            (Some(rgba.clone()), Some(rgba.clone()), false, 1, 1, false),
            (Some(rgba.clone()), None, false, 1, 1, false),
            (Some(rgb.clone()), None, false, 1, 1, true),
            (Some(rgb.clone()), None, true, 1, 0, false),
        ] {
            let preparations = Rc::new(Cell::new(0));
            let executions = Rc::new(Cell::new(0));
            let drops = Rc::new(Cell::new(0));
            let native = Native {
                prepared,
                fail,
                cancel: None,
                preparations: preparations.clone(),
                executions: executions.clone(),
                drops: drops.clone(),
            };
            let result = decode_owned(Box::new(native), required.clone(), &NoPulse);
            assert_eq!(result.is_ok(), succeeds);
            assert_eq!(preparations.get(), prepares);
            assert_eq!(executions.get(), executes);
            assert_eq!(drops.get(), 1);
            if required.is_some() && fail {
                assert!(
                    crate::find_cause::<core::fmt::Error>(result.as_ref().unwrap_err()).is_some()
                );
            } else if !succeeds {
                assert!(matches!(
                    result,
                    Err(OperationError::OutputPixelFormat { .. })
                ));
            }
        }
    }
    #[test]
    fn cancellation_before_or_during_preparation_prevents_execution() {
        struct Cancel(Arc<AtomicBool>, enough::StopReason);
        impl enough::Stop for Cancel {
            fn check(&self) -> Result<(), enough::StopReason> {
                if self.0.load(Ordering::SeqCst) {
                    Err(self.1)
                } else {
                    Ok(())
                }
            }
        }
        for reason in [enough::StopReason::Cancelled, enough::StopReason::TimedOut] {
            for cancelled in [false, true] {
                for prepared in [
                    None,
                    Some(PixelFormat::RGB8_SRGB),
                    Some(PixelFormat::RGBA8_SRGB),
                ] {
                    for fail in [false, true] {
                        let flag = Arc::new(AtomicBool::new(cancelled));
                        let preparations = Rc::new(Cell::new(0));
                        let executions = Rc::new(Cell::new(0));
                        let drops = Rc::new(Cell::new(0));
                        let native = Native {
                            prepared: prepared.clone(),
                            fail,
                            cancel: Some(flag.clone()),
                            preparations: preparations.clone(),
                            executions: executions.clone(),
                            drops: drops.clone(),
                        };
                        let pulse = crate::how_far::StopOnly::new(Cancel(flag, reason));
                        let result =
                            decode_owned(Box::new(native), Some(PixelFormat::RGB8_SRGB), &pulse);
                        if fail && !cancelled {
                            // Native failure remains primary even when it also raises a stop.
                            assert!(
                                crate::find_cause::<core::fmt::Error>(result.as_ref().unwrap_err())
                                    .is_some()
                            );
                        } else {
                            assert!(
                                matches!(result, Err(OperationError::Stopped(actual)) if actual == reason),
                                "successful preparation must preserve {reason:?}, prepared={prepared:?}"
                            );
                        }
                        assert_eq!(preparations.get(), usize::from(!cancelled));
                        assert_eq!(executions.get(), 0);
                        assert_eq!(drops.get(), 1);
                    }
                }
            }
        }
    }
}
