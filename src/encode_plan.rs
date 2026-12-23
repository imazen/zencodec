//! Preflight facts for the exact configured encoder job.

use alloc::sync::Arc;
use core::fmt;
use zenpixels::{
    ColorOrigin, ColorSpace, HdrMetadata, OriginKind, PixelFormat, PixelView, Transfer,
};

use crate::sample::{ExactDepth, ExactDepthError};
use crate::{Cicp, encode::OutputTiming, output_patch::OutputAccess};

/// Input interpretation and destination access, declared before native startup.
///
/// The pixel format describes the samples actually supplied. Descriptive job metadata
/// must not override it. A codec must refuse contradictions it cannot resolve
/// without changing the requested interpretation or encoding configuration.
///
/// Planning and startup use the same full declaration. Before emitting a header
/// or selecting a lossy mode, apply the same metadata policy as a one-shot
/// encode of the declared pixels. Reject unsupported assertions before startup.
/// Verify actual sample grids before accepting each strip.
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub struct EncodeDeclaration {
    /// Full image width.
    pub width: u32,
    /// Full image height.
    pub height: u32,
    /// Pixel format of the samples supplied to the encoder.
    pub pixel_format: PixelFormat,
    /// Actual destination access; it does not authorize a quality change.
    pub access: OutputAccess,
    /// Optional assertion about the current canonical sample grids.
    /// `Some` requires verification; unsupported layouts refuse. The paired
    /// verifier supports U8/U16 gray, gray-alpha, RGB and RGBA/BGRA,
    /// including undefined padding. `None` makes no lower-depth assertion.
    /// This is not a codec fidelity or whole-input preflight certificate.
    pub exact_depth: Option<ExactDepth>,
    /// Optional native sample facts and source provenance. The current meaning
    /// is in `pixel_format`. Exact-depth declarations are stored separately.
    pub pixel_metadata: Option<crate::decode::RowMetadata>,
}

impl fmt::Debug for EncodeDeclaration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EncodeDeclaration")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("layout", &self.pixel_format.layout())
            .field("access", &self.access)
            .field("exact_depth", &self.exact_depth)
            .finish()
    }
}

impl EncodeDeclaration {
    /// Declare a forward destination and pixel-format-only interpretation.
    pub const fn new(width: u32, height: u32, pixel_format: PixelFormat) -> Self {
        Self {
            width,
            height,
            pixel_format,
            access: OutputAccess::Forward,
            exact_depth: None,
            pixel_metadata: None,
        }
    }

    /// Declare a complete image with its attached sample claims, origin and HDR.
    /// This snapshots the interpretation without scanning or copying samples.
    /// Call this on the whole image, not its first strip.
    pub fn from_view(image: &PixelView<'_>) -> Self {
        let declaration = Self::new(image.width(), image.height(), image.format().clone());
        let metadata = crate::decode::RowMetadata::from_view(image);
        if metadata == crate::decode::RowMetadata::default() {
            declaration
        } else {
            declaration.with_pixel_metadata(metadata)
        }
    }

    /// Can these rows use the image's declared color origin and HDR metadata?
    ///
    /// A row encoder may write the header before it sees any rows. Check the
    /// strip **before** attaching the image metadata, since attaching it could
    /// overwrite evidence of a conflict.
    ///
    /// Returns `true` when both of these rules hold.
    ///
    /// - **HDR** — A strip may omit HDR and inherit the image's metadata. If
    ///   it supplies HDR, the entire bundle must match. Adding a light level
    ///   or repeating only part of a declared bundle fails this check.
    /// - **Color origin** — A missing origin or `OriginKind::Assumed`
    ///   inherits the declaration. An explicit origin must match the declared
    ///   origin exactly, including any ICC bytes and cICP codes.
    ///
    /// There is one exception when the image declares no origin.
    /// `OriginKind::GamaChrm` records the presence of PNG `gAMA` or `cHRM`
    /// chunks without storing their values. It is allowed if the declared
    /// pixel format already specifies a gamma exponent or custom primaries.
    ///
    /// A `false` result means the strip would add or change metadata. Reject
    /// it unless a fully buffered encoder can still adopt metadata from the
    /// first strip under [`RowEncoder::push_rows`](crate::encode::RowEncoder::push_rows).
    ///
    /// This method leaves the declaration unchanged. Check dimensions, pixel
    /// format and sample claims separately.
    ///
    /// # Examples
    ///
    /// A strip can leave out the image's light levels or repeat them. Changing
    /// the peak from 1,000 to 900 nits would contradict the header.
    ///
    /// ```
    /// use zencodec::encode::EncodeDeclaration;
    /// use zenpixels::{ContentLightLevel, HdrMetadata, PixelFormat, PixelView};
    ///
    /// let pixels = PixelView::from_bytes(&[128; 6], 1, 2, PixelFormat::RGB8_SRGB).unwrap();
    /// let light = |peak| HdrMetadata::new(Some(ContentLightLevel::new(peak, 250)), None);
    /// let image = pixels.reborrow().with_hdr(light(1000));
    /// let declaration = EncodeDeclaration::from_view(&image);
    ///
    /// let strip = pixels.sub_rows(0, 1).unwrap();
    /// assert!(declaration.accepts_provenance(&strip));
    /// assert!(declaration.accepts_provenance(&strip.reborrow().with_hdr(light(1000))));
    /// assert!(!declaration.accepts_provenance(&strip.with_hdr(light(900))));
    /// ```
    pub fn accepts_provenance(&self, rows: &PixelView<'_>) -> bool {
        self.accepts_hdr(rows.hdr_ref()) && self.accepts_color_origin(rows.origin())
    }

    fn accepts_hdr(&self, strip: Option<&HdrMetadata>) -> bool {
        // An untagged strip inherits the entire image bundle.
        let Some(strip_hdr) = strip else {
            return true;
        };
        let Some(image) = &self.pixel_metadata else {
            return false;
        };
        strip_hdr == &image.hdr
    }

    fn accepts_color_origin(&self, strip: Option<&ColorOrigin>) -> bool {
        // An assumed origin, like an absent one, makes no claim about the file.
        let Some(origin) = strip else {
            return true;
        };
        if origin.kind() == OriginKind::Assumed {
            return true;
        }

        // Compare the original carriers, even if two profiles describe the same colors.
        if let Some(declared) = self
            .pixel_metadata
            .as_ref()
            .and_then(|image| image.origin.as_ref())
        {
            return origin == declared;
        }

        // With no declared origin, only a marker for values already present
        // in the pixel format can arrive without changing the header.
        if origin.kind() != OriginKind::GamaChrm {
            return false;
        }
        let has_gamma = matches!(self.pixel_format.transfer(), Some(Transfer::Gamma(_)));
        let has_chromaticities = self.pixel_format.color().custom_primaries().is_some();
        has_gamma || has_chromaticities
    }

    /// Bind the current pixel interpretation before any output header is made.
    pub fn with_color(
        mut self,
        color: ColorSpace,
    ) -> Result<Self, whereat::At<zenpixels::ColorError>> {
        self.pixel_format = PixelFormat::new(self.pixel_format.layout(), color)?;
        Ok(self)
    }

    /// Bind the destination's actual access mode.
    pub const fn with_access(mut self, access: OutputAccess) -> Self {
        self.access = access;
        self
    }

    /// Retain a sample-grid assertion without scanning or changing samples.
    /// Consumers must check actual samples before relying on this assertion.
    /// Planning can refuse an assertion whose layout the verifier cannot check,
    /// even when the codec could encode the same samples without that assertion.
    pub const fn with_exact_depth(mut self, exact: ExactDepth) -> Self {
        self.exact_depth = Some(exact);
        self
    }

    /// Retain source evidence and provenance through native planning and startup.
    /// A depth claim also becomes the declaration's checked `exact_depth`.
    pub fn with_pixel_metadata(mut self, mut metadata: crate::decode::RowMetadata) -> Self {
        self.exact_depth = metadata.claims.depth.take().or(self.exact_depth);
        self.pixel_metadata = Some(metadata);
        self
    }

    /// Validate the layout, color model, alpha, range and any active ICC before startup.
    pub fn validate_format(&self) -> Result<(), whereat::At<zenpixels::ColorError>> {
        self.pixel_format.validate()
    }

    /// Validate the claim's storage, range and supported layout, without reading
    /// source samples. Success does not establish that actual samples comply.
    pub fn validate_exact_depth(&self) -> Result<(), ExactDepthError> {
        if let Some(exact) = self.exact_depth {
            exact.validate_format(&self.pixel_format)?;
        }
        Ok(())
    }
}

/// Source passes declared before the first source read.
///
/// A finite admission budget requires a known maximum. A lower bound alone
/// cannot justify beginning a route that might exceed that budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourcePasses {
    min: u32,
    max: Option<u32>,
}

impl SourcePasses {
    /// Exactly one traversal.
    pub const ONCE: Self = Self {
        min: 1,
        max: Some(1),
    };

    /// Declare a positive minimum and an optional maximum no smaller than it.
    pub const fn new(min: u32, max: Option<u32>) -> Result<Self, EncodePlanError> {
        if min == 0 || matches!(max, Some(max) if max < min) {
            return Err(EncodePlanError::PassRange);
        }
        Ok(Self { min, max })
    }

    /// Minimum number of complete source traversals.
    pub const fn min(self) -> u32 {
        self.min
    }
    /// Maximum number of complete source traversals, if known before reading.
    pub const fn max(self) -> Option<u32> {
        self.max
    }
    /// Whether this complete range satisfies a finite pass budget.
    pub const fn fits(self, budget: u32) -> bool {
        matches!(self.max, Some(max) if max <= budget)
    }
}

/// How much raw or intermediate input state a row encoder retains until
/// finalization, independently of [`OutputTiming`].
///
/// [`OutputTiming::streaming`] says bytes can arrive before `finish`, not
/// whether raw input buffers have been released. Drivers use `InputRetention`
/// to choose safe output-draining and finalization schedules:
///
/// - [`BoundedStrip`](Self::BoundedStrip) — raw/intermediate state is bounded
///   to at most `max_rows` scanlines, so applying output backpressure
///   mid-stream (for example `DriveOptions::with_output_flush_bytes`) keeps
///   total working memory `O(width × max_rows)`.
/// - [`FullFrame`](Self::FullFrame) — the encoder retains full-frame raw or
///   intermediate pixels/coefficients until finalization (for example
///   [`BufferedRowEncoder`](crate::encode::BufferedRowEncoder), two-pass
///   optimized-Huffman JPEG, progressive JPEG, or whole-frame codecs). Drivers
///   should finalize and drop the encoder before awaiting a slow writer when
///   possible so full-frame raw memory is not pinned during network I/O.
/// - [`Unknown`](Self::Unknown) — retention is unreported (conservative
///   default when a codec does not declare a bound).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum InputRetention {
    /// Input retention is not reported.
    #[default]
    Unknown,
    /// Raw/intermediate input state is bounded to at most `max_rows` rows.
    BoundedStrip {
        /// Upper bound on retained scanline rows (`0` when each pushed strip
        /// is consumed immediately without cross-call row retention; e.g. `1`
        /// for streaming PNG or `8`/`16` for sequential baseline JPEG MCU rows).
        max_rows: u32,
    },
    /// Full-frame raw or intermediate state is retained until finalization.
    FullFrame,
}

impl InputRetention {
    /// Raw/intermediate state bounded to at most `max_rows` scanlines.
    #[inline]
    pub const fn bounded_strip(max_rows: u32) -> Self {
        Self::BoundedStrip { max_rows }
    }

    /// Whether raw/intermediate input state is bounded to a strip window.
    #[inline]
    pub const fn is_bounded(&self) -> bool {
        matches!(self, Self::BoundedStrip { .. })
    }

    /// Whether full-frame raw or intermediate state is retained until finalization.
    #[inline]
    pub const fn retains_full_frame(&self) -> bool {
        matches!(self, Self::FullFrame)
    }

    /// Maximum retained scanlines when [`Self::BoundedStrip`], or `None`.
    #[inline]
    pub const fn max_retained_rows(&self) -> Option<u32> {
        match *self {
            Self::BoundedStrip { max_rows } => Some(max_rows),
            Self::Unknown | Self::FullFrame => None,
        }
    }
}

/// How an encoder acquires input, independently of when encoded bytes appear.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum InputRequirement {
    /// One ordered row traversal through `push_rows`. This may still buffer
    /// the whole image internally; it is not a retained-memory bound.
    Rows,
    /// A complete raster through `encode`. A row driver cannot execute it.
    WholeRaster,
    /// Encoder-driven repeated traversal. Requires a replay-capable driver;
    /// ordinary `push_rows` does not implement this protocol.
    Replay(SourcePasses),
}

/// The pass in which output may first become available.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum OutputPhase {
    /// Bytes may appear in any pass; timing counts rows within an emitting pass.
    AnyPass,
    /// No bytes before the final source pass. Timing counts rows within that
    /// pass, not rows accumulated across analysis passes.
    FinalPass,
}

/// Materialized color carriers the encoder commits to emitting.
///
/// Unlike a color-policy intent, ICC bytes here are already available. This
/// does not certify that a profile is free of private data or qualify other
/// metadata channels. `EncodePlan::carriers == None` means unknown, not absent.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct ColorCarriers {
    /// Exact ICC payload, excluding container framing; `None` means none emitted.
    pub icc: Option<Arc<[u8]>>,
    /// Native CICP carrier, if emitted.
    pub cicp: Option<Cicp>,
}

impl fmt::Debug for ColorCarriers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ColorCarriers")
            .field("icc_bytes", &self.icc.as_ref().map(|icc| icc.len()))
            .field("cicp", &self.cicp)
            .finish()
    }
}

impl ColorCarriers {
    /// Declare exact materialized carriers, including confirmed absence.
    pub fn new(icc: Option<Arc<[u8]>>, cicp: Option<Cicp>) -> Self {
        Self { icc, cicp }
    }
}

/// Spatial effects of this retained job, separate from compression fidelity.
///
/// Applying `applied` to the supplied raster, then interpreting its output
/// orientation, must preserve the input's displayed orientation. Dimensions
/// describe visible stored samples, not codec block padding or a video aperture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct OrientationPlan {
    /// Intrinsic orientation of the supplied samples, from effective metadata.
    pub input: crate::Orientation,
    /// Spatial transform the encoder applies to the samples themselves.
    pub applied: crate::Orientation,
    /// Intrinsic orientation carried by the encoded output.
    pub output: crate::Orientation,
}
impl OrientationPlan {
    /// Keep sample order and carry the intrinsic orientation.
    pub const fn preserved(input: crate::Orientation) -> Self {
        Self {
            input,
            applied: crate::Orientation::Identity,
            output: input,
        }
    }
    /// Transform samples to their displayed orientation and carry identity.
    pub const fn baked(input: crate::Orientation) -> Self {
        Self {
            input,
            applied: input,
            output: crate::Orientation::Identity,
        }
    }
    /// Visible stored geometry after the reported spatial transform.
    pub const fn stored_dimensions(self, width: u32, height: u32) -> (u32, u32) {
        self.applied.output_dimensions(width, height)
    }
    /// Refuse contradictory transforms; this does not inspect native output.
    pub fn validate(self) -> Result<(), EncodePlanError> {
        if self.applied.then(self.output) != self.input {
            return Err(EncodePlanError::Orientation);
        }
        Ok(())
    }
}

/// Facts from the retained effective job, before native pixel/workspace startup.
///
/// Planning may validate and materialize bounded metadata. It must not read
/// source pixels, publish bytes, start workers or allocate native image state.
/// These facts do not imply a workspace or output-wait memory bound.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct EncodePlan {
    /// Executable input protocol.
    pub input: InputRequirement,
    /// Byte availability, independent of input retention.
    pub timing: OutputTiming,
    /// Which source pass can begin producing bytes.
    pub output_phase: OutputPhase,
    /// Raw/intermediate input retention independently of output timing.
    pub retention: InputRetention,
    /// Exact output color carriers, or unreported evidence.
    pub carriers: Option<ColorCarriers>,
    /// Qualified spatial effects; None is unknown, never implicit preservation.
    pub orientation: Option<OrientationPlan>,
}

impl EncodePlan {
    /// A single ordered row pass, with color-carrier evidence initially unknown.
    pub const fn rows(timing: OutputTiming) -> Self {
        Self {
            input: InputRequirement::Rows,
            timing,
            output_phase: OutputPhase::FinalPass,
            retention: InputRetention::Unknown,
            carriers: None,
            orientation: None,
        }
    }

    /// A complete-raster input with output returned at finish.
    pub const fn whole_raster() -> Self {
        Self {
            input: InputRequirement::WholeRaster,
            timing: OutputTiming::AT_FINISH,
            output_phase: OutputPhase::FinalPass,
            retention: InputRetention::FullFrame,
            carriers: None,
            orientation: None,
        }
    }

    /// Repeated encoder-driven source passes. This declares facts; it does not
    /// make the existing row-push protocol capable of replay.
    pub const fn replay(
        passes: SourcePasses,
        timing: OutputTiming,
        output_phase: OutputPhase,
    ) -> Self {
        Self {
            input: InputRequirement::Replay(passes),
            timing,
            output_phase,
            retention: InputRetention::Unknown,
            carriers: None,
            orientation: None,
        }
    }

    /// Declare how much raw or intermediate input state this encoder retains
    /// until finalization.
    pub const fn with_retention(mut self, retention: InputRetention) -> Self {
        self.retention = retention;
        self
    }

    /// Bind exact color carriers. No privacy conclusion follows from this alone.
    pub fn with_carriers(mut self, carriers: ColorCarriers) -> Self {
        self.carriers = Some(carriers);
        self
    }

    /// Bind spatial effects from the same retained job. No memory bound follows.
    pub const fn with_orientation(mut self, orientation: OrientationPlan) -> Self {
        self.orientation = Some(orientation);
        self
    }

    /// Check geometry, output lag and patch access before native startup.
    /// Codec-specific validation remains the planning implementation's duty.
    pub fn validate(&self, declaration: &EncodeDeclaration) -> Result<(), EncodePlanError> {
        if let Some(orientation) = self.orientation {
            orientation.validate()?;
        }
        declaration
            .validate_exact_depth()
            .map_err(|_| EncodePlanError::ExactDepth)?;
        if declaration.width == 0 || declaration.height == 0 {
            return Err(EncodePlanError::Dimensions);
        }
        if self
            .timing
            .lag_rows()
            .is_some_and(|lag| lag >= declaration.height)
        {
            return Err(EncodePlanError::OutputLag);
        }
        if self.timing.patches_at_finish() && declaration.access != OutputAccess::SeekBack {
            return Err(EncodePlanError::DestinationAccess);
        }
        if self.input == InputRequirement::WholeRaster
            && (self.timing.streams() || self.retention.is_bounded())
        {
            return Err(EncodePlanError::InputProtocol);
        }
        Ok(())
    }

    /// Verify startup reproduced every admitted fact before any source read or
    /// publication. Callers retain the same job and declaration between calls.
    pub fn validate_started(&self, observed: &Self) -> Result<(), EncodePlanError> {
        if self != observed {
            return Err(EncodePlanError::Changed);
        }
        Ok(())
    }
}

/// A contradictory or changed encode plan. Backend errors keep their own type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum EncodePlanError {
    /// Zero dimensions.
    Dimensions,
    /// A nonpositive or reversed pass range.
    PassRange,
    /// Streaming lag cannot hold the entire image.
    OutputLag,
    /// Required patches cannot be applied to this destination.
    DestinationAccess,
    /// The reported input and output protocols disagree.
    InputProtocol,
    /// Native startup differs from the admitted plan.
    Changed,
    /// Exact-depth assertion contradicts the descriptor or uses an unsupported layout.
    /// [`EncodeDeclaration::validate_exact_depth`] retains the detailed verifier error.
    ExactDepth,
    /// Applied and carried orientations contradict the input interpretation.
    Orientation,
}

impl fmt::Display for EncodePlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Orientation => "encode spatial effects change the displayed orientation",
            Self::Dimensions => "encode declaration has zero dimensions",
            Self::PassRange => "encode source-pass range is invalid",
            Self::OutputLag => "encode output lag holds the entire image",
            Self::DestinationAccess => "encode patches require seek-back output",
            Self::InputProtocol => "encode input and output protocols disagree",
            Self::Changed => "encode startup changed the admitted plan",
            Self::ExactDepth => "encode exact-depth claim is incompatible with its descriptor",
        })
    }
}
impl core::error::Error for EncodePlanError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_and_hdr_can_be_omitted_independently_but_cannot_be_added_or_changed() {
        use zenpixels::ContentLightLevel;
        let pixels = PixelView::from_bytes(&[0; 3], 1, 1, PixelFormat::RGB8_SRGB).unwrap();
        let bare = EncodeDeclaration::from_view(&pixels);
        let origin = ColorOrigin::from_cicp(Cicp::SRGB);
        let light = HdrMetadata::new(Some(ContentLightLevel::new(1000, 250)), None);
        let color_only = pixels.reborrow().with_origin(&origin);
        let hdr_only = pixels.reborrow().with_hdr(light.clone());
        let image = color_only.reborrow().with_hdr(light);
        let declared = EncodeDeclaration::from_view(&image);

        assert!(declared.accepts_provenance(&color_only));
        assert!(declared.accepts_provenance(&hdr_only));
        assert!(!bare.accepts_provenance(&color_only));
        assert!(!bare.accepts_provenance(&hdr_only));

        let assumed = ColorOrigin::assumed();
        assert!(declared.accepts_provenance(&pixels.reborrow().with_origin(&assumed)));
        let changed = ColorOrigin::from_cicp(Cicp::new(9, 16, 0, true));
        assert!(!declared.accepts_provenance(&hdr_only.with_origin(&changed)));
        let changed = HdrMetadata::new(Some(ContentLightLevel::new(900, 250)), None);
        assert!(!declared.accepts_provenance(&color_only.with_hdr(changed)));
    }

    #[test]
    fn legacy_marker_needs_a_declared_legacy_format_or_origin() {
        use zenpixels::{ColorOrigin, Gamma, Transfer};
        let gamma = Gamma::from_encoding_gamma(0.45455).unwrap();
        let format = PixelFormat::RGB8_SRGB
            .with_transfer(Transfer::Gamma(gamma))
            .unwrap();
        let origin = ColorOrigin::gama_chrm();
        for (format, expected) in [(format, true), (PixelFormat::RGB8_SRGB, false)] {
            let plain = PixelView::from_bytes(&[0; 3], 1, 1, &format).unwrap();
            let tagged = plain.reborrow().with_origin(&origin);
            let decl = EncodeDeclaration::from_view(&plain);
            assert_eq!(decl.accepts_provenance(&tagged), expected);
            assert!(EncodeDeclaration::from_view(&tagged).accepts_provenance(&tagged));
        }
    }

    #[test]
    fn default_diagnostics_do_not_dump_opaque_profiles() {
        let mut profile = [88; 2048];
        profile[..132].fill(0);
        profile[..4].copy_from_slice(&132u32.to_be_bytes());
        profile[12..20].copy_from_slice(b"mntrRGB ");
        profile[36..40].copy_from_slice(b"acsp");
        let profile: Arc<[u8]> = Arc::from(profile);
        let context = ColorSpace::icc(
            profile.clone(),
            3,
            zenpixels::AlphaMode::None,
            zenpixels::RenderingIntent::RelativeColorimetric,
        );
        let declaration = EncodeDeclaration::new(3, 4, PixelFormat::RGB8_SRGB)
            .with_color(context)
            .unwrap();
        let carriers = ColorCarriers::new(Some(profile), None);
        let rendered = alloc::format!("{declaration:?} {carriers:?}");
        assert!(rendered.len() < 1024);
        assert!(!rendered.contains("88, 88"));
        assert!(rendered.contains("2048"));
    }

    #[test]
    fn finite_budget_requires_the_maximum_not_the_minimum() {
        assert!(SourcePasses::new(0, Some(1)).is_err());
        assert!(SourcePasses::new(5, Some(2)).is_err());
        let bounded = SourcePasses::new(2, Some(5)).unwrap();
        assert!(!bounded.fits(2));
        assert!(bounded.fits(5));
        assert!(!SourcePasses::new(2, None).unwrap().fits(u32::MAX));
        assert!(SourcePasses::ONCE.fits(1));
        assert!(!SourcePasses::ONCE.fits(0));
    }

    #[test]
    fn declaration_refuses_impossible_lag_and_patch_access() {
        let declaration = EncodeDeclaration::new(7, 9, PixelFormat::RGB8_SRGB);
        let plan = EncodePlan::rows(OutputTiming::streaming(9));
        assert_eq!(plan.validate(&declaration), Err(EncodePlanError::OutputLag));
        let plan = EncodePlan::rows(OutputTiming::AT_FINISH.with_patches());
        assert_eq!(
            plan.validate(&declaration),
            Err(EncodePlanError::DestinationAccess)
        );
        assert!(
            plan.validate(&declaration.clone().with_access(OutputAccess::SeekBack))
                .is_ok()
        );
        let mut raster = EncodePlan::whole_raster();
        raster.timing = OutputTiming::streaming(0);
        assert_eq!(
            raster.validate(&declaration),
            Err(EncodePlanError::InputProtocol)
        );
    }

    #[test]
    fn startup_comparison_includes_input_phase_and_exact_carriers() {
        let plan = EncodePlan::rows(OutputTiming::AT_FINISH).with_carriers(ColorCarriers::new(
            Some(Arc::from([1, 2, 3])),
            Some(Cicp::DISPLAY_P3),
        ));
        assert!(plan.validate_started(&plan.clone()).is_ok());
        let mut changed = plan.clone();
        changed.carriers.as_mut().unwrap().icc = Some(Arc::from([1, 2, 4]));
        assert_eq!(
            plan.validate_started(&changed),
            Err(EncodePlanError::Changed)
        );
        let mut changed = plan.clone();
        changed.input = InputRequirement::WholeRaster;
        assert_eq!(
            plan.validate_started(&changed),
            Err(EncodePlanError::Changed)
        );
        let mut changed = plan.clone();
        changed.output_phase = OutputPhase::AnyPass;
        assert_eq!(
            plan.validate_started(&changed),
            Err(EncodePlanError::Changed)
        );
        let mut changed = plan.clone();
        changed.carriers = None;
        assert_eq!(
            plan.validate_started(&changed),
            Err(EncodePlanError::Changed)
        );
        assert_ne!(
            EncodePlan::whole_raster().carriers,
            Some(ColorCarriers::default())
        );
        assert_eq!(
            EncodePlan::whole_raster().retention,
            InputRetention::FullFrame
        );
        let bounded = plan
            .clone()
            .with_retention(InputRetention::bounded_strip(8));
        assert!(bounded.retention.is_bounded());
        assert_eq!(bounded.retention.max_retained_rows(), Some(8));
        assert_eq!(
            plan.validate_started(&bounded),
            Err(EncodePlanError::Changed)
        );
        let invalid_whole =
            EncodePlan::whole_raster().with_retention(InputRetention::bounded_strip(16));
        assert_eq!(
            invalid_whole.validate(&EncodeDeclaration::new(8, 8, PixelFormat::RGB8_SRGB)),
            Err(EncodePlanError::InputProtocol)
        );
    }
}

#[cfg(test)]
mod orientation_tests {
    use super::*;
    use crate::Orientation;
    const ALL: [Orientation; 8] = [
        Orientation::Identity,
        Orientation::FlipH,
        Orientation::Rotate180,
        Orientation::FlipV,
        Orientation::Transpose,
        Orientation::Rotate90,
        Orientation::Transverse,
        Orientation::Rotate270,
    ];

    #[test]
    fn orientation_plan_matches_coordinate_composition() {
        for input in ALL {
            for applied in ALL {
                for output in ALL {
                    let plan = OrientationPlan {
                        input,
                        applied,
                        output,
                    };
                    let (w, h) = plan.stored_dimensions(3, 2);
                    let mut same = output.output_dimensions(w, h) == input.output_dimensions(3, 2);
                    for y in 0..2 {
                        for x in 0..3 {
                            let (sx, sy) = applied.map_pixel_coordinates((x, y), (3, 2));
                            same &= output.map_pixel_coordinates((sx, sy), (w, h))
                                == input.map_pixel_coordinates((x, y), (3, 2));
                        }
                    }
                    assert_eq!(plan.validate().is_ok(), same, "{plan:?}");
                }
            }
        }
    }

    #[test]
    fn spatial_evidence_is_unknown_by_default_and_stable_through_startup() {
        let declaration = EncodeDeclaration::new(3, 2, PixelFormat::RGB8_SRGB);
        let empty = EncodePlan::whole_raster();
        assert_eq!(empty.orientation, None);
        for input in ALL {
            let preserve = empty
                .clone()
                .with_orientation(OrientationPlan::preserved(input));
            let bake = empty
                .clone()
                .with_orientation(OrientationPlan::baked(input));
            assert_eq!(
                preserve.orientation.unwrap().stored_dimensions(3, 2),
                (3, 2)
            );
            assert_eq!(
                bake.orientation.unwrap().stored_dimensions(3, 2),
                input.output_dimensions(3, 2)
            );
            preserve.validate(&declaration).unwrap();
            bake.validate(&declaration).unwrap();
            assert_eq!(
                preserve.validate_started(&empty),
                Err(EncodePlanError::Changed)
            );
            if input != Orientation::Identity {
                assert_eq!(
                    preserve.validate_started(&bake),
                    Err(EncodePlanError::Changed)
                );
            }
        }
    }
}
