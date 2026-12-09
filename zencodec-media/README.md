# zencodec-media

Shared media traits for `zen*` video and container codecs: packets, tracks, frame ownership, codec sessions, and sans-I/O demuxers and muxers. Use it to build video pipelines and animation-over-video adapters on top of [`zencodec`](https://crates.io/crates/zencodec).

## Quick start

```toml
[dependencies]
zencodec-media = "0.1"
```

Enable the `std` feature for the synchronous `output` and `staged` muxing drivers:

```toml
[dependencies]
zencodec-media = { version = "0.1", features = ["std"] }
```

## Features

- Default (`no_std + alloc`, `#![forbid(unsafe_code)]`): packets, tracks, frames, video codec session traits, sans-I/O container traits, policy wrappers, and animation-over-video adapters.
- `std`: `staged::StagedEncode` and `output` writers over `std::io::Write` / `Seek`.

## Controls and policy admission

Borrowed control arguments take `Option<&dyn zencodec::Pulse>`. Pass `None` to add no per-call control; retained job controls, resource limits, and required policy checks still apply. Forwarding adapters preserve the supplied option; `Some(pulse)` retains reporting, phases, and sharing as well as cancellation.

For policy-controlled decoding, `PolicyDecoder::try_new(factory, policy, pulse)` checks admission before calling the native factory. Explicit workspace limits refuse when no qualified bound exists; default policy permits construction. `PolicyDecoder::new` wraps an already-created decoder and cannot cover its prior allocations. Both constructors preserve late interpretation checks at publication.

## Staged encoding and output drivers

With `std`, `staged::StagedEncode::new(encoder, muxer, destination, resolver, storage, pulse)` provides finite video encoding: push frames, then finish. It holds conversion through policy and stages compressed payloads, releasing the encoder before the first final-destination write. It retains decision history on success and failure. The managed payload budget excludes native workspace and caller-owned pictures; this is not a live streaming operation.

Explicit `with_staging(..., Staging::disk(file, limits, replay_budget)?, pulse)` uses caller-owned private scratch with disk/index caps and admitted replay. Spool writes can block while the encoder is alive; policy sees the chosen store. The caller controls scratch permissions and deletion. Replay failures retain confirmed destination appends, including when some output already escaped.

For existing encoded packets, `output` provides checked synchronous output:

- `Output::new(muxer, Forward(writer), tracks, pulse)` prepares and publishes, requiring exact packet timing. Send packets, then consume it with `finish`.
- `PreparedOutput::new(...)` retains preparation without writing; `publish` consumes it after the caller's policy decision.
- `SeekBack::new(writer)` captures the current file position as the output origin. Earlier file contents remain outside relative finish patches.
- `Output::with_container_timing(...)` explicitly opts into ordinary native timing instead of requiring exact supplied timestamps and durations.

Errors retain the original cause, stage, and confirmed append progress. Packet errors are terminal. Final patches are preflighted, but an I/O failure can leave partial effects. Dropping output never implicitly publishes or finishes it. These drivers do not establish safe live encoder backpressure or whole-operation memory bounds.

See the [media contract](https://github.com/imazen/zencodec/blob/main/docs/media-contract.md) and [native AV1 validation](https://github.com/imazen/zencodec/blob/main/perf/av1-policy-validation/README.md#shared-public-output-driver).

## License

Licensed under either of [Apache-2.0](https://github.com/imazen/zencodec/blob/main/LICENSE-APACHE) or [MIT](https://github.com/imazen/zencodec/blob/main/LICENSE-MIT) at your option.
