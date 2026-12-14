//! Shared traits and types for zen* image codecs.
//!
//! This crate defines the common API surface that all zen* codecs implement.
//!
//! # Module organization
//!
//! - [`encode`] — encoder traits, dyn dispatch, output types
//! - [`decode`] — decoder traits, streaming/animation decode, dyn dispatch, output types
//! - Root — shared types used by both encode and decode paths
//!
//! # Shared types (root)
//!
//! - [`ImageFormat`] — format detection from magic bytes
//! - [`CodecSet`] — multi-codec registry: register configs once, then
//!   detect-and-decode or encode-by-format through one shared `&self` handle
//! - [`ImageInfo`] / [`Metadata`] / [`Orientation`] / [`OrientationHint`] — image metadata
//! - [`ResourceLimits`] / [`ThreadingPolicy`] — resource limit and threading configuration
//! - [`UnsupportedOperation`] / [`CodecErrorExt`] — standard unsupported operation reporting and error chain inspection
//! - [`inventory`] — a byte-exact map of a file's structural parts, for auditing what a decoder does and does not read
//! - [`prelude`] — one-import bundle of all encode/decode traits
//!
//! # Re-exported crates
//!
//! The [`enough`] crate is re-exported for cooperative cancellation
//! (`how_far::Pulse`: progress, cancellation, and phase planning).
//!
//! ```rust,ignore
//! use zencodec::{NoPulse, Pulse, SharedPulse};
//! ```
//!
//! Individual codecs (zenjpeg, zenwebp, zengif, zenavif) implement the
//! [`encode`] and [`decode`] traits on their own config types.
//! Format-specific methods live on the concrete types, not on the traits.
//!
//! `zencodecs` provides multi-format dispatch and convenience entry points.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

// The explicit `std` feature supplies native IO error kinds and platform
// floating-point metadata math. The default graph remains std-free.
#[cfg(feature = "std")]
extern crate std;

whereat::define_at_crate_info!();

pub mod advanced;
pub mod animation;
mod buffered_row_encoder;
mod capabilities;
pub mod collection;
pub mod color;
mod decode_complexity;
mod detect;
mod effort;
mod encode_plan;
mod encode_pull;
mod error;
pub mod estimate;
pub mod exif;
mod extensions;
mod fidelity;
mod format;
pub mod frame;
mod frame_storage;
/// Cross-codec gain map types (ISO 21496-1).
pub mod gainmap;
/// Codec implementation helpers (not consumer API).
pub mod helpers;
pub mod image;
mod info;
pub mod inventory;
mod limits;
mod metadata;
/// Metadata-only rewrite requests, reports and runtime service contracts.
pub mod metadata_rewrite;
mod negotiate;
mod operating_point;
pub mod operation;
mod orientation;
mod output;
mod output_buffer;
mod output_info;
/// Shared sans-I/O finish patches for image and container output.
pub mod output_patch;
pub mod params;
pub mod plane;
mod policy;
pub mod resources;
mod row_start;
pub mod sample;
mod set;
mod sink;
pub mod source;
pub mod storage;
pub mod time;
mod traits;

// =========================================================================
// Public root: everyday shared types used by both encode and decode
// =========================================================================

// Registry & format detection
pub use format::{ImageFormat, ImageFormatRegistry};
pub use set::{CodecSet, CodecSetError, CodecSetIncrementalDecoder, TranscodeBarrier};

// Image descriptors, metadata & color intent
pub use color::ColorEmitPolicy;
pub use info::{
    Cicp, ContentLightLevel, ImageInfo, ImageSequence, MasteringDisplay, Resolution,
    ResolutionUnit, SourceColor,
};
pub use zenpixels::PixelRect;
mod resolution;
pub use metadata::{IccRetention, Metadata, MetadataPolicy};
pub use orientation::{Orientation, OrientationHint};

// Limits & cooperative cancellation
pub use limits::{LimitExceeded, ResourceLimits, ThreadingPolicy};

// Essential caller error surface (full taxonomy lives in `zencodec::errors`)
pub use capabilities::UnsupportedOperation;
pub use error::{CodecError, CodecErrorExt, ErrorCategory, find_cause};

/// Full error taxonomy and categorization traits.
///
/// Everyday callers only need the root error items ([`CodecError`],
/// [`CodecErrorExt`], [`ErrorCategory`], [`LimitExceeded`],
/// [`UnsupportedOperation`], [`find_cause`]). Codec authors and policy engines
/// matching fine-grained error kinds use this module.
pub mod errors {
    pub use crate::capabilities::UnsupportedOperation;
    pub use crate::error::{
        CategorizedError, CodecError, CodecErrorExt, CodecIoKind, ErrorCategory, ImageError,
        InternalKind, InvalidKind, PolicyKind, RequestError, ResourceError, StreamOffset,
        UnsupportedImageKind, find_cause,
    };
    pub use crate::limits::{LimitExceeded, LimitKind};
    pub use crate::params::ParamParseError;
    pub use crate::resolution::ResolutionError;
}

// =========================================================================
// Crate-level re-exports (qualified access, not individual types)
// =========================================================================
pub use enough;
pub use enough::Unstoppable;
pub use how_far;
pub use how_far::NoPulse;
pub use how_far::{Pulse, SharedPulse};

/// Location-tracing error wrapper, re-exported from [`whereat`].
///
/// `whereat::At` is already part of this crate's public surface (the blanket
/// `impl CategorizedError for At<E>`), so re-exporting it adds no new coupling.
/// It is re-exported because [`At<CodecError>`](crate::CodecError) is the
/// recommended codec `Error` type: a codec can name
/// `zencodec::At<zencodec::CodecError>` and reach `start_at()` / `.at()` (via the
/// re-exported [`ErrorAtExt`] / [`ResultAtExt`]) without depending on `whereat`
/// directly.
pub use whereat;
pub use whereat::{At, ErrorAtExt, ResultAtExt};

// =========================================================================
// pub(crate) re-exports — keep internal `use crate::Foo` paths working
// for items that moved out of the public root into sub-modules.
// =========================================================================

pub(crate) use capabilities::{DecodeCapabilities, EncodeCapabilities};
pub(crate) use error::{CategorizedError, InternalKind, ResourceError};
pub(crate) use extensions::Extensions;
pub(crate) use gainmap::GainMapRender;
pub(crate) use limits::LimitKind;
pub(crate) use output::{DecodeOutput, EncodeOutput};
pub(crate) use output_info::OutputInfo;
pub(crate) use policy::{DecodePolicy, EncodePolicy};
pub(crate) use resolution::ResolutionError;
pub(crate) use sink::DecodeRowSink;

// =========================================================================
// Public sub-modules
// =========================================================================

/// Encode traits, types, and configuration.
///
/// # Trait hierarchy
///
/// ```text
///                                  ┌→ Enc (implements Encoder)
/// EncoderConfig → EncodeJob ──────┼→ RowEnc (implements RowEncoder)
///                                  └→ AnimationFrameEnc (implements AnimationFrameEncoder)
/// ```
///
/// # Object-safe dyn dispatch
///
/// ```text
/// DynEncoderConfig → DynEncodeJob → DynEncoder / DynRowEncoder / DynAnimationFrameEncoder
/// ```
///
/// Codec implementors implement the generic traits. Dispatch callers
/// use the `Dyn*` variants for codec-agnostic operation.
pub mod encode {
    // Traits — config, job, execution
    pub use crate::traits::{
        AnimationFrameEncoder, EncodeJob, EncodeParams, Encoder, EncoderConfig, RowEncoder,
    };

    // Object-safe dyn dispatch
    pub use crate::traits::{
        BoxedError, DynAnimationFrameEncoder, DynEncodeJob, DynEncoder, DynEncoderConfig,
        DynRowEncoder,
    };

    // Row startup & buffering adapters
    pub use crate::buffered_row_encoder::{
        BufferedRowEncoder, BufferedRowError, DynOneShotAdapter,
    };
    pub use crate::row_start::{
        BufferedEncode, BufferedEncodeJob, DynRowAdapter, RowEncodeFn, RowEncodeStart,
        StartedRowEncoder, StartedRowError,
    };
    pub use crate::set::CodecSetRowStart;

    // Types
    pub use crate::capabilities::EncodeCapabilities;
    pub use crate::decode_complexity::{
        DecodeComplexity, DecodeComplexityError, DecodeComplexityOption, DecodeComplexitySet,
    };
    pub use crate::effort::{Effort, EffortError, EffortStep, EffortSupport, WorkBudget};
    pub use crate::encode_plan::{
        ColorCarriers, EncodeDeclaration, EncodePlan, EncodePlanError, InputRequirement,
        InputRetention, OrientationPlan, OutputPhase, SourcePasses,
    };
    pub use crate::encode_pull::{EncodeRows, PullProgress, RowDemand, RowFillError};
    pub use crate::fidelity::{
        Fidelity, FidelityRejection, FidelitySelectionError, FidelityTargetError, LossyTarget,
    };
    pub use crate::negotiate::{
        EncodeMatchKind, EncodeSelection, best_encode_format, best_encode_layout,
        can_represent_losslessly, effective_channel_bits, negotiate_encode_format,
        negotiate_encode_format_lossless, retarget_format_layout,
    };
    pub use crate::operating_point::{
        ConflictPolicy, ConflictResolution, CustomCodecParams, CustomParamsError,
        EncodeParamsError, OperatingPoint, OperatingPointCandidate, ParamsRejection,
        ParamsRejectionStage, ParamsSelection, ParamsSelectionError, ResolutionAdjustment,
        ResolutionAxis, custom_params_eq, enumerate_dyn_operating_points,
        enumerate_dyn_operating_points_with, enumerate_operating_points,
        enumerate_operating_points_with, select_dyn_encode_params, select_encode_params,
    };
    pub use crate::output::{AnimationOutputTiming, EncodeOutput, OutputTiming};
    pub use crate::output_buffer::OutputBuffer;
    pub use crate::params::{
        NamespacePolicy, ParamDescriptor, ParamKind, ParamMap, ParamParseError, ParamScalar,
        ParamValue, SplitEncodeMap,
    };
    pub use crate::policy::{EncodeOrientation, EncodePolicy};
    pub use crate::traits::Unsupported;
}

/// Decode traits, types, and configuration.
///
/// # Trait hierarchy
///
/// ```text
///                                  ┌→ Dec (implements Decode)
/// DecoderConfig → DecodeJob<'a> ──┤→ StreamDec (implements StreamingDecode)
///                                  └→ AnimationFrameDec (implements AnimationFrameDecoder)
/// ```
///
/// # Object-safe dyn dispatch
///
/// ```text
/// DynDecoderConfig → DynDecodeJob → DynDecoder / DynAnimationFrameDecoder / DynStreamingDecoder
/// ```
///
/// Codec implementors implement the generic traits. Dispatch callers
/// use the `Dyn*` variants for codec-agnostic operation.
#[doc = include_str!("../docs/native-strip-streaming.md")]
pub mod decode {
    pub use crate::traits::{
        BoundaryAction, BoundaryId, ControlError, ControlledIncrementalDecode, ControlledProgress,
        DecodeBoundary, DynControlledDecoder, InterpretationFacts, InterpretationState,
        InterpretationUnavailable, erase_controlled,
    };
    // Traits — config, job, execution
    pub use crate::traits::{
        AnimationFrameDecoder, BatchMeta, Decode, DecodeJob, DecodeParams, DecoderConfig,
        DecoderStrips, ErasedError, Event, FusedIncrementalDecoder, IncrementalDecode, Input,
        InputRequest, MetadataUpdate, Progress, StepError, StreamingDecode, erase_incremental,
    };

    // Object-safe dyn dispatch
    pub use crate::traits::{
        BoxedError, DynAnimationFrameDecoder, DynDecodeJob, DynDecoder, DynDecoderConfig,
        DynIncrementalDecoder, DynStreamingDecoder, ErasedIncrementalDecoder,
    };

    // Types
    pub use crate::capabilities::DecodeCapabilities;
    pub use crate::output::{AnimationFrame, DecodeDetails, DecodeOutput, OwnedAnimationFrame};
    pub use crate::output_info::{FrameCompletion, OutputInfo};
    pub use crate::policy::DecodePolicy;
    pub use crate::sink::{
        DecodeRowSink, DeferredColorDelivery, RowMetadata, RowStrip, SinkError, StripDimensions,
    };
    pub use crate::traits::ByteRange;

    pub use crate::negotiate::{
        DecodeNegotiationPolicy, DecodeSelection, FormatMatch, FormatSelection,
        can_represent_losslessly, effective_channel_bits, is_format_available,
        negotiate_decode_target, negotiate_pixel_format, negotiate_pixel_format_for_depth,
        negotiate_pixel_format_from_source, negotiate_pixel_format_from_source_with,
        negotiate_pixel_format_match, retarget_format_layout,
    };

    // Source encoding detection
    pub use crate::detect::SourceEncodingDetails;

    // Shared types re-exported for convenience (commonly needed alongside decode)
    pub use crate::info::{ColorAuthority, EmbeddedMetadata, SourceColor};
    pub use crate::traits::Unsupported;

    // Gain-map decode intent + decoded payloads (the math stays in `ultrahdr-core`).
    pub use crate::gainmap::{DecodedGainMap, GainMapRender};

    // Dynamic parameter maps & schema introspection
    pub use crate::params::{
        NamespacePolicy, ParamDescriptor, ParamKind, ParamMap, ParamParseError, ParamScalar,
        ParamValue, SplitDecodeMap,
    };
}

/// One-import trait bundle: `use zencodec::prelude::*;`.
///
/// Brings every encode/decode trait into scope so `.job()`, `.decoder()`,
/// `.encode()`, `.next_batch()`, and the other trait methods resolve without
/// hunting down individual `use` lines. Types are *not* included — import
/// those from the crate root or the [`encode`]/[`decode`] modules.
pub mod prelude {
    pub use crate::decode::{
        AnimationFrameDecoder, Decode, DecodeJob, DecoderConfig, DynAnimationFrameDecoder,
        DynDecodeJob, DynDecoder, DynDecoderConfig, DynStreamingDecoder, IncrementalDecode,
        StreamingDecode,
    };
    pub use crate::encode::{
        AnimationFrameEncoder, DynAnimationFrameEncoder, DynEncodeJob, DynEncoder,
        DynEncoderConfig, DynRowEncoder, EncodeJob, Encoder, EncoderConfig, RowEncodeStart,
        RowEncoder,
    };
    pub use how_far::{Pulse, SharedPulse};
}
