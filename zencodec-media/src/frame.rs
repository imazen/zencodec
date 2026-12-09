//! Decoded frames and owned software planes.
//!
//! Shared frame owners, [`OwnedPlanes`], and mapping contracts live in [`zencodec::frame`].

pub use zencodec::frame::{
    ColorClaim, Frame, FrameGeometry, FrameInterpretation, FrameTiming, MapError, MappedPlanes,
    OwnedPlanes, Picture, PixelRect, PlanarBuf, PlanarLayout, PlanarView, PlaneFormat, PlaneRole,
    Presentation,
};
