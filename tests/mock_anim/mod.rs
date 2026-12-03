//! Mock animation codec implementing zencodec traits.
//!
//! Supports RGB8 and RGBA8. Implements:
//! - One-shot decode (Decode)
//! - Streaming decode (StreamingDecode)
//! - Full-frame animation decode (AnimationFrameDecoder)
//! - One-shot encode (Encoder) with push_rows + encode_from
//! - Full-frame animation encode (AnimationFrameEncoder)
//!
//! Used to exercise trait paths that the PNM codec doesn't cover.

use std::borrow::Cow;

use zencodec::decode::{
    AnimationFrameDecoder, DecodeCapabilities, DecodeJob, DecodeOutput, DecoderConfig, OutputInfo,
    StreamingDecode,
};
use zencodec::encode::{
    AnimationFrameEncoder, EncodeCapabilities, EncodeJob, EncodeOutput, Encoder, EncoderConfig,
};
use zencodec::{
    AnimationFrame, ImageFormat, ImageInfo, ImageSequence, Metadata, ResourceLimits,
    UnsupportedOperation,
};

use enough::{Stop, StopReason};
use zencodec::decode::{DecodeRowSink, SinkError};
use zenpixels::{PixelBuf, PixelFormat, PixelView, PixelViewMut};

// =========================================================================
// Error
// =========================================================================

#[derive(Debug)]
pub enum MockError {
    Unsupported(UnsupportedOperation),
    InvalidData(String),
    Cancelled(StopReason),
    LimitExceeded(zencodec::LimitExceeded),
    Sink(SinkError),
}

impl std::fmt::Display for MockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(e) => write!(f, "mock: unsupported: {e}"),
            Self::InvalidData(s) => write!(f, "mock: invalid: {s}"),
            Self::Cancelled(r) => write!(f, "mock: cancelled: {r}"),
            Self::LimitExceeded(e) => write!(f, "mock: limit: {e}"),
            Self::Sink(e) => write!(f, "mock: sink: {e}"),
        }
    }
}

impl std::error::Error for MockError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unsupported(e) => Some(e),
            Self::LimitExceeded(e) => Some(e),
            Self::Sink(e) => Some(e.as_ref()),
            _ => None,
        }
    }
}

impl From<UnsupportedOperation> for MockError {
    fn from(e: UnsupportedOperation) -> Self {
        Self::Unsupported(e)
    }
}

impl From<StopReason> for MockError {
    fn from(r: StopReason) -> Self {
        Self::Cancelled(r)
    }
}

impl From<zencodec::LimitExceeded> for MockError {
    fn from(e: zencodec::LimitExceeded) -> Self {
        Self::LimitExceeded(e)
    }
}

// =========================================================================
// Wire format: trivial header + raw pixels
// =========================================================================
// Header: "MOCK" (4) + width:u32 LE + height:u32 LE + frame_count:u32 LE
//         + bpp:u8 (3=RGB8, 4=RGBA8) + duration_ms:u32 LE per frame
// Then raw pixel data per frame: width * height * bpp bytes

const HEADER_SIZE: usize = 4 + 4 + 4 + 4 + 1;

fn encode_mock_data(frames: &[(PixelView<'_>, u32)]) -> Vec<u8> {
    assert!(!frames.is_empty());
    let (first, _) = &frames[0];
    let w = first.width();
    let h = first.height();
    let bpp = first.format().clone().layout().bytes_per_pixel();
    let frame_count = frames.len() as u32;

    let mut data = Vec::new();
    data.extend_from_slice(b"MOCK");
    data.extend_from_slice(&w.to_le_bytes());
    data.extend_from_slice(&h.to_le_bytes());
    data.extend_from_slice(&frame_count.to_le_bytes());
    data.push(bpp as u8);

    for (ps, duration_ms) in frames {
        data.extend_from_slice(&duration_ms.to_le_bytes());
        for y in 0..ps.height() {
            data.extend_from_slice(ps.row(y));
        }
    }
    data
}

fn parse_mock_header(data: &[u8]) -> Result<(u32, u32, u32, u8), MockError> {
    if data.len() < HEADER_SIZE || &data[..4] != b"MOCK" {
        return Err(MockError::InvalidData("bad mock header".into()));
    }
    let w = u32::from_le_bytes(data[4..8].try_into().unwrap());
    let h = u32::from_le_bytes(data[8..12].try_into().unwrap());
    let fc = u32::from_le_bytes(data[12..16].try_into().unwrap());
    let bpp = data[16];
    if w == 0 || h == 0 || fc == 0 || (bpp != 3 && bpp != 4) {
        return Err(MockError::InvalidData("bad dimensions or bpp".into()));
    }
    Ok((w, h, fc, bpp))
}

fn descriptor_for_bpp(bpp: u8) -> PixelFormat {
    match bpp {
        3 => PixelFormat::RGB8_SRGB,
        4 => PixelFormat::RGBA8_SRGB,
        _ => unreachable!(),
    }
}

// =========================================================================
// Decode: Config → Job → Decoder / StreamingDecoder / AnimationFrameDecoder
// =========================================================================

#[derive(Clone, Debug)]
pub struct MockDecoderConfig;

static MOCK_DECODE_CAPS: DecodeCapabilities = DecodeCapabilities::new()
    .with_cheap_probe(true)
    .with_animation(true)
    .with_streaming(true)
    .with_native_alpha(true)
    .with_stop(true);

impl DecoderConfig for MockDecoderConfig {
    type Error = MockError;
    type Job<'a> = MockDecodeJob;

    fn formats() -> &'static [ImageFormat] {
        // Use Pnm as a placeholder since we can't create custom formats easily
        &[ImageFormat::Pnm]
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        static SUPPORTED: &[PixelFormat] = &[PixelFormat::RGB8_SRGB, PixelFormat::RGBA8_SRGB];
        SUPPORTED
    }

    fn capabilities() -> &'static DecodeCapabilities {
        &MOCK_DECODE_CAPS
    }

    fn job<'a>(self) -> Self::Job<'a> {
        MockDecodeJob {
            limits: ResourceLimits::none(),
            stop: None,
            policy: None,
            crop: None,
            orientation: None,
            start_frame: None,
            ext: MockDecodeExtensions::default(),
        }
    }
}

pub struct MockDecodeJob {
    limits: ResourceLimits,
    stop: Option<zencodec::SharedPulse>,
    policy: Option<zencodec::decode::DecodePolicy>,
    crop: Option<(u32, u32, u32, u32)>,
    orientation: Option<zencodec::OrientationHint>,
    start_frame: Option<u32>,
    pub ext: MockDecodeExtensions,
}

impl MockDecodeJob {
    fn still_geometry(
        &self,
        width: u32,
        height: u32,
    ) -> Result<([u32; 4], zencodec::Orientation), MockError> {
        let [x, y, w, h] = self
            .crop
            .map_or([0, 0, width, height], |(x, y, w, h)| [x, y, w, h]);
        if w == 0
            || h == 0
            || x.checked_add(w).is_none_or(|end| end > width)
            || y.checked_add(h).is_none_or(|end| end > height)
        {
            return Err(MockError::InvalidData("crop outside mock image".into()));
        }
        let orientation = match self.orientation {
            Some(
                zencodec::OrientationHint::CorrectAndTransform(o)
                | zencodec::OrientationHint::ExactTransform(o),
            ) => o,
            _ => zencodec::Orientation::Identity,
        };
        Ok(([x, y, w, h], orientation))
    }
}

impl<'a> DecodeJob<'a> for MockDecodeJob {
    type Error = MockError;
    type Dec = MockDec<'a>;
    type StreamDec = MockStreamDec<'a>;
    type AnimationFrameDec = MockAnimationFrameDec;

    fn with_pulse(mut self, stop: zencodec::SharedPulse) -> Self {
        self.stop = Some(stop);
        self
    }

    fn with_limits(mut self, limits: ResourceLimits) -> Self {
        self.limits = limits;
        self
    }

    fn try_set_policy(
        &mut self,
        policy: zencodec::decode::DecodePolicy,
    ) -> Result<(), UnsupportedOperation> {
        self.policy = Some(policy);
        Ok(())
    }

    fn with_crop_hint(mut self, crop: zencodec::Rect) -> Self {
        self.crop = Some((crop.x, crop.y, crop.width, crop.height));
        self
    }

    fn with_orientation(mut self, hint: zencodec::OrientationHint) -> Self {
        self.orientation = Some(hint);
        self
    }

    fn with_start_frame_index(mut self, index: u32) -> Self {
        self.start_frame = Some(index);
        self
    }

    fn extensions(&self) -> Option<&dyn std::any::Any> {
        Some(&self.ext)
    }

    fn extensions_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(&mut self.ext)
    }

    fn probe(&self, data: &[u8]) -> Result<ImageInfo, MockError> {
        let (w, h, fc, _bpp) = parse_mock_header(data)?;
        let sequence = if fc > 1 {
            ImageSequence::Animation {
                frame_count: Some(fc),
                loop_count: None,
                random_access: false,
            }
        } else {
            ImageSequence::Single
        };
        Ok(ImageInfo::new(w, h, ImageFormat::Pnm).with_sequence(sequence))
    }

    fn output_info(&self, data: &[u8]) -> Result<OutputInfo, MockError> {
        let (w, h, _fc, bpp) = parse_mock_header(data)?;
        let (crop, orientation) = self.still_geometry(w, h)?;
        let (w, h) = orientation.output_dimensions(crop[2], crop[3]);
        let mut info = OutputInfo::full_decode(w, h, descriptor_for_bpp(bpp))
            .with_orientation_applied(orientation);
        if self.crop.is_some() {
            info = info.with_crop_applied(crop);
        }
        Ok(info)
    }

    fn decoder(
        self,
        data: Cow<'a, [u8]>,
        _preferred: &[PixelFormat],
    ) -> Result<MockDec<'a>, MockError> {
        let (w, h, _, _) = parse_mock_header(&data)?;
        self.limits.check_dimensions(w, h)?;
        if let Some(ref stop) = self.stop {
            stop.check()?;
        }
        let (crop, orientation) = self.still_geometry(w, h)?;
        Ok(MockDec {
            data,
            crop,
            orientation,
        })
    }

    fn push_decoder(
        self,
        data: Cow<'a, [u8]>,
        sink: &mut dyn DecodeRowSink,
        preferred: &[PixelFormat],
    ) -> Result<OutputInfo, MockError> {
        zencodec::helpers::copy_decode_to_sink(self, data, sink, preferred, MockError::Sink)
    }

    fn streaming_decoder(
        self,
        data: Cow<'a, [u8]>,
        _preferred: &[PixelFormat],
    ) -> Result<MockStreamDec<'a>, MockError> {
        let (w, h, _, bpp) = parse_mock_header(&data)?;
        self.limits.check_dimensions(w, h)?;
        Ok(MockStreamDec {
            data,
            current_row: 0,
            width: w,
            height: h,
            bpp,
        })
    }

    fn animation_frame_decoder(
        self,
        data: Cow<'a, [u8]>,
        _preferred: &[PixelFormat],
    ) -> Result<MockAnimationFrameDec, MockError> {
        let (w, h, fc, bpp) = parse_mock_header(&data)?;
        self.limits.check_dimensions(w, h)?;
        let owned = data.into_owned();
        Ok(MockAnimationFrameDec {
            data: owned,
            width: w,
            height: h,
            frame_count: fc,
            bpp,
            current_frame: self.start_frame.unwrap_or(0),
        })
    }
}

// --- One-shot decoder ---

#[derive(Debug)]
pub struct MockDec<'a> {
    data: Cow<'a, [u8]>,
    crop: [u32; 4],
    orientation: zencodec::Orientation,
}

impl<'a> zencodec::decode::Decode for MockDec<'a> {
    type Error = MockError;

    fn decode(self) -> Result<DecodeOutput, MockError> {
        let (w, h, _fc, bpp) = parse_mock_header(&self.data)?;
        let desc = descriptor_for_bpp(bpp);
        let frame_size = w as usize * h as usize * bpp as usize;
        let data_start = HEADER_SIZE + 4; // skip first frame's duration_ms
        if self.data.len() < data_start + frame_size {
            return Err(MockError::InvalidData("truncated frame data".into()));
        }
        let pixels = &self.data[data_start..data_start + frame_size];
        let [cx, cy, cw, ch] = self.crop;
        let (dw, dh) = self.orientation.output_dimensions(cw, ch);
        let mut buf = PixelBuf::new(dw, dh, desc)
            .map_err(|e| MockError::InvalidData(format!("buffer: {e}")))?;
        let mut output = buf.as_view_mut();
        let bpp = bpp as usize;
        for y in 0..ch {
            for x in 0..cw {
                let (dx, dy) = self.orientation.map_pixel_coordinates((x, y), (cw, ch));
                let src = ((cy + y) as usize * w as usize + (cx + x) as usize) * bpp;
                let dst = dx as usize * bpp;
                output.row_mut(dy)[dst..dst + bpp].copy_from_slice(&pixels[src..src + bpp]);
            }
        }
        let info = ImageInfo::new(w, h, ImageFormat::Pnm);
        Ok(DecodeOutput::new(buf, info))
    }
}

// --- Streaming decoder (yields 1 row at a time) ---

pub struct MockStreamDec<'a> {
    data: Cow<'a, [u8]>,
    current_row: u32,
    width: u32,
    height: u32,
    bpp: u8,
}

impl<'a> StreamingDecode for MockStreamDec<'a> {
    type Error = MockError;

    fn next_batch(&mut self) -> Result<Option<(u32, PixelView<'_>)>, MockError> {
        if self.current_row >= self.height {
            return Ok(None);
        }
        let row_bytes = self.width as usize * self.bpp as usize;
        let data_start = HEADER_SIZE + 4; // skip first frame duration
        let offset = data_start + self.current_row as usize * row_bytes;
        if offset + row_bytes > self.data.len() {
            return Err(MockError::InvalidData("truncated streaming data".into()));
        }
        let desc = descriptor_for_bpp(self.bpp);
        let row_data = &self.data[offset..offset + row_bytes];
        let ps = PixelView::new_with_format_cow(
            row_data,
            self.width,
            1,
            row_bytes,
            zenpixels::FormatCow::from_owned(desc),
        )
        .map_err(|e| MockError::InvalidData(format!("slice: {e}")))?;
        let y = self.current_row;
        self.current_row += 1;
        Ok(Some((y, ps)))
    }

    fn info(&self) -> &ImageInfo {
        // leak for simplicity in test code
        let info = ImageInfo::new(self.width, self.height, ImageFormat::Pnm);
        Box::leak(Box::new(info))
    }
}

// --- Full-frame animation decoder ---

pub struct MockAnimationFrameDec {
    data: Vec<u8>,
    width: u32,
    height: u32,
    frame_count: u32,
    bpp: u8,
    current_frame: u32,
}

impl MockAnimationFrameDec {
    pub fn pixel_address(&self, index: usize) -> *const u8 {
        let span = self.width as usize * self.height as usize * self.bpp as usize;
        self.data[HEADER_SIZE + 4 + index * (4 + span)..].as_ptr()
    }
}

impl AnimationFrameDecoder for MockAnimationFrameDec {
    type Error = MockError;

    fn wrap_sink_error(err: SinkError) -> MockError {
        MockError::Sink(err)
    }

    fn info(&self) -> &ImageInfo {
        Box::leak(Box::new(
            ImageInfo::new(self.width, self.height, ImageFormat::Pnm).with_sequence(
                ImageSequence::Animation {
                    frame_count: Some(self.frame_count),
                    loop_count: None,
                    random_access: false,
                },
            ),
        ))
    }

    fn frame_count(&self) -> Option<u32> {
        Some(self.frame_count)
    }

    fn loop_count(&self) -> Option<u32> {
        Some(0) // infinite loop
    }

    fn render_next_frame(
        &mut self,
        stop: Option<&dyn zencodec::Pulse>,
    ) -> Result<Option<AnimationFrame<'_>>, MockError> {
        if let Some(s) = stop {
            s.check()?;
        }
        if self.current_frame >= self.frame_count {
            return Ok(None);
        }

        let frame_pixels = self.width as usize * self.height as usize * self.bpp as usize;
        let frame_data_size = 4 + frame_pixels; // duration + pixels
        let frame_offset = HEADER_SIZE + self.current_frame as usize * frame_data_size;

        if frame_offset + frame_data_size > self.data.len() {
            return Err(MockError::InvalidData("truncated animation data".into()));
        }

        let duration_ms = u32::from_le_bytes(
            self.data[frame_offset..frame_offset + 4]
                .try_into()
                .unwrap(),
        );
        let pixel_start = frame_offset + 4;
        let pixel_end = pixel_start + frame_pixels;
        let desc = descriptor_for_bpp(self.bpp);
        let row_bytes = self.width as usize * self.bpp as usize;

        let ps = PixelView::new_with_format_cow(
            &self.data[pixel_start..pixel_end],
            self.width,
            self.height,
            row_bytes,
            zenpixels::FormatCow::from_owned(desc),
        )
        .map_err(|e| MockError::InvalidData(format!("frame slice: {e}")))?;

        let frame = match duration_ms {
            // Reserved fixture markers encode distinct rational source timings.
            0xFFFF_FFF0 | 0xFFFF_FFF1 => {
                use zencodec::{
                    animation::FrameDuration,
                    time::{TimeBase, Timestamp},
                };
                let (numerator, denominator, ticks) = if duration_ms == 0xFFFF_FFF0 {
                    (1, 24, 17)
                } else {
                    (7, 120, 22)
                };
                AnimationFrame::with_duration(
                    ps,
                    FrameDuration::new(numerator, denominator).unwrap(),
                    self.current_frame,
                )
                .with_pts(Some(Timestamp::new(ticks, TimeBase::new(1, 120).unwrap())))
            }
            _ => AnimationFrame::new(ps, duration_ms, self.current_frame),
        };
        self.current_frame += 1;
        Ok(Some(frame))
    }

    fn render_next_frame_to_sink(
        &mut self,
        stop: Option<&dyn zencodec::Pulse>,
        sink: &mut dyn DecodeRowSink,
    ) -> Result<Option<OutputInfo>, MockError> {
        zencodec::helpers::copy_frame_to_sink(self, stop, sink)
    }
}

// =========================================================================
// Extension types (for testing extensions() / extensions_mut())
// =========================================================================

/// Mock encode extensions — codec-specific knobs accessible through dyn dispatch.
#[derive(Debug, Default)]
pub struct MockEncodeExtensions {
    pub optimize: bool,
    pub custom_tag: Option<String>,
}

/// Mock decode extensions.
#[derive(Debug, Default)]
pub struct MockDecodeExtensions {
    pub strict_parsing: bool,
}

// =========================================================================
// Encode: Config → Job → Encoder / AnimationFrameEncoder
// =========================================================================

#[derive(Clone, Debug)]
pub struct MockEncoderConfig {
    fidelity: Option<zencodec::encode::Fidelity>,
    effort: Option<i32>,
    alpha_quality: Option<f32>,
}

impl MockEncoderConfig {
    pub fn new() -> Self {
        Self {
            fidelity: None,
            effort: None,
            alpha_quality: None,
        }
    }
}

static MOCK_ENCODE_CAPS: EncodeCapabilities = EncodeCapabilities::new()
    .with_lossless(true)
    .with_lossy(true)
    .with_native_alpha(true)
    .with_animation(true)
    .with_push_rows(true)
    .with_encode_from(true)
    .with_stop(true)
    .with_icc(true)
    .with_exif(true)
    .with_effort_range(0, 10)
    .with_quality_range(0.0, 100.0);

impl EncoderConfig for MockEncoderConfig {
    type Error = MockError;
    type Job = MockEncodeJob;

    fn format() -> ImageFormat {
        ImageFormat::Pnm
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        static SUPPORTED: &[PixelFormat] = &[PixelFormat::RGB8_SRGB, PixelFormat::RGBA8_SRGB];
        SUPPORTED
    }

    fn capabilities() -> &'static EncodeCapabilities {
        &MOCK_ENCODE_CAPS
    }

    fn with_fidelity(mut self, fidelity: zencodec::encode::Fidelity) -> Self {
        self.fidelity = Some(fidelity);
        self
    }

    fn resolved_target_fidelity(&self) -> Option<zencodec::encode::Fidelity> {
        self.fidelity
    }

    fn with_generic_effort(mut self, effort: i32) -> Self {
        self.effort = Some(effort);
        self
    }

    fn with_alpha_quality(mut self, quality: f32) -> Self {
        self.alpha_quality = Some(quality);
        self
    }

    fn generic_effort(&self) -> Option<i32> {
        self.effort
    }

    fn alpha_quality(&self) -> Option<f32> {
        self.alpha_quality
    }

    fn job(self) -> MockEncodeJob {
        MockEncodeJob {
            limits: ResourceLimits::none(),
            stop: None,
            metadata: None,
            canvas_size: None,
            loop_count: None,
            policy: None,
            ext: MockEncodeExtensions::default(),
        }
    }
}

pub struct MockEncodeJob {
    limits: ResourceLimits,
    stop: Option<zencodec::SharedPulse>,
    metadata: Option<Metadata>,
    canvas_size: Option<(u32, u32)>,
    loop_count: Option<Option<u32>>,
    policy: Option<zencodec::encode::EncodePolicy>,
    pub ext: MockEncodeExtensions,
}

impl EncodeJob for MockEncodeJob {
    type Error = MockError;
    type Enc = MockEnc;
    type AnimationFrameEnc = MockAnimationFrameEnc;

    fn with_pulse(mut self, stop: zencodec::SharedPulse) -> Self {
        self.stop = Some(stop);
        self
    }

    fn with_limits(mut self, limits: ResourceLimits) -> Self {
        self.limits = limits;
        self
    }

    fn try_set_policy(
        &mut self,
        policy: zencodec::encode::EncodePolicy,
    ) -> Result<(), UnsupportedOperation> {
        self.policy = Some(policy);
        Ok(())
    }

    fn try_set_metadata_policy(
        &mut self,
        meta: Metadata,
        policy: zencodec::MetadataPolicy,
    ) -> Result<(), zencodec::encode::BoxedError> {
        self.metadata = Some(meta.filtered(&policy));
        Ok(())
    }

    fn with_unfiltered_metadata(mut self, meta: Metadata) -> Self {
        self.metadata = Some(meta);
        self
    }

    fn with_canvas_size(mut self, width: u32, height: u32) -> Self {
        self.canvas_size = Some((width, height));
        self
    }

    fn with_loop_count(mut self, count: Option<u32>) -> Self {
        self.loop_count = Some(count);
        self
    }

    fn extensions(&self) -> Option<&dyn std::any::Any> {
        Some(&self.ext)
    }

    fn extensions_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(&mut self.ext)
    }

    fn encoder(self) -> Result<MockEnc, MockError> {
        Ok(MockEnc {
            accumulated: Vec::new(),
            width: None,
            height: None,
            desc: None,
        })
    }

    fn animation_frame_encoder(self) -> Result<MockAnimationFrameEnc, MockError> {
        Ok(MockAnimationFrameEnc {
            frames: Vec::new(),
            loop_count: self.loop_count.flatten(),
        })
    }
}

// --- Single-image encoder (supports all three paths) ---

pub struct MockEnc {
    accumulated: Vec<u8>,
    width: Option<u32>,
    height: Option<u32>,
    desc: Option<PixelFormat>,
}

impl Encoder for MockEnc {
    type Error = MockError;

    fn reject(op: UnsupportedOperation) -> MockError {
        MockError::Unsupported(op)
    }

    fn preferred_strip_height(&self) -> u32 {
        4
    }

    fn encode(self, pixels: PixelView<'_>) -> Result<EncodeOutput, MockError> {
        let frame = (pixels, 0u32);
        let data = encode_mock_data(&[frame]);
        Ok(EncodeOutput::new(data, ImageFormat::Pnm))
    }

    fn push_rows(&mut self, rows: PixelView<'_>) -> Result<(), MockError> {
        if self.width.is_none() {
            self.width = Some(rows.width());
            self.height = Some(0);
            self.desc = Some(rows.format().clone());
        }
        let h = self.height.as_mut().unwrap();
        for y in 0..rows.height() {
            self.accumulated.extend_from_slice(rows.row(y));
            *h += 1;
        }
        Ok(())
    }

    fn finish(self) -> Result<EncodeOutput, MockError> {
        let w = self
            .width
            .ok_or(MockError::InvalidData("no rows pushed".into()))?;
        let h = self.height.unwrap();
        let desc = self.desc.unwrap();
        let buf = PixelBuf::from_bytes(self.accumulated, w, h, desc)
            .map_err(|e| MockError::InvalidData(format!("buffer: {e}")))?;
        let ps = buf.as_view();
        let frame = (ps, 0u32);
        let data = encode_mock_data(&[frame]);
        Ok(EncodeOutput::new(data, ImageFormat::Pnm))
    }

    fn encode_from(
        self,
        source: &mut dyn FnMut(u32, PixelViewMut<'_>) -> usize,
    ) -> Result<EncodeOutput, MockError> {
        // Pull rows one at a time using a fixed 4-row strip
        let strip_height = 4u32;
        let mut all_data = Vec::new();
        let mut y = 0u32;
        let mut total_h = 0u32;
        let w = 4u32; // fixed for simplicity
        let desc = PixelFormat::RGB8_SRGB;
        let bpp = desc.layout().bytes_per_pixel();
        let row_bytes = w as usize * bpp;

        loop {
            let mut strip_buf = vec![0u8; strip_height as usize * row_bytes];
            let rows_written = {
                let ps = PixelViewMut::new_with_format_cow(
                    &mut strip_buf,
                    w,
                    strip_height,
                    row_bytes,
                    zenpixels::FormatCow::from_owned(desc.clone()),
                )
                .map_err(|e| MockError::InvalidData(format!("pull buf: {e}")))?;
                source(y, ps)
            };
            if rows_written == 0 {
                break;
            }
            all_data.extend_from_slice(&strip_buf[..rows_written * row_bytes]);
            total_h += rows_written as u32;
            y += rows_written as u32;
        }
        if total_h == 0 {
            return Err(MockError::InvalidData("no rows from source".into()));
        }
        let buf = PixelBuf::from_bytes(all_data, w, total_h, desc)
            .map_err(|e| MockError::InvalidData(format!("buffer: {e}")))?;
        let ps = buf.as_view();
        let data = encode_mock_data(&[(ps, 0)]);
        Ok(EncodeOutput::new(data, ImageFormat::Pnm))
    }
}

// --- Full-frame animation encoder ---

pub struct MockAnimationFrameEnc {
    frames: Vec<(Vec<u8>, u32, u32, u32, PixelFormat)>, // data, w, h, duration, desc
    #[allow(dead_code)]
    loop_count: Option<u32>,
}

impl AnimationFrameEncoder for MockAnimationFrameEnc {
    type Error = MockError;

    fn reject(op: UnsupportedOperation) -> MockError {
        MockError::Unsupported(op)
    }

    fn push_frame(
        &mut self,
        pixels: PixelView<'_>,
        duration: zencodec::animation::FrameDuration,
        stop: Option<&dyn zencodec::Pulse>,
    ) -> Result<zencodec::animation::FrameDuration, MockError> {
        if let Some(s) = stop {
            s.check()?;
        }
        let duration_ms = u32::try_from(
            duration
                .ticks_at(1000)
                .map_err(|e| MockError::InvalidData(e.to_string()))?,
        )
        .map_err(|_| MockError::InvalidData("duration overflow".into()))?;
        let w = pixels.width();
        let h = pixels.height();
        let desc = pixels.format().clone();
        let mut data =
            Vec::with_capacity(w as usize * h as usize * desc.layout().bytes_per_pixel());
        for y in 0..h {
            data.extend_from_slice(pixels.row(y));
        }
        self.frames.push((data, w, h, duration_ms, desc));
        Ok(zencodec::animation::FrameDuration::from_millis(duration_ms))
    }

    fn finish(self, stop: Option<&dyn zencodec::Pulse>) -> Result<EncodeOutput, MockError> {
        if let Some(s) = stop {
            s.check()?;
        }
        if self.frames.is_empty() {
            return Err(MockError::InvalidData("no frames".into()));
        }

        // Build slices for encode_mock_data
        let bufs: Vec<PixelBuf> = self
            .frames
            .iter()
            .map(|(data, w, h, _, desc)| {
                PixelBuf::from_bytes(data.clone(), *w, *h, desc.clone()).unwrap()
            })
            .collect();
        let frame_refs: Vec<(PixelView<'_>, u32)> = bufs
            .iter()
            .zip(self.frames.iter())
            .map(|(buf, (_, _, _, dur, _))| (buf.as_view(), *dur))
            .collect();

        let data = encode_mock_data(&frame_refs);
        Ok(EncodeOutput::new(data, ImageFormat::Pnm))
    }
}
