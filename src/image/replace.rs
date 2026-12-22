//! Replace packed color without copying or detaching auxiliary mappings.
use super::*;

fn alloc_fail(e: alloc::collections::TryReserveError) -> Failure {
    fail(OutputError::Mapping(crate::frame::MapError::Backend(
        Box::new(e),
    )))
}

fn clone_applied_spot_meaning(aux: &Auxiliary, linear_rgba: [f32; 4]) -> Result<Meaning, Failure> {
    let mut name = String::new();
    name.try_reserve_exact(aux.name.len()).map_err(alloc_fail)?;
    name.push_str(&aux.name);
    Ok(Meaning::Auxiliary(Auxiliary {
        kind: AuxiliaryKind::SpotColor {
            linear_rgba,
            contribution: ColorContribution::Applied,
        },
        name,
        source_sample_format: aux.source_sample_format.clone(),
        source_dim_shift: aux.source_dim_shift,
    }))
}

// Only previously or newly rendered spots need replacement meanings. Read each
// once from the original storage, so repeated replacements never form a chain.
impl AuxiliarySource {
    fn applied_meanings(
        &self,
        mapped: &dyn MappedImage,
        requested: &[usize],
        count: usize,
    ) -> Result<Vec<(usize, Meaning)>, Failure> {
        let previous = self.applied_spots.as_deref().map_or(&[][..], Vec::as_slice);
        // Any longer selection already contains an invalid or duplicate entry
        // in this prefix. Bound scratch space by the image's actual plane count.
        let requested = &requested[..requested.len().min(count.saturating_add(1))];
        let mut planes = Vec::new();
        planes
            .try_reserve_exact(previous.len().saturating_add(requested.len()))
            .map_err(alloc_fail)?;
        planes.extend(previous.iter().map(|(i, _)| i + 1));
        planes.extend_from_slice(requested);
        planes.sort_unstable();

        let mut overrides = Vec::new();
        overrides
            .try_reserve_exact(planes.len())
            .map_err(alloc_fail)?;
        let mut last = None;
        for plane in planes {
            let invalid = |reason| fail(OutputError::SpotPlane { plane, reason });
            let index = plane
                .checked_sub(1)
                .ok_or_else(|| invalid(SpotPlaneError::NotSpotColor))?;
            if index >= count {
                return Err(invalid(SpotPlaneError::Absent));
            }
            if last == Some(plane) {
                return Err(invalid(
                    if previous.binary_search_by_key(&index, |(i, _)| *i).is_ok() {
                        SpotPlaneError::AlreadyApplied
                    } else {
                        SpotPlaneError::Duplicate
                    },
                ));
            }
            last = Some(plane);
            let original = mapped
                .plane(self.first + index)?
                .ok_or_else(|| fail(OutputError::MissingPlane))?;
            let Meaning::Auxiliary(
                aux @ Auxiliary {
                    kind:
                        AuxiliaryKind::SpotColor {
                            linear_rgba,
                            contribution,
                        },
                    ..
                },
            ) = original.meaning
            else {
                return Err(invalid(SpotPlaneError::NotSpotColor));
            };
            if *contribution == ColorContribution::Applied {
                return Err(invalid(SpotPlaneError::AlreadyApplied));
            }
            overrides.push((index, clone_applied_spot_meaning(aux, *linear_rgba)?));
        }
        Ok(overrides)
    }
}

impl ImageOutput {
    /// Replace packed color while retaining the original auxiliary planes.
    ///
    /// The adapter must supply color for the same stored coordinates. This is
    /// for color/format conversion, not cropping, orientation, resampling or
    /// auxiliary rendering. Geometry, placement, timing, orientation, original
    /// auxiliary interpretation and opaque source facts remain unchanged. The
    /// new color's descriptor and context describe its actual output samples.
    /// Only `owner.pixels()` is used; auxiliary methods on `owner` are not adopted.
    ///
    /// Both owners keep their original storage charges. When auxiliaries exist,
    /// a separable auxiliary owner can release the old color allocation. An
    /// inseparable backend retains its complete original owner. This method
    /// does not copy planes to split an allocation. Further replacements release previous
    /// replacement colors instead of accumulating a chain. Without auxiliaries,
    /// the original storage is released unless another image retains it.
    ///
    /// Mapping guards keep the original auxiliary views alive and preserve typed
    /// native failures. Construction and later mapping check the frozen layout
    /// and color contracts. Failure drops this consumed image and the supplied
    /// owner; independent clones remain valid. This neither runs a transform nor
    /// grants publication/privacy permission, and it does not bound workspace.
    pub fn replace_packed_color<P: PackedImageOwner + 'static>(
        self,
        owner: P,
    ) -> Result<Self, At<OutputError>> {
        self.replace_packed_color_inner(owner, &[])
    }

    /// Record which spot planes the caller has already composited into `owner`.
    ///
    /// Supply indices from [`MappedImage::plane`]. The primary is plane zero.
    /// Each selected plane must be a distinct, existing spot plane marked
    /// [`ColorContribution::Separate`]. Invalid selections return [`OutputError::SpotPlane`].
    ///
    /// The returned image marks these spots [`ColorContribution::Applied`] and
    /// shares their original coverage samples. Earlier clones retain their original
    /// state. Further [`Self::replace_packed_color`] calls preserve the updated state.
    /// This method only records the caller's work. It does no compositing.
    pub fn replace_packed_color_with_applied_spots<P: PackedImageOwner + 'static>(
        self,
        owner: P,
        applied_spot_planes: &[usize],
    ) -> Result<Self, At<OutputError>> {
        self.replace_packed_color_inner(owner, applied_spot_planes)
    }

    fn replace_packed_color_inner<P: PackedImageOwner + 'static>(
        self,
        owner: P,
        applied_spot_planes: &[usize],
    ) -> Result<Self, At<OutputError>> {
        let facts = self.storage.facts();
        if facts.packed.is_none() {
            return Err(fail(OutputError::NotPackedColor));
        }
        let color = Self::from_packed_owner(owner, Vec::new(), (*self.interpretation).clone())?;
        let storage = if facts.auxiliaries == 0 {
            if let Some(&plane) = applied_spot_planes.first() {
                let reason = if plane == 0 {
                    SpotPlaneError::NotSpotColor
                } else {
                    SpotPlaneError::Absent
                };
                return Err(fail(OutputError::SpotPlane { plane, reason }));
            }
            color.storage
        } else {
            let mut auxiliaries =
                self.storage
                    .auxiliary_source()?
                    .unwrap_or_else(|| AuxiliarySource {
                        storage: self.storage.clone(),
                        first: 1,
                        applied_spots: None,
                    });
            // Validate the currently held native mapping before publishing the
            // composition. The temporary guard never escapes construction.
            let mapped = auxiliaries.storage.map()?;
            if !applied_spot_planes.is_empty() {
                let overrides = auxiliaries.applied_meanings(
                    &*mapped,
                    applied_spot_planes,
                    facts.auxiliaries,
                )?;
                auxiliaries.applied_spots = Some(Arc::new(overrides));
            }
            drop(mapped);
            Arc::new(ColorReplacement {
                color: color.storage,
                auxiliaries,
            })
        };
        Ok(Self {
            storage,
            interpretation: self.interpretation,
        })
    }
}

struct ColorReplacement {
    color: Arc<dyn ImageStorage>,
    auxiliaries: AuxiliarySource,
}
impl ImageStorage for ColorReplacement {
    fn facts(&self) -> SampleFacts {
        let mut facts = self.auxiliaries.storage.facts();
        facts.packed = self.color.facts().packed;
        facts.planes = 1 + facts.auxiliaries;
        if let Some(ref overrides) = self.auxiliaries.applied_spots {
            facts.applied_spot_colors += overrides.len();
        }
        facts
    }
    fn map(&self) -> Result<Box<dyn MappedImage + '_>, Failure> {
        Ok(Box::new(ReplacementMap {
            color: self.color.map()?,
            auxiliaries: self.auxiliaries.storage.map()?,
            first: self.auxiliaries.first,
            applied_spots: self.auxiliaries.applied_spots.as_deref().map(Vec::as_slice),
        }))
    }
    fn auxiliary_source(&self) -> Result<Option<AuxiliarySource>, Failure> {
        Ok(Some(self.auxiliaries.clone()))
    }
}
struct ReplacementMap<'a> {
    color: Box<dyn MappedImage + 'a>,
    auxiliaries: Box<dyn MappedImage + 'a>,
    first: usize,
    applied_spots: Option<&'a [(usize, Meaning)]>,
}
impl MappedImage for ReplacementMap<'_> {
    fn plane_count(&self) -> usize {
        1 + self.auxiliaries.plane_count() - self.first
    }
    fn plane(&self, index: usize) -> Result<Option<Plane<'_>>, At<OutputError>> {
        if index == 0 {
            self.color.plane(0)
        } else {
            let aux_index = index - 1;
            let mut plane = self.auxiliaries.plane(aux_index + self.first)?;
            if let (Some(plane), Some(overrides)) = (&mut plane, self.applied_spots)
                && let Ok(found) = overrides.binary_search_by_key(&aux_index, |(i, _)| *i)
            {
                plane.meaning = &overrides[found].1;
            }
            Ok(plane)
        }
    }
}
