//! Common codec traits.
//!
//! ```text
//! ENCODE:
//!                                  ┌→ Enc (implements Encoder — one-shot)
//! EncoderConfig → EncodeJob ──────┼→ RowEnc (implements RowEncoder — streaming/replay)
//!                                  └→ AnimationFrameEnc (implements AnimationFrameEncoder)
//!
//! DECODE:
//!                                  ┌→ Dec (implements Decode)
//! DecoderConfig → DecodeJob<'a> ──┤→ StreamDec (implements StreamingDecode)
//!                                  └→ AnimationFrameDec (implements AnimationFrameDecoder)
//! ```
//!
//! Encoding and decoding are both **type-erased**: encoders accept any pixel
//! format at runtime via [`PixelView`] and dispatch internally based on the
//! descriptor. Decoders return native pixels; the caller provides a ranked
//! preference list of [`PixelFormat`](crate::PixelFormat)s.
//!
//! Color management is explicitly **not** the codec's job. Decoders return
//! native pixels with ICC/CICP metadata. Encoders accept pixels as-is and
//! embed the provided metadata. The caller handles CMS transforms.

mod control;
mod decoder;
mod decoding;
mod dyn_decoding;
mod dyn_encoding;
mod encoder;
mod encoding;
mod incremental;
mod unsupported;

pub use control::{
    BoundaryAction, BoundaryId, ControlError, ControlledIncrementalDecode, ControlledProgress,
    DecodeBoundary, DynControlledDecoder, InterpretationFacts, InterpretationState,
    InterpretationUnavailable, erase_controlled,
};
pub use decoder::{AnimationFrameDecoder, Decode, DecoderStrips, StreamingDecode};
pub use decoding::{DecodeJob, DecodeParams, DecodeParamsError, DecoderConfig};
pub use dyn_decoding::{
    DynAnimationFrameDecoder, DynDecodeJob, DynDecoder, DynDecoderConfig, DynStreamingDecoder,
};
pub use dyn_encoding::{
    DynAnimationFrameEncoder, DynEncodeJob, DynEncoder, DynEncoderConfig, DynRowEncoder,
};
pub use encoder::{AnimationFrameEncoder, Encoder, RowEncoder};
pub use encoding::{EncodeJob, EncodeParams, EncoderConfig};
pub use incremental::{
    BatchMeta, ByteRange, DynIncrementalDecoder, ErasedError, ErasedIncrementalDecoder, Event,
    FusedIncrementalDecoder, IncrementalDecode, Input, InputRequest, MetadataUpdate, Progress,
    StepError, erase_incremental,
};
pub use unsupported::Unsupported;

use alloc::boxed::Box;

/// Boxed error type for type-erased codec operations.
///
/// Used by [`EncodeJob::dyn_encoder`], [`DecodeJob::dyn_decoder`], and
/// related methods that erase the concrete codec type.
pub type BoxedError = Box<dyn core::error::Error + Send + Sync>;

pub(crate) use dyn_encoding::erase_send_job;
