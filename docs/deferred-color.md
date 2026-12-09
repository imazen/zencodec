# Deferred-color row delivery

Ordinary DecodeRowSink::begin supplies an authoritative sample descriptor.
A codec which cannot yet determine color must retain input for its complete
decode route, or explicitly negotiate the separate deferred-color lifecycle.
accepts_provisional concerns progressive sample refinement and grants no
permission to change color meaning.

Before allocating committed sink storage, emitting bytes, or delivering samples,
the codec calls begin_deferred_color(width, height, delivery, provisional_format,
header_info). header_info is a provisional primary-image snapshot. A missing
header carrier does not establish final absence or complete container inventory.
The provisional descriptor has correct storage/alpha/range and unresolved
primaries/transfer/ICC; native planes separately retain their physical grid.

- Ok(false) declines without effects. The codec may select its resource-bounded
  complete-input path while it still retains the complete prefix.
- Err aborts; it never means retry or fallback.
- Ok(true) is the sole begin. Existing loans/row/strip methods deliver final
  sample values under that provisional descriptor. Ordinary begin is not called.

finish_deferred_color(output, info) replaces ordinary finish and precedes
decoder Done. The output descriptor is authoritative for the delivered samples;
final ImageInfo supplies source provenance, which remains distinct from current
color after an explicit conversion. Geometry, layout, packing, alpha, sampling,
range and existing bytes cannot change. Do not attach unresolved source-color
claims to RowMetadata. Independently established sample claims and descriptive
HDR stay attached to their unchanged samples.

## Explicit retaining collector

Call CollectSink::new().with_deferred_color()? before decoding. It admits packed
RGB/Gray/CMYK storage and declines native planar delivery without effects.
Default collectors retain their legacy behavior; even an opted-in collector can
still use the ordinary authoritative begin/finish lifecycle.

While deferred color is pending or failed, pixel_format, as_pixel_view,
to_buffer and into_buffer expose no typed result. Raw bytes() remains
available as incomplete/uninterpreted storage. The decoder's internal loans use
the provisional descriptor. Completion validates coverage and physical facts,
then installs the final descriptor and source origin without copying samples,
preserving the existing sample claims/HDR. A failed deferred operation is
terminal until reset; reset can reuse storage and retains the explicit opt-in.

A successful collector callback alone does not authorize publication: use its
result only after the decoder/driver succeeds. This builder does not make a
codec support early color-correct delivery; codec adoption is separate.

## Boundaries

Defaults on all sinks decline admission and refuse deferred completion.
EncoderSink, buffered encoders, ChannelRowSink and GuardedSink do not forward
this capability. Row-copy helpers operate only inside an admitted lifecycle;
they neither begin nor finalize it. Generic encoder color checks remain intact.

This contract does not certify physical EOF, whole-file privacy, auxiliary
inventory, trailing records or complete preservation. Those obligations retain
their complete-input boundary. Codecs must preserve limits, cancellation reasons,
sink failures and success ordering. A separately opted-in native code-domain
encoder may stream conditional header-stable data, but must verify final metadata
and decoder Done before exposing a success/EOI tail. A late conflict aborts
incomplete output; there is no rollback or corrective late-marker promise.
