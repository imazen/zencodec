# Native strip streaming

The 0.6 pixel contract carries `PixelView` and primary `PlanarView` fragments in
`zenpixels::Strip`. Their backing storage belongs to the producer. A borrow
lasts until the producer's next mutable operation; consumers must finish using
it before pulling another strip.

`StreamingDecode::next_strip` returns `StripEntry { start_y, strip }` and defaults
to wrapping the existing packed `next_batch` result without copying. Native
decoders override it. `DecoderStrips::new(decoder, raster_info)` implements
`StripSource`; the caller supplies the negotiated raster declaration.

`RowEncoder::push_strip` routes primary-planar input to `push_planar` and packed
input to `push_rows`. The default planar method rejects unsupported input.
`DecodeRowSink::push_strip` similarly preserves packed fallback behavior.
There is no implicit color conversion or allocation to make planar input fit a
packed-only codec. `zencodec-io::EncoderSink` forwards compatible planar strips,
checks row order and declared color, and allocates no packed strip buffer.

A decoder that can reconstruct into a sink's strided `PixelViewMut` should check
`DecodeRowSink::prefers_direct_write()`. It defaults to false for immediate
forwarding sinks; `CollectSink` opts in. Respect the sink's row allowance and
metadata when requesting loans. Each loan is complete before the next one.

Async response writers use the existing `RowEncoder::pending_output()` borrow
and `consume_output(n)` after a successful write. `OutputBuffer::pending()` and
`consume(n)` provide the underlying storage operations. Partial writes consume
only their completed prefix. No `Vec` extraction is required between pushes.
`finish_output` still carries final bytes and any patch records; a codec error
requires aborting the incomplete transport stream.

Tests: `tests/strip_seam.rs` checks borrowed packed pointers and padded stride,
and default planar refusal. `zencodec-io/src/row_encode.rs` checks native plane
pointer forwarding and absence of packed scratch allocation.
