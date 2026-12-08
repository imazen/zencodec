//! Decoded frames and owned software planes.
//!
//! Shared frame owners and mapping contracts live in [`zencodec::frame`].
//! Software plane storage wraps [`zenpixels::PlaneBuf`] directly, supporting
//! both unbudgeted `Vec<S>` buffers and zero-copy accounted
//! [`zencodec::storage::SharedStorage`] buffers via [`PlaneBuf::from_external`].

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use zencodec::plane::{PlaneBuf, PlaneView};

pub use zencodec::frame::{
    ColorClaim, Frame, FrameGeometry, FrameInterpretation, FrameTiming, MapError, MappedPlanes,
    Picture, PixelRect, PlanarLayout, PlanarView, PlaneFormat, PlaneRole, Presentation,
};

/// Owned planes in their native [`PlaneBuf`] storage: the [`Picture`] of a
/// software decoder.
///
/// Cheaply shareable via `Clone` (O(1) refcount bump over the inner plane
/// slice); every plane retains its exact [`PlaneFormat`] and backing storage
/// (including accounted [`zencodec::storage::SharedStorage`] reservations).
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

    /// Adopt the owned planes of a [`zenpixels::PlanarBuf`] without copying their sample storage.
    #[must_use]
    pub fn from_planar(planar: zenpixels::PlanarBuf) -> Self {
        Self::new(planar.into_planes())
    }

    /// Borrow the stored planes slice.
    #[must_use]
    pub fn planes(&self) -> &[PlaneBuf] {
        &self.planes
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
