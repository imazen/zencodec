//! Executing witness: ask policy before materializing destination/scratch.
//! Integer strip kernels remain test-only; float uses the shared planar reconstructor.
use crate::planar_conversion_tests::{
    Refusal, SitingChoice, conversion_facts, mapped_plane, row_is_canonical, widen,
};
use enough::Stop;
use std::{error::Error, fmt, sync::Arc};
use zenavif::yuv_convert::*;
use zencodec::{
    At, CodecError,
    frame::{Frame, MappedPlanes},
    image::{ImageGeometry, ImageInterpretation, ImageOutput, OutputError, PackedImageOwner},
    operation::{
        BoundPolicy, FrameConversionOffer, FrameRoute, FrameRouteOffer, FrameRouteState,
        FrameSummary, OperationPolicy, OperationReport, Outcome, PolicySet, resolve_frame_route,
    },
    plane::PlaneView,
    storage::{BudgetError, PreparedStorage, SharedStorage, StorageBudget},
};
use zenpixels::{
    Cicp, ColorSpace, Orientation, PixelFormat, PixelRect, PixelView, PixelViewMut, PlanarView,
    SampleLayout, SampleType, SignalRange,
    sample::{ChromaSiting, ChromaSubsampling, SampleEncoding},
};
use zenpixels_convert::planar::{PlanarReconstructionOptions, reconstruct_planar_into_with_pulse};

static FLOAT_SRGB: PixelFormat = PixelFormat::new_const(SampleLayout::RGBF32, ColorSpace::SRGB);
static RGB16_SRGB: PixelFormat = PixelFormat::RGB16_SRGB;

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unsupported native planar conversion: {self:?}")
    }
}
impl Error for Refusal {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Prepare,
    Policy,
    Allocate,
    Execute,
    Adopt,
}

struct Failure {
    stage: Stage,
    report: Box<OperationReport>,
    cause: Box<dyn Error + Send + Sync>,
}
impl fmt::Debug for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConversionFailure")
            .field("stage", &self.stage)
            .field("report", &self.report)
            .finish_non_exhaustive()
    }
}
impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "image conversion failed at {:?}", self.stage)
    }
}
impl Error for Failure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.cause.as_ref())
    }
}
#[track_caller]
fn failed(
    stage: Stage,
    report: &OperationReport,
    cause: impl Error + Send + Sync + 'static,
) -> At<Failure> {
    At::wrap(Failure {
        stage,
        report: Box::new(report.clone()),
        cause: Box::new(cause),
    })
    .at()
}
fn check(
    stop: &dyn zencodec::Pulse,
    stage: Stage,
    report: &OperationReport,
) -> Result<(), At<Failure>> {
    stop.check().map_err(|reason| {
        failed(
            stage,
            report,
            At::wrap(CodecError::new(None, reason.into())),
        )
    })
}

struct Owner<T> {
    data: SharedStorage<[T; 3]>,
    format: &'static PixelFormat,
    width: u32,
    height: u32,
    stride: usize,
}
impl<T: bytemuck::Pod + Send + Sync> PackedImageOwner for Owner<T> {
    fn pixels(&self) -> Result<PixelView<'_>, At<OutputError>> {
        PixelView::new(
            bytemuck::cast_slice(self.data.as_slice()),
            self.width,
            self.height,
            self.stride * core::mem::size_of::<[T; 3]>(),
            self.format,
        )
        .map_err(|e| {
            At::wrap(OutputError::Mapping(zencodec::frame::MapError::Backend(
                Box::new(e),
            )))
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Rgb16,
    RgbF32,
}
// Keep the retained conversion plan inline: boxing would add an allocation
// outside the prepared-storage admission exercised by this harness.
#[expect(
    clippy::large_enum_variant,
    reason = "retained plans stay allocation-free"
)]
enum OutputStorage<'a> {
    Integer {
        destination: PreparedStorage<[u16; 3]>,
        scratch: PreparedStorage<u64>,
        scratch_bytes: usize,
    },
    Float {
        destination: PreparedStorage<[f32; 3]>,
        full_scratch: Option<PreparedStorage<[f32; 3]>>,
        planar: PlanarView<'a>,
        options: PlanarReconstructionOptions,
    },
}

/// Holds the exact mapping, destination reservation and kernel selection.
/// No destination payload exists during policy; allocation can still fail.
struct Prepared<'a> {
    frame: &'a Frame,
    planes: [PlaneView<'a>; 3],
    encoding: SampleEncoding,
    output: OutputStorage<'a>,
    stride: usize,
    geometry: ImageGeometry,
    offer: FrameRouteOffer,
}
impl<'a> Prepared<'a> {
    fn new(
        frame: &'a Frame,
        mapped: &'a dyn MappedPlanes,
        pool: &StorageBudget,
        target: Target,
        stop: &dyn zencodec::Pulse,
    ) -> Result<Self, At<Failure>> {
        let report = OperationReport::default();
        let fail = |e| failed(Stage::Prepare, &report, e);
        check(stop, Stage::Prepare, &report)?;
        let facts = conversion_facts(frame, SitingChoice::AssumeCenterIfUnknown).map_err(fail)?;
        let info = frame.interpretation();
        let geometry = info.geometry;
        let crop = geometry.crop;
        let encoding = info
            .uniform_code_encoding()
            .ok_or_else(|| fail(Refusal::Encoding))?;
        if mapped.plane_count() != 3 {
            return Err(fail(Refusal::Mapping));
        }
        let mut planes = [None; 3];
        for (i, slot) in planes.iter_mut().enumerate() {
            let dimensions = info
                .layout
                .plane_dimensions(i, geometry.coded_width, geometry.coded_height)
                .ok_or_else(|| fail(Refusal::Interpretation))?;
            let plane = mapped_plane(mapped, i, dimensions, encoding).map_err(fail)?;
            for row in 0..plane.height() as usize {
                check(stop, Stage::Prepare, &report)?;
                if !row_is_canonical(plane, row, encoding).map_err(fail)? {
                    return Err(fail(Refusal::Sample));
                }
            }
            *slot = Some(plane);
        }
        let planes = planes.map(Option::unwrap);
        let overflow = || failed(Stage::Prepare, &report, BudgetError::SizeOverflow);
        let stride = (crop.width as usize).checked_add(5).ok_or_else(overflow)?;
        let count = stride
            .checked_mul(crop.height as usize)
            .ok_or_else(overflow)?;
        let is_full_crop =
            crop == PixelRect::new(0, 0, geometry.coded_width, geometry.coded_height);
        let (output, admitted_bytes) = match target {
            Target::Rgb16 => {
                let scratch_bytes = (geometry.coded_width as usize)
                    .checked_mul(3 * encoding.storage().byte_size())
                    .ok_or_else(overflow)?;
                let destination = pool
                    .prepare_filled(count, [0xdead; 3])
                    .map_err(|e| failed(Stage::Prepare, &report, e))?;
                let scratch = pool
                    .prepare_filled(scratch_bytes.div_ceil(8), 0u64)
                    .map_err(|e| failed(Stage::Prepare, &report, e))?;
                let bytes = destination
                    .reserved_bytes()
                    .checked_add(scratch.reserved_bytes())
                    .ok_or_else(overflow)?;
                (
                    OutputStorage::Integer {
                        destination,
                        scratch,
                        scratch_bytes,
                    },
                    bytes,
                )
            }
            Target::RgbF32 => {
                let destination = pool
                    .prepare_filled(count, [f32::from_bits(0x7fc1_2345); 3])
                    .map_err(|e| failed(Stage::Prepare, &report, e))?;
                let full_scratch = if is_full_crop {
                    None
                } else {
                    let full_count = (geometry.coded_width as usize)
                        .checked_mul(geometry.coded_height as usize)
                        .ok_or_else(overflow)?;
                    Some(
                        pool.prepare_filled(full_count, [f32::from_bits(0x7fc1_2345); 3])
                            .map_err(|e| failed(Stage::Prepare, &report, e))?,
                    )
                };
                let bytes = destination
                    .reserved_bytes()
                    .checked_add(
                        full_scratch
                            .as_ref()
                            .map_or(0, PreparedStorage::reserved_bytes),
                    )
                    .ok_or_else(overflow)?;
                if !matches!(
                    info.layout.subsampling(),
                    ChromaSubsampling::Yuv444
                        | ChromaSubsampling::Yuv422
                        | ChromaSubsampling::Yuv420
                ) {
                    return Err(failed(Stage::Prepare, &report, Refusal::Interpretation));
                }
                let cicp = info.color.resolved.unwrap();
                let planar = PlanarView::new_with_crop_origin(
                    geometry.coded_width,
                    geometry.coded_height,
                    (0, 0),
                    info.layout.siting(),
                    &planes,
                )
                .map_err(|e| failed(Stage::Prepare, &report, e))?
                .with_color(ColorSpace::SRGB)
                .with_matrix_coefficients(cicp.matrix())
                .with_range_override(if cicp.full_range {
                    SignalRange::Full
                } else {
                    SignalRange::Narrow
                });
                let options = PlanarReconstructionOptions::bilinear()
                    .with_unknown_siting_fallback(ChromaSiting::Center);
                (
                    OutputStorage::Float {
                        destination,
                        full_scratch,
                        planar,
                        options,
                    },
                    bytes,
                )
            }
        };
        let mut conv = FrameConversionOffer::new(FrameSummary::new(info, frame.timing()));
        conv.assumed_chroma_siting = facts.assumed_center.then_some(ChromaSiting::Center);
        // The float recipe has no saturation; it leaves transfer/primaries
        // unchanged. It does not establish HDR rendering or exact precision.
        conv.preserves_extended_range = target == Target::RgbF32;
        conv.admitted_bytes = admitted_bytes;
        let mut offer = FrameRouteOffer::new(FrameRoute::Continue);
        offer.fidelity = Some(zencodec::encode::Fidelity::Lossless);
        offer.conversion = Some(conv);
        let image_geometry = ImageGeometry {
            canvas_width: geometry.coded_width,
            canvas_height: geometry.coded_height,
            region: crop,
        };
        Ok(Self {
            frame,
            planes,
            encoding,
            output,
            stride,
            geometry: image_geometry,
            offer,
        })
    }

    fn run<R: OperationPolicy + ?Sized>(
        self,
        resolver: &mut R,
        preset: PolicySet,
        stop: &dyn zencodec::Pulse,
    ) -> Result<Outcome<ImageOutput>, At<Failure>> {
        let mut report = OperationReport::default();
        let mut bound = BoundPolicy::new(preset, |q: zencodec::operation::Question<'_>| {
            resolver.decide(q)
        });
        match resolve_frame_route(
            self.frame.interpretation(),
            self.frame.timing(),
            FrameRouteState::default(),
            &[self.offer],
            &mut bound,
            Some(stop),
        ) {
            Ok((index, record)) => {
                assert_eq!(index, 0);
                report.record(record);
            }
            Err(error) => {
                report.record(error.error().record());
                return Err(failed(Stage::Policy, &report, error));
            }
        }
        check(stop, Stage::Allocate, &report)?;
        let mut interp = ImageInterpretation::packed(self.geometry, Orientation::Identity);
        interp.timing = Some(self.frame.timing());
        let image = match self.output {
            OutputStorage::Integer {
                destination,
                scratch,
                scratch_bytes,
            } => {
                let mut data = destination
                    .allocate()
                    .map_err(|e| failed(Stage::Allocate, &report, e))?;
                let mut scratch = scratch
                    .allocate()
                    .map_err(|e| failed(Stage::Allocate, &report, e))?;
                let scratch_bytes =
                    &mut bytemuck::cast_slice_mut::<u64, u8>(scratch.as_mut_slice())
                        [..scratch_bytes];
                let info = self.frame.interpretation();
                let crop = info.geometry.crop;
                let width = info.geometry.coded_width as usize;
                let height = info.geometry.coded_height as usize;
                let bits = self.encoding.code_bits();
                let range = if info.color.resolved.unwrap().full_range {
                    YuvRange::Full
                } else {
                    YuvRange::Limited
                };
                if bits == 8 {
                    if self
                        .planes
                        .iter()
                        .any(|p| p.format().sample() != SampleType::U8)
                    {
                        return Err(failed(Stage::Execute, &report, Refusal::Mapping));
                    }
                    let [(y, ys), (u, us), (v, vs)] = [
                        self.planes[0]
                            .as_strided()
                            .ok_or_else(|| failed(Stage::Execute, &report, Refusal::Mapping))?,
                        self.planes[1]
                            .as_strided()
                            .ok_or_else(|| failed(Stage::Execute, &report, Refusal::Mapping))?,
                        self.planes[2]
                            .as_strided()
                            .ok_or_else(|| failed(Stage::Execute, &report, Refusal::Mapping))?,
                    ];
                    let scratch = bytemuck::cast_slice_mut(scratch_bytes);
                    for row in 0..crop.height as usize {
                        check(stop, Stage::Execute, &report)?;
                        let start = row + crop.y as usize;
                        match info.layout.subsampling() {
                            ChromaSubsampling::Yuv420 => yuv420_to_rgb8_strip(
                                y,
                                ys,
                                u,
                                us,
                                v,
                                vs,
                                width,
                                height,
                                start,
                                1,
                                range,
                                YuvMatrix::Bt709,
                                scratch,
                            ),
                            ChromaSubsampling::Yuv422 => yuv422_to_rgb8_strip(
                                y,
                                ys,
                                u,
                                us,
                                v,
                                vs,
                                width,
                                start,
                                1,
                                range,
                                YuvMatrix::Bt709,
                                scratch,
                            ),
                            ChromaSubsampling::Yuv444 => yuv444_to_rgb8_strip(
                                y,
                                ys,
                                u,
                                us,
                                v,
                                vs,
                                width,
                                start,
                                1,
                                range,
                                YuvMatrix::Bt709,
                                scratch,
                            ),
                            _ => unreachable!(),
                        }
                        for (out, pixel) in data.as_mut_slice()[row * self.stride..]
                            [..crop.width as usize]
                            .iter_mut()
                            .zip(&scratch[crop.x as usize..][..crop.width as usize])
                        {
                            *out = [
                                widen(pixel.r, bits),
                                widen(pixel.g, bits),
                                widen(pixel.b, bits),
                            ];
                        }
                    }
                } else {
                    let [(yb, ybs), (ub, ubs), (vb, vbs)] = [
                        self.planes[0]
                            .as_strided()
                            .ok_or_else(|| failed(Stage::Execute, &report, Refusal::Mapping))?,
                        self.planes[1]
                            .as_strided()
                            .ok_or_else(|| failed(Stage::Execute, &report, Refusal::Mapping))?,
                        self.planes[2]
                            .as_strided()
                            .ok_or_else(|| failed(Stage::Execute, &report, Refusal::Mapping))?,
                    ];
                    if self
                        .planes
                        .iter()
                        .any(|p| p.format().sample() != SampleType::U16)
                        || !ybs.is_multiple_of(2)
                        || !ubs.is_multiple_of(2)
                        || !vbs.is_multiple_of(2)
                    {
                        return Err(failed(Stage::Execute, &report, Refusal::Mapping));
                    }
                    let [ys, us, vs] = [ybs / 2, ubs / 2, vbs / 2];
                    let y: &[u16] = bytemuck::try_cast_slice(yb)
                        .map_err(|_| failed(Stage::Execute, &report, Refusal::Mapping))?;
                    let u: &[u16] = bytemuck::try_cast_slice(ub)
                        .map_err(|_| failed(Stage::Execute, &report, Refusal::Mapping))?;
                    let v: &[u16] = bytemuck::try_cast_slice(vb)
                        .map_err(|_| failed(Stage::Execute, &report, Refusal::Mapping))?;
                    let scratch = bytemuck::cast_slice_mut(scratch_bytes);
                    for row in 0..crop.height as usize {
                        check(stop, Stage::Execute, &report)?;
                        let start = row + crop.y as usize;
                        match info.layout.subsampling() {
                            ChromaSubsampling::Yuv420 => yuv420_to_rgb16_strip(
                                y,
                                ys,
                                u,
                                us,
                                v,
                                vs,
                                width,
                                height,
                                start,
                                1,
                                range,
                                YuvMatrix::Bt709,
                                bits,
                                scratch,
                            ),
                            ChromaSubsampling::Yuv422 => yuv422_to_rgb16_strip(
                                y,
                                ys,
                                u,
                                us,
                                v,
                                vs,
                                width,
                                start,
                                1,
                                range,
                                YuvMatrix::Bt709,
                                bits,
                                scratch,
                            ),
                            ChromaSubsampling::Yuv444 => yuv444_to_rgb16_strip(
                                y,
                                ys,
                                u,
                                us,
                                v,
                                vs,
                                width,
                                start,
                                1,
                                range,
                                YuvMatrix::Bt709,
                                bits,
                                scratch,
                            ),
                            _ => unreachable!(),
                        }
                        for (out, pixel) in data.as_mut_slice()[row * self.stride..]
                            [..crop.width as usize]
                            .iter_mut()
                            .zip(&scratch[crop.x as usize..][..crop.width as usize])
                        {
                            *out = [
                                widen(pixel.r, bits),
                                widen(pixel.g, bits),
                                widen(pixel.b, bits),
                            ];
                        }
                    }
                }
                check(stop, Stage::Adopt, &report)?;
                let owner = Owner {
                    data: data.freeze(),
                    format: &RGB16_SRGB,
                    width: crop.width,
                    height: crop.height,
                    stride: self.stride,
                };
                ImageOutput::from_packed_owner(owner, Vec::new(), interp)
                    .map_err(|e| failed(Stage::Adopt, &report, e))?
            }
            OutputStorage::Float {
                destination,
                full_scratch,
                planar,
                options,
            } => {
                let mut data = destination
                    .allocate()
                    .map_err(|e| failed(Stage::Allocate, &report, e))?;
                let geometry = self.frame.interpretation().geometry;
                let crop = geometry.crop;
                if let Some(full_scratch) = full_scratch {
                    let mut full = full_scratch
                        .allocate()
                        .map_err(|e| failed(Stage::Allocate, &report, e))?;
                    let full_w = geometry.coded_width;
                    let full_h = geometry.coded_height;
                    let mut dst = PixelViewMut::new(
                        bytemuck::cast_slice_mut(full.as_mut_slice()),
                        full_w,
                        full_h,
                        full_w as usize * 12,
                        &FLOAT_SRGB,
                    )
                    .map_err(|e| failed(Stage::Execute, &report, e))?;
                    reconstruct_planar_into_with_pulse(&planar, &mut dst, &options, Some(stop))
                        .map_err(|e| {
                            if let zenpixels_convert::ConvertError::Cancelled(reason) = e.error() {
                                failed(
                                    Stage::Execute,
                                    &report,
                                    At::wrap(CodecError::new(None, (*reason).into())),
                                )
                            } else {
                                failed(Stage::Execute, &report, e)
                            }
                        })?;
                    for row in 0..crop.height as usize {
                        check(stop, Stage::Execute, &report)?;
                        let src_row = &full.as_slice()
                            [(crop.y as usize + row) * full_w as usize + crop.x as usize..]
                            [..crop.width as usize];
                        data.as_mut_slice()[row * self.stride..][..crop.width as usize]
                            .copy_from_slice(src_row);
                    }
                } else {
                    let mut dst = PixelViewMut::new(
                        bytemuck::cast_slice_mut(data.as_mut_slice()),
                        crop.width,
                        crop.height,
                        self.stride * 12,
                        &FLOAT_SRGB,
                    )
                    .map_err(|e| failed(Stage::Execute, &report, e))?;
                    reconstruct_planar_into_with_pulse(&planar, &mut dst, &options, Some(stop))
                        .map_err(|e| {
                            if let zenpixels_convert::ConvertError::Cancelled(reason) = e.error() {
                                failed(
                                    Stage::Execute,
                                    &report,
                                    At::wrap(CodecError::new(None, (*reason).into())),
                                )
                            } else {
                                failed(Stage::Execute, &report, e)
                            }
                        })?;
                }
                check(stop, Stage::Adopt, &report)?;
                let owner = Owner {
                    data: data.freeze(),
                    format: &FLOAT_SRGB,
                    width: crop.width,
                    height: crop.height,
                    stride: self.stride,
                };
                ImageOutput::from_packed_owner(owner, Vec::new(), interp)
                    .map_err(|e| failed(Stage::Adopt, &report, e))?
            }
        };
        Ok(Outcome::from_parts(image, report))
    }
}

fn convert<R: OperationPolicy + ?Sized>(
    frame: Frame,
    pool: &StorageBudget,
    resolver: &mut R,
    preset: PolicySet,
    stop: &dyn zencodec::Pulse,
) -> Result<Outcome<ImageOutput>, At<Failure>> {
    convert_target(frame, pool, resolver, preset, Target::Rgb16, stop)
}

fn convert_target<R: OperationPolicy + ?Sized>(
    frame: Frame,
    pool: &StorageBudget,
    resolver: &mut R,
    preset: PolicySet,
    target: Target,
    stop: &dyn zencodec::Pulse,
) -> Result<Outcome<ImageOutput>, At<Failure>> {
    check(stop, Stage::Prepare, &OperationReport::default())?;
    let map = frame
        .map()
        .map_err(|e| failed(Stage::Prepare, &OperationReport::default(), e))?;
    Prepared::new(&frame, map.as_ref(), pool, target, stop)?.run(resolver, preset, stop)
}

/// Called for every native matrix case, comparing actual selected output to
/// whole-picture conversion after native sample parity with the independent decoder.
pub(super) fn qualify(native: &Frame, expected: &[[u16; 3]]) {
    use std::{cell::Cell, convert::Infallible};
    use zencodec::operation::{Decision, Question, Selection};
    let crop = native.interpretation().geometry.crop;
    let bytes = (crop.width as usize + 5) * crop.height as usize * 6;
    let pool = StorageBudget::new(
        bytes + native.interpretation().geometry.coded_width as usize * 6 + 7,
        2,
    );
    let calls = Cell::new(0);
    let result = convert(
        native.clone(),
        &pool,
        &mut |q: Question<'_>| -> Result<Decision, At<Infallible>> {
            let Question::FrameRoute {
                interpretation,
                facts,
                choices,
            } = q
            else {
                panic!()
            };
            assert!(core::ptr::eq(
                interpretation,
                native.interpretation().as_ref()
            ));
            assert_eq!(
                facts.input.encoding,
                Some(native.interpretation().uniform_code_encoding().unwrap())
            );
            let offer = choices.first().unwrap().value();
            let conv = offer.conversion.unwrap();
            assert_eq!(conv.admitted_bytes, pool.reserved_bytes());
            assert_eq!(pool.reserved_objects(), 2);
            assert!(!conv.preserves_extended_range);
            assert_eq!(offer.workspace_upper_bound, None);
            calls.set(calls.get() + 1);
            Ok(Decision::UsePreset)
        },
        PolicySet::new().allow_assumed_chroma_siting(true),
        &zencodec::how_far::NoPulse,
    )
    .unwrap();
    assert_eq!(calls.get(), 1);
    assert!(matches!(
        result.report().decisions().next().unwrap().selected,
        Some(Selection::FrameRoute(_))
    ));
    assert_eq!(result.report().decisions().count(), 1);
    assert_eq!(pool.reserved_bytes(), bytes);
    assert_eq!(pool.reserved_objects(), 1);
    result
        .with_pixels(|p| {
            assert_eq!(p.format(), &RGB16_SRGB);
            for row in 0..crop.height as usize {
                assert_eq!(
                    p.row(row as u32),
                    bytemuck::cast_slice(
                        &expected[(row + crop.y as usize)
                            * native.interpretation().geometry.coded_width as usize
                            + crop.x as usize..][..crop.width as usize]
                    )
                );
            }
        })
        .unwrap();
    let retained = result.output().clone();
    drop(result);
    assert_eq!(pool.reserved_bytes(), bytes);
    drop(retained);
    assert_eq!((pool.reserved_bytes(), pool.reserved_objects()), (0, 0));
}

/// Actual unclipped float output through the same retained-route callback.
pub(super) fn float_pixels(native: &Frame) -> Vec<[f32; 3]> {
    float_pixels_with_processing(native).0
}

pub(super) fn float_pixels_with_processing(
    native: &Frame,
) -> (Vec<[f32; 3]>, crate::float_processing::Measurements) {
    use std::{cell::Cell, convert::Infallible};
    use zencodec::operation::{Decision, Question, Selection};
    let geometry = native.interpretation().geometry;
    let crop = geometry.crop;
    let is_full_crop = crop == PixelRect::new(0, 0, geometry.coded_width, geometry.coded_height);
    let bytes = (crop.width as usize + 5) * crop.height as usize * 12;
    let full_bytes = if is_full_crop {
        0
    } else {
        geometry.coded_width as usize * geometry.coded_height as usize * 12
    };
    let expected_objects = if is_full_crop { 1 } else { 2 };
    let pool = StorageBudget::new(bytes + full_bytes, expected_objects);
    let calls = Cell::new(0);
    let result = convert_target(
        native.clone(),
        &pool,
        &mut |q: Question<'_>| -> Result<Decision, At<Infallible>> {
            let Question::FrameRoute { choices, .. } = q else {
                panic!()
            };
            let conv = choices.first().unwrap().value().conversion.unwrap();
            assert!(conv.preserves_extended_range);
            assert_eq!(conv.admitted_bytes, bytes + full_bytes);
            assert_eq!(pool.reserved_bytes(), bytes + full_bytes);
            assert_eq!(pool.reserved_objects(), expected_objects);
            calls.set(calls.get() + 1);
            Ok(Decision::UsePreset)
        },
        PolicySet::new()
            .allow_assumed_chroma_siting(true)
            .require_extended_range(true),
        Target::RgbF32,
        &zencodec::how_far::NoPulse,
    )
    .unwrap();
    assert_eq!(calls.get(), 1);
    assert_eq!(result.report().decisions().count(), 1);
    let Some(Selection::FrameRoute(offer)) = result.report().decisions().next().unwrap().selected
    else {
        panic!()
    };
    assert!(offer.conversion.unwrap().preserves_extended_range);
    assert_eq!(result.interpretation().timing, Some(native.timing()));
    let processing = crate::float_processing::qualify_output(result.output());
    let output = result
        .with_pixels(|p| {
            assert_eq!(p.format(), &FLOAT_SRGB);
            assert_eq!(p.format().color().project_cicp().ok(), Some(Cicp::SRGB));
            let samples = (0..crop.height)
                .flat_map(|row| {
                    bytemuck::cast_slice::<u8, [f32; 3]>(p.row(row))
                        .iter()
                        .copied()
                })
                .collect::<Vec<_>>();
            (samples, processing)
        })
        .unwrap();
    let retained = result.output().clone();
    drop(result);
    assert_eq!((pool.reserved_bytes(), pool.reserved_objects()), (bytes, 1));
    drop(retained);
    assert_eq!((pool.reserved_bytes(), pool.reserved_objects()), (0, 0));
    output
}

pub(super) fn qualify_float(native: &Frame, expected: &[[f32; 3]]) {
    let actual = float_pixels(native);
    let crop = native.interpretation().geometry.crop;
    for y in 0..crop.height as usize {
        let wanted = &expected[(y + crop.y as usize)
            * native.interpretation().geometry.coded_width as usize
            + crop.x as usize..][..crop.width as usize];
        let actual = &actual[y * crop.width as usize..][..crop.width as usize];
        assert_eq!(
            bytemuck::cast_slice::<_, u8>(actual),
            bytemuck::cast_slice::<_, u8>(wanted),
            "float crop/row partition must be bit-identical to the full frame"
        );
    }
}

pub(super) fn reject_declared_siting(native: &Frame) {
    for target in [Target::Rgb16, Target::RgbF32] {
        let pool = StorageBudget::new(32_768, 2);
        let error = convert_target(
            native.clone(),
            &pool,
            &mut |_: zencodec::operation::Question<'_>| -> Result<_, At<std::convert::Infallible>> {
                panic!("unsupported signaled siting must not reach policy")
            },
            PolicySet::new().allow_assumed_chroma_siting(true),
            target,
            &zencodec::how_far::NoPulse,
        )
        .unwrap_err();
        assert_eq!(error.error().stage, Stage::Prepare);
        assert_eq!(
            zencodec::find_cause::<Refusal>(&error),
            Some(&Refusal::Siting)
        );
        assert_eq!((pool.reserved_bytes(), pool.reserved_objects()), (0, 0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures;
    use enough::StopReason;
    use std::{
        cell::Cell,
        convert::Infallible,
        sync::atomic::{AtomicUsize, Ordering},
    };
    use zencodec::how_far::NoPulse;
    use zencodec::operation::{ChoiceId, Decision, DecisionCode, MetadataTransfer, Question};
    use zencodec_media::session::VideoDecoder;

    fn native() -> Frame {
        let settings = fixtures::settings(10, ChromaSubsampling::Yuv420, false)
            .with_color(Cicp::new(1, 13, 1, false));
        let input = fixtures::frame(&settings, 0);
        let (config, packets) = fixtures::encode(settings, &[input]);
        let mut settings = rav1d_safe::Settings::default();
        settings.threads = 1;
        let mut decoder = zenavif::media::Av1VideoDecoder::with_settings(settings).unwrap();
        let mut frames = fixtures::decode(&mut decoder, &config, &packets, Some(&NoPulse)).unwrap();
        decoder.reset(Some(&NoPulse)).unwrap();
        frames.remove(0)
    }
    fn preset(_: Question<'_>) -> Result<Decision, At<Infallible>> {
        Ok(Decision::UsePreset)
    }

    #[test]
    fn planar_prepared_policy_refuses_unproven_requirements_and_releases_reservations() {
        let frame = native();
        for policy in [
            PolicySet::new(),
            PolicySet::new()
                .allow_assumed_chroma_siting(true)
                .require_extended_range(true),
            PolicySet::new()
                .allow_assumed_chroma_siting(true)
                .with_workspace_limit(u64::MAX),
            PolicySet::new().require_metadata(MetadataTransfer::DiscardDescriptive),
            PolicySet::new().allow_opaque_profiles(false),
        ] {
            let pool = StorageBudget::new(32_768, 2);
            let error = convert(frame.clone(), &pool, &mut preset, policy, &NoPulse).unwrap_err();
            assert_eq!(error.error().stage, Stage::Policy);
            let record = error.error().report.decisions().next().unwrap();
            assert_eq!(record.code, DecisionCode::Declined);
            // Mandatory requirements refuse before delegation.
            assert_eq!(record.used_preset, record.unmet_requirements.is_empty());
            assert_eq!(record.admitted, u8::from(record.used_preset));
            assert!(record.selected.is_none());
            assert_eq!((pool.reserved_bytes(), pool.reserved_objects()), (0, 0));
        }
        // Partial preparation releases the already-admitted destination.
        let pool = StorageBudget::new(32_768, 1);
        let error = convert(frame, &pool, &mut preset, PolicySet::new(), &NoPulse).unwrap_err();
        assert_eq!(error.error().stage, Stage::Prepare);
        assert!(matches!(
            zencodec::find_cause::<BudgetError>(&error),
            Some(BudgetError::Objects { .. })
        ));
        assert_eq!((pool.reserved_bytes(), pool.reserved_objects()), (0, 0));
    }

    #[derive(Debug)]
    struct Secret;
    impl fmt::Display for Secret {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("private-callback-data")
        }
    }
    impl Error for Secret {}

    #[test]
    fn planar_prepared_callback_error_stale_choice_and_unwind_do_not_publish() {
        let frame = native();
        let allow_siting = PolicySet::new().allow_assumed_chroma_siting(true);
        for target in [Target::Rgb16, Target::RgbF32] {
            let pool = StorageBudget::new(32_768, 2);
            let error = convert_target(
                frame.clone(),
                &pool,
                &mut |_: Question<'_>| -> Result<Decision, At<Secret>> {
                    Err(At::wrap(Secret).at_named("conversion user rule"))
                },
                allow_siting,
                target,
                &NoPulse,
            )
            .unwrap_err();
            assert_eq!(error.error().stage, Stage::Policy);
            assert_eq!(
                error.error().report.decisions().next().unwrap().code,
                DecisionCode::CallbackFailed
            );
            assert!(zencodec::find_cause::<At<Secret>>(&error).is_some());
            assert!(!format!("{error} {error:?}").contains("private-callback-data"));
            assert_eq!((pool.reserved_bytes(), pool.reserved_objects()), (0, 0));

            let mut old: Option<ChoiceId> = None;
            let image = convert_target(
                frame.clone(),
                &pool,
                &mut |q: Question<'_>| -> Result<_, At<Infallible>> {
                    let Question::FrameRoute { choices, .. } = q else {
                        panic!()
                    };
                    old = Some(choices.first().unwrap().id());
                    Ok(Decision::Choose(old.unwrap()))
                },
                allow_siting,
                target,
                &NoPulse,
            )
            .unwrap();
            drop(image);
            let error = convert_target(
                frame.clone(),
                &pool,
                &mut |_: Question<'_>| -> Result<_, At<Infallible>> {
                    Ok(Decision::Choose(old.unwrap()))
                },
                allow_siting,
                target,
                &NoPulse,
            )
            .unwrap_err();
            assert_eq!(
                error.error().report.decisions().next().unwrap().code,
                DecisionCode::InvalidChoice
            );
            assert_eq!((pool.reserved_bytes(), pool.reserved_objects()), (0, 0));

            let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = convert_target(
                    frame.clone(),
                    &pool,
                    &mut |_: Question<'_>| -> Result<Decision, At<Infallible>> {
                        if target == Target::Rgb16 {
                            assert_eq!(pool.reserved_objects(), 2);
                        } else {
                            assert_eq!(pool.reserved_objects(), 1);
                        }
                        panic!("application unwound while holding reservations")
                    },
                    allow_siting,
                    target,
                    &NoPulse,
                );
            }));
            assert!(unwound.is_err());
            assert_eq!((pool.reserved_bytes(), pool.reserved_objects()), (0, 0));
        }
    }

    struct Countdown(AtomicUsize);
    impl Stop for Countdown {
        fn check(&self) -> Result<(), StopReason> {
            let mut n = self.0.load(Ordering::SeqCst);
            loop {
                let next = n.checked_sub(1).ok_or(StopReason::TimedOut)?;
                match self
                    .0
                    .compare_exchange_weak(n, next, Ordering::SeqCst, Ordering::SeqCst)
                {
                    Ok(_) => return Ok(()),
                    Err(actual) => n = actual,
                }
            }
        }
    }
    #[test]
    fn planar_prepared_cancellation_retains_selected_record_and_drops_partial_output() {
        let frame = native();
        let allow_siting = PolicySet::new().allow_assumed_chroma_siting(true);
        for target in [Target::Rgb16, Target::RgbF32] {
            let pool = StorageBudget::new(32_768, 2);
            let stop = Countdown(AtomicUsize::new(0));
            let called = Cell::new(false);
            let error = convert_target(
                frame.clone(),
                &pool,
                &mut |_: Question<'_>| -> Result<_, At<Infallible>> {
                    called.set(true);
                    Ok(Decision::UsePreset)
                },
                allow_siting,
                target,
                &zencodec::how_far::StopOnly::borrowed(&stop),
            )
            .unwrap_err();
            assert_eq!(error.error().stage, Stage::Prepare);
            assert!(!called.get());
            for (checks, stage) in [
                (0, Stage::Policy),
                (1, Stage::Allocate),
                (3, Stage::Execute),
            ] {
                stop.0.store(usize::MAX, Ordering::SeqCst);
                let error = convert_target(
                    frame.clone(),
                    &pool,
                    &mut |q: Question<'_>| -> Result<_, At<Infallible>> {
                        let Question::FrameRoute { choices, .. } = q else {
                            panic!()
                        };
                        stop.0.store(checks, Ordering::SeqCst);
                        Ok(Decision::choose(choices.first().unwrap()))
                    },
                    allow_siting,
                    target,
                    &zencodec::how_far::StopOnly::borrowed(&stop),
                )
                .unwrap_err();
                assert_eq!(error.error().stage, stage);
                let record = error.error().report.decisions().next().unwrap();
                assert_eq!(record.selected.is_some(), stage != Stage::Policy);
                if stage == Stage::Policy {
                    assert_eq!(
                        zencodec::find_cause::<zencodec::operation::PolicyFailure>(&error)
                            .unwrap()
                            .stop_reason(),
                        Some(StopReason::TimedOut)
                    );
                } else {
                    use zencodec::CodecErrorExt;
                    assert_eq!(
                        error.error_category(),
                        Some(zencodec::ErrorCategory::Stopped(StopReason::TimedOut))
                    );
                }
                assert_eq!((pool.reserved_bytes(), pool.reserved_objects()), (0, 0));
            }
        }
    }

    #[test]
    fn planar_prepared_mapping_is_held_once_and_source_owner_is_released() {
        use zencodec::frame::{MapError, Picture};
        struct Tracked {
            inner: Arc<dyn Picture>,
            calls: Arc<AtomicUsize>,
            fail: bool,
        }
        impl Picture for Tracked {
            fn map(&self) -> Result<Box<dyn MappedPlanes + '_>, MapError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if self.fail {
                    Err(MapError::Backend(Box::new(At::wrap(Secret))))
                } else {
                    self.inner.map()
                }
            }
        }
        let frame = native();
        for target in [Target::Rgb16, Target::RgbF32] {
            let pool = StorageBudget::new(32_768, 2);
            for fail in [false, true] {
                let calls = Arc::new(AtomicUsize::new(0));
                let owner = Arc::new(Tracked {
                    inner: frame.picture().clone(),
                    calls: calls.clone(),
                    fail,
                });
                let weak = Arc::downgrade(&owner);
                let tracked = Frame::new(
                    owner,
                    frame.interpretation().clone(),
                    frame.timing(),
                    frame.presentation(),
                );
                let result = convert_target(
                    tracked,
                    &pool,
                    &mut preset,
                    PolicySet::new().allow_assumed_chroma_siting(true),
                    target,
                    &NoPulse,
                );
                assert_eq!(calls.load(Ordering::SeqCst), 1);
                assert!(weak.upgrade().is_none());
                if fail {
                    let error = result.unwrap_err();
                    assert_eq!(error.error().stage, Stage::Prepare);
                    assert!(zencodec::find_cause::<At<Secret>>(&error).is_some());
                    assert!(!format!("{error} {error:?}").contains("private-callback-data"));
                } else {
                    drop(result.unwrap());
                }
                assert_eq!((pool.reserved_bytes(), pool.reserved_objects()), (0, 0));
            }
        }
    }
}
