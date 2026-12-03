// Interactive zenpixels-style Type & Architecture Atlas for zencodec 0.2.
// Covers all 8 workspace crates (0 new crates) plus zenpixels 0.5.1 carriers.

const esc = s => String(s)
  .replaceAll('&', '&amp;')
  .replaceAll('<', '&lt;')
  .replaceAll('>', '&gt;')
  .replaceAll('"', '&quot;');

export const ATLAS_LAYERS = {
  1: { name: 'Core Traits & Dispatch', short: '1 · Traits & Dispatch', color: '#f6c85f' },
  2: { name: 'Pixel & Planar Carriers (zenpixels)', short: '2 · zenpixels Carriers', color: '#35d893' },
  3: { name: 'Always-On Color, Policy & Rewrite', short: '3 · Color, Policy & Rewrite', color: '#5b8dff' },
  4: { name: 'I/O, Coroutine, Media & Render', short: '4 · Drivers, Media & Render', color: '#c27bff' },
  5: { name: 'Optional zenmeta & Conformance', short: '5 · zenmeta & Testkits', color: '#ff5a9c' },
};

export const ATLAS_SCENARIOS = [
  {
    id: 'encode-flow',
    label: '1 · One-shot & Row-Streaming Encode',
    summary: 'Start from a concrete EncoderConfig, build a per-operation EncodeJob with Fidelity and MetadataPolicy, and run either one-shot Encoder::encode or streaming RowEncoder (with BufferedRowEncoder / RowEncodeStart bridging one-shot codecs).',
    nodes: ['EncoderConfig', 'EncodeJob', 'RowEncoder', 'PixelBuf', 'ColorEmitPolicy'],
    steps: [
      { n: 'Step 1', target: 'EncoderConfig', title: 'EncoderConfig', desc: 'Immutable format settings & Fidelity dial; advertises supported_pixel_formats().' },
      { n: 'Step 2', target: 'EncodeJob', title: 'EncodeJob', desc: 'Per-operation limits, Pulse, MetadataPolicy, and resolved ColorEmitPolicy.' },
      { n: 'Step 3', target: 'RowEncoder', title: 'Encoder / RowEncoder', desc: 'One-shot PixelView encode, or streaming row_encoder(&EncodeDeclaration) with BufferedRowEncoder fallback.' },
      { n: 'Step 4', target: 'RowEncodeStart', title: 'RowEncodeStart', desc: 'Unified row-start adapter so EncoderSink and transcode_async work with any codec.' },
    ],
  },
  {
    id: 'decode-flow',
    label: '2 · Incremental & Controlled Decode',
    summary: 'Drive a sans-I/O codec over resident slices, positional ReadAt files, or async range sources — or author a codec as straight-line async code with zencodec-coroutine without pulling any runtime.',
    nodes: ['DecoderConfig', 'DecodeJob', 'DecodeOutput', 'ZencodecIo', 'ZencodecCoroutine'],
    steps: [
      { n: 'Step 1', target: 'DecoderConfig', title: 'DecoderConfig', desc: 'Format template with probe(bytes) and one-shot decode(bytes).' },
      { n: 'Step 2', target: 'DecodeJob', title: 'DecodeJob<\'a>', desc: 'Attaches ResourceLimits, SharedPulse, crop hint (PixelRect), and DecodePolicy.' },
      { n: 'Step 3', target: 'IncrementalDecode', title: 'Incremental / Controlled', desc: 'Sans-I/O step() state machine with pre-effect suspension via ControlledIncrementalDecode.' },
      { n: 'Step 4', target: 'ZencodecIo', title: 'zencodec-io / coroutine', desc: 'drive_from_read_at, FileReadAt, tokio_io::decode_async, or CoroutineDecoder.' },
    ],
  },
  {
    id: 'codecset-flow',
    label: '3 · Multi-Codec CodecSet & Dyn* Erasure',
    summary: 'Register concrete codec configs once in a Send + Sync CodecSet. Magic-byte detection and format-keyed dispatch automatically erase configs, jobs, and row encoders to Dyn* trait objects.',
    nodes: ['CodecSet', 'DecoderConfig', 'EncoderConfig', 'DecodeJob', 'EncodeJob', 'OperationPolicy'],
    steps: [
      { n: 'Step 1', target: 'CodecSet', title: 'CodecSet', desc: 'Shared app-wide registry (LazyLock/Arc) with default limits, pulse, and format priority.' },
      { n: 'Step 2', target: 'DynDispatch', title: 'Dyn* Trait Objects', desc: 'DynDecoderConfig, DynEncoderConfig, DynDecodeJob, DynEncodeJob, DynRowEncoder.' },
      { n: 'Step 3', target: 'OperationPolicy', title: 'DecodeOptions / EncodeOptions', desc: 'Checked requirements + BoundPolicy / PolicySet admitted before codec execution.' },
      { n: 'Step 4', target: 'DecodeOutput', title: 'DecodeOutput', desc: 'Compact (<= 200 B) output owning PixelBuf plus boxed DecodeDetails.' },
    ],
  },
  {
    id: 'video-render-flow',
    label: '4 · Native Video Frame -> PlanarView -> Render',
    summary: 'VideoDecoder produces zero-copy native Frames backed by Picture/MappedPlanes. Frame::with_planar borrows a stack-allocated zenpixels::PlanarView directly into zencodec-render with zero translation glue.',
    nodes: ['ZencodecMedia', 'VideoFrame', 'PlanarView', 'PixelBuf', 'ZencodecRender'],
    steps: [
      { n: 'Step 1', target: 'ZencodecMedia', title: 'VideoDecoder / Muxer', desc: 'Packet send/receive sessions, StagedEncode, and exact-presentation mux output.' },
      { n: 'Step 2', target: 'VideoFrame', title: 'Frame & MappedPlanes', desc: 'Immutable FrameInterpretation + FrameTiming + checked native plane mapping.' },
      { n: 'Step 3', target: 'PlanarView', title: 'zenpixels::PlanarView', desc: 'Zero-alloc stack [PlaneView; 4] & Copy PlanarLayout shared across zencodec & zenpixels.' },
      { n: 'Step 4', target: 'ZencodecRender', title: 'zencodec-render', desc: 'VideoRenderPlan / VideoCapturePlan and canvas Renderer with orientation & CMS.' },
    ],
  },
  {
    id: 'metadata-boundary',
    label: '5 · Always-On Color/Rotation vs Optional zenmeta',
    summary: 'zencodec keeps color + rotation + lossless segment planning always on with zero libm or XML overhead. Optional zenmeta sits strictly ABOVE zencodec for heavy EXIF trees, XMP, audit, and rewriting.',
    nodes: ['ColorEmitPolicy', 'ClassicTiff', 'MetadataRewrite', 'ZenmetaExif', 'ZenmetaRewrite'],
    steps: [
      { n: 'Step 1', target: 'ClassicTiff', title: 'ClassicTiff (zencodec)', desc: 'Bounded, zero-alloc EXIF orientation & tag reader/patcher — always on.' },
      { n: 'Step 2', target: 'ColorEmitPolicy', title: 'ColorEmitPolicy', desc: 'Decides CICP vs ICC emission using zenpixels::cicp helpers (no libm).' },
      { n: 'Step 3', target: 'MetadataRewrite', title: 'metadata_rewrite', desc: 'Zero-dep RewriteRequest & Plan contract so codecs never pull zenmeta into public APIs.' },
      { n: 'Step 4', target: 'ZenmetaExif', title: 'Optional zenmeta', desc: 'Opt-in crate for full EXIF IFD serializer, Metadata filtering, XMP, and privacy audit.' },
    ],
  },
  {
    id: 'hdr-gainmap-flow',
    label: '6 · Dual-Layer HDR Gain Map Pipeline',
    summary: 'Core zencodec carries GainMapInfo and DecodedGainMap directly on zenpixels::GainMapMetadata. Opt into zenmeta (feature = "gainmap") only when parsing or serializing ISO 21496-1 binary, XMP, or Apple payloads.',
    nodes: ['DecodeOutput', 'GainMapMetadata', 'PixelBuf', 'ZenmetaGainmap', 'ZencodecTestkit'],
    steps: [
      { n: 'Step 1', target: 'GainMapMetadata', title: 'zenpixels::GainMapMetadata', desc: 'Single canonical HDR gain-map parameter struct shared across zenpixels and zencodec.' },
      { n: 'Step 2', target: 'DecodedGainMap', title: 'DecodedGainMap / GainMapInfo', desc: 'Lightweight zencodec carrier pairing gain-map pixels with GainMapMetadata.' },
      { n: 'Step 3', target: 'ZenmetaGainmap', title: 'zenmeta::gainmap', desc: 'Zero-libm ISO 21496-1 wire codec (IsoGainMapRecord), XMP, and Apple gain-map bridges.' },
      { n: 'Step 4', target: 'ZencodecTestkit', title: 'zencodec-testkit', desc: 'Conformance checks verifying metadata privacy, orientation, and cross-path pixel parity.' },
    ],
  },
];

export const ATLAS_TYPES = [
  // ---------- LAYER 1: CORE TRAITS & DISPATCH ----------
  {
    id: 'DecoderConfig',
    name: 'DecoderConfig',
    kind: 'trait',
    crate: 'zencodec',
    layer: 1,
    node: { x: 24, y: 40, w: 126, h: 48, sub: 'probe / decode / job' },
    badges: ['no_std + alloc', 'Core trait', 'Clone + Send + Sync'],
    summary: 'Immutable decoder configuration template for a single image format. Call probe(bytes) or decode(bytes) for one-shot use, or job() to attach per-operation limits, Pulse cancellation, and crop hints.',
    anatomy: [
      ['formats() -> &\'static [ImageFormat]', 'Declares every format this decoder accepts for CodecSet auto-registration'],
      ['probe(&self, data) -> ImageInfo', 'Reads dimensions, color, orientation, and animation facts without full raster decode'],
      ['decode(self, data) -> DecodeOutput', 'One-shot convenience creating a default DecodeJob and running full decode'],
      ['job<\'a>(self) -> Self::Job<\'a>', 'Starts a per-operation DecodeJob for limits, Pulse, crop hint, and incremental decode'],
    ],
    contracts: [
      'Config holds reusable codec settings; per-request limits and cancellation belong on DecodeJob.',
      'Simple still-only codecs can implement zencodec::advanced::StillDecoder + StillDecoderConfig instead of the full 3-layer stack.',
    ],
    gotchas: [
      'DecoderConfig::decode consumes self; clone reusable configs or register once in CodecSet.',
      'probe() on a config uses default limits; use DecodeJob::probe when untrusted limits must apply.',
    ],
    source: 'src/traits/decoding.rs',
    keywords: 'decode config probe stilldecoder formats trait entry',
    code: `use zencodec::decode::DecoderConfig;

let info = decoder_config.probe(bytes)?;
let output = decoder_config.clone().decode(bytes)?;
assert_eq!((output.width(), output.height()), (info.width, info.height));`,
  },
  {
    id: 'EncoderConfig',
    name: 'EncoderConfig',
    kind: 'trait',
    crate: 'zencodec',
    layer: 1,
    node: { x: 164, y: 40, w: 126, h: 48, sub: 'Fidelity / encode / job' },
    badges: ['no_std + alloc', 'Core trait', 'Fidelity dial'],
    summary: 'Immutable encoder configuration template. Exposes the codec-agnostic Fidelity dial (Lossless, ssim2, butteraugli, zensim_a, codec_quality), advertises supported_pixel_formats(), and creates EncodeJob instances.',
    anatomy: [
      ['format() -> ImageFormat', 'The single output format produced by this encoder config'],
      ['supported_pixel_formats()', 'Explicit static slice of zenpixels::PixelFormat inputs accepted directly'],
      ['with_fidelity(Fidelity)', 'Codec-agnostic quality target; inspect actual choice via resolved_target_fidelity()'],
      ['job(self) -> Self::Job', 'Creates a per-operation EncodeJob for metadata policy, limits, and Pulse'],
    ],
    contracts: [
      'Legacy with_generic_quality / with_lossless were removed in 0.2 in favor of Fidelity.',
      'EncoderConfig::encode accepts any zenpixels::PixelView<\'_> including strided rows.',
    ],
    gotchas: [
      'Never rely on silent color conversion inside an encoder; unsupported PixelFormats return an explicit error.',
    ],
    source: 'src/traits/encoding.rs',
    keywords: 'encode config fidelity quality lossless formats stillencoder',
    code: `use zencodec::encode::{EncoderConfig, Fidelity};

let cfg = encoder_config
    .with_fidelity(Fidelity::codec_quality(85.0));
let encoded = cfg.encode(pixels.as_view())?;`,
  },
  {
    id: 'DecodeJob',
    name: 'DecodeJob<\'a>',
    kind: 'trait',
    crate: 'zencodec',
    layer: 1,
    node: { x: 304, y: 40, w: 120, h: 48, sub: 'limits · Pulse · crop' },
    badges: ['no_std + alloc', 'Per-operation', 'Checked policy'],
    summary: 'Per-operation decode builder returned by DecoderConfig::job(). Attaches ResourceLimits, SharedPulse cancellation, PixelRect crop hints, and checked DecodePolicy before spawning Decode, StreamingDecode, or IncrementalDecode.',
    anatomy: [
      ['with_limits(ResourceLimits)', 'Caps dimensions, pixel counts, input bytes, and memory budgets'],
      ['with_pulse(SharedPulse)', 'Cooperative <= 20 ms cancellation and progress phases via how-far'],
      ['with_crop_hint(PixelRect)', 'Optional zenpixels::PixelRect region hint (replaces legacy zencodec::Rect)'],
      ['try_with_policy(DecodePolicy)', 'Checked policy application; rejects unsupported policy fields atomically'],
    ],
    contracts: [
      'A DecodeJob can spawn one-shot Decode, scanline StreamingDecode, AnimationFrameDecoder, or sans-I/O IncrementalDecode.',
    ],
    gotchas: [
      'with_crop_hint is a decode optimization hint; always check DecodeOutput geometry for the actual returned region.',
    ],
    source: 'src/traits/decoding.rs',
    keywords: 'job limits pulse crop pixelrect policy streaming animation incremental',
    code: `use std::borrow::Cow;
use zencodec::decode::{Decode, DecodeJob, DecoderConfig};
use zencodec::ResourceLimits;

let out = config.job()
    .with_limits(ResourceLimits::for_untrusted_input())
    .decoder(Cow::Borrowed(bytes), &[])?
    .decode()?;`,
  },
  {
    id: 'EncodeJob',
    name: 'EncodeJob',
    kind: 'trait',
    crate: 'zencodec',
    layer: 1,
    node: { x: 438, y: 40, w: 120, h: 48, sub: 'metadata · Encoder' },
    badges: ['no_std + alloc', 'Per-operation', 'Checked metadata'],
    summary: 'Per-operation encode builder returned by EncoderConfig::job(). Configures MetadataPolicy, color emission, orientation mode, resolution, limits, and starts either one-shot Encoder, streaming RowEncoder, or AnimationFrameEncoder.',
    anatomy: [
      ['try_with_metadata_policy(...)', 'Checked retention/stripping contract; unsupported requirements refuse'],
      ['with_unfiltered_metadata(&Metadata)', 'Supplies raw metadata; framework applies ColorEmitPolicy and policy rules'],
      ['encoder(self) -> Self::Enc', 'Starts a one-shot Encoder (encode / encode_in_place)'],
      ['row_encoder(self, &EncodeDeclaration)', 'Starts a streaming RowEncoder with committed EncodePlan; fallback via buffered_row_encoder'],
    ],
    contracts: [
      'plan_encode(&EncodeDeclaration) resolves EncodePlan upfront before any pixel rows are pushed.',
      'Supports AnimationFrameEncoder with unified FrameDuration timing.',
    ],
    gotchas: [
      'Use try_set_metadata_policy / try_with_metadata_policy instead of infallible setters so unsupported carriers fail loudly.',
    ],
    source: 'src/traits/encoding.rs',
    keywords: 'encode job metadata policy row_encoder buffered_row_encoder plan_encode animation',
    code: `use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
use zencodec::MetadataPolicy;

let encoded = config.job()
    .try_with_metadata_policy(MetadataPolicy::ColorAndRotation)?
    .encoder()?
    .encode(pixels.as_view())?;`,
  },
  {
    id: 'RowEncoder',
    name: 'RowEncoder',
    kind: 'trait',
    crate: 'zencodec',
    layer: 1,
    node: { x: 572, y: 40, w: 126, h: 48, sub: 'plan · push_rows' },
    badges: ['no_std + alloc', 'Streaming / replay', 'Committed plan'],
    summary: 'Streaming and multi-pass row encoder split cleanly from one-shot Encoder in 0.2. Started via EncodeJob::row_encoder(&EncodeDeclaration) with a committed EncodePlan, push_rows(), pull_rows(), pending_output(), and finish().',
    anatomy: [
      ['plan(&self) -> &EncodePlan', 'Committed output geometry, pixel format, and OutputTiming (streaming vs AT_FINISH)'],
      ['push_rows(&mut self, PixelView)', 'Streams consecutive horizontal strips without allocating a full-frame copy'],
      ['pending_output() / consume_output()', 'Sans-I/O byte drain for zencodec-io::write_pending and async writers'],
      ['finish(self) -> EncodeOutput', 'Finalizes bitstream and returns owned bytes or OutputFinish patches'],
    ],
    contracts: [
      'One-shot-only codecs adapt honestly through BufferedRowEncoder (OutputTiming::AT_FINISH) rather than faking streaming.',
      'RowEncodeStart unifies native RowEncoder and BufferedRowEncoder for EncoderSink and transcode_async.',
    ],
    gotchas: [
      'Check plan().output_timing() before coupling a slow network writer to an encoder that retains full uncompressed state.',
    ],
    source: 'src/traits/encoder.rs',
    keywords: 'row encoder streaming push_rows pull_rows encodeplan outputtiming buffered',
    code: `use zencodec::encode::{EncodeDeclaration, EncodeJob, RowEncoder};

let decl = EncodeDeclaration::new(width, height, format);
let mut row_enc = job.row_encoder(&decl)?;
row_enc.push_rows(strip_view)?;
let output = row_enc.finish()?;`,
  },
  {
    id: 'CodecSet',
    name: 'CodecSet',
    kind: 'struct',
    crate: 'zencodec',
    layer: 1,
    node: { x: 712, y: 40, w: 144, h: 48, sub: 'registry · Dyn* erasure' },
    badges: ['Send + Sync', 'LazyLock / Arc', 'Auto format detect'],
    summary: 'App-wide multi-codec registry. Register concrete decoder/encoder/collection configs once, then share &CodecSet across threads for magic-byte detection, decode, format-keyed encode, transcode, and Dyn* job creation.',
    anatomy: [
      ['with_decoder / with_encoder / with_send_encoder', 'Registers format configs once and erases them to DynDecoderConfig / DynEncoderConfig'],
      ['with_limits / with_pulse', 'Default ResourceLimits and SharedPulse stamped onto every spawned job'],
      ['decode / encode / transcode', 'Format-detecting one-shots enforcing max_input_bytes consistently'],
      ['row_start / row_start_or_buffered', 'Returns a Send-friendly CodecSetRowStart for EncoderSink and tokio_io::transcode_async'],
    ],
    contracts: [
      'Magic-byte detection follows curated priority order (e.g. AVIF before HEIC, DNG before TIFF).',
      'All public methods take &self; construct once in a static LazyLock or Arc.',
    ],
    gotchas: [
      'Use with_send_encoder() when registered encoders must cross threads into tokio::spawn.',
    ],
    source: 'src/set.rs',
    keywords: 'codecset registry detect multi codec dyn erasure send sync transcode',
    code: `use zencodec::{CodecSet, ImageFormat, ResourceLimits};

let codecs = CodecSet::new()
    .with_limits(ResourceLimits::for_untrusted_input())
    .with_decoder(my_decoder)
    .with_encoder(my_encoder);

let decoded = codecs.decode(bytes)?;
let out = codecs.encode(ImageFormat::Jpeg, decoded.pixels())?;`,
  },

  // ---------- LAYER 2: PIXEL & PLANAR CARRIERS (zenpixels) ----------
  {
    id: 'PixelFormat',
    name: 'PixelFormat',
    kind: 'struct',
    crate: 'zenpixels',
    layer: 2,
    node: { x: 24, y: 158, w: 175, h: 48, sub: 'SampleLayout + ColorSpace' },
    badges: ['zenpixels 0.5.1', 'Used, never re-exported', 'const presets'],
    summary: 'Canonical pixel descriptor from zenpixels pairing physical memory layout (SampleLayout) with algebraic ColorSpace (Rgb, Gray, Oklab, Cmyk, Icc, Untagged). Used in all zencodec trait signatures; callers import it from zenpixels.',
    anatomy: [
      ['layout() -> SampleLayout', 'SampleType, ChannelOrder, and BitPacking (U8/U16/F16/F32, U10_LSB, RGB565)'],
      ['color() -> &ColorSpace', 'Primaries, Transfer, SignalRange, AlphaMode, DiffuseWhite, or Arc<[u8]> ICC'],
      ['formats::*', '&\'static PixelFormat constants so PixelView borrows with 0 heap allocation'],
    ],
    contracts: [
      'zencodec uses zenpixels packed pixel types directly without re-exporting them.',
      'EncoderConfig::supported_pixel_formats() advertises exact PixelFormat support as a static slice.',
    ],
    gotchas: [
      'ColorSpace describes what pixel samples mean right now; SourceColor records what the encoded file originally signaled.',
    ],
    source: 'src/lib.rs',
    keywords: 'pixelformat samplelayout colorspace srgb p3 bt2020 icc zenpixels',
    code: `use zenpixels::{PixelFormat, formats};

let fmt = PixelFormat::RGBA8_SRGB;
assert_eq!(&fmt, &formats::RGBA8_SRGB);`,
  },
  {
    id: 'PixelBuf',
    name: 'PixelBuf / PixelView',
    kind: 'struct',
    crate: 'zenpixels',
    layer: 2,
    node: { x: 222, y: 158, w: 190, h: 48, sub: 'owned buffer & strided view' },
    badges: ['zenpixels 0.5.1', 'Zero-copy views', 'Strided 2D'],
    summary: 'Owned 2D packed image buffer (PixelBuf) and borrowed strided window (PixelView<\'a> / PixelViewMut<\'a>) from zenpixels. DecodeOutput owns a PixelBuf; Encoder::encode and RowEncoder::push_rows borrow a PixelView.',
    anatomy: [
      ['PixelBuf::as_view() -> PixelView', 'Zero-copy borrow carrying width, height, stride, format, HDR, and claims'],
      ['PixelBuf::from_bytes(...)', 'Adopts caller-owned or pooled ByteStorage with full geometry validation'],
      ['PixelView::crop(PixelRect)', 'Zero-copy rectangular ROI view without moving a byte'],
    ],
    contracts: [
      'Strided rows are first-class across every zencodec decode and encode trait.',
      'DecodeOutput::into_buffer() transfers ownership of PixelBuf with zero pixel copies.',
    ],
    gotchas: [
      'Never assume stride == width * bpp; iterate rows via row(y) or rows().',
    ],
    source: 'src/output.rs',
    keywords: 'pixelbuf pixelview pixelviewmut strided zero-copy owned buffer crop',
    code: `let buf = decoded.into_buffer();
let view = buf.as_view();
let encoded = encoder.encode(view)?;`,
  },
  {
    id: 'PlanarView',
    name: 'PlanarView / PlanarLayout',
    kind: 'struct',
    crate: 'zenpixels',
    layer: 2,
    node: { x: 435, y: 158, w: 205, h: 48, sub: 're-exported in zencodec::plane' },
    badges: ['zenpixels 0.5.1', 'Copy PlanarLayout', 'Stack [PlaneView; 4]'],
    summary: 'Canonical multi-plane carrier (YCbCr, GBR, alpha, mixed bit-depth) deduplicated onto zenpixels 0.5.1 and re-exported in zencodec::plane. PlanarLayout is Copy (0 heap alloc) and Frame::with_planar builds PlanarView on the stack.',
    anatomy: [
      ['PlanarLayout (Copy)', 'Up to 4 stack-allocated PlaneFormat entries (PlaneRole, SampleType, BitPacking, subsampling)'],
      ['PlanarView<\'a>', 'Borrowed multi-plane view over &[PlaneView<\'a>] (zero-alloc in Frame::with_planar)'],
      ['PlaneBuf', 'Owned aligned single plane wrapping any ByteStorage (used by zencodec-media::OwnedPlanes)'],
    ],
    contracts: [
      'zencodec::plane is a 32-line re-export of zenpixels planar types — zero translation glue in zencodec-render.',
      'Supports 8/10/12-bit LSB/MSB packing and mixed-depth alpha planes natively.',
    ],
    gotchas: [
      'Check chroma siting explicitly before upsampling subsampled 4:2:0 / 4:2:2 planes.',
    ],
    source: 'src/plane.rs',
    keywords: 'planar planarview planarlayout planebuf planeview ycbcr 420 10bit chroma',
    code: `use zencodec::plane::{PlanarLayout, PlaneFormat, PlaneRole};

frame.with_planar(|planar| {
    let luma = planar.plane(0);
    Ok::<_, MyError>(luma.width())
})?;`,
  },
  {
    id: 'GainMapMetadata',
    name: 'GainMapMetadata',
    kind: 'struct',
    crate: 'zenpixels',
    layer: 2,
    node: { x: 663, y: 158, w: 193, h: 48, sub: 'canonical HDR gain-map params' },
    badges: ['zenpixels 0.5.1', 'Zero libm', 'Re-exported in gainmap'],
    summary: 'Single canonical HDR gain-map parameter representation shared by zenpixels and zencodec::gainmap. Carries per-channel min/max/gamma/offset, base & alternate headroom, and direction flags without duplicating math in zencodec.',
    anatomy: [
      ['GainMapMetadata::sdr_to_hdr_stops(stops)', 'Checked constructor for standard SDR-base HDR gain maps'],
      ['GainMapChannel', 'Per-channel log2 min/max gain, gamma, base_offset, alternate_offset'],
      ['use_base_colour_space / backward', 'Controls application space and SDR-vs-HDR base rendition direction'],
    ],
    contracts: [
      'Replaces the deleted zencodec::gainmap::GainMapParams and src/gainmap/math.rs.',
      'Binary ISO 21496-1 wire parsing/serialization lives in optional zenmeta::gainmap.',
    ],
    gotchas: [
      'Keep wire-exact IsoGainMapRecord in zenmeta if you must preserve unreduced rational fractions on round-trip.',
    ],
    source: 'src/gainmap.rs',
    keywords: 'gainmap hdr iso21496 ultrahdr headroom metadata zenpixels',
    code: `use zencodec::gainmap::{GainMapInfo, GainMapMetadata};

let meta = GainMapMetadata::sdr_to_hdr_stops(2.5)?;
let info = GainMapInfo::new(meta, 1920, 1080, 1);`,
  },

  // ---------- LAYER 3: ALWAYS-ON COLOR, POLICY & REWRITE ----------
  {
    id: 'ColorEmitPolicy',
    name: 'ColorEmitPolicy / Color',
    kind: 'struct',
    crate: 'zencodec',
    layer: 3,
    node: { x: 24, y: 276, w: 156, h: 48, sub: 'always-on CICP & ICC' },
    badges: ['Always on', 'no_std', 'Uses zenpixels::cicp'],
    summary: 'Always-on color emission and CICP/ICC precedence logic in zencodec::color. Decides when to emit CICP, synthesized ICC, or verbatim profiles, delegating CICP naming and synthesis eligibility to zenpixels 0.5.1.',
    anatomy: [
      ['ColorAuthority', 'Tracks whether CICP or ICC is authoritative for the format'],
      ['Cicp::can_synthesize_rgb_icc()', 'Delegates profile synthesis checks directly to zenpixels::Cicp'],
      ['SourceColor', 'Preserves original file color provenance independently of active PixelFormat'],
    ],
    contracts: [
      'Color and rotation are essential enough to stay always-on in zencodec with zero optional feature gates.',
      'zencodec::helpers::cicp re-exports canonical names directly from zenpixels::cicp.',
    ],
    gotchas: [
      'Opaque ICC profile bytes are redacted in Debug output and never leak into decision reports.',
    ],
    source: 'src/color.rs',
    keywords: 'color cicp icc emission srgb p3 pq hlg authority provenance',
    code: `use zencodec::color::{ColorAuthority, ColorEmitPolicy};
use zencodec::Cicp;

assert!(Cicp::SRGB.can_synthesize_rgb_icc());`,
  },
  {
    id: 'ClassicTiff',
    name: 'ClassicTiff / Exif',
    kind: 'struct',
    crate: 'zencodec',
    layer: 3,
    node: { x: 192, y: 276, w: 148, h: 48, sub: 'always-on orientation' },
    badges: ['Always on', 'Zero alloc read', 'Bounded TIFF'],
    summary: 'Lightweight, always-on EXIF orientation reader and in-place orientation patcher in zencodec::exif. Reads and patches classic-TIFF IFD0 orientation without pulling a full EXIF tree parser, serializer, or kamadak-exif.',
    anatomy: [
      ['extract_orientation(&[u8])', 'Fast, bounded classic-TIFF IFD0 scan returning Option<Orientation>'],
      ['patch_orientation(&mut [u8], Orientation)', 'Updates orientation tag in place without rewriting the entire EXIF block'],
      ['ExifPolicy', 'Core policy enum (StripAll, PreserveSafe, PreserveAll, Custom) shared with zenmeta'],
    ],
    contracts: [
      'Full EXIF IFD tree parsing, GPS/privacy filtering, and serialization live in optional zenmeta::exif.',
      'Zero external crate dependencies (no kamadak-exif, no libm).',
    ],
    gotchas: [
      'Use zenmeta::metadata::filter when you need tag-level EXIF stripping or copyright/artist injection.',
    ],
    source: 'src/exif.rs',
    keywords: 'exif orientation rotation tiff ifd0 classic always-on lightweight',
    code: `use zencodec::exif::extract_orientation;

let orient = extract_orientation(exif_bytes);`,
  },
  {
    id: 'MetadataRewrite',
    name: 'metadata_rewrite',
    kind: 'mod',
    crate: 'zencodec',
    layer: 3,
    node: { x: 352, y: 276, w: 152, h: 48, sub: 'zero-dep rewrite plan' },
    badges: ['Always on', '261 LoC', 'Zero deps'],
    summary: 'Compact 261-LoC zero-dependency contract (RewriteRequest, Plan, Report, Action) kept in zencodec so lossless container metadata rewriters work without pulling zenmeta into codec public APIs.',
    anatomy: [
      ['RewriteRequest<\'a>', 'Binds source container bytes, MetadataPolicy, and resource limits'],
      ['Plan<\'a>', 'Borrows unchanged scan/payload chunks, computes exact output_len(), and exposes Report'],
      ['Report / Action', 'Records every retained, rewritten, or dropped carrier (including opaque ICC)'],
    ],
    contracts: [
      'Codecs implement lossless container metadata rewriting against zencodec::metadata_rewrite directly.',
      'Heavy format walkers and EXIF/XMP payload transforms remain optional in zenmeta::rewrite.',
    ],
    gotchas: [
      'MetadataPolicy::ColorAndRotation retains color profiles; inspect Plan::report() if an account forbids uninspected opaque ICC.',
    ],
    source: 'src/metadata_rewrite.rs',
    keywords: 'metadata rewrite plan lossless jpeg chunks report action policy',
    code: `use zencodec::metadata_rewrite::RewriteRequest;
use zencodec::MetadataPolicy;

let req = RewriteRequest::new(jpeg_bytes)
    .with_policy(MetadataPolicy::ColorAndRotation);`,
  },
  {
    id: 'OperationPolicy',
    name: 'OperationPolicy / Options',
    kind: 'trait',
    crate: 'zencodec',
    layer: 3,
    node: { x: 516, y: 276, w: 168, h: 48, sub: 'PolicySet · BoundPolicy' },
    badges: ['Checked admission', 'Zero fallback', 'Single resolver'],
    summary: 'Unified admission and decision contract across image decode, encode, transcode, collections, and video frame transitions. PolicySet states mandatory requirements; BoundPolicy pairs them with a situational callback.',
    anatomy: [
      ['DecodeOptions / EncodeOptions', 'Stored operation requests with require_pixel_format, require_fidelity, require_policy'],
      ['PolicySet / BoundPolicy', 'Filters offers before callback selection; unmet requirements fail with typed DecisionRecord'],
      ['resolve_frame_route / FrameConversionOffer', 'Admits video encoder continuity, conversion effects, and destination staging'],
    ],
    contracts: [
      'A direct callback Choose can never bypass mandatory PolicySet requirements.',
      'Unknown evidence cannot satisfy a strict requirement; refusals preserve original causes via whereat::At.',
    ],
    gotchas: [
      'OperationReport keeps a bounded ring of recent decisions for diagnostics without leaking opaque profile bytes.',
    ],
    source: 'src/operation/binding.rs',
    keywords: 'policy policyset boundpolicy resolver options admission frame route',
    code: `use zencodec::operation::{DecodeOptions, PolicySet};

let outcome = DecodeOptions::new()
    .require_policy(PolicySet::new().prefer_lossless())
    .decode(&codecs, bytes, None)?;`,
  },
  {
    id: 'DecodeOutput',
    name: 'DecodeOutput / Metadata',
    kind: 'struct',
    crate: 'zencodec',
    layer: 3,
    node: { x: 696, y: 276, w: 160, h: 48, sub: '<= 200 B · boxed details' },
    badges: ['<= 200 B stack', 'Owns PixelBuf', 'Metadata carrier'],
    summary: 'Returned by Decode::decode and CodecSet::decode. Owns a zenpixels::PixelBuf and boxes DecodeDetails so the stack footprint stays compact (<= 200 bytes on 64-bit targets). Pairs with Metadata (EXIF/XMP/ICC/orientation/resolution).',
    anatomy: [
      ['pixels() / into_buffer()', 'Borrows PixelView or moves out the owned zenpixels::PixelBuf with 0 copies'],
      ['info() -> &ImageInfo', 'Dimensions, format, orientation, color provenance, and animation metadata'],
      ['Metadata (src/metadata.rs)', 'Lightweight carrier for ICC, EXIF, XMP, CICP, orientation, resolution, and gain map'],
    ],
    contracts: [
      'DecodeDetails is heap-boxed to keep Result<DecodeOutput, At<E>> small on every call frame.',
      'Metadata filtering helpers live in optional zenmeta::metadata::filter.',
    ],
    gotchas: [
      'Use metadata.clone() or Metadata::default() for lightweight attachment; opt into zenmeta for tag-level EXIF mutation.',
    ],
    source: 'src/output.rs',
    keywords: 'decodeoutput metadata imageinfo decodedetails stack size buffer',
    code: `let out = codecs.decode(bytes)?;
let (pixels, info) = (out.pixels(), out.info());
assert_eq!(pixels.width(), info.width);`,
  },

  // ---------- LAYER 4: I/O, COROUTINE, MEDIA & RENDER ----------
  {
    id: 'ZencodecIo',
    name: 'zencodec-io',
    kind: 'crate',
    crate: 'zencodec-io',
    layer: 4,
    node: { x: 24, y: 394, w: 152, h: 48, sub: 'drivers · sinks · tokio' },
    badges: ['no_std default', 'std + tokio features', 'Workspace crate'],
    summary: 'Drivers, sinks, and async bridges running sans-I/O zencodec decoders and encoders over slices, ReadAt files, SeekBack writers, and Tokio tasks.',
    anatomy: [
      ['drive_from_slice / drive_from_read_at', 'Pumps IncrementalDecode over &[u8], FileReadAt, or BufferedReadAt into any DecodeRowSink'],
      ['CollectSink / EncoderSink<S: RowEncodeStart>', 'Collects strips into PixelBuf or streams rows straight into a RowEncoder / BufferedRowEncoder'],
      ['row_encode::encode*', 'Policy-checked row encoding over Forward or SeekBack<W> destinations with disk staging'],
      ['tokio_io::{decode_async, transcode_async}', 'Concurrent range fetching + off-runtime Compute pool with Send futures'],
    ],
    contracts: [
      'Core zencodec remains sans-I/O; all filesystem, std::io, and Tokio adapters live here.',
      'EncoderSink and transcode_async accept any RowEncodeStart, including one-shot codecs via BufferedRowEncoder.',
    ],
    gotchas: [
      'Use SeekBack::new(writer) when a format needs finish patches; Forward(writer) refuses patch-requiring layouts upfront.',
    ],
    source: 'zencodec-io/src/lib.rs',
    keywords: 'io driver sink collectsink encodersink tokio async filereadat seekback',
    code: `use zencodec_io::{CollectSink, drive_from_slice};

let mut sink = CollectSink::new();
drive_from_slice(&mut inc_decoder, bytes, &mut sink)?;
let buf = sink.into_buffer().unwrap();`,
  },
  {
    id: 'ZencodecCoroutine',
    name: 'zencodec-coroutine',
    kind: 'crate',
    crate: 'zencodec-coroutine',
    layer: 4,
    node: { x: 188, y: 394, w: 162, h: 48, sub: 'async fn -> Incremental' },
    badges: ['no_std + alloc', 'Zero runtime', 'Workspace crate'],
    summary: 'Authoring aid that turns straight-line async Rust functions into sans-I/O IncrementalDecode state machines using CoroutineContext and CoroutineDecoder — zero async runtime required.',
    anatomy: [
      ['CoroutineContext', 'Yields ReadAt range requests (read_exact_at, read_many_at) and row writes (write_rows)'],
      ['CoroutineDecoder', 'Implements zencodec::decode::IncrementalDecode by polling the generator future'],
      ['set_output_pixel_format()', 'Publishes resolved PixelFormat before emitting scanlines'],
    ],
    contracts: [
      'Works identically under sync slice drivers, FileReadAt, and Tokio HTTP range drivers.',
    ],
    gotchas: [
      'Never await external futures inside a CoroutineDecoder — only await methods on CoroutineContext.',
    ],
    source: 'zencodec-coroutine/src/lib.rs',
    keywords: 'coroutine async incremental state machine no_std runtime-free',
    code: `use zencodec_coroutine::{CoroutineContext, CoroutineDecoder};

let decoder = CoroutineDecoder::new(|ctx: CoroutineContext| async move {
    let header = ctx.read_exact_at(0, 16).await?;
    Ok(())
});`,
  },
  {
    id: 'VideoFrame',
    name: 'Frame / Picture',
    kind: 'struct',
    crate: 'zencodec',
    layer: 4,
    node: { x: 362, y: 394, w: 150, h: 48, sub: 'MappedPlanes · with_planar' },
    badges: ['Zero-copy planes', 'Stack PlanarView', 'Checked geometry'],
    summary: 'Shared video/image frame contract in zencodec::frame. Pairs a backend-owned Picture (MappedPlanes) with immutable FrameInterpretation and FrameTiming, validating layout and alpha before exposing zenpixels::PlanarView.',
    anatomy: [
      ['Picture / MappedPlanes', 'Backend trait returning self-describing zenpixels::PlaneView<\'_> tied to a borrow guard'],
      ['Frame::with_planar(|PlanarView| ...)', 'Zero-alloc stack [PlaneView; 4] wrapper exposing validated planes to converters/renderers'],
      ['FrameInterpretation', 'Active ColorSpace, AlphaMode, PlanarLayout, coded/render dimensions, and PixelRect crop'],
      ['FrameTiming / Presentation', 'PTS, duration, keyframe, and show-existing flags kept across clones'],
    ],
    contracts: [
      'Frame::map and Frame::with_planar validate plane count, dimensions, PlaneFormat, and alpha mode upfront.',
      'Clones share the underlying Arc<dyn Picture> and keep native reference-picture accounting alive.',
    ],
    gotchas: [
      'MapError::Unavailable indicates GPU/opaque storage not CPU-mappable; handle cleanly without panicking.',
    ],
    source: 'src/frame_storage.rs',
    keywords: 'frame picture mappedplanes with_planar timing presentation video zero-copy',
    code: `frame.with_planar(|planar| {
    assert_eq!(planar.plane_count(), 3);
    Ok::<_, MyErr>(())
})?;`,
  },
  {
    id: 'ZencodecMedia',
    name: 'zencodec-media',
    kind: 'crate',
    crate: 'zencodec-media',
    layer: 4,
    node: { x: 524, y: 394, w: 158, h: 48, sub: 'VideoDecoder · Muxer' },
    badges: ['no_std + std', 'StagedEncode', 'Workspace crate'],
    summary: 'Packet-level video codec sessions (VideoDecoder / VideoEncoder), sans-I/O Demuxer / Muxer, VideoPolicyDecoder, OwnedPlanes (wrapping Arc<[PlaneBuf]>), and std StagedEncode / PreparedOutput drivers.',
    anatomy: [
      ['VideoDecoder / VideoEncoder', 'Packet send/receive/end_input/reset sessions yielding zencodec::frame::Frame'],
      ['VideoPolicyDecoder', 'Applies OperationPolicy to every decoded presentation before downstream publication'],
      ['Demuxer / Muxer', 'Sans-I/O container traits with begin_exact_timing and begin_exact_presentation'],
      ['StagedEncode / PreparedOutput', 'Owned finite-video encoder + muxer + destination with RAM/disk staging'],
    ],
    contracts: [
      'Default-refuses tracks with non-empty TrackTiming edit lists unless the muxer opts into exact presentation.',
      'OwnedPlanes stores zenpixels::PlaneBuf directly with zero intermediate translation structs.',
    ],
    gotchas: [
      'All failures and caught policy panics in VideoPolicyDecoder are terminal and drop the native decoder.',
    ],
    source: 'zencodec-media/src/lib.rs',
    keywords: 'media video decoder encoder muxer demuxer stagedencode videopolicydecoder',
    code: `use zencodec_media::policy::VideoPolicyDecoder;
use zencodec::operation::PolicySet;

let mut controlled = VideoPolicyDecoder::new(decoder, PolicySet::new());`,
  },
  {
    id: 'ZencodecRender',
    name: 'zencodec-render',
    kind: 'crate',
    crate: 'zencodec-render',
    layer: 4,
    node: { x: 694, y: 394, w: 162, h: 48, sub: 'Renderer · VideoRenderPlan' },
    badges: ['Uses zenpixels-convert', 'Canvas + Video', 'Companion crate'],
    summary: 'Optional companion renderer combining oriented canvas projection (geometry::project), color conversion (zenpixels-convert), aligned auxiliary preservation, and direct planar VideoRenderPlan / VideoCapturePlan.',
    anatomy: [
      ['Renderer::render_first / render_selected', 'One-call oriented sRGB/target-color canvas rendering over CheckedCollection'],
      ['geometry::project', 'Applies EXIF orientation and display-coordinate PixelRect crop while validating AuxiliaryGrid'],
      ['VideoRenderPlan / VideoCapturePlan', 'Operates directly on Frame::with_planar (zenpixels::PlanarView) with zero adapter glue'],
    ],
    contracts: [
      'Keeps zenpixels-convert out of core zencodec dependencies.',
      'Stage B eliminated 178 LoC of planar translation glue by sharing zenpixels::PlanarLayout directly.',
    ],
    gotchas: [
      'Refuses auxiliary planes with AuxiliaryGrid::Unknown before allocating output storage.',
    ],
    source: 'zencodec-render/src/lib.rs',
    keywords: 'render renderer geometry project videorenderplan videocaptureplan cms canvas',
    code: `use zencodec_render::Renderer;

let rendered = Renderer::new(storage).render_first(&mut collection)?;`,
  },

  // ---------- LAYER 5: OPTIONAL ZENMETA & CONFORMANCE ----------
  {
    id: 'ZenmetaExif',
    name: 'zenmeta (EXIF & Filter)',
    kind: 'crate',
    crate: 'zenmeta',
    layer: 5,
    node: { x: 24, y: 512, w: 162, h: 48, sub: 'optional · IFD tree & filter' },
    badges: ['Optional above zencodec', 'no_std + alloc', 'Zero libm'],
    summary: 'Optional companion crate sitting strictly ABOVE zencodec for callers that need full EXIF IFD parsing/serialization, GPS/privacy tag filtering, copyright/artist injection, XMP parsing, or metadata auditing.',
    anatomy: [
      ['zenmeta::exif', 'Full classic-TIFF IFD tree parser, tag filter (ExifFilter), and deterministic serializer'],
      ['zenmeta::metadata::filter', 'Applies MetadataPolicy to zencodec::Metadata (strips GPS/camera/PII, injects rights)'],
      ['zenmeta::audit::Report', 'Structured inventory and before/after privacy diff over EXIF + XMP'],
      ['zenmeta::xmp::Packet', 'Feature-gated (feature = "xmp") RDF/XMP parser and gain-map XMP codec'],
    ],
    contracts: [
      'Opt-in binary weight: apps that only need color + rotation never depend on zenmeta.',
      'Every feature (std, audit, apple, inventory, rewrite, xmp, gainmap) compiles cleanly in isolation.',
    ],
    gotchas: [
      'Never re-export zenmeta types from a codec crate\'s public API; codecs depend on zencodec only.',
    ],
    source: 'zenmeta/src/lib.rs',
    keywords: 'zenmeta exif filter privacy gps audit xmp optional metadata',
    code: `use zenmeta::metadata;
use zencodec::MetadataPolicy;

let safe = metadata::filter(&raw_metadata, &MetadataPolicy::StripAll);`,
  },
  {
    id: 'ZenmetaGainmap',
    name: 'zenmeta::gainmap',
    kind: 'mod',
    crate: 'zenmeta',
    layer: 5,
    node: { x: 198, y: 512, w: 158, h: 48, sub: 'ISO 21496-1 · zero libm' },
    badges: ['feature = "gainmap"', 'Zero libm', 'Zero roxmltree'],
    summary: 'Wire-exact ISO 21496-1 binary gain-map parser and serializer in optional zenmeta (feature = "gainmap"), plus XMP and Apple gain-map bridges. Uses pure-Rust integer continued fractions (zenmeta::rational) with zero libm.',
    anatomy: [
      ['IsoGainMapRecord', 'Preserves exact wire rational fractions (SignedFraction / UnsignedFraction) and channel arity'],
      ['parse_iso21496_metadata', 'Parses JPEG APP2 / AVIF tmap / JXL jhgm binary payloads into GainMapMetadata'],
      ['serialize_iso21496_metadata', 'Encodes zenpixels::GainMapMetadata to exact ISO 21496-1 wire bytes'],
      ['zenmeta::xmp::gainmap / apple', 'Bridges UltraHDR XMP and Apple HDRGainMap headroom into GainMapMetadata'],
    ],
    contracts: [
      'cargo tree -p zenmeta --no-default-features --features gainmap has 0 libm and 0 roxmltree.',
      'Converts seamlessly to and from zenpixels::GainMapMetadata.',
    ],
    gotchas: [
      'Enable feature = "xmp" separately if you also need UltraHDR XMP parsing/serialization.',
    ],
    source: 'zenmeta/src/gainmap.rs',
    keywords: 'iso21496 gainmap wire parse serialize rational ultrahdr apple xmp',
    code: `use zenmeta::gainmap::{parse_iso21496_metadata, serialize_iso21496_metadata};

let (meta, record) = parse_iso21496_metadata(payload)?;
let wire = serialize_iso21496_metadata(&meta)?;`,
  },
  {
    id: 'ZenmetaRewrite',
    name: 'zenmeta::rewrite / ifd',
    kind: 'mod',
    crate: 'zenmeta',
    layer: 5,
    node: { x: 368, y: 512, w: 158, h: 48, sub: 'IFD walker · rewriters' },
    badges: ['feature = "rewrite"', 'feature = "inventory"', 'Lossless'],
    summary: 'Heavyweight TIFF/BigTIFF IFD walker (zenmeta::ifd::walk) and container metadata rewrite planners implementing zencodec::metadata_rewrite without bloating core zencodec.',
    anatomy: [
      ['zenmeta::ifd::walk', 'Bounded Classic TIFF & BigTIFF directory walker with Rules & extent budgets'],
      ['zenmeta::rewrite', 'Prepares lossless container metadata rewrite plans honoring MetadataPolicy budgets'],
      ['zenmeta::display', 'Validates display-critical signal preservation (RenderSignal) across rewrites'],
    ],
    contracts: [
      'Implements the lightweight zencodec::metadata_rewrite plan contract using opt-in parsers.',
    ],
    gotchas: [
      'Unknown TIFF strip/tail bytes keep Fate::Unknown; read does not imply necessary or PII-free.',
    ],
    source: 'zenmeta/src/rewrite/mod.rs',
    keywords: 'rewrite ifd walk tiff bigtiff inventory display rendersignal',
    code: `use zenmeta::ifd::walk::{IfdWalkConfig, walk_ifd};

let walk = walk_ifd(tiff_bytes, IfdWalkConfig::default())?;`,
  },
  {
    id: 'ZencodecTestkit',
    name: 'zencodec-testkit',
    kind: 'crate',
    crate: 'zencodec-testkit',
    layer: 5,
    node: { x: 538, y: 512, w: 152, h: 48, sub: 'codec conformance suite' },
    badges: ['Dev-dep harness', 'Privacy + parity', 'Workspace crate'],
    summary: 'Conformance suite that every zen* image codec runs against its own EncoderConfig and DecoderConfig. Verifies capability honesty, zero metadata leaks, orientation round-trip, and cross-path pixel bit-exactness.',
    anatomy: [
      ['check_all(encoder, decoder)', 'Runs the complete bidirectional capability, streaming, and limits matrix'],
      ['check_metadata_no_leak', 'Verifies StripAll / ColorAndRotation never leak EXIF GPS or private tags'],
      ['check_cross_path_pixel_equivalence', 'Enforces 0-bit pixel disagreement across one-shot, streaming, and incremental paths'],
      ['reference / minimal codecs', 'Two in-crate codecs validating both true and false capability branches'],
    ],
    contracts: [
      'Zero tolerance for 1-bit pixel disagreements across one-shot, row-streaming, and incremental decode paths.',
    ],
    gotchas: [
      'Run check_metadata_retained whenever a codec claims checked metadata preservation.',
    ],
    source: 'zencodec-testkit/src/lib.rs',
    keywords: 'testkit conformance check_all privacy parity capability honesty reference',
    code: `use zencodec_testkit::check_all;

check_all(&my_encoder_config, &my_decoder_config)?;`,
  },
  {
    id: 'MediaTestkit',
    name: 'zencodec-media-testkit',
    kind: 'crate',
    crate: 'zencodec-media-testkit',
    layer: 5,
    node: { x: 702, y: 512, w: 154, h: 48, sub: 'video & mux conformance' },
    badges: ['Dev-dep harness', 'Frame interchange', 'Workspace crate'],
    summary: 'Conformance suite for video decoders, encoders, demuxers, and muxers. Validates VideoDecoder send/receive/reset semantics, Frame::with_planar interchange, and exact-presentation mux contracts.',
    anatomy: [
      ['check_frame_interchange', 'Verifies Frame::map / Frame::with_planar geometry, PlanarLayout, and alpha validation'],
      ['check_video_decoder / check_muxer', 'Exercises drain, reset, epoch transitions, and seek-back finish patches'],
      ['Toy codecs & containers', 'Deterministic in-memory video/container fixtures for fast CI verification'],
    ],
    contracts: [
      'Shared across zencodec-media and downstream native AV1/MP4/WebM adapters.',
    ],
    gotchas: [
      'Tests both exact timing and non-empty TrackTiming default-refusal paths.',
    ],
    source: 'zencodec-media-testkit/src/lib.rs',
    keywords: 'media testkit video conformance frame interchange muxer toy',
    code: `use zencodec_media_testkit::check_frame_interchange;

check_frame_interchange(&my_frame)?;`,
  },

  // ---------- HUB-BACKED DIRECTORY TYPES (searchable & inspectable, anchored to parent SVG node) ----------
  {
    id: 'BufferedRowEncoder',
    name: 'BufferedRowEncoder<E>',
    kind: 'struct',
    crate: 'zencodec',
    layer: 1,
    hub: 'RowEncoder',
    badges: ['no_std + alloc', 'Honest AT_FINISH', 'One-shot adapter'],
    summary: 'Adapter wrapping any one-shot Encoder into a RowEncoder. Buffers pushed strips up to with_max_bytes(), declares OutputTiming::AT_FINISH honestly, and invokes Encoder::encode at finish().',
    anatomy: [
      ['EncodeJob::buffered_row_encoder', 'Starts a buffered RowEncoder directly from any one-shot EncodeJob'],
      ['with_max_bytes(usize)', 'Hard memory cap preventing unbounded buffering of untrusted row streams'],
      ['OutputTiming::AT_FINISH', 'Explicitly tells drivers that output bytes appear only after all rows arrive'],
    ],
    contracts: [
      'Lets one-shot codecs participate cleanly in EncoderSink and transcode_async without faking incremental output.',
    ],
    gotchas: [
      'Caller still pays full-frame RAM for the buffered raster; cap with with_max_bytes().',
    ],
    source: 'src/buffered_row_encoder.rs',
    keywords: 'buffered row encoder adapter one-shot at_finish max_bytes',
    code: `use zencodec::encode::{EncodeDeclaration, EncodeJob, RowEncoder};

let decl = EncodeDeclaration::new(w, h, format);
let mut enc = job.buffered_row_encoder(&decl)?;
enc.push_rows(strip)?;
let out = enc.finish()?;`,
  },
  {
    id: 'RowEncodeStart',
    name: 'RowEncodeStart',
    kind: 'trait',
    crate: 'zencodec',
    layer: 1,
    hub: 'RowEncoder',
    badges: ['no_std + alloc', 'Unified adapter', 'Send-friendly'],
    summary: 'Unified startup trait accepted by zencodec_io::EncoderSink and tokio_io::transcode_async. Implemented for StartedRowEncoder, BufferedEncode, BufferedEncodeJob, RowEncodeFn, and CodecSetRowStart.',
    anatomy: [
      ['start(self, &EncodeDeclaration) -> RowEnc', 'Starts either a native RowEncoder or BufferedRowEncoder once dimensions are known'],
      ['CodecSet::row_start_or_buffered', 'Returns a Send-safe starter that prefers native RowEncoder and falls back cleanly'],
    ],
    contracts: [
      'Eliminates duplicate driver code between streaming-capable and one-shot-only encoders.',
    ],
    gotchas: [
      'For tokio::spawn, ensure S: RowEncodeStart + Send + \'static with S::RowEnc: Send + \'static.',
    ],
    source: 'src/row_start.rs',
    keywords: 'rowencodestart encodersink transcode_async codecsetrowstart buffered',
    code: `use zencodec_io::EncoderSink;

let starter = codecs.row_start_or_buffered(ImageFormat::Png)?;
let sink = EncoderSink::new(starter);`,
  },
  {
    id: 'IncrementalDecode',
    name: 'IncrementalDecode / Controlled',
    kind: 'trait',
    crate: 'zencodec',
    layer: 1,
    hub: 'DecodeJob',
    badges: ['Sans-I/O', 'Range requests', 'Pre-effect barrier'],
    summary: 'Sans-I/O push/pull state machine for decoding from arbitrary byte sources (slices, files, HTTP ranges). ControlledIncrementalDecode adds explicit pre-effect suspension points so policy runs before conversion or writes.',
    anatomy: [
      ['step(&mut self, offered, sink) -> StepStatus', 'Advances decode, returning NeedBytes / NeedRanges / MadeProgress / Done'],
      ['step_controlled(...) / resume(...)', 'Suspends at interpretation boundaries so OperationPolicy can approve or refuse'],
      ['WholeFileIncremental<J>', 'Helper wrapping a one-shot decoder into IncrementalDecode for uniform drivers'],
    ],
    contracts: [
      'Never performs blocking I/O; drivers in zencodec-io own byte transport and caching.',
    ],
    gotchas: [
      'Keep DecodeRowSink::finish separate from decoder validation; check driver Result before trusting output.',
    ],
    source: 'src/traits/incremental.rs',
    keywords: 'incremental controlled step suspend resume sans-io range decode',
    code: `use zencodec::decode::IncrementalDecode;

let status = decoder.step(offered_bytes, &mut sink)?;`,
  },
  {
    id: 'DynDispatch',
    name: 'Dyn* Erased Traits',
    kind: 'trait',
    crate: 'zencodec',
    layer: 1,
    hub: 'CodecSet',
    badges: ['Object-safe', 'Codec-agnostic', 'Zero Send regression'],
    summary: 'Object-safe type-erased mirrors of the core traits: DynDecoderConfig, DynEncoderConfig, DynDecodeJob, DynEncodeJob, DynEncoder, and DynRowEncoder. Used internally by CodecSet and codec-agnostic pipelines.',
    anatomy: [
      ['DynDecoderConfig / DynEncoderConfig', 'Blanket-implemented for every concrete DecoderConfig / EncoderConfig'],
      ['DynDecodeJob / DynEncodeJob', 'Mutable setters (try_set_metadata_policy, set_unfiltered_metadata) returning boxed jobs'],
      ['DynEncoder / DynRowEncoder', 'Object-safe one-shot and streaming row encoders'],
    ],
    contracts: [
      'All 8 public API snapshots verify zero Send/Sync auto-trait regressions across erased surfaces.',
    ],
    gotchas: [
      'Typed jobs use consuming with_* builders; erased Dyn* jobs use &mut self set_* / try_set_* methods.',
    ],
    source: 'src/traits/dyn_encoding.rs',
    keywords: 'dyn erased trait object dynencoder dynrowencoder dyndecodejob dynencodejob',
    code: `let mut job = codecs.encode_job(ImageFormat::Jpeg)?;
job.try_set_metadata_policy(MetadataPolicy::StripAll)?;
let out = job.encode(pixels.as_view())?;`,
  },
  {
    id: 'PixelRect',
    name: 'PixelRect',
    kind: 'struct',
    crate: 'zenpixels',
    layer: 2,
    hub: 'PixelBuf',
    badges: ['zenpixels 0.5.1', 'Replaces zencodec::Rect', 'Copy'],
    summary: 'Canonical integer rectangle (x, y, width, height) from zenpixels, replacing the removed zencodec::Rect and frame::Crop across crop hints, ImageGeometry, Placement, and zencodec-render projection.',
    anatomy: [
      ['PixelRect { x, y, width, height }', 'Single coordinate type across PixelView::crop, DecodeJob::with_crop_hint, and FrameInterpretation'],
    ],
    contracts: [
      'Eliminates Rect <-> PixelRect conversions at every zencodec / zenpixels / zencodec-render boundary.',
    ],
    gotchas: [
      'Always validate region bounds against canvas dimensions via ImageGeometry::validate().',
    ],
    source: 'src/lib.rs',
    keywords: 'pixelrect rect crop region geometry placement zenpixels',
    code: `use zenpixels::PixelRect;

let roi = PixelRect::new(16, 16, 256, 256);
let job = decoder_config.job().with_crop_hint(roi);`,
  },
  {
    id: 'DecodedGainMap',
    name: 'DecodedGainMap / GainMapInfo',
    kind: 'struct',
    crate: 'zencodec',
    layer: 3,
    hub: 'DecodeOutput',
    badges: ['Always on', 'Uses zenpixels::GainMapMetadata', 'Zero libm'],
    summary: 'Lightweight zencodec gain-map carriers pairing decoded gain-map pixels (PixelBuf) and dimensions with zenpixels::GainMapMetadata. Wire parsing/serialization is delegated to optional zenmeta::gainmap.',
    anatomy: [
      ['GainMapInfo', 'Metadata + gain-map dimensions + channel count discovered at probe/decode time'],
      ['DecodedGainMap', 'Owned gain-map PixelBuf paired with zenpixels::GainMapMetadata'],
    ],
    contracts: [
      'Zero libm or XML parser dependencies in zencodec.',
    ],
    gotchas: [
      'Base image color space and gain-map application space can differ; inspect metadata.use_base_colour_space.',
    ],
    source: 'src/gainmap.rs',
    keywords: 'decodedgainmap gainmapinfo hdr dual-layer base alternate',
    code: `use zencodec::gainmap::{DecodedGainMap, GainMapMetadata};

let meta = GainMapMetadata::sdr_to_hdr_stops(2.0)?;
let gm = DecodedGainMap::new(gainmap_pixels, meta);`,
  },
  {
    id: 'StorageBudget',
    name: 'StorageBudget / PreparedStorage',
    kind: 'struct',
    crate: 'zencodec',
    layer: 3,
    hub: 'OperationPolicy',
    badges: ['no_std + alloc', 'RAII accounting', 'Shared across clones'],
    summary: 'Explicit byte and object admission budget shared across decode outputs, video reference frames, and conversion scratch buffers. Charges remain active until the last ImageOutput or Frame clone drops.',
    anatomy: [
      ['StorageBudget::new(bytes, objects)', 'Thread-safe admission pool passed via OpenRequest::with_output_storage'],
      ['prepare_filled(...) -> PreparedStorage', 'Reserves capacity before policy runs so allocation happens only after approval'],
      ['SharedStorage', 'Implements zenpixels::ByteStorage directly (no duplicate SampleStorage trait)'],
    ],
    contracts: [
      'Refusal returns a typed allocation error before mutating destination buffers.',
    ],
    gotchas: [
      'Accounts for managed payload buffers only; native codec/CMS internal workspaces remain separate.',
    ],
    source: 'src/storage.rs',
    keywords: 'storage budget preparedstorage memory admission pool sharedstorage',
    code: `use zencodec::storage::StorageBudget;

let budget = StorageBudget::new(64 * 1024 * 1024, 16);
let prepared = budget.prepare_filled::<u8>(width * height * 4)?;`,
  },
];

// Directional edges between SVG nodes (ids that have `.node`).
// kind: 'owns' | 'produces' | 'borrows' | 'erases-to' | 'optional-above'
export const ATLAS_EDGES = [
  // Layer 1 core lifecycle & erasure
  { from: 'DecoderConfig', to: 'DecodeJob', kind: 'produces', label: 'job()' },
  { from: 'EncoderConfig', to: 'EncodeJob', kind: 'produces', label: 'job()' },
  { from: 'EncodeJob', to: 'RowEncoder', kind: 'produces', label: 'row_encoder()' },
  { from: 'CodecSet', to: 'DecoderConfig', kind: 'erases-to', label: 'DynDecoderConfig' },
  { from: 'CodecSet', to: 'EncoderConfig', kind: 'erases-to', label: 'DynEncoderConfig' },

  // Layer 1 <-> Layer 2 (zenpixels carriers)
  { from: 'EncoderConfig', to: 'PixelFormat', kind: 'borrows', label: 'supported formats' },
  { from: 'EncodeJob', to: 'PixelBuf', kind: 'borrows', label: 'PixelView' },
  { from: 'RowEncoder', to: 'PixelBuf', kind: 'borrows', label: 'push_rows(PixelView)' },
  { from: 'PixelBuf', to: 'PixelFormat', kind: 'owns', label: 'format' },
  { from: 'PlanarView', to: 'PixelFormat', kind: 'borrows', label: 'ColorSpace' },

  // Layer 1/2 <-> Layer 3 (always-on color, policy, output)
  { from: 'DecodeJob', to: 'DecodeOutput', kind: 'produces', label: 'decode()' },
  { from: 'DecodeOutput', to: 'PixelBuf', kind: 'owns', label: 'pixels' },
  { from: 'DecodeOutput', to: 'GainMapMetadata', kind: 'owns', label: 'gain map' },
  { from: 'EncodeJob', to: 'ColorEmitPolicy', kind: 'owns', label: 'color emit' },
  { from: 'ColorEmitPolicy', to: 'PixelFormat', kind: 'borrows', label: 'CICP/ICC' },
  { from: 'DecodeOutput', to: 'ClassicTiff', kind: 'borrows', label: 'orientation' },
  { from: 'MetadataRewrite', to: 'ClassicTiff', kind: 'borrows', label: 'patch orient' },
  { from: 'OperationPolicy', to: 'CodecSet', kind: 'borrows', label: 'admits routes' },
  { from: 'OperationPolicy', to: 'DecodeJob', kind: 'borrows', label: 'checked policy' },
  { from: 'OperationPolicy', to: 'EncodeJob', kind: 'borrows', label: 'checked policy' },

  // Layer 4 (drivers, coroutine, media, render)
  { from: 'ZencodecIo', to: 'DecodeJob', kind: 'borrows', label: 'IncrementalDecode' },
  { from: 'ZencodecIo', to: 'RowEncoder', kind: 'borrows', label: 'EncoderSink' },
  { from: 'ZencodecCoroutine', to: 'DecodeJob', kind: 'produces', label: 'IncrementalDecode' },
  { from: 'ZencodecIo', to: 'ZencodecCoroutine', kind: 'borrows', label: 'drives' },
  { from: 'VideoFrame', to: 'PlanarView', kind: 'borrows', label: 'with_planar()' },
  { from: 'ZencodecMedia', to: 'VideoFrame', kind: 'produces', label: 'receive()' },
  { from: 'ZencodecMedia', to: 'OperationPolicy', kind: 'borrows', label: 'VideoPolicyDecoder' },
  { from: 'ZencodecMedia', to: 'ZencodecIo', kind: 'borrows', label: 'Destination' },
  { from: 'ZencodecRender', to: 'VideoFrame', kind: 'borrows', label: 'VideoRenderPlan' },
  { from: 'ZencodecRender', to: 'PixelBuf', kind: 'produces', label: 'rendered canvas' },
  { from: 'ZencodecRender', to: 'PlanarView', kind: 'borrows', label: '0-glue planar' },

  // Layer 5 (optional zenmeta strictly ABOVE zencodec + conformance)
  { from: 'ZenmetaExif', to: 'DecodeOutput', kind: 'optional-above', label: 'filter(&Metadata)' },
  { from: 'ZenmetaExif', to: 'ClassicTiff', kind: 'optional-above', label: 'extends' },
  { from: 'ZenmetaGainmap', to: 'GainMapMetadata', kind: 'optional-above', label: 'ISO 21496-1' },
  { from: 'ZenmetaRewrite', to: 'MetadataRewrite', kind: 'optional-above', label: 'implements' },
  { from: 'ZencodecTestkit', to: 'DecoderConfig', kind: 'borrows', label: 'check_all' },
  { from: 'ZencodecTestkit', to: 'ZenmetaExif', kind: 'borrows', label: 'privacy check' },
  { from: 'MediaTestkit', to: 'ZencodecMedia', kind: 'borrows', label: 'conformance' },
  { from: 'MediaTestkit', to: 'VideoFrame', kind: 'borrows', label: 'interchange' },
];

export function atlasPage({ sha }) {
  const payload = JSON.stringify({
    sha,
    layers: ATLAS_LAYERS,
    scenarios: ATLAS_SCENARIOS,
    types: ATLAS_TYPES,
    edges: ATLAS_EDGES,
  }).replaceAll('<', '\\u003c');

  return `<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Type &amp; Architecture Atlas — zencodec 0.2</title>
  <meta name="description" content="Interactive visual atlas of zencodec 0.2 across all 8 workspace crates and zenpixels 0.5.1: core traits, CodecSet, planar frames, always-on color and rotation, and optional zenmeta.">
  <meta name="color-scheme" content="dark">
  <link rel="icon" href="data:,">
  <link rel="stylesheet" href="atlas.css">
  <script id="atlas-data" type="application/json">${payload}</script>
  <script type="module" src="atlas-ui.mjs"></script>
</head>
<body>
<a class="skip" href="#atlas-main">Skip to architecture atlas</a>
<div class="wrap">
  <nav class="site-nav" aria-label="Documentation">
    <a class="brand" href="index.html">zen<span>codec</span></a>
    <a href="index.html">Use a codec</a>
    <a href="atlas.html" aria-current="page">Type atlas</a>
    <a href="code.html">Code first</a>
    <a href="journeys.html">Journeys</a>
    <a href="advanced.html">Build a codec</a>
    <a href="gaps.html">API gaps</a>
    <a href="reference.html">API reference</a>
  </nav>

  <header class="hero">
    <div class="hero-top">
      <div class="hero-copy">
        <p class="eyebrow">zencodec 0.2 · interactive type &amp; architecture atlas</p>
        <h1>How the 8 crates, traits, and pixel carriers nest together</h1>
        <p class="lede"><code>zencodec</code> keeps <strong>color, rotation, and sans-I/O codec traits</strong> always on with zero <code>libm</code>, delegates <strong>packed &amp; planar pixels + gain-map parameters</strong> to <code>zenpixels 0.5.1</code>, and places heavy <strong>EXIF/XMP/ISO 21496-1 metadata</strong> strictly above core in optional <code>zenmeta</code>. Click any box, chip, or scenario step to trace how types compose.</p>
      </div>
      <div class="hero-links">
        <a class="pill-link primary" href="#h-atlas">Open interactive map</a>
        <a class="pill-link" href="code.html#catalog">Every signature</a>
        <a class="pill-link" href="advanced.html">Frame contracts</a>
        <a class="pill-link" href="reference.html">Rustdoc</a>
      </div>
    </div>

    <div class="crate-strip" aria-label="Workspace crate boundary (8 crates, zero new crates)">
      <strong>8 workspace crates (0 added):</strong>
      <span class="crate-pill">zencodec</span>
      <span class="crate-pill">zencodec-io</span>
      <span class="crate-pill">zencodec-coroutine</span>
      <span class="crate-pill">zencodec-media</span>
      <span class="crate-pill">zencodec-render</span>
      <span class="crate-pill opt">zenmeta (optional above)</span>
      <span class="crate-pill">zencodec-testkit</span>
      <span class="crate-pill">zencodec-media-testkit</span>
    </div>

    <div class="dayone" aria-label="The 4 entry points you need on day one">
      <button type="button" class="core-card" style="--c:var(--l1)" data-pick="DecoderConfig">
        <span class="tag">1 · Trait stack</span>
        <strong>DecoderConfig / EncoderConfig</strong>
        <span class="meta">Uniform 3-layer <code>Config -&gt; Job -&gt; Codec</code> contract plus <code>RowEncoder</code> and <code>StillDecoder</code>/<code>StillEncoder</code>.</span>
      </button>
      <button type="button" class="core-card" style="--c:var(--l1)" data-pick="CodecSet">
        <span class="tag">2 · Multi-codec</span>
        <strong>CodecSet</strong>
        <span class="meta"><code>Send + Sync</code> app-wide registry with magic-byte detection, default limits, and <code>Dyn*</code> erasure.</span>
      </button>
      <button type="button" class="core-card" style="--c:var(--l2)" data-pick="PixelBuf">
        <span class="tag">3 · Pixel carriers</span>
        <strong>PixelBuf / PlanarView</strong>
        <span class="meta">Owned &amp; strided packed images plus stack-allocated planar layouts directly from <code>zenpixels 0.5.1</code>.</span>
      </button>
      <button type="button" class="core-card" style="--c:var(--l5)" data-pick="ZenmetaExif">
        <span class="tag">4 · Metadata boundary</span>
        <strong>Metadata + optional zenmeta</strong>
        <span class="meta">Color, orientation &amp; rewrite plans stay always-on in <code>zencodec</code>; full EXIF/XMP/ISO 21496-1 opt in via <code>zenmeta</code>.</span>
      </button>
    </div>
  </header>

  <main id="atlas-main" class="story">
    <section class="sec" aria-labelledby="h-scenarios">
      <div class="sec-head"><span class="num">01</span><h2 id="h-scenarios">How they nest &amp; interact</h2></div>
      <p class="sub">Pick a real pipeline scenario to highlight its exact subgraph across the 5 layers below and click any step to inspect that component.</p>
      <div class="roles" id="scenario-buttons" role="group" aria-label="Architecture walkthrough scenarios"></div>
      <div class="role-flow" id="scenario-flow"></div>
    </section>

    <section class="sec" aria-labelledby="h-atlas">
      <div class="sec-head"><span class="num">02</span><h2 id="h-atlas">Interactive component &amp; nesting map</h2></div>
      <p class="sub">Hover any node to illuminate upstream providers and downstream consumers. Click any node (or neighbor chip in the inspector) to examine its anatomy, contracts, gotchas, and Rust snippet.</p>

      <div class="atlas-grid">
        <div class="map-card">
          <div class="map-bar">
            <div class="legend" aria-label="Layer and edge legend">
              <span><i class="sw" style="background:var(--l1)"></i>1 Traits &amp; Dispatch</span>
              <span><i class="sw" style="background:var(--l2)"></i>2 zenpixels</span>
              <span><i class="sw" style="background:var(--l3)"></i>3 Color &amp; Policy</span>
              <span><i class="sw" style="background:var(--l4)"></i>4 Drivers &amp; Render</span>
              <span><i class="sw" style="background:var(--l5)"></i>5 Optional zenmeta</span>
              <span><i class="edge-sw" style="--c:#f6c85f"></i>owns / produces</span>
              <span><i class="edge-sw dashed" style="--c:#35d893"></i>borrows / 0-copy</span>
              <span><i class="edge-sw dotted" style="--c:#ff5a9c"></i>optional-above / erases</span>
            </div>
            <div class="map-actions">
              <button type="button" class="reset-btn" id="mode-all" aria-pressed="true">Show all</button>
              <button type="button" class="reset-btn" id="mode-focus" aria-pressed="false">Focus selected</button>
              <button type="button" class="reset-btn" id="edge-mode" aria-pressed="false">Edges: all</button>
            </div>
          </div>
          <div class="svg-wrap">
            <svg id="atlas-svg" viewBox="0 0 880 584" role="img" aria-label="Interactive zencodec 0.2 component and nesting architecture diagram"></svg>
          </div>
          <p class="map-hint" id="map-hint">Showing all 5 layers across 8 crates + zenpixels. Click any box to inspect it.</p>
        </div>

        <aside class="inspector" id="inspector" aria-live="polite" aria-label="Selected component inspector"></aside>
      </div>
    </section>

    <section class="sec" aria-labelledby="h-dir">
      <div class="sec-head"><span class="num">03</span><h2 id="h-dir">Searchable type &amp; crate directory</h2></div>
      <p class="sub">Filter across all 8 workspace crates and <code>zenpixels</code> by type name, trait method, or concept (e.g. <code>RowEncoder</code>, <code>PlanarView</code>, <code>zenmeta</code>, <code>ISO 21496-1</code>, <code>CodecSet</code>, <code>tokio</code>, <code>EXIF</code>). Click any card to inspect it above.</p>
      <div class="dir-controls">
        <div class="search-box">
          <label for="dir-q">Search types, traits, crates, or concepts</label>
          <input type="search" id="dir-q" placeholder="Try: RowEncoder, PlanarView, zenmeta, GainMapMetadata, CodecSet, tokio, EXIF...">
        </div>
        <div class="crate-box">
          <label for="dir-crate">Crate</label>
          <select id="dir-crate">
            <option value="">All 8 crates + zenpixels</option>
            <option value="zencodec">zencodec (core)</option>
            <option value="zenpixels">zenpixels (0.5.1 carriers)</option>
            <option value="zencodec-io">zencodec-io (drivers)</option>
            <option value="zencodec-coroutine">zencodec-coroutine</option>
            <option value="zencodec-media">zencodec-media (video/mux)</option>
            <option value="zencodec-render">zencodec-render (renderer)</option>
            <option value="zenmeta">zenmeta (optional metadata)</option>
            <option value="zencodec-testkit">zencodec-testkit</option>
            <option value="zencodec-media-testkit">zencodec-media-testkit</option>
          </select>
        </div>
      </div>
      <div class="layer-pills" id="layer-pills" role="group" aria-label="Filter by architecture layer"></div>
      <p class="sub" id="dir-count" role="status"></p>
      <div class="dir-grid" id="dir-grid"></div>
    </section>

    <section class="sec" aria-labelledby="h-exports">
      <div class="sec-head"><span class="num">04</span><h2 id="h-exports">Related guides &amp; API exports</h2></div>
      <p class="sub">Jump from the architectural map to executable Rust examples, machine-verified public API catalogs, or compiler-generated Rustdoc.</p>
      <div class="export-grid">
        <a class="ecard" href="code.html#catalog">
          <span class="ek">Compiler-derived index</span>
          <strong>Every exported signature</strong>
          <span>Search every public trait, struct, enum, and method across all 8 workspace crates.</span>
        </a>
        <a class="ecard" href="index.html">
          <span class="ek">Application quick start</span>
          <strong>Use a codec</strong>
          <span>Two-line CodecSet decode/encode flow and checked operation requests.</span>
        </a>
        <a class="ecard" href="advanced.html">
          <span class="ek">Codec &amp; adapter contracts</span>
          <strong>Build a codec</strong>
          <span>Frame::with_planar, MappedPlanes, FrameConversionOffer, and exact presentation.</span>
        </a>
        <a class="ecard" href="journeys.html">
          <span class="ek">Visual guide</span>
          <strong>Consumer, adapter &amp; implementor journeys</strong>
          <span>15 stepped chapters with tested examples and the interactive I/O transport lab.</span>
        </a>
        <a class="ecard" href="gaps.html">
          <span class="ek">Honest scope audit</span>
          <strong>Remaining API contracts</strong>
          <span>Explicit separation between implemented contracts and open qualification gates.</span>
        </a>
        <a class="ecard" href="reference.html">
          <span class="ek">API reference</span>
          <strong>Rustdoc &amp; snapshots</strong>
          <span>Compiler-generated HTML docs and public-api text snapshots for revision ${esc(sha.slice(0, 8))}.</span>
        </a>
      </div>
    </section>
  </main>

  <footer>
    <p><a href="index.html">Use a codec</a> · <a href="code.html">Code first</a> · <a href="journeys.html">Journeys</a> · <a href="advanced.html">Build a codec</a> · <a href="gaps.html">API gaps</a> · <a href="reference.html">API reference</a></p>
    <p>Atlas source in <code>docs/site/atlas.mjs</code> · revision <a href="https://github.com/imazen/zencodec/commit/${esc(sha)}">${esc(sha.slice(0, 8))}</a> · offline-safe (0 external fonts or CDN assets).</p>
  </footer>
</div>
</body>
</html>`;
}
