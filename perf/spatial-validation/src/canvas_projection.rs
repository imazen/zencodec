//! Native tests execute shared geometry.
use zencodec::{
    CodecError,
    collection::Composition,
    image::{Auxiliary, AuxiliaryGrid, ImageGeometry, ImageOutput, Samples},
    storage::StorageBudget,
};
pub use zencodec_render::geometry::*;
use zenpixels::{Orientation, PixelRect as Rect};
#[path = "canvas_projection_tests.rs"]
mod tests;
