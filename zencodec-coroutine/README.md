# zencodec-coroutine

Write a [`zencodec`](https://crates.io/crates/zencodec) incremental decoder as straight-line `async` code. The Rust compiler synthesizes the resumable state machine while `CoroutineDecoder` polls it behind the synchronous `IncrementalDecode` contract.

## Quick start

```toml
[dependencies]
zencodec-coroutine = "0.1"
```

```rust,ignore
let dec = CoroutineDecoder::boxed(|mut ctx| async move {
    let mut header = [0u8; 16];
    ctx.read_exact_at(0, &mut header).await?;
    ctx.set_info(info);
    ctx.set_output_descriptor(desc);
    ctx.announce(MetadataUpdate::HeaderReady).await?;
    for strip in strips {
        ctx.read_many_at(&mut strip.ranges).await?;
        ctx.write_rows(BatchMeta::final_rows(strip.y), &strip.pixels()).await?;
    }
    Ok(OutputInfo::full_decode(w, h, desc))
});
```

## How it works

Each suspending `.await` returns control to the driver with no runtime, no executor, and no threads (`no_std + alloc`, `#![forbid(unsafe_code)]`). Row delivery can take multiple steps: each step fills at most one buffer allowed by the sink's `max_buffer_rows`, letting a pull consumer drain it before continuing.

The coroutine copies the offered bytes its reads need into a bounded store (released once read; gap bytes are never stored) and each strip once more into the sink. That suits container walks and headers; bulk pixel paths are better hand-written, decoding from the driver's bytes straight into the sink. Measured overhead: [`driver_overhead_v2`](https://github.com/imazen/zencodec/blob/main/zencodec-io/benchmarks/driver_overhead_v2_2026-10-14.md).

## Owned completion details

A producer can move its final metadata, source details, and typed extras into `ctx.set_details(details)` before returning `Ok(OutputInfo)`. The adapter exposes these through `IncrementalDecode::take_details` only after all pending rows and `sink.finish()` succeed. The final details replace earlier metadata snapshots; after taking them, use `details.info` instead of the decoder's borrowed `info()`.

A failure, cancellation, or caught producer/sink panic discards pending details and leaves the coroutine terminal. Details cannot change an adopted interpretation or disagree with the final output dimensions. This channel does not certify complete container discovery, privacy, or native workspace limits; codecs that have not supplied all configured result details must leave it unavailable.

## License

Licensed under either of [Apache-2.0](https://github.com/imazen/zencodec/blob/main/LICENSE-APACHE) or [MIT](https://github.com/imazen/zencodec/blob/main/LICENSE-MIT) at your option.
