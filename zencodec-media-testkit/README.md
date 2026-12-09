# zencodec-media-testkit

Conformance test harness and reference implementations for [`zencodec-media`](https://crates.io/crates/zencodec-media) video codecs and containers. Add it as a dev-dependency to verify demuxers, muxers, video decoders, encoders, and animation-over-video adapters.

## Quick start

```toml
[dev-dependencies]
zencodec-media-testkit = "0.1"
```

```rust,ignore
use zencodec_media_testkit as mtk;

#[test]
fn my_video_decoder_is_conformant() {
    mtk::check_video_decoder_contract(&mut my_decoder, &sample_packets)
        .expect("video decoder conformance failed");
}
```

## Included checks

- `check_demuxer_contract`, `check_demuxer_seek`, `check_demuxer_streaming_progress` — verify sans-I/O demuxer discovery, seeking, and streaming progress.
- `check_muxer_output_honesty` — verifies muxer timing, finish patches, and output invariants.
- `check_video_decoder_contract`, `check_video_encoder_contract` — verify frame ownership, drain/flush behavior, and cancellation on codec sessions.
- `check_animation_over_video`, `check_frame_interchange` — verify animation adapters and frame interchange contracts.
- `toy` — in-memory reference demuxer, muxer, decoder, and encoder used to validate the checks themselves.

## License

Licensed under either of [Apache-2.0](https://github.com/imazen/zencodec/blob/main/LICENSE-APACHE) or [MIT](https://github.com/imazen/zencodec/blob/main/LICENSE-MIT) at your option.
