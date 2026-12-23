# Implementing a zen* Codec

This guide walks through implementing the `zencodec` traits for a new image format. The PNM codec in `tests/pnm/mod.rs` is a complete, minimal reference implementation — read it alongside this guide.

## The Three-Layer Pattern

Every codec implements three layers:

```text
Layer 1: Config     (Clone + Send + Sync, 'static, reusable across threads)
Layer 2: Job        (borrows per-operation temporaries, short-lived)
Layer 3: Executor   (borrows pixel data or file bytes, consumes self)
```

**Config** is a settings struct. A web server keeps one at quality 85 and shares it across request threads. It must be `Clone + Send + Sync`.

**Job** borrows stack-local data that only lives for one encode/decode call: a cancellation token (`&dyn Stop`), `ResourceLimits`, `Metadata`. The job is where you validate limits and parse headers.

**Executor** borrows the actual pixels or file bytes. It consumes itself to produce output — single-shot by design. This prevents use-after-encode/decode bugs at the type level.

```text
ENCODE:  EncoderConfig → EncodeJob → Encoder (one-shot) / RowEncoder (streaming) / AnimationFrameEncoder
DECODE:  DecoderConfig → DecodeJob<'a> → Decode  (or StreamingDecode, AnimationFrameDecoder)
```

## Define Your Error Type

Your error type must implement `From<UnsupportedOperation>`. This lets default trait method implementations return proper errors for paths your codec doesn't support.

```rust
use zencodec::UnsupportedOperation;

#[derive(Debug)]
pub enum MyError {
    Unsupported(UnsupportedOperation),
    InvalidData(String),
    // ...codec-specific variants
}

impl From<UnsupportedOperation> for MyError {
    fn from(op: UnsupportedOperation) -> Self {
        Self::Unsupported(op)
    }
}

impl core::fmt::Display for MyError { /* ... */ }
impl core::error::Error for MyError {}
```

If your codec supports cancellation via `enough::Stop`, add a `From<StopReason>` impl too. If it checks `ResourceLimits`, add `From<zencodec::LimitExceeded>`.

## Implement Encoding

### Step 1: EncoderConfig

```rust
use zencodec::encode::{EncodeCapabilities, EncodeJob, EncoderConfig, Fidelity};
use zencodec::ImageFormat;
use zenpixels::PixelFormat;

#[derive(Clone, Debug)]
pub struct MyEncoderConfig {
    fidelity: Option<Fidelity>,
}

// Declare capabilities as a static. These are compile-time constants.
static MY_ENCODE_CAPS: EncodeCapabilities = EncodeCapabilities::new()
    .with_lossy(true)
    .with_lossless(true)
    .with_icc(true)
    .with_exif(true)
    .with_quality_range(0.0, 100.0)
    .with_effort_range(1, 9);

impl EncoderConfig for MyEncoderConfig {
    type Error = MyError;
    type Job = MyEncodeJob;

    fn format() -> ImageFormat {
        ImageFormat::Jpeg // or whichever format
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        // List every pixel format your encoder can accept without
        // lossy conversion. Order doesn't matter.
        &[
            PixelFormat::RGB8_SRGB,
            PixelFormat::GRAY8_SRGB,
        ]
    }

    fn capabilities() -> &'static EncodeCapabilities {
        &MY_ENCODE_CAPS
    }

    // Override fidelity handling (default methods are no-ops):
    fn with_fidelity(mut self, fidelity: Fidelity) -> Self {
        self.fidelity = Some(fidelity);
        self
    }

    fn resolved_target_fidelity(&self) -> Option<Fidelity> {
        self.fidelity
    }

    fn job(self) -> MyEncodeJob {
        MyEncodeJob {
            config: self,
            limits: zencodec::ResourceLimits::none(),
            stop: None,
            metadata: None,
        }
    }
}
```

The `with_*` / getter pairs follow a pattern: if your codec doesn't support a knob (e.g., effort), don't override the defaults. The getter returns `None`, telling callers the codec ignored the setting.

#### Fidelity: honour what you can, report what you did

`with_fidelity(Fidelity)` is the single cross-codec entry point for "how lossy"
(`Lossless`, or `Lossy(LossyTarget)` — a codec-scale quality, or an
SSIMULACRA2 / butteraugli / zensim target). It is infallible and best-effort;
the contract lives entirely in `resolved_target_fidelity()`, which must tell
the truth (and `try_with_fidelity` provides checked selection). The rules
`check_fidelity_honesty` enforces:

| you declare | `Lossless` request | any `Lossy(_)` request |
|---|---|---|
| `lossless` | resolves `Some(Lossless)`; decoded pixels byte-exact | — |
| no `lossless` | must not resolve `Some(Lossless)` | — |
| `lossy` | — | never resolves `Lossless`; with a `quality_range`, resolves `Some(Lossy(_))` (the target you mapped it to), not `None` |
| no `lossy` | — | **promote and say so**: resolve `Some(Lossless)` (or `None` if you have no fidelity control at all) — never `Some(Lossy(_))` |

Whatever you report as `Lossless` must decode exactly. A lossless-only codec
(such as the testkit `reference`) resolves `Some(Fidelity::Lossless)` even when
asked for a `Lossy` target. A butteraugli *distance* has no honest codec-agnostic
0–100 mapping — if you cannot honour it, report the target you actually used.

#### Perceptual Quality Targets, Spatial Maps, and Iterative RDO Roles

Calibrate one-shot `Fidelity::Lossy(Approx*)` tables for `Zensim-A` and
`Zensim-B`, plus `SSIMULACRA2` and `Butteraugli` where applicable. When your
codec also supports closed-loop perceptual steering, visual-cue DI, or regional
RDO via an injected `zenpsy-api` metric or `zenpsy_api::cues::CueModel`, keep
the metric dependency on your concrete codec config (never inside `zencodec`),
honor `MapNormalization` (`Density` vs `AdditiveShare`), `SpatialPooling`
(`Mean` / `Lp` / `Max`), and `ScoreScale::LinearEnergy`, fold the metric's
`zenpsy_api::resource::ResourcePlan` (or `ReferenceMemory`) into
`ResourceEstimate` and check `ResourceLimits` before warming the reference, and
forward `how_far::Pulse` for `<= 20 ms` cancellation. See
[`perceptual-maps-and-codec-roles.md`](perceptual-maps-and-codec-roles.md) for
the six canonical encoder roles, mathematical adaptation rules, and the JPEG XL
VarDCT case study.

### Step 2: EncodeJob

```rust
use zencodec::encode::EncodeJob;
use zencodec::{Metadata, ResourceLimits, StopToken};

pub struct MyEncodeJob {
    config: MyEncoderConfig,
    limits: ResourceLimits,
    stop: Option<StopToken>,
    metadata: Option<Metadata>,
}

impl EncodeJob for MyEncodeJob {
    type Error = MyError;
    type Enc = MyEncoder;
    type RowEnc = zencodec::encode::Unsupported<MyError>; // or your RowEncoder type
    type AnimationFrameEnc = zencodec::encode::Unsupported<MyError>; // or your AnimationFrameEncoder type

    fn with_stop(mut self, stop: StopToken) -> Self {
        self.stop = Some(stop);
        self
    }

    fn with_limits(mut self, limits: ResourceLimits) -> Self {
        self.limits = limits;
        self
    }

    // `with_metadata` is the storage primitive every codec implements. It is
    // marked `#[deprecated]` *for callers* (to push them toward an explicit
    // retention policy) — implementing it here does NOT warn. The framework
    // provides `with_metadata_policy(meta, policy)`, which filters via
    // `Metadata::filtered` and then calls this; you store whatever it hands you.
    fn with_metadata(mut self, meta: Metadata) -> Self {
        self.metadata = Some(meta);
        self
    }

    fn encoder(self) -> Result<MyEncoder, MyError> {
        Ok(MyEncoder { job: self })
    }

    // Override `row_encoder(self, declaration: &EncodeDeclaration)` if your codec
    // supports native streaming/replay row encoding (otherwise default refuses).
    // Override `animation_frame_encoder(self)` if your codec supports animation.
}
```

**Important:** `zencodec::encode::Unsupported<MyError>` is the standard rejection stub for optional associated types (`RowEnc`, `AnimationFrameEnc`). It implements `RowEncoder` and `AnimationFrameEncoder` (returning `UnsupportedOperation`), so the dyn dispatch blanket impls work automatically. For simple still-only codecs, you can also skip the three-layer boilerplate altogether by implementing `zencodec::advanced::StillEncoder` and wrapping it in `StillEncoderConfig`.

### Step 3: Encoder (one-shot) and optional RowEncoder (streaming)

One-shot encoding lives on `Encoder`; optional streaming row/replay encoding lives on the separate `RowEncoder` trait (started via `EncodeJob::row_encoder(&EncodeDeclaration)` with upfront geometry, format, color, and destination access).

```rust
use zencodec::encode::{EncodeOutput, Encoder};
use zenpixels::PixelView;

pub struct MyEncoder {
    job: MyEncodeJob,
}

impl Encoder for MyEncoder {
    type Error = MyError;

    fn reject(op: zencodec::UnsupportedOperation) -> MyError {
        MyError::from(op)
    }

    // One-shot full-frame encode:
    fn encode(self, pixels: PixelView<'_>) -> Result<EncodeOutput, MyError> {
        let w = pixels.width();
        let h = pixels.rows();

        // Check resource limits
        self.job.limits.check_dimensions(w, h)?;

        // Check cancellation
        if let Some(stop) = self.job.stop {
            stop.check()?;
        }

        // Do the actual encoding...
        let bytes: Vec<u8> = do_encode(pixels, self.job.config.fidelity);

        Ok(EncodeOutput::new(bytes, ImageFormat::Jpeg))
    }

    // Optional: destructive in-place fast path when caller owns a mutable buffer
    // fn encode_in_place(self, pixels: PixelViewMut<'_>) -> Result<EncodeOutput, MyError> { ... }
}
```

The encode paths:

1. **`Encoder::encode()` / `encode_in_place()`** — all pixels at once. Every still codec implements this.
2. **`RowEncoder` (`EncodeJob::row_encoder(&EncodeDeclaration)`)** — started with full declaration and committed `plan() -> &EncodePlan`; supports `push_rows()` + `pending_output()`/`consume_output()` + `finish_output()`/`finish()` (or `pull_rows()` for replay encoders). Set `with_push_rows(true)` (and `with_streaming_output(true)` if bytes emit before finish). One-shot-only codecs don't need to implement `RowEncoder` — callers can wrap them in `BufferedRowEncoder` or use `CodecSet::row_start_or_buffered`.

## Implement Decoding

### Step 1: DecoderConfig

```rust
use zencodec::decode::{DecodeCapabilities, DecodeJob, DecoderConfig};

static MY_DECODE_CAPS: DecodeCapabilities = DecodeCapabilities::new()
    .with_cheap_probe(true)  // probe() only reads the header
    .with_icc(true)
    .with_exif(true);

impl DecoderConfig for MyDecoderConfig {
    type Error = MyError;
    type Job<'a> = MyDecodeJob;

    fn format() -> ImageFormat { ImageFormat::Jpeg }

    fn supported_descriptors() -> &'static [PixelDescriptor] {
        // Every pixel format your decoder can produce
        &[PixelDescriptor::RGB8_SRGB, PixelDescriptor::GRAY8_SRGB]
    }

    fn capabilities() -> &'static DecodeCapabilities { &MY_DECODE_CAPS }

    fn job<'a>(self) -> Self::Job<'a> {
        MyDecodeJob { config: self, limits: ResourceLimits::none(), stop: None }
    }
}
```

### Step 2: DecodeJob

The decode job is where probing, limit checking, and executor creation happen. Data is bound here, not on the executor.

```rust
use std::borrow::Cow;
use zencodec::decode::{DecodeJob, OutputInfo};

impl<'a> DecodeJob<'a> for MyDecodeJob {
    type Error = MyError;
    type Dec = MyDecoder<'a>;
    type StreamDec = ();       // () stub if no streaming support
    type AnimationFrameDec = ();    // () stub if no animation support

    fn with_stop(mut self, stop: zencodec::StopToken) -> Self {
        self.stop = Some(stop);
        self
    }

    fn with_limits(mut self, limits: ResourceLimits) -> Self {
        self.limits = limits;
        self
    }

    // Probe: parse headers only, return dimensions and metadata.
    fn probe(&self, data: &[u8]) -> Result<ImageInfo, MyError> {
        let header = parse_header(data)?;
        Ok(ImageInfo::new(header.width, header.height, ImageFormat::Jpeg)
            .with_frame_count(1))
    }

    // Output prediction: what format and size will the decode produce?
    fn output_info(&self, data: &[u8]) -> Result<OutputInfo, MyError> {
        let header = parse_header(data)?;
        Ok(OutputInfo::full_decode(header.width, header.height, header.native_format()))
    }

    // Bind data and preferred formats, check limits, create executor.
    fn decoder(
        self,
        data: Cow<'a, [u8]>,
        preferred: &[PixelDescriptor],
    ) -> Result<MyDecoder<'a>, MyError> {
        let header = parse_header(data)?;

        // Enforce resource limits before allocating
        self.limits.check_dimensions(header.width, header.height)?;

        Ok(MyDecoder { data, header })
    }

    // Return errors for unsupported decode modes:
    fn streaming_decoder(self, _: Cow<'a, [u8]>, _: &[PixelDescriptor])
        -> Result<(), MyError>
    {
        Err(UnsupportedOperation::RowLevelDecode.into())
    }

    fn animation_frame_decoder(self, _: Cow<'a, [u8]>, _: &[PixelDescriptor])
        -> Result<(), MyError>
    {
        Err(UnsupportedOperation::AnimationDecode.into())
    }
}
```

### Step 3: Decode

```rust
use zencodec::decode::{Decode, DecodeOutput};

impl<'a> Decode for MyDecoder<'a> {
    type Error = MyError;

    fn decode(self) -> Result<DecodeOutput, MyError> {
        let pixels = do_decode(self.data, &self.header)?;
        let info = ImageInfo::new(
            self.header.width,
            self.header.height,
            ImageFormat::Jpeg,
        );
        Ok(DecodeOutput::new(pixels, info))
    }
}
```

## Source Encoding Details

Codecs that can detect how an image was encoded should implement
`SourceEncodingDetails` on a probe struct and attach it to both `ImageInfo`
(from probe) and `DecodeOutput` (from decode). This lets callers query
source quality and access codec-specific probe data.

### The trait is minimal — put details on your struct

The `SourceEncodingDetails` trait has only two methods: `source_generic_quality()`
and `is_lossless()`. These are the only properties meaningful across **all** image
formats.

Everything codec-specific — color type, bit depth, palette size, chroma
subsampling, encoder family, quantizer tables, compression ratio — belongs as
**fields or methods on your concrete probe struct**, not on the trait. Callers
access codec-specific data via `codec_details::<T>()` downcast:

```rust
// Caller side:
if let Some(png) = details.codec_details::<PngProbe>() {
    println!("PNG{} ({:?})", png.bits_per_pixel(), png.color_type);
    println!("Palette: {} entries", png.palette_size);
}
```

This is a general zen* design principle: **traits define the cross-codec contract;
concrete types carry codec-specific richness.** The same pattern applies to
`EncoderConfig` (concrete configs expose codec-specific knobs), `EncodeOutput`
(concrete extras via `extras::<T>()`), and `DecodeOutput` (concrete extras and
source encoding details via downcast). Never add a method to a trait just because
two or three codecs happen to share a concept — if it's not universal, it belongs
on the concrete type.

### Define your probe struct

```rust
use zencodec::decode::SourceEncodingDetails;

/// PNG-specific source encoding properties.
#[derive(Debug, Clone)]
pub struct PngProbe {
    pub color_type: ColorType,    // Grayscale, Rgb, Indexed, Rgba, ...
    pub bit_depth: u8,            // 1, 2, 4, 8, or 16
    pub palette_size: u16,        // 0 if not indexed
    pub interlaced: bool,
    pub compression_ratio: f32,
    // ... other codec-specific fields
}

impl PngProbe {
    /// Bits per pixel (PNG24=24, PNG32=32, PNG48=48, PNG64=64).
    pub fn bits_per_pixel(&self) -> u16 {
        self.color_type.channels() as u16 * self.bit_depth as u16
    }
}

impl SourceEncodingDetails for PngProbe {
    fn source_generic_quality(&self) -> Option<f32> {
        None // PNG is lossless
    }
    fn is_lossless(&self) -> bool {
        true
    }
}
```

For lossy codecs, map to the generic 0–100 scale:

```rust
impl SourceEncodingDetails for JpegProbe {
    fn source_generic_quality(&self) -> Option<f32> {
        self.quality_estimate // already 0-100 for IJG/mozjpeg
    }
    // is_lossless() defaults to false
}
```

### Attach to ImageInfo and DecodeOutput

**During probe** — if detection is cheap (header-only), attach to `ImageInfo`:

```rust
fn probe(&self, data: &[u8]) -> Result<ImageInfo, MyError> {
    let header = parse_header(data)?;
    let probe = PngProbe { /* ... */ };
    Ok(ImageInfo::new(header.width, header.height, ImageFormat::Png)
        .with_source_encoding_details(probe))
}
```

**During decode** — attach to `DecodeOutput` too (may have richer data):

```rust
fn decode(self) -> Result<DecodeOutput, MyError> {
    let pixels = do_decode(&self.data)?;
    let probe = PngProbe { /* ... */ };
    Ok(DecodeOutput::new(pixels, info)
        .with_source_encoding_details(probe))
}
```

If detection is cheap (header-only), populate it in both `probe()` and
`decode()`. If it requires deeper parsing, only populate it in `decode()`.
Callers who only probe will get whatever the codec can provide from headers.

## Source Colour Fields (`ImageInfo.source_color`)

The 2026 cross-codec audit (zencodec #11) found most decoders either left
`SourceColor` fields at their defaults or named the wrong `ColorAuthority`.
Two rules, both checked by the testkit:

### Name the authority the format spec assigns

`SourceColor::color_authority` decides which field
`SourceColor::to_color_context()` keeps and which it drops, so a wrong value
silently changes the colour of every downstream pixel (a HEIC that read only an
`nclx` box but left the `Icc` default lost its CICP and fell back to sRGB).
The rule per format is the testkit's `expected_color_authority` table:

| format | authority |
|---|---|
| PNG, JXL, HEIC, Radiance HDR | `Cicp` when you read a CICP, else `Icc` |
| AVIF | MIAF order — `Icc` when you read an ICC, else `Cicp` when you read a CICP, else `Icc` |
| JPEG, WebP, GIF, TIFF, BMP, ICO, PNM, Farbfeld, QOI, TGA, DNG, RAW, PDF | always `Icc` (embedded ICC or the sRGB assumption) |

Set it explicitly (`.with_color_authority(...)`) whenever you set `cicp`, and
never name `Cicp` without populating `cicp`. Run
`zencodec_testkit::check_source_color_authority(format, &info.source_color)`
on your own fixtures (an `nclx`-only file, an ICC-only file, both); the
`check_all` suite covers the mixes your encoder can produce.

### Fill the descriptive fields from the bitstream, not from constants

`bit_depth` and `channel_count` come from the header (PNG IHDR, JPEG SOF,
AV1 sequence header, TIFF `BitsPerSample`), even where the format only has one
answer today — a hardcoded `8` is right for WebP by accident and wrong the day
the container grows. `content_light_level` / `mastering_display` are populated
wherever the container carries them (PNG `cLLi`/`mDCv`, AVIF/HEIC `clli`/`mdcv`,
UltraHDR JPEG). Leave a field `None` when the format genuinely has no source
for it.

### `is_progressive` is a refinement order, not a decoder ability

Set `ImageInfo::is_progressive` only when the codestream is ordered so a
decoder can show a coarse version of the **whole** image before the last byte:
progressive JPEG (SOF2/6/10/14), Adam7 PNG, interlaced GIF, a JPEG XL frame
with more than one pass, a layered (`a1lx`) AVIF/HEIC item. Strips, tiles,
groups and row batches are spatial partitions — WebP, TIFF and the raster
formats are never progressive, however well the decoder streams them. The
full per-format table is on the field's rustdoc.

## Format Negotiation (Decode Side)

Return native output for an empty `preferred` list. For explicit format
requests, document whether your codec permits precision reduction. Use
`LosslessOnly` to restrict concrete destinations to compatible formats.

```rust
use zencodec::decode::{DecodeNegotiationPolicy, negotiate_pixel_format_from_source_with};
use zenpixels::{PixelFormat, SampleClaims};

fn choose(native: &PixelFormat, preferred: &[PixelFormat], available: &[PixelFormat]) -> PixelFormat {
    if preferred.is_empty() {
        return native.clone();
    }
    negotiate_pixel_format_from_source_with(
        native, preferred, available, SampleClaims::NONE,
        DecodeNegotiationPolicy::LosslessOnly,
    )
    .map_or_else(|| native.clone(), |selection| selection.spec.clone())
}
```

If a post-decode adapter supports a set of layouts and can retain the source
color, use `negotiate_decode_target` with those templates. Use the returned
format for conversion and keep native output on `None`. Verify that the
conversion is executable before committing to an output layout.

## Metadata Passthrough

Decoders embed metadata in `ImageInfo`:

```rust
let info = ImageInfo::new(w, h, ImageFormat::Jpeg)
    .with_icc_profile(icc_bytes.to_vec())
    .with_cicp(Cicp::SRGB)
    .with_orientation(Orientation::Rotate90);
```

Encoders receive metadata via `Metadata` on the job. Check policy flags before embedding:

```rust
fn encode(self, pixels: PixelSlice<'_>) -> Result<EncodeOutput, MyError> {
    if let Some(meta) = self.job.metadata {
        if self.job.policy.resolve_icc(true) {
            if let Some(icc) = &meta.icc_profile {
                embed_icc(icc);
            }
        }
    }
    // ...
}
```

## Colour on the Decoded Buffer (`ColorContext`)

Decoders SHOULD attach a `zenpixels::ColorContext` to every buffer they emit, so
the pixels are self-describing for any stage that sees only the buffer (a CMS, the
zenpixels-convert load-bearing reduction, a re-encoder). Adopted first by
zenavif; this section is the cross-codec convention (zencodec#25).

**Why the descriptor is not enough.** The pixel descriptor carries *enum-folded*
transfer/primaries — raw H.273 code points the enums don't model (BT.601 = 6,
SMPTE 240M = 7, …) are lost. `ColorContext.cicp` keeps the raw codes, and
`ColorContext.icc` carries the profile bytes. `ImageInfo.source_color` has both,
but it travels *beside* the buffer, so anything handed just the pixels has to
guess.

**Who carries which axis:**

| Carrier | Holds | Describes |
|---|---|---|
| `PixelDescriptor` (on the buffer, `Copy`) | folded transfer/primaries enums, range, depth | the current pixels, cheaply |
| `ColorContext` (on the buffer, `Arc`) | raw CICP + a class-valid ICC — the **authoritative** field only | the current pixels, for CMS |
| `ImageInfo.source_color` | raw CICP **and** ICC, authority flag, HDR envelope | the *source*, pre-negotiation, for provenance |

Consumers doing colour management read the buffer's context; consumers describing
provenance (or a re-encoder that needs the non-authoritative field the drop-dupe
context dropped) read `source_color`, which keeps both.

**Attach point.** After the output descriptor is final, before format
negotiation, so the reductions see it:

```rust
use zenpixels::ColorModel;

let mut ctx = info.source_color.to_color_context(); // authoritative field only
// Class gate: an ICC rides only a layout its device class describes.
if let Some(icc) = ctx
    .icc
    .take_if(|icc| zenpixels::icc::profile_color_space(icc) != Some(desc.color_model()))
{
    // Derive the profile's CICP (embedded cICP tag, then well-known identification)
    // and carry that alone; fall back to the signaled CICP.
    ctx.cicp = zenpixels::icc::extract_cicp(&icc)
        .or_else(|| zenpixels::icc::identify_common(&icc).and_then(|id| id.to_cicp()))
        .or(ctx.cicp)
        .or(info.source_color.cicp);
}
if ctx.icc.is_some() || ctx.cicp.is_some() {
    buf = buf.with_color_context(Arc::new(ctx));
}
```

(`zencodec-testkit::reference::class_gated_context` is this snippet, runnable.)

**The rules, ranked:**

1. **A class-matching profile rides as-is.** The ICC device class — header bytes
   16..20, `zenpixels::icc::profile_color_space` — must match the buffer's colour
   model: `RGB ` ↔ Rgb/Rgba/Bgr/Bgra, `GRAY` ↔ Gray/GrayAlpha, `CMYK` ↔ Cmyk.
   Crosswise pairing is invalid signaling (libpng rejects it).
2. **A derivable, class-mismatched profile → CICP-only context on the preferred
   layout.** Gray files carrying RGB-class profiles are common, and CICP is valid
   signaling for grayscale. Derive the profile's CICP (embedded `cICP` tag → 
   normalized-hash identification) and emit the gray layout with that alone —
   accurate colour, no RGB expansion, no class violation.
3. **An underivable, class-mismatched profile → keep a layout the profile
   describes.** Prefer choosing an output layout the profile describes over
   stripping the profile; a gray *preference* then resolves through the
   load-bearing reduction's ICC rules (gray-class swap when derivable, honest
   suppression otherwise). The class gate stays as defense-in-depth for codecs
   that cannot change layout.
4. **Derived/synthetic outputs carry a synthesized description, not the source's.**
   HDR reconstruction (linear f32) must not inherit an SDR profile; it *is*
   describable — source primaries, H.273 transfer 8 (linear), identity matrix,
   full range — so attach that CICP-only context. Inherit nothing that no longer
   describes the pixels; synthesize what does.
5. **Never attach an empty context.** `None` means "nothing known"; a context with
   neither field means "described as nothing" and confuses every consumer.
6. **Re-attach at every emission.** Streaming strips, per-batch scratch buffers,
   and owned frame copies are fresh slices — they are where a context silently
   dies. Compute it once, apply it on every `next_batch` / `render_next_frame`.
   (`AnimationFrame::to_owned_frame` carries it for you.)

`ImageInfo.source_color` stays the *source* description. After a gray collapse the
two legitimately differ (profile swapped or dropped on the buffer) — that is the
point.

**Testing.** `zencodec-testkit::check_color_context_consistency` (in `check_all`)
verifies class validity and that the one-shot, streaming, and animation
(borrowed + owned) paths carry identical contexts — the cheap way to catch both
the strip-drop bug and a probe-era vs frame-era CICP divergence.
`check_color_context_attached` (opt-in) is the strict positive direction: a
decoder that read colour back must attach it. Run it once your codec adopts the
convention.

## Dyn Dispatch: Free

You don't implement `DynEncoderConfig`, `DynEncodeJob`, etc. Blanket implementations generate the object-safe wrappers automatically from your generic trait impls. Once you implement `EncoderConfig`, your codec works with `&dyn DynEncoderConfig` — no extra code.

The only requirement: your `EncodeJob::Enc` type must implement `Encoder`, `EncodeJob::RowEnc` must implement `RowEncoder`, and `EncodeJob::AnimationFrameEnc` must implement `AnimationFrameEncoder` (which `Unsupported<MyError>` satisfies for omitted capabilities). Same pattern on the decode side.

## Animation Support

If your codec supports animation, implement `AnimationFrameEncoder` (encode) and `AnimationFrameDecoder` (decode) on real types instead of `Unsupported<MyError>`.

**Encode side:** Set `type AnimationFrameEnc = MyFrameEncoder` on your `EncodeJob`. The caller uses `EncodeJob::animation_frame_encoder()` to get it. Your `AnimationFrameEncoder` accepts frames via `push_frame(pixels, duration: FrameDuration, pulse)` (returning the quantized `FrameDuration` actually encoded), then `finish(pulse)` produces the final `EncodeOutput`.

**Decode side:** Set `type AnimationFrameDec = MyFrameDecoder` on your `DecodeJob`. It composites internally and yields full-canvas frames — the caller calls `render_next_frame(stop)` repeatedly until it returns `Ok(None)`. Each `AnimationFrame` carries composited pixel data, duration, and frame index.

Set `with_animation(true)` on your capabilities struct.

## Streaming Decode

If your codec can decode row-by-row (useful for progressive formats or memory-constrained environments), implement `StreamingDecode`:

```rust
impl StreamingDecode for MyStreamDecoder {
    type Error = MyError;

    fn next_batch(&mut self) -> Result<Option<(u32, PixelSlice<'_>)>, MyError> {
        // Return (y_offset, strip_pixels) or None when done.
        // Strip height is codec-determined.
    }

    fn info(&self) -> &ImageInfo { &self.info }
}
```

Set `with_streaming(true)` on your decode capabilities.

## Incremental Decode (sans-I/O)

A codec whose core can stop and resume between input chunks implements
`IncrementalDecode` and returns it from `DecodeJob::dyn_incremental_decoder`.
Drivers in `zencodec-io` then run it over slices, files, streams and async
sources. The decoder holds no input of its own: each `step` is offered bytes
the driver owns, and the decoder decodes them in place and reports how many it
took. Full rules: [range-decoding-contract.md](range-decoding-contract.md).

```rust
use zencodec::decode::{Event, IncrementalDecode, Input, Progress, Request, StepError};

impl IncrementalDecode for MyIncremental {
    type Error = MyError;

    fn step(&mut self, input: Input<'_>, sink: &mut dyn DecodeRowSink, stop: &dyn Stop)
        -> Result<Progress, StepError<MyError>>
    {
        stop.check()?;                                   // at least once per step
        // Only bytes starting where you stand are usable; ignore anything else.
        let here = if input.offset == self.pos { input.bytes } else { &[] };
        let at_end = input.offset == self.pos && input.reaches_end();

        if self.info.is_none() {
            if here.len() < HEADER_LEN {
                if at_end { return Err(StepError::Codec(MyError::Truncated)); }
                self.need = [Request::at_least(self.pos, HEADER_LEN)];
                return Ok(Progress::need(0));            // took nothing, asked for more
            }
            self.parse_header(here)?;                    // then sink.begin(w, h, desc)
            self.pos += HEADER_LEN as u64;
            return Ok(Progress::new(HEADER_LEN, Event::Metadata(MetadataUpdate::HeaderReady)));
        }
        if self.next_row == self.height {
            sink.finish().map_err(StepError::Sink)?;
            return Ok(Progress::new(0, Event::Done(self.output_info())));
        }
        // Decode as many whole strips as `here` guarantees, straight into the sink.
        // Otherwise ask for the contiguous span one strip can need at worst.
        // ...
    }

    fn requested(&self) -> &[Request] { &self.need }
    fn info(&self) -> Option<&ImageInfo> { self.info.as_ref() }
}

// In your DecodeJob:
fn dyn_incremental_decoder(self, preferred: &[PixelDescriptor])
    -> Result<Box<DynIncrementalDecoder>, BoxedError>
{
    Ok(zencodec::decode::erase_incremental(MyIncremental::new(self, preferred)?))
}
```

Rules that keep drivers simple and fast:

- **Ask for what one step needs in one piece.** `Request::AtLeast { offset,
  min_len }` with `min_len` = the largest span one unit of progress can need
  (QOI: one worst-case row, `width * 5`). Drivers then always offer at least
  that much, so you never buffer or stitch input. `Request::Range` names exact
  spans for random access; list every range you can at once so a driver
  fetches them in one round. `Request::Len` asks for the total length.
- **Take a prefix, report it.** `Progress::consumed` counts the bytes you
  decoded or copied, plus any bytes before them you skipped. You may take
  none; you may never need bytes you already consumed.
- **Progress or fail.** When the offered input satisfies one of your requests,
  take something or emit an event. Once `input.total_len` shows a request can
  never be met, return a codec error (truncated input), not another `Need`;
  drivers report a decoder that spins as a protocol violation.
- **Rows.** `sink.begin` once before the first rows, final rows once each
  through `provide_next_buffer` in increasing `y`, `sink.finish` before
  `Done`. Progressive passes go through `provide_pass_buffer` only when
  `sink.accepts_provisional()` was true at `begin`.
- **Termination is free.** `erase_incremental` wraps the decoder in `Fused`,
  which repeats `Done`, turns any step after an error into
  `StepError::Finished`, and checks `stop` before every step.
- **Keep hot kernels out of line.** A per-strip kernel inlined into a large
  `step` can lose its register allocation; measure against your one-shot
  path.

**A core that needs the whole file** can still serve every driver today:

```rust
fn dyn_incremental_decoder(self, preferred: &[PixelDescriptor])
    -> Result<Box<DynIncrementalDecoder>, BoxedError>
{
    Ok(zencodec::decode::erase_incremental(
        zencodec::helpers::WholeFileIncremental::new(self, preferred),
    ))
}
```

It reports the header as soon as your `probe` accepts a prefix and decodes
through your `push_decoder` once the input is complete. Rows only arrive at
the end, but async drivers hold no thread while the bytes arrive.

Declare `with_incremental(true)` and, if your decoder seeks,
`with_access_pattern(AccessPattern::RandomAccess)` (or `BoundedBacktrack`).
Straight-line container walks can be written as `async` code with
`zencodec-coroutine` instead of a hand-written state machine; it costs a copy
of the input and of each strip, so bulk pixel paths are better hand-written.
Worked examples: the testkit's reference codec
(`zencodec-testkit/src/reference.rs`) and zenbitmaps' QOI decoder.

### Pull-native cores: `push_decoder_from_source`

A library that reads with seeks (or that you cannot make resumable) binds the
input as a random-access source instead of a slice:

```rust
fn push_decoder_from_source(self, source: &mut dyn DynReadAt,
    sink: &mut dyn DecodeRowSink, preferred: &[PixelDescriptor])
    -> Result<OutputInfo, BoxedError>
```

Read exactly the ranges you need (`read_many_at` for several at once, so a
network source overlaps them) and write rows into the sink as `push_decoder`
does. Declare `with_seekable(true)`. Async drivers reach it through
`zencodec_io::tokio_io::pull_decode_on_thread`.

## Streaming Encode Output

`push_rows` + `finish` already lets a caller feed strips. If your encoder can
emit bytes before `finish`, also implement:

```rust
fn begin(&mut self, width: u32, height: u32, descriptor: PixelDescriptor)
    -> Result<OutputTiming, MyError>;   // declare the image; say when bytes arrive
fn pending_output(&self) -> &[u8];      // encoded bytes not yet handed out
fn consume_output(&mut self, n: usize); // the caller sent the first n
fn take_output(&mut self, into: &mut Vec<u8>); // hand them over (default copies)
```

Keep the output in a `zencodec::encode::OutputBuffer` and these three are
one line each (`out.pending()`, `out.consume(n)`, `out.take_into(into)`),
`finish` returns `out.into_remaining()`, and `out.total()` is the number to
check against `max_output_bytes`. Writers that need a `Vec<u8>` append
through `out.vec_mut()`.

`begin` comes before the first `push_rows` and declares the final size, so the
header can be written at once. Decide there, from the configuration, image and
metadata, whether this encode streams, and say so:

- `Ok(OutputTiming::streaming(lag_rows))`: write the header now and make each
  row's bytes pending once at most `lag_rows` later rows have arrived. Count
  everything that delays a row: the block height, a lookahead, an
  adaptive-quantization delay, the rows you buffer to fill a strip. An upper
  bound is fine; an understated lag fails the testkit.
- `Ok(OutputTiming::AT_FINISH)`: this configuration needs the whole image
  before it can write (optimized entropy tables, bottom-up row order, a size
  or index written before the data). Keep `pending_output` empty.
- `Err` with `UnsupportedOperation::RowLevelEncode` when this configuration
  cannot encode from rows at all, even though the codec declares `push_rows`.

Return an error if more or fewer rows than declared are pushed, if `begin`
follows rows or another `begin`, or if the layout changes. Validate the whole
declaration before storing any of it: a failed `begin` leaves the encoder as it
was. Refuse `encode`/`encode_from` after `begin`. Keep the lag below the image
height (report `AT_FINISH` when you would hold every row). Clamp
`consume_output(n)` to the pending length. Count bytes already handed out
toward `max_output_bytes`.

Never change the configuration to make an encode stream: a caller who asked
for progressive or optimized tables gets them, with `AT_FINISH`. You may choose
framing at `begin` that differs from `encode()` (zenpng writes one IDAT chunk
per strip instead of one for the image), as long as the pixels are the same;
a coder without row-aligned output claims a lag by flushing on a row schedule
fixed at `begin`. The bytes must not depend on draining: what the caller took
plus `finish`'s return equals an undrained run. If your codec has a
configuration that streams and one that does not, implement
`EncoderConfig::with_prefer_streaming` to select the streaming one when the
caller has not chosen explicitly. Without `begin`, behave as
before (patching the header at `finish` is fine; expose nothing from
`pending_output` until then). `finish` returns only the bytes not consumed.
Declare `with_push_rows(true)` and, if any configuration streams,
`with_streaming_output(true)`. `zencodec_io::EncoderSink` connects an
incremental decoder to your encoder.

`begin(0, h)` and `begin(w, 0)` answer as `encode()` of that size does:
accept both or refuse both.

### Animation

An animation encoder that can write frames as they arrive implements
`AnimationFrameEncoder::begin(width, height, descriptor, frame_count)` and
the same `pending_output` / `consume_output` / `take_output`, returning an
`AnimationOutputTiming` counted in frames. Write the header at `begin` and
each frame's bytes when you have committed it (GIF writes a frame when it
arrives; a shared palette holds frames until it is built; frame
differencing that picks a disposal from the next frame holds one). If your
format writes the frame count first, stream only when `frame_count` is
`Some`, and fail `finish` when a different number of frames arrived. A
format that writes the file size first (RIFF, ISOBMFF without a seekable
destination) reports `AT_FINISH`.

## Conformance

`zencodec_testkit::check_all(encoder_config, decoder_config)` runs, among the
rest, `check_incremental_contract` (chunked input against one-shot pixels,
row order, termination, cancellation, truncation) for decoders that declare
`incremental`, the seekable honesty check for `seekable`, and
`check_streaming_output_honesty` and `check_animation_streaming_output_honesty`
for encoders, in both directions. Those checks run the configuration you pass;
call them again with a configuration that streams if your default does not.

## Checklist

Before calling your implementation complete:

- [ ] `EncoderConfig` and `DecoderConfig` are `Clone + Send + Sync`
- [ ] Error type implements `From<UnsupportedOperation>`
- [ ] Capabilities accurately reflect what you support
- [ ] `resolved_target_fidelity()` reports honestly (promote → say `Lossless`; never claim a mode you don't declare)
- [ ] `supported_descriptors()` lists every format you handle without lossy conversion
- [ ] Unsupported paths return the correct `UnsupportedOperation` variant
- [ ] `probe()` only reads headers (mark `with_cheap_probe(true)` if so)
- [ ] `source_color.color_authority` follows the format table above; `bit_depth` /
      `channel_count` read from the header; `is_progressive` only for a refinement order
- [ ] `ResourceLimits` are checked before allocation
- [ ] Dyn dispatch works (test with `&dyn DynEncoderConfig` / `&dyn DynDecoderConfig`)
- [ ] `no_std` compatible (no `std` imports, `alloc` only)
- [ ] Incremental decoders: built with `erase_incremental`, ask with `min_len`,
      never buffer input they could decode in place, pass `check_incremental_contract`
- [ ] Streaming encoders: `begin` returns the `OutputTiming` this
      configuration delivers and writes the header when it streams;
      `check_streaming_output_honesty` passes with a streaming configuration
- [ ] Streaming animation encoders: `check_animation_streaming_output_honesty`
      passes with and without a declared frame count

## Reference Implementation

The PNM codec in `tests/pnm/mod.rs` implements the full pipeline in ~450 lines. It's the simplest possible codec — no compression, no metadata, no animation — but exercises every layer of the trait hierarchy including dyn dispatch.
