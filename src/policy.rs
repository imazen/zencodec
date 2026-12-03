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
//! — e.g. `DecodePolicy::untrusted_minimal().with_allow_icc(true)` for minimal-but-with-color.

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
/// # Example
///
/// ```
/// use zencodec::decode::DecodePolicy;
///
/// // Start minimal, then allow ICC (needed for color management)
/// let policy = DecodePolicy::untrusted_minimal().with_allow_icc(true);
/// assert_eq!(policy.allow_icc, Some(true));
/// assert_eq!(policy.allow_exif, Some(false));
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DecodePolicy {
    /// Extract ICC color profiles. When `Some(false)`, the decoder
    /// skips ICC parsing and returns no profile in [`ImageInfo`](crate::ImageInfo).
    pub allow_icc: Option<bool>,
    /// Extract EXIF metadata.
    pub allow_exif: Option<bool>,
    /// Extract XMP metadata.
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

    /// Override ICC profile extraction.
    pub const fn with_allow_icc(mut self, v: bool) -> Self {
        self.allow_icc = Some(v);
        self
    }

    /// Override EXIF extraction.
    pub const fn with_allow_exif(mut self, v: bool) -> Self {
        self.allow_exif = Some(v);
        self
    }

    /// Override XMP extraction.
    pub const fn with_allow_xmp(mut self, v: bool) -> Self {
        self.allow_xmp = Some(v);
        self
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

    /// Resolve a flag: return the explicit value, or fall back to `default`.
    pub const fn resolve_icc(&self, default: bool) -> bool {
        match self.allow_icc {
            Some(v) => v,
            None => default,
        }
    }

    /// Resolve EXIF flag.
    pub const fn resolve_exif(&self, default: bool) -> bool {
        match self.allow_exif {
            Some(v) => v,
            None => default,
        }
    }

    /// Resolve XMP flag.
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

/// Output-emission policy for an encode or transcode: which color carrier to
/// emit and a coarse per-channel embed gate. Two concerns that apply at
/// different stages.
///
/// - [`color`](Self::color) — color-carrier emission (ICC bytes vs CICP code
///   points). The codec reads it during encode via
///   [`resolve_color`](Self::resolve_color) and feeds it to
///   [`resolve_color_emit`](crate::color::resolve_color_emit). `None` defers to the
///   codec's default.
/// - [`embed_icc`](Self::embed_icc) / [`embed_exif`](Self::embed_exif) /
///   [`embed_xmp`](Self::embed_xmp) — a coarse per-channel embed gate handed
///   to the codec via
///   [`EncodeJob::try_with_policy`](crate::encode::EncodeJob::try_with_policy)
///   or [`EncodeJob::try_set_policy`](crate::encode::EncodeJob::try_set_policy).
///   Tri-state (`None` = codec default, `Some(true/false)` = embed/strip),
///   whole-channel only. Unsupported gates return
///   [`UnsupportedOperation::EncodePolicy`](crate::UnsupportedOperation::EncodePolicy).
///
/// Field-level metadata filtering is separate: choose a
/// [`MetadataPolicy`](crate::MetadataPolicy) and apply it at
/// [`EncodeJob::try_with_metadata_policy`](crate::encode::EncodeJob::try_with_metadata_policy),
/// which checks codec support and filters the record *before* it reaches the
/// codec. The coarse `embed_*` gates here are not a substitute — for privacy,
/// set a policy.
///
/// # Example
///
/// ```
/// use zencodec::encode::EncodePolicy;
/// use zencodec::ColorEmitPolicy;
///
/// // Prefer compact color carriers (CICP code points over embedded ICC bytes).
/// let policy = EncodePolicy::none().with_color(ColorEmitPolicy::Compact);
///
/// // Coarse legacy gate: ask the codec to strip every metadata channel.
/// let policy = EncodePolicy::strip_all();
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct EncodePolicy {
    /// Color-carrier emission policy (ICC bytes vs CICP code points). `None`
    /// defers to the codec's default. The codec reads it during encode via
    /// [`resolve_color`](EncodePolicy::resolve_color).
    pub color: Option<crate::ColorEmitPolicy>,
    /// Embed ICC color profiles in the output.
    pub embed_icc: Option<bool>,
    /// Embed EXIF metadata in the output.
    pub embed_exif: Option<bool>,
    /// Embed XMP metadata in the output.
    pub embed_xmp: Option<bool>,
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

// No longer a 3-byte gate: EncodePolicy now bundles the color + metadata
// policies. Keep a loose upper bound to catch accidental bloat (e.g. a field
// that pulls in a Vec/Arc).
const _: () = assert!(core::mem::size_of::<EncodePolicy>() <= 32);

impl EncodePolicy {
    /// No preferences — codec uses its own defaults.
    pub const fn none() -> Self {
        Self {
            color: None,
            embed_icc: None,
            embed_exif: None,
            embed_xmp: None,
            strict: None,
        }
    }

    /// Coarse gate asking the codec to embed no metadata. For explicit record
    /// filtering choose a [`MetadataPolicy`](crate::MetadataPolicy) at
    /// [`EncodeJob::try_with_metadata_policy`](crate::encode::EncodeJob::try_with_metadata_policy);
    /// these `embed_*` flags are checked by codecs via `try_set_policy`.
    pub const fn strip_all() -> Self {
        Self {
            color: None,
            embed_icc: Some(false),
            embed_exif: Some(false),
            embed_xmp: Some(false),
            strict: None,
        }
    }

    /// Coarse, best-effort gate asking the codec to embed all metadata (see
    /// [`strip_all`](Self::strip_all) for explicit record filtering).
    pub const fn preserve_all() -> Self {
        Self {
            color: None,
            embed_icc: Some(true),
            embed_exif: Some(true),
            embed_xmp: Some(true),
            strict: None,
        }
    }

    /// Override ICC embedding.
    pub const fn with_embed_icc(mut self, v: bool) -> Self {
        self.embed_icc = Some(v);
        self
    }

    /// Override EXIF embedding.
    pub const fn with_embed_exif(mut self, v: bool) -> Self {
        self.embed_exif = Some(v);
        self
    }

    /// Override XMP embedding.
    pub const fn with_embed_xmp(mut self, v: bool) -> Self {
        self.embed_xmp = Some(v);
        self
    }

    /// Resolve ICC embedding flag.
    pub const fn resolve_icc(&self, default: bool) -> bool {
        match self.embed_icc {
            Some(v) => v,
            None => default,
        }
    }

    /// Resolve EXIF embedding flag.
    pub const fn resolve_exif(&self, default: bool) -> bool {
        match self.embed_exif {
            Some(v) => v,
            None => default,
        }
    }

    /// Resolve XMP embedding flag.
    pub const fn resolve_xmp(&self, default: bool) -> bool {
        match self.embed_xmp {
            Some(v) => v,
            None => default,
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
        assert!(!EncodePolicy::preserve_all().resolve_strict(false));
        assert!(EncodePolicy::none().with_strict(true).resolve_strict(false));
        assert!(!EncodePolicy::none().with_strict(false).resolve_strict(true));
        assert_eq!(EncodePolicy::strip_all().strict, None);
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
        assert_eq!(p.embed_icc, None);
        assert_eq!(p.embed_exif, None);
        assert_eq!(p.embed_xmp, None);
    }

    #[test]
    fn encode_strip_all() {
        let p = EncodePolicy::strip_all();
        assert_eq!(p.embed_icc, Some(false));
        assert_eq!(p.embed_exif, Some(false));
        assert_eq!(p.embed_xmp, Some(false));
    }

    #[test]
    fn encode_preserve_all() {
        let p = EncodePolicy::preserve_all();
        assert_eq!(p.embed_icc, Some(true));
        assert_eq!(p.embed_exif, Some(true));
        assert_eq!(p.embed_xmp, Some(true));
    }

    #[test]
    fn encode_builder_overrides() {
        let p = EncodePolicy::strip_all().with_embed_icc(true);
        assert_eq!(p.embed_icc, Some(true));
        assert_eq!(p.embed_exif, Some(false)); // still stripped
    }

    #[test]
    fn encode_resolve_with_default() {
        let p = EncodePolicy::none();
        assert!(p.resolve_icc(true));
        assert!(!p.resolve_icc(false));

        let p = EncodePolicy::strip_all();
        assert!(!p.resolve_icc(true));
    }

    #[test]
    fn static_construction() {
        static _DECODE: DecodePolicy = DecodePolicy::untrusted_minimal().with_allow_icc(true);
        static _ENCODE: EncodePolicy = EncodePolicy::strip_all().with_embed_icc(true);
    }

    #[test]
    fn default_is_none() {
        assert_eq!(DecodePolicy::default(), DecodePolicy::none());
        assert_eq!(EncodePolicy::default(), EncodePolicy::none());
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
