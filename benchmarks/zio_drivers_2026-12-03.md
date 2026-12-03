# `zencodec-io` Driver & Streaming Revalidation (2026-12-03)

Post-0.3 revalidation of `zencodec-io` driver hot paths, zero-copy async in-memory reads, `CollectSink` sequential/default-metadata fast paths, reusable `IoScratch` / `PixelStorage`, and bounded streaming transcode (`OutputSink`, `StillStreamPump`, `DriveOptions::with_output_flush_bytes`).

- **Hardware:** AMD Ryzen 9 7900X (x86_64 Linux, Rust 1.99, `--release`)
- **Compared revisions:**
  - `2026-10-15`: pre-0.3 baseline (`benchmarks/zio_drivers_2026-10-15.md`)
  - `5c668aa0`: post-0.3 `main` before this PR (after `zenpixels 0.5` `PixelFormat` + `RowMetadata` + `CollectSink` coverage bitmap)
  - `3e8e203a`: this PR (`feat/server-streaming-perf`)

## 1. Instruction Counts (`drvprobe`, `256×256` / 4-row strips)

Measured with `perf stat -e instructions,cycles` using `(n=60000 - n=20000) / 40000` to cancel startup/teardown noise.

| Arm | `2026-10-15` | `5c668aa0` | `3e8e203a` | vs `5c668aa0` | `3e8e203a` µs/iter |
|---|---:|---:|---:|---:|---:|
| `direct` | 49,651 | 83,730 | **71,863** | **-14.2%** | 7.82 µs |
| `slice` (`drive_from_slice`) | 57,371 | 92,807 | **80,944** | **-12.8%** | 8.31 µs |
| `pump` (`pump_read_to_sink`) | 73,897 | 109,847 | **97,971** | **-10.8%** | 12.04 µs |
| `at` (`coro ranges`) | 257,758 | 422,218 | **419,670** | -0.6% | 36.58 µs |
| `coro` (`coro seq`) | 748,469 | 931,208 | **914,772** | -1.8% | 153.71 µs |
| `tokio` (`decode_async`, inline, `BytesSource`) | 976,607 | 711,547* | **87,641** | **-87.7%** | **8.89 µs** |

\*`5c668aa0` `drvprobe tokio` also cloned `file` into a fresh `Arc<[u8]>` inside the benchmark loop (fixed in this PR) and copied `BytesSource` through a freshly allocated `Window` on every decode (now zero-copy via `AsyncSource::as_shared_bytes`).

Key takeaways:
- `CollectSink` O(1) sequential coverage tracking + zero-overhead default-metadata fast path cut ~11.9K instructions/decode from `direct`, `slice`, and `pump`.
- `AsyncSource::as_shared_bytes` + inline `BatchInput::Shared` stepping brought `decode_async` over `BytesSource` to **87,641 instr/decode (8.89 µs)** — within **+8.3% instructions (+0.57 µs)** of synchronous `drive_from_slice` (**80,944 instr / 8.31 µs**) and **-91.0%** below the `2026-10-15` baseline.

## 2. Wall-Clock Drivers (`zenbench` `drivers`)

### `1024×1024 / 16-row strips`

| Driver | `5c668aa0` | `3e8e203a` | Change |
|---|---:|---:|---:|
| `direct sink writes` | 201.7 µs | **132.5 µs** | **-34.3%** |
| `drive_from_slice` | 210.4 µs | **132.6 µs** | **-37.0%** (+0.1% vs direct) |
| `pump_read_to_sink` | 250.0 µs | **190.8 µs** | **-23.7%** |
| `tokio decode_async (inline)` | 276.1 µs | **134.6 µs** | **-51.2%** (+1.6% vs direct) |
| `tokio decode_async (spawn_blocking)` | 916.7 µs | **129.5 µs** | **-85.9% (7.1× faster)** |
| `coroutine ranges` | 422.3 µs | **345.1 µs** | **-18.3%** |
| `coroutine sequential` | 502.2 µs | **421.0 µs** | **-16.2%** |

### `1024×1024 / 1-row strips`

| Driver | `5c668aa0` | `3e8e203a` | Change |
|---|---:|---:|---:|
| `direct sink writes` | 219.6 µs | **185.7 µs** | **-15.4%** |
| `drive_from_slice` | 230.0 µs | **201.8 µs** | **-12.3%** |
| `pump_read_to_sink` | 291.7 µs | **254.1 µs** | **-12.9%** |
| `tokio decode_async (inline)` | 308.5 µs | **212.8 µs** | **-31.0%** |
| `tokio decode_async (spawn_blocking)` | 988.8 µs | **184.1 µs** | **-81.4% (5.4× faster)** |
| `coroutine sequential` | 688.4 µs | **635.3 µs** | **-7.7%** |
| `coroutine ranges` | 647.0 µs | **646.5 µs** | -0.1% |

### `256×256 / 4-row strips` (`3e8e203a`)

- `direct`: 7.2 µs · `drive_from_slice`: 8.0 µs · `tokio inline`: 8.6 µs · `pump_read_to_sink`: 12.2 µs · `tokio spawn_blocking`: 18.9 µs · `coro ranges`: 36.4 µs · `coro seq`: 37.8 µs.

## 3. Decode Storage & Transcode (`zenbench` `decode_storage`, `transcode`)

### `decode_storage` (`3e8e203a`)

| Format / Size | `collect` | `read rows` | `to_owned_frame` |
|---|---:|---:|---:|
| `RGB8 64×64` | 540 ns (21.2 GiB/s) | 77 ns (148 GiB/s) | 425 ns (26.9 GiB/s) |
| `RGB8 1024×1024` | 49.8 µs (58.8 GiB/s) | 1.3 µs (2231 GiB/s) | 72.3 µs (40.5 GiB/s) |
| `RGB8 4096×4096` | 15.9 ms (2.95 GiB/s) | <0.1 ms (1304 GiB/s) | 18.9 ms (2.48 GiB/s) |
| `RGB16 1024×1024` | 92.8 µs (63.1 GiB/s) | 1.3 µs (4489 GiB/s) | 148.5 µs (39.5 GiB/s) |
| `RGBAF32 1024×1024` | 280.8 µs (55.6 GiB/s) | 2.9 µs (5370 GiB/s) | 784.9 µs (19.9 GiB/s) |

### `transcode` (`one-byte-expansion`, 256×1024 RGBA8 = 1 MiB output)

`1024-row-step` previously panicked in `5c668aa0` (`EncoderSink` defaulted to 64 max rows and `transcode_async` could not accept a custom `EncoderSink`). With `transcode_async_with_sink` + `EncoderSink::with_unbounded_buffer_rows()`, all three groups pass:

| Step Size | `inline` | `spawn_blocking` |
|---|---:|---:|
| `1-row-step` | 152.5 µs | 307.0 µs |
| `16-row-step` | 56.2 µs | 157.8 µs |
| `1024-row-step` | 59.3 µs | 163.3 µs |

### Bounded Streaming Flush (`io_contract_probes` with `with_output_flush_bytes(64 KiB)`)

On the 1-byte → 1 MiB burst expansion probe, enabling `DriveOptions::with_output_flush_bytes(64 * 1024)` caps peak pending encoded output to **65,536 bytes** (vs 1,048,576 bytes unbounded) and triggers the first write at row **65** (`band=1`) / row **80** (`band=16`), while keeping `WorkQuota` yields strictly decoupled from output backpressure (`tests/work_quota.rs` unchanged).
