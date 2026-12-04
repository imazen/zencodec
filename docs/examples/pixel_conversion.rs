//! Executed migration-guide examples; no published API.
#![forbid(unsafe_code)]

mod display {
    // EXAMPLE: convert_display
    use zencodec::{CodecSet, Orientation, ResourceLimits, decode::BoxedError};
    use zenjpeg::JpegDecoderConfig;
    use zenpixels::{PixelBuf, PixelFormat};
    use zenpixels_convert::{ConvertPolicy, PixelConvertExt};

    pub(crate) fn decode_for_display(bytes: &[u8]) -> Result<(PixelBuf, Orientation), BoxedError> {
        let codecs = CodecSet::new()
            .with_limits(ResourceLimits::for_untrusted_input().with_max_pixels(4_000_000))
            .with_decoder(JpegDecoderConfig::new());
        // ANCHOR: convert_display
        let decoded = codecs.decode(bytes)?;
        let orientation = decoded.info().orientation;
        let bgra = decoded
            .into_buffer()
            .convert_to(&PixelFormat::BGRA8_SRGB, &ConvertPolicy::lossless())?;
        // END: convert_display
        // Storage conversion does not apply orientation. The display owns that step.
        // An unsupported color transform is an error, never a request to relabel.
        Ok((bgra, orientation))
    }
    // END EXAMPLE: convert_display
}
pub(crate) use display::decode_for_display;

mod framebuffer {
    // EXAMPLE: convert_framebuffer
    use zencodec::{
        ResourceLimits,
        decode::BoxedError,
        encode::{EncodeJob, EncoderConfig, Fidelity},
    };
    use zenjpeg::JpegEncoderConfig;
    use zenpixels::{PixelBuf, PixelFormat, PixelView};
    use zenpixels_convert::{AlphaPolicy, ConvertPolicy, PixelScanExt, RowPlan};

    #[derive(Debug)]
    pub(crate) struct ExpectedSrgbFramebuffer;
    impl std::fmt::Display for ExpectedSrgbFramebuffer {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("expected caller-rendered BGRA8 sRGB without an attached color profile")
        }
    }
    impl std::error::Error for ExpectedSrgbFramebuffer {}

    pub(crate) fn rgb_for_jpeg(pixels: PixelView<'_>) -> Result<PixelBuf, BoxedError> {
        // This adapter's input is an already rendered framebuffer, not arbitrary
        // decoded ICC/HDR/unknown-color pixels. Those need a color-aware path.
        if pixels.format() != &PixelFormat::BGRA8_SRGB {
            return Err(ExpectedSrgbFramebuffer.into());
        }
        ResourceLimits::for_untrusted_input()
            .with_max_pixels(4_000_000)
            .check_dimensions(pixels.width(), pixels.height())?;
        // ANCHOR: convert_framebuffer
        let claims = pixels.measure_claims(); // Verify every row before authorizing alpha removal.
        let policy = ConvertPolicy::lossless()
            .with_alpha(AlphaPolicy::DiscardIfOpaque)
            .with_source_claims(claims);
        let converter = RowPlan::build(pixels.format(), &PixelFormat::RGB8_SRGB, &policy, None)?;
        let mut rgb = PixelBuf::new(pixels.width(), pixels.height(), PixelFormat::RGB8_SRGB)?;
        {
            let mut destination = rgb.as_view_mut();
            for y in 0..pixels.height() {
                converter.convert_row(pixels.row(y), destination.row_mut(y), pixels.width())?;
            }
        }
        // END: convert_framebuffer
        Ok(rgb)
    }

    pub(crate) fn encode_framebuffer(pixels: PixelView<'_>) -> Result<Vec<u8>, BoxedError> {
        let rgb = rgb_for_jpeg(pixels)?;
        // Conversion preserves these RGB samples. JPEG encoding is intentionally lossy.
        let output = JpegEncoderConfig::new()
            .with_fidelity(Fidelity::codec_quality(85.0))
            .job()
            .with_limits(ResourceLimits::for_untrusted_input())
            .encode(rgb.as_view())?;
        Ok(output.into_vec())
    }
    // END EXAMPLE: convert_framebuffer
}
pub(crate) use framebuffer::{ExpectedSrgbFramebuffer, encode_framebuffer, rgb_for_jpeg};
