# <img src="https://raw.githubusercontent.com/imazen/zencodec/main/assets/icon.svg" width="32" height="32" align="absmiddle" alt=""> zencodec

<!-- crates.io:skip-start -->
[![CI](https://img.shields.io/github/actions/workflow/status/imazen/zencodec/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/imazen/zencodec/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/zencodec?style=flat-square)](https://crates.io/crates/zencodec)
[![docs.rs](https://img.shields.io/docsrs/zencodec/latest?style=flat-square)](https://docs.rs/zencodec/latest/zencodec/)
[![MSRV](https://img.shields.io/badge/MSRV-1.88-52525b?style=flat-square)](https://github.com/imazen/zencodec/blob/main/Cargo.toml)
[![crates.io dependents](https://img.shields.io/crates/dependents/zencodec?style=flat-square)](https://crates.io/crates/zencodec/reverse_dependencies)
[![crates.io downloads](https://img.shields.io/crates/d/zencodec?style=flat-square)](https://crates.io/crates/zencodec)
<!-- crates.io:skip-end -->

<a href="#license--support">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://www.imazen.io/badges/zencodec-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="https://www.imazen.io/badges/zencodec-light.svg">
    <img alt="Imazen-Supported zencodec spec plate" src="https://www.imazen.io/badges/zencodec.svg">
  </picture>
</a>

zencodec is the shared trait crate that defines the common API for all zen\* image codecs.

zencodec contains no pixel encoding or decoding logic — that lives in the individual codec crates. It keeps color, orientation, and codec-facing contracts always on: CICP/ICC emission policy (with profile identification and CICP helpers delegated to `zenpixels`), bounded classic-TIFF EXIF orientation reading/patching, lightweight `metadata_rewrite` plans, `GainMapInfo`/`DecodedGainMap` (backed by `zenpixels::GainMapMetadata`), and format detection via magic bytes. Full EXIF IFD tree parsing/filtering/serialization, XMP, and ISO 21496-1 wire parsing/serialization live strictly above `zencodec` in the optional `zenmeta` crate so apps only pay that binary weight when needed. `no_std` compatible (requires `alloc`), zero `libm`, `forbid(unsafe_code)`.

Import as `zencodec` — `zencodec::encode`, `zencodec::decode`, and the shared
types (metadata, limits, format detection, color emission) at the root.

[Visual guide](https://imazen.github.io/zencodec/) — consumer, adapter, and implementor journeys, with tested examples and an interactive transport lab. Explore the interactive [Type & Architecture Atlas](https://imazen.github.io/zencodec/atlas.html) to see how all 8 workspace crates and `zenpixels` nest together. [Guide source and checks](https://github.com/imazen/zencodec/blob/main/docs/SITE.md).

## zenpixels 0.6 and the unpublished zencodec 0.2 API

Import `PixelFormat`, `SampleLayout`, `PixelView`, `PixelViewMut`, `PixelBuf`,
`PixelRect`, and `GainMapMetadata` directly from `zenpixels`. A `PixelFormat`
describes both memory layout and current color. A decoded owner also carries
source provenance through `DecodeOutput::buffer()`. Borrow with
`PixelBuf::as_view()`. Use `PixelBuf::from_bytes` when adopting byte storage
and propagate the constructor error. Advertise supported formats in an explicit
static slice via `supported_pixel_formats()`.

Native frame adapters share stack-allocated `PlanarLayout`, `PlanarView`, and
`PlaneBuf` directly from `zenpixels 0.6` (re-exported through `zencodec::plane`),
keeping chroma siting, code placement, float value mapping, and accounted plane
owners with zero translation glue in `zencodec-render`. Simple still-only codecs
can implement [`zencodec::advanced::StillEncoder`] /
[`zencodec::advanced::StillDecoder`] with [`StillEncoderConfig`] /
[`StillDecoderConfig`] instead of writing the three-layer trait stack by hand.
The workspace keeps its exact 8 crates (`zencodec`, `zencodec-io`,
`zencodec-coroutine`, `zencodec-media`, `zencodec-render`, optional `zenmeta`,
`zencodec-testkit`, `zencodec-media-testkit`) with zero new crates added.

Borrow packed or primary-planar strips with `StreamingDecode::next_strip()`,
then pass them to `RowEncoder::push_strip()`. Packed-only codecs inherit a
`push_rows()` fallback; native planar input requires an explicit implementation.
`DecoderStrips` adapts a decoder and its negotiated `RasterInfo` to
`zenpixels::StripSource`. Async writers borrow `pending_output()` across the
write and call `consume_output(n)` after completion. See
[the native strip contract](https://github.com/imazen/zencodec/blob/main/docs/native-strip-streaming.md).

### Complete strip forwarding

This function uses the unpublished 0.2 traits. Supply the decoder's negotiated
format and an encode job configured for its native color/sampling. It declares
geometry, starts the row encoder, forwards borrowed strips, drains output and
writes the finish tail:

```rust
use std::{error::Error, io::Write};
use zencodec::decode::StreamingDecode;
use zencodec::encode::{EncodeDeclaration, EncodeJob, RowEncoder};
use zenpixels::PixelFormat;

fn forward_strips<D: StreamingDecode, J: EncodeJob, W: Write>(
    decoder: &mut D,
    job: J,
    negotiated_format: PixelFormat,
    writer: &mut W,
) -> Result<(), Box<dyn Error>> {
    fn drain<E: RowEncoder, W: Write>(encoder: &mut E, writer: &mut W)
        -> Result<(), std::io::Error>
    {
        let pending = encoder.pending_output();
        let n = pending.len();
        writer.write_all(pending)?;
        encoder.consume_output(n);
        Ok(())
    }

    let declaration = EncodeDeclaration::new(
        decoder.info().width,
        decoder.info().height,
        negotiated_format,
    );
    let mut encoder = job.row_encoder(&declaration)?;
    if !encoder.plan().timing.streams() {
        return Err("this forwarder requires streaming encoder output".into());
    }
    drain(&mut encoder, writer)?; // the header can already be pending
    while let Some(entry) = decoder.next_strip()? {
        encoder.push_strip(entry.strip)?;
        drain(&mut encoder, writer)?;
    }
    let finished = encoder.finish_output()?;
    if !finished.patches.is_empty() {
        return Err("forward-only output cannot apply finish patches".into());
    }
    writer.write_all(finished.tail.data())?;
    Ok(())
}
```

For unknown HTTP Content-Length, `Input::new(offset, bytes)` remains open-ended;
after body EOF, send any remaining bytes with `with_total_len(total_received)`,
or an empty input at that final offset, and drive through `Event::Done`.
`IncrementalDecode` has no `eof()` method. `EncoderSink` starts at `begin`, before
native subsampling is visible: preconfigure matching sampling or use a custom
sink that stores the declaration and starts lazily on its first planar strip.
See [EOF and planar startup details](https://github.com/imazen/zencodec/blob/main/docs/native-strip-streaming.md).

## Quick start

This checkout prepares the unpublished 0.2 API. The examples below use that
API, including Pulse. Use the repository's pinned example workspaces while the
paired codec and zenpixels releases are being qualified; their root manifests
keep one copy of the shared types. For the published API, see
[the 0.1.26 documentation](https://docs.rs/zencodec/0.1.26/zencodec/).

[Current generated reference](https://imazen.github.io/zencodec/reference.html)
and [code-first examples](https://imazen.github.io/zencodec/code.html) show the
repository signatures. [Release gates](https://github.com/imazen/zencodec/blob/main/docs/release-candidate.md) distinguish
qualified paths from remaining integration work.

zencodec defines the traits; a concrete codec crate (here `zenjpeg`) supplies the
pixels. The three-layer `Config → Job → Encoder/Decoder` shape is identical across
every zen\* codec, so swapping `zenjpeg` for `zenwebp`, `zengif`, `zenavif`, …
changes only the config type:

```rust,ignore
use std::borrow::Cow;
use zenjpeg::{JpegEncoderConfig, JpegDecoderConfig};
use zencodec::encode::{EncoderConfig, EncodeJob, Encoder, Fidelity};
use zencodec::decode::{DecoderConfig, DecodeJob, Decode};

// Encode. `with_fidelity` is the codec-agnostic quality dial: `Fidelity::Lossless`,
// perceptual targets (`Fidelity::ssim2`, `butteraugli`, `zensim_a`/`zensim_b`), or
// `Fidelity::codec_quality(q)`. Read back what the codec resolved via
// `resolved_target_fidelity()`.
let config = JpegEncoderConfig::new().with_fidelity(Fidelity::codec_quality(85.0));
// `pixels` is a zenpixels::PixelBuf from your pipeline.
let output = config.job().encoder()?.encode(pixels.as_view())?;
let jpeg_bytes = output.into_vec();

// Decode
let config = JpegDecoderConfig::new();
let decoded = config.job().decoder(Cow::Borrowed(&jpeg_bytes), &[])?.decode()?;
let pixels = decoded.into_buffer();
```

For untrusted input, attach a resource limit and a cancellation token to the
**job** — see [Untrusted input](#untrusted-input-limits-cancellation-errors) below.

### One-shots

When default job settings are fine, each config trait ships one-shot
conveniences — `EncoderConfig::encode`, `DecoderConfig::decode` / `probe`:

```rust,ignore
let jpeg = JpegEncoderConfig::new()
    .with_fidelity(Fidelity::codec_quality(85.0))
    .encode(pixels)?;
let info = JpegDecoderConfig::new().probe(jpeg.data())?;   // header only
let image = JpegDecoderConfig::new().decode(jpeg.data())?; // full decode
```

`use zencodec::prelude::*;` brings every encode/decode trait into scope in one
line.

### Multi-codec: `CodecSet`

To handle several formats behind one handle, register configs in a
[`CodecSet`]: each decoder announces its own formats, magic-byte detection
derives from what's registered (in the curated priority order — AVIF before
HEIC, DNG before TIFF), and encoding is keyed by `ImageFormat`. The set is
`Send + Sync` with `&self` operations, so build it once — in a
`LazyLock`/`OnceLock` static or an `Arc` — and share it app-wide:

```rust,ignore
use std::sync::LazyLock;
use zencodec::encode::{EncoderConfig, Fidelity};
use zencodec::{CodecSet, ImageFormat, ResourceLimits};

static CODECS: LazyLock<CodecSet> = LazyLock::new(|| {
    CodecSet::new()
        .with_limits(ResourceLimits::for_untrusted_input())
        .with_decoder(zenjpeg::JpegDecoderConfig::new())
        .with_decoder(zenpng::PngDecoderConfig::new())
        .with_encoder(
            zenjpeg::JpegEncoderConfig::new()
                .with_fidelity(Fidelity::codec_quality(85.0)),
        )
});

let image = CODECS.decode(&bytes)?;                            // detect → decode
let jpeg  = CODECS.encode(ImageFormat::Jpeg, image.pixels())?; // format-keyed
```

Limits, stop tokens, and policies set on the set are stamped onto every job it
creates; `decode_job` / `encode_job` expose the underlying job for
per-operation control (decode hints, metadata, animation). Per-call quality
goes through `encode_with(format, Fidelity, pixels)`, which clones the
registered template.

[`CodecSet`]: https://docs.rs/zencodec/latest/zencodec/struct.CodecSet.html

## Crates in the zen\* family

| Crate | Format | Repo |
|-------|--------|------|
| `zenjpeg` | JPEG | [imazen/zenjpeg](https://github.com/imazen/zenjpeg) |
| `zenwebp` | WebP | [imazen/zenwebp](https://github.com/imazen/zenwebp) |
| `zenpng` | PNG | [imazen/zenpng](https://github.com/imazen/zenpng) |
| `zengif` | GIF | [imazen/zengif](https://github.com/imazen/zengif) |
| `zenavif` | AVIF | [imazen/zenavif](https://github.com/imazen/zenavif) |
| `zenjxl` | JPEG XL | [imazen/zenjxl](https://github.com/imazen/zenjxl) |
| `zenbitmaps` | PNM/BMP/Farbfeld | [imazen/zenbitmaps](https://github.com/imazen/zenbitmaps) |
| `heic` | HEIC/HEIF | [imazen/heic](https://github.com/imazen/heic) |
| `zentiff` | TIFF (experimental) | [imazen/zentiff](https://github.com/imazen/zentiff) |
| `zenpdf` | PDF (experimental) | [imazen/zenpdf](https://github.com/imazen/zenpdf) |

## Architecture

Every codec follows a three-layer pattern:

```text
Config     →  reusable, Clone + Send + Sync, 'static — consumed by job()
Job        →  per-operation, owns config + stop token + limits + metadata
Executor   →  borrows pixel data or file bytes, consumes self to produce output
```

```text
ENCODE:  EncoderConfig → EncodeJob → Encoder (one-shot) / RowEncoder (streaming) / AnimationFrameEncoder
DECODE:  DecoderConfig → DecodeJob<'a> → Decode / StreamingDecode / AnimationFrameDecoder
```

Config lives in a struct and gets shared across threads. A web server keeps one `JpegEncoderConfig` at quality 85 for all requests and clones it per-request. Calling `job()` consumes the config — clone first if you need it again. Job owns its config, cancellation token, resource limits, and metadata. Executor borrows pixels or bytes and consumes itself to produce output.

Each layer also has object-safe `Dyn*` variants for codec-agnostic dispatch:

```text
DynEncoderConfig → DynEncodeJob → DynEncoder / DynRowEncoder / DynAnimationFrameEncoder
DynDecoderConfig → DynDecodeJob → DynDecoder / DynStreamingDecoder / DynAnimationFrameDecoder
```

Blanket impls generate the dyn API automatically — codec authors implement the generic traits and get dyn dispatch for free.

## Untrusted input: limits, cancellation, errors

Attach `ResourceLimits` and a `SharedPulse` to the **job** with
`.with_limits(limits).with_pulse(pulse)`. The job retains its operation controls;
the shared codec configuration stays unchanged. Pulse carries cancellation,
progress and phase planning. Calls that only borrow the control accept
`Option<&dyn Pulse>`: pass `None` unless you want additional per-call control.
`None` never disables a job’s retained cancellation or mandatory limits. Jobs
that retain controls use `SharedPulse`.

### Constructing `ResourceLimits`

`ResourceLimits` is a plain struct with `pub` `Option<_>` fields — build it three ways:

```rust,ignore
use zencodec::ResourceLimits;

// 1. Server preset. `for_untrusted_input()` fills generous-but-bounded caps:
//    max_pixels 120 MP/frame, max_total_pixels 200 MP (all frames),
//    max_width/max_height 16384 each, max_memory_bytes 1 GiB,
//    max_input_bytes 256 MiB, max_frames 65 536, max_animation_ms 1 hour.
//    (`Default`/`none()` is the OPPOSITE — every field `None`, i.e. UNLIMITED;
//    use that only for trusted input.) Tighten any field with a `with_*` builder:
let limits = ResourceLimits::for_untrusted_input()
    .with_max_pixels(4_000_000)          // 4 MP cap for a thumbnail service
    .with_max_memory(256 * 1024 * 1024); // 256 MiB

// 2. From scratch off the unlimited default, set only what you need:
let limits = ResourceLimits::none()
    .with_max_pixels(16_000_000)         // pixels = width × height (per frame)
    .with_max_input_bytes(8 * 1024 * 1024); // bytes of encoded input (decode)

// 3. Direct field set (every field is public):
let mut limits = ResourceLimits::default();
limits.max_width = Some(8192);           // pixels
limits.max_height = Some(8192);          // pixels
```

Units: `max_pixels` / `max_total_pixels` are pixel counts (`width × height`,
the latter ×`frame_count`); `max_width` / `max_height` are pixels; `max_memory_bytes`,
`max_input_bytes`, `max_output_bytes` are bytes; `max_frames` a count;
`max_animation_ms` milliseconds. A `None` field means that dimension is unchecked.

`ResourceLimits` also carries an allocation-fallibility *preference*,
`prefer_fallible_allocations` (an `AllocPreference`: `CodecDefault` / `Fallible` /
`Infallible`). `CodecDefault` (the default) lets each codec choose — decoders favour the
fallible `try_reserve` path on untrusted input, encoders the faster infallible `vec!`;
`for_untrusted_input()` presets `Fallible`. Override with
`.with_prefer_fallible_allocations(AllocPreference::Fallible)`.

### Start with cancellation, then add progress

An existing cancellation source can participate through `StopOnly`. This example
uses [`almost-enough`](https://crates.io/crates/almost-enough); keep the stopper to
signal cancellation and give the job the owned pulse. A reporting pulse can later
replace this adapter without changing the job call.

```rust,ignore
use zencodec::{SharedPulse, StopToken, how_far::StopOnly};

let stopper = almost_enough::Stopper::new();
let pulse = SharedPulse::new(StopOnly::new(StopToken::new(stopper.clone())));

// Fire from a deadline / client-disconnect watcher — `cancel()` signals every clone:
std::thread::spawn({
    let stopper = stopper.clone();
    move || { /* on timeout or disconnect: */ stopper.cancel(); }
});
// Use SharedPulse::default() for an owned no-op, or &zencodec::NoPulse for a call.
```

### End-to-end: decode with limits and Pulse

`.with_limits()` and `.with_pulse()` chain onto the job before creating the
decoder. A header probe lets the caller reject reported dimensions early; it does
not establish complete metadata or a whole-operation memory bound. Attach the
same controls to the probe and the decode:

```rust,ignore
use std::borrow::Cow;
use zencodec::{ResourceLimits, SharedPulse, StopToken, how_far::StopOnly};
use zencodec::decode::{DecoderConfig, DecodeJob, Decode};

let limits = ResourceLimits::for_untrusted_input().with_max_memory(256 * 1024 * 1024);
let stopper = almost_enough::Stopper::new();
let pulse = SharedPulse::new(StopOnly::new(StopToken::new(stopper.clone())));

// 1. Reject reported dimensions before requesting decoded pixels.
let info = config.clone().job()
    .with_limits(limits)
    .with_pulse(pulse.clone())
    .probe(bytes)?;
limits.check_image_info(&info)?; // -> Err(LimitExceeded) if too big

// 2. Attach BOTH to the job, then decode. Order is free; `decoder()` consumes the job.
let decoded = config.job()
    .with_limits(limits)
    .with_pulse(pulse)
    .decoder(Cow::Borrowed(bytes), &[])? // &[] = native pixel format
    .decode()?;
let pixels = decoded.into_buffer();
```

Cancellation remains cooperative: check the selected codec's qualified behavior
and checkpoint granularity. Pulse retention alone does not establish progress
reporting or a deadline bound. `check_image_info` checks reported facts, and
`max_memory_bytes` requires codec enforcement; neither bounds arbitrary native,
source or caller allocations. Checked operation policies refuse an unknown
workspace bound when a hard bound is required. See [the Pulse migration](https://github.com/imazen/zencodec/blob/main/docs/pulse-migration.md)
and [row-driver admission](https://github.com/imazen/zencodec/blob/main/docs/row-replay-driver.md).

### Classifying a codec's error for an HTTP response

A codec surfaces errors one of two ways; both let you route on a coarse
`ErrorCategory` instead of naming the concrete enum:

- **Native enum + `CategorizedError`.** The codec keeps its own error type and
  maps every variant to one category. `e.category()` classifies it on the typed
  path, and a located `whereat::At<E>` keeps the inner error's category (the impl
  forwards through `At`).
- **The shared `CodecError` envelope.** The codec sets `type Error =
  whereat::At<CodecError>`. Because that is a single *concrete* type, the category
  — and the originating **codec name** (`"zenjpeg"`, so you can tell codecs apart)
  — survive **type erasure**: after dyn dispatch hands back a `Box<dyn Error>` — or
  you map into `anyhow` — `e.error_category()` / `e.codec_error()` recover them by
  downcast (`None` only when the error isn't from a zen codec). A native enum can't
  be recovered once erased — the erased value is a `dyn Error`, not a
  `dyn CategorizedError` — so the envelope is what a codec-agnostic pipeline reaches
  for. `CodecError` can also be used with no detail at all
  (`CodecError::new(Some("zenpng"), ErrorCategory::Image(ImageError::Malformed))`) by a codec that
  has no error enum of its own. `At` is re-exported
  (`zencodec::At<zencodec::CodecError>`), so adopting it needs no direct `whereat`
  dependency.

```rust,ignore
use zencodec::enough::StopReason;
use zencodec::errors::{
    CategorizedError, ImageError, InvalidKind, RequestError, ResourceError,
};
use zencodec::{CodecErrorExt, ErrorCategory};

// Typed path shown here via `category()`; on a `Box<dyn Error>` from dyn dispatch
// use `e.error_category()` and match `Some(..)` / `None` instead. The origin-first
// shape lets you route on the outer arm (`Image` / `Request` / `Resource` /
// `Stopped`) and only destructure when a sub-kind changes the answer.
let http = match config.job().with_pulse(pulse).decoder(Cow::Borrowed(bytes), &[]) {
    Ok(_decoder) => { /* _decoder.decode()? */ 200 }
    Err(e) => match e.category() {
        // Stopped through the operation pulse.
        ErrorCategory::Stopped(StopReason::Cancelled) => 499, // client went away
        ErrorCategory::Stopped(StopReason::TimedOut)  => 504,
        // A configured resource cap was hit.
        ErrorCategory::Resource(ResourceError::Limits(_)) => 413,
        // "Can't process this" — the bytes need a different codec, or the request
        // asked for an op / pixel format / CMS transform this codec doesn't do.
        ErrorCategory::Image(ImageError::Unsupported(_))
        | ErrorCategory::Request(RequestError::Unsupported(_))
        | ErrorCategory::Request(RequestError::CmsRequired) => 415,
        // Valid input, but a policy declined it — Decode vs Encode only matters
        // if you want to word the message differently; both are 422 here.
        ErrorCategory::Policy(_) => 422,
        // Bad client-supplied bytes (malformed / truncated), or a bad request.
        ErrorCategory::Image(_) => 400,
        ErrorCategory::Request(RequestError::Invalid(
            InvalidKind::Parameters | InvalidKind::Buffer,
        )) => 400,
        // Server-side: API misuse (out-of-sequence call), OOM, I/O, or a bug.
        // `Internal(Bug)` vs `Internal(Dependency)` both still read as 500 for
        // HTTP purposes; the split pays off in telemetry, not routing.
        ErrorCategory::Request(RequestError::Invalid(InvalidKind::State))
        | ErrorCategory::Resource(ResourceError::OutOfMemory)
        | ErrorCategory::Io(_)
        | ErrorCategory::Internal(_) => 500,
        _ => 500, // ErrorCategory is #[non_exhaustive]
    },
};
```

`ErrorCategory` is the coarse routing axis (it's `Copy`, and
`ResourceError::Limits(LimitKind)` even tells you *which* cap). When you need more
detail than the category, the typed extractors on `CodecErrorExt` recover the
cause from the `source()` chain — `e.limit_exceeded()` for the exact limit values,
`e.unsupported_operation()` for which operation, or `e.find_cause::<T>()` for a
codec-specific type. `category()` is available once a codec implements
`CategorizedError`; the zencodec cause types (`LimitExceeded`,
`UnsupportedOperation`, `enough::StopReason`) implement it, so a codec's mapping
is usually a one-line delegation per variant. `CodecErrorExt::error_category()`
is the same answer recovered through erasure — it works on any `Box<dyn Error>`
holding a `CodecError` (bare or `At`-wrapped), so the routing survives dyn
dispatch and `anyhow`.

## Controlling decode parallelism

Zen codecs parallelize with [rayon](https://docs.rs/rayon)'s **ambient** pool. The
responsibility splits cleanly: the *codec* chooses sequential vs parallel
(`ResourceLimits::threading` → `ThreadingPolicy::{Sequential, Parallel}`); the
*caller* chooses the thread **count** by sizing a pool and running the decode
inside `rayon::ThreadPool::install` — you don't ask the codec to cap threads from
the inside.

`DynDecoder` (one-shot) is intentionally **not `Send`** — it may borrow your input
zero-copy. That is *not* an obstacle to capping threads: `decode()` returns an
owned, `Send` `DecodeOutput`, so construct **and** consume the decoder *inside*
the closure and only the result crosses back out. The codec's internal rayon work
then runs on your sized pool:

```rust
use std::borrow::Cow;
use rayon::ThreadPoolBuilder;
use zencodec::decode::{DecodeOutput, DynDecoderConfig};

# fn decode_in_pool(config: &dyn DynDecoderConfig, bytes: &[u8]) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
let pool = ThreadPoolBuilder::new().num_threads(2).build()?;
let out: DecodeOutput = pool.install(|| {
    config.dyn_job()
        .into_decoder(Cow::Borrowed(&bytes), &[])?   // Box<dyn DynDecoder> — not Send, but local
        .decode()                                     // -> DecodeOutput (Send), consumes the decoder
})?;
// the non-Send decoder lived and died on a pool worker; only owned pixels came back
# Ok(())
# }
```

Run **many** decodes under one capped pool the same way:
`pool.install(|| inputs.par_iter().map(decode_one).collect())`, each decoder built
inside its own task. Need a **live decoder on another thread** (not just
thread-capping)? Use the **streaming** path: `DynStreamingDecoder` *is* `Send` by
contract (it owns/copies its data), so it can move across a thread boundary —
one-shot trades that for zero-copy borrowing.

**Exception — native-threaded codecs.** AV1 (`rav1d` / `zenrav1e` / AVIF) spawns
OS threads, not rayon, so `install()` has no effect on them; cap those with
codec-specific config (e.g. `AvifEncoderConfig::with_threads(4)`). See
[`ThreadingPolicy`](https://docs.rs/zencodec/latest/zencodec/enum.ThreadingPolicy.html)
for the full model.

> These patterns are exercised end-to-end in `zencodec-testkit/tests/decode_parallelism.rs`.

## Decoding as bytes arrive, and streaming transcode

A codec that implements `IncrementalDecode` performs no I/O: whoever holds the
bytes offers them to `step`, the decoder decodes them in place, writes rows
straight into a `DecodeRowSink`, and says what it needs next (`AtLeast` a span
from an offset, an exact `Range`, or the total `Len`). The same decoder runs
over a file, an HTTP body, an object store with range requests, an FFI host
that pushes buffers, or a single-threaded WASM loop, and starts emitting rows
before the input is complete. Pull-native codecs bind to a random-access
source instead (`DecodeJob::push_decoder_from_source`). A codec whose core
needs the complete file still serves every driver through
`helpers::WholeFileIncremental`: it reports the header as soon as a prefix
probes and writes its rows once the input is complete, with pixels identical
to its push path. zenbitmaps decodes rows as bytes arrive; codecs built on
`WholeFileIncremental` emit rows only at the end.

`EncodeJob::row_encoder(&EncodeDeclaration)` declares the image geometry, pixel
format, color space, and destination access up front and returns a started
[`RowEncoder`] whose committed `plan()` reports its `OutputTiming` (whether this
configuration hands out encoded bytes through `pending_output` as rows arrive,
and how many rows it holds back). A streaming decode-to-encode transcode holds
one strip and a bounded window rather than two whole images. JPEG with fixed
Huffman tables, PNM, QOI and IMIJ row groups stream; optimized-table JPEG and
bottom-up BMP answer `AT_FINISH`. Codecs that only implement one-shot `Encoder`
still plug into any row-push pipeline via `BufferedRowEncoder` /
`EncodeJob::buffered_row_encoder` / `CodecSet::row_start_or_buffered` (which
honestly report `OutputTiming::AT_FINISH`).

The loops live outside this crate, in the workspace's
[`zencodec-io`](https://github.com/imazen/zencodec/tree/main/zencodec-io):
`drive_from_slice`, `drive_from_read_at` (batched range reads),
`pump_read_to_sink` (`std::io::Read`), and under its `tokio` feature
`decode_async` / `transcode_async`, which keep the decoder in the task and run
decode batches on a thread pool so no thread waits on the network.
[`zencodec-coroutine`](https://github.com/imazen/zencodec/tree/main/zencodec-coroutine)
lets a container walk be written as straight-line `async` code behind the same
contract. Capabilities: `DecodeCapabilities::{incremental, seekable,
access_pattern}`. Rules, drivers, decisions and measurements:
[docs/range-decoding-contract.md](https://github.com/imazen/zencodec/blob/main/docs/range-decoding-contract.md).

## Encode fidelity

`EncoderConfig::with_fidelity` is the codec-agnostic way to ask for a quality
level — infallible and best-effort: the codec does what it can and substitutes
the rest.

```rust
use zencodec::encode::{EncoderConfig, Fidelity};

# fn choose_fidelity(my_encoder_config: impl EncoderConfig) {
let cfg = my_encoder_config
    .with_fidelity(Fidelity::Lossless);              // mathematically exact
//  .with_fidelity(Fidelity::ssim2(90.0))            // aim at SSIMULACRA2 ~= 90
//  .with_fidelity(Fidelity::butteraugli(1.0))       // aim at butteraugli max-norm ~= 1.0
//  .with_fidelity(Fidelity::zensim_b(90.0))         // aim at zensim (ZensimProfile::B) ~= 90
//  .with_fidelity(Fidelity::codec_quality(85.0));   // the codec's own native dial
# }
```

`Fidelity` is either `Lossless` or `Lossy(LossyTarget)`, where a `LossyTarget` is:

- **`ApproxSsim2(score)`** — a one-shot SSIMULACRA2 target (a real cross-codec metric).
- **`ApproxButteraugli(distance)`** — a one-shot butteraugli max-norm distance.
- **`ApproxZensimB(score)`** — a one-shot zensim target, pinned to `ZensimProfile::B`.
- **`CodecSpecificQuality(q)`** — the codec's own native quality scale (meaning differs per codec).

These are **blind, single-pass**: the target maps to a native dial in one encode,
no re-encode loop. Read back what the codec resolved to with
`resolved_target_fidelity() -> Option<Fidelity>`.

> A `LosslessMode` container variant (lossless coding within a loss budget — the
> screen-content path) remains designed but deferred; see the reserved blocks in
> `src/fidelity.rs` and [imazen/zencodec#104](https://github.com/imazen/zencodec/issues/104).
>
> `EncoderConfig::try_with_fidelity` is available for checked configuration target
> selection. It does not guarantee a measured metric score or pixel losslessness.

## Key Design Decisions

**Color management is not the codec's job.** Decoders return native pixels with ICC/CICP metadata. Encoders accept pixels as-is and embed the provided metadata. The caller handles CMS transforms.

**Format negotiation over conversion.** Decoders take a ranked `&[PixelFormat]` preference list and pick the first they can produce without lossy conversion. Pass `&[]` for native format.

**Capabilities over try/catch.** Codecs declare their capabilities as const `EncodeCapabilities` / `DecodeCapabilities` structs. Check before calling instead of catching `UnsupportedOperation` errors.

**Pixel types from `zenpixels`.** All pixel interchange types (`PixelView`, `PixelBuf`, `PixelFormat`, etc.) are defined in the `zenpixels` crate. All zen\* crates depend on `zenpixels` directly.

## Metadata Retention

Re-encode and recompress pipelines need to decide what metadata survives. Core `zencodec` carries `Metadata`, `MetadataPolicy`, `ExifPolicy`, always-on classic-TIFF orientation reading/patching, and `metadata_rewrite` plans. When you need tag-level EXIF tree filtering, serialization, or rights stamping, opt into the companion `zenmeta` crate (`zenmeta::metadata::filter` and `zenmeta::exif::Exif`):

```rust,ignore
use zencodec::advanced::MetadataFields;
use zencodec::exif::{ExifPolicy, Retention};
use zencodec::{IccRetention, MetadataPolicy};
use zenmeta::metadata;

// Decode → filter → re-encode. `Web` (recommended for publishing) keeps the ICC profile
// (unless a redundant sRGB), EXIF orientation + rights, and CICP/HDR color
// signaling — and strips GPS, timestamps, camera info, thumbnail, and XMP.
let kept = metadata::filter(&decoded_meta, &MetadataPolicy::Web);

// Presets: PreserveExact (keep all, incl. duplicate sRGB), Preserve (drop dup
// sRGB), Web, ColorAndRotation (only what places pixels), Custom.
let minimal = metadata::filter(&decoded_meta, &MetadataPolicy::ColorAndRotation);

// Per-field control — drop only the thumbnail, keep everything else:
let policy = MetadataPolicy::Custom(
    MetadataFields::KEEP_ALL.with_exif(ExifPolicy::KEEP_ALL.with_thumbnail(Retention::Discard)),
);
let no_thumb = metadata::filter(&decoded_meta, &policy);
```

`MetadataFields` encapsulates EXIF in an `ExifPolicy` with twelve keep/discard categories — `orientation`, `rights`, `thumbnail`, `gps`, `datetimes`, `time_offsets`, `camera`, `device_ids`, `camera_owner`, `image_unique_id`, `color`, `other` — and ICC retention through `IccRetention`. EXIF passes through byte-unchanged when no category is dropped and its orientation agrees with `Metadata::orientation`; filtering may otherwise rewrite it, including reconciling orientation. CICP/HDR are color *signaling* (dropping them changes displayed pixels), so the presets keep them; a `Custom` policy can drop them. The structured parser/editor lives in optional [`zenmeta::exif::Exif`](https://docs.rs/zenmeta) (`parse` → `filtered`/edit → `to_bytes`) for direct EXIF work — including setting Copyright/Artist (`set_copyright` / `set_artist`, with a `TextEncoding` choice of Exif 2.x ASCII or Exif 3.0 UTF-8) and Orientation (`set_orientation`, insert-or-replace).

**Choose metadata retention explicitly.** Use the checked setter when the
encoder must honor the policy-filtered record:

```rust,ignore
let job = config.job().try_with_metadata_policy(meta, MetadataPolicy::Web)?;
let encoded = job.encoder()?.encode(pixels)?;
```

Unsupported retention returns an error. If acceptance depends on later pixels or
color configuration, the codec must validate those conditions before affected
output. Use `job.try_set_metadata_policy(meta, policy)?` to retain the job after refusal.
The default implementation refuses, including an empty clearing request.

`Web` drops XMP and disallowed EXIF fields while retaining attribution,
orientation and color signaling. Attribution can contain names or contact
details; retained ICC bytes are opaque. This is not a guarantee that a whole
container contains no PII. `ColorAndRotation` removes attribution but retains
color signaling. `PreserveExact` requires the filtered record to survive, subject
to the documented orientation reconciliation.

For raw, policy-unchecked embedding, `with_unfiltered_metadata` /
`set_unfiltered_metadata` bypass policy checks; prefer `try_with_metadata_policy` /
`try_set_metadata_policy` whenever PII stripping or required retention matters.
The checked setter does not certify unreported or opaque data as PII-free. See
[metadata/transcoding policy](https://github.com/imazen/zencodec/blob/main/docs/policy-transcoding.md).

To **stamp** rights in one line — `zenmeta::metadata::with_copyright(Metadata::none(), "© 2026 You")` builds (or merges into) the EXIF blob (ASCII); or build it directly with `zenmeta::exif::Exif::new(TextEncoding::Ascii).set_copyright(…)` → `to_bytes()` — `Exif::new` requires the Exif 2.x-vs-3.0 field-type choice (type 129 is read by almost nothing, so it's never a silent default).

Metadata retention, color emission, and orientation are the three *correctness* signals an encode has to get right; [docs/correctness-model.md](https://github.com/imazen/zencodec/blob/main/docs/correctness-model.md) describes how the framework resolves each one before the codec runs so a codec can't quietly clobber it. The [`zencodec-testkit`](https://github.com/imazen/zencodec/tree/main/zencodec-testkit) crate verifies a codec honors that contract — `check_metadata_no_leak` re-parses the embedded EXIF to prove a policy's drops actually happened, and `check_cross_path_pixel_equivalence` diffs every feeding mode.

## Color Emission

Pass the source provenance, current pixel interpretation and target capabilities
to the color resolver before creating an output header.

```rust,ignore
use zencodec::color::resolve_color_emit;
use zencodec::ColorEmitPolicy;

let plan = resolve_color_emit(&source_color, &pixels.format().color, &target_caps,
                              ColorEmitPolicy::Balanced)?;
```

The resolver admits ICC and CICP only when the target supports the carrier.
It returns a typed refusal when no permitted carrier expresses the current
color. Lower `SynthesizeFrom` with `SynthesizedIcc::for_cicp` and
`SynthesizeGrayFrom` with `SynthesizedIcc::for_gray_cicp`. A missing required
profile must fail before publication unless the plan carries equivalent CICP.
HLG uses native CICP when supported. Gray and GrayAlpha use the same color model.
See [the color emission contract](docs/color-emit-model.md).

## What's in this crate

| Module | Contents |
|--------|----------|
| `zencodec::encode` | `EncoderConfig`, `EncodeJob`, `Encoder` (one-shot), `RowEncoder` (streaming/replay), `BufferedRowEncoder`, `RowEncodeStart` (+ `BufferedEncode`, `BufferedEncodeJob`, `StartedRowEncoder`, `RowEncodeFn`, `CodecSetRowStart`, `DynRowAdapter`), `AnimationFrameEncoder`, `EncodeDeclaration`, `EncodePlan`, `EncodeOutput`, `EncodeCapabilities`, `EncodePolicy`, `Fidelity`, `LossyTarget`, `best_encode_format`, dyn dispatch traits (`DynEncoderConfig`, `DynEncodeJob`, `DynEncoder`, `DynRowEncoder`, `DynAnimationFrameEncoder`) |
| `zencodec::decode` | `DecoderConfig`, `DecodeJob`, `Decode`, `StreamingDecode`, `AnimationFrameDecoder`, sans-I/O `IncrementalDecode` (`Input`, `InputRequest`, `Event`, `Progress`, `StepError`, `FusedIncrementalDecoder`, `erase_incremental`, `DynIncrementalDecoder`), `DecodeOutput`, `DecodeCapabilities`, `DecodePolicy`, `DecodeRowSink`, `RowStrip`, `StripDimensions`, `SinkError`, `OutputInfo`, `SourceEncodingDetails`, `negotiate_pixel_format`, `is_format_available`, dyn dispatch traits (`DynDecoderConfig`, `DynDecodeJob`, `DynDecoder`, `DynStreamingDecoder`, `DynAnimationFrameDecoder`) |
| `zencodec::color` | `resolve_color_emit`, `ColorEmitPolicy`, `ColorEmitPlan`, `ColorEmitFields`, `ColorAuthority`, `IccDisposition`, `CicpEmission`, `SynthesizedIcc`, `TargetColorCapabilities`, `ColorEmitError` |
| `zencodec::errors` | `CodecError`, `CodecErrorExt`, `CategorizedError`, `ErrorCategory`, `ImageError`, `RequestError`, `ResourceError`, `InvalidKind`, `PolicyScope`, `IoErrorKind`, `InternalKind`, `UnsupportedOperation`, `LimitExceeded`, `LimitKind`, `find_cause` |
| `zencodec::animation` | `AnimationFrame`, `OwnedAnimationFrame`, `FrameDuration`, `TimingQuantizer`, `TrackTiming`, `PresentationMap` |
| `zencodec::resources` | `ResourceLimits`, `AllocPreference`, `LimitExceeded`, `LimitKind`, `ThreadingPolicy` |
| `zencodec::advanced` | Codec-authoring helpers: `StillEncoder`/`StillEncoderConfig`/`StillEncodeJob`/`StillEncodeExec`, `StillDecoder`/`StillDecoderConfig`/`StillDecodeJob`/`StillDecodeExec`, `Unsupported`, `Extensions`, `ImageFormatDefinition`, `MetadataFields`, `Supplements`, and re-exports of `helpers`, `plane`, `sample`, `frame`, `collection`, `storage` |
| `zencodec::source` | `ReadAt` (random-access source: `read_at`, batched `read_many_at`, `as_slice`), object-safe `DynReadAt`, `SliceReadAt`, `ReadAtShim`, `SourceError`, `AccessPattern` |
| `zencodec::estimate` | `ResourceEstimate` (predicted peak memory / wall + CPU time / core-scaling, all `Option`), `ComputeEnvironment` (cores, RAM, `SimdTier`), `ImageCharacteristics`, `SimdTier`, `ThreadingInformation` — codec-agnostic resource estimation, surfaced via `EncoderConfig::estimate_encode_resources` / `DecoderConfig::estimate_decode_resources` |
| `zencodec::gainmap` | `GainMapInfo`, `DecodedGainMap`, `GainMapDirection`, `GainMapPresence`, plus re-exports of `zenpixels::{GainMapMetadata, GainMapChannel}` — lightweight cross-codec gain-map carriers (wire ISO 21496-1 parsing/serialization lives in optional `zenmeta::gainmap`) |
| `zencodec::exif` | Always-on bounded classic-TIFF EXIF orientation reader/patcher (`extract_orientation`, `patch_orientation`) and policy types (`ExifPolicy`, `Retention`, `ByteOrder`). Full IFD tree parsing, filtering, and serialization live in optional `zenmeta::exif` |
| `zencodec::helpers` | Codec implementation helpers (not consumer API) — shared boilerplate for trait implementors, plus CICP name re-exports from `zenpixels::cicp` |
| `zencodec::prelude` | One-import bundle of every encode/decode trait (generic + dyn) |
| root | Everyday caller allowlist: `CodecSet`, `CodecSetError`, `CodecSetIncrementalDecoder`, `TranscodeBarrier`, `ImageFormat`, `ImageFormatRegistry`, `ColorEmitPolicy`, `Cicp`, `ContentLightLevel`, `MasteringDisplay`, `ImageInfo`, `ImageSequence`, `Resolution`, `ResolutionUnit`, `SourceColor`, `IccRetention`, `Metadata`, `MetadataPolicy`, `Orientation`, `OrientationHint`, `LimitExceeded`, `ResourceLimits`, `ThreadingPolicy`, `UnsupportedOperation`, `CodecError`, `CodecErrorExt`, `ErrorCategory`, `find_cause`, `Pulse`, `SharedPulse`, `NoPulse`, `how_far`, `StopToken`, `Unstoppable`, `enough`, `whereat`, `At`, `ErrorAtExt`, `ResultAtExt` |

The full API is always available. The only feature, `std`, lets
`ErrorCategory::Io` carry a `std::io::ErrorKind`.

Workspace companions include `zenmeta` (optional EXIF IFD tree/filtering, XMP,
ISO 21496-1 wire codec, auditing, and container rewriters — sitting strictly
above `zencodec`), `zencodec-io` (drivers for slices, `ReadAt` sources,
`std::io::Read` streams and tokio), `zencodec-coroutine` (`async`-authored
incremental decoders), `zencodec-media` (video sessions & muxers),
`zencodec-render` (canvas + planar video renderer), `zencodec-testkit`, and
`zencodec-media-testkit`.

## Limitations

- Contains no codec logic — traits, types, and format detection only.
- `ImageFormat` enum is not extensible at runtime (the `Custom` variant requires a `&'static` definition).
- `no_std` + `alloc` by default, including ICC parsing and zero `libm` dependency;
  checked on freestanding (`thumbv7em-none-eabihf`) and `wasm32-wasip1` targets.
  The optional `std` feature enables `std::io::ErrorKind` conversions.

## MSRV

Rust 1.88+, 2024 edition.

## License & Support
**Imazen-Supported:** Tier 1 — Core Production · **API (Semver):** Evolving

Sustainably maintained by [Imazen](https://www.imazen.io). Our business, for the last 15 years, has been entirely focused on providing reliable OSS libraries, tools, and imaging servers to developers. Need our dual-licensed `zen*` codecs or imaging servers in closed-source or SaaS projects? One [All Products Pack](https://www.imazen.io/pricing) commercial-permissive license covers all of them (starting at $1 for qualifying startups/OSS).

Licensed under either of [Apache-2.0](https://github.com/imazen/zencodec/blob/main/LICENSE-APACHE) or [MIT](https://github.com/imazen/zencodec/blob/main/LICENSE-MIT) at your option.

## Part of the Imazen Ecosystem

| | |
|:--|:--|
| **Codecs** ¹ | [zenjpeg] · [zenpng] · [zenwebp] · [zengif] · [zenavif] · [zenjxl] · [zenjxl-decoder] · [jxl-encoder] · [zenbitmaps] · [zentiff] · [ultrahdr] |
| Internals & compression | [rav1d-safe] · [zenavif-parse] · [zenavif-serialize] · [zenav1-svt] · [zenflate] · [zenzstd] · [zenhash] |
| Processing & color | [zenresize] · [zenquant] · [zenblend] · [zenfilters] · [zensally] · [zentone] · [zenpixels] · [zenpixels-convert] · [linear-srgb] · [garb] · [zenyuv] · [lcms] |
| Pipeline, metrics & ML | [zenpipe] · **zencodec** · [zencodecs] · [zenlayout] · [zennode] · [zenwasm] · [zensim] · [zensim-regress] · [fast-ssim2] · [butteraugli] · [zenanalyze] · [zenpredict] · [zenpicker] · [zenanalyze-api] · [imazen-26] |
| Rust foundations | [archmage] · [magetypes] · [magemath] · [enough] · [how-far] · [how-far-really] · [whereat] · [zenbench] · [winarm-cpufeatures] · [cargo-copter] · [cargo-read] |
| Products & catalog | [Imageflow] ([.NET][imageflow-dotnet] · [Node][imageflow-node] · [Go][imageflow-go]) · [Imageflow Server] · [ImageResizer] (C#) · [All 80+ crates & support tiers](https://www.imazen.io/open-source) · [All Products Pack](https://www.imazen.io/pricing) |

<sub>¹ 100% safe, pure-Rust codecs</sub>

[Imazen Open Source](https://www.imazen.io/open-source) · [All Products Pack ($1+)](https://www.imazen.io/pricing) · [@imazen](https://github.com/imazen) · [@lilith](https://github.com/lilith) · [lib.rs/~lilith](https://lib.rs/~lilith)

[zenjpeg]: https://github.com/imazen/zenjpeg
[zenpng]: https://github.com/imazen/zenpng
[zenwebp]: https://github.com/imazen/zenwebp
[zengif]: https://github.com/imazen/zengif
[zenavif]: https://github.com/imazen/zenavif
[zenjxl]: https://github.com/imazen/zenjxl
[zenjxl-decoder]: https://github.com/imazen/zenjxl-decoder
[jxl-encoder]: https://github.com/imazen/jxl-encoder
[zenbitmaps]: https://github.com/imazen/zenbitmaps
[zentiff]: https://github.com/imazen/zenextras
[ultrahdr]: https://github.com/imazen/ultrahdr
[rav1d-safe]: https://github.com/imazen/rav1d-safe
[zenavif-parse]: https://github.com/imazen/zenavif
[zenavif-serialize]: https://github.com/imazen/zenavif
[zenav1-svt]: https://github.com/imazen/zenav1-svt
[zenflate]: https://github.com/imazen/zenflate
[zenzstd]: https://github.com/imazen/zenzstd
[zenhash]: https://github.com/imazen/zenhash
[zenresize]: https://github.com/imazen/zenresize
[zenquant]: https://github.com/imazen/zenquant
[zenblend]: https://github.com/imazen/zenblend
[zenfilters]: https://github.com/imazen/zenpipe
[zensally]: https://github.com/imazen/zensally
[zentone]: https://github.com/imazen/zentone
[zenpixels]: https://github.com/imazen/zenpixels
[zenpixels-convert]: https://github.com/imazen/zenpixels
[linear-srgb]: https://github.com/imazen/linear-srgb
[garb]: https://github.com/imazen/garb
[zenyuv]: https://github.com/imazen/zenjpeg
[lcms]: https://github.com/imazen/lcms
[zenpipe]: https://github.com/imazen/zenpipe
[zencodecs]: https://github.com/imazen/zenpipe
[zenlayout]: https://github.com/imazen/zenpipe
[zennode]: https://github.com/imazen/zennode
[zenwasm]: https://github.com/imazen/zenwasm
[zensim]: https://github.com/imazen/zensim
[zensim-regress]: https://github.com/imazen/zensim
[fast-ssim2]: https://github.com/imazen/fast-ssim2
[butteraugli]: https://github.com/imazen/butteraugli
[zenanalyze]: https://github.com/imazen/zenanalyze
[zenpredict]: https://github.com/imazen/zenanalyze
[zenpicker]: https://github.com/imazen/zenanalyze
[zenanalyze-api]: https://github.com/imazen/zenanalyze
[imazen-26]: https://github.com/imazen/imazen-26
[archmage]: https://github.com/imazen/archmage
[magetypes]: https://github.com/imazen/archmage
[magemath]: https://github.com/imazen/archmage
[enough]: https://github.com/imazen/enough
[how-far]: https://github.com/imazen/how-far
[how-far-really]: https://github.com/imazen/how-far
[whereat]: https://github.com/lilith/whereat
[zenbench]: https://github.com/imazen/zenbench
[winarm-cpufeatures]: https://github.com/imazen/winarm-cpufeatures
[cargo-copter]: https://github.com/imazen/cargo-copter
[cargo-read]: https://github.com/imazen/cargo-read
[Imageflow]: https://github.com/imazen/imageflow
[Imageflow Server]: https://github.com/imazen/imageflow-dotnet-server
[ImageResizer]: https://github.com/imazen/resizer
[imageflow-dotnet]: https://github.com/imazen/imageflow-dotnet
[imageflow-node]: https://github.com/imazen/imageflow-node
[imageflow-go]: https://github.com/imazen/imageflow-go
