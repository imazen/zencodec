//! Strict direct-write row sink behind [`DecodeOptions::decode_into`](super::DecodeOptions::decode_into)
//! and shared asymmetric alpha-admission logic for [`OutputRequest::Require`](crate::OutputRequest::Require).

use alloc::{boxed::Box, format, string::String};
use core::num::NonZeroU32;

use zenpixels::{AlphaMode, ChannelOrder, PixelFormat, PixelViewMut, SampleType};

use super::OperationError;
use crate::decode::{BatchMeta, DecodeRowSink, RowMetadata, RowStrip, SinkError, StripDimensions};
use crate::set::CodecSetError;

/// How an actual decoder output format satisfies an [`OutputRequest::Require`](crate::OutputRequest::Require)
/// or [`DecodeOptions::decode_into`](super::DecodeOptions::decode_into) destination format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RequiredAlphaAction {
    /// Identical `PixelFormat` — no relabeling or alpha fill needed.
    Exact,
    /// Actual is `AlphaMode::Opaque` on a full-packed alpha-last layout while requested is
    /// `Straight` or `Premultiplied`: if `all_opaque` is not proven, fill alpha to maximum
    /// in place (zero allocation), then relabel to requested.
    FillOpaqueThenRelabel,
    /// Actual is `AlphaMode::Straight` while requested is `AlphaMode::Opaque`: admit only
    /// when `SampleClaims::all_opaque` is proven on the delivered samples, then relabel.
    RequireAllOpaqueClaim,
}

/// Asymmetric alpha-mode admission rule shared across `resolve_output_request`,
/// `DecodeOptions::decode(Require)`, `CheckedDecoder`, and `DecodeOptions::decode_into`:
///
/// - Exact `PixelFormat` always matches.
/// - `Opaque` satisfies `Straight` or `Premultiplied` (when alpha can be verified/filled to max).
/// - `Straight` satisfies `Opaque` only when `SampleClaims::all_opaque` is proven.
/// - `Straight` and `Premultiplied` never substitute for each other.
pub(crate) fn admit_required_alpha(
    actual: &PixelFormat,
    want: &PixelFormat,
) -> Option<RequiredAlphaAction> {
    if actual == want {
        return Some(RequiredAlphaAction::Exact);
    }
    if actual.layout() != want.layout() || !want.layout().order().has_alpha_slot() {
        return None;
    }
    if &actual.color().clone().with_alpha(want.color().alpha()) != want.color() {
        return None;
    }
    match (actual.color().alpha(), want.color().alpha()) {
        (AlphaMode::Opaque, AlphaMode::Straight | AlphaMode::Premultiplied) => {
            if want.layout().packing().is_full()
                && alpha_is_last_channel(want.layout().order())
                && opaque_bytes(want.layout().sample()).is_some()
            {
                Some(RequiredAlphaAction::FillOpaqueThenRelabel)
            } else {
                None
            }
        }
        (AlphaMode::Straight, AlphaMode::Opaque) => {
            Some(RequiredAlphaAction::RequireAllOpaqueClaim)
        }
        _ => None,
    }
}

/// Explicit allow-list of alpha-last `ChannelOrder`s so future alpha-first orders
/// can never have the wrong channel overwritten by in-place alpha fill.
fn alpha_is_last_channel(order: ChannelOrder) -> bool {
    matches!(
        order,
        ChannelOrder::GrayAlpha
            | ChannelOrder::Rgba
            | ChannelOrder::Bgra
            | ChannelOrder::OklabA
            | ChannelOrder::Cmyka
            | ChannelOrder::CmykaInverted
            | ChannelOrder::XyzA
            | ChannelOrder::Perceptual4
    )
}

fn opaque_bytes(sample: SampleType) -> Option<([u8; 4], usize)> {
    Some(match sample {
        SampleType::U8 => ([0xFF; 4], 1),
        SampleType::U16 => ([0xFF; 4], 2),
        SampleType::F16 => {
            let b = 0x3C00u16.to_ne_bytes();
            ([b[0], b[1], 0, 0], 2)
        }
        SampleType::F32 => (1.0f32.to_ne_bytes(), 4),
        _ => return None,
    })
}

pub(super) struct ViewSink<'v, 'p> {
    dst: PixelViewMut<'v>,
    pulse: &'p dyn crate::Pulse,
    want: PixelFormat,
    actual: Option<PixelFormat>,
    mode: RequiredAlphaAction,
    next_y: u32,
    finished: bool,
    all_opaque: bool,
    metadata: Option<RowMetadata>,
    error: Option<OperationError>,
}

impl<'v, 'p> ViewSink<'v, 'p> {
    pub(super) fn new(dst: PixelViewMut<'v>, pulse: &'p dyn crate::Pulse) -> Self {
        let want = dst.format().clone();
        Self {
            dst,
            pulse,
            want,
            actual: None,
            mode: RequiredAlphaAction::Exact,
            next_y: 0,
            finished: false,
            all_opaque: true,
            metadata: None,
            error: None,
        }
    }

    /// Codecs may stringify sink errors, so retain the typed `OperationError` here.
    fn fail(&mut self, err: OperationError) -> SinkError {
        let msg = format!("{err}");
        self.error.get_or_insert(err);
        msg.into()
    }

    fn contract(&mut self, msg: String) -> SinkError {
        let boxed: SinkError = msg.into();
        self.fail(OperationError::Codec(CodecSetError::Codec(boxed)))
    }

    fn mismatch(&mut self, actual: &PixelFormat) -> SinkError {
        let requested = Box::new(self.want.clone());
        self.fail(OperationError::OutputPixelFormat {
            requested,
            actual: Box::new(actual.clone()),
        })
    }

    pub(super) fn take_error(&mut self) -> Option<OperationError> {
        self.error.take()
    }

    pub(super) fn into_metadata(self) -> Result<RowMetadata, OperationError> {
        if !self.finished {
            return Err(OperationError::Codec(CodecSetError::Codec(
                "decoder returned success without delivering every row and calling finish".into(),
            )));
        }
        Ok(self.metadata.unwrap_or_default())
    }

    fn lend(
        &mut self,
        y: u32,
        w: u32,
        h: u32,
        format: &PixelFormat,
        meta: &RowMetadata,
    ) -> Result<PixelViewMut<'_>, SinkError> {
        if let Err(reason) = self.pulse.check() {
            return Err(self.fail(OperationError::Stopped(reason)));
        }
        if self.actual.as_ref() != Some(format) || self.finished {
            return Err(self.mismatch(format));
        }
        if w != self.dst.width() || h == 0 || y != self.next_y || h > self.dst.height() - y {
            let expected_y = self.next_y;
            return Err(self.contract(format!(
                "decoder requested rows {y}+{h} at width {w}; expected row {expected_y}"
            )));
        }
        if self.mode == RequiredAlphaAction::RequireAllOpaqueClaim && !meta.claims.all_opaque {
            return Err(self.mismatch(format));
        }
        self.all_opaque &= meta.claims.all_opaque;
        match &mut self.metadata {
            None => self.metadata = Some(meta.clone()),
            Some(existing) => {
                if let Err(e) = existing.merge(meta) {
                    let msg = format!("{e}");
                    return Err(self.contract(msg));
                }
            }
        }
        self.next_y += h;
        Ok(self.dst.sub_rows_mut(y, h)?.with_format(format.clone())?)
    }
}

impl DecodeRowSink for ViewSink<'_, '_> {
    fn begin(&mut self, w: u32, h: u32, format: PixelFormat) -> Result<(), SinkError> {
        if let Err(reason) = self.pulse.check() {
            return Err(self.fail(OperationError::Stopped(reason)));
        }
        if self.actual.is_some() {
            return Err(self.contract("decoder called begin twice".into()));
        }
        let expected = (self.dst.width(), self.dst.height());
        if (w, h) != expected {
            return Err(self.fail(OperationError::OutputDimensions {
                expected,
                actual: (w, h),
            }));
        }
        match admit_required_alpha(&format, &self.want) {
            Some(mode) => {
                self.mode = mode;
                self.actual = Some(format);
                Ok(())
            }
            None => Err(self.mismatch(&format)),
        }
    }

    fn prefers_direct_write(&self) -> bool {
        true
    }

    fn max_buffer_rows(&self) -> NonZeroU32 {
        if self.dst.is_banded() {
            NonZeroU32::new(self.dst.height().saturating_sub(1)).unwrap_or(NonZeroU32::MIN)
        } else {
            NonZeroU32::MAX
        }
    }

    fn provide_next_buffer(
        &mut self,
        strip: RowStrip,
        format: &PixelFormat,
    ) -> Result<PixelViewMut<'_>, SinkError> {
        self.lend(
            strip.y,
            strip.width,
            strip.height,
            format,
            &RowMetadata::default(),
        )
    }

    fn provide_buffer_with_metadata(
        &mut self,
        meta: BatchMeta,
        size: StripDimensions,
        format: &PixelFormat,
        metadata: &RowMetadata,
    ) -> Result<PixelViewMut<'_>, SinkError> {
        if !meta.is_final {
            return Err(self.contract("decoder sent provisional rows to direct-write sink".into()));
        }
        self.lend(meta.y, size.width, size.height, format, metadata)
    }

    fn finish(&mut self) -> Result<(), SinkError> {
        if self.next_y != self.dst.height() {
            let delivered = self.next_y;
            let expected = self.dst.height();
            return Err(self.contract(format!(
                "decoder finished after {delivered} of {expected} rows"
            )));
        }
        if self.mode == RequiredAlphaAction::FillOpaqueThenRelabel
            && !self.all_opaque
            && let Some((max, n)) = opaque_bytes(self.want.layout().sample())
        {
            let bpp = self.want.layout().bytes_per_pixel();
            for row in self.dst.rows_mut() {
                for px in row.chunks_exact_mut(bpp) {
                    px[bpp - n..].copy_from_slice(&max[..n]);
                }
            }
            self.all_opaque = true;
            self.metadata
                .get_or_insert_with(RowMetadata::default)
                .claims
                .all_opaque = true;
        }
        self.finished = true;
        Ok(())
    }
}
