//! Planar pixel layouts, views, and owned plane storage.
//!
//! All planar primitives live in [`zenpixels`] and are re-exported here so
//! codecs, media pipelines, and renderers share one zero-copy representation
//! with zero translation glue.
//!
//! ```
//! use zencodec::plane::{PlanarLayout, PlaneFormat, PlaneRole};
//! use zencodec::sample::{ChromaSiting, ChromaSubsampling};
//! use zenpixels::SampleType;
//!
//! let layout = PlanarLayout::new(
//!     &[
//!         PlaneFormat::new(PlaneRole::Y, SampleType::U8),
//!         PlaneFormat::new(PlaneRole::Cb, SampleType::U8).with_subsampling_420(),
//!         PlaneFormat::new(PlaneRole::Cr, SampleType::U8).with_subsampling_420(),
//!     ],
//!     ChromaSubsampling::Yuv420,
//!     ChromaSiting::Left,
//! )
//! .unwrap();
//! assert_eq!(layout.plane_dimensions(1, 15, 9), Some((8, 5)));
//! ```

pub use zenpixels::{
    AlignedSamples, BufferError, LayoutError, PlanarLayout, PlanarView, PlanarViewMut, PlaneBuf,
    PlaneFormat, PlaneRole, PlaneView, PlaneViewMut, SampleStride,
};
