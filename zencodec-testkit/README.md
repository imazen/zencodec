# zencodec-testkit

Conformance test harness for [`zencodec`](https://crates.io/crates/zencodec) 0.2 codec implementations. Add it as a dev-dependency to verify that your `EncoderConfig` and `DecoderConfig` honor the shared codec contract.

## Quick start

```toml
[dev-dependencies]
zencodec-testkit = "0.2"
```

```rust,ignore
use zencodec_testkit as tk;

#[test]
fn my_codec_is_conformant() {
    // Run the default checks; add applicable fixture-driven checks below.
    tk::check_all(MyEncoderConfig::new(), MyDecoderConfig).expect("conformance failed");
}

#[test]
fn my_codec_privacy() {
    // Or call individual checks for control over image sizes / frames.
    let img = tk::TestImage::rgba8_gradient(64, 48);
    tk::check_metadata_no_leak(MyEncoderConfig::new(), MyDecoderConfig, &img)
        .expect("metadata leaked past the policy");
}
```

## What it checks

The checks target the parts of the contract that are easy to get subtly wrong and
expensive to ship wrong:

- **Metadata retention (privacy).** Encoding with a [`MetadataPolicy`] must never
  leak what the policy discards. `check_metadata_no_leak` encodes with a policy,
  decodes the result, and parses the embedded EXIF back to assert that
  GPS/camera/timestamp tags the policy dropped are *actually gone* — not merely
  absent from a struct field.
- **Cross-path pixel equivalence.** A codec usually offers several feeding modes
  (one-shot `encode`, incremental `RowEncoder::push_rows`; one-shot
  `decode`, `streaming_decoder`, `push_decoder`). They must all produce identical
  pixels. `check_cross_path_pixel_equivalence` runs every advertised path and
  diffs the results byte-for-byte. `check_animation_cross_path_equivalence` does
  the same for the three animation decode paths (borrowed, owned, push-sink),
  which is where canvas-aliasing and frame-ordering bugs hide.
- **Capability honesty.** `EncodeCapabilities` / `DecodeCapabilities` are
  load-bearing — callers branch on them. `check_capability_honesty` exercises
  them comprehensively, in both directions: every declared capability
  (`push_rows`, animation, streaming, `lossless`, `cheap_probe`,
  the `icc`/`exif`/`xmp`/`cicp` metadata channels, `native_alpha`) must actually
  work, and every undeclared optional path must decline with `UnsupportedOperation`
  rather than panicking or silently succeeding. All violations are reported
  together, so one run names every dishonest flag. (Cancellation and the lossy
  flag are out of scope — see the function docs for why.)
- **Orientation.** `check_orientation_roundtrip` asserts an EXIF orientation
  survives a keeping policy exactly once — no loss, no double-application.
- **Buffer colour context.** Decoders should attach a class-gated
  `zenpixels::ColorContext` to the buffers they emit so the pixels are
  self-describing. `check_color_context_consistency` asserts whatever is attached
  is class-valid (an ICC only rides a layout its device class describes) and
  identical across the one-shot, streaming, and animation (borrowed + owned)
  paths — strip/scratch buffers are where a context silently dies.
  `check_color_context_attached` (opt-in) is the strict positive direction for
  codecs that have adopted the convention.
- **Native HDR.** When both ends declare `hdr`, `check_native_hdr_roundtrip`
  proves BT.2100 PQ and HLG survive a `PreserveExact` round trip: the CICP, the
  HDR envelope (content light level + mastering display, within container
  fixed-point precision), 16-bit pixels where both ends are natively 16-bit, and
  a decoded buffer *labelled* PQ/HLG rather than sRGB. Phase 0 of the
  gain-map/HDR delivery scope — prove native HDR before adding any gain-map
  encode surface.
- **Gain maps.** `check_gain_map_roundtrip` is the encode/decode contract: an
  encoder without `gain_map` must reject `with_gain_map_pixels` /
  `with_gain_map_encoded` with `UnsupportedOperation::GainMapEncode` (a dropped
  gain map is lost HDR, so silence is the one forbidden outcome); a declared
  encoder embeds 1-channel, 3-channel and backward-direction sub-resolution maps
  and rejects a foreign-format encoded one; a declared decoder reports the map
  from `probe()`, surfaces it only on request (`Components` /
  `with_extract_gain_map`, never under the default `BaseOnly`) with exact ISO
  21496-1 params, falls back honestly on `ReconstructHdr` without
  `reconstructs_hdr`, and the surfaced map transcodes through a fresh
  `with_gain_map_pixels` unchanged.
- **Sans-I/O decoding.** For decoders that declare `incremental`,
  `check_incremental_contract` drives the erased decoder with 1-, 7- and 64-byte
  windows and the whole file and requires the one-shot pixels, `begin` once,
  final rows once each in order, `Done` repeating, unrequested input ignored,
  cancellation within one step and then `Finished`, final rows through
  `provide_next_buffer` even for a sink that accepts provisional rows, and a
  result matching one-shot on truncated input: identical pixels where one-shot
  succeeds, a codec error (never a protocol violation or a hang) where it fails.
  `check_seekable_capability_honesty` covers `push_decoder_from_source`, and
  `check_read_at_contract` checks a `ReadAt` source.
- **Streaming encode output.** `check_streaming_output_honesty`: an encoder
  that declares `streaming_output` has bytes pending before `finish` once
  `EncodeJob::row_encoder` has started it, draining them leaves the file
  byte-identical, and the result decodes to the `push_rows` pixels; an undeclared
  one keeps `pending_output` empty.
- **Error classification.** `check_decode_truncation_series` feeds a
  deterministic series of truncated prefixes of a known-good image and requires
  every failure to classify as *incomplete input* (never `Internal`, OOM, or an
  I/O error) without panicking. `check_decode_error_envelope` /
  `assert_uses_codec_error_envelope` verify a codec's `ErrorCategory` and codec
  name survive dyn-dispatch type erasure (both opt-in, not part of `check_all`).

The crate ships `reference`, a faithful in-memory codec that round-trips pixels
*and* metadata and declares its supported capabilities while declining unsupported
paths — the harness is validated
against it in this crate's own tests, and it doubles as a worked example of
implementing the traits. (An internal `minimal` codec — one-shot only, every
optional capability declared false — exercises the false-direction branches.)

[`MetadataPolicy`]: https://docs.rs/zencodec/latest/zencodec/enum.MetadataPolicy.html

## License

Apache-2.0 OR MIT.

## Explicit contract fixtures

Use `check_lossless_rgb_samples(native, actual)` to compare two decoded
`PixelView`s of the same image. It checks every active RGB(A) or BGR(A)
sample, including full opacity on added alpha and exact U8 to U16 widening.
Full-range color and alpha multiply by 257. Narrow-range color shifts left
eight bits, so black at 16 becomes 4096.
It accepts native fallback. Assert the selected layout separately to test
a specific conversion. Use `check_decode_preferences` with an independent
expected view for exact format and pixel agreement across delivery paths.

The fixture-driven checks `check_animation_timing`, `check_animation_durations`,
`check_encode_policy_admission`, `check_decode_policy_admission`,
`check_inventory_input_limit`, and `check_metadata_rewrite` supplement `check_all`.
They require caller-provided expected outcomes: format clocks, supported policy
fields, and rewrite output observations. A successful setter is not proof of
metadata delivery. Rewrite observers should inspect encoded payloads and use an
independent decoder/parser as well as the codec under test.

Animation sink results currently carry no duration or frame index; the testkit
cannot verify information the API does not expose. Coverage is tracked in
[the contract matrix](https://github.com/imazen/zencodec/blob/main/docs/testkit-contract-coverage.md).

## Coverage boundary

`check_all` is the default suite, not complete certification. Use the
[current coverage audit](https://github.com/imazen/zencodec/blob/main/docs/testkit-release-audit.md)
to select additional fixture-driven, native, media and application checks.
Incremental conformance requires pre-cancellation (including timeout) before
sink effects and terminal state afterward, even for tiny inputs. Diagnostic
Pulse controls in `tests/sansio_checks.rs` detect swallowed stops without
asserting machine-dependent timing thresholds. Native checkpoint latency and
progress completeness still require explicit workloads and expected-work oracles.

### Retained output preparation

`check_cross_path_pixel_equivalence` also exercises typed and erased
`Decode::prepare_output` on the same owners subsequently decoded. Known facts
must match the actual descriptor; both known and unknown facts must preserve
ordinary pixels, attached color context and metadata. `check_all` reaches this check automatically.
The reference codec supplies known facts; the minimal codec retains the default
unknown path. Mutation controls reject false descriptors, changed samples,
changed metadata/color context and preparation errors on the successful fixture.

This does not measure preparation allocations, bound native workspace, test
every output preference, or certify arbitrary late metadata. Those need native
fixtures and allocation/progress diagnostics separately.

### Check every observed Pulse checkpoint

`pulse::check_checkpoints` runs a fresh synchronous operation once to discover
its checks, then once per checkpoint for each of `Cancelled` and `TimedOut`.
The injected stop is one-shot: polling again must not erase it. Supply explicit
checkpoint and trace limits; excess or lost diagnostic evidence fails the check.

```rust,ignore
use zencodec_testkit::pulse::{check_checkpoints, Limits};

check_checkpoints(
    Limits { checkpoints: 4096, trace_capacity: 4096 },
    |pulse| decoder.decode_with_pulse(&fixture, Some(pulse)).map(|_| ()),
    |error| native_stop_reason(error), // extract the typed reason
    |case, trace| {
        // Retain JSON here, and assert this codec's expected phases/work units.
        // This observer also receives traces for failed conformance cases.
        inspect_native_trace(case, trace)
    },
)?;
```

The helper uses real `DiagnosticPulse`/`Profiler` instrumentation and checks the
actual returned outcome. Its deliberately broken controls swallow a stop,
collapse timeout into cancellation, omit checks and exhaust trace capacity.
Each codec still owns its fixtures, pixel oracle and expected work. No particular
phase shape is imposed. Run under an external timeout and join native workers
before returning; this does not establish interrupt latency, complete progress,
report-triggered cancellation, or native worker instrumentation. It is separate
from `check_all`, because repeated native execution needs a caller-chosen fixture
and explicit bounds.

### Limits, policies and publication

The `honesty` module is opt-in. Start with a small, trusted fixture from your
codec. A test can return the usual `Conformance` result. For example, the
reference decoder explicitly declines unsupported policies.

```rust
use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
use zencodec_testkit::{Conformance, ReferenceDecoderConfig, ReferenceEncoderConfig, TestImage};
use zencodec_testkit::honesty::{DecodeFixture, check_decode_policy_honesty, require_honesty};

#[test]
fn still_policy() -> Conformance {
    let image = TestImage::rgba8_gradient(8, 6);
    let bytes = ReferenceEncoderConfig::new().job().encoder().unwrap()
        .encode(image.as_slice()).unwrap().into_vec();
    let decoder = ReferenceDecoderConfig;
    let rows = check_decode_policy_honesty(&decoder, &bytes, DecodeFixture::Still);
    require_honesty(&rows)
}
```

For a decoder with a known-good still, use
`require_honesty(&check_resource_limits_honesty(&decoder, &bytes, None))?`.
Supply a three-frame animation with the same canvas and 100 ms per frame
as the third argument to exercise aggregate limits. For an encoder, call
`check_encode_resource_limits` with a classifier and a reader that verifies
geometry, frame count and timing. A limit error must preserve its category
and typed cause.

- `require_honesty` reports every strict failure in the batch, including
  silent limit escapes, invalid controls and unexpected errors. It rejects
  an empty selection. Each line includes the path, check and observed facts,
  for example `decode.memory Ignored advertised=true success valid=true`.
- `probe`, `full`, `anim_probe` and `anim_full` must return the original
  dimensions even when width, height, pixels, total pixels or duration exceed
  decode limits. These successes are `Control` rows. A three-frame animation
  under a two-frame cap must pass the header probe and fail the full scan
  with a typed `Frames` error. All four paths must honor pre-cancellation
  and the input byte cap, regardless of advertised support.
- Probes that accept a policy disabling ICC, EXIF or XMP must still return
  the dimensions and omit that field. A clean result cannot prove the
  parser skipped the field. Use a fixture containing each field of interest.
- `row.is_failure()` uses the same rule as `require_honesty`. Only `tight`
  memory comparisons and the one-byte `memory` challenge on probes are
  diagnostic. A header may need no heap allocation. Use separate allocation
  and cancellation instrumentation to verify actual peak memory and polling
  during a long scan. `row.contradicts_capability()` identifies failures
  that contradict an advertised resource or cancellation check.
- `FailClosed` means explicit refusal. `Unverified` means the fixture did
  not establish the effect. To require support, find the exact path and
  check with `.find(...).expect(...)` and require `Status::Enforced`.
  Keep known gaps specific to the affected fixture, path and check.
- Run `check_decode_policy_honesty` separately on each witness. Use
  `check_encode_policy_and_metadata_leakage` with a matching profile, then
  `check_transcode_metadata_leakage` on the actual decoded view. Check the
  single transcode result with `require_honesty(&[row])`. A pixel descriptor
  can carry a profile after the metadata field was cleared. Seed comments
  and private chunks with distinct markers and inspect compressed carriers
  independently.

### Required metadata readback

`check_metadata_retained(&expected, &actual)` compares every requested field
against completed output inspection, without capability-based exemptions. Pass
the expected output record after policy and any requested spatial transform;
preferably inspect with an independent
decoder. Opaque bytes and typed values must match exactly. Additional metadata,
privacy, output timing, and correct refusal need separate controls; an encode
error is not automatically accepted as an unsupported result.

## HTTP response delivery

Use `http::HttpProfile` to run a decoder against packet-paced bodies on one
simulated connection. Set the link rate, RTT, packet budget, and connection
state. `schedule_with_delay` adds scripted jitter or a recovery gap at selected
packet offsets. Include a second response when testing how it competes for the
link or gets held behind a packet loss.

- HTTP/1.1 delivers responses in order on one TCP connection.
- HTTP/2 interleaves response DATA frames. A TCP gap holds up later bytes from
  every response on that connection.
- HTTP/3 interleaves QUIC datagrams. Later bytes on an affected response wait
  for that response's missing bytes while other responses can keep making
  progress.

Use `schedule.reader(response, bytes, wait_until)` with
`zencodec_io::pump_read_to_sink`. Advance a virtual clock in conformance tests.
For wall-time benchmarks, replay the same deadlines with a monotonic clock
and compare decoding as bytes arrive with waiting for the last delivery.
`schedule.deliveries()` also exposes the ranges and deadlines to an async
driver or independent producer.

The model captures body delivery with approximate packet overhead and initial
congestion flights. It omits wire framing, ACK traffic, TLS records, flow
control, and congestion response to loss. Script recovery delays from a trace
when testing a particular network path. See [HTTP/1.1](https://www.rfc-editor.org/rfc/rfc9112.html),
[HTTP/2](https://www.rfc-editor.org/rfc/rfc9113.html), [HTTP/3](https://www.rfc-editor.org/rfc/rfc9114.html),
and [QUIC](https://www.rfc-editor.org/rfc/rfc9000.html).
