//! Keep a caller-defined immutable packed owner through shared image publication.
use super::*;
use zenpixels::{HdrMetadata, PixelFormat};

/// An immutable owner of scalar auxiliary planes independent of packed color.
///
/// Returned views and any storage charges stay alive through this owner. A
/// retained owner must expose the same samples and indices as the original
/// [`PackedImageOwner`]. It may share backing storage, but must not borrow that
/// original owner. This is an optional implementor mechanism, not a policy hook.
pub trait AuxiliaryImageOwner: Send + Sync {
    /// Borrow a scalar plane; `None` for a declared index is a missing-plane error.
    fn auxiliary(&self, index: usize) -> Result<Option<ValueSlice<'_>>, At<OutputError>>;
}

/// Immutable CPU-mappable packed pixels and optional scalar auxiliary planes.
///
/// Implementors retain the backing allocations, color context and any admission
/// charges. Every mapping must refer to the same immutable samples and declared
/// interpretation for the lifetime of this owner. Borrowed views cannot outlive
/// it. An image's clones keep this owner alive until the last image drops.
///
/// This is an adapter ownership mechanism, not another policy callback. Mapping
/// may fail with an original backend cause through [`super::OutputError::Mapping`].
/// A backend requiring a temporary component-plane lock uses
/// [`crate::frame::Picture`] instead.
pub trait PackedImageOwner: Send + Sync {
    /// Borrow the packed color pixels and their actual color context.
    fn pixels(&self) -> Result<PixelView<'_>, At<OutputError>>;

    /// Borrow the scalar values for the supplied auxiliary index. Indices start
    /// at zero and correspond to the roles passed to `from_packed_owner`.
    /// `None` for a declared index is a typed missing-plane failure.
    fn auxiliary(&self, _index: usize) -> Result<Option<ValueSlice<'_>>, At<OutputError>> {
        Ok(None)
    }

    /// Retain the same immutable auxiliaries without requiring this color owner.
    ///
    /// Color replacement calls this automatically when auxiliary planes exist.
    /// Return `None` when they cannot be retained separately; the complete
    /// original owner then stays alive. An error is preserved and aborts the
    /// replacement without fallback. No pixels may change or be copied here.
    /// Independent image clones still retain the original owner and its charges.
    fn retain_auxiliaries(&self) -> Result<Option<Arc<dyn AuxiliaryImageOwner>>, At<OutputError>> {
        Ok(None)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ValueLayout {
    width: u32,
    height: u32,
    stride: usize,
    channel: SampleType,
    grid: AuxiliaryGrid,
}
impl From<ValueSlice<'_>> for ValueLayout {
    fn from(value: ValueSlice<'_>) -> Self {
        Self {
            width: value.width,
            height: value.height,
            stride: value.stride,
            channel: value.channel,
            grid: value.grid,
        }
    }
}

struct Held<P> {
    owner: P,
    width: u32,
    height: u32,
    stride: usize,
    descriptor: PixelFormat,
    hdr: HdrMetadata,
    extras: Arc<Vec<(Meaning, ValueLayout)>>,
}

impl ImageOutput {
    /// Retain a native or admitted packed owner without copying its samples.
    ///
    /// Roles and interpretation are frozen here. Construction checks every
    /// declared plane; later mappings check that layout and color interpretation
    /// still agree. Auxiliary planes keep their own dimensions and sample type.
    /// The owner remains responsible for immutable sample contents.
    ///
    /// A storage budget is enforced by the supplied owner. This constructor does
    /// not retroactively admit existing allocations or bound native workspace.
    /// Small owner/metadata allocations remain outside a managed payload budget.
    pub fn from_packed_owner<P: PackedImageOwner + 'static>(
        owner: P,
        auxiliaries: Vec<Auxiliary>,
        interpretation: ImageInterpretation,
    ) -> Result<Self, At<OutputError>> {
        if interpretation.presentation.is_some() && interpretation.source_frame.is_none() {
            return Err(fail(OutputError::Interpretation));
        }
        Self::adopt_packed_owner(owner, auxiliaries, interpretation)
    }

    /// Adopt explicitly converted pixels for the source frame's visible crop.
    ///
    /// Adapter boundary: this does not perform or certify conversion. The owner
    /// must supply packed color for exactly the source crop, preserving its
    /// stored coordinates. Its descriptor/context must describe the actual
    /// converted samples; `orientation` explicitly describes their residual
    /// orientation. No native render-size scaling is implied. Only the owner's
    /// packed pixels are adopted; its auxiliary methods are not used.
    ///
    /// Exact timing and presentation are retained. Native component facts move
    /// to [`Self::source_frame`], separate from current packed interpretation.
    /// The consumed frame's pixel owner is released; independent clones remain
    /// valid. Owner allocation charges survive adoption and image cloning.
    /// This runs no publication/privacy policy and admits no native workspace.
    pub fn from_frame_pixels<P: PackedImageOwner + 'static>(
        frame: Frame,
        owner: P,
        orientation: Orientation,
    ) -> Result<Self, At<OutputError>> {
        let source = frame.interpretation().clone();
        let g = source.geometry;
        let mut interpretation = ImageInterpretation::packed(
            ImageGeometry {
                canvas_width: g.coded_width,
                canvas_height: g.coded_height,
                region: Rect {
                    x: g.crop.x,
                    y: g.crop.y,
                    width: g.crop.width,
                    height: g.crop.height,
                },
            },
            orientation,
        );
        interpretation.timing = Some(frame.timing());
        interpretation.presentation = Some(frame.presentation());
        interpretation.source_frame = Some(source);
        Self::from_packed_owner(owner, Vec::new(), interpretation)
    }

    pub(super) fn adopt_packed_owner<P: PackedImageOwner + 'static>(
        owner: P,
        auxiliaries: Vec<Auxiliary>,
        interpretation: ImageInterpretation,
    ) -> Result<Self, At<OutputError>> {
        let g = interpretation.geometry;
        g.validate().map_err(|e| fail(OutputError::Region(e)))?;
        if let Some(placement) = interpretation.placement {
            placement
                .visible(g)
                .map_err(|e| fail(OutputError::Placement(e)))?;
        }
        if interpretation.orientation.is_none() || interpretation.signal.is_some() {
            return Err(fail(OutputError::Interpretation));
        }
        let pixels = owner.pixels()?;
        let (width, height) = (pixels.width(), pixels.height());
        if (width, height) != (g.region.width, g.region.height) {
            return Err(fail(OutputError::Geometry));
        }
        let descriptor = pixels.format().clone();
        let stride = pixels.stride_bytes();
        let hdr = pixels.hdr();
        let mut extras = Vec::new();
        extras.try_reserve_exact(auxiliaries.len()).map_err(|e| {
            fail(OutputError::Mapping(crate::frame::MapError::Backend(
                Box::new(e),
            )))
        })?;
        for (index, role) in auxiliaries.into_iter().enumerate() {
            let values = owner
                .auxiliary(index)?
                .ok_or_else(|| fail(OutputError::MissingPlane))?;
            check_auxiliary_grid(index, values, (width, height))?;
            extras.push((Meaning::Auxiliary(role), ValueLayout::from(values)));
        }
        Ok(Self {
            storage: Arc::new(Held {
                owner,
                width,
                height,
                stride,
                descriptor,
                hdr,
                extras: Arc::new(extras),
            }),
            interpretation: Arc::new(interpretation),
        })
    }
}

impl<P: PackedImageOwner> Held<P> {
    fn values(&self, index: usize) -> Result<ValueSlice<'_>, At<OutputError>> {
        let values = self
            .owner
            .auxiliary(index)?
            .ok_or_else(|| fail(OutputError::MissingPlane))?;
        if values.grid != self.extras[index].1.grid {
            return Err(fail(OutputError::AuxiliaryGrid {
                index,
                expected: self.extras[index].1.grid,
                actual: values.grid,
                color_dimensions: (self.width, self.height),
                auxiliary_dimensions: (values.width, values.height),
            }));
        }
        if ValueLayout::from(values) != self.extras[index].1 {
            return Err(fail(OutputError::Geometry));
        }
        Ok(values)
    }
}

struct HeldMap<'a, P> {
    held: &'a Held<P>,
    pixels: PixelView<'a>,
}
impl<P: PackedImageOwner> ImageStorage for Held<P> {
    fn auxiliary_source(&self) -> Result<Option<AuxiliarySource>, Failure> {
        let Some(owner) = self.owner.retain_auxiliaries()? else {
            return Ok(None);
        };
        Ok(Some(AuxiliarySource {
            storage: Arc::new(AuxiliaryOnly {
                owner,
                extras: self.extras.clone(),
                color_dimensions: (self.width, self.height),
            }),
            first: 0,
        }))
    }
    fn facts(&self) -> SampleFacts {
        SampleFacts {
            packed: Some(self.descriptor.clone()),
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
        let pixels = self.owner.pixels()?;
        if (pixels.width(), pixels.height(), pixels.stride_bytes())
            != (self.width, self.height, self.stride)
        {
            return Err(fail(OutputError::Geometry));
        }
        if pixels.format() != &self.descriptor || pixels.hdr() != self.hdr {
            return Err(fail(OutputError::Interpretation));
        }
        for index in 0..self.extras.len() {
            self.values(index)?;
        }
        Ok(Box::new(HeldMap { held: self, pixels }))
    }
}

struct AuxiliaryOnly {
    owner: Arc<dyn AuxiliaryImageOwner>,
    extras: Arc<Vec<(Meaning, ValueLayout)>>,
    color_dimensions: (u32, u32),
}
impl AuxiliaryOnly {
    fn values(&self, index: usize) -> Result<ValueSlice<'_>, Failure> {
        let values = self
            .owner
            .auxiliary(index)?
            .ok_or_else(|| fail(OutputError::MissingPlane))?;
        if values.grid != self.extras[index].1.grid {
            return Err(fail(OutputError::AuxiliaryGrid {
                index,
                expected: self.extras[index].1.grid,
                actual: values.grid,
                color_dimensions: self.color_dimensions,
                auxiliary_dimensions: (values.width, values.height),
            }));
        }
        if ValueLayout::from(values) != self.extras[index].1 {
            return Err(fail(OutputError::Geometry));
        }
        Ok(values)
    }
}
impl ImageStorage for AuxiliaryOnly {
    fn facts(&self) -> SampleFacts {
        SampleFacts {
            packed: None,
            planes: self.extras.len(),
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
        for index in 0..self.extras.len() {
            self.values(index)?;
        }
        Ok(Box::new(AuxiliaryMap(self)))
    }
}
struct AuxiliaryMap<'a>(&'a AuxiliaryOnly);
impl MappedImage for AuxiliaryMap<'_> {
    fn plane_count(&self) -> usize {
        self.0.extras.len()
    }
    fn plane(&self, index: usize) -> Result<Option<Plane<'_>>, Failure> {
        let Some((meaning, _)) = self.0.extras.get(index) else {
            return Ok(None);
        };
        Ok(Some(Plane {
            meaning,
            samples: Samples::Values(self.0.values(index)?),
        }))
    }
}

impl<P: PackedImageOwner> MappedImage for HeldMap<'_, P> {
    fn plane_count(&self) -> usize {
        1 + self.held.extras.len()
    }
    fn plane(&self, index: usize) -> Result<Option<Plane<'_>>, At<OutputError>> {
        if index == 0 {
            return Ok(Some(Plane {
                meaning: &Meaning::Color,
                samples: Samples::Pixels(self.pixels.clone()),
            }));
        }
        let Some((meaning, _)) = self.held.extras.get(index - 1) else {
            return Ok(None);
        };
        Ok(Some(Plane {
            meaning,
            samples: Samples::Values(self.held.values(index - 1)?),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use core::sync::atomic::{AtomicU8, Ordering};

    struct ChangingOwner {
        mode: Arc<AtomicU8>,
        pixels: Vec<u8>,
        values: Vec<u8>,
    }
    #[derive(Debug)]
    struct Backend(&'static str);
    impl fmt::Display for Backend {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.0)
        }
    }
    impl core::error::Error for Backend {}
    impl PackedImageOwner for ChangingOwner {
        fn pixels(&self) -> Result<PixelView<'_>, At<OutputError>> {
            let mode = self.mode.load(Ordering::SeqCst);
            if mode == 6 {
                return Err(fail(OutputError::Mapping(crate::frame::MapError::Backend(
                    Box::new(At::wrap(Backend("private backend payload"))),
                ))));
            }
            let descriptor = if mode == 3 {
                let mut icc = [0u8; 132];
                icc[0..4].copy_from_slice(&132u32.to_be_bytes());
                icc[12..16].copy_from_slice(b"mntr");
                icc[16..20].copy_from_slice(b"RGB ");
                icc[20..24].copy_from_slice(b"XYZ ");
                icc[36..40].copy_from_slice(b"acsp");
                PixelFormat::new(
                    zenpixels::SampleLayout::RGB8,
                    zenpixels::ColorSpace::Icc {
                        profile: Arc::from(icc),
                        color_channels: 3,
                        alpha: AlphaMode::None,
                        intent: zenpixels::RenderingIntent::RelativeColorimetric,
                    },
                )
                .unwrap()
            } else if mode == 2 {
                PixelFormat::RGB8_SRGB
                    .with_transfer(zenpixels::Transfer::Linear)
                    .unwrap()
            } else {
                PixelFormat::RGB8_SRGB
            };
            let pixels = PixelView::new_with_format_cow(
                &self.pixels,
                if mode == 1 { 1 } else { 2 },
                2,
                if mode == 7 { 12 } else { 9 },
                zenpixels::FormatCow::from_owned(descriptor),
            )
            .unwrap();
            Ok(pixels)
        }
        fn auxiliary(&self, index: usize) -> Result<Option<ValueSlice<'_>>, At<OutputError>> {
            if index > 0 || self.mode.load(Ordering::SeqCst) == 4 {
                return Ok(None);
            }
            ValueSlice::new(
                &self.values,
                if self.mode.load(Ordering::SeqCst) == 5 {
                    1
                } else {
                    2
                },
                2,
                12,
                SampleType::F32,
            )
            .map(Some)
        }
    }
    fn roles() -> Vec<Auxiliary> {
        vec![Auxiliary {
            kind: AuxiliaryKind::Depth,
            name: String::new(),
            source_sample_format: SourceSampleFormat::Float {
                bits: 32,
                exponent_bits: 8,
            },
            source_dim_shift: 0,
        }]
    }
    fn interpretation() -> ImageInterpretation {
        ImageInterpretation::packed(
            ImageGeometry {
                canvas_width: 2,
                canvas_height: 2,
                region: Rect {
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 2,
                },
            },
            Orientation::from_exif(1).unwrap(),
        )
    }
    fn owner(mode: u8) -> (ChangingOwner, Arc<AtomicU8>) {
        let mode = Arc::new(AtomicU8::new(mode));
        (
            ChangingOwner {
                mode: mode.clone(),
                pixels: vec![7; 32],
                values: vec![0; 24],
            },
            mode,
        )
    }
    #[test]
    fn packed_owner_refuses_drift_and_keeps_backend_cause() {
        let (storage, mode) = owner(0);
        let image = ImageOutput::from_packed_owner(storage, roles(), interpretation()).unwrap();
        for changed in 1..=7 {
            mode.store(changed, Ordering::SeqCst);
            let error = image.map().err().expect("changed mapping was admitted");
            match changed {
                1 | 5 | 7 => assert!(matches!(error.error(), OutputError::Geometry)),
                2 | 3 => assert!(matches!(error.error(), OutputError::Interpretation)),
                4 => assert!(matches!(error.error(), OutputError::MissingPlane)),
                6 => {
                    assert!(crate::find_cause::<At<Backend>>(&error).is_some());
                    assert!(!alloc::format!("{error}").contains("private backend payload"));
                    assert!(!alloc::format!("{error:?}").contains("private backend payload"));
                }
                _ => unreachable!(),
            }
            mode.store(0, Ordering::SeqCst);
            let map = image.map().unwrap();
            let plane = map.plane(1).unwrap().unwrap();
            assert_eq!(plane.samples.dimensions(), (2, 2));
            assert_eq!(plane.samples.stride_bytes(), 12);
            assert!(map.plane(2).unwrap().is_none());
        }
    }
    #[test]
    fn packed_owner_checks_all_declared_planes_at_construction() {
        for mode in [1, 4, 6] {
            let (storage, _) = owner(mode);
            assert!(ImageOutput::from_packed_owner(storage, roles(), interpretation()).is_err());
        }
        for (width, height, stride, len) in [
            (0, 2, 12, 24),
            (2, 0, 12, 24),
            (2, 2, 7, 24),
            (2, 2, 12, 19),
        ] {
            assert!(
                ValueSlice::new(&[0; 24][..len], width, height, stride, SampleType::F32).is_err()
            );
        }
        let values = ValueSlice::new(&[0; 20], 2, 2, 12, SampleType::F32).unwrap();
        assert_eq!(values.as_strided_bytes().len(), 20);
    }
}
