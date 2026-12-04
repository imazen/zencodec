//! Integration tests for 4-tier `DecodeComplexity`, `Normal | Unconstrained`
//! combining, cross-codec `decode_cost`, `check_decode_complexity`,
//! `EncodeParams`, `DynEncoderConfig`, and `CodecSet`.

use alloc::borrow::Cow;
extern crate alloc;

use zencodec::encode::{
    DecodeComplexity, DecodeComplexityError, DecodeComplexityOption, DecodeComplexitySet,
    DynEncodeJob, DynEncoderConfig, EncodeDeclaration, EncodeJob, EncodeOutput, EncodeParams,
    EncodeParamsError, Encoder, EncoderConfig, Unsupported,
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
// 1. Minimal codec config (uses trait defaults: Normal | Unconstrained combined)
// ===========================================================================

#[derive(Clone, Default)]
struct MinimalDecodeComplexityConfig;

impl EncoderConfig for MinimalDecodeComplexityConfig {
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
// 2. JPEG-like config combining Normal | Unconstrained with cross-codec score
// ===========================================================================

static JPEG_LIKE_OPTIONS: [DecodeComplexityOption; 2] = [
    DecodeComplexityOption::new(DecodeComplexity::Fast, "baseline SOF0")
        .with_decode_cost(DecodeComplexityOption::BASELINE_JPEG_COST),
    DecodeComplexityOption::default_combined("progressive").with_decode_cost(1.5),
];

#[derive(Clone, Default)]
struct JpegLikeConfig {
    complexity: DecodeComplexity,
}

impl EncoderConfig for JpegLikeConfig {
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
            DecodeComplexity::Fast | DecodeComplexity::Normal | DecodeComplexity::Unconstrained => {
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

    fn supported_decode_complexities(&self) -> Cow<'static, [DecodeComplexityOption]> {
        Cow::Borrowed(&JPEG_LIKE_OPTIONS)
    }

    fn job(self) -> Self::Job {
        RecordingJob {
            state: self.complexity,
        }
    }
}

#[test]
fn minimal_config_accepts_combined_normal_and_unconstrained_and_rejects_fast() {
    let cfg = MinimalDecodeComplexityConfig;
    assert_eq!(cfg.decode_complexity(), None);
    let opts = cfg.supported_decode_complexities();
    assert_eq!(opts.len(), 1);
    assert_eq!(
        opts[0].aliases(),
        DecodeComplexitySet::NORMAL_AND_UNCONSTRAINED
    );

    assert!(
        cfg.check_decode_complexity(DecodeComplexity::Normal)
            .is_ok()
    );
    assert!(
        cfg.check_decode_complexity(DecodeComplexity::Unconstrained)
            .is_ok()
    );
    assert_eq!(
        cfg.check_decode_complexity(DecodeComplexity::Fast),
        Err(DecodeComplexityError::Unsupported)
    );
    assert_eq!(
        cfg.check_decode_complexity(DecodeComplexity::Fastest),
        Err(DecodeComplexityError::Unsupported)
    );

    let img = ImageCharacteristics::new(64, 64, FMT_RGB8);
    let p_norm = cfg
        .clone()
        .try_with_decode_complexity(DecodeComplexity::Normal)
        .unwrap()
        .try_resolve_operating_point(&img)
        .unwrap();
    let p_unc = cfg
        .try_with_decode_complexity(DecodeComplexity::Unconstrained)
        .unwrap()
        .try_resolve_operating_point(&img)
        .unwrap();
    // Default resolver leaves resolved_fingerprint == None (row-safe: never falsely merges)
    assert_eq!(p_norm.resolved_fingerprint(), None);
    assert!(!p_norm.collapses_with(&p_unc));
    assert_eq!(
        p_norm.effective_decode_complexity(),
        p_unc.effective_decode_complexity()
    );
}

#[test]
fn jpeg_like_config_exposes_scores_and_combines_normal_unconstrained() {
    let cfg = JpegLikeConfig::default();
    let opts = cfg.supported_decode_complexities();
    assert_eq!(opts.len(), 2);
    assert_eq!(opts[0].tier(), DecodeComplexity::Fast);
    assert_eq!(opts[0].decode_cost(), Some(1.0));
    assert_eq!(
        opts[1].aliases(),
        DecodeComplexitySet::NORMAL_AND_UNCONSTRAINED
    );
    assert_eq!(opts[1].decode_cost(), Some(1.5));

    // Borrowed probes do not consume `cfg`.
    assert!(cfg.check_decode_complexity(DecodeComplexity::Fast).is_ok());
    assert!(
        cfg.check_decode_complexity(DecodeComplexity::Normal)
            .is_ok()
    );
    assert_eq!(
        cfg.check_decode_complexity(DecodeComplexity::Fastest),
        Err(DecodeComplexityError::Unsupported)
    );

    let img = ImageCharacteristics::new(64, 64, FMT_RGB8);
    let p_fast = cfg
        .clone()
        .try_with_decode_complexity(DecodeComplexity::Fast)
        .unwrap()
        .try_resolve_operating_point(&img)
        .unwrap();
    let p_normal = cfg
        .clone()
        .try_with_decode_complexity(DecodeComplexity::Normal)
        .unwrap()
        .try_resolve_operating_point(&img)
        .unwrap();
    let p_unconstrained = cfg
        .try_with_decode_complexity(DecodeComplexity::Unconstrained)
        .unwrap()
        .try_resolve_operating_point(&img)
        .unwrap();

    assert_eq!(p_fast.effective_decode_complexity(), DecodeComplexity::Fast);
    assert_eq!(
        p_normal.effective_decode_complexity(),
        DecodeComplexity::Unconstrained
    );
    assert_eq!(
        p_unconstrained.effective_decode_complexity(),
        DecodeComplexity::Unconstrained
    );
    assert_eq!(p_fast.decode_cost(), Some(1.0));
    assert_eq!(p_normal.decode_cost(), Some(1.5));
    assert_eq!(p_unconstrained.decode_cost(), Some(1.5));

    // Snap-to-most-possible: Fastest snaps to Fast (NOT Unconstrained) on JPEG-like config!
    assert_eq!(
        DecodeComplexity::Fastest
            .snap_to_supported(&opts)
            .map(|o| o.tier()),
        Some(DecodeComplexity::Fast)
    );
}

#[test]
fn encode_params_forwards_through_dyn_and_codec_set() {
    let dyn_minimal: &dyn DynEncoderConfig = &MinimalDecodeComplexityConfig;
    let dyn_jpeg: &dyn DynEncoderConfig = &JpegLikeConfig::default();

    let params_fast = EncodeParams::new().with_decode_complexity(DecodeComplexity::Fast);
    assert_eq!(
        params_fast.decode_complexity(),
        Some(DecodeComplexity::Fast)
    );

    let job = dyn_jpeg
        .dyn_job_with(&params_fast)
        .expect("jpeg-like config accepts Fast via EncodeParams");
    assert_eq!(
        job_state::<DecodeComplexity>(&*job),
        &DecodeComplexity::Fast
    );

    let image = ImageCharacteristics::new(16, 16, FMT_RGB8);
    let compute = ComputeEnvironment::default();
    assert!(
        dyn_jpeg
            .estimate_encode_resources_with(&params_fast, &image, &compute)
            .is_ok()
    );

    let params_fastest = EncodeParams::new().with_decode_complexity(DecodeComplexity::Fastest);
    let job_err = dyn_jpeg
        .dyn_job_with(&params_fastest)
        .expect_err("jpeg-like rejects Fastest");
    assert!(matches!(
        job_err,
        EncodeParamsError::DecodeComplexity(DecodeComplexityError::Unsupported)
    ));

    // Minimal config accepts Normal and Unconstrained, rejects Fast.
    assert!(
        dyn_minimal
            .dyn_job_with(&EncodeParams::new().with_decode_complexity(DecodeComplexity::Normal))
            .is_ok()
    );
    assert!(
        dyn_minimal
            .dyn_job_with(
                &EncodeParams::new().with_decode_complexity(DecodeComplexity::Unconstrained)
            )
            .is_ok()
    );
    let minimal_err = dyn_minimal
        .dyn_job_with(&params_fast)
        .expect_err("minimal rejects Fast");
    assert!(matches!(
        minimal_err,
        EncodeParamsError::DecodeComplexity(DecodeComplexityError::Unsupported)
    ));

    let codecs = CodecSet::new().with_encoder(JpegLikeConfig::default());
    let pixels = PixelView::new(&[0u8; 12], 2, 2, 6, &zenpixels::formats::RGB8_SRGB).unwrap();
    let output = codecs
        .encode_with_params(ImageFormat::Avif, &params_fast, pixels.clone())
        .expect("CodecSet encodes with supported Fast tier");
    assert_eq!(output.format(), ImageFormat::Avif);

    let err = codecs
        .encode_with_params(ImageFormat::Avif, &params_fastest, pixels)
        .expect_err("CodecSet rejects unsupported Fastest tier");
    match err {
        CodecSetError::Codec(inner) => {
            assert!(matches!(
                inner.downcast_ref::<EncodeParamsError>(),
                Some(EncodeParamsError::DecodeComplexity(
                    DecodeComplexityError::Unsupported
                ))
            ));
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
