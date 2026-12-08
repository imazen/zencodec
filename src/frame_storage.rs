//! Storage contracts shared by image and video outputs.
//!
//! Exported through `crate::frame`. Mapping borrows the backend owner; neither
//! this module nor its owners depend on media sessions or I/O drivers.

use crate::frame::{ColorClaim, FrameGeometry, FrameInterpretation, FrameTiming};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::fmt;
use zenpixels::{
    AlphaMode, At, BufferError, ChromaSiting, Cicp, ColorSpace, LayoutError, MatrixCoefficients,
    PlanarBuf, PlanarLayout, PlanarView, PlaneBuf, PlaneFormat, PlaneView, SignalRange,
};

/// Facts about one presentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Presentation {
    /// A newly coded, visible key picture (rav1d-safe `is_keyframe`). Not a
    /// random-access promise; container random-access evidence remains separate.
    pub keyframe: bool,
    /// The picture belongs to an earlier presentation (AV1 show-existing).
    pub show_existing: bool,
}

impl Presentation {
    /// A new key picture.
    pub const KEYFRAME: Self = Self {
        keyframe: true,
        show_existing: false,
    };

    /// A replay of an earlier picture.
    pub const SHOW_EXISTING: Self = Self {
        keyframe: false,
        show_existing: true,
    };
}

/// A picture's planes, mapped. Views borrow the mapping, which borrows the
/// picture, so storage stays put while it is read (rav1d-safe: "a mapped
/// plane owns a borrow guard").
pub trait MappedPlanes {
    /// Number of planes.
    fn plane_count(&self) -> usize;

    /// Plane `index` as a self-describing [`PlaneView`].
    fn plane(&self, index: usize) -> Option<PlaneView<'_>>;
}

/// A picture could not be mapped.
#[non_exhaustive]
pub enum MapError {
    /// The storage is not readable on the CPU.
    Unavailable,
    /// The coded crop/render declaration is contradictory.
    InvalidGeometry,
    /// Storage shape, role, type or alpha interpretation disagrees with the layout.
    Layout(LayoutError),
    /// A present plane's format or dimensions disagreed with the declared layout.
    Component {
        /// Index in the retained layout.
        index: usize,
        /// Active plane dimensions required by the interpretation.
        expected_dimensions: (u32, u32),
        /// Active plane dimensions returned by the owner.
        actual_dimensions: (u32, u32),
        /// Format required by the interpretation.
        expected_format: PlaneFormat,
        /// Format reported by the mapped plane.
        actual_format: PlaneFormat,
    },
    /// Alpha association disagrees with whether the layout contains an alpha plane.
    AlphaInterpretation,
    /// The backend refused. Preserve its concrete error and any location trace
    /// instead of formatting them into a message.
    Backend(Box<dyn core::error::Error + Send + Sync + 'static>),
}

impl fmt::Debug for MapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Backend(_) => f.debug_tuple("Backend").field(&"cause retained").finish(),
            Self::Component {
                index,
                expected_dimensions,
                actual_dimensions,
                expected_format,
                actual_format,
            } => f
                .debug_struct("Component")
                .field("index", index)
                .field("expected_dimensions", expected_dimensions)
                .field("actual_dimensions", actual_dimensions)
                .field("expected_format", expected_format)
                .field("actual_format", actual_format)
                .finish(),
            Self::Layout(error) => f.debug_tuple("Layout").field(error).finish(),
            _ => fmt::Display::fmt(self, f),
        }
    }
}

impl fmt::Display for MapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => f.write_str("picture cannot be mapped"),
            Self::Backend(_) => f.write_str("backend mapping failed"),
            Self::InvalidGeometry => f.write_str("invalid native frame geometry"),
            Self::Layout(error) => error.fmt(f),
            Self::Component { index, .. } => write!(
                f,
                "plane {index} storage or format disagrees with frame interpretation"
            ),
            Self::AlphaInterpretation => f.write_str(
                "alpha mode disagrees with whether the planar layout has an alpha plane",
            ),
        }
    }
}

impl core::error::Error for MapError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Unavailable
            | Self::InvalidGeometry
            | Self::Component { .. }
            | Self::AlphaInterpretation => None,
            Self::Layout(error) => Some(error),
            Self::Backend(error) => Some(&**error),
        }
    }
}

/// Backend-owned pixel storage: rav1d's refcounted picture, an owned set of
/// planes, a pool slot.
pub trait Picture: Send + Sync {
    /// Map the planes for reading.
    ///
    /// # Errors
    ///
    /// A [`MapError`] when the storage cannot be read on the CPU.
    fn map(&self) -> Result<Box<dyn MappedPlanes + '_>, MapError>;

    /// Fast-path plane count for always-resident CPU owners that need no mapping guard.
    ///
    /// When `Some(count)` is returned, [`Frame::with_planar`] borrows planes directly via
    /// [`Picture::plane_view`] without allocating a `Box<dyn MappedPlanes>`.
    fn direct_plane_count(&self) -> Option<usize> {
        None
    }

    /// Borrow plane `index` directly without creating a mapping guard.
    ///
    /// Only called by [`Frame::with_planar`] when [`Picture::direct_plane_count`] returns `Some`.
    fn plane_view(&self, _index: usize) -> Option<PlaneView<'_>> {
        None
    }
}

/// Owned planes in their native [`PlaneBuf`] storage: the [`Picture`] of a
/// software decoder.
///
/// Cheaply shareable via `Clone` (O(1) refcount bump over the inner plane
/// slice); every plane retains its exact [`PlaneFormat`] and backing storage
/// (including accounted [`crate::storage::SharedStorage`] reservations).
#[derive(Clone, Debug)]
pub struct OwnedPlanes {
    planes: Arc<[PlaneBuf]>,
}

impl OwnedPlanes {
    /// Adopt owned [`PlaneBuf`] planes without copying their sample storage.
    #[must_use]
    pub fn new(planes: Vec<PlaneBuf>) -> Self {
        Self {
            planes: planes.into(),
        }
    }

    /// Adopt the owned planes of a [`PlanarBuf`] without copying their sample storage.
    #[must_use]
    pub fn from_planar(planar: PlanarBuf) -> Self {
        Self::new(planar.into_planes())
    }

    /// Borrow the stored planes slice.
    #[must_use]
    pub fn planes(&self) -> &[PlaneBuf] {
        &self.planes
    }

    /// Build a [`PlanarBuf`] over these planes with explicit luma dimensions,
    /// crop origin, and chroma siting.
    ///
    /// Clones each [`PlaneBuf`] handle (an O(1) reference-count bump for
    /// [`zenpixels::SharedAlignedSlab`]-backed planes; copies sample data for
    /// uniquely owned or external storage).
    ///
    /// # Errors
    ///
    /// Returns [`BufferError`] when the stored planes do not match `(width, height)`
    /// and `crop_origin`.
    pub fn to_planar_buf(
        &self,
        width: u32,
        height: u32,
        crop_origin: (u32, u32),
        siting: ChromaSiting,
    ) -> Result<PlanarBuf, At<BufferError>> {
        PlanarBuf::new_with_crop_origin(width, height, crop_origin, siting, self.planes.to_vec())
    }
}

struct OwnedMapped<'a>(&'a OwnedPlanes);

impl MappedPlanes for OwnedMapped<'_> {
    fn plane_count(&self) -> usize {
        self.0.planes.len()
    }

    fn plane(&self, index: usize) -> Option<PlaneView<'_>> {
        self.0.planes.get(index).map(PlaneBuf::as_view)
    }
}

impl Picture for OwnedPlanes {
    fn map(&self) -> Result<Box<dyn MappedPlanes + '_>, MapError> {
        Ok(Box::new(OwnedMapped(self)))
    }

    fn direct_plane_count(&self) -> Option<usize> {
        Some(self.planes.len())
    }

    fn plane_view(&self, index: usize) -> Option<PlaneView<'_>> {
        self.planes.get(index).map(PlaneBuf::as_view)
    }
}

struct PlanarBufMapped<'a>(&'a PlanarBuf);

impl MappedPlanes for PlanarBufMapped<'_> {
    fn plane_count(&self) -> usize {
        self.0.planes().len()
    }

    fn plane(&self, index: usize) -> Option<PlaneView<'_>> {
        self.0.planes().get(index).map(PlaneBuf::as_view)
    }
}

impl Picture for PlanarBuf {
    fn map(&self) -> Result<Box<dyn MappedPlanes + '_>, MapError> {
        Ok(Box::new(PlanarBufMapped(self)))
    }

    fn direct_plane_count(&self) -> Option<usize> {
        Some(self.planes().len())
    }

    fn plane_view(&self, index: usize) -> Option<PlaneView<'_>> {
        self.planes().get(index).map(PlaneBuf::as_view)
    }
}

/// One presentation of a decoded picture. Cheap to clone; outlives the
/// decoder; may share its picture with another frame.
#[derive(Clone)]
pub struct Frame {
    picture: Arc<dyn Picture>,
    interpretation: Arc<FrameInterpretation>,
    timing: FrameTiming,
    presentation: Presentation,
}

impl Frame {
    /// A frame over `picture`.
    pub fn new(
        picture: Arc<dyn Picture>,
        interpretation: Arc<FrameInterpretation>,
        timing: FrameTiming,
        presentation: Presentation,
    ) -> Self {
        Self {
            picture,
            interpretation,
            timing,
            presentation,
        }
    }

    /// Wrap an owned [`PlanarBuf`] directly as a zero-copy [`Frame`].
    ///
    /// Preserves the buffer's chroma siting, [`ColorSpace`], alpha association,
    /// and (when primaries, transfer, matrix coefficients, and signal range are
    /// all known) resolved [`Cicp`] color claim.
    ///
    /// # Errors
    ///
    /// Returns [`MapError::InvalidGeometry`] when `planar.crop_origin() != (0, 0)`
    /// or either dimension is zero, or [`MapError::Layout`] when the plane formats
    /// do not form a valid [`PlanarLayout`].
    pub fn from_planar(
        planar: PlanarBuf,
        timing: FrameTiming,
        presentation: Presentation,
    ) -> Result<Self, MapError> {
        if planar.crop_origin() != (0, 0) || planar.width() == 0 || planar.height() == 0 {
            return Err(MapError::InvalidGeometry);
        }
        let formats: Vec<PlaneFormat> = planar.planes().iter().map(PlaneBuf::format).collect();
        let layout = PlanarLayout::from_planes(&formats, planar.chroma_siting())
            .map_err(MapError::Layout)?;
        let has_alpha = layout.has_alpha();
        let mut interpretation =
            FrameInterpretation::new(FrameGeometry::full(planar.width(), planar.height()), layout);
        if let Some(color) = planar.color().cloned() {
            interpretation = interpretation.with_color_space(color);
        }
        if has_alpha {
            let alpha = planar
                .effective_alpha()
                .filter(|a| {
                    matches!(
                        a,
                        AlphaMode::Straight | AlphaMode::Premultiplied | AlphaMode::Opaque
                    )
                })
                .unwrap_or(AlphaMode::Straight);
            interpretation = interpretation.with_alpha_mode(alpha);
        }
        if let Some(cicp) = planar_resolved_cicp(&planar) {
            interpretation = interpretation.with_color(ColorClaim::new(None, None, Some(cicp)));
        }
        Ok(Self::new(
            Arc::new(planar),
            Arc::new(interpretation),
            timing,
            presentation,
        ))
    }

    /// The same picture and interpretation presented again with other
    /// timing (AV1 show-existing, VP8 altref replay).
    pub fn represent(&self, timing: FrameTiming, presentation: Presentation) -> Self {
        Self {
            picture: Arc::clone(&self.picture),
            interpretation: Arc::clone(&self.interpretation),
            timing,
            presentation,
        }
    }

    /// How to read the samples.
    pub fn interpretation(&self) -> &Arc<FrameInterpretation> {
        &self.interpretation
    }

    /// This presentation's timing.
    pub fn timing(&self) -> FrameTiming {
        self.timing
    }

    /// Facts about this presentation.
    pub fn presentation(&self) -> Presentation {
        self.presentation
    }

    /// Map the planes for reading after validating geometry, alpha association,
    /// plane count, per-plane dimensions, and per-plane encoding against the
    /// retained interpretation.
    ///
    /// # Errors
    ///
    /// A [`MapError`] when the storage cannot be read on the CPU or disagrees
    /// with the declared interpretation.
    pub fn map(&self) -> Result<Box<dyn MappedPlanes + '_>, MapError> {
        self.map_controlled(None)
    }

    /// Lend a checked CPU planar view while retaining its native mapping owner.
    /// No samples are copied. The callback cannot return a view that outlives the loan.
    /// Missing current color remains unknown. Pulse checks surround native mapping;
    /// work inside the callback controls its own cancellation/error precedence.
    ///
    /// # Errors
    /// Original native errors, cancellation, or contradictory storage/interpretation.
    ///
    /// The mapping loan cannot escape:
    /// ```compile_fail
    /// use zencodec::frame::{Frame, PlanarView};
    /// fn escape(frame: &Frame) -> PlanarView<'_> {
    ///     frame.with_planar(None, |view| view).unwrap()
    /// }
    /// ```
    pub fn with_planar<T>(
        &self,
        pulse: Option<&dyn crate::Pulse>,
        callback: impl FnOnce(PlanarView<'_>) -> T,
    ) -> Result<T, MapError> {
        const MAX_INLINE_PLANES: usize = 3;
        check(pulse)?;
        self.validate_interpretation()?;
        let expected_planes = self.interpretation.layout.plane_count();
        if expected_planes == 0 || expected_planes > 255 {
            return Err(MapError::Layout(LayoutError::PlaneCountMismatch {
                expected: expected_planes,
                actual: expected_planes,
            }));
        }

        // Zero-Box fast path for always-resident CPU owners (e.g. `OwnedPlanes`).
        if let Some(count) = self.picture.direct_plane_count() {
            check(pulse)?;
            if count != expected_planes {
                return Err(MapError::Layout(LayoutError::PlaneCountMismatch {
                    expected: expected_planes,
                    actual: count,
                }));
            }
            if count <= MAX_INLINE_PLANES {
                let first = self.picture.plane_view(0).ok_or(MapError::Layout(
                    LayoutError::PlaneIndexOutOfBounds { index: 0, count },
                ))?;
                self.validate_plane(0, &first)?;
                let mut planes = [first; MAX_INLINE_PLANES];
                for (index, slot) in planes.iter_mut().enumerate().take(count).skip(1) {
                    let plane = self.picture.plane_view(index).ok_or(MapError::Layout(
                        LayoutError::PlaneIndexOutOfBounds { index, count },
                    ))?;
                    self.validate_plane(index, &plane)?;
                    *slot = plane;
                }
                return self.finish_with_planar(&planes[..count], callback);
            }
            let mut planes = Vec::with_capacity(count);
            for index in 0..count {
                let plane = self.picture.plane_view(index).ok_or(MapError::Layout(
                    LayoutError::PlaneIndexOutOfBounds { index, count },
                ))?;
                self.validate_plane(index, &plane)?;
                planes.push(plane);
            }
            return self.finish_with_planar(&planes, callback);
        }

        let mapped = self.map_controlled(pulse)?;
        let count = mapped.plane_count();
        if count == 0 || count > 255 {
            return Err(MapError::Layout(LayoutError::PlaneCountMismatch {
                expected: expected_planes,
                actual: count,
            }));
        }
        if count <= MAX_INLINE_PLANES {
            let first =
                mapped
                    .plane(0)
                    .ok_or(MapError::Layout(LayoutError::PlaneIndexOutOfBounds {
                        index: 0,
                        count,
                    }))?;
            let mut planes = [first; MAX_INLINE_PLANES];
            for (index, slot) in planes.iter_mut().enumerate().take(count).skip(1) {
                *slot = mapped.plane(index).ok_or(MapError::Layout(
                    LayoutError::PlaneIndexOutOfBounds { index, count },
                ))?;
            }
            return self.finish_with_planar(&planes[..count], callback);
        }
        let mut planes = Vec::with_capacity(count);
        for index in 0..count {
            planes.push(mapped.plane(index).ok_or(MapError::Layout(
                LayoutError::PlaneIndexOutOfBounds { index, count },
            ))?);
        }
        self.finish_with_planar(&planes, callback)
    }

    /// Lend a checked CPU [`PlanarView`] cropped zero-copy to the visible
    /// [`FrameGeometry::crop`] region.
    ///
    /// Preserves odd `(crop.x, crop.y)` chroma siting phase via
    /// [`PlanarView::crop`], and attaches matrix coefficients and signal range
    /// from [`ColorClaim::resolved`] when present. Missing current color stays
    /// unknown.
    ///
    /// # Errors
    ///
    /// Returns [`MapError`] when the frame cannot be mapped, fails validation,
    /// is cancelled via `pulse`, or cannot be cropped to the declared visible region.
    pub fn with_visible_planar<T>(
        &self,
        pulse: Option<&dyn crate::Pulse>,
        callback: impl FnOnce(PlanarView<'_>) -> T,
    ) -> Result<T, MapError> {
        let crop = self.interpretation.geometry.crop;
        let resolved_cicp = self.interpretation.color.resolved;
        self.with_planar(pulse, |view| {
            let mut visible = view
                .crop(crop)
                .map_err(|err| MapError::Backend(Box::new(err)))?;
            if let Some(cicp) = resolved_cicp {
                let range = if cicp.full_range {
                    SignalRange::Full
                } else {
                    SignalRange::Narrow
                };
                visible = visible
                    .with_matrix_coefficients(cicp.matrix())
                    .with_range_override(range);
            }
            Ok(callback(visible))
        })?
    }

    /// Materialize the visible cropped region into a tightly packed owned
    /// [`PlanarBuf`], preserving `crop_origin`, `chroma_siting`, `color`,
    /// `matrix_coefficients`, `range_override`, and `alpha_override`.
    ///
    /// # Errors
    ///
    /// Returns [`MapError`] when mapping, validation, cropping, or tight-buffer
    /// allocation fails.
    pub fn to_visible_planar_buf(
        &self,
        pulse: Option<&dyn crate::Pulse>,
    ) -> Result<PlanarBuf, MapError> {
        self.with_visible_planar(pulse, |view| {
            view.to_tight_buf()
                .map_err(|err| MapError::Backend(Box::new(err)))
        })?
    }

    fn finish_with_planar<T>(
        &self,
        planes: &[PlaneView<'_>],
        callback: impl FnOnce(PlanarView<'_>) -> T,
    ) -> Result<T, MapError> {
        let mut view = PlanarView::new_with_crop_origin(
            self.interpretation.geometry.coded_width,
            self.interpretation.geometry.coded_height,
            (0, 0),
            self.interpretation.layout.siting(),
            planes,
        )
        .map_err(|err| MapError::Backend(Box::new(err)))?;
        if let Some(color_space) = self.interpretation.color_space.as_ref() {
            view = view.with_color_ref(color_space);
        }
        if let Some(alpha) = self.interpretation.alpha_mode {
            view = view.with_alpha_override(alpha);
        }
        Ok(callback(view))
    }

    fn validate_interpretation(&self) -> Result<(), MapError> {
        let interpretation = &self.interpretation;
        let geometry = interpretation.geometry;
        if geometry.coded_width == 0
            || geometry.coded_height == 0
            || geometry
                .crop
                .x
                .checked_add(geometry.crop.width)
                .is_none_or(|end| end > geometry.coded_width)
            || geometry
                .crop
                .y
                .checked_add(geometry.crop.height)
                .is_none_or(|end| end > geometry.coded_height)
            || geometry
                .render
                .is_some_and(|(width, height)| width == 0 || height == 0)
        {
            return Err(MapError::InvalidGeometry);
        }
        let has_alpha = interpretation.layout.has_alpha();
        if has_alpha != interpretation.alpha_mode.is_some()
            || interpretation.alpha_mode.is_some_and(|alpha| {
                !matches!(
                    alpha,
                    zenpixels::AlphaMode::Straight
                        | zenpixels::AlphaMode::Premultiplied
                        | zenpixels::AlphaMode::Opaque
                )
            })
        {
            return Err(MapError::AlphaInterpretation);
        }
        Ok(())
    }

    fn validate_plane(&self, index: usize, plane: &PlaneView<'_>) -> Result<(), MapError> {
        let interpretation = &self.interpretation;
        let geometry = interpretation.geometry;
        let spec = interpretation.layout.planes()[index];
        if interpretation
            .layout
            .validate_plane_view(index, plane, geometry.coded_width, geometry.coded_height)
            .is_err()
        {
            let expected_dimensions = interpretation
                .layout
                .plane_dimensions(index, geometry.coded_width, geometry.coded_height)
                .expect("index from validated layout");
            return Err(MapError::Component {
                index,
                expected_dimensions,
                actual_dimensions: (plane.width(), plane.height()),
                expected_format: spec,
                actual_format: plane.format(),
            });
        }
        Ok(())
    }

    fn map_controlled(
        &self,
        pulse: Option<&dyn crate::Pulse>,
    ) -> Result<Box<dyn MappedPlanes + '_>, MapError> {
        check(pulse)?;
        self.validate_interpretation()?;
        let interpretation = &self.interpretation;
        let mapped = self.picture.map()?;
        check(pulse)?;
        if mapped.plane_count() != interpretation.layout.plane_count() {
            return Err(MapError::Layout(LayoutError::PlaneCountMismatch {
                expected: interpretation.layout.plane_count(),
                actual: mapped.plane_count(),
            }));
        }
        for index in 0..interpretation.layout.planes().len() {
            let plane = mapped.plane(index).ok_or(MapError::Layout(
                LayoutError::PlaneIndexOutOfBounds {
                    index,
                    count: mapped.plane_count(),
                },
            ))?;
            self.validate_plane(index, &plane)?;
        }
        Ok(mapped)
    }

    /// Whether both frames present the same picture storage.
    pub fn shares_picture(&self, other: &Frame) -> bool {
        Arc::ptr_eq(&self.picture, &other.picture)
    }

    /// The backing picture.
    pub fn picture(&self) -> &Arc<dyn Picture> {
        &self.picture
    }
}

impl fmt::Debug for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Frame")
            .field("timing", &self.timing)
            .field("presentation", &self.presentation)
            .field("epoch", &self.interpretation.config_epoch)
            .finish_non_exhaustive()
    }
}

fn check(pulse: Option<&dyn crate::Pulse>) -> Result<(), MapError> {
    if let Some(pulse) = pulse {
        pulse.check().map_err(|reason| {
            MapError::Backend(Box::new(whereat::at!(crate::CodecError::new(
                None,
                crate::ErrorCategory::Stopped(reason)
            ))))
        })?;
    }
    Ok(())
}

fn planar_resolved_cicp(planar: &PlanarBuf) -> Option<Cicp> {
    let color = planar.color()?;
    let matrix = planar.matrix_coefficients()?;
    if matrix == MatrixCoefficients::UNSPECIFIED {
        return None;
    }
    let range = planar.effective_range()?;
    match *color {
        ColorSpace::Rgb {
            primaries,
            transfer,
            ..
        } => {
            let cp = primaries.to_cicp()?;
            let tc = transfer.to_cicp()?;
            Some(Cicp::new(cp, tc, matrix.code(), range == SignalRange::Full))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::PixelRect;
    use crate::storage::StorageBudget;
    use crate::time::{TimeBase, Timestamp};
    use alloc::vec;
    use zenpixels::{PlaneRole, Primaries, SampleType, Transfer};

    fn make_yuv420_planes(w: u32, h: u32) -> (PlaneBuf, PlaneBuf, PlaneBuf) {
        let y_fmt = PlaneFormat::new(PlaneRole::Y, SampleType::U8);
        let cb_fmt = PlaneFormat::new(PlaneRole::Cb, SampleType::U8).with_subsampling_420();
        let cr_fmt = PlaneFormat::new(PlaneRole::Cr, SampleType::U8).with_subsampling_420();
        let y_data: Vec<u8> = (0..(w * h)).map(|i| (16 + (i % 220)) as u8).collect();
        let cw = w.div_ceil(2);
        let ch = h.div_ceil(2);
        let cb_data: Vec<u8> = (0..(cw * ch)).map(|i| (64 + (i % 128)) as u8).collect();
        let cr_data: Vec<u8> = (0..(cw * ch)).map(|i| (96 + (i % 128)) as u8).collect();
        (
            PlaneBuf::from_samples(y_data, w, h, y_fmt).unwrap(),
            PlaneBuf::from_samples(cb_data, cw, ch, cb_fmt).unwrap(),
            PlaneBuf::from_samples(cr_data, cw, ch, cr_fmt).unwrap(),
        )
    }

    #[test]
    fn planar_buf_as_picture_and_frame_from_planar() {
        let (y, cb, cr) = make_yuv420_planes(8, 6);
        let a_fmt = PlaneFormat::new(PlaneRole::Alpha, SampleType::U8);
        let a = PlaneBuf::from_samples(vec![200u8; 48], 8, 6, a_fmt).unwrap();
        let color = ColorSpace::Rgb {
            primaries: Primaries::Bt709,
            transfer: Transfer::Srgb,
            range: SignalRange::Narrow,
            alpha: AlphaMode::Premultiplied,
            diffuse_white: None,
        };
        let planar =
            PlanarBuf::new_with_crop_origin(8, 6, (0, 0), ChromaSiting::Left, vec![y, cb, cr, a])
                .unwrap()
                .with_color(color.clone())
                .with_matrix_coefficients(MatrixCoefficients::BT709)
                .with_range_override(SignalRange::Narrow)
                .with_alpha_override(AlphaMode::Premultiplied);

        // Picture trait direct fast-path and mapped guard path.
        assert_eq!(planar.direct_plane_count(), Some(4));
        assert_eq!(planar.plane_view(0).unwrap().width(), 8);
        assert_eq!(planar.plane_view(1).unwrap().width(), 4);
        let mapped = planar.map().unwrap();
        assert_eq!(mapped.plane_count(), 4);
        assert_eq!(mapped.plane(3).unwrap().format().role(), PlaneRole::Alpha);
        drop(mapped);

        let tb = TimeBase::new(1, 30).unwrap();
        let timing = FrameTiming::at(Timestamp::new(7, tb));
        let frame = Frame::from_planar(planar, timing, Presentation::KEYFRAME).unwrap();
        assert_eq!(frame.timing(), timing);
        assert_eq!(frame.presentation(), Presentation::KEYFRAME);
        let interp = frame.interpretation();
        assert_eq!(interp.geometry, FrameGeometry::full(8, 6));
        assert_eq!(interp.layout.siting(), ChromaSiting::Left);
        assert_eq!(interp.color_space.as_ref(), Some(&color));
        assert_eq!(interp.alpha_mode, Some(AlphaMode::Premultiplied));
        assert_eq!(interp.color.resolved, Some(Cicp::new(1, 13, 1, false)));
        assert_eq!(interp.color.bitstream, None);
        assert_eq!(interp.color.container, None);

        // Zero-copy with_planar succeeds via direct fast path.
        frame
            .with_planar(None, |view| {
                assert_eq!(view.size(), (8, 6));
                assert_eq!(view.planes().len(), 4);
                assert_eq!(view.color(), Some(&color));
                assert_eq!(view.alpha_override(), Some(AlphaMode::Premultiplied));
            })
            .unwrap();
    }

    #[test]
    fn frame_from_planar_rejects_nonzero_crop_origin_and_keeps_unknown_claim_empty() {
        let (y, cb, cr) = make_yuv420_planes(8, 6);
        let cropped =
            PlanarBuf::new_with_crop_origin(8, 6, (0, 0), ChromaSiting::Left, vec![y, cb, cr])
                .unwrap()
                .into_crop(PixelRect::new(1, 1, 5, 4))
                .unwrap();
        assert!(matches!(
            Frame::from_planar(cropped, FrameTiming::default(), Presentation::default()),
            Err(MapError::InvalidGeometry)
        ));

        // Missing matrix_coefficients leaves ColorClaim::default().
        let (y2, cb2, cr2) = make_yuv420_planes(4, 4);
        let no_matrix =
            PlanarBuf::new_with_crop_origin(4, 4, (0, 0), ChromaSiting::Center, vec![y2, cb2, cr2])
                .unwrap()
                .with_color(ColorSpace::SRGB);
        let frame =
            Frame::from_planar(no_matrix, FrameTiming::default(), Presentation::default()).unwrap();
        assert_eq!(frame.interpretation().color, ColorClaim::default());
        assert_eq!(frame.interpretation().color_space, Some(ColorSpace::SRGB));
    }

    #[test]
    fn with_visible_planar_and_to_visible_planar_buf_preserve_odd_crop_and_cicp() {
        let (y, cb, cr) = make_yuv420_planes(10, 8);
        let a_fmt = PlaneFormat::new(PlaneRole::Alpha, SampleType::U8);
        let a_data: Vec<u8> = (0..80u8).map(|i| 128 + (i % 100)).collect();
        let a = PlaneBuf::from_samples(a_data, 10, 8, a_fmt).unwrap();

        let y_row3_orig = y.as_view().row(3).to_vec();
        let layout = PlanarLayout::from_planes(
            &[y.format(), cb.format(), cr.format(), a.format()],
            ChromaSiting::TopLeft,
        )
        .unwrap();
        let mut geom = FrameGeometry::full(10, 8);
        geom.crop = PixelRect::new(1, 3, 5, 4);
        let cicp = Cicp::new(9, 16, 9, false);
        let color = ColorSpace::Rgb {
            primaries: Primaries::Bt2020,
            transfer: Transfer::Pq,
            range: SignalRange::Narrow,
            alpha: AlphaMode::Straight,
            diffuse_white: None,
        };
        let interp = FrameInterpretation::new(geom, layout)
            .with_color(ColorClaim::new(None, None, Some(cicp)))
            .with_color_space(color.clone())
            .with_alpha_mode(AlphaMode::Straight);
        let frame = Frame::new(
            Arc::new(OwnedPlanes::new(vec![y, cb, cr, a])),
            Arc::new(interp),
            FrameTiming::default(),
            Presentation::default(),
        );

        // Base with_planar keeps coded dimensions and does not fabricate CICP matrix/range.
        frame
            .with_planar(None, |view| {
                assert_eq!(view.size(), (10, 8));
                assert_eq!(view.crop_origin(), (0, 0));
                assert_eq!(view.matrix_coefficients(), None);
            })
            .unwrap();

        // with_visible_planar crops zero-copy preserving odd origin and attaches CICP matrix/range.
        frame
            .with_visible_planar(None, |view| {
                assert_eq!(view.size(), (5, 4));
                assert_eq!(view.crop_origin(), (1, 3));
                assert_eq!(view.chroma_siting(), ChromaSiting::TopLeft);
                assert_eq!(view.color(), Some(&color));
                assert_eq!(
                    view.matrix_coefficients(),
                    Some(MatrixCoefficients::BT2020_NCL)
                );
                assert_eq!(view.range_override(), Some(SignalRange::Narrow));
                assert_eq!(view.alpha_override(), Some(AlphaMode::Straight));
                assert_eq!(view.planes()[0].row(0), &y_row3_orig[1..6]);
            })
            .unwrap();

        // to_visible_planar_buf materializes a tight owned PlanarBuf with identical metadata & pixels.
        let owned = frame.to_visible_planar_buf(None).unwrap();
        assert_eq!(owned.size(), (5, 4));
        assert_eq!(owned.crop_origin(), (1, 3));
        assert_eq!(owned.chroma_siting(), ChromaSiting::TopLeft);
        assert_eq!(owned.color(), Some(&color));
        assert_eq!(
            owned.matrix_coefficients(),
            Some(MatrixCoefficients::BT2020_NCL)
        );
        assert_eq!(owned.range_override(), Some(SignalRange::Narrow));
        assert_eq!(owned.alpha_override(), Some(AlphaMode::Straight));
        assert_eq!(owned.planes().len(), 4);
        assert_eq!(owned.planes()[0].as_view().row(0), &y_row3_orig[1..6]);
        // Tight row stride equals active width in bytes.
        assert_eq!(owned.planes()[0].as_strided().unwrap().1, 5);
    }

    #[test]
    fn owned_planes_to_planar_buf_shares_shared_slab_and_preserves_external_storage() {
        let y_fmt = PlaneFormat::new(PlaneRole::Y, SampleType::U8);

        // 1. SharedAlignedSlab-backed PlaneBuf shares storage in O(1) via refcount bump.
        let mut aligned = zenpixels::AlignedSamples::zeroed_bytes(16).unwrap();
        for (i, b) in aligned.as_bytes_mut().iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(7);
        }
        let slab = zenpixels::SharedAlignedSlab::from_aligned(aligned);
        let slab_ptr = slab.as_bytes().as_ptr();
        let shared_plane = PlaneBuf::from_shared_slab(slab.clone(), 0, 4, 4, 4, y_fmt).unwrap();
        let owned_shared = OwnedPlanes::new(vec![shared_plane]);
        assert_eq!(slab.strong_count(), 2);

        let planar_shared = owned_shared
            .to_planar_buf(4, 4, (0, 0), ChromaSiting::Center)
            .unwrap();
        assert_eq!(slab.strong_count(), 3);
        assert_eq!(
            planar_shared.planes()[0].as_view().row(0).as_ptr(),
            slab_ptr
        );
        assert_eq!(planar_shared.chroma_siting(), ChromaSiting::Center);
        drop(owned_shared);
        assert_eq!(slab.strong_count(), 2);
        drop(planar_shared);
        assert_eq!(slab.strong_count(), 1);

        // 2. SharedStorage-backed PlaneBuf preserves pixel bytes and StorageBudget accounting.
        let budget = StorageBudget::new(4096, 4);
        let mut y_store = budget.bytes(16).unwrap();
        for (i, b) in y_store.as_mut_slice().iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(11);
        }
        let shared_y = y_store.freeze();
        let y_plane = PlaneBuf::from_external(shared_y, 4, 4, 4, y_fmt).unwrap();
        let owned_ext = OwnedPlanes::new(vec![y_plane]);
        assert_eq!(budget.reserved_bytes(), 16);
        assert_eq!(budget.reserved_objects(), 1);

        let planar_ext = owned_ext
            .to_planar_buf(4, 4, (0, 0), ChromaSiting::Left)
            .unwrap();
        assert_eq!(planar_ext.planes()[0].as_view().row(0), &[0, 11, 22, 33]);
        assert_eq!(planar_ext.chroma_siting(), ChromaSiting::Left);
        drop(owned_ext);
        assert_eq!(budget.reserved_bytes(), 0);
        assert_eq!(budget.reserved_objects(), 0);
        // Materialized PlanarBuf remains valid after OwnedPlanes drops.
        assert_eq!(
            planar_ext.planes()[0].as_view().row(3),
            &[132, 143, 154, 165]
        );
    }
}
