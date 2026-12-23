//! Conformance and mutation-control tests for `check_row_encoder_contract` and
//! `check_animation_encoder_contract`.
//!
//! Verifies that:
//! 1. `ReferenceEncoderConfig` passes both contracts (typed + dyn-erased).
//! 2. A whole-frame-only codec (`StillEncoderConfig`) passes the false-capability
//!    branches of both contracts.
//! 3. `BufferedRowEncoder` honors strided strips, uneven strips, `push_rows_in_place`,
//!    and fail-closed rejection after geometry/format/overflow errors.
//! 4. Every individual failure mode enforced by `check_row_encoder_contract` and
//!    `check_animation_encoder_contract` catches a deliberately broken mutant codec.

use std::borrow::Cow;

use zencodec::advanced::{StillEncoder, StillEncoderConfig};
use zencodec::animation::FrameDuration;
use zencodec::decode::{Decode, DecodeJob, DecoderConfig};
use zencodec::encode::{
    AnimationFrameEncoder, AnimationOutputTiming, EncodeCapabilities, EncodeDeclaration, EncodeJob,
    EncodeOutput, EncodePlan, Encoder, EncoderConfig, OutputTiming, RowEncoder,
};
use zencodec::output_patch::OutputFinish;
use zencodec::{
    ImageFormat, Metadata, Orientation, ResourceLimits, SharedPulse, UnsupportedOperation,
};
use zencodec_testkit::reference::{RefAnimEnc, RefEnc, RefEncodeJob, RefError, RefRowEnc};
use zencodec_testkit::{
    ReferenceDecoderConfig, ReferenceEncoderConfig, TestImage, check_all,
    check_animation_encoder_contract, check_row_encoder_contract,
};
use zenpixels::{AlignedSamples, PixelFormat, PixelView, PixelViewMut};

// ===========================================================================
// Whole-frame-only foil (declares neither push_rows nor animation)
// ===========================================================================

#[derive(Clone, Debug, Default)]
struct WholeFrameStill;

static WHOLE_CAPS: EncodeCapabilities = EncodeCapabilities::new().with_native_alpha(true);
static WHOLE_FORMATS: &[PixelFormat] = &[PixelFormat::RGB8_SRGB, PixelFormat::RGBA8_SRGB];

impl StillEncoder for WholeFrameStill {
    type Error = RefError;

    fn format() -> ImageFormat {
        ImageFormat::Pnm
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        WHOLE_FORMATS
    }

    fn capabilities() -> &'static EncodeCapabilities {
        &WHOLE_CAPS
    }

    fn reject(op: UnsupportedOperation) -> RefError {
        RefError::Unsupported(op)
    }

    fn encode_still(
        self,
        pixels: PixelView<'_>,
        metadata: Option<Metadata>,
        _limits: ResourceLimits,
        _pulse: SharedPulse,
    ) -> Result<EncodeOutput, RefError> {
        let mut job = ReferenceEncoderConfig::new().job();
        if let Some(m) = metadata {
            job = job.with_unfiltered_metadata(m);
        }
        job.encoder()?.encode(pixels)
    }
}

type WholeFrameConfig = StillEncoderConfig<WholeFrameStill>;

// ===========================================================================
// Configurable faulty-codec mutant wrapping ReferenceEncoderConfig
// ===========================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    None,
    IgnoreRowStride,
    IgnoreRowDepth,
    IgnoreRowHdr,
    AllowRowWidthMismatch,
    AllowRowFormatMismatch,
    AllowRowOverflow,
    AllowRowUnderPush,
    RecoverAfterRowError,
    IgnoreRowMaxWidth,
    DropRowOrientation,
    AllowEmptyAnimFinish,
    AllowDoubleBeginNone,
    AllowBeginAfterPush,
    AllowAnimUnderPushAtFinish,
    AllowAnimOverPush,
    AllowMismatchedFrameWithoutBegin,
    IgnoreAnimStride,
    IgnoreAnimCancel,
    IgnoreMaxFrames,
    DropAnimOrientation,
}

#[derive(Clone, Debug)]
struct BuggyConfig {
    fault: Fault,
}

impl BuggyConfig {
    fn new(fault: Fault) -> Self {
        Self { fault }
    }
}

impl EncoderConfig for BuggyConfig {
    type Error = RefError;
    type Job = BuggyJob;

    fn format() -> ImageFormat {
        ReferenceEncoderConfig::format()
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        ReferenceEncoderConfig::supported_pixel_formats()
    }

    fn capabilities() -> &'static EncodeCapabilities {
        ReferenceEncoderConfig::capabilities()
    }

    fn job(self) -> Self::Job {
        BuggyJob {
            fault: self.fault,
            inner: ReferenceEncoderConfig::new().job(),
            metadata: Metadata::none(),
            limits: ResourceLimits::none(),
        }
    }
}

struct BuggyJob {
    fault: Fault,
    inner: RefEncodeJob,
    metadata: Metadata,
    limits: ResourceLimits,
}

impl EncodeJob for BuggyJob {
    type Error = RefError;
    type Enc = RefEnc;
    type RowEnc = BuggyRowEnc;
    type AnimationFrameEnc = BuggyAnimEnc;

    fn with_pulse(mut self, stop: SharedPulse) -> Self {
        self.inner = self.inner.with_pulse(stop);
        self
    }

    fn with_limits(mut self, limits: ResourceLimits) -> Self {
        self.limits = limits;
        if !matches!(
            self.fault,
            Fault::IgnoreRowMaxWidth | Fault::IgnoreMaxFrames
        ) {
            self.inner = self.inner.with_limits(limits);
        }
        self
    }

    fn resource_limits(&self) -> Option<ResourceLimits> {
        Some(self.limits)
    }

    fn with_unfiltered_metadata(mut self, meta: Metadata) -> Self {
        self.metadata = meta.clone();
        let passed = if matches!(
            self.fault,
            Fault::DropRowOrientation | Fault::DropAnimOrientation
        ) {
            let mut dropped = meta;
            dropped.orientation = Orientation::Identity;
            dropped
        } else {
            meta
        };
        self.inner = self.inner.with_unfiltered_metadata(passed);
        self
    }

    fn with_loop_count(mut self, count: Option<u32>) -> Self {
        self.inner = self.inner.with_loop_count(count);
        self
    }

    fn encoder(self) -> Result<Self::Enc, Self::Error> {
        self.inner.encoder()
    }

    fn row_encoder(self, declaration: &EncodeDeclaration) -> Result<Self::RowEnc, Self::Error> {
        let mut inner_job = self.inner;
        if self.fault == Fault::IgnoreRowMaxWidth {
            inner_job = inner_job.with_limits(ResourceLimits::none());
        }
        if self.fault != Fault::DropRowOrientation {
            inner_job = inner_job.with_unfiltered_metadata(self.metadata.clone());
        }
        let mut forwarded = declaration.clone();
        if self.fault == Fault::IgnoreRowDepth {
            forwarded.exact_depth = None;
        }
        let inner = inner_job.row_encoder(&forwarded)?;
        Ok(BuggyRowEnc {
            fault: self.fault,
            inner: Some(inner),
            decl: declaration.clone(),
            plan: EncodePlan::rows(OutputTiming::streaming(0)),
            rows_seen: 0,
            meta: if self.fault == Fault::DropRowOrientation {
                Metadata::none()
            } else {
                self.metadata
            },
        })
    }

    fn animation_frame_encoder(self) -> Result<Self::AnimationFrameEnc, Self::Error> {
        let inner = self.inner.animation_frame_encoder()?;
        Ok(BuggyAnimEnc {
            fault: self.fault,
            inner,
            meta: if self.fault == Fault::DropAnimOrientation {
                Metadata::none()
            } else {
                self.metadata
            },
            begun_none: false,
            declared_at_finish_count: None,
            buffered_frames: Vec::new(),
        })
    }
}

struct BuggyRowEnc {
    fault: Fault,
    inner: Option<RefRowEnc>,
    decl: EncodeDeclaration,
    plan: EncodePlan,
    rows_seen: u32,
    meta: Metadata,
}

impl RowEncoder for BuggyRowEnc {
    type Error = RefError;

    fn reject(op: UnsupportedOperation) -> Self::Error {
        RefError::Unsupported(op)
    }

    fn plan(&self) -> &EncodePlan {
        &self.plan
    }

    fn preferred_strip_height(&self) -> u32 {
        4
    }

    fn push_rows(&mut self, rows: PixelView<'_>) -> Result<(), Self::Error> {
        match self.fault {
            Fault::IgnoreRowHdr if rows.hdr_ref().is_some() => return Ok(()),
            Fault::IgnoreRowStride => {
                let bpp = self.decl.pixel_format.layout().bytes_per_pixel();
                let active = self.decl.width as usize * bpp;
                if rows.bands().any(|b| b.stride_bytes() > active) {
                    // Deliberately corrupt pixels using trailing stride padding bytes.
                    let bad = vec![0xDEu8; active * rows.height() as usize];
                    let v = PixelView::new(
                        &bad,
                        self.decl.width,
                        rows.height(),
                        active,
                        &self.decl.pixel_format,
                    )
                    .unwrap();
                    self.rows_seen += rows.height();
                    return self.inner.as_mut().unwrap().push_rows(v);
                }
            }
            Fault::AllowRowWidthMismatch if rows.width() != self.decl.width => {
                return Ok(());
            }
            Fault::AllowRowFormatMismatch if rows.format() != &self.decl.pixel_format => {
                return Ok(());
            }
            Fault::AllowRowOverflow if self.rows_seen + rows.height() > self.decl.height => {
                return Ok(());
            }
            Fault::RecoverAfterRowError => {
                if rows.width() != self.decl.width || rows.format() != &self.decl.pixel_format {
                    // Reject, but do NOT poison inner so subsequent pushes + finish succeed!
                    return Err(RefError::Invalid("recoverable mismatch".into()));
                }
                if self.rows_seen + rows.height() > self.decl.height {
                    return Err(RefError::Invalid("recoverable overflow".into()));
                }
            }
            _ => {}
        }
        self.rows_seen += rows.height();
        self.inner.as_mut().unwrap().push_rows(rows)
    }

    fn pending_output(&self) -> &[u8] {
        self.inner.as_ref().map_or(&[], RowEncoder::pending_output)
    }

    fn consume_output(&mut self, n: usize) {
        if let Some(inner) = &mut self.inner {
            inner.consume_output(n);
        }
    }

    fn take_output(&mut self, into: &mut Vec<u8>) {
        if let Some(inner) = &mut self.inner {
            inner.take_output(into);
        }
    }

    fn finish_output(mut self) -> Result<OutputFinish<EncodeOutput>, Self::Error> {
        if self.fault == Fault::AllowRowUnderPush && self.rows_seen < self.decl.height {
            let mut inner = self.inner.take().unwrap();
            let rem = self.decl.height - self.rows_seen;
            let bpp = self.decl.pixel_format.layout().bytes_per_pixel();
            let zeros = vec![0u8; self.decl.width as usize * bpp * rem as usize];
            let pad = PixelView::new(
                &zeros,
                self.decl.width,
                rem,
                self.decl.width as usize * bpp,
                &self.decl.pixel_format,
            )
            .unwrap();
            inner.push_rows(pad)?;
            return inner.finish_output();
        }
        let _ = &self.meta;
        self.inner.take().unwrap().finish_output()
    }
}

struct BuggyAnimEnc {
    fault: Fault,
    inner: RefAnimEnc,
    meta: Metadata,
    begun_none: bool,
    declared_at_finish_count: Option<u32>,
    buffered_frames: Vec<(Vec<u8>, u32, u32, FrameDuration, PixelFormat)>,
}

impl AnimationFrameEncoder for BuggyAnimEnc {
    type Error = RefError;

    fn reject(op: UnsupportedOperation) -> Self::Error {
        RefError::Unsupported(op)
    }

    fn begin(
        &mut self,
        width: u32,
        height: u32,
        descriptor: PixelFormat,
        frame_count: Option<u32>,
    ) -> Result<AnimationOutputTiming, Self::Error> {
        match self.fault {
            Fault::AllowDoubleBeginNone if frame_count.is_none() => {
                if !self.begun_none {
                    self.begun_none = true;
                    return self.inner.begin(width, height, descriptor, None);
                }
                return Ok(AnimationOutputTiming::AT_FINISH);
            }
            Fault::AllowBeginAfterPush => {
                if !self.buffered_frames.is_empty() {
                    return Ok(AnimationOutputTiming::AT_FINISH);
                }
            }
            Fault::AllowAnimUnderPushAtFinish if frame_count.is_some() => {
                self.declared_at_finish_count = frame_count;
                return Ok(AnimationOutputTiming::AT_FINISH);
            }
            Fault::AllowAnimOverPush if frame_count.is_some() => {
                self.declared_at_finish_count = frame_count;
                return Ok(AnimationOutputTiming::AT_FINISH);
            }
            _ => {}
        }
        self.inner.begin(width, height, descriptor, frame_count)
    }

    fn push_frame(
        &mut self,
        pixels: PixelView<'_>,
        duration: FrameDuration,
        stop: Option<&dyn zencodec::Pulse>,
    ) -> Result<FrameDuration, Self::Error> {
        let stop = if self.fault == Fault::IgnoreAnimCancel {
            None
        } else {
            stop
        };
        if self.fault == Fault::AllowBeginAfterPush {
            let mut bytes = Vec::new();
            for y in 0..pixels.height() {
                bytes.extend_from_slice(pixels.row(y));
            }
            self.buffered_frames.push((
                bytes,
                pixels.width(),
                pixels.height(),
                duration,
                pixels.format().clone(),
            ));
            return self.inner.push_frame(pixels, duration, stop);
        }
        if matches!(
            self.fault,
            Fault::AllowAnimUnderPushAtFinish | Fault::AllowAnimOverPush
        ) && self.declared_at_finish_count.is_some()
        {
            return self.inner.push_frame(pixels, duration, stop);
        }
        if self.fault == Fault::AllowMismatchedFrameWithoutBegin {
            if let Some((_, fw, fh, _, fdesc)) = self.buffered_frames.first()
                && ((pixels.width(), pixels.height()) != (*fw, *fh) || pixels.format() != fdesc)
            {
                return Ok(duration);
            }
            self.buffered_frames.push((
                Vec::new(),
                pixels.width(),
                pixels.height(),
                duration,
                pixels.format().clone(),
            ));
        }
        if self.fault == Fault::IgnoreAnimStride {
            let active = pixels.width() as usize * pixels.format().layout().bytes_per_pixel();
            if pixels.bands().any(|b| b.stride_bytes() > active) {
                let bad = vec![0xDEu8; active * pixels.height() as usize];
                let v = PixelView::new(
                    &bad,
                    pixels.width(),
                    pixels.height(),
                    active,
                    pixels.format(),
                )
                .unwrap();
                return self.inner.push_frame(v, duration, stop);
            }
        }
        self.inner.push_frame(pixels, duration, stop)
    }

    fn pending_output(&self) -> &[u8] {
        self.inner.pending_output()
    }

    fn consume_output(&mut self, n: usize) {
        self.inner.consume_output(n);
    }

    fn take_output(&mut self, into: &mut Vec<u8>) {
        self.inner.take_output(into);
    }

    fn finish(mut self, stop: Option<&dyn zencodec::Pulse>) -> Result<EncodeOutput, Self::Error> {
        let stop = if self.fault == Fault::IgnoreAnimCancel {
            None
        } else {
            stop
        };
        if self.fault == Fault::AllowEmptyAnimFinish {
            let img = TestImage::rgba8_gradient(2, 2);
            let _ = self
                .inner
                .push_frame(img.as_slice(), FrameDuration::from_millis(40), None);
            let _ = &self.meta;
            return self.inner.finish(stop);
        }
        self.inner.finish(stop)
    }
}

// ===========================================================================
// Tests
// ===========================================================================

#[test]
fn reference_and_whole_frame_codecs_pass_row_and_animation_contracts() {
    let img = TestImage::rgba8_gradient(20, 14);
    let frames = [
        TestImage::rgba8_gradient_seeded(16, 12, 0),
        TestImage::rgba8_gradient_seeded(16, 12, 60),
        TestImage::rgba8_gradient_seeded(16, 12, 120),
    ];

    check_all(ReferenceEncoderConfig::new(), ReferenceDecoderConfig).unwrap();
    check_row_encoder_contract(ReferenceEncoderConfig::new(), ReferenceDecoderConfig, &img)
        .unwrap();
    check_animation_encoder_contract(
        ReferenceEncoderConfig::new(),
        ReferenceDecoderConfig,
        &frames,
    )
    .unwrap();

    // Whole-frame codec exercises false-capability refusal branches for both typed and erased paths.
    check_row_encoder_contract(WholeFrameConfig::default(), ReferenceDecoderConfig, &img).unwrap();
    check_animation_encoder_contract(WholeFrameConfig::default(), ReferenceDecoderConfig, &frames)
        .unwrap();

    // Clean BuggyConfig (Fault::None) also passes both contracts.
    check_row_encoder_contract(BuggyConfig::new(Fault::None), ReferenceDecoderConfig, &img)
        .unwrap();
    check_animation_encoder_contract(
        BuggyConfig::new(Fault::None),
        ReferenceDecoderConfig,
        &frames,
    )
    .unwrap();
}

#[test]
fn buffered_row_encoder_honors_strided_uneven_in_place_and_fail_closed() {
    let img = TestImage::rgba8_gradient(12, 10);
    let fmt = PixelFormat::RGBA8_SRGB;
    let decl = EncodeDeclaration::new(12, 10, fmt.clone());

    // Strided uneven strips via push_rows_in_place match one-shot decode.
    let mut enc = WholeFrameConfig::default()
        .job()
        .buffered_row_encoder(&decl)
        .unwrap();
    let active = 12 * 4;
    let stride = active + 33;
    let mut y = 0u32;
    for &step in &[1u32, 3, 2, 4] {
        let mut buf = AlignedSamples::zeroed_bytes(stride * step as usize).unwrap();
        buf.as_bytes_mut().fill(0xDE);
        let src = img.as_slice();
        for r in 0..step {
            let off = r as usize * stride;
            buf.as_bytes_mut()[off..off + active].copy_from_slice(&src.row(y + r)[..active]);
        }
        let view = PixelViewMut::new(buf.as_bytes_mut(), 12, step, stride, &fmt).unwrap();
        enc.push_rows_in_place(view).unwrap();
        y += step;
    }
    let out = enc.finish().unwrap();
    let decoded = ReferenceDecoderConfig
        .job()
        .decoder(Cow::Borrowed(out.data()), &[])
        .unwrap()
        .decode()
        .unwrap();
    for r in 0..10 {
        assert_eq!(decoded.pixels().row(r), img.as_slice().row(r));
    }

    // Overflow after full rows poisons finish().
    let mut enc2 = WholeFrameConfig::default()
        .job()
        .buffered_row_encoder(&decl)
        .unwrap();
    enc2.push_rows(img.as_slice()).unwrap();
    assert!(
        enc2.push_rows(img.as_slice().sub_rows(0, 1).unwrap())
            .is_err()
    );
    assert!(enc2.finish().is_err());
}

#[test]
fn row_encoder_contract_catches_every_mutant_fault() {
    let img = TestImage::rgba8_gradient(16, 12);
    for fault in [
        Fault::IgnoreRowStride,
        Fault::IgnoreRowDepth,
        Fault::IgnoreRowHdr,
        Fault::AllowRowWidthMismatch,
        Fault::AllowRowFormatMismatch,
        Fault::AllowRowOverflow,
        Fault::AllowRowUnderPush,
        Fault::RecoverAfterRowError,
        Fault::IgnoreRowMaxWidth,
        Fault::DropRowOrientation,
    ] {
        let res = check_row_encoder_contract(BuggyConfig::new(fault), ReferenceDecoderConfig, &img);
        assert!(
            res.is_err(),
            "check_row_encoder_contract failed to catch {fault:?}"
        );
    }
}

#[test]
fn animation_encoder_contract_catches_every_mutant_fault() {
    let frames = [
        TestImage::rgba8_gradient_seeded(12, 10, 0),
        TestImage::rgba8_gradient_seeded(12, 10, 50),
        TestImage::rgba8_gradient_seeded(12, 10, 100),
    ];
    for fault in [
        Fault::AllowEmptyAnimFinish,
        Fault::AllowDoubleBeginNone,
        Fault::AllowBeginAfterPush,
        Fault::AllowAnimUnderPushAtFinish,
        Fault::AllowAnimOverPush,
        Fault::AllowMismatchedFrameWithoutBegin,
        Fault::IgnoreAnimStride,
        Fault::IgnoreAnimCancel,
        Fault::IgnoreMaxFrames,
        Fault::DropAnimOrientation,
    ] {
        let res = check_animation_encoder_contract(
            BuggyConfig::new(fault),
            ReferenceDecoderConfig,
            &frames,
        );
        assert!(
            res.is_err(),
            "check_animation_encoder_contract failed to catch {fault:?}"
        );
    }
}
