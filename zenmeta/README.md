# zenmeta

Shared metadata implementation for image codecs, using zencodec's interchange
types. Metadata operations do not require zenpipe, zencodecs or a pixel decoder.

The default build supports EXIF IFD-tree parsing, category filtering, and
TIFF serialization (`zenmeta::exif`, `zenmeta::metadata::filter`), plus
rendering-preserving retention for an already parsed ISO gain map. Optional
features enable `gainmap` (ISO 21496-1 binary wire parsing/serialization without
XML or `libm`), `xmp` (namespace-aware XML & UltraHDR XMP/GContainer), `audit`
(structural metadata reports), `apple` (MakerNote and binary-plist inspection),
`inventory` (TIFF/BigTIFF walker), and `rewrite` (bounded metadata-only rewrite
plans) independently. All features support `no_std + alloc`; no unsafe code is
used.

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

An audit reports its coverage limits and opaque content. It does not certify
privacy. Container framing, packet reassembly and rewriting belong to codecs;
an inventory is not a safe generic deletion recipe.

See [source provenance](https://github.com/imazen/zencodec/blob/main/zenmeta/PROVENANCE.md) and the workspace
[design](https://github.com/imazen/zencodec/blob/main/docs/zenmeta-design.md).

The `xmp` feature also provides gain-map XMP parsing/generation and Google
container-directory inspection under `zenmeta::xmp::{gainmap, container}`.
JPEG APP framing and packet reassembly remain codec responsibilities.

Optional `rewrite` supplies bounded EXIF processing and fallible plan assembly
for codec-owned rewriters. Requests, services and completed plans are zencodec
types, so a codec need not expose zenmeta types in its public API.

`xmp::container::Directory` validates a complete GContainer packet and updates
secondary lengths by semantic while preserving unrelated source bytes. It
rejects ambiguous directories and missing carried payloads. Codecs still own
MPF offsets, payload layout and APP/box framing.

Minimal classic-TIFF orientation/ColorSpace reading and in-place patching,
always-on color policy, and `zenpixels::GainMapMetadata` carriers live in
`zencodec` without `zenmeta`. Full EXIF tree parsing/filtering/serialization
(`zenmeta::exif::{Exif, filter, retain, serialize}`), metadata policy filtering
(`zenmeta::metadata::filter`), and ISO 21496-1 binary wire codecs
(`zenmeta::gainmap`, feature `gainmap`) live here as an optional add-on so
callers that do not need heavy metadata handling do not carry its binary weight.

Rewrite requests carry policy, services and budgets but do not execute them.
`zenmeta::rewrite::Context::new` performs admission checks; packet processing and
bounded plan assembly also live here. `PreserveExact` can retain XMP without an
editor. Explicit XMP editing still requires a service, and keeping descriptive
bytes does not certify their privacy or make unsupported container edits valid.

The TIFF inventory walker follows external old-style JPEG tables (519–521).
Quantization tables have 64 bytes; Huffman extents use the 16 code counts and
their declared symbol lengths, under the walk's scan budget. Null and shared
offsets, Classic TIFF/BigTIFF, relative bases and truncation are handled without
decoding pixels. `Rules::jpeg_table` defaults to `Unknown`: a structural reference
does not prove decoder consumption, JPEG validity or privacy. Codec rules must
match their enabled decoder and its actual use of external versus embedded tables.
The remaining consumer and shared-stream requirements are tracked in
[issue 171](https://github.com/imazen/zencodec/issues/171).
