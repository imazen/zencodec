//! Storage contracts shared by image and video outputs.
//!
//! Exported through `crate::frame`. Mapping borrows the backend owner; neither
//! this module nor its owners depend on media sessions or I/O drivers.

use crate::frame::{FrameInterpretation, FrameTiming};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::fmt;
use zenpixels::{LayoutError, PlanarView, PlaneFormat, PlaneView};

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
