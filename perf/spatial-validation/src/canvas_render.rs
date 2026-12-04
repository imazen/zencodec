//! Native tests execute the shared renderer.
use std::sync::Arc;
use zencodec::{
    At, CodecError,
    collection::{Cause, Collection},
    image::ImageOutput,
    operation::{CheckedCollection, PolicySet},
    storage::{BudgetError, StorageBudget},
};
use zencodec_render::{
    ColorTarget as Target, RenderFailure as Failure, RenderRequest as Request,
    RenderStage as Stage, Renderer,
};
use zenpixels::{Cicp, PixelFormat, PixelRect as Rect};
use zenpixels_convert::{ConvertPolicy, GamutPolicy};
#[path = "canvas_render_tests.rs"]
pub(crate) mod tests;
