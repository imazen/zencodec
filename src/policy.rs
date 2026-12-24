//! Per-job security policy flags for decode and encode operations.
//!
//! These control what a codec is allowed to do on a given job.
//! All fields default to `None`, meaning the codec uses its own default.
//! `Some(true)` explicitly allows; `Some(false)` explicitly denies.
//!
//! # Choosing a starting point
//!
//! For **untrusted input** (network bytes, user uploads, third-party data),
//! prefer [`DecodePolicy::untrusted_minimal()`] as the starting point and selectively
//! re-enable features the application actually needs. This is the
//! recommended default for any service that processes bytes it did not
//! produce itself. Pair this with
//! [`ResourceLimits::for_untrusted_input`](crate::ResourceLimits::for_untrusted_input)
//! for resource caps.
//!
//! For **trusted input** (your own pipeline, internal tools), use
//! [`DecodePolicy::none()`] (all defaults) or [`DecodePolicy::permissive()`]
//! to keep all features available.
//!
//! # Named levels
//!
//! - [`DecodePolicy::untrusted_minimal()`] — **recommended for untrusted input.**
//!   Minimal attack surface: no ICC/EXIF/XMP extraction, no progressive,
//!   no animation, strict spec parsing, no truncated input.
//! - [`DecodePolicy::none()`] / [`EncodePolicy::none()`] — all defaults
//!   (each codec picks its own behavior).
//! - [`DecodePolicy::permissive()`] — allow everything (use only for
//!   trusted input).
//!
//! Individual flags can be overridden after constructing a named level
//! — e.g. `DecodePolicy::untrusted_minimal().with_icc_extraction(true)` to permit an input profile.

/// Decode security policy.
///
/// Controls what features a decoder is permitted to use when processing
/// untrusted input. Codecs enforce these flags via
/// [`DecodeJob::try_with_policy`](crate::decode::DecodeJob::try_with_policy) /
/// [`DecodeJob::try_set_policy`](crate::decode::DecodeJob::try_set_policy)
/// and reject unsupported flags rather than ignoring them.
///
/// # Recommended: start minimal for untrusted input
///
/// When decoding bytes from the network, end users, or any third-party
/// source, use [`DecodePolicy::untrusted_minimal()`] as the starting point and
/// selectively enable the features the application actually needs.
/// `DecodePolicy::default()` returns [`DecodePolicy::none()`] (all
/// `None` — each codec's own default applies) for convenience on trusted
/// pipelines, but this is **not** the safest choice for untrusted input.
///
/// # Read input metadata and choose output retention separately
///
/// Extraction controls what a probe or decoder may read. Set the flag to
/// `false` to skip the payload, including parsing and decompression. Set it
/// to `true` to permit extraction, even when you intend to drop the field
/// later. An unset flag leaves the choice to the codec.
///
/// For example, read EXIF for orientation, skip XMP, and allow an input
/// profile for color management. After applying orientation, omit the
/// EXIF and XMP records from the encoded output.
///
/// ```
/// use zencodec::decode::DecodePolicy;
/// use zencodec::advanced::MetadataFields;
/// use zencodec::exif::{ExifPolicy, Retention};
/// use zencodec::MetadataPolicy;
///
/// let input = DecodePolicy::untrusted_minimal()
///     .with_icc_extraction(true)
///     .with_exif_extraction(true)
///     .with_xmp_extraction(false);
/// let output = MetadataPolicy::Custom(
///     MetadataFields::KEEP_ALL
///         .with_exif(ExifPolicy::DISCARD_ALL)
///         .with_xmp(Retention::Discard),
/// );
/// assert!(input.resolve_exif(false));
/// assert_eq!(output.fields().exif, ExifPolicy::DISCARD_ALL);
/// ```
///
/// Apply `input` with [`DecodeJob::try_with_policy`](crate::decode::DecodeJob::try_with_policy)
/// and `output` with [`EncodeJob::try_with_metadata_policy`](crate::encode::EncodeJob::try_with_metadata_policy).
/// Neither setting converts colors or rotates samples.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DecodePolicy {
    /// Input profile extraction. See [`Self::with_icc_extraction`].
    pub allow_icc: Option<bool>,
    /// Input EXIF extraction. See [`Self::with_exif_extraction`].
    pub allow_exif: Option<bool>,
    /// Input XMP extraction. See [`Self::with_xmp_extraction`].
    pub allow_xmp: Option<bool>,
    /// Allow progressive / interlaced images.
    /// When `Some(false)`, the decoder rejects progressive input.
    pub allow_progressive: Option<bool>,
    /// Allow multi-frame / animated images.
    /// When `Some(false)`, only the first frame is decoded.
    pub allow_animation: Option<bool>,
    /// Accept truncated or partially corrupt input.
    /// When `Some(true)`, the decoder returns whatever it decoded so far.
    pub allow_truncated: Option<bool>,
    /// Strict spec compliance.
    /// When `Some(true)`, reject non-conformant inputs that would
    /// otherwise be accepted with workarounds.
    pub strict: Option<bool>,
}

// All Option<bool>, no pointers — same size on all platforms.
const _: () = assert!(core::mem::size_of::<DecodePolicy>() == 7);

impl DecodePolicy {
    /// No preferences — codec uses its own defaults.
    pub const fn none() -> Self {
        Self {
            allow_icc: None,
            allow_exif: None,
            allow_xmp: None,
            allow_progressive: None,
            allow_animation: None,
            allow_truncated: None,
            strict: None,
        }
    }

    /// Minimal attack surface for untrusted input: denies ICC/EXIF/XMP
    /// extraction, progressive/interlaced scans, animation, and truncated
    /// input, and enables strict spec parsing (`strict = Some(true)`).
    ///
    /// To enable only strict parsing without turning off metadata/features,
    /// use `DecodePolicy::none().with_strict(true)`.
    pub const fn untrusted_minimal() -> Self {
        Self {
            allow_icc: Some(false),
            allow_exif: Some(false),
            allow_xmp: Some(false),
            allow_progressive: Some(false),
            allow_animation: Some(false),
            allow_truncated: Some(false),
            strict: Some(true),
        }
    }

    /// Allow everything.
    pub const fn permissive() -> Self {
        Self {
            allow_icc: Some(true),
            allow_exif: Some(true),
            allow_xmp: Some(true),
            allow_progressive: Some(true),
            allow_animation: Some(true),
            allow_truncated: Some(true),
            strict: Some(false),
        }
    }

    /// Permit extraction of the input ICC profile during probing and decoding.
    ///
    /// When disabled, skip ICC parsing and return no profile in [`crate::ImageInfo`].
    /// Skipping an authoritative profile does not make the samples sRGB.
    /// To use the profile for rendering and then omit it from the output,
    /// enable extraction and request [`crate::IccRetention::Drop`] when encoding.
    /// Preserve the color description or convert to a known output space first.
    #[must_use]
    pub const fn with_icc_extraction(mut self, enabled: bool) -> Self {
        self.allow_icc = Some(enabled);
        self
    }

    /// Permit extraction of the input EXIF record during probing and decoding.
    /// To read EXIF and omit the record on output, enable extraction and use
    /// [`crate::exif::ExifPolicy::DISCARD_ALL`] when encoding.
    #[must_use]
    pub const fn with_exif_extraction(mut self, enabled: bool) -> Self {
        self.allow_exif = Some(enabled);
        self
    }

    /// Permit extraction of the input XMP packet during probing and decoding.
    /// To read XMP and omit the packet on output, enable extraction and use
    /// [`crate::exif::Retention::Discard`] for XMP when encoding.
    #[must_use]
    pub const fn with_xmp_extraction(mut self, enabled: bool) -> Self {
        self.allow_xmp = Some(enabled);
        self
    }

    /// Compatibility alias for [`Self::with_icc_extraction`].
    pub const fn with_allow_icc(self, v: bool) -> Self {
        self.with_icc_extraction(v)
    }

    /// Compatibility alias for [`Self::with_exif_extraction`].
    pub const fn with_allow_exif(self, v: bool) -> Self {
        self.with_exif_extraction(v)
    }

    /// Compatibility alias for [`Self::with_xmp_extraction`].
    pub const fn with_allow_xmp(self, v: bool) -> Self {
        self.with_xmp_extraction(v)
    }

    /// Override progressive/interlaced support.
    pub const fn with_allow_progressive(mut self, v: bool) -> Self {
        self.allow_progressive = Some(v);
        self
    }

    /// Override animation support.
    pub const fn with_allow_animation(mut self, v: bool) -> Self {
        self.allow_animation = Some(v);
        self
    }

    /// Override truncated input handling.
    pub const fn with_allow_truncated(mut self, v: bool) -> Self {
        self.allow_truncated = Some(v);
        self
    }

    /// Override strict parsing.
    pub const fn with_strict(mut self, v: bool) -> Self {
        self.strict = Some(v);
        self
    }

    /// Resolve input ICC extraction, falling back to the codec default.
    pub const fn resolve_icc(&self, default: bool) -> bool {
        match self.allow_icc {
            Some(v) => v,
            None => default,
        }
    }

    /// Resolve input EXIF extraction, falling back to the codec default.
    pub const fn resolve_exif(&self, default: bool) -> bool {
        match self.allow_exif {
            Some(v) => v,
            None => default,
        }
    }

    /// Resolve input XMP extraction, falling back to the codec default.
    pub const fn resolve_xmp(&self, default: bool) -> bool {
        match self.allow_xmp {
            Some(v) => v,
            None => default,
        }
    }

    /// Resolve progressive flag.
    pub const fn resolve_progressive(&self, default: bool) -> bool {
        match self.allow_progressive {
            Some(v) => v,
            None => default,
        }
    }

    /// Resolve animation flag.
    pub const fn resolve_animation(&self, default: bool) -> bool {
        match self.allow_animation {
            Some(v) => v,
            None => default,
        }
    }

    /// Resolve truncated flag.
    pub const fn resolve_truncated(&self, default: bool) -> bool {
        match self.allow_truncated {
            Some(v) => v,
            None => default,
        }
    }

    /// Resolve strict flag.
    pub const fn resolve_strict(&self, default: bool) -> bool {
        match self.strict {
            Some(v) => v,
            None => default,
        }
    }
}

/// Output-emission policy for an encode or transcode: color-carrier emission
/// and strictness.
///
/// - [`color`](Self::color) — color-carrier emission (ICC bytes vs CICP code
///   points). The codec reads it during encode via
///   [`resolve_color`](Self::resolve_color) and feeds it to
///   [`resolve_color_emit`](crate::color::resolve_color_emit). `None` defers to the
///   codec's default.
/// - [`strict`](Self::strict) — refuse instead of degrading (e.g. when the target
///   format cannot carry the input's color description).
///
/// Metadata retention and privacy filtering live separately in
/// [`MetadataPolicy`](crate::MetadataPolicy), applied via
/// [`EncodeJob::try_with_metadata_policy`](crate::encode::EncodeJob::try_with_metadata_policy)
/// or [`EncodeJob::try_set_metadata_policy`](crate::encode::EncodeJob::try_set_metadata_policy).
///
/// # Example
///
/// ```
/// use zencodec::encode::EncodePolicy;
/// use zencodec::ColorEmitPolicy;
///
/// // Prefer compact color carriers (CICP code points over embedded ICC bytes).
/// let policy = EncodePolicy::none().with_color(ColorEmitPolicy::Compact);
/// assert_eq!(policy.color, Some(ColorEmitPolicy::Compact));
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct EncodePolicy {
    /// Color-carrier emission policy (ICC bytes vs CICP code points). `None`
    /// defers to the codec's default. The codec reads it during encode via
    /// [`resolve_color`](EncodePolicy::resolve_color).
    pub color: Option<crate::ColorEmitPolicy>,
    /// Refuse instead of degrading: when `Some(true)`, an encode the caller
    /// asked for exactly, but which the target can only approximate, fails
    /// rather than being approximated. The encode-side twin of
    /// [`DecodePolicy::strict`]. Today that covers a colour description the
    /// target format cannot carry: by default the pipeline converts the pixels
    /// to the closest colour the format describes (sRGB) and drops the
    /// description; strict refuses. Lossless fits (dropping a redundant sRGB
    /// description) are not refusals. `None` is lenient.
    pub strict: Option<bool>,
}

const _: () = assert!(core::mem::size_of::<EncodePolicy>() <= 32);

impl EncodePolicy {
    /// No preferences — codec uses its own defaults.
    pub const fn none() -> Self {
        Self {
            color: None,
            strict: None,
        }
    }

    /// Set the color-carrier emission policy.
    pub const fn with_color(mut self, policy: crate::ColorEmitPolicy) -> Self {
        self.color = Some(policy);
        self
    }

    /// Resolve the color-carrier emission policy, falling back to `default` —
    /// codecs pass their own default here (e.g.
    /// [`ColorEmitPolicy::Balanced`](crate::ColorEmitPolicy::Balanced)), so a
    /// caller that set nothing keeps the codec's behavior.
    pub const fn resolve_color(&self, default: crate::ColorEmitPolicy) -> crate::ColorEmitPolicy {
        match self.color {
            Some(p) => p,
            None => default,
        }
    }

    /// Refuse instead of degrading (see [`strict`](Self::strict)).
    pub const fn with_strict(mut self, v: bool) -> Self {
        self.strict = Some(v);
        self
    }

    /// Resolve the strict flag.
    pub const fn resolve_strict(&self, default: bool) -> bool {
        match self.strict {
            Some(v) => v,
            None => default,
        }
    }
}

/// Required representation of the orientation carried by job metadata.
///
/// Omitting this request preserves the codec's existing compatibility default.
/// This choice changes spatial representation, not compression fidelity: a
/// lossy encoder may still change samples. It supplies no memory bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum EncodeOrientation {
    /// Keep the supplied stored geometry and sample order; carry its intrinsic
    /// orientation in the output. Refuse if the format/configuration cannot
    /// represent it. Never silently bake a required pass-through request.
    PreserveStored,
    /// Apply the intrinsic orientation to samples and emit identity orientation.
    /// Reconcile every emitted orientation carrier to prevent double rotation.
    /// Resulting stored dimensions swap for quarter-turn/transposed orientations.
    Bake,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_none_is_all_none() {
        let p = DecodePolicy::none();
        assert_eq!(p.allow_icc, None);
        assert_eq!(p.allow_exif, None);
        assert_eq!(p.allow_xmp, None);
        assert_eq!(p.allow_progressive, None);
        assert_eq!(p.allow_animation, None);
        assert_eq!(p.allow_truncated, None);
        assert_eq!(p.strict, None);
    }

    #[test]
    fn encode_strict_is_opt_in() {
        assert!(!EncodePolicy::none().resolve_strict(false));
        assert!(EncodePolicy::none().with_strict(true).resolve_strict(false));
        assert!(!EncodePolicy::none().with_strict(false).resolve_strict(true));
    }

    #[test]
    fn decode_untrusted_minimal_denies_all() {
        let p = DecodePolicy::untrusted_minimal();
        assert_eq!(p.allow_icc, Some(false));
        assert_eq!(p.allow_exif, Some(false));
        assert_eq!(p.allow_animation, Some(false));
        assert_eq!(p.strict, Some(true));
    }

    #[test]
    fn decode_permissive_allows_all() {
        let p = DecodePolicy::permissive();
        assert_eq!(p.allow_icc, Some(true));
        assert_eq!(p.allow_truncated, Some(true));
        assert_eq!(p.strict, Some(false));
    }

    #[test]
    fn decode_builder_overrides() {
        let p = DecodePolicy::untrusted_minimal().with_allow_icc(true);
        assert_eq!(p.allow_icc, Some(true));
        assert_eq!(p.allow_exif, Some(false)); // still minimal
    }

    #[test]
    fn extraction_builders_preserve_existing_flags_and_defaults() {
        const INPUT: DecodePolicy = DecodePolicy::none()
            .with_icc_extraction(true)
            .with_exif_extraction(false)
            .with_xmp_extraction(true);
        assert_eq!(INPUT.allow_icc, Some(true));
        assert_eq!(INPUT.allow_exif, Some(false));
        assert_eq!(INPUT.allow_xmp, Some(true));
        for value in [false, true] {
            let p = DecodePolicy::none();
            assert_eq!(p.with_icc_extraction(value), p.with_allow_icc(value));
            assert_eq!(p.with_exif_extraction(value), p.with_allow_exif(value));
            assert_eq!(p.with_xmp_extraction(value), p.with_allow_xmp(value));
        }
    }

    #[test]
    fn decode_resolve_with_default() {
        let p = DecodePolicy::none();
        assert!(p.resolve_icc(true));
        assert!(!p.resolve_icc(false));

        let p = DecodePolicy::untrusted_minimal();
        assert!(!p.resolve_icc(true)); // explicit false overrides default true
    }

    #[test]
    fn encode_none_is_all_none() {
        let p = EncodePolicy::none();
        assert_eq!(p.color, None);
        assert_eq!(p.strict, None);
    }

    #[test]
    fn encode_color_and_strict_builders() {
        let p = EncodePolicy::none()
            .with_color(crate::ColorEmitPolicy::Compact)
            .with_strict(true);
        assert_eq!(p.color, Some(crate::ColorEmitPolicy::Compact));
        assert_eq!(p.strict, Some(true));
        assert_eq!(
            p.resolve_color(crate::ColorEmitPolicy::Balanced),
            crate::ColorEmitPolicy::Compact
        );
    }

    #[test]
    fn static_construction() {
        static _DECODE: DecodePolicy = DecodePolicy::untrusted_minimal().with_allow_icc(true);
        static _ENCODE: EncodePolicy = EncodePolicy::none()
            .with_color(crate::ColorEmitPolicy::Compact)
            .with_strict(true);
    }

    #[test]
    fn default_is_none() {
        assert_eq!(DecodePolicy::default(), DecodePolicy::none());
        assert_eq!(EncodePolicy::default(), EncodePolicy::none());
    }
}
