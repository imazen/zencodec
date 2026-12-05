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

## Complete pull-to-row forwarding

The caller supplies the decoder's negotiated `PixelFormat` and an encode job
configured for that strip's color and sampling. This complete function drains
the header, every row batch, and the final tail to a forward-only writer:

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

A failed write may already have sent a prefix: abort that transport stream.
An async writer uses the same borrow/consume order around its awaited write.
The producer borrow ends before the next `next_strip` call.

## Unknown HTTP Content-Length and EOF

`Input::new(offset, bytes)` leaves total length unknown. Keep the absolute
compressed-source offset and advance it by `Progress::consumed`, not by offered
bytes. After the HTTP body ends, attach the actual total to the remaining bytes
with `with_total_len(total_received)`. If everything was consumed, send an empty
input at the final offset and continue stepping until `Event::Done`:

```rust
use zencodec::decode::Input;
let received = 1234_u64; // sum of body payload bytes received, excluding HTTP framing
let final_input = Input::new(received, &[]).with_total_len(received);
assert!(final_input.reaches_end());
```

An empty input without `total_len` is only a request to resume; it does not mean
EOF. `IncrementalDecode` has no `eof()` method; use this `Input` contract rather
than borrowing an EOF convention from a different push/reader API. Resume
zero-consumption row/metadata events before requesting more bytes. Honor sink
backpressure and `InputRequest` on drivers supporting random access.

## Planar subsampling at sink startup

`DecodeRowSink::begin(width, height, PixelFormat)` describes the logical packed
output; it does not reveal the subsampling of a later native `PlanarView`.
`EncoderSink` starts its configured encoder in `begin`. It forwards planar
strips unchanged and cannot infer or change encoder subsampling retroactively.
For known sampling, configure the encoder to match before constructing the
sink. For unknown sampling, a custom sink stores the declaration in `begin`
and lazily calls `EncodeJob::row_encoder` on its first `push_strip`, after
inspecting the Cb/Cr plane roles and subsampling. Gray has only Y. Configure
matching sampling, then validate and push that same strip; do not convert it
through RGB merely to discover its layout. Delaying startup also delays the
encoded header until the first strip. The caller must handle an image with no
strips as an error. Native batches can contain several MCU strips: split them
at the encoder's MCU-row boundaries before single-strip pushes, or use the
codec's matching batch API.
