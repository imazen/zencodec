//! Owned selected-image output with immutable interpretation and borrowed planes.
//!
//! Packed color uses `zenpixels`; auxiliary values and native component codes
//! remain distinct. Retaining source facts does not authorize metadata copying,
//! display conversion, auxiliary rendering or publication under a privacy policy.
//! The collection/discovery adapter is separate from this output contract.
use crate::At;
use crate::frame::{
    Frame, FrameInterpretation, FrameTiming, MappedPlanes, PlaneRole, Presentation,
};
use crate::plane::AnyPlane;
use crate::plane::{FloatEncoding, PlaneEncoding, PlaneRef};
use crate::sample::SampleEncoding;
use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use core::fmt;
use zenpixels::{AlphaMode, Orientation, PixelBuf, PixelView, SampleType};
type Failure = At<OutputError>;

mod placement;
pub use placement::{Placement, PlacementError, PlacementOverlap};
mod owner;
pub use owner::{AuxiliaryImageOwner, PackedImageOwner};
mod replace;

/// A rectangle in stored coordinates, before orientation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Rect {
    /// Horizontal origin.
    pub x: u32,
    /// Vertical origin.
    pub y: u32,
    /// Width in samples.
    pub width: u32,
    /// Height in rows.
    pub height: u32,
}

impl Rect {
    /// Construct a rectangle at `(x, y)` with `width` and `height`.
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

/// Position of returned samples within the selected image's stored canvas.
/// This does not claim efficient native region reconstruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageGeometry {
    /// Full selected-image width, before orientation.
    pub canvas_width: u32,
    /// Full selected-image height, before orientation.
    pub canvas_height: u32,
    /// Actual returned region; it must be nonempty and wholly inside the canvas.
    pub region: Rect,
}
impl ImageGeometry {
    /// Validate the active extent without clipping or overflowing coordinates.
    pub fn validate(self) -> Result<(), GeometryError> {
        let r = self.region;
        if r.width == 0
            || r.height == 0
            || r.x
                .checked_add(r.width)
                .is_none_or(|x| x > self.canvas_width)
            || r.y
                .checked_add(r.height)
                .is_none_or(|y| y > self.canvas_height)
        {
            Err(GeometryError { geometry: self })
        } else {
            Ok(())
        }
    }
}

/// The requested stored extent is empty or outside its selected canvas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GeometryError {
    /// The rejected geometry, retaining the extent and canvas for diagnostics.
    pub geometry: ImageGeometry,
}
impl fmt::Display for GeometryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid stored region {:?} in {}x{} canvas",
            self.geometry.region, self.geometry.canvas_width, self.geometry.canvas_height
        )
    }
}
impl core::error::Error for GeometryError {}

#[track_caller]
fn fail(error: OutputError) -> Failure {
    At::wrap(error).at()
}

/// Whether a retained auxiliary plane has already contributed to returned color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorContribution {
    /// The retained auxiliary samples have not been composited into color.
    Separate,
    /// The retained auxiliary samples already contributed to output color.
    Applied,
}

/// Declared auxiliary role and the interpretation needed for its samples.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum AuxiliaryKind {
    /// Coverage or opacity, with the source's alpha association.
    Alpha(AlphaMode),
    /// Depth values; source-specific units remain in source details.
    Depth,
    /// Source linear RGBA parameters; not transformed to the output profile.
    SpotColor {
        /// Original linear red, green, blue and solidity parameters.
        linear_rgba: [f32; 4],
        /// Whether this plane has already affected returned color samples.
        contribution: ColorContribution,
    },
    /// Selection coverage, not display alpha.
    SelectionMask,
    /// Black/key channel; this alone does not establish a CMYK transform.
    Black {
        /// False: zero means no ink. True: the maximum nominal value means
        /// no ink (one for normalized float samples), as in native JPEG XL.
        inverted: bool,
    },
    /// A color-filter-array channel, whose source identity is retained.
    Cfa {
        /// Source channel index, not an invented RGB component mapping.
        channel: u32,
    },
    /// Thermal values; source-specific units remain in source details.
    Thermal,
    /// Unqualified native role code, interpreted only with source details.
    Unknown(u32),
}

/// Original source sample format, independent of emitted storage precision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceSampleFormat {
    /// Original integer sample precision; emitted storage may be floating point.
    Integer {
        /// Number of source bits.
        bits: u32,
        /// Whether the original samples were signed.
        signed: bool,
    },
    /// Original floating-point representation, independent of emitted type.
    Float {
        /// Total source bits per sample.
        bits: u32,
        /// Source exponent bits.
        exponent_bits: u32,
    },
}

/// Source auxiliary interpretation retained with its emitted values.
#[derive(Clone, Debug, PartialEq)]
pub struct Auxiliary {
    /// Declared role and qualified rendering contribution.
    pub kind: AuxiliaryKind,
    /// Unfiltered source name. May contain private data; not a safe log label.
    pub name: String,
    /// Source facts, not the representation/geometry of the returned plane.
    pub source_sample_format: SourceSampleFormat,
    /// Source power-of-two reduction; emitted dimensions are independently mapped.
    pub source_dim_shift: u32,
}

/// Meaning of one mapped plane; auxiliary values are not grayscale color.
#[derive(Clone, Debug, PartialEq)]
pub enum Meaning {
    /// Packed color whose descriptor/context travels with its pixels.
    Color,
    /// Native component role interpreted by the enclosing frame signal.
    Component(PlaneRole),
    /// Auxiliary values with no implied grayscale color interpretation.
    Auxiliary(Auxiliary),
}

/// Registration of emitted auxiliary samples with the emitted color samples.
/// Source dimensions or reduction factors do not establish this relationship.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum AuxiliaryGrid {
    /// Registration has not been established. Equal dimensions do not change it.
    #[default]
    Unknown,
    /// Each auxiliary sample has the same center as the color sample at the
    /// same row and column, throughout the selected stored region. Dimensions
    /// must match color. This describes emitted samples, including any native
    /// upsampling; it does not authorize changing their numerical values.
    ColorSamples,
}

/// Owned strided scalar values without implied color or normalization.
#[derive(Debug)]
pub struct Values {
    bytes: Vec<u8>,
    width: u32,
    height: u32,
    stride: usize,
    channel: SampleType,
    grid: AuxiliaryGrid,
}

/// Borrowed strided scalar values, without implied color or normalization.
/// The backing owner may be native, ordinary or admitted storage.
#[derive(Clone, Copy, Debug)]
pub struct ValueSlice<'a> {
    bytes: &'a [u8],
    width: u32,
    height: u32,
    stride: usize,
    channel: SampleType,
    grid: AuxiliaryGrid,
}
impl<'a> ValueSlice<'a> {
    /// Check a nonempty scalar plane's active extent. Padding is preserved;
    /// samples remain in their native numerical representation.
    pub fn new(
        bytes: &'a [u8],
        width: u32,
        height: u32,
        stride: usize,
        channel: SampleType,
    ) -> Result<Self, At<OutputError>> {
        let row = (width as usize)
            .checked_mul(channel.byte_size())
            .ok_or_else(|| fail(OutputError::Geometry))?;
        let needed = (height as usize)
            .checked_sub(1)
            .and_then(|y| y.checked_mul(stride))
            .and_then(|n| n.checked_add(row))
            .ok_or_else(|| fail(OutputError::Geometry))?;
        if width == 0 || channel.byte_size() == 0 || stride < row || bytes.len() < needed {
            return Err(fail(OutputError::Geometry));
        }
        Ok(Self {
            bytes,
            width,
            height,
            stride,
            channel,
            grid: AuxiliaryGrid::Unknown,
        })
    }
    /// Declare registration established by the adapter. This does not move or
    /// resample values. Image adoption checks dimensions for `ColorSamples`.
    pub fn with_grid(mut self, grid: AuxiliaryGrid) -> Self {
        self.grid = grid;
        self
    }
    /// Registration of these emitted samples, not inferred from their shape.
    pub fn grid(&self) -> AuxiliaryGrid {
        self.grid
    }
    /// Borrow storage including inter-row padding, without copying it.
    pub fn as_strided_bytes(&self) -> &'a [u8] {
        self.bytes
    }
}
impl Values {
    /// Borrow storage including inter-row padding.
    pub fn as_strided_bytes(&self) -> &[u8] {
        &self.bytes
    }
    /// Borrow the values with their validated layout.
    pub fn as_slice(&self) -> ValueSlice<'_> {
        ValueSlice {
            bytes: &self.bytes,
            width: self.width,
            height: self.height,
            stride: self.stride,
            channel: self.channel,
            grid: self.grid,
        }
    }
    /// Adopt one nonempty scalar plane, checking stride and active extent.
    /// Bytes retain their native numerical representation. No sample conversion
    /// or allocation is performed.
    pub fn new(
        bytes: Vec<u8>,
        width: u32,
        height: u32,
        stride: usize,
        channel: SampleType,
    ) -> Result<Self, At<OutputError>> {
        ValueSlice::new(&bytes, width, height, stride, channel)?;
        Ok(Self {
            bytes,
            width,
            height,
            stride,
            channel,
            grid: AuxiliaryGrid::Unknown,
        })
    }
    /// Declare registration established by the adapter without changing values.
    pub fn with_grid(mut self, grid: AuxiliaryGrid) -> Self {
        self.grid = grid;
        self
    }
    /// Registration retained when borrowing this owned plane.
    pub fn grid(&self) -> AuxiliaryGrid {
        self.grid
    }
}

fn check_auxiliary_grid(
    index: usize,
    values: ValueSlice<'_>,
    color_dimensions: (u32, u32),
) -> Result<(), Failure> {
    if values.grid == AuxiliaryGrid::ColorSamples
        && (values.width, values.height) != color_dimensions
    {
        return Err(fail(OutputError::AuxiliaryGrid {
            index,
            expected: AuxiliaryGrid::ColorSamples,
            actual: values.grid,
            color_dimensions,
            auxiliary_dimensions: (values.width, values.height),
        }));
    }
    Ok(())
}

/// Borrowed samples tied to the mapping and their declared interpretation.
pub enum Samples<'a> {
    /// Packed color with native stride and color metadata.
    Pixels(PixelView<'a>),
    /// Strided auxiliary scalar values.
    Values(ValueSlice<'a>),
    /// Native component words with significant code depth and placement.
    Codes(ComponentCodePlane<'a>),
    /// Floating component samples with their explicit value mapping.
    Float {
        /// Native-endian strided samples.
        plane: PlaneRef<'a, f32>,
        /// Value scale and offset, independent of color signaling.
        encoding: FloatEncoding,
    },
}
/// A mapped native component plane with the code encoding its words carry. Built on
/// [`crate::plane::AnyPlane`]; the storage type is checked against the
/// encoding at construction.
#[derive(Clone, Copy, Debug)]
pub struct ComponentCodePlane<'a> {
    plane: AnyPlane<'a>,
    encoding: SampleEncoding,
    components: usize,
}

impl<'a> ComponentCodePlane<'a> {
    /// Codes of `encoding` stored in `plane`.
    ///
    /// # Errors
    ///
    /// When the plane's storage type disagrees with `encoding`.
    pub fn new(
        plane: AnyPlane<'a>,
        encoding: SampleEncoding,
    ) -> Result<Self, crate::sample::CodePlaneError> {
        let mapped = Self {
            plane,
            encoding,
            components: 1,
        };
        mapped.component(0)?;
        Ok(mapped)
    }

    /// The native plane.
    pub fn plane(&self) -> AnyPlane<'a> {
        self.plane
    }

    /// Width in samples.
    pub fn width(&self) -> usize {
        self.plane.width()
    }

    /// Height in rows.
    pub fn height(&self) -> usize {
        self.plane.height()
    }

    /// The code encoding.
    pub fn encoding(&self) -> SampleEncoding {
        self.encoding
    }

    /// Distance between row starts in bytes.
    pub fn stride_bytes(&self) -> usize {
        match self.plane {
            AnyPlane::U8(p) => p.stride(),
            AnyPlane::U16(p) => p.stride() * 2,
            AnyPlane::F32(p) => p.stride() * 4,
        }
    }

    /// Active row `y`, without padding.
    pub fn row(&self, y: usize) -> Option<Row<'a>> {
        fn span<T>(s: &[T], y: usize, width: usize, stride: usize) -> &[T] {
            if width == 0 {
                return &[];
            }
            &s[y * stride..y * stride + width]
        }
        if y >= self.height() {
            return None;
        }
        match self.plane {
            AnyPlane::U8(p) => Some(Row::Bytes(span(
                p.into_strided_samples(),
                y,
                p.width(),
                p.stride(),
            ))),
            AnyPlane::U16(p) => Some(Row::Words16(span(
                p.into_strided_samples(),
                y,
                p.width(),
                p.stride(),
            ))),
            _ => None,
        }
    }

    /// Number of component words stored at each spatial position.
    pub fn components(&self) -> usize {
        self.components
    }

    /// Borrow one component using spatial coordinates, without copying.
    /// Component order is the enclosing plane role's order (CbCr or CrCb).
    pub fn component(
        &self,
        index: usize,
    ) -> Result<crate::sample::CodePlane<'a>, crate::sample::CodePlaneError> {
        use crate::sample::{CodePlane, CodePlaneError};
        use zenpixels::sample::InterleavedCodeLayout;

        match self.plane {
            AnyPlane::U8(p) => CodePlane::component_from_u8(
                p.into_strided_samples(),
                InterleavedCodeLayout {
                    width_words: p.width(),
                    height: p.height(),
                    stride_words: p.stride(),
                    component_count: self.components,
                    component_index: index,
                },
                self.encoding,
            ),
            AnyPlane::U16(p) => CodePlane::component_from_u16(
                p.into_strided_samples(),
                InterleavedCodeLayout {
                    width_words: p.width(),
                    height: p.height(),
                    stride_words: p.stride(),
                    component_count: self.components,
                    component_index: index,
                },
                self.encoding,
            ),
            AnyPlane::F32(_) => Err(CodePlaneError::StorageMismatch),
        }
    }

    /// Read a single-component plane at spatial `(x, y)`.
    /// Interleaved planes return `None`: select `component(index)` explicitly.
    pub fn code(&self, x: usize, y: usize) -> Option<u16> {
        if self.components != 1 {
            return None;
        }
        self.component(0).ok()?.code(x, y)
    }
}

/// Active row storage, excluding padding. Read its type from the plane.
pub enum Row<'a> {
    /// Bytes of packed pixels or values, or eight-bit component words.
    Bytes(&'a [u8]),
    /// Native-endian sixteen-bit component words; retain their code encoding.
    Words16(&'a [u16]),
    /// Native-endian floating component samples.
    Floats(&'a [f32]),
}
impl Samples<'_> {
    /// Width and height excluding padding: pixels for packed color, scalar
    /// sample words for values and component planes. Semiplanar chroma has
    /// two words per spatial position; its role records the order.
    pub fn dimensions(&self) -> (usize, usize) {
        match self {
            Self::Pixels(p) => (p.width() as usize, p.height() as usize),
            Self::Values(p) => (p.width as usize, p.height as usize),
            Self::Codes(p) => (p.width(), p.height()),
            Self::Float { plane, .. } => (plane.width(), plane.height()),
        }
    }
    /// Storage sample type, not original precision or code depth.
    pub fn channel_type(&self) -> SampleType {
        match self {
            Self::Pixels(p) => p.format().layout().sample(),
            Self::Values(p) => p.channel,
            Self::Codes(p) => p.encoding().storage(),
            Self::Float { .. } => SampleType::F32,
        }
    }
    /// Significant code bits for component words; absent for pixels/values.
    pub fn code_encoding(&self) -> Option<SampleEncoding> {
        match self {
            Self::Codes(p) => Some(p.encoding()),
            _ => None,
        }
    }
    /// Distance between row starts in bytes.
    pub fn stride_bytes(&self) -> usize {
        match self {
            Self::Pixels(p) => p.stride_bytes(),
            Self::Values(p) => p.stride,
            Self::Codes(p) => p.stride_bytes(),
            Self::Float { plane, .. } => plane.stride() * core::mem::size_of::<f32>(),
        }
    }
    /// Active row, or `None` past the plane height.
    pub fn row(&self, y: usize) -> Option<Row<'_>> {
        if y >= self.dimensions().1 {
            return None;
        }
        Some(match self {
            Self::Pixels(p) => Row::Bytes(p.row(y as u32)),
            Self::Values(p) => Row::Bytes(
                &p.bytes[y * p.stride..y * p.stride + p.width as usize * p.channel.byte_size()],
            ),
            Self::Codes(p) => p.row(y)?,
            Self::Float { plane, .. } => {
                let start = if plane.width() == 0 {
                    0
                } else {
                    y * plane.stride()
                };
                Row::Floats(&plane.strided_samples()[start..start + plane.width()])
            }
        })
    }
}

/// A mapped plane whose interpretation and samples share the owner's lifetime.
pub struct Plane<'a> {
    /// Qualified interpretation of this plane.
    pub meaning: &'a Meaning,
    /// Samples borrowed through the native mapping.
    pub samples: Samples<'a>,
}

/// Borrowed mapping guard. Plane views cannot outlive this mapping.
pub trait MappedImage {
    /// Number of declared emitted planes.
    fn plane_count(&self) -> usize;
    /// Borrow a declared plane. `None` means an out-of-range index; a missing
    /// declared native plane is an error.
    fn plane(&self, index: usize) -> Result<Option<Plane<'_>>, At<OutputError>>;
}
pub(crate) struct SampleFacts {
    pub packed: Option<zenpixels::PixelFormat>,
    pub planes: usize,
    pub auxiliaries: usize,
    pub applied_spot_colors: usize,
}
trait ImageStorage: Send + Sync {
    fn facts(&self) -> SampleFacts;
    fn map(&self) -> Result<Box<dyn MappedImage + '_>, Failure>;
    // A replacement keeps only the original auxiliary owner, not a chain of
    // intermediate color allocations. This is deliberately not an adapter API.
    fn auxiliary_source(&self) -> Result<Option<AuxiliarySource>, Failure> {
        Ok(None)
    }
}
#[derive(Clone)]
struct AuxiliarySource {
    storage: Arc<dyn ImageStorage>,
    // An inseparable source still maps its old color at zero. A separately
    // retained auxiliary owner starts directly at its first auxiliary plane.
    first: usize,
}

/// Frozen together with the storage. Callers can inspect or clone these facts,
/// but cannot relabel an existing image by editing the clone.
#[derive(Clone, Debug)]
pub struct ImageInterpretation {
    /// Returned stored extent within the selected canvas.
    pub geometry: ImageGeometry,
    /// Selected composited or raw-layer view, when established by the adapter.
    /// The checked collection binds this before publication. `None` makes no
    /// claim; packed storage, placement and dimensions cannot establish it.
    /// Composited samples can still require orientation and color conversion.
    pub composition: Option<crate::collection::Composition>,
    /// Placement on a separate presentation canvas, before orientation.
    /// None means this adapter establishes no separate placement contract.
    /// This does not describe blending or permit discarding off-canvas samples.
    pub placement: Option<Placement>,
    /// None means that this adapter does not establish an orientation contract.
    pub orientation: Option<Orientation>,
    /// Retains native component roles, code depth, siting, crop, color and epoch.
    pub signal: Option<Arc<FrameInterpretation>>,
    /// Original component interpretation after explicit conversion to packed
    /// color. This never describes current packed samples or retains pixels.
    /// Keep it when cloning interpretation for a later crop/color transform;
    /// current geometry, descriptor and context describe the transformed output.
    pub source_frame: Option<Arc<FrameInterpretation>>,
    /// Presentation timing, when established; never inferred from item order.
    pub timing: Option<FrameTiming>,
    /// Native temporal presentation facts, if supplied by a frame adapter.
    pub presentation: Option<Presentation>,
    /// Unmodified source facts, not instructions for interpreting transformed
    /// output and not permission to copy opaque metadata into a derivative.
    pub source_details: crate::Extensions,
}
impl ImageInterpretation {
    /// Describe stored packed pixels without native component-code claims.
    pub fn packed(geometry: ImageGeometry, orientation: Orientation) -> Self {
        Self {
            geometry,
            composition: None,
            placement: None,
            orientation: Some(orientation),
            signal: None,
            source_frame: None,
            timing: None,
            presentation: None,
            source_details: crate::Extensions::new(),
        }
    }
}

/// Owned image output. Clones retain the same storage and frozen facts.
#[derive(Clone)]
pub struct ImageOutput {
    storage: Arc<dyn ImageStorage>,
    interpretation: Arc<ImageInterpretation>,
}
impl fmt::Debug for ImageOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImageOutput")
            .field("interpretation", &self.interpretation)
            .finish_non_exhaustive()
    }
}
impl ImageOutput {
    /// Bind the collection's fixed semantic view without changing samples or
    /// relabeling another retained clone. A contradictory native claim refuses.
    pub(crate) fn in_collection_view(
        mut self,
        expected: crate::collection::Composition,
    ) -> Result<Self, Failure> {
        if let Some(actual) = self.interpretation.composition {
            if actual != expected {
                return Err(fail(OutputError::Composition { expected, actual }));
            }
        } else {
            Arc::make_mut(&mut self.interpretation).composition = Some(expected);
        }
        Ok(self)
    }

    pub(crate) fn sample_facts(&self) -> SampleFacts {
        self.storage.facts()
    }
    /// Adapter constructor: adopt packed color plus explicitly interpreted
    /// auxiliary planes. Validate the selected region and compatible facts.
    /// Auxiliary planes retain their own dimensions; no resampling is implied.
    pub fn packed(
        pixels: PixelBuf,
        extras: Vec<(Auxiliary, Values)>,
        interpretation: ImageInterpretation,
    ) -> Result<Self, At<OutputError>> {
        let g = interpretation.geometry;
        g.validate().map_err(|e| fail(OutputError::Region(e)))?;
        if let Some(placement) = interpretation.placement {
            placement
                .visible(g)
                .map_err(|e| fail(OutputError::Placement(e)))?;
        }
        if (pixels.width(), pixels.height()) != (g.region.width, g.region.height) {
            return Err(fail(OutputError::Geometry));
        }
        if interpretation.orientation.is_none()
            || interpretation.signal.is_some()
            || (interpretation.presentation.is_some() && interpretation.source_frame.is_none())
        {
            return Err(fail(OutputError::Interpretation));
        }
        for (index, (_, values)) in extras.iter().enumerate() {
            check_auxiliary_grid(index, values.as_slice(), (pixels.width(), pixels.height()))?;
        }
        Ok(Self {
            storage: Arc::new(Packed {
                pixels,
                extras: extras
                    .into_iter()
                    .map(|(role, plane)| (Meaning::Auxiliary(role), plane))
                    .collect(),
            }),
            interpretation: Arc::new(interpretation),
        })
    }
    /// Retain an existing native component frame without copying samples.
    /// The frame adapter remains responsible for its interpretation claims;
    /// mapping checks the active region, role count, sample encoding and plane
    /// geometry. It does not parse or certify color profiles.
    pub fn from_frame(frame: Frame) -> Self {
        let signal = frame.interpretation().clone();
        let g = signal.geometry;
        let interpretation = ImageInterpretation {
            composition: None,
            geometry: ImageGeometry {
                canvas_width: g.coded_width,
                canvas_height: g.coded_height,
                region: Rect {
                    x: 0,
                    y: 0,
                    width: g.coded_width,
                    height: g.coded_height,
                },
            },
            orientation: None,
            placement: None,
            timing: Some(frame.timing()),
            presentation: Some(frame.presentation()),
            signal: Some(signal.clone()),
            source_frame: None,
            source_details: crate::Extensions::new(),
        };
        Self {
            storage: Arc::new(Components {
                roles: signal
                    .layout
                    .planes()
                    .iter()
                    .map(|p| Meaning::Component(p.role()))
                    .collect(),
                frame,
            }),
            interpretation: Arc::new(interpretation),
        }
    }
    /// Frozen facts belonging to these samples, not a mutable relabeling API.
    pub fn interpretation(&self) -> &ImageInterpretation {
        &self.interpretation
    }
    /// Original component interpretation retained after explicit conversion.
    ///
    /// This is source evidence, not the interpretation of current packed pixels.
    /// Current color/precision comes from their descriptor and context. Native
    /// component output instead uses [`ImageInterpretation::signal`]. This does
    /// not retain source pixels or grant permission to copy source metadata.
    pub fn source_frame(&self) -> Option<&Arc<FrameInterpretation>> {
        self.interpretation.source_frame.as_ref()
    }
    /// Borrow the output storage. Native mapping failures preserve their cause.
    pub fn map(&self) -> Result<Box<dyn MappedImage + '_>, At<OutputError>> {
        self.storage.map()
    }
    /// Packed-color convenience. Component codes require explicit conversion
    /// and refuse this path. The borrowed pixels cannot outlive their mapping.
    pub fn with_pixels<T>(
        &self,
        consume: impl FnOnce(PixelView<'_>) -> T,
    ) -> Result<T, At<OutputError>> {
        let mapped = self.map()?;
        let plane = mapped
            .plane(0)?
            .ok_or_else(|| fail(OutputError::MissingPlane))?;
        match plane.samples {
            Samples::Pixels(pixels) if *plane.meaning == Meaning::Color => Ok(consume(pixels)),
            _ => Err(fail(OutputError::NotPackedColor)),
        }
    }
}

/// Output storage and declared interpretation cannot satisfy the operation.
/// Backend mapping causes remain available through `Error::source`.
/// Default formatting does not print arbitrary backend payloads.
#[non_exhaustive]
pub enum OutputError {
    /// The returned region is empty or outside the selected canvas.
    Region(GeometryError),
    /// The native mapping failed, retaining its original cause.
    Mapping(crate::frame::MapError),
    /// The active sample extent does not fit its storage or declared region.
    Geometry,
    /// Packed pixels were given incompatible component or orientation facts.
    Interpretation,
    /// A native mapping omitted a declared plane.
    MissingPlane,
    /// A mapped component disagrees with the held interpretation.
    Component {
        /// Plane index in the held interpretation.
        index: usize,
        /// Width and height required by the role and subsampling.
        expected_dimensions: (usize, usize),
        /// Actual dimensions supplied by the native mapping.
        actual_dimensions: (usize, usize),
        /// Code encoding captured with the frame.
        expected_encoding: PlaneEncoding,
        /// Code encoding supplied by the mapping.
        actual_encoding: PlaneEncoding,
    },
    /// The packed-color convenience was requested for component codes.
    NotPackedColor,
    /// Separate presentation placement is invalid for these local samples.
    Placement(PlacementError),
    /// The adapter's current or returned view contradicts the view fixed at open.
    Composition {
        /// View fixed before discovery and identity creation.
        expected: crate::collection::Composition,
        /// Conflicting view reported by the adapter or returned owner.
        actual: crate::collection::Composition,
    },
    /// Auxiliary registration contradicts its shape or changes after adoption.
    AuxiliaryGrid {
        /// Zero-based auxiliary index (packed color is not counted).
        index: usize,
        /// Registration required by the held interpretation.
        expected: AuxiliaryGrid,
        /// Registration supplied by this mapping.
        actual: AuxiliaryGrid,
        /// Emitted packed color dimensions.
        color_dimensions: (u32, u32),
        /// Emitted auxiliary dimensions.
        auxiliary_dimensions: (u32, u32),
    },
}
impl fmt::Debug for OutputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Region(e) => f.debug_tuple("Region").field(e).finish(),
            Self::Mapping(_) => f
                .debug_tuple("Mapping")
                .field(&"backend error; inspect source")
                .finish(),
            Self::Geometry => f.write_str("Geometry"),
            Self::Interpretation => f.write_str("Interpretation"),
            Self::MissingPlane => f.write_str("MissingPlane"),
            Self::Component {
                index,
                expected_dimensions,
                actual_dimensions,
                expected_encoding,
                actual_encoding,
            } => f
                .debug_struct("Component")
                .field("index", index)
                .field("expected_dimensions", expected_dimensions)
                .field("actual_dimensions", actual_dimensions)
                .field("expected_encoding", expected_encoding)
                .field("actual_encoding", actual_encoding)
                .finish(),
            Self::NotPackedColor => f.write_str("NotPackedColor"),
            Self::Placement(e) => f.debug_tuple("Placement").field(e).finish(),
            Self::Composition { expected, actual } => f
                .debug_struct("Composition")
                .field("expected", expected)
                .field("actual", actual)
                .finish(),
            Self::AuxiliaryGrid {
                index,
                expected,
                actual,
                color_dimensions,
                auxiliary_dimensions,
            } => f
                .debug_struct("AuxiliaryGrid")
                .field("index", index)
                .field("expected", expected)
                .field("actual", actual)
                .field("color_dimensions", color_dimensions)
                .field("auxiliary_dimensions", auxiliary_dimensions)
                .finish(),
        }
    }
}
impl fmt::Display for OutputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Region(e) => return e.fmt(f),
            Self::Mapping(_) => return f.write_str("native image mapping failed"),
            Self::Placement(e) => return e.fmt(f),
            Self::AuxiliaryGrid {
                index,
                expected,
                actual,
                color_dimensions,
                auxiliary_dimensions,
            } => {
                return write!(
                    f,
                    "auxiliary {index} requires {expected:?}, mapped {actual:?}; color {color_dimensions:?}, auxiliary {auxiliary_dimensions:?}"
                );
            }
            Self::Composition { expected, actual } => {
                return write!(
                    f,
                    "collection requires {expected:?}, adapter reported {actual:?}"
                );
            }
            _ => {}
        }
        f.write_str(match self {
            Self::Region(_)
            | Self::Mapping(_)
            | Self::Placement(_)
            | Self::Composition { .. }
            | Self::AuxiliaryGrid { .. } => {
                unreachable!()
            }
            Self::Geometry => "invalid sample plane geometry",
            Self::Interpretation => "packed samples have an incompatible interpretation",
            Self::MissingPlane => "mapped storage does not supply a declared plane",
            Self::Component { .. } => "mapped component disagrees with its held interpretation",
            Self::NotPackedColor => "samples are not qualified packed color pixels",
        })
    }
}
impl core::error::Error for OutputError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Region(error) => Some(error),
            Self::Mapping(error) => Some(error),
            Self::Placement(error) => Some(error),
            _ => None,
        }
    }
}

struct Packed {
    pixels: PixelBuf,
    extras: Vec<(Meaning, Values)>,
}
struct PackedMap<'a>(&'a Packed);
impl ImageStorage for Packed {
    fn facts(&self) -> SampleFacts {
        SampleFacts {
            packed: Some(self.pixels.format().clone()),
            planes: 1 + self.extras.len(),
            auxiliaries: self.extras.len(),
            applied_spot_colors: self
                .extras
                .iter()
                .filter(|(meaning, _)| {
                    matches!(
                        meaning,
                        Meaning::Auxiliary(Auxiliary {
                            kind: AuxiliaryKind::SpotColor {
                                contribution: ColorContribution::Applied,
                                ..
                            },
                            ..
                        })
                    )
                })
                .count(),
        }
    }
    fn map(&self) -> Result<Box<dyn MappedImage + '_>, Failure> {
        Ok(Box::new(PackedMap(self)))
    }
}
impl MappedImage for PackedMap<'_> {
    fn plane_count(&self) -> usize {
        1 + self.0.extras.len()
    }
    fn plane(&self, index: usize) -> Result<Option<Plane<'_>>, Failure> {
        if index == 0 {
            return Ok(Some(Plane {
                meaning: &Meaning::Color,
                samples: Samples::Pixels(self.0.pixels.as_view()),
            }));
        }
        Ok(self
            .0
            .extras
            .get(index - 1)
            .map(|(meaning, samples)| Plane {
                meaning,
                samples: Samples::Values(samples.as_slice()),
            }))
    }
}

struct Components {
    frame: Frame,
    roles: Vec<Meaning>,
}
struct ComponentMap<'a> {
    native: Box<dyn MappedPlanes + 'a>,
    roles: &'a [Meaning],
    signal: &'a FrameInterpretation,
}
impl ImageStorage for Components {
    fn facts(&self) -> SampleFacts {
        SampleFacts {
            packed: None,
            planes: self.roles.len(),
            auxiliaries: 0,
            applied_spot_colors: 0,
        }
    }
    fn map(&self) -> Result<Box<dyn MappedImage + '_>, Failure> {
        let signal = self.frame.interpretation();
        let g = signal.geometry;
        ImageGeometry {
            canvas_width: g.coded_width,
            canvas_height: g.coded_height,
            region: Rect {
                x: g.crop.x,
                y: g.crop.y,
                width: g.crop.width,
                height: g.crop.height,
            },
        }
        .validate()
        .map_err(|e| fail(OutputError::Region(e)))?;
        if g.render.is_some_and(|(w, h)| w == 0 || h == 0) {
            return Err(fail(OutputError::Interpretation));
        }
        let native = self
            .frame
            .map()
            .map_err(|e| fail(OutputError::Mapping(e)))?;
        if native.plane_count() != self.roles.len() {
            return Err(fail(OutputError::MissingPlane));
        }
        Ok(Box::new(ComponentMap {
            native,
            roles: &self.roles,
            signal,
        }))
    }
}
impl MappedImage for ComponentMap<'_> {
    fn plane_count(&self) -> usize {
        self.roles.len()
    }
    fn plane(&self, index: usize) -> Result<Option<Plane<'_>>, Failure> {
        let Some(meaning) = self.roles.get(index) else {
            return Ok(None);
        };
        let samples = self
            .native
            .plane(index)
            .ok_or_else(|| fail(OutputError::MissingPlane))?;
        let g = self.signal.geometry;
        let spec = self.signal.layout.planes()[index];
        let (w, h) = self
            .signal
            .layout
            .plane_size(index, g.coded_width, g.coded_height)
            .ok_or_else(|| fail(OutputError::Interpretation))?;
        let expected_dimensions = (
            (w as usize)
                .checked_mul(spec.role().components())
                .ok_or_else(|| fail(OutputError::Geometry))?,
            h as usize,
        );
        let actual_dimensions = (samples.width(), samples.height());
        let expected_encoding = spec.encoding();
        let actual_encoding = self.native.encoding(index).unwrap_or(expected_encoding);
        let mismatch = || {
            fail(OutputError::Component {
                index,
                expected_dimensions,
                actual_dimensions,
                expected_encoding,
                actual_encoding,
            })
        };
        if actual_dimensions != expected_dimensions
            || actual_encoding != expected_encoding
            || samples.channel_type() != expected_encoding.channel_type()
        {
            return Err(mismatch());
        }
        let samples = match (samples, expected_encoding) {
            (plane, PlaneEncoding::Code(encoding)) => Samples::Codes({
                let mut codes = ComponentCodePlane::new(plane, encoding).map_err(|_| mismatch())?;
                codes.components = spec.role().components();
                codes
            }),
            (crate::plane::AnyPlane::F32(plane), PlaneEncoding::Float(encoding)) => {
                Samples::Float { plane, encoding }
            }
            _ => return Err(fail(OutputError::Interpretation)),
        };
        Ok(Some(Plane { meaning, samples }))
    }
}
