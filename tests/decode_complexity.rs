//! Integration tests for `DecodeComplexity` across unsupported and selective
//! configs, `EncodeParams`, `DynEncoderConfig`, and `CodecSet`.

use zencodec::encode::{
    DecodeComplexity, DecodeComplexityError, DynEncodeJob, DynEncoderConfig, EncodeDeclaration,
    EncodeJob, EncodeOutput, EncodeParams, Encoder, EncoderConfig, Unsupported,
};
use zencodec::errors::{CategorizedError, ErrorCategory, RequestError};
use zencodec::estimate::{ComputeEnvironment, ImageCharacteristics};
use zencodec::{
    CodecSet, CodecSetError, ImageFormat, Metadata, ResourceLimits, SharedPulse,
    UnsupportedOperation,
};
use zenpixels::{PixelFormat, PixelView};

const FMT_RGB8: PixelFormat = PixelFormat::RGB8_SRGB;
static RGB8_FORMATS: [PixelFormat; 1] = [FMT_RGB8];

#[derive(Clone, Copy)]
struct DummyEnc;

impl Encoder for DummyEnc {
    type Error = UnsupportedOperation;

    fn reject(op: UnsupportedOperation) -> Self::Error {
        op
    }

    fn encode(self, _pixels: PixelView<'_>) -> Result<EncodeOutput, Self::Error> {
        Ok(EncodeOutput::new(Vec::new(), ImageFormat::Avif))
    }
}

struct RecordingJob<S> {
    state: S,
}

impl<S: Clone + Send + 'static> EncodeJob for RecordingJob<S> {
    type Error = UnsupportedOperation;
    type Enc = DummyEnc;
    type RowEnc = Unsupported<UnsupportedOperation>;
    type AnimationFrameEnc = Unsupported<UnsupportedOperation>;

    fn with_pulse(self, _pulse: SharedPulse) -> Self {
        self
    }

    fn with_limits(self, _limits: ResourceLimits) -> Self {
        self
    }

    fn with_unfiltered_metadata(self, _metadata: Metadata) -> Self {
        self
    }

    fn encoder(self) -> Result<Self::Enc, Self::Error> {
        Ok(DummyEnc)
    }

    fn row_encoder(self, _declaration: &EncodeDeclaration) -> Result<Self::RowEnc, Self::Error> {
        Err(UnsupportedOperation::RowLevelEncode)
    }

    fn animation_frame_encoder(self) -> Result<Self::AnimationFrameEnc, Self::Error> {
        Err(UnsupportedOperation::AnimationEncode)
    }

    fn extensions(&self) -> Option<&dyn core::any::Any> {
        Some(&self.state)
    }
}

fn job_state<S: Clone + 'static>(job: &dyn DynEncodeJob) -> &S {
    job.extensions()
        .and_then(|ext| ext.downcast_ref::<S>())
        .expect("job extension state")
}

// ===========================================================================
// 1. Minimal / unsupported codec config (uses trait defaults)
// ===========================================================================

#[derive(Clone, Default)]
struct UnsupportedDecodeComplexityConfig;

impl EncoderConfig for UnsupportedDecodeComplexityConfig {
    type Error = UnsupportedOperation;
    type Job = RecordingJob<()>;

    fn format() -> ImageFormat {
        ImageFormat::Pnm
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        &RGB8_FORMATS
    }

    fn job(self) -> Self::Job {
        RecordingJob { state: () }
    }
}

// ===========================================================================
// 2. Selective config (supports Normal, Balanced, Fast, Unconstrained; rejects Fastest)
// ===========================================================================

#[derive(Clone, Default)]
struct SelectiveDecodeComplexityConfig {
    complexity: DecodeComplexity,
}

impl EncoderConfig for SelectiveDecodeComplexityConfig {
    type Error = UnsupportedOperation;
    type Job = RecordingJob<DecodeComplexity>;

    fn format() -> ImageFormat {
        ImageFormat::Avif
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        &RGB8_FORMATS
    }

    fn try_with_decode_complexity(
        mut self,
        complexity: DecodeComplexity,
    ) -> Result<Self, DecodeComplexityError> {
        match complexity {
            DecodeComplexity::Fast
            | DecodeComplexity::Balanced
            | DecodeComplexity::Normal
            | DecodeComplexity::Unconstrained => {
                self.complexity = complexity;
                Ok(self)
            }
            DecodeComplexity::Fastest => Err(DecodeComplexityError::Unsupported),
            _ => Err(DecodeComplexityError::Unsupported),
        }
    }

    fn decode_complexity(&self) -> Option<DecodeComplexity> {
        Some(self.complexity)
    }

    fn job(self) -> Self::Job {
        RecordingJob {
            state: self.complexity,
        }
    }
}

// ===========================================================================
// Tests
// ===========================================================================

#[test]
fn minimal_config_accepts_unconstrained_and_rejects_constrained_tiers() {
    let cfg = UnsupportedDecodeComplexityConfig;
    assert_eq!(cfg.decode_complexity(), None);

    let unconstrained = cfg
        .clone()
        .try_with_decode_complexity(DecodeComplexity::Unconstrained)
        .expect("Unconstrained is a no-op default");
    assert_eq!(unconstrained.decode_complexity(), None);

    for tier in [
        DecodeComplexity::Fastest,
        DecodeComplexity::Fast,
        DecodeComplexity::Balanced,
        DecodeComplexity::Normal,
    ] {
        assert_eq!(
            cfg.clone().try_with_decode_complexity(tier).err(),
            Some(DecodeComplexityError::Unsupported)
        );
    }
}

#[test]
fn selective_config_applies_supported_tiers_and_rejects_fastest() {
    let cfg = SelectiveDecodeComplexityConfig::default();
    assert_eq!(
        cfg.decode_complexity(),
        Some(DecodeComplexity::Unconstrained)
    );

    for tier in [
        DecodeComplexity::Normal,
        DecodeComplexity::Balanced,
        DecodeComplexity::Fast,
        DecodeComplexity::Unconstrained,
    ] {
        let updated = cfg
            .clone()
            .try_with_decode_complexity(tier)
            .expect("supported tier");
        assert_eq!(updated.decode_complexity(), Some(tier));
        let job = updated.job();
        assert_eq!(job.state, tier);
    }

    assert_eq!(
        cfg.try_with_decode_complexity(DecodeComplexity::Fastest)
            .err(),
        Some(DecodeComplexityError::Unsupported)
    );
}

#[test]
fn encode_params_forwards_through_dyn_encoder_config() {
    let dyn_minimal: &dyn DynEncoderConfig = &UnsupportedDecodeComplexityConfig;
    let dyn_selective: &dyn DynEncoderConfig = &SelectiveDecodeComplexityConfig::default();

    let params_fast = EncodeParams::new().with_decode_complexity(DecodeComplexity::Fast);
    assert_eq!(
        params_fast.decode_complexity(),
        Some(DecodeComplexity::Fast)
    );

    let job = dyn_selective
        .dyn_job_with(&params_fast)
        .expect("selective config accepts Fast via EncodeParams");
    assert_eq!(
        job_state::<DecodeComplexity>(&*job),
        &DecodeComplexity::Fast
    );

    let image = ImageCharacteristics::new(16, 16, FMT_RGB8);
    let compute = ComputeEnvironment::default();
    assert!(
        dyn_selective
            .estimate_encode_resources_with(&params_fast, &image, &compute)
            .is_ok()
    );

    let params_fastest = EncodeParams::new().with_decode_complexity(DecodeComplexity::Fastest);
    let job_err = dyn_selective
        .dyn_job_with(&params_fastest)
        .err()
        .expect("selective config rejects Fastest");
    assert_eq!(
        job_err.downcast_ref::<DecodeComplexityError>(),
        Some(&DecodeComplexityError::Unsupported)
    );

    let est_err = dyn_selective
        .estimate_encode_resources_with(&params_fastest, &image, &compute)
        .expect_err("estimate rejects Fastest");
    assert_eq!(
        est_err.downcast_ref::<DecodeComplexityError>(),
        Some(&DecodeComplexityError::Unsupported)
    );

    let minimal_err = dyn_minimal
        .dyn_job_with(&params_fast)
        .err()
        .expect("minimal config rejects Fast via EncodeParams");
    assert_eq!(
        minimal_err.downcast_ref::<DecodeComplexityError>(),
        Some(&DecodeComplexityError::Unsupported)
    );

    let params_unconstrained =
        EncodeParams::new().with_decode_complexity(DecodeComplexity::Unconstrained);
    assert!(dyn_minimal.dyn_job_with(&params_unconstrained).is_ok());
}

#[test]
fn encode_params_forwards_through_codec_set() {
    let codecs = CodecSet::new().with_encoder(SelectiveDecodeComplexityConfig::default());
    let pixels = PixelView::new(&[0u8; 12], 2, 2, 6, &zenpixels::formats::RGB8_SRGB).unwrap();

    let params_fast = EncodeParams::new().with_decode_complexity(DecodeComplexity::Fast);
    let output = codecs
        .encode_with_params(ImageFormat::Avif, &params_fast, pixels.clone())
        .expect("CodecSet encodes with supported Fast tier");
    assert_eq!(output.format(), ImageFormat::Avif);

    let params_fastest = EncodeParams::new().with_decode_complexity(DecodeComplexity::Fastest);
    let err = codecs
        .encode_with_params(ImageFormat::Avif, &params_fastest, pixels)
        .expect_err("CodecSet rejects unsupported Fastest tier");
    match err {
        CodecSetError::Codec(inner) => {
            assert_eq!(
                inner.downcast_ref::<DecodeComplexityError>(),
                Some(&DecodeComplexityError::Unsupported)
            );
        }
        other => panic!("expected CodecSetError::Codec, got {other:?}"),
    }
}

#[test]
fn error_categories_map_to_decode_complexity() {
    assert_eq!(
        DecodeComplexityError::Unsupported.category(),
        ErrorCategory::Request(RequestError::Unsupported(
            UnsupportedOperation::DecodeComplexity,
        ))
    );
    assert_eq!(
        UnsupportedOperation::DecodeComplexity.name(),
        "decode_complexity"
    );
}
