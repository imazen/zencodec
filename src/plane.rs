//! Planar pixel layouts, views, owned plane storage, and planar layout negotiation.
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

#[cfg(test)]
use zenpixels::BitPacking;
use zenpixels::SampleType;

pub use zenpixels::{
    AlignedSamples, BufferError, LayoutError, PlanarBuf, PlanarLayout, PlanarView, PlanarViewMut,
    PlaneBuf, PlaneFormat, PlaneRole, PlaneView, PlaneViewMut, SampleStride,
};

/// Policy governing planar layout negotiation between a source layout and accepted layouts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PlanarNegotiationPolicy {
    /// Only select an accepted layout that preserves bit depth, chroma resolution, alpha,
    /// and color family without loss (exact match, lossless repack such as I420 ↔ NV12 or
    /// I010 ↔ P010, or lossless widening such as 10-bit → 16-bit or 4:2:0 → 4:4:4).
    #[default]
    LosslessOnly,
    /// Prefer lossless matches first; if none matches, allow requested bit-depth or chroma
    /// subsampling reductions within the same color family while still refusing silent
    /// alpha-plane removal. Neither policy remaps signed and unsigned integers.
    AllowRequestedReduction,
}

/// How an accepted [`PlanarLayout`] matches a native/source layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum PlanarMatchKind {
    /// Identical [`PlanarLayout`] (plane roles, sample types, bit packing, subsampling, siting).
    Exact,
    /// Lossless structural repack with identical precision, subsampling, and roles
    /// (for example 3-plane `Y+Cb+Cr` I420/I010 ↔ 2-plane semi-planar `Y+CbCr` NV12/P010,
    /// plane reordering, or `U10_LSB` ↔ `U10_MSB` bit-shift).
    LosslessRepack,
    /// Lossless widening (higher sample bit depth, less chroma subsampling such as
    /// `4:2:0 → 4:2:2 → 4:4:4`, monochrome → YUV/RGB, or adding an opaque alpha plane).
    LosslessWiden,
    /// Lossy adaptation (narrowed bit depth or increased chroma subsampling), selected only
    /// under [`PlanarNegotiationPolicy::AllowRequestedReduction`].
    LossyAdapt,
}

impl PlanarMatchKind {
    /// Whether this planar match preserves source precision, chroma, and alpha without loss.
    #[inline]
    #[must_use]
    pub const fn is_lossless(self) -> bool {
        !matches!(self, Self::LossyAdapt)
    }
}

/// Selected planar layout from [`negotiate_planar_layout`] or [`negotiate_planar_layout_with_policy`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlanarSelection<'a> {
    /// Accepted layout chosen from the caller slice.
    pub layout: &'a PlanarLayout,
    /// Index of `layout` in the caller slice.
    pub index: usize,
    /// Match quality tier.
    pub kind: PlanarMatchKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlanarFamily {
    Mono,
    Ycbcr,
    Rgb,
    Cmyk,
    Generic,
}

fn plane_effective_bits(pf: PlaneFormat) -> u8 {
    match pf.sample() {
        SampleType::F16 => 11,
        SampleType::F32 => 24,
        SampleType::F64 => 53,
        sample => pf.packing().code_bits(sample),
    }
}

fn layout_family(layout: &PlanarLayout) -> PlanarFamily {
    let mut has_y = false;
    let mut has_chroma = false;
    let mut has_rgb = false;
    let mut has_cmyk = false;
    let mut has_generic = false;
    for pf in layout.planes() {
        let r = pf.role();
        if r == PlaneRole::Y {
            has_y = true;
        } else if matches!(
            r,
            PlaneRole::Cb | PlaneRole::Cr | PlaneRole::CbCr | PlaneRole::CrCb
        ) {
            has_chroma = true;
        } else if matches!(r, PlaneRole::R | PlaneRole::G | PlaneRole::B) {
            has_rgb = true;
        } else if r.is_cmyk() {
            has_cmyk = true;
        } else if r.is_generic() {
            has_generic = true;
        }
    }
    if has_generic {
        PlanarFamily::Generic
    } else if has_cmyk {
        PlanarFamily::Cmyk
    } else if has_rgb {
        PlanarFamily::Rgb
    } else if has_chroma {
        PlanarFamily::Ycbcr
    } else if has_y {
        PlanarFamily::Mono
    } else {
        PlanarFamily::Generic
    }
}

fn layout_has_alpha(layout: &PlanarLayout) -> bool {
    layout.planes().iter().any(|p| p.role() == PlaneRole::Alpha)
}

fn layout_color_bits_min(layout: &PlanarLayout) -> u8 {
    layout
        .planes()
        .iter()
        .filter(|p| p.role() != PlaneRole::Alpha)
        .map(|&p| plane_effective_bits(p))
        .min()
        .unwrap_or(0)
}

fn component_format(layout: &PlanarLayout, role: PlaneRole) -> Option<PlaneFormat> {
    for pf in layout.planes() {
        let r = pf.role();
        if r == role
            || (matches!(role, PlaneRole::Cb | PlaneRole::Cr)
                && matches!(r, PlaneRole::CbCr | PlaneRole::CrCb))
        {
            return Some(*pf);
        }
    }
    None
}

fn layout_storage_bytes_per_luma_px(layout: &PlanarLayout) -> u16 {
    let mut sum: u16 = 0;
    for pf in layout.planes() {
        let (hx, vy) = pf.subsampling_divisors();
        let elems = pf.role().components() as u16;
        let bytes = pf.sample().byte_size() as u16;
        let scaled = (elems * bytes * 4) / (u16::from(hx) * u16::from(vy)).max(1);
        sum = sum.saturating_add(scaled);
    }
    sum
}

fn same_generic_roles(a: &PlanarLayout, b: &PlanarLayout) -> bool {
    if a.plane_count() != b.plane_count() {
        return false;
    }
    a.planes()
        .iter()
        .all(|pa| b.planes().iter().any(|pb| pb.role() == pa.role()))
}

#[derive(Default)]
struct ComponentChanges {
    depth_narrows: bool,
    depth_widens: bool,
    subsampling_narrows: bool,
    subsampling_widens: bool,
}

fn compare_components(
    native: &PlanarLayout,
    cand: &PlanarLayout,
    mono_to_rgb: bool,
) -> Option<ComponentChanges> {
    let mut changes = ComponentChanges::default();
    for &src in native.planes() {
        let role = src.role();
        let components: &[PlaneRole] = match role {
            PlaneRole::CbCr | PlaneRole::CrCb => &[PlaneRole::Cb, PlaneRole::Cr],
            PlaneRole::Y if mono_to_rgb => &[PlaneRole::R, PlaneRole::G, PlaneRole::B],
            _ => core::slice::from_ref(&role),
        };
        // A layout-wide minimum hides precision loss on every other channel.
        for &component in components {
            let dst = component_format(cand, component)?;
            if crate::sample::changes_integer_signedness(src.sample(), dst.sample()) {
                return None;
            }
            let (sh, sv) = src.subsampling_divisors();
            let (dh, dv) = dst.subsampling_divisors();
            changes.subsampling_narrows |= dh > sh || dv > sv;
            changes.subsampling_widens |= dh < sh || dv < sv;
            let (from, to) = (plane_effective_bits(src), plane_effective_bits(dst));
            changes.depth_narrows |=
                to < from || (src.sample().is_float() && !dst.sample().is_float());
            changes.depth_widens |=
                to > from || (!src.sample().is_float() && dst.sample().is_float());
        }
    }
    Some(changes)
}

fn score_planar_candidate(
    native: &PlanarLayout,
    cand: &PlanarLayout,
    policy: PlanarNegotiationPolicy,
    index: usize,
) -> Option<(PlanarMatchKind, u8, u16, usize)> {
    if cand == native {
        return Some((PlanarMatchKind::Exact, 0, 0, index));
    }

    let src_fam = layout_family(native);
    let dst_fam = layout_family(cand);
    let family_compat = src_fam == dst_fam
        || (src_fam == PlanarFamily::Mono
            && matches!(dst_fam, PlanarFamily::Ycbcr | PlanarFamily::Rgb));
    if !family_compat {
        return None;
    }
    if src_fam == PlanarFamily::Generic && !same_generic_roles(native, cand) {
        return None;
    }

    let src_alpha = layout_has_alpha(native);
    let dst_alpha = layout_has_alpha(cand);
    if src_alpha && !dst_alpha {
        return None;
    }

    let ComponentChanges {
        depth_narrows,
        depth_widens,
        subsampling_narrows,
        subsampling_widens,
    } = compare_components(
        native,
        cand,
        src_fam == PlanarFamily::Mono && dst_fam == PlanarFamily::Rgb,
    )?;
    let siting_changes = native.has_subsampled_planes()
        && cand.has_subsampled_planes()
        && cand.siting() != native.siting();
    let adds_alpha = !src_alpha && dst_alpha;
    let family_widens = src_fam != dst_fam;
    let cost_bytes = layout_storage_bytes_per_luma_px(cand);

    if !depth_narrows && !subsampling_narrows && !siting_changes {
        if !subsampling_widens && !adds_alpha && !family_widens && !depth_widens {
            return Some((PlanarMatchKind::LosslessRepack, 0, cost_bytes, index));
        }
        let bit_overhead =
            layout_color_bits_min(cand).saturating_sub(layout_color_bits_min(native));
        return Some((
            PlanarMatchKind::LosslessWiden,
            bit_overhead,
            cost_bytes,
            index,
        ));
    }

    if matches!(policy, PlanarNegotiationPolicy::AllowRequestedReduction) {
        let mut loss_rank = 0u8;
        if depth_narrows {
            loss_rank |= 1 << 0;
        }
        if subsampling_narrows {
            loss_rank |= 1 << 1;
        }
        if siting_changes {
            loss_rank |= 1 << 2;
        }
        return Some((PlanarMatchKind::LossyAdapt, loss_rank, cost_bytes, index));
    }

    None
}

/// Negotiate the best lossless [`PlanarLayout`] from `accepted` for a `native` planar source.
///
/// Prefers:
/// 1. [`PlanarMatchKind::Exact`] (identical layout, zero repack)
/// 2. [`PlanarMatchKind::LosslessRepack`] (e.g. I420 ↔ NV12, I010 ↔ P010, plane reorder)
/// 3. [`PlanarMatchKind::LosslessWiden`] (e.g. 10-bit → 16-bit, 4:2:0 → 4:4:4, mono → YUV)
///
/// Refuses depth narrowing, chroma downsampling, alpha-plane drops, and incompatible color
/// families. Use [`negotiate_planar_layout_with_policy`] with
/// [`PlanarNegotiationPolicy::AllowRequestedReduction`] to opt into requested reductions.
#[must_use]
pub fn negotiate_planar_layout<'a>(
    native: &PlanarLayout,
    accepted: &'a [PlanarLayout],
) -> Option<PlanarSelection<'a>> {
    negotiate_planar_layout_with_policy(native, accepted, PlanarNegotiationPolicy::LosslessOnly)
}

/// Negotiate the best [`PlanarLayout`] from `accepted` under an explicit [`PlanarNegotiationPolicy`].
#[must_use]
pub fn negotiate_planar_layout_with_policy<'a>(
    native: &PlanarLayout,
    accepted: &'a [PlanarLayout],
    policy: PlanarNegotiationPolicy,
) -> Option<PlanarSelection<'a>> {
    accepted
        .iter()
        .enumerate()
        .filter_map(|(index, layout)| {
            let key = score_planar_candidate(native, layout, policy, index)?;
            Some((key, index, layout))
        })
        .min_by_key(|&(key, _, _)| key)
        .map(|(key, index, layout)| PlanarSelection {
            layout,
            index,
            kind: key.0,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use zenpixels::{ChromaSiting, ChromaSubsampling};

    fn i420_u8() -> PlanarLayout {
        PlanarLayout::new(
            &[
                PlaneFormat::new(PlaneRole::Y, SampleType::U8),
                PlaneFormat::new(PlaneRole::Cb, SampleType::U8).with_subsampling_420(),
                PlaneFormat::new(PlaneRole::Cr, SampleType::U8).with_subsampling_420(),
            ],
            ChromaSubsampling::Yuv420,
            ChromaSiting::Left,
        )
        .unwrap()
    }

    fn nv12_u8() -> PlanarLayout {
        PlanarLayout::new(
            &[
                PlaneFormat::new(PlaneRole::Y, SampleType::U8),
                PlaneFormat::new(PlaneRole::CbCr, SampleType::U8).with_subsampling_420(),
            ],
            ChromaSubsampling::Yuv420,
            ChromaSiting::Left,
        )
        .unwrap()
    }

    fn i010_lsb() -> PlanarLayout {
        PlanarLayout::new(
            &[
                PlaneFormat::new(PlaneRole::Y, SampleType::U16)
                    .try_with_packing(BitPacking::U10_LSB)
                    .unwrap(),
                PlaneFormat::new(PlaneRole::Cb, SampleType::U16)
                    .try_with_packing(BitPacking::U10_LSB)
                    .unwrap()
                    .with_subsampling_420(),
                PlaneFormat::new(PlaneRole::Cr, SampleType::U16)
                    .try_with_packing(BitPacking::U10_LSB)
                    .unwrap()
                    .with_subsampling_420(),
            ],
            ChromaSubsampling::Yuv420,
            ChromaSiting::Left,
        )
        .unwrap()
    }

    fn p010_msb() -> PlanarLayout {
        PlanarLayout::new(
            &[
                PlaneFormat::new(PlaneRole::Y, SampleType::U16)
                    .try_with_packing(BitPacking::P010)
                    .unwrap(),
                PlaneFormat::new(PlaneRole::CbCr, SampleType::U16)
                    .try_with_packing(BitPacking::P010)
                    .unwrap()
                    .with_subsampling_420(),
            ],
            ChromaSubsampling::Yuv420,
            ChromaSiting::Left,
        )
        .unwrap()
    }

    fn yuv444_u8() -> PlanarLayout {
        PlanarLayout::new(
            &[
                PlaneFormat::new(PlaneRole::Y, SampleType::U8),
                PlaneFormat::new(PlaneRole::Cb, SampleType::U8),
                PlaneFormat::new(PlaneRole::Cr, SampleType::U8),
            ],
            ChromaSubsampling::Yuv444,
            ChromaSiting::Left,
        )
        .unwrap()
    }

    #[test]
    fn i420_to_nv12_and_i010_to_p010_are_lossless_repack() {
        let cands = [yuv444_u8(), nv12_u8()];
        let sel = negotiate_planar_layout(&i420_u8(), &cands).unwrap();
        assert_eq!(sel.layout, &nv12_u8());
        assert_eq!(sel.kind, PlanarMatchKind::LosslessRepack);

        let cands10 = [nv12_u8(), p010_msb()];
        let sel10 = negotiate_planar_layout(&i010_lsb(), &cands10).unwrap();
        assert_eq!(sel10.layout, &p010_msb());
        assert_eq!(sel10.kind, PlanarMatchKind::LosslessRepack);
    }

    #[test]
    fn chroma_and_depth_narrowing_refused_in_lossless_and_allowed_on_request() {
        assert!(negotiate_planar_layout(&yuv444_u8(), &[i420_u8()]).is_none());
        let only_420 = [i420_u8()];
        let reduced = negotiate_planar_layout_with_policy(
            &yuv444_u8(),
            &only_420,
            PlanarNegotiationPolicy::AllowRequestedReduction,
        )
        .unwrap();
        assert_eq!(reduced.kind, PlanarMatchKind::LossyAdapt);

        let only_444 = [yuv444_u8()];
        let widened = negotiate_planar_layout(&i420_u8(), &only_444).unwrap();
        assert_eq!(widened.kind, PlanarMatchKind::LosslessWiden);
    }

    #[test]
    fn planar_alpha_never_dropped_and_cmyka_supported() {
        let yuva = PlanarLayout::new(
            &[
                PlaneFormat::new(PlaneRole::Y, SampleType::U8),
                PlaneFormat::new(PlaneRole::Cb, SampleType::U8).with_subsampling_420(),
                PlaneFormat::new(PlaneRole::Cr, SampleType::U8).with_subsampling_420(),
                PlaneFormat::new(PlaneRole::Alpha, SampleType::U8),
            ],
            ChromaSubsampling::Yuv420,
            ChromaSiting::Left,
        )
        .unwrap();
        assert!(
            negotiate_planar_layout_with_policy(
                &yuva,
                &[i420_u8(), nv12_u8()],
                PlanarNegotiationPolicy::AllowRequestedReduction,
            )
            .is_none()
        );

        let cmyka = PlanarLayout::new(
            &[
                PlaneFormat::new(PlaneRole::Cyan, SampleType::U8),
                PlaneFormat::new(PlaneRole::Magenta, SampleType::U8),
                PlaneFormat::new(PlaneRole::Yellow, SampleType::U8),
                PlaneFormat::new(PlaneRole::Key, SampleType::U8),
                PlaneFormat::new(PlaneRole::Alpha, SampleType::U8),
            ],
            ChromaSubsampling::Yuv444,
            ChromaSiting::Unknown,
        )
        .unwrap();
        assert_eq!(
            negotiate_planar_layout(&cmyka, &[i420_u8(), cmyka.clone()])
                .unwrap()
                .kind,
            PlanarMatchKind::Exact
        );
    }

    #[test]
    fn subsampled_siting_change_requires_lossy_opt_in_while_full_res_ignores_siting() {
        let nv12_center = PlanarLayout::from_planes(
            &[
                PlaneFormat::new(PlaneRole::Y, SampleType::U8),
                PlaneFormat::new(PlaneRole::CbCr, SampleType::U8).with_subsampling_420(),
            ],
            ChromaSiting::Center,
        )
        .unwrap();

        // LosslessOnly picks matching Left siting over Center and rejects Center-only.
        let both = [nv12_center.clone(), nv12_u8()];
        let sel = negotiate_planar_layout(&i420_u8(), &both).unwrap();
        assert_eq!(sel.layout, &nv12_u8());
        assert_eq!(sel.kind, PlanarMatchKind::LosslessRepack);
        let only_center = [nv12_center];
        assert!(negotiate_planar_layout(&i420_u8(), &only_center).is_none());

        // AllowRequestedReduction admits siting change only as LossyAdapt.
        let lossy = negotiate_planar_layout_with_policy(
            &i420_u8(),
            &only_center,
            PlanarNegotiationPolicy::AllowRequestedReduction,
        )
        .unwrap();
        assert_eq!(lossy.kind, PlanarMatchKind::LossyAdapt);

        // Full-res 4:4:4 with different siting has zero sample shift -> LosslessRepack.
        let yuv444_unknown = [PlanarLayout::from_planes(
            &[
                PlaneFormat::new(PlaneRole::Y, SampleType::U8),
                PlaneFormat::new(PlaneRole::Cr, SampleType::U8),
                PlaneFormat::new(PlaneRole::Cb, SampleType::U8),
            ],
            ChromaSiting::Unknown,
        )
        .unwrap()];
        let full = negotiate_planar_layout(&yuv444_u8(), &yuv444_unknown).unwrap();
        assert_eq!(full.kind, PlanarMatchKind::LosslessRepack);
    }

    #[test]
    fn per_plane_subsampling_negotiates_across_non_ycbcr_families() {
        let rgb_b_sub = PlanarLayout::from_planes(
            &[
                PlaneFormat::new(PlaneRole::R, SampleType::F32),
                PlaneFormat::new(PlaneRole::G, SampleType::F32),
                PlaneFormat::new(PlaneRole::B, SampleType::F32).with_subsampling_420(),
            ],
            ChromaSiting::Center,
        )
        .unwrap();
        let rgb_full = PlanarLayout::from_planes(
            &[
                PlaneFormat::new(PlaneRole::R, SampleType::F32),
                PlaneFormat::new(PlaneRole::G, SampleType::F32),
                PlaneFormat::new(PlaneRole::B, SampleType::F32),
            ],
            ChromaSiting::Unknown,
        )
        .unwrap();
        let rgb_gb_sub = PlanarLayout::from_planes(
            &[
                PlaneFormat::new(PlaneRole::R, SampleType::F32),
                PlaneFormat::new(PlaneRole::G, SampleType::F32).with_subsampling_420(),
                PlaneFormat::new(PlaneRole::B, SampleType::F32).with_subsampling_420(),
            ],
            ChromaSiting::Center,
        )
        .unwrap();

        let full_cands = [rgb_full];
        let widened = negotiate_planar_layout(&rgb_b_sub, &full_cands).unwrap();
        assert_eq!(widened.kind, PlanarMatchKind::LosslessWiden);

        let gb_cands = [rgb_gb_sub];
        assert!(negotiate_planar_layout(&rgb_b_sub, &gb_cands).is_none());
        let narrowed = negotiate_planar_layout_with_policy(
            &rgb_b_sub,
            &gb_cands,
            PlanarNegotiationPolicy::AllowRequestedReduction,
        )
        .unwrap();
        assert_eq!(narrowed.kind, PlanarMatchKind::LossyAdapt);
    }

    fn mixed_420(y: SampleType, cb: SampleType, cr: SampleType) -> PlanarLayout {
        PlanarLayout::from_planes(
            &[
                PlaneFormat::new(PlaneRole::Y, y),
                PlaneFormat::new(PlaneRole::Cb, cb).with_subsampling_420(),
                PlaneFormat::new(PlaneRole::Cr, cr).with_subsampling_420(),
            ],
            ChromaSiting::Left,
        )
        .unwrap()
    }

    #[test]
    fn check_each_component_before_claiming_lossless_repack() {
        use SampleType::{U8, U16};
        for src in [
            mixed_420(U16, U8, U8),
            mixed_420(U8, U16, U8),
            mixed_420(U8, U8, U16),
        ] {
            for dst in [i420_u8(), nv12_u8()] {
                let accepted = core::slice::from_ref(&dst);
                assert!(negotiate_planar_layout(&src, accepted).is_none());
                let reduced = negotiate_planar_layout_with_policy(
                    &src,
                    accepted,
                    PlanarNegotiationPolicy::AllowRequestedReduction,
                )
                .unwrap();
                assert_eq!(reduced.kind, PlanarMatchKind::LossyAdapt);
                let wider = negotiate_planar_layout(&dst, core::slice::from_ref(&src)).unwrap();
                assert_eq!(wider.kind, PlanarMatchKind::LosslessWiden);
            }
        }
    }

    #[test]
    fn integer_signedness_changes_require_an_explicit_mapping() {
        use SampleType::{F32, I16, U8, U16};
        for (from, to) in [(I16, U16), (U16, I16), (U8, I16)] {
            for y in [U8, F32] {
                let native = mixed_420(y, from, U8);
                let changed = mixed_420(y, to, U8);
                for policy in [
                    PlanarNegotiationPolicy::LosslessOnly,
                    PlanarNegotiationPolicy::AllowRequestedReduction,
                ] {
                    assert!(
                        negotiate_planar_layout_with_policy(
                            &native,
                            core::slice::from_ref(&changed),
                            policy,
                        )
                        .is_none(),
                        "{from:?} to {to:?} with {y:?} luma under {policy:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn mixed_precision_tracks_roles_across_reordering() {
        use SampleType::{F32, U8, U16};
        let native = mixed_420(F32, U8, U16);
        let p = native.planes();
        let reordered = PlanarLayout::from_planes(&[p[2], p[0], p[1]], native.siting()).unwrap();
        let layouts = [mixed_420(F32, U16, U8), reordered];
        let selected = negotiate_planar_layout(&native, &layouts).unwrap();
        assert_eq!(selected.index, 1);
        assert_eq!(selected.kind, PlanarMatchKind::LosslessRepack);
        assert!(negotiate_planar_layout(&native, &layouts[..1]).is_none());
    }
}
