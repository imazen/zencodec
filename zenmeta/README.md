# zenmeta

Shared metadata inspection, filtering, and serialization for image codecs. Parse and filter EXIF, XMP, gain-map metadata, and container directories without needing a pixel decoder.

## Quick start

```toml
[dependencies]
zenmeta = "0.1"
```

```rust
use zencodec::gainmap::GainMapMetadata;
use zencodec::{Metadata, MetadataPolicy};

let metadata = Metadata::none();
let params = GainMapMetadata::sdr_to_hdr_stops(2.0).unwrap();
let retained = zenmeta::display::filter_for_gain_map(
    &metadata, &params, &MetadataPolicy::PreserveExact,
)?;
assert_eq!(retained, metadata);
# Ok::<(), zenmeta::display::Error>(())
```

## Features

The default build provides EXIF IFD-tree parsing, category filtering, TIFF serialization (`zenmeta::exif`, `zenmeta::metadata::filter`), and display-preserving retention for parsed ISO gain maps. Enable optional capabilities only as needed:

| Feature | Provides |
|:--|:--|
| `std` | Standard-library error conversions via `zencodec/std` |
| `gainmap` | ISO 21496-1 binary wire parsing and serialization |
| `xmp` | Namespace-aware XML, UltraHDR XMP, and GContainer directory support |
| `audit` | Structural metadata audit reports |
| `apple` | Apple MakerNote and binary-plist inspection |
| `inventory` | Classic TIFF and BigTIFF structural walker |
| `rewrite` | Bounded metadata-only rewrite plans for codec-owned rewriters |

All features support `no_std + alloc` with `#![forbid(unsafe_code)]`.

## Scope and boundaries

Minimal classic-TIFF orientation/ColorSpace reading and in-place patching, always-on color policy, and `zenpixels::GainMapMetadata` carriers live in `zencodec` without `zenmeta`. Full EXIF tree parsing/filtering/serialization, metadata policy filtering, and ISO 21496-1 binary wire codecs live here as an optional add-on so callers that do not need heavy metadata handling do not carry its binary weight.

An audit reports its coverage limits and opaque content. It does not certify privacy. Container framing, packet reassembly, and rewriting belong to codecs; an inventory is not a safe generic deletion recipe.

See [source provenance](https://github.com/imazen/zencodec/blob/main/zenmeta/PROVENANCE.md) and the workspace [design](https://github.com/imazen/zencodec/blob/main/docs/zenmeta-design.md).

### XMP and GContainer

The `xmp` feature provides gain-map XMP parsing/generation and Google container-directory inspection under `zenmeta::xmp::{gainmap, container}`. `xmp::container::Directory` validates a complete GContainer packet and updates secondary lengths by semantic while preserving unrelated source bytes. It rejects ambiguous directories and missing carried payloads. Codecs still own MPF offsets, payload layout, and APP/box framing.

### Metadata rewrite plans

Optional `rewrite` supplies bounded EXIF processing and fallible plan assembly for codec-owned rewriters. Requests, services, and completed plans are `zencodec` types, so a codec need not expose `zenmeta` types in its public API.

Rewrite requests carry policy, services, and budgets but do not execute them. `zenmeta::rewrite::Context::new` performs admission checks; packet processing and bounded plan assembly also live here. `PreserveExact` can retain XMP without an editor. Explicit XMP editing still requires a service, and keeping descriptive bytes does not certify their privacy or make unsupported container edits valid.

### TIFF inventory walker

The TIFF inventory walker follows external old-style JPEG tables (519–521). Quantization tables have 64 bytes; Huffman extents use the 16 code counts and their declared symbol lengths, under the walk's scan budget. Null and shared offsets, Classic TIFF/BigTIFF, relative bases, and truncation are handled without decoding pixels. `Rules::jpeg_table` defaults to `Unknown`: a structural reference does not prove decoder consumption, JPEG validity, or privacy. Codec rules must match their enabled decoder and its actual use of external versus embedded tables. Remaining requirements are tracked in [issue 171](https://github.com/imazen/zencodec/issues/171).

## License

Licensed under either of [Apache-2.0](https://github.com/imazen/zencodec/blob/main/LICENSE-APACHE) or [MIT](https://github.com/imazen/zencodec/blob/main/LICENSE-MIT) at your option.
