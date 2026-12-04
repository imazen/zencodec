//! Native experiment uses the shared identity and selection requirements.
pub use zencodec::collection::{
    Composition, ImageId, ImageRequest, Origin, RegionRequest, SelectionError,
};
pub use zencodec::image::ImageGeometry;
pub use zenpixels::PixelRect as Rect;

#[allow(dead_code)] // Shared via #[path] with av1-policy-validation.
pub(crate) fn color_icc(color: &zenpixels::ColorSpace) -> Option<&[u8]> {
    match color {
        zenpixels::ColorSpace::Icc { profile, .. } => Some(profile.as_ref()),
        zenpixels::ColorSpace::Cmyk { icc: Some(p), .. } => Some(p.as_ref()),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelationKind {
    /// An independent top-level image. This does not assert animation timing.
    TopLevel,
    /// A contained image/directory; not necessarily a reduced-resolution image.
    SubImage,
}

#[derive(Clone, Debug)]
pub struct Relation {
    pub parent: Option<ImageId>,
    pub image: ImageId,
    pub kind: RelationKind,
}
