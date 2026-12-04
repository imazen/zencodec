//! Structured, borrowing EXIF/TIFF model: parse → inspect/prune → serialize.
//!
//! [`Exif::parse`] reads a TIFF/EXIF blob into a tree of IFDs whose entry
//! values *borrow* the source bytes (zero-copy — a multi-KB thumbnail is never
//! copied during parsing or pruning). [`Exif::filtered`] prunes the tree by
//! [`ExifPolicy`] category, and [`Exif::to_bytes`] re-serializes a valid TIFF,
//! recomputing all offsets. [`retain`] is the `Cow` convenience used by
//! [`crate::metadata::filter`]: it borrows the source
//! unchanged when nothing is dropped and allocates only on a real rewrite.
//!
//! Spec: TIFF 6.0 (Adobe, 1992) + EXIF 2.32 (CIPA DC-008). The structural
//! pointer tags — Exif IFD (0x8769), GPS IFD (0x8825), Interoperability IFD
//! (0xA005, inside the Exif IFD), and the JPEG thumbnail pointers
//! (0x0201/0x0202) — are modeled as tree edges, not entries, and re-synthesized
//! with fresh offsets on serialize.
//!
//! Error model (no panics on untrusted input — every read is bounds-checked):
//! - **Structural failure → `None`.** A bad byte-order mark, wrong magic,
//!   IFD0 offset past EOF, or an over-cap entry count (`MAX_IFD_ENTRIES`) makes
//!   `Exif::parse` return `None`.
//! - **Graceful per-entry degradation.** A single unreadable, unknown-type, or
//!   out-of-bounds entry is *skipped*, and a truncated entry table salvages the
//!   entries read so far — one malformed (or future-typed) entry never discards
//!   the rest of the IFD's metadata. Skipped entries are dropped on a rewrite.
//! - **Fail-safe filtering.** [`retain`] drops EXIF it can't parse under a
//!   stripping policy (rather than passing it through and risking a leak); see
//!   its docs.
//!
//! `MakerNote` (0x927C, the `camera` category) is opaque and may carry
//! maker-specific *internal* offsets (often TIFF-relative) that can't be fixed up
//! without parsing each vendor's format. A rewrite relocates the blob and would
//! break those, so any partial prune **drops** it rather than emit a corrupted
//! block (it also routinely embeds GPS/serials). Pipelines needing byte-exact
//! MakerNote must keep all EXIF (no prune), where the source passes through
//! untouched. Uncompressed (StripOffsets) thumbnails are likewise dropped on a
//! prune — kept only in the no-prune passthrough.

use alloc::borrow::Cow;
use alloc::vec::Vec;
pub use zencodec::exif::{ByteOrder, ExifPolicy, Retention};
use zenpixels::Orientation;

// ── TIFF/EXIF tag numbers (canonical, no bare hex in the logic below) ────────
// Names follow TIFF 6.0 / EXIF (CIPA DC-008). Tag values are stable across spec
// revisions; the comment notes the revision that introduced the less-common ones.

// IFD0 / TIFF baseline.
const TAG_MAKE: u16 = 0x010F;
const TAG_MODEL: u16 = 0x0110;
const TAG_ORIENTATION: u16 = 0x0112;
const TAG_SOFTWARE: u16 = 0x0131;
const TAG_DATETIME: u16 = 0x0132; // a.k.a. ModifyDate
const TAG_ARTIST: u16 = 0x013B;
const TAG_HOST_COMPUTER: u16 = 0x013C;
const TAG_COPYRIGHT: u16 = 0x8298;

// Structural pointers + JPEG thumbnail (modeled as tree edges, not entries).
const TAG_EXIF_IFD: u16 = 0x8769;
const TAG_GPS_IFD: u16 = 0x8825;
const TAG_INTEROP_IFD: u16 = 0xA005;

// Exif sub-IFD: colour signalling (the `color` category). ColorSpace = 1 is
// sRGB, 0xFFFF is "uncalibrated" — combined with the Interop IFD's
// InteropIndex (`R98` sRGB / `R03` Adobe RGB) it is the only colour
// declaration many camera JPEGs carry, so dropping it changes displayed pixels.
const TAG_COLOR_SPACE: u16 = 0xA001;
const TAG_GAMMA: u16 = 0xA500; // Exif 2.2
const TAG_INTEROP_INDEX: u16 = 0x0001;
const TAG_INTEROP_VERSION: u16 = 0x0002;
const TAG_THUMB_OFFSET: u16 = 0x0201; // JPEGInterchangeFormat
const TAG_THUMB_LENGTH: u16 = 0x0202; // JPEGInterchangeFormatLength
// SubIFDs (TIFF/DNG) — an array of offsets to nested IFDs (alt/full-res images
// with their own EXIF/GPS). NOT modeled here, so its offsets can't be fixed up
// on a rewrite; dropped during filtering rather than left dangling.
const TAG_SUBIFDS: u16 = 0x014A;
// Strip/tile image-data offset+count tags. For an uncompressed (non-JPEG)
// thumbnail in IFD1 these point at pixel data a rewrite does not carry, so they
// must be dropped on filter rather than left as dangling offsets.
const TAG_STRIP_OFFSETS: u16 = 0x0111;
const TAG_STRIP_BYTE_COUNTS: u16 = 0x0117;
const TAG_TILE_OFFSETS: u16 = 0x0144;
const TAG_TILE_BYTE_COUNTS: u16 = 0x0145;

// Exif sub-IFD: capture timestamps (the `datetimes` category) and their
// UTC offsets (the `time_offsets` category — a time zone is a coarse location).
const TAG_DATETIME_ORIGINAL: u16 = 0x9003;
const TAG_DATETIME_DIGITIZED: u16 = 0x9004;
const TAG_OFFSET_TIME: u16 = 0x9010; // Exif 2.31+
const TAG_OFFSET_TIME_ORIGINAL: u16 = 0x9011; // Exif 2.31+
const TAG_OFFSET_TIME_DIGITIZED: u16 = 0x9012; // Exif 2.31+
const TAG_SUBSEC_TIME: u16 = 0x9290;
const TAG_SUBSEC_TIME_ORIGINAL: u16 = 0x9291;
const TAG_SUBSEC_TIME_DIGITIZED: u16 = 0x9292;

// Exif sub-IFD: device / capture identity (the `camera` category) and the
// per-unit identifiers that single out a device (the
// `device_ids` category: serials, HostComputer, CameraLabel).
// ImageUniqueID identifies an image, not a device; it has its own category.
const TAG_MAKER_NOTE: u16 = 0x927C;
const TAG_IMAGE_UNIQUE_ID: u16 = 0xA420;
const TAG_BODY_SERIAL_NUMBER: u16 = 0xA431;
const TAG_DNG_CAMERA_SERIAL: u16 = 0xC62F;
const TAG_CAMERA_LABEL: u16 = 0xC7A1;
// Photoshop Camera RAW aliases (ExifTool Exif.pm); conservatively sensitive.
const TAG_PSRAW_OWNER: u16 = 0xFDE8;
const TAG_PSRAW_SERIAL: u16 = 0xFDE9;
const TAG_LENS_SPECIFICATION: u16 = 0xA432;
const TAG_LENS_MAKE: u16 = 0xA433;
const TAG_LENS_MODEL: u16 = 0xA434;
const TAG_LENS_SERIAL_NUMBER: u16 = 0xA435;

// Camera ownership is sensitive identity, separate from intentional attribution.
// Photographer / ImageEditor are Exif 3.0 (CIPA DC-008-2023).
const TAG_CAMERA_OWNER_NAME: u16 = 0xA430;
const TAG_PHOTOGRAPHER: u16 = 0xA437; // Exif 3.0
const TAG_IMAGE_EDITOR: u16 = 0xA438; // Exif 3.0

// Exif 3.0 software-identity tags (the `camera` category).
const TAG_CAMERA_FIRMWARE: u16 = 0xA439; // Exif 3.0
const TAG_RAW_DEVELOPING_SOFTWARE: u16 = 0xA43A; // Exif 3.0
const TAG_IMAGE_EDITING_SOFTWARE: u16 = 0xA43B; // Exif 3.0
const TAG_METADATA_EDITING_SOFTWARE: u16 = 0xA43C; // Exif 3.0

// ── TIFF field types (TIFF 6.0 §2; type 129 is Exif 3.0) ─────────────────────
const TIFF_BYTE: u16 = 1;
const TIFF_ASCII: u16 = 2;
const TIFF_SHORT: u16 = 3;
const TIFF_LONG: u16 = 4;
const TIFF_RATIONAL: u16 = 5;
const TIFF_SBYTE: u16 = 6;
const TIFF_UNDEFINED: u16 = 7;
const TIFF_SSHORT: u16 = 8;
const TIFF_SLONG: u16 = 9;
const TIFF_SRATIONAL: u16 = 10;
const TIFF_FLOAT: u16 = 11;
const TIFF_DOUBLE: u16 = 12;
const TIFF_IFD: u16 = 13;
/// Exif 3.0 (CIPA DC-008-2023) type 129 = UTF-8 string (8-bit bytes,
/// NUL-terminated, count includes the NUL). The spec-conformant way to store
/// Unicode in an IFD field — see [`TextEncoding`].
const TIFF_UTF8: u16 = 129;

const TIFF_HEADER_SIZE: usize = 8;
const MAX_IFD_ENTRIES: u16 = 1000;
const EXIF_PREFIX: &[u8] = b"Exif\0\0";

/// Which EXIF text convention a string field ([`Copyright`](Exif::set_copyright),
/// [`Artist`](Exif::set_artist)) is written with. EXIF has two ways to carry
/// text and a writer must pick one — there is no universally-read Unicode field.
///
/// Both variants write the **same UTF-8 bytes** (the `&str` you pass), NUL-
/// terminated; they differ only in the declared TIFF field type. For pure-ASCII
/// text the two outputs are identical except for that type tag.
///
/// `#[non_exhaustive]`: a future text convention can be added without a breaking
/// change. The variants are still constructible by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TextEncoding {
    /// **Exif 2.x** — TIFF `ASCII` (type 2). The spec says 7-bit ASCII, but the
    /// de-facto real-world convention (and what this writes) is UTF-8 bytes
    /// carried in the ASCII field — non-conformant for non-ASCII, yet read
    /// correctly by essentially every tool (kamadak-exif, Pillow, ExifTool, …).
    /// The most compatible choice, so the recommended default.
    Ascii,
    /// **Exif 3.0** (CIPA DC-008-2023) — TIFF `UTF-8` (type 129). The spec-
    /// conformant Unicode type, but reader support is still thin (ExifTool reads
    /// it; many libraries do not). Prefer [`Ascii`](Self::Ascii) unless the
    /// consumer is known to understand type 129.
    Utf8,
}

/// EXIF category an IFD0/Exif-IFD entry belongs to. GPS and thumbnail are
/// modeled structurally (whole sub-IFD), not per-entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Category {
    Orientation,
    Rights,
    Datetimes,
    TimeOffsets,
    Camera,
    DeviceIds,
    CameraOwner,
    ImageUniqueId,
    Color,
    Other,
}

fn classify(tag: u16) -> Category {
    match tag {
        TAG_ORIENTATION => Category::Orientation,
        // Deliberately retained attribution; owning the camera is not authorship.
        TAG_COPYRIGHT | TAG_ARTIST | TAG_PHOTOGRAPHER | TAG_IMAGE_EDITOR => Category::Rights,
        TAG_CAMERA_OWNER_NAME | TAG_PSRAW_OWNER => Category::CameraOwner,
        TAG_IMAGE_UNIQUE_ID => Category::ImageUniqueId,
        // DateTime, DateTimeOriginal/Digitized and the sub-second variants.
        TAG_DATETIME
        | TAG_DATETIME_ORIGINAL
        | TAG_DATETIME_DIGITIZED
        | TAG_SUBSEC_TIME
        | TAG_SUBSEC_TIME_ORIGINAL
        | TAG_SUBSEC_TIME_DIGITIZED => Category::Datetimes,
        // UTC offsets of the timestamps (a time zone).
        TAG_OFFSET_TIME | TAG_OFFSET_TIME_ORIGINAL | TAG_OFFSET_TIME_DIGITIZED => {
            Category::TimeOffsets
        }
        // Device / software identity: Make, Model, Software, MakerNote, lens
        // make/model/spec, and the firmware / developing / editing software
        // tags. (MakerNote stays here — it is dropped on any prune anyway.)
        TAG_MAKE
        | TAG_MODEL
        | TAG_SOFTWARE
        | TAG_MAKER_NOTE
        | TAG_LENS_SPECIFICATION
        | TAG_LENS_MAKE
        | TAG_LENS_MODEL
        | TAG_CAMERA_FIRMWARE
        | TAG_RAW_DEVELOPING_SOFTWARE
        | TAG_IMAGE_EDITING_SOFTWARE
        | TAG_METADATA_EDITING_SOFTWARE => Category::Camera,
        // Per-device identifiers, including DNG/TIFF alternatives (ExifTool Exif.pm).
        TAG_HOST_COMPUTER
        | TAG_BODY_SERIAL_NUMBER
        | TAG_LENS_SERIAL_NUMBER
        | TAG_DNG_CAMERA_SERIAL
        | TAG_CAMERA_LABEL
        | TAG_PSRAW_SERIAL => Category::DeviceIds,
        // Colour signalling (the Interop IFD is modeled structurally alongside).
        TAG_COLOR_SPACE | TAG_GAMMA => Category::Color,
        _ => Category::Other,
    }
}

/// Which directory of the EXIF tree an [`EntryRef`] belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Ifd {
    /// IFD0, the primary image directory.
    Ifd0,
    /// The Exif sub-IFD (pointed to by IFD0 tag 0x8769).
    Exif,
    /// The GPS sub-IFD (IFD0 tag 0x8825).
    Gps,
    /// The Interoperability sub-IFD (Exif-IFD tag 0xA005).
    Interop,
    /// IFD1, the thumbnail directory.
    Ifd1,
}

/// A read-only view of one IFD entry, as yielded by [`Exif::entries`].
///
/// `kind` is the raw TIFF field type (1 = BYTE, 2 = ASCII, 3 = SHORT, 4 = LONG,
/// 5 = RATIONAL, 7 = UNDEFINED, 10 = SRATIONAL, 129 = UTF-8, …) and `value` is
/// the field's payload exactly as stored — `count` elements in the blob's
/// [`byte_order`](Exif::byte_order), ASCII with its terminating NUL — so a
/// consumer can diff or dump entries without re-parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryRef<'e> {
    /// Directory the entry lives in.
    pub ifd: Ifd,
    /// TIFF/EXIF tag number.
    pub tag: u16,
    /// TIFF field type.
    pub kind: u16,
    /// Number of values of that type.
    pub count: u32,
    /// Payload bytes.
    pub value: &'e [u8],
}

/// One IFD entry. Value bytes are [`Cow`]: **borrowed** from the source blob on
/// [`parse`](Exif::parse) (zero-copy — a multi-KB thumbnail is never copied) and
/// **owned** for an entry injected by an edit ([`set_copyright`](Exif::set_copyright)).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry<'a> {
    tag: u16,
    kind: u16,
    count: u32,
    /// Resolved value bytes (`count × type_size`), in source byte order.
    value: Cow<'a, [u8]>,
    /// Byte offset of `value` within the TIFF (post-prefix): `e + 8` for an
    /// inline value, or the out-of-line pointer. Lets an in-place tag rewrite
    /// (e.g. [`set_orientation`]) reuse this parse instead of re-walking the IFD.
    /// Meaningful only for a parsed (borrowed) entry; `0` for an injected one
    /// (which is always re-serialized by [`to_bytes`](Exif::to_bytes), never
    /// rewritten in place).
    value_offset: usize,
}

/// A parsed EXIF/TIFF tree borrowing from the source bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exif<'a> {
    order: ByteOrder,
    had_prefix: bool,
    ifd0: Vec<Entry<'a>>,
    exif_ifd: Option<Vec<Entry<'a>>>,
    gps_ifd: Option<Vec<Entry<'a>>>,
    /// Interoperability sub-IFD (0xA005, a child of the Exif IFD). Only validated
    /// Index/Version entries survive filtering under `color`. Never `Some` without
    /// an Exif IFD to hang off — `to_bytes` ignores it otherwise.
    interop_ifd: Option<Vec<Entry<'a>>>,
    ifd1: Option<Vec<Entry<'a>>>,
    thumbnail: Option<&'a [u8]>,
    /// Field type used when *writing* a string tag ([`set_copyright`](Self::set_copyright)
    /// / [`set_artist`](Self::set_artist)) — the Exif 2.x-vs-3.0 compatibility
    /// choice. Set by [`new`](Self::new); parsing defaults it to
    /// [`TextEncoding::Ascii`] (it is not stored in the TIFF, so it does not
    /// survive a parse round-trip).
    text_encoding: TextEncoding,
}

/// TIFF/Exif type size in bytes, or `None` for an unknown type.
fn type_size(kind: u16) -> Option<usize> {
    Some(match kind {
        TIFF_BYTE | TIFF_ASCII | TIFF_SBYTE | TIFF_UNDEFINED | TIFF_UTF8 => 1,
        TIFF_SHORT | TIFF_SSHORT => 2,
        TIFF_LONG | TIFF_SLONG | TIFF_FLOAT | TIFF_IFD => 4,
        TIFF_RATIONAL | TIFF_SRATIONAL | TIFF_DOUBLE => 8,
        _ => return None,
    })
}

fn rd16(d: &[u8], o: usize, order: ByteOrder) -> Option<u16> {
    // checked_add: `o` can be a raw attacker-controlled u32 offset (e.g.
    // `ifd0_off`), which on 32-bit targets sits at the top of `usize` range —
    // `o + 2` must reject, not overflow (panics in debug, found by the i686
    // CI lane replaying fuzz regression seeds).
    let b = d.get(o..o.checked_add(2)?)?;
    Some(match order {
        ByteOrder::Big => u16::from_be_bytes([b[0], b[1]]),
        ByteOrder::Little => u16::from_le_bytes([b[0], b[1]]),
    })
}

fn rd32(d: &[u8], o: usize, order: ByteOrder) -> Option<u32> {
    let b = d.get(o..o.checked_add(4)?)?;
    Some(match order {
        ByteOrder::Big => u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
        ByteOrder::Little => u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
    })
}

/// Parse one IFD at `off`, resolving each entry's value slice. Returns the
/// entries and the next-IFD offset (0 = none). Structural pointer tags are
/// left in place for the caller to extract.
fn parse_ifd(tiff: &[u8], off: usize, order: ByteOrder) -> Option<(Vec<Entry<'_>>, u32)> {
    let count = rd16(tiff, off, order)?;
    if count > MAX_IFD_ENTRIES {
        return None; // DoS cap — reject the whole IFD
    }
    let entries_start = off.checked_add(2)?;
    let mut entries = Vec::new();
    for i in 0..count as usize {
        // Graceful degradation: a truncated entry table salvages the entries
        // read so far (stop), and an individual unreadable/unknown-type/
        // out-of-bounds entry is skipped — one malformed or future-typed entry
        // doesn't discard all of the IFD's metadata.
        let Some(e) = i.checked_mul(12).and_then(|o| entries_start.checked_add(o)) else {
            break;
        };
        if e.checked_add(12).is_none_or(|end| end > tiff.len()) {
            break; // truncated table
        }
        if let Some(entry) = resolve_entry(tiff, e, order) {
            entries.push(entry);
        }
    }
    // The next-IFD offset is structurally required, but tolerate a blob that
    // ends right after the last entry (treat as "no further IFD").
    let next = rd32(tiff, entries_start.checked_add(count as usize * 12)?, order).unwrap_or(0);
    Some((entries, next))
}

/// Read one 12-byte IFD entry at `e` (assumed within bounds) and resolve its
/// value slice. `None` for an unknown TIFF type, an overflowing
/// `count × type_size`, or an out-of-bounds out-of-line value — the caller
/// skips such an entry rather than failing the whole IFD.
fn resolve_entry(tiff: &[u8], e: usize, order: ByteOrder) -> Option<Entry<'_>> {
    let tag = rd16(tiff, e, order)?;
    let kind = rd16(tiff, e + 2, order)?;
    let cnt = rd32(tiff, e + 4, order)?;
    let tsize = type_size(kind)?;
    let byte_len = (cnt as usize).checked_mul(tsize)?;
    let (value, value_offset) = if byte_len <= 4 {
        (tiff.get(e + 8..e + 8 + byte_len)?, e + 8)
    } else {
        let voff = rd32(tiff, e + 8, order)? as usize;
        (tiff.get(voff..voff.checked_add(byte_len)?)?, voff)
    };
    Some(Entry {
        tag,
        kind,
        count: cnt,
        value: Cow::Borrowed(value),
        value_offset,
    })
}

/// Extract a structural pointer tag's offset, removing it from `entries`.
fn take_pointer(entries: &mut Vec<Entry<'_>>, tag: u16, order: ByteOrder) -> Option<usize> {
    let pos = entries.iter().position(|e| e.tag == tag)?;
    // Peek before removing: a malformed pointer with a < 4-byte value isn't a
    // usable offset, so leave it in place (it round-trips as a normal entry)
    // rather than silently dropping the whole sub-IFD it nominally points at.
    let b = entries[pos].value.get(0..4)?;
    let off = match order {
        ByteOrder::Big => u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
        ByteOrder::Little => u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
    } as usize;
    entries.remove(pos);
    Some(off)
}

impl<'a> Default for Exif<'a> {
    /// An empty EXIF tree with the compatible [`TextEncoding::Ascii`] default —
    /// see [`Exif::new`].
    fn default() -> Self {
        Self::new(TextEncoding::Ascii)
    }
}

impl<'a> Exif<'a> {
    /// Start an empty EXIF tree to build from scratch — e.g. to stamp a
    /// Copyright on an image that carried no EXIF. Little-endian, no `Exif\0\0`
    /// prefix.
    ///
    /// `text_encoding` is the **required** Exif 2.x-vs-3.0 compatibility choice
    /// for any string field this blob writes, because it can't be defaulted
    /// safely: [`TextEncoding::Utf8`] (type 129) is unreadable by most tools, so
    /// pick [`TextEncoding::Ascii`] (UTF-8 bytes in a type-2 field — the
    /// compatible de-facto form) unless every consumer is known to handle
    /// type 129. ([`Exif::default()`](Default) uses `Ascii`.) Set fields with
    /// [`set_copyright`](Self::set_copyright) / [`set_artist`](Self::set_artist),
    /// then [`to_bytes`](Self::to_bytes) (a raw TIFF — the JPEG/codec layer adds
    /// the APP1 `Exif\0\0` framing).
    ///
    /// ```
    /// use zenmeta::exif::{Exif, TextEncoding};
    /// let mut exif = Exif::new(TextEncoding::Ascii); // compatible default
    /// exif.set_copyright("© 2026 Lilith");
    /// let blob = exif.to_bytes();
    /// assert_eq!(Exif::parse(&blob).unwrap().copyright().unwrap(), "© 2026 Lilith");
    /// ```
    pub fn new(text_encoding: TextEncoding) -> Self {
        Exif {
            order: ByteOrder::Little,
            had_prefix: false,
            ifd0: Vec::new(),
            exif_ifd: None,
            gps_ifd: None,
            interop_ifd: None,
            ifd1: None,
            thumbnail: None,
            text_encoding,
        }
    }

    /// Parse a TIFF/EXIF blob (optionally `Exif\0\0`-prefixed). Returns `None`
    /// for malformed input. Zero-copy: entry values borrow `data`.
    pub fn parse(data: &'a [u8]) -> Option<Self> {
        let had_prefix =
            data.len() >= EXIF_PREFIX.len() && data[..EXIF_PREFIX.len()] == *EXIF_PREFIX;
        let tiff = if had_prefix {
            &data[EXIF_PREFIX.len()..]
        } else {
            data
        };
        if tiff.len() < TIFF_HEADER_SIZE {
            return None;
        }
        let order = match [tiff[0], tiff[1]] {
            [b'M', b'M'] => ByteOrder::Big,
            [b'I', b'I'] => ByteOrder::Little,
            _ => return None,
        };
        if rd16(tiff, 2, order)? != 42 {
            return None;
        }
        let ifd0_off = rd32(tiff, 4, order)? as usize;
        let (mut ifd0, next) = parse_ifd(tiff, ifd0_off, order)?;

        // Extract sub-IFD pointers as tree edges. The Interop IFD (0xA005) hangs
        // off the Exif IFD and is extracted the same way; `to_bytes` re-synthesizes
        // its pointer from the tree shape, so a rewrite can't leave a dangling
        // offset.
        let exif_taken = take_pointer(&mut ifd0, TAG_EXIF_IFD, order);
        let mut interop_ifd = None;
        let exif_ifd = exif_taken.and_then(|o| {
            parse_ifd(tiff, o, order).map(|(mut e, _)| {
                let interop_taken = take_pointer(&mut e, TAG_INTEROP_IFD, order);
                interop_ifd = interop_taken.and_then(|o| parse_ifd(tiff, o, order).map(|(e, _)| e));
                // Same "gate on removal" duplicate sweep as the Exif/GPS pointers
                // (zencodec#30/#107): `take_pointer` only removes the FIRST match,
                // and a leftover 0xA005 would either shadow the synthesized pointer
                // on re-parse or, when unresolvable, be consumed one occurrence per
                // round-trip so `exif_ifd` shrinks until it empties out (a serializer
                // non-fixpoint, `duplicate_interop_pointer_stripped_on_parse`).
                if interop_taken.is_some() {
                    e.retain(|entry| entry.tag != TAG_INTEROP_IFD);
                }
                e
            })
        });
        let gps_taken = take_pointer(&mut ifd0, TAG_GPS_IFD, order);
        let gps_ifd = gps_taken.and_then(|o| parse_ifd(tiff, o, order).map(|(e, _)| e));

        // IFD1 (thumbnail directory) follows IFD0's next pointer. The JPEG
        // thumbnail offset (0x0201) and length (0x0202) are peeked first and
        // only removed once the thumbnail is actually captured — so a thumbnail
        // whose length is encoded as SHORT (spec-permitted, common in real
        // cameras) is preserved, not silently dropped, and a malformed pair
        // round-trips as ordinary entries instead of vanishing.
        let (mut ifd1, mut thumbnail) = (None, None);
        if next != 0
            && let Some((mut entries, _)) = parse_ifd(tiff, next as usize, order)
        {
            let toff = entries
                .iter()
                .find(|e| e.tag == TAG_THUMB_OFFSET)
                .and_then(|e| read_uint(e, order));
            let tlen = entries
                .iter()
                .find(|e| e.tag == TAG_THUMB_LENGTH)
                .and_then(|e| read_uint(e, order));
            if let (Some(o), Some(l)) = (toff, tlen)
                && let Some(t) = (o as usize)
                    .checked_add(l as usize)
                    .and_then(|end| tiff.get(o as usize..end))
            {
                thumbnail = Some(t);
            }
            // Always drop the thumbnail offset/length tags. Like the IFD0 sub-IFD
            // pointers, they are STRUCTURAL: `to_bytes` synthesizes them fresh
            // (as LONG) whenever `thumbnail.is_some()`. Keeping a *dangling* pair
            // (offset out-of-bounds → thumbnail not captured here) as data
            // entries breaks the serializer fixpoint: a rewrite relocates the
            // IFD so the stale offset lands in-bounds, and the NEXT parse then
            // captures a thumbnail the first did not — `Some` thumbnail appears
            // out of nowhere, with the tags flipping SHORT→LONG and the
            // thumbnail bytes inflating the output (exif_author, fuzz
            // zencodec#96). Strip unconditionally so presence is decided once.
            entries.retain(|e| e.tag != TAG_THUMB_OFFSET && e.tag != TAG_THUMB_LENGTH);
            ifd1 = Some(entries);
        }

        // `to_bytes` SYNTHESIZES the IFD0 sub-IFD pointers (Exif/GPS) fresh from
        // the tree shape, so once a sub-IFD has been extracted, any *remaining*
        // entry with that pointer tag in IFD0 is a parse artifact — a source
        // duplicate (the original repro had two 0x8825 entries). It must be
        // dropped, NOT round-tripped as data: re-parse matches these tags by
        // number, so the stale entry shadows the synthesized pointer and drops
        // the real sub-IFD (gps presence drift + broken fixpoint, fuzz
        // zencodec#30/#96). Strip ONLY when the pointer is being synthesized —
        // a structural tag whose value was too short to be a usable offset is
        // legitimately preserved as data by `take_pointer` (sub-IFD stays
        // `None`), and must keep round-tripping (`short_subifd_pointer_is_preserved`).
        // Sweep on "`take_pointer` removed one occurrence" (`*_taken.is_some()`),
        // NOT "extraction resolved to a usable sub-IFD" (`*_ifd.is_some()`). A
        // duplicate structural-pointer tag whose first occurrence has an
        // offset-shaped value (>= 4 bytes) that happens to point nowhere
        // parseable is still consumed by `take_pointer` — extraction fails
        // (`*_ifd = None`), but a second same-tag occurrence is left behind in
        // `ifd0`. `write_ifd` then relocates that leftover's out-of-line bytes
        // to a fresh, valid offset in the rewritten buffer, and `parse_ifd`
        // accepts almost any bytes as a (possibly empty) IFD — so the leftover
        // flips from "not a pointer" to "a real sub-IFD" purely from being
        // rewritten (gps/exif presence drift, fuzz zencodec#30 recurrence).
        // Only a value too short to be offset-shaped leaves `take_pointer`
        // returning `None` *without* removing anything — that entry must keep
        // round-tripping untouched (`short_subifd_pointer_is_preserved`).
        if exif_taken.is_some() {
            ifd0.retain(|e| e.tag != TAG_EXIF_IFD);
        }
        if gps_taken.is_some() {
            ifd0.retain(|e| e.tag != TAG_GPS_IFD);
        }

        Some(Exif {
            order,
            had_prefix,
            ifd0,
            exif_ifd,
            gps_ifd,
            interop_ifd,
            ifd1,
            thumbnail,
            // Not stored in the TIFF; edits to a parsed blob default to the
            // compatible ASCII (type-2) form unless rebuilt via `Exif::new`.
            text_encoding: TextEncoding::Ascii,
        })
    }

    /// The byte order (endianness) of the parsed TIFF/EXIF stream. Preserved
    /// across [`to_bytes`](Self::to_bytes).
    pub fn byte_order(&self) -> ByteOrder {
        self.order
    }

    /// Every entry of the tree in directory order (IFD0, Exif, Interop, GPS,
    /// IFD1), each in its directory's stored order.
    ///
    /// Structural pointers (the Exif / GPS / Interop IFD offsets and the
    /// JPEG-thumbnail offset/length) are tree edges, not entries, and are not
    /// yielded; the thumbnail's presence is [`has_thumbnail`](Self::has_thumbnail).
    /// Entries skipped at parse time (unknown type, out-of-bounds value) are
    /// not represented. Intended for inspection and diffing; it never
    /// allocates.
    pub fn entries(&self) -> impl Iterator<Item = EntryRef<'_>> + '_ {
        fn view<'e, 'a>(ifd: Ifd, d: &'e [Entry<'a>]) -> impl Iterator<Item = EntryRef<'e>> {
            d.iter().map(move |e| EntryRef {
                ifd,
                tag: e.tag,
                kind: e.kind,
                count: e.count,
                value: &e.value,
            })
        }
        view(Ifd::Ifd0, &self.ifd0)
            .chain(self.exif_ifd.iter().flat_map(|d| view(Ifd::Exif, d)))
            .chain(self.interop_ifd.iter().flat_map(|d| view(Ifd::Interop, d)))
            .chain(self.gps_ifd.iter().flat_map(|d| view(Ifd::Gps, d)))
            .chain(self.ifd1.iter().flat_map(|d| view(Ifd::Ifd1, d)))
    }

    /// The EXIF Orientation tag (0x0112), if present and valid.
    pub fn orientation(&self) -> Option<Orientation> {
        let e = self.ifd0.iter().find(|e| e.tag == TAG_ORIENTATION)?;
        let raw = read_uint(e, self.order)?;
        Orientation::from_exif(u8::try_from(raw).ok()?)
    }

    /// The Copyright tag (0x8298) as text — a **lossy view** of
    /// [`copyright_bytes`](Self::copyright_bytes). See the [encoding
    /// note](#encoding).
    ///
    /// This is the copyright *notice* (rights statement). The rights-holder /
    /// creator *name* is a separate concept — the [`artist`](Self::artist) tag
    /// and the Exif-IFD Photographer / ImageEditor tags (all
    /// in the [`rights`](ExifPolicy::rights) category). The Copyright field has
    /// historically held two NUL-separated segments (photographer copyright,
    /// then editor copyright); this returns the first segment. A second segment,
    /// if present, is preserved byte-for-byte on a rewrite but not surfaced
    /// separately.
    pub fn copyright(&self) -> Option<Cow<'_, str>> {
        ascii_value(&self.ifd0, TAG_COPYRIGHT)
    }

    /// The Artist tag (0x013B) as text — a **lossy view** of
    /// [`artist_bytes`](Self::artist_bytes). See the [encoding note](#encoding).
    pub fn artist(&self) -> Option<Cow<'_, str>> {
        ascii_value(&self.ifd0, TAG_ARTIST)
    }

    /// The raw Copyright (0x8298) value bytes, NUL-terminator stripped — the
    /// field exactly as stored, with no decoding.
    ///
    /// # Encoding
    ///
    /// Per Exif / CIPA DC-008 (Table 6), Copyright and Artist are stored as
    /// **ASCII (type 2, NUL-terminated 7-bit)**; Exif 3.0 (CIPA DC-008-2023)
    /// added **UTF-8 (type 129)** as the spec-conformant way to carry Unicode in
    /// these fields. A type-2 field that nonetheless contains non-ASCII bytes
    /// (UTF-8 / Latin-1 stuffed into an ASCII field — common in the wild) is the
    /// non-conformant case. zencodec reads both string types and
    /// [`copyright`](Self::copyright) / [`artist`](Self::artist) decode them as
    /// UTF-8 lossily (invalid sequences → U+FFFD) for a display string, while
    /// these `*_bytes` accessors return the exact bytes. A pruning rewrite
    /// **never transcodes** — it preserves the value bytes **and TIFF type**
    /// verbatim, so a field is neither corrupted nor "corrected". Writing a field
    /// is explicit and the only path that mints new bytes:
    /// [`set_copyright`](Self::set_copyright) / [`set_artist`](Self::set_artist)
    /// take a [`TextEncoding`] choosing the TIFF type (Exif 2.x ASCII vs Exif 3.0
    /// UTF-8).
    ///
    /// Non-ASCII bytes in a type-2 field are **not** stripped: before type 129
    /// existed (Exif 2.32), the de-facto way to carry non-ASCII here was
    /// undeclared UTF-8, so decoding as UTF-8 recovers the common case —
    /// stripping the high bytes would corrupt it. A field that actually used a
    /// legacy code page (Latin-1, Shift-JIS) decodes lossily (→ U+FFFD); read
    /// `*_bytes` and apply your own decoder for those.
    pub fn copyright_bytes(&self) -> Option<&[u8]> {
        ascii_bytes(&self.ifd0, TAG_COPYRIGHT)
    }

    /// The raw Artist (0x013B) value bytes, NUL-terminator stripped. See
    /// [`copyright_bytes`](Self::copyright_bytes) for the encoding note.
    pub fn artist_bytes(&self) -> Option<&[u8]> {
        ascii_bytes(&self.ifd0, TAG_ARTIST)
    }

    /// Whether an embedded thumbnail is present.
    pub fn has_thumbnail(&self) -> bool {
        self.thumbnail.is_some()
    }

    /// Whether a GPS sub-IFD is present.
    pub fn has_gps(&self) -> bool {
        self.gps_ifd.is_some()
    }

    /// Whether descriptive camera tags, device identifiers, camera ownership,
    /// or image identity are present in IFD0 or the Exif sub-IFD.
    /// This aggregate query retains its historical coverage of serials/image IDs.
    pub fn has_camera(&self) -> bool {
        self.has_category(Category::Camera)
            || self.has_device_ids()
            || self.has_camera_owner()
            || self.has_image_unique_id()
    }

    /// Whether device identifiers (body/lens/DNG/Photoshop RAW serials, HostComputer,
    /// CameraLabel) are present. ImageUniqueID has its own category.
    pub fn has_device_ids(&self) -> bool {
        self.has_category(Category::DeviceIds)
    }

    /// Whether the camera owner's name is present (not creator attribution).
    pub fn has_camera_owner(&self) -> bool {
        self.has_category(Category::CameraOwner)
    }

    /// Whether ImageUniqueID is present. It identifies an image, but can link
    /// published derivatives to an identifiable original.
    pub fn has_image_unique_id(&self) -> bool {
        self.has_category(Category::ImageUniqueId)
    }

    /// Whether any colour-signalling data (the [`color`](ExifPolicy::color)
    /// category — ColorSpace / Gamma in the Exif sub-IFD, or an
    /// Interoperability sub-IFD) is present.
    pub fn has_color(&self) -> bool {
        self.interop_ifd.is_some() || self.has_category(Category::Color)
    }

    /// Whether any capture-timestamp tag (the [`datetimes`](ExifPolicy::datetimes)
    /// or [`time_offsets`](ExifPolicy::time_offsets) category — DateTime /
    /// DateTimeOriginal / Digitized / SubSecTime\* / OffsetTime\*) is present,
    /// in IFD0 or the Exif sub-IFD.
    pub fn has_datetimes(&self) -> bool {
        self.has_category(Category::Datetimes) || self.has_time_offsets()
    }

    /// Whether any timestamp UTC-offset tag (the
    /// [`time_offsets`](ExifPolicy::time_offsets) category — OffsetTime\*) is
    /// present.
    pub fn has_time_offsets(&self) -> bool {
        self.has_category(Category::TimeOffsets)
    }

    /// Whether any IFD0/Exif-IFD entry falls in `cat` (the per-entry categories;
    /// GPS/thumbnail are structural — use [`has_gps`](Self::has_gps) /
    /// [`has_thumbnail`](Self::has_thumbnail)).
    fn has_category(&self, cat: Category) -> bool {
        let any = |ifd: &[Entry<'_>]| ifd.iter().any(|e| classify(e.tag) == cat);
        any(&self.ifd0) || self.exif_ifd.as_deref().is_some_and(any)
    }

    /// Set (insert or replace) the IFD0 Copyright tag (0x8298) to `text`.
    ///
    /// The TIFF field type is this blob's [`text_encoding`](Self::new) (Exif 2.x
    /// ASCII type 2, or Exif 3.0 UTF-8 type 129) — chosen once at [`new`](Self::new),
    /// or [`TextEncoding::Ascii`] for a parsed blob. The value is written
    /// NUL-terminated (count includes the NUL); an existing Copyright entry is
    /// replaced in place (keeping IFD order), otherwise a new one is appended.
    /// Materialized on the next [`to_bytes`](Self::to_bytes); the injected value
    /// is owned, so the output is independent of any source.
    ///
    /// To *remove* the field instead, [`filtered`](Self::filtered) with a policy
    /// that discards [`rights`](ExifPolicy::rights). `text` is written as-is (its
    /// UTF-8 bytes); an embedded NUL truncates the field when later read.
    pub fn set_copyright(&mut self, text: &str) {
        set_ifd0_string(&mut self.ifd0, TAG_COPYRIGHT, text, self.text_encoding);
    }

    /// Set (insert or replace) the IFD0 Artist tag (0x013B) to `text`. See
    /// [`set_copyright`](Self::set_copyright) for encoding and replace semantics.
    pub fn set_artist(&mut self, text: &str) {
        set_ifd0_string(&mut self.ifd0, TAG_ARTIST, text, self.text_encoding);
    }

    /// Set (insert or replace) the IFD0 Orientation tag (0x0112) to `o`.
    ///
    /// An existing SHORT/LONG entry keeps its TIFF type (value updated, count
    /// normalized to 1); a malformed non-integer carrier is replaced by the
    /// canonical 1-count SHORT form; a tag-less blob gains a SHORT entry (the
    /// serializer writes IFDs tag-sorted, so insertion position is immaterial).
    /// Materialized on the next [`to_bytes`](Self::to_bytes); the injected
    /// value is owned, so the output is independent of any source.
    ///
    /// This *authors* the blob — e.g. stamping Orientation on a from-scratch
    /// tree ([`new`](Self::new)) for an encoder that takes raw EXIF bytes. In
    /// the framework flow, [`Metadata::orientation`](zencodec::Metadata) remains
    /// the authoritative field; [`crate::metadata::filter`] reconciles an embedded
    /// tag against it (via the byte-level
    /// [`helpers::set_exif_orientation`](zencodec::helpers::set_exif_orientation))
    /// and deliberately never *adds* one.
    ///
    /// ```
    /// use zencodec::Orientation;
    /// use zenmeta::exif::{Exif, TextEncoding};
    /// let mut exif = Exif::new(TextEncoding::Ascii);
    /// exif.set_orientation(Orientation::Rotate90);
    /// let blob = exif.to_bytes();
    /// assert_eq!(Exif::parse(&blob).unwrap().orientation(), Some(Orientation::Rotate90));
    /// ```
    pub fn set_orientation(&mut self, o: Orientation) {
        let order = self.order;
        let v = u32::from(o.to_exif());
        match self.ifd0.iter_mut().find(|e| e.tag == TAG_ORIENTATION) {
            Some(entry) => match int_bytes(entry.kind, v, order) {
                Some(value) => {
                    entry.count = 1;
                    entry.value = value;
                }
                // Non-integer carrier: an explicit set replaces it with the
                // canonical form — contrast `set_orientation_tag`, which must
                // stay conservative because reconciliation has no license to
                // repair a field it wasn't asked to author.
                None => *entry = orientation_entry(o, order),
            },
            None => self.ifd0.push(orientation_entry(o, order)),
        }
    }

    /// Prune the tree by `policy`, returning a new borrowing view. Surviving
    /// entries still borrow the original source (no payload copy). Display and
    /// attribution tags must have valid types/counts and directory placement.
    /// Unknown Interop entries and opaque MakerNotes are dropped on every tree
    /// rewrite; use [`retain`] with `KEEP_ALL` for byte-exact preservation.
    pub fn filtered(&self, policy: &ExifPolicy) -> Exif<'a> {
        let keep = |e: &&Entry<'a>, exif_directory: bool| match e.tag {
            // Offset-bearing structural tags whose value is a file offset, dropped
            // here so a rewrite never emits a dangling offset:
            //  - The modeled sub-IFD/thumbnail pointers (Exif/GPS/Interop, the
            //    JPEGInterchangeFormat offset+length) are re-synthesized by
            //    `to_bytes` from the extracted sub-IFDs / thumbnail. A copy left in
            //    an IFD would either duplicate the synthesized one or, if it was
            //    never extractable (malformed type, so it stayed here), dangle.
            //  - The unrelocatable ones (SubIFDs; strip/tile tables for an
            //    uncompressed thumbnail) point at bytes a rewrite doesn't carry.
            TAG_SUBIFDS
            | TAG_EXIF_IFD
            | TAG_GPS_IFD
            | TAG_INTEROP_IFD
            | TAG_THUMB_OFFSET
            | TAG_THUMB_LENGTH
            | TAG_STRIP_OFFSETS
            | TAG_STRIP_BYTE_COUNTS
            | TAG_TILE_OFFSETS
            | TAG_TILE_BYTE_COUNTS => false,
            // MakerNote is opaque and may carry maker-internal (TIFF-relative)
            // offsets we can't fix up; a rewrite relocates it and would corrupt
            // those. It also routinely embeds GPS/serials. Drop it on any prune —
            // byte-exact preservation is the keep-everything (no-rewrite) path.
            TAG_MAKER_NOTE => false,
            TAG_ORIENTATION => {
                !exif_directory
                    && policy.orientation.keeps()
                    && e.count == 1
                    && matches!(e.kind, TIFF_SHORT | TIFF_LONG)
                    && read_uint(e, self.order).is_some_and(|v| (1..=8).contains(&v))
            }
            TAG_COLOR_SPACE => {
                exif_directory && policy.color.keeps() && e.kind == TIFF_SHORT && e.count == 1
            }
            TAG_GAMMA => {
                exif_directory
                    && policy.color.keeps()
                    && e.kind == TIFF_RATIONAL
                    && e.count == 1
                    && rd32(&e.value, 0, self.order).is_some_and(|v| v != 0)
                    && rd32(&e.value, 4, self.order).is_some_and(|v| v != 0)
            }
            TAG_COPYRIGHT | TAG_ARTIST | TAG_PHOTOGRAPHER | TAG_IMAGE_EDITOR => {
                let correct_directory =
                    exif_directory == matches!(e.tag, TAG_PHOTOGRAPHER | TAG_IMAGE_EDITOR);
                correct_directory
                    && policy.rights.keeps()
                    && matches!(e.kind, TIFF_ASCII | TIFF_UTF8)
            }
            tag => policy_keeps(policy, classify(tag)),
        };
        let ifd0 = self
            .ifd0
            .iter()
            .filter(|e| keep(e, false))
            .cloned()
            .collect();
        // An Interop directory is not an opaque color payload. Unknown/private
        // tags, related-image fields and malformed values may contain identifying
        // data. Only the fixed-size Index/Version declarations survive a prune.
        let interop_ifd = self
            .interop_ifd
            .as_ref()
            .filter(|_| policy.color.keeps() && self.exif_ifd.is_some())
            .map(|d| {
                d.iter()
                    .filter(|e| match e.tag {
                        TAG_INTEROP_INDEX => {
                            e.kind == TIFF_ASCII
                                && e.count == 4
                                && matches!(e.value.as_ref(), b"R98\0" | b"R03\0" | b"THM\0")
                        }
                        TAG_INTEROP_VERSION => {
                            e.kind == TIFF_UNDEFINED
                                && e.count == 4
                                && e.value.iter().all(u8::is_ascii_digit)
                        }
                        _ => false,
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .filter(|d| !d.is_empty());
        let exif_ifd = self
            .exif_ifd
            .as_ref()
            .map(|d| {
                d.iter()
                    .filter(|e| keep(e, true))
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .filter(|d: &Vec<_>| !d.is_empty() || interop_ifd.is_some());
        let gps_ifd = match policy.gps {
            Retention::Keep => self.gps_ifd.clone(),
            Retention::Discard | _ => None,
        };
        // IFD1 (thumbnail directory) carries its own Make/Model/DateTime/etc.;
        // run it through the same per-category filter as IFD0 so "keep thumbnail,
        // drop camera/datetimes" doesn't leak those via the thumbnail dir. The
        // IFD1 wrapper is kept (possibly empty) to hold the thumbnail pointers
        // that `to_bytes` synthesizes.
        let (ifd1, thumbnail) = match policy.thumbnail {
            Retention::Keep => (
                self.ifd1.as_ref().map(|d| {
                    d.iter()
                        .filter(|e| keep(e, false))
                        .cloned()
                        .collect::<Vec<_>>()
                }),
                self.thumbnail,
            ),
            Retention::Discard | _ => (None, None),
        };
        Exif {
            order: self.order,
            had_prefix: self.had_prefix,
            ifd0,
            exif_ifd,
            gps_ifd,
            interop_ifd,
            ifd1,
            thumbnail,
            text_encoding: self.text_encoding,
        }
    }

    /// Set the IFD0 orientation tag value to `o` *if such an entry exists* (does
    /// not add one — a tag-less blob is left tag-less, matching `set_orientation`).
    /// Edits the parsed entry so a subsequent [`to_bytes`](Self::to_bytes) emits
    /// the reconciled value in a single serialize, no re-parse. Preserves the
    /// entry's TIFF type (SHORT/LONG); a non-integer carrier is left untouched.
    fn set_orientation_tag(&mut self, o: Orientation) {
        let order = self.order;
        let Some(entry) = self.ifd0.iter_mut().find(|e| e.tag == TAG_ORIENTATION) else {
            return;
        };
        // Non-integer orientation carriers are left untouched (reconciliation
        // rewrites the value, it doesn't repair a field it wasn't asked to
        // author). But when we DO rewrite the value, we author a single
        // element, so `count` must become 1 to match: leaving a malformed
        // source count (e.g. 20) next to a 1-element value yields an entry whose
        // declared `count × type_size` exceeds its data, which serializes as a
        // dangling out-of-line offset and is silently dropped on re-parse —
        // making `filtered` non-idempotent (`Some` → `None`) and losing the
        // orientation (fuzz zencodec#97).
        if let Some(value) = int_bytes(entry.kind, u32::from(o.to_exif()), order) {
            entry.value = value;
            entry.count = 1;
        }
    }

    /// Projected serialized length — exactly `self.to_bytes().len()`, computed
    /// without allocating the output.
    ///
    /// Lets a rewrite be size-checked *before* it allocates, so a malformed blob
    /// whose out-of-line values alias **overlapping** source windows (which the
    /// per-IFD exact-alias dedup in [`write_ifd`](Self::write_ifd) does not merge)
    /// can be rejected instead of amplifying the output ~1000× / overflowing the
    /// `u32` offsets. Must stay in lockstep with [`to_bytes`](Self::to_bytes)
    /// (guarded by `serialized_len_equals_to_bytes_len`).
    pub(crate) fn serialized_len(&self) -> usize {
        let ifd0_nptr = self.exif_ifd.is_some() as usize + self.gps_ifd.is_some() as usize;
        let interop = self.exif_ifd.as_ref().and(self.interop_ifd.as_ref());
        let ifd1_nptr = if self.thumbnail.is_some() { 2 } else { 0 };
        let block = |entries: &[Entry<'a>], nptr: usize| -> usize {
            2 + 12 * (entries.len() + nptr) + 4 + ext_size(entries)
        };
        let mut total = if self.had_prefix {
            EXIF_PREFIX.len()
        } else {
            0
        };
        total += TIFF_HEADER_SIZE + block(&self.ifd0, ifd0_nptr);
        if let Some(d) = &self.exif_ifd {
            total += block(d, interop.is_some() as usize);
        }
        if let Some(d) = interop {
            total += block(d, 0);
        }
        if let Some(d) = &self.gps_ifd {
            total += block(d, 0);
        }
        if let Some(d) = &self.ifd1 {
            total += block(d, ifd1_nptr);
        }
        if let Some(t) = self.thumbnail {
            total += t.len();
        }
        total
    }

    /// Serialize to a valid TIFF, recomputing every offset. Preserves the
    /// source byte order and `Exif\0\0` framing.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.serialized_len());
        if self.had_prefix {
            out.extend_from_slice(EXIF_PREFIX);
        }
        // All stored offsets are TIFF-relative (origin = the byte after any
        // `Exif\0\0` prefix), so they're computed from `TIFF_HEADER_SIZE`, not
        // from the prefixed buffer position.

        // Synthesized structural pointers per IFD (tag → kind always LONG).
        let ifd0_ptrs = {
            let mut v = Vec::new();
            if self.exif_ifd.is_some() {
                v.push(TAG_EXIF_IFD);
            }
            if self.gps_ifd.is_some() {
                v.push(TAG_GPS_IFD);
            }
            v
        };
        // The Interop pointer lives in the Exif IFD; without an Exif IFD there
        // is nowhere to write it (parse never produces that shape).
        let interop = self.exif_ifd.as_ref().and(self.interop_ifd.as_ref());
        let exif_nptr = interop.is_some() as usize;
        let ifd1_ptrs: &[u16] = if self.thumbnail.is_some() {
            &[TAG_THUMB_OFFSET, TAG_THUMB_LENGTH]
        } else {
            &[]
        };

        // Block sizes (entry table + ext data), pointers counted in the table.
        // `ext_size` is the *deduplicated* out-of-line size, matching what
        // `write_ifd` emits.
        let sz = |entries: &[Entry<'a>], nptr: usize| -> (usize, usize) {
            let table = 2 + 12 * (entries.len() + nptr) + 4;
            (table, ext_size(entries))
        };

        let (t0, x0) = sz(&self.ifd0, ifd0_ptrs.len());
        let mut cursor = TIFF_HEADER_SIZE + t0 + x0;
        let exif_off = self.exif_ifd.as_ref().map(|d| {
            let o = cursor;
            let (t, x) = sz(d, exif_nptr);
            cursor += t + x;
            o
        });
        let interop_off = interop.map(|d| {
            let o = cursor;
            let (t, x) = sz(d, 0);
            cursor += t + x;
            o
        });
        let gps_off = self.gps_ifd.as_ref().map(|d| {
            let o = cursor;
            let (t, x) = sz(d, 0);
            cursor += t + x;
            o
        });
        let ifd1_off = self.ifd1.as_ref().map(|d| {
            let o = cursor;
            let (t, x) = sz(d, ifd1_ptrs.len());
            cursor += t + x;
            o
        });
        let thumb_off = self.thumbnail.map(|t| {
            let o = cursor;
            cursor += t.len();
            o
        });

        // Header.
        match self.order {
            ByteOrder::Little => out.extend_from_slice(b"II"),
            ByteOrder::Big => out.extend_from_slice(b"MM"),
        }
        self.put16(&mut out, 42);
        self.put32(&mut out, (TIFF_HEADER_SIZE) as u32);

        // IFD0 (with Exif/GPS pointers; next → IFD1).
        let mut ifd0_ptr_vals = Vec::new();
        if let Some(o) = exif_off {
            ifd0_ptr_vals.push((TAG_EXIF_IFD, o as u32));
        }
        if let Some(o) = gps_off {
            ifd0_ptr_vals.push((TAG_GPS_IFD, o as u32));
        }
        self.write_ifd(
            &mut out,
            &self.ifd0,
            &ifd0_ptr_vals,
            TIFF_HEADER_SIZE + t0,
            ifd1_off.unwrap_or(0) as u32,
        );

        if let Some(d) = &self.exif_ifd {
            let mut pv = Vec::new();
            if let Some(o) = interop_off {
                pv.push((TAG_INTEROP_IFD, o as u32));
            }
            let eb = exif_off.unwrap() + 2 + 12 * (d.len() + exif_nptr) + 4;
            self.write_ifd(&mut out, d, &pv, eb, 0);
        }
        if let Some(d) = interop {
            let eb = interop_off.unwrap() + 2 + 12 * d.len() + 4;
            self.write_ifd(&mut out, d, &[], eb, 0);
        }
        if let Some(d) = &self.gps_ifd {
            let eb = gps_off.unwrap() + 2 + 12 * d.len() + 4;
            self.write_ifd(&mut out, d, &[], eb, 0);
        }
        if let Some(d) = &self.ifd1 {
            let mut pv = Vec::new();
            if let (Some(to), Some(t)) = (thumb_off, self.thumbnail) {
                pv.push((TAG_THUMB_OFFSET, to as u32));
                pv.push((TAG_THUMB_LENGTH, t.len() as u32));
            }
            let eb = ifd1_off.unwrap() + 2 + 12 * (d.len() + ifd1_ptrs.len()) + 4;
            self.write_ifd(&mut out, d, &pv, eb, 0);
        }
        if let Some(t) = self.thumbnail {
            out.extend_from_slice(t);
        }
        out
    }

    fn put16(&self, out: &mut Vec<u8>, v: u16) {
        match self.order {
            ByteOrder::Big => out.extend_from_slice(&v.to_be_bytes()),
            ByteOrder::Little => out.extend_from_slice(&v.to_le_bytes()),
        }
    }

    fn put32(&self, out: &mut Vec<u8>, v: u32) {
        match self.order {
            ByteOrder::Big => out.extend_from_slice(&v.to_be_bytes()),
            ByteOrder::Little => out.extend_from_slice(&v.to_le_bytes()),
        }
    }

    /// Write one IFD: `ptr_vals` are synthesized LONG entries (tag → value);
    /// `ext_base` is the TIFF-relative offset where this IFD's out-of-line
    /// values begin; `next` is the next-IFD offset.
    ///
    /// Entries are written tag-sorted, and out-of-line values are laid out in
    /// that **same** order (and deduplicated by alias). Matching the layout
    /// order to the write order makes `to_bytes` *canonical* — re-serializing
    /// its own output is a byte-exact fixpoint, so filtering is idempotent.
    fn write_ifd(
        &self,
        out: &mut Vec<u8>,
        entries: &[Entry<'a>],
        ptr_vals: &[(u16, u32)],
        ext_base: usize,
        next: u32,
    ) {
        // Merge real entries and synthesized pointers, sorted by tag.
        enum Item<'b, 'a> {
            Real(&'b Entry<'a>),
            Ptr(u16, u32),
        }
        let mut items: Vec<Item> = entries
            .iter()
            .map(Item::Real)
            .chain(ptr_vals.iter().map(|&(t, v)| Item::Ptr(t, v)))
            .collect();
        items.sort_by_key(|it| match it {
            Item::Real(e) => e.tag,
            Item::Ptr(t, _) => *t,
        });

        self.put16(out, items.len() as u16);
        // Lay out ext data in this (tag-sorted) write order, deduping aliases.
        let mut ext = Vec::new();
        let mut placed: Vec<(usize, usize, usize)> = Vec::new(); // (ptr, len, ext_off)
        for it in &items {
            match it {
                Item::Ptr(tag, val) => {
                    self.put16(out, *tag);
                    self.put16(out, TIFF_LONG);
                    self.put32(out, 1);
                    self.put32(out, *val);
                }
                Item::Real(e) => {
                    self.put16(out, e.tag);
                    self.put16(out, e.kind);
                    self.put32(out, e.count);
                    if e.value.len() <= 4 {
                        let mut v = [0u8; 4];
                        v[..e.value.len()].copy_from_slice(&e.value);
                        out.extend_from_slice(&v);
                    } else {
                        let (ptr, len) = (e.value.as_ptr() as usize, e.value.len());
                        let off = if let Some(&(.., o)) =
                            placed.iter().find(|&&(p, l, _)| p == ptr && l == len)
                        {
                            o
                        } else {
                            let o = ext.len();
                            ext.extend_from_slice(&e.value);
                            if ext.len() % 2 == 1 {
                                ext.push(0);
                            }
                            placed.push((ptr, len, o));
                            o
                        };
                        self.put32(out, (ext_base + off) as u32);
                    }
                }
            }
        }
        self.put32(out, next);
        out.extend_from_slice(&ext);
    }
}

/// Total out-of-line (>4-byte) byte size for one IFD, **deduplicating values
/// that alias the same source bytes** (so the count matches what `write_ifd`
/// emits). Order-independent — used by the layout pre-pass to size IFD blocks.
///
/// Dedup defends against a serializer memory-amplification DoS: a malformed
/// IFD can point hundreds of entries at one out-of-line blob (parse is
/// zero-copy, so they alias). Without dedup, `to_bytes` would copy that blob
/// once per entry — up to ~1000× blowup. With dedup the rewritten output is
/// bounded by the source size. Entries that merely have *equal content* at
/// *different* source locations are not merged (only true aliases are).
fn ext_size(entries: &[Entry<'_>]) -> usize {
    let mut total = 0usize;
    let mut placed: Vec<(usize, usize)> = Vec::new(); // (ptr, len)
    for e in entries {
        if e.value.len() <= 4 {
            continue;
        }
        let key = (e.value.as_ptr() as usize, e.value.len());
        if !placed.contains(&key) {
            total += align2(e.value.len());
            placed.push(key);
        }
    }
    total
}

fn align2(n: usize) -> usize {
    n + (n & 1)
}

/// Read a SHORT or LONG value as `u32` (for thumbnail length / offset).
fn read_uint(e: &Entry<'_>, order: ByteOrder) -> Option<u32> {
    match e.kind {
        TIFF_SHORT => rd16(&e.value, 0, order).map(u32::from),
        TIFF_LONG => rd32(&e.value, 0, order),
        _ => None,
    }
}

/// In-place orientation rewrite using an already-parsed [`Exif`] (avoids a second
/// parse when the caller already has one). Offset-preserving: the rest of `data`
/// is byte-identical.
fn set_orientation_with(data: &[u8], exif: &Exif<'_>, value: Orientation) -> Option<Vec<u8>> {
    let entry = exif.ifd0.iter().find(|e| e.tag == TAG_ORIENTATION)?;
    patch_inline_int(data, exif, entry, u32::from(value as u8))
}

/// Overwrite an inline SHORT/LONG entry's value in a copy of `data`.
fn patch_inline_int(data: &[u8], exif: &Exif<'_>, entry: &Entry<'_>, v: u32) -> Option<Vec<u8>> {
    let size = match entry.kind {
        TIFF_SHORT => 2usize,
        TIFF_LONG => 4,
        _ => return None, // non-integer orientation carrier — leave untouched
    };
    // Only patch an INLINE value (declared byte length <= 4, i.e. `count == 1`
    // for SHORT/LONG). An inline value's offset is always `entry_start + 8` —
    // entirely inside that entry's own 12-byte descriptor, which by
    // construction (fixed-stride entry table) can't alias anything else, so
    // the offset-preserving in-place patch below is provably safe.
    //
    // An OUT-OF-LINE value (malformed count, e.g. 256, or a spec-violating
    // count > 1) stores its offset as a raw attacker-controlled `u32` read
    // from the entry table — it can point ANYWHERE in the blob, including the
    // 8-byte TIFF header's own `ifd0_off` field or a sibling entry's
    // descriptor. This function does an offset-preserving byte patch — it
    // doesn't re-derive structural fields afterward — so patching such a
    // value can silently overwrite `ifd0_off` (making a re-parse read IFD0
    // from a different location) or a sibling entry's tag/kind/count
    // (making it resolve differently, or as a different tag, on re-parse).
    // Either way breaks `retain_reconciled`'s idempotence contract (fuzz
    // zencodec#96/#97 recurrence: `filtered EXIF not idempotent` /
    // `authored output not a serializer fixpoint`). Refuse to patch a
    // non-inline value — same fail-safe as an unusable (non-integer) carrier:
    // leave the tag untouched rather than risk corrupting structural bytes.
    if (entry.count as usize).saturating_mul(size) > 4 {
        return None;
    }
    // `value_offset` is relative to the TIFF; account for the optional prefix.
    let base = if exif.had_prefix {
        EXIF_PREFIX.len()
    } else {
        0
    };
    let off = base.checked_add(entry.value_offset)?;
    let mut out = data.to_vec();
    let dst = out.get_mut(off..off.checked_add(size)?)?;
    match exif.order {
        ByteOrder::Big => dst.copy_from_slice(&v.to_be_bytes()[4 - size..]),
        ByteOrder::Little => dst.copy_from_slice(&v.to_le_bytes()[..size]),
    }
    Some(out)
}

/// The raw bytes of a string-typed entry — ASCII (type 2) or UTF-8 (type 129,
/// Exif 2.32) — up to (not incl.) the first NUL. `None` if the tag is absent,
/// not a string type (a wrong-type field is ignored, not reinterpreted), or
/// empty.
fn ascii_bytes<'e>(entries: &'e [Entry<'_>], tag: u16) -> Option<&'e [u8]> {
    let e = entries.iter().find(|e| e.tag == tag)?;
    if e.kind != TIFF_ASCII && e.kind != TIFF_UTF8 {
        return None;
    }
    let value: &[u8] = &e.value;
    let end = value.iter().position(|&b| b == 0).unwrap_or(value.len());
    let bytes = &value[..end];
    if bytes.is_empty() { None } else { Some(bytes) }
}

/// Lossy-UTF-8 *view* of [`ascii_bytes`]. EXIF type-2 is spec'd 7-bit ASCII;
/// real files embed UTF-8/Latin-1, so valid UTF-8 (incl. ASCII) is borrowed
/// and invalid sequences (e.g. raw Latin-1 `0xA9`) become U+FFFD (owned). The
/// result is always a valid `str`; it is a read-only view and is never written
/// back (the filter preserves the original bytes verbatim).
fn ascii_value<'e>(entries: &'e [Entry<'_>], tag: u16) -> Option<Cow<'e, str>> {
    let bytes = ascii_bytes(entries, tag)?;
    Some(match core::str::from_utf8(bytes) {
        Ok(s) => Cow::Borrowed(s),
        Err(_) => Cow::Owned(alloc::string::String::from_utf8_lossy(bytes).into_owned()),
    })
}

/// Insert-or-replace a NUL-terminated string entry (Copyright, Artist, …) in an
/// IFD. The value is `text`'s UTF-8 bytes plus a trailing NUL (count includes
/// the NUL); the TIFF type is ASCII (2) or UTF-8 (129) per [`TextEncoding`]. The
/// owned `Cow` makes the entry independent of any source blob. An existing entry
/// with the same tag is overwritten in place (preserving IFD order); otherwise
/// the new entry is appended.
fn set_ifd0_string<'a>(entries: &mut Vec<Entry<'a>>, tag: u16, text: &str, encoding: TextEncoding) {
    let kind = match encoding {
        TextEncoding::Ascii => TIFF_ASCII,
        TextEncoding::Utf8 => TIFF_UTF8,
    };
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0); // NUL terminator; TIFF string count includes it.
    let entry = Entry {
        tag,
        kind,
        count: bytes.len() as u32,
        value: Cow::Owned(bytes),
        value_offset: 0, // injected entry: re-serialized by to_bytes, never rewritten in place
    };
    match entries.iter_mut().find(|e| e.tag == tag) {
        Some(slot) => *slot = entry,
        None => entries.push(entry),
    }
}

/// `v` encoded as an owned SHORT/LONG value in `order`; `None` for any other
/// TIFF type. Shared by the authoring setter ([`Exif::set_orientation`]) and
/// the reconciliation rewrite ([`Exif::set_orientation_tag`]).
fn int_bytes(kind: u16, v: u32, order: ByteOrder) -> Option<Cow<'static, [u8]>> {
    Some(Cow::Owned(match (kind, order) {
        (TIFF_SHORT, ByteOrder::Little) => (v as u16).to_le_bytes().to_vec(),
        (TIFF_SHORT, ByteOrder::Big) => (v as u16).to_be_bytes().to_vec(),
        (TIFF_LONG, ByteOrder::Little) => v.to_le_bytes().to_vec(),
        (TIFF_LONG, ByteOrder::Big) => v.to_be_bytes().to_vec(),
        _ => return None,
    }))
}

/// The canonical injected Orientation entry — 1-count SHORT, owned value.
fn orientation_entry<'a>(o: Orientation, order: ByteOrder) -> Entry<'a> {
    let v = u16::from(o.to_exif());
    Entry {
        tag: TAG_ORIENTATION,
        kind: TIFF_SHORT,
        count: 1,
        value: Cow::Owned(match order {
            ByteOrder::Little => v.to_le_bytes().to_vec(),
            ByteOrder::Big => v.to_be_bytes().to_vec(),
        }),
        value_offset: 0, // injected: re-serialized by to_bytes, never rewritten in place
    }
}

fn policy_keeps(policy: &ExifPolicy, c: Category) -> bool {
    match c {
        Category::Orientation => policy.orientation.keeps(),
        Category::Rights => policy.rights.keeps(),
        Category::Datetimes => policy.datetimes.keeps(),
        Category::TimeOffsets => policy.time_offsets.keeps(),
        Category::Camera => policy.camera.keeps(),
        Category::DeviceIds => policy.device_ids.keeps(),
        Category::CameraOwner => policy.camera_owner.keeps(),
        Category::ImageUniqueId => policy.image_unique_id.keeps(),
        Category::Color => policy.color.keeps(),
        Category::Other => policy.other.keeps(),
    }
}

/// Filter a parsed EXIF tree. Opaque offset-bearing metadata is not relocated.
pub fn filter<'a>(exif: &Exif<'a>, policy: &ExifPolicy) -> Exif<'a> {
    exif.filtered(policy)
}

/// Serialize a parsed EXIF tree. This is not byte-exact preservation.
pub fn serialize(exif: &Exif<'_>) -> Vec<u8> {
    exif.to_bytes()
}

/// Why [`upsert_orientation`] could not reconcile an EXIF/TIFF blob with the
/// requested [`Orientation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum OrientationError {
    /// Input is not a valid classic TIFF (magic `42`), is BigTIFF (magic `43`),
    /// or failed [`Exif::parse`].
    InvalidTiff,
    /// Input or canonical re-serialization exceeds classic TIFF's 32-bit offset
    /// range or the amplification safety cap.
    LimitExceeded,
}

impl core::fmt::Display for OrientationError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::InvalidTiff => "invalid or unsupported classic-TIFF EXIF blob",
            Self::LimitExceeded => "EXIF blob exceeds classic-TIFF size or amplification limits",
        })
    }
}

impl core::error::Error for OrientationError {}

impl zencodec::errors::CategorizedError for OrientationError {
    fn category(&self) -> zencodec::ErrorCategory {
        zencodec::ErrorCategory::Request(zencodec::errors::RequestError::Invalid(
            zencodec::errors::InvalidKind::Parameters,
        ))
    }

    fn codec_name(&self) -> Option<&'static str> {
        None
    }
}

/// Ensure an optional classic-TIFF/EXIF blob encodes `orientation` in IFD0 tag
/// `0x0112`, synthesizing or canonically re-serializing only when needed.
///
/// Designed for codecs and dispatchers whose display-orientation carrier is
/// EXIF (WebP, JPEG, PNG):
///
/// - **`data` is `None`:** returns `Ok(None)` for [`Orientation::Identity`], or
///   synthesizes [`zencodec::helpers::minimal_orientation_exif`] (26-byte raw
///   little-endian classic TIFF) for any other orientation.
/// - **Valid classic TIFF with no `0x0112` tag and `Identity`:** returns
///   [`Cow::Borrowed`] unchanged (zero-copy, preserves MakerNotes).
/// - **Valid classic TIFF with one inline scalar `0x0112` (`SHORT`/`LONG`,
///   `count == 1`):** borrows zero-copy on match, or copies once and patches
///   the inline bytes in place on mismatch (including clearing to `1` for
///   `Identity` and correcting out-of-range scalars). Preserves byte order,
///   width, any single `Exif\0\0` prefix, and opaque `MakerNote` bytes verbatim.
/// - **Tag-less non-`Identity`, unsorted IFD0, duplicate `0x0112`, or
///   non-scalar / non-integer `0x0112`:** rewrites cleanly through
///   [`Exif::filtered`] (`KEEP_ALL`) + [`Exif::set_orientation`] +
///   [`Exif::to_bytes`], preserving IFD0/Exif/GPS/Interop/IFD1/thumbnail while
///   dropping unrelocatable offset-bearing tags (`MakerNote`, `SubIFDs`,
///   strip/tile tables) and guarding against amplification / `u32` overflow.
/// - **Unparseable input / BigTIFF / >4 GiB:** returns [`OrientationError`].
///
/// Container framing (adding/stripping `Exif\0\0` or checking JPEG APP1's
/// 65,527-byte TIFF cap) stays with the caller.
pub fn upsert_orientation<'a>(
    data: Option<&'a [u8]>,
    orientation: Orientation,
) -> Result<Option<Cow<'a, [u8]>>, OrientationError> {
    let Some(bytes) = data else {
        return if orientation == Orientation::Identity {
            Ok(None)
        } else {
            Ok(Some(Cow::Owned(
                zencodec::helpers::minimal_orientation_exif(orientation).to_vec(),
            )))
        };
    };

    if bytes.len() > u32::MAX as usize {
        return Err(OrientationError::LimitExceeded);
    }

    let exif = Exif::parse(bytes).ok_or(OrientationError::InvalidTiff)?;

    let mut orient_entries = exif.ifd0.iter().filter(|e| e.tag == TAG_ORIENTATION);
    let first_orient = orient_entries.next();
    let has_duplicate_orient = orient_entries.next().is_some();

    let want = u32::from(orientation.to_exif());
    match (first_orient, has_duplicate_orient) {
        // Valid classic TIFF with no Orientation entry and caller wants Identity -> borrow.
        (None, false) if orientation == Orientation::Identity => {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        // Single inline scalar Orientation entry -> borrow on match, patch in place on mismatch.
        // Preserves MakerNote and all offsets byte-for-byte.
        (Some(entry), false)
            if entry.count == 1 && matches!(entry.kind, TIFF_SHORT | TIFF_LONG) =>
        {
            if read_uint(entry, exif.order) == Some(want) {
                return Ok(Some(Cow::Borrowed(bytes)));
            }
            if let Some(patched) = set_orientation_with(bytes, &exif, orientation) {
                return Ok(Some(Cow::Owned(patched)));
            }
        }
        _ => {}
    }

    // Tag-less non-Identity, duplicate 0x0112, or non-scalar/non-integer 0x0112:
    // canonically rewrite through the fuzz-hardened serializer.
    let mut rewritten = exif.filtered(&ExifPolicy::KEEP_ALL);
    let mut seen_orient = false;
    rewritten.ifd0.retain(|e| {
        if e.tag == TAG_ORIENTATION {
            if seen_orient {
                return false;
            }
            seen_orient = true;
        }
        true
    });
    rewritten.set_orientation(orientation);

    let cap = bytes
        .len()
        .saturating_mul(2)
        .saturating_add(1024)
        .min(u32::MAX as usize);
    if rewritten.serialized_len() > cap {
        return Err(OrientationError::LimitExceeded);
    }
    Ok(Some(Cow::Owned(rewritten.to_bytes())))
}

/// Apply an [`ExifPolicy`] to a TIFF/EXIF blob, returning the retained bytes.
///
/// - Keep-everything policy → [`Cow::Borrowed`] (source unchanged, zero-copy).
/// - Partial policy on parseable EXIF → [`Cow::Owned`] rewrite (or `None` if
///   nothing survives).
/// - Discard-everything policy → `None`.
/// - **Unparseable EXIF under a stripping policy → `None` (fail-safe).** If the
///   blob can't be parsed, the requested strip can't be verified, so the EXIF
///   is dropped rather than passed through — a passthrough could leak GPS /
///   camera data a lenient viewer might still read. (Orientation is unaffected:
///   it's carried separately on [`Metadata`](zencodec::Metadata).) A
///   keep-everything policy never reaches this path.
/// - **Oversize (> 4 GiB) under a stripping policy → `None` (fail-safe).** Such a
///   blob can't be safely rewritten (offsets are `u32`), so it is dropped rather
///   than passed through unfiltered — same reasoning as the unparseable case.
pub fn retain<'a>(src: &'a [u8], policy: &ExifPolicy) -> Option<Cow<'a, [u8]>> {
    retain_reconciled(src, policy, None)
}

/// [`retain`], but in the **same parse** also reconciles the embedded IFD0
/// orientation tag to `want` (when `Some`).
///
/// This is what [`crate::metadata::filter`] uses. Folding
/// the orientation reconcile in here collapses what was up to three
/// `Exif::parse` calls + two full-blob copies (filter, then a separate
/// parse-to-check + parse-and-rewrite) into **one parse and at most one
/// serialize**, with the same output:
///
/// - keep-everything + no orientation change → [`Cow::Borrowed`] (zero-copy);
/// - keep-everything + orientation change → byte-exact in-place tag rewrite
///   (or `Cow::Borrowed` if the tag already matches / is absent);
/// - partial policy → prune, set the tag on the parsed tree, serialize once.
///
/// `want = None` reproduces [`retain`] exactly. Fail-safe and oversize behavior
/// match [`retain`].
pub(crate) fn retain_reconciled<'a>(
    src: &'a [u8],
    policy: &ExifPolicy,
    want: Option<Orientation>,
) -> Option<Cow<'a, [u8]>> {
    if policy.discards_everything() {
        return None;
    }
    let keeps_all = policy.keeps_everything();
    // Keep-everything with no orientation change: zero-copy passthrough, no parse.
    if keeps_all && want.is_none() {
        return Some(Cow::Borrowed(src));
    }
    // A valid TIFF is ≤ 4 GiB (offsets are `u32`); a larger blob can't be safely
    // rewritten. Keep-everything passes through unchanged (skipping the orientation
    // fix rather than doing a multi-GiB copy); a stripping policy fails safe.
    if src.len() > u32::MAX as usize {
        return if keeps_all {
            Some(Cow::Borrowed(src))
        } else {
            None
        };
    }
    let Some(exif) = Exif::parse(src) else {
        // Unparseable: keep-everything passes through (can't verify, none asked);
        // a stripping policy fails safe (drop) — orientation lives on `Metadata`.
        return if keeps_all {
            Some(Cow::Borrowed(src))
        } else {
            None
        };
    };

    if keeps_all {
        // Nothing pruned — only maybe rewrite the orientation tag in place
        // (byte-exact except the value), reusing the parse we already have.
        match want {
            Some(o) if exif.orientation() != Some(o) => match set_orientation_with(src, &exif, o) {
                Some(v) => Some(Cow::Owned(v)),
                None => Some(Cow::Borrowed(src)), // tag-less / non-integer / unsafe-to-patch → unchanged
            },
            _ => Some(Cow::Borrowed(src)), // already matches, or absent → unchanged
        }
    } else {
        // Pruning rewrite: filter, set the tag on the tree, serialize once.
        let mut pruned = exif.filtered(policy);
        if let Some(o) = want {
            pruned.set_orientation_tag(o);
        }
        if pruned.ifd0.is_empty()
            && pruned.exif_ifd.is_none()
            && pruned.gps_ifd.is_none()
            && pruned.ifd1.is_none()
        {
            None
        } else {
            // Amplification / overflow guard. A faithful prune only *removes*
            // data, so its canonical re-serialization never exceeds the source
            // (a little slack covers per-value alignment padding). A malformed
            // blob that points many entries at overlapping source windows — which
            // the per-IFD exact-alias dedup does not coalesce — would instead blow
            // the output up ~1000× and push offsets past `u32`. Reject it (fail
            // safe: drop the EXIF) rather than OOM-aborting on an infallible `Vec`.
            let cap = src
                .len()
                .saturating_mul(2)
                .saturating_add(1024)
                .min(u32::MAX as usize);
            if pruned.serialized_len() > cap {
                return None;
            }
            Some(Cow::Owned(pruned.to_bytes()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn e(tag: u16, kind: u16, count: u32, value: &[u8]) -> Entry<'_> {
        Entry {
            tag,
            kind,
            count,
            value: Cow::Borrowed(value),
            value_offset: 0, // synthetic entries; only the rewrite path needs a real offset
        }
    }

    /// A full tree: IFD0 (Make + Orientation + Copyright) + Exif-IFD
    /// (DateTimeOriginal) + GPS-IFD + IFD1 thumbnail. Built directly (the test
    /// module sees private fields) and serialized by `to_bytes`.
    fn sample(order: ByteOrder, had_prefix: bool) -> alloc::vec::Vec<u8> {
        let ori: alloc::vec::Vec<u8> = match order {
            ByteOrder::Little => 6u16.to_le_bytes().to_vec(),
            ByteOrder::Big => 6u16.to_be_bytes().to_vec(),
        };
        // Leak-free: build owned then serialize; borrows live within this fn.
        let exif = Exif {
            order,
            had_prefix,
            ifd0: vec![
                e(TAG_MAKE, TIFF_ASCII, 4, b"Cam\0"),         // Make (camera)
                e(TAG_ORIENTATION, TIFF_SHORT, 1, &ori),      // Orientation=Rotate90
                e(TAG_COPYRIGHT, TIFF_ASCII, 7, b"(c) Me\0"), // Copyright (out-of-line)
            ],
            exif_ifd: Some(vec![e(TAG_DATETIME_ORIGINAL, TIFF_ASCII, 5, b"2020\0")]),
            gps_ifd: Some(vec![e(0x0001, TIFF_ASCII, 2, b"N\0")]), // GPSLatitudeRef
            interop_ifd: None,
            ifd1: Some(vec![]),
            thumbnail: Some(&[0xFF, 0xD8, 0xFF, 0xD9]),
            text_encoding: TextEncoding::Ascii,
        };
        exif.to_bytes()
    }

    #[test]
    fn round_trip_full_tree_little_endian() {
        let bytes = sample(ByteOrder::Little, false);
        let x = Exif::parse(&bytes).expect("parses");
        assert_eq!(x.order, ByteOrder::Little);
        assert_eq!(x.orientation(), Some(Orientation::Rotate90));
        assert_eq!(x.copyright().unwrap(), "(c) Me");
        assert!(x.has_gps());
        assert!(x.has_thumbnail());
        // Idempotent: re-serializing and re-parsing is stable.
        let bytes2 = x.to_bytes();
        let x2 = Exif::parse(&bytes2).expect("re-parses");
        assert_eq!(x2.orientation(), Some(Orientation::Rotate90));
        assert_eq!(x2.copyright().unwrap(), "(c) Me");
        assert!(x2.has_gps() && x2.has_thumbnail());
    }

    #[test]
    fn round_trip_big_endian() {
        let bytes = sample(ByteOrder::Big, false);
        let x = Exif::parse(&bytes).expect("parses");
        assert_eq!(x.order, ByteOrder::Big);
        assert_eq!(x.orientation(), Some(Orientation::Rotate90));
        assert_eq!(x.copyright().unwrap(), "(c) Me");
        assert!(x.has_gps() && x.has_thumbnail());
    }

    #[test]
    fn round_trip_with_exif_prefix_and_subifds() {
        // Exercises the offset fix: sub-IFD pointers must be TIFF-relative even
        // with an `Exif\0\0` prefix present.
        let bytes = sample(ByteOrder::Little, true);
        assert_eq!(&bytes[..6], b"Exif\0\0");
        let x = Exif::parse(&bytes).expect("parses");
        assert_eq!(x.orientation(), Some(Orientation::Rotate90));
        assert_eq!(x.copyright().unwrap(), "(c) Me");
        assert!(x.has_gps());
        assert!(x.has_thumbnail());
    }

    #[test]
    fn drop_gps_keeps_everything_else() {
        let bytes = sample(ByteOrder::Little, false);
        let x = Exif::parse(&bytes).unwrap();
        let p = ExifPolicy::KEEP_ALL.with_gps(Retention::Discard);
        let out = x.filtered(&p).to_bytes();
        let y = Exif::parse(&out).unwrap();
        assert!(!y.has_gps());
        assert!(y.has_thumbnail());
        assert_eq!(y.orientation(), Some(Orientation::Rotate90));
        assert_eq!(y.copyright().unwrap(), "(c) Me");
    }

    #[test]
    fn drop_thumbnail_keeps_everything_else() {
        let bytes = sample(ByteOrder::Little, false);
        let x = Exif::parse(&bytes).unwrap();
        let p = ExifPolicy::KEEP_ALL.with_thumbnail(Retention::Discard);
        let out = x.filtered(&p).to_bytes();
        let y = Exif::parse(&out).unwrap();
        assert!(!y.has_thumbnail());
        assert!(y.has_gps());
        assert_eq!(y.orientation(), Some(Orientation::Rotate90));
        assert_eq!(y.copyright().unwrap(), "(c) Me");
    }

    #[test]
    fn attributed_orientation_drops_camera_datetime_gps_thumbnail() {
        let bytes = sample(ByteOrder::Little, false);
        let x = Exif::parse(&bytes).unwrap();
        let out = x.filtered(&ExifPolicy::ATTRIBUTED_ORIENTATION).to_bytes();
        let y = Exif::parse(&out).unwrap();
        assert_eq!(y.orientation(), Some(Orientation::Rotate90));
        assert_eq!(y.copyright().unwrap(), "(c) Me");
        assert!(!y.has_gps());
        assert!(!y.has_thumbnail());
        // Camera (Make) and DateTimeOriginal gone.
        assert!(!out.windows(2).any(|w| w == TAG_MAKE.to_le_bytes()));
        assert!(
            !out.windows(2)
                .any(|w| w == TAG_DATETIME_ORIGINAL.to_le_bytes())
        );
    }

    #[test]
    fn retain_cow_behaviour() {
        let bytes = sample(ByteOrder::Little, false);
        // Keep everything → borrows source (zero-copy).
        assert!(matches!(
            retain(&bytes, &ExifPolicy::KEEP_ALL),
            Some(Cow::Borrowed(_))
        ));
        // Prune → owns a rewritten buffer.
        let p = ExifPolicy::KEEP_ALL.with_gps(Retention::Discard);
        assert!(matches!(retain(&bytes, &p), Some(Cow::Owned(_))));
        // Discard everything → None.
        assert!(retain(&bytes, &ExifPolicy::DISCARD_ALL).is_none());
    }

    #[test]
    fn out_of_line_copyright_relocates_correctly() {
        // A long copyright forces out-of-line storage; after a prune that
        // shifts layout, it must still resolve.
        let long = b"Copyright 2026 Lilith, all rights reserved worldwide.\0";
        let exif = Exif {
            order: ByteOrder::Little,
            had_prefix: false,
            ifd0: vec![
                e(0x010F, 2, 4, b"Cam\0"),
                e(TAG_COPYRIGHT, 2, long.len() as u32, long),
            ],
            exif_ifd: None,
            gps_ifd: None,
            interop_ifd: None,
            ifd1: None,
            thumbnail: None,
            text_encoding: TextEncoding::Ascii,
        };
        let pruned = exif.filtered(&ExifPolicy::KEEP_ALL.with_camera(Retention::Discard));
        let out = pruned.to_bytes();
        let y = Exif::parse(&out).unwrap();
        assert_eq!(
            y.copyright().unwrap(),
            "Copyright 2026 Lilith, all rights reserved worldwide."
        );
    }

    #[test]
    fn malformed_inputs_return_none() {
        assert!(Exif::parse(b"").is_none());
        assert!(Exif::parse(b"garbage").is_none());
        assert!(Exif::parse(&[0u8; 7]).is_none());
        // Good header, IFD0 offset past EOF.
        let mut bad = b"II".to_vec();
        bad.extend_from_slice(&42u16.to_le_bytes());
        bad.extend_from_slice(&9999u32.to_le_bytes());
        assert!(Exif::parse(&bad).is_none());
    }

    #[test]
    fn excessive_entry_count_rejected() {
        let mut bad = b"II".to_vec();
        bad.extend_from_slice(&42u16.to_le_bytes());
        bad.extend_from_slice(&8u32.to_le_bytes());
        bad.extend_from_slice(&60000u16.to_le_bytes()); // > MAX_IFD_ENTRIES
        assert!(Exif::parse(&bad).is_none());
    }

    // ── Edge cases (mined from reference EXIF parsers) ──────────────────────

    /// Little-endian TIFF, IFD0 at offset 8, given 12-byte entries + tail.
    fn le_ifd0(entries: &[[u8; 12]], next: u32, tail: &[u8]) -> alloc::vec::Vec<u8> {
        let mut v = vec![b'I', b'I', 0x2A, 0x00];
        v.extend_from_slice(&8u32.to_le_bytes());
        v.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for e in entries {
            v.extend_from_slice(e);
        }
        v.extend_from_slice(&next.to_le_bytes());
        v.extend_from_slice(tail);
        v
    }

    /// One little-endian IFD entry with an inline (≤4-byte) value.
    fn entry_inline(tag: u16, kind: u16, count: u32, val: [u8; 4]) -> [u8; 12] {
        let mut e = [0u8; 12];
        e[0..2].copy_from_slice(&tag.to_le_bytes());
        e[2..4].copy_from_slice(&kind.to_le_bytes());
        e[4..8].copy_from_slice(&count.to_le_bytes());
        e[8..12].copy_from_slice(&val);
        e
    }

    /// One little-endian IFD entry whose value lives out-of-line at `offset`.
    fn entry_offset(tag: u16, kind: u16, count: u32, offset: u32) -> [u8; 12] {
        entry_inline(tag, kind, count, offset.to_le_bytes())
    }

    #[test]
    fn orientation_as_rational_is_rejected() {
        // Orientation declared RATIONAL (type 5) → orientation() returns None
        // (only SHORT/LONG accepted), but the blob still parses.
        let e = entry_offset(TAG_ORIENTATION, 5, 1, 26); // 8-byte value in tail
        let blob = le_ifd0(&[e], 0, &[1, 0, 0, 0, 1, 0, 0, 0]);
        let x = Exif::parse(&blob).expect("parses");
        assert_eq!(x.orientation(), None);
    }

    #[test]
    fn ascii_no_nul_terminator_uses_whole_value() {
        let e = entry_inline(TAG_COPYRIGHT, TIFF_ASCII, 4, *b"abcd"); // no NUL
        let blob = le_ifd0(&[e], 0, &[]);
        assert_eq!(Exif::parse(&blob).unwrap().copyright().unwrap(), "abcd");
    }

    #[test]
    fn ascii_embedded_nul_truncates() {
        let e = entry_offset(TAG_COPYRIGHT, TIFF_ASCII, 6, 26);
        let blob = le_ifd0(&[e], 0, b"ab\0cd\0");
        assert_eq!(Exif::parse(&blob).unwrap().copyright().unwrap(), "ab");
    }

    #[test]
    fn ascii_leading_nul_is_none() {
        let e = entry_inline(TAG_COPYRIGHT, TIFF_ASCII, 1, [0, 0, 0, 0]);
        let blob = le_ifd0(&[e], 0, &[]);
        assert!(Exif::parse(&blob).unwrap().copyright().is_none());
    }

    #[test]
    fn latin1_copyright_decodes_lossy() {
        // 0xA9 is Latin-1 ©, invalid UTF-8 → U+FFFD via lossy decode.
        let e = entry_offset(TAG_COPYRIGHT, TIFF_ASCII, 5, 26);
        let blob = le_ifd0(&[e], 0, b"\xA9 Me\0");
        assert_eq!(
            Exif::parse(&blob).unwrap().copyright().unwrap(),
            "\u{FFFD} Me"
        );
    }

    #[test]
    fn utf8_copyright_decodes_borrowed() {
        // 0xC2 0xA9 is UTF-8 © → valid, returned borrowed.
        let e = entry_offset(TAG_COPYRIGHT, TIFF_ASCII, 6, 26);
        let blob = le_ifd0(&[e], 0, b"\xC2\xA9 Me\0");
        let x = Exif::parse(&blob).unwrap();
        assert_eq!(x.copyright().unwrap(), "© Me");
        assert!(matches!(x.copyright().unwrap(), Cow::Borrowed(_)));
    }

    #[test]
    fn copyright_wrong_type_is_ignored() {
        // Copyright tag declared SHORT (not ASCII) → copyright() returns None
        // rather than reinterpreting the bytes as a string.
        let e = entry_inline(TAG_COPYRIGHT, TIFF_SHORT, 1, [6, 0, 0, 0]);
        let blob = le_ifd0(&[e], 0, &[]);
        assert!(Exif::parse(&blob).unwrap().copyright().is_none());
    }

    #[test]
    fn count_type_size_overflow_entry_skipped_others_survive() {
        // An entry whose count × type_size overflows (or is absurdly large) is
        // skipped, not fatal — sibling entries still parse (graceful
        // degradation). Orientation here survives the bad RATIONAL entry.
        let ori = entry_inline(TAG_ORIENTATION, TIFF_SHORT, 1, [6, 0, 0, 0]);
        let bad = entry_offset(0x0111, 5, 0x8000_0000, 100); // huge RATIONAL
        let blob = le_ifd0(&[ori, bad], 0, &[]);
        let x = Exif::parse(&blob).expect("salvages the good entry");
        assert_eq!(x.orientation(), Some(Orientation::Rotate90));
    }

    #[test]
    fn unknown_tiff_type_entry_skipped() {
        // A future/unknown TIFF type (99) is skipped, not fatal.
        let ori = entry_inline(TAG_ORIENTATION, TIFF_SHORT, 1, [6, 0, 0, 0]);
        let weird = entry_inline(0x9999, 99, 1, [1, 2, 3, 4]);
        let blob = le_ifd0(&[ori, weird], 0, &[]);
        let x = Exif::parse(&blob).expect("salvages the good entry");
        assert_eq!(x.orientation(), Some(Orientation::Rotate90));
    }

    #[test]
    fn truncated_entry_table_salvages_prior_entries() {
        // IFD claims 2 entries but only 1 (+ a stub) is present: the readable
        // entry survives, the truncated one is dropped, no panic.
        let mut v = vec![b'I', b'I', 0x2A, 0x00];
        v.extend_from_slice(&8u32.to_le_bytes());
        v.extend_from_slice(&2u16.to_le_bytes()); // claims 2 entries
        v.extend_from_slice(&entry_inline(TAG_ORIENTATION, TIFF_SHORT, 1, [6, 0, 0, 0]));
        v.extend_from_slice(&[0xAA, 0xBB]); // truncated 2nd entry (only 2 of 12 bytes)
        let x = Exif::parse(&v).expect("salvages the readable entry");
        assert_eq!(x.orientation(), Some(Orientation::Rotate90));
    }

    #[test]
    fn unparseable_exif_under_stripping_policy_drops_fail_safe() {
        // Can't parse → can't verify the strip → drop (fail-safe), not pass
        // through. (A keep-everything policy never reaches this path.)
        assert!(
            retain(
                b"not a valid tiff blob",
                &ExifPolicy::ATTRIBUTED_ORIENTATION
            )
            .is_none()
        );
        // Keep-everything still passes through unchanged.
        let garbage = b"not a valid tiff blob";
        assert!(matches!(
            retain(garbage, &ExifPolicy::KEEP_ALL),
            Some(Cow::Borrowed(_))
        ));
    }

    #[test]
    fn exif_pointer_to_invalid_offset_is_swallowed() {
        // Exif-IFD pointer past EOF → exif_ifd None, IFD0 still readable.
        let ori = entry_inline(TAG_ORIENTATION, TIFF_SHORT, 1, [6, 0, 0, 0]);
        let ptr = entry_inline(TAG_EXIF_IFD, TIFF_LONG, 1, 0xFFFFu32.to_le_bytes());
        let blob = le_ifd0(&[ori, ptr], 0, &[]);
        let x = Exif::parse(&blob).expect("parses");
        assert_eq!(x.orientation(), Some(Orientation::Rotate90));
        assert!(!x.has_gps());
    }

    #[test]
    fn exif_pointer_cycle_to_ifd0_terminates() {
        // Exif-IFD pointer points back at IFD0 (offset 8). zencodec re-parses
        // IFD0 once as the child (no recursion into child pointers) → must
        // terminate, no hang/stack-overflow.
        let ori = entry_inline(TAG_ORIENTATION, TIFF_SHORT, 1, [6, 0, 0, 0]);
        let ptr = entry_inline(TAG_EXIF_IFD, TIFF_LONG, 1, 8u32.to_le_bytes());
        let blob = le_ifd0(&[ori, ptr], 0, &[]);
        let x = Exif::parse(&blob).expect("parses + terminates");
        assert_eq!(x.orientation(), Some(Orientation::Rotate90));
    }

    #[test]
    fn huge_thumbnail_1mb_round_trips_and_borrows() {
        let big = vec![0xABu8; 1 << 20]; // 1 MiB thumbnail
        let exif = Exif {
            order: ByteOrder::Little,
            had_prefix: false,
            ifd0: vec![e(TAG_ORIENTATION, TIFF_SHORT, 1, &[6, 0])],
            exif_ifd: None,
            gps_ifd: None,
            interop_ifd: None,
            ifd1: Some(vec![]),
            thumbnail: Some(&big),
            text_encoding: TextEncoding::Ascii,
        };
        let bytes = exif.to_bytes();
        let y = Exif::parse(&bytes).expect("parses");
        assert!(y.has_thumbnail());
        assert_eq!(y.thumbnail.unwrap().len(), 1 << 20);
        assert_eq!(y.thumbnail.unwrap(), &big[..]);
        // Keeping everything borrows the source — no copy of the 1 MiB payload.
        assert!(matches!(
            retain(&bytes, &ExifPolicy::KEEP_ALL),
            Some(Cow::Borrowed(_))
        ));
    }

    // ── Regressions for adversarial-review findings ─────────────────────────

    /// #4: a thumbnail whose length tag (0x0202) is encoded as SHORT (common in
    /// real cameras) must be recognized, not silently dropped.
    #[test]
    fn thumbnail_length_as_short_is_recognized() {
        // IFD0 @8 (orientation, next→IFD1@26); IFD1 @26 (0x0201 LONG offset=56,
        // 0x0202 SHORT length=4); thumbnail bytes @56.
        let mut v = vec![b'I', b'I', 0x2A, 0x00];
        v.extend_from_slice(&8u32.to_le_bytes());
        // IFD0: 1 entry, next = 26.
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&entry_inline(TAG_ORIENTATION, TIFF_SHORT, 1, [6, 0, 0, 0]));
        v.extend_from_slice(&26u32.to_le_bytes());
        // IFD1 @26: 2 entries, next = 0.
        v.extend_from_slice(&2u16.to_le_bytes());
        v.extend_from_slice(&entry_inline(
            TAG_THUMB_OFFSET,
            TIFF_LONG,
            1,
            56u32.to_le_bytes(),
        ));
        v.extend_from_slice(&entry_inline(TAG_THUMB_LENGTH, TIFF_SHORT, 1, [4, 0, 0, 0])); // SHORT!
        v.extend_from_slice(&0u32.to_le_bytes());
        // Thumbnail @56.
        v.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xD9]);

        let x = Exif::parse(&v).expect("parses");
        assert!(
            x.has_thumbnail(),
            "SHORT-length thumbnail must be recognized"
        );
        assert_eq!(x.thumbnail.unwrap(), &[0xFF, 0xD8, 0xFF, 0xD9]);
        assert_eq!(x.orientation(), Some(Orientation::Rotate90));
    }

    /// #1: many entries aliasing one out-of-line blob must not amplify the
    /// rewritten output (`ext_size` dedups true aliases).
    #[test]
    fn aliased_out_of_line_values_do_not_amplify() {
        // 40 "other"-category entries, ASCII count=100, all pointing at one
        // 100-byte blob in the tail (aliased after zero-copy parse).
        let n = 40u32;
        let blob_len = 100u32;
        let tail_off = 8 + 2 + 12 * n + 4;
        let entries: Vec<[u8; 12]> = (0..n)
            .map(|i| entry_offset(0x1000 + i as u16, TIFF_ASCII, blob_len, tail_off))
            .collect();
        let src = le_ifd0(&entries, 0, &vec![0x41u8; blob_len as usize]);

        let x = Exif::parse(&src).expect("parses");
        // Force a rewrite while keeping the aliased "other" entries.
        let policy = ExifPolicy::KEEP_ALL.with_gps(Retention::Discard);
        let out = x.filtered(&policy).to_bytes();
        // Deduped: one shared blob, not 40 copies. Without dedup this would be
        // ~40 × 100 = 4000+ bytes of ext; with it, ~100.
        assert!(
            out.len() < src.len() + 64,
            "amplification: {} vs src {}",
            out.len(),
            src.len()
        );
        assert!(Exif::parse(&out).is_some(), "rewritten output re-parses");
    }

    /// Sibling to the exact-alias test, for the case the per-IFD `(ptr,len)` dedup
    /// **cannot** catch: many entries whose out-of-line values are *overlapping,
    /// byte-shifted* windows of one region (distinct pointers). Re-serializing them
    /// faithfully would balloon the output ~13× and could push offsets past `u32`,
    /// so the rewrite path must reject the blob (fail-safe → `None`) rather than
    /// amplify on an infallible `Vec`.
    #[test]
    fn overlapping_window_values_rejected_not_amplified() {
        let k: u32 = 16;
        let win: u32 = 1024; // BYTE count → 1024-byte out-of-line value
        let vstart: u32 = 8 + 2 + 12 * k + 4; // where `le_ifd0` places the tail
        let entries: Vec<[u8; 12]> = (0..k)
            .map(|i| entry_offset(0xC000 + i as u16, TIFF_BYTE, win, vstart + i))
            .collect();
        let tail = vec![0xABu8; (k - 1 + win + 16) as usize];
        let src = le_ifd0(&entries, 0, &tail);

        let x = Exif::parse(&src).expect("malicious-but-parseable blob");
        assert_eq!(x.ifd0.len(), k as usize, "all overlapping entries parsed");
        // Distinct windows can't be deduped — `serialized_len` sees the blow-up
        // without allocating the (multi-MB in the wild) output.
        assert!(
            x.serialized_len() > src.len() * 3,
            "expected amplification: serialized_len {} vs src {}",
            x.serialized_len(),
            src.len()
        );
        // A stripping policy forces the rewrite; the guard must fail safe.
        let policy = ExifPolicy::KEEP_ALL.with_gps(Retention::Discard);
        assert_eq!(
            retain(&src, &policy),
            None,
            "amplifying blob must fail safe"
        );
    }

    /// The amplification guard relies on `serialized_len` being an exact preview of
    /// `to_bytes().len()` — verify they stay in lockstep across byte orders, the
    /// `Exif\0\0` prefix, and a pruned subset.
    #[test]
    fn serialized_len_equals_to_bytes_len() {
        for prefix in [false, true] {
            let bytes = sample(ByteOrder::Little, prefix);
            let x = Exif::parse(&bytes).expect("parses");
            assert_eq!(
                x.serialized_len(),
                x.to_bytes().len(),
                "full tree (prefix={prefix})"
            );
            let pruned = x.filtered(&ExifPolicy::KEEP_ALL.with_gps(Retention::Discard));
            assert_eq!(
                pruned.serialized_len(),
                pruned.to_bytes().len(),
                "pruned (prefix={prefix})"
            );
        }
        let be_bytes = sample(ByteOrder::Big, false);
        let be = Exif::parse(&be_bytes).expect("parses");
        assert_eq!(
            be.serialized_len(),
            be.to_bytes().len(),
            "big-endian full tree"
        );
    }

    #[test]
    fn has_camera_and_datetimes_classify_and_filter() {
        // `sample()` carries Make (camera, IFD0) + DateTimeOriginal (datetimes,
        // Exif-IFD) — the categories the testkit privacy check now asserts removed.
        let bytes = sample(ByteOrder::Little, false);
        let x = Exif::parse(&bytes).expect("parses");
        assert!(x.has_camera(), "Make is the camera category");
        assert!(
            x.has_datetimes(),
            "DateTimeOriginal is the datetimes category"
        );
        let stripped = x.filtered(
            &ExifPolicy::KEEP_ALL
                .with_camera(Retention::Discard)
                .with_datetimes(Retention::Discard),
        );
        assert!(!stripped.has_camera(), "camera category dropped");
        assert!(!stripped.has_datetimes(), "datetimes category dropped");
    }

    /// #3: a structural sub-IFD pointer too short to hold a 4-byte offset is
    /// preserved as an ordinary entry, not silently dropped.
    #[test]
    fn short_subifd_pointer_is_preserved() {
        let ori = entry_inline(TAG_ORIENTATION, TIFF_SHORT, 1, [6, 0, 0, 0]);
        // 0x8769 as BYTE/count-1 → 1-byte value, not a usable pointer.
        let bad_ptr = entry_inline(TAG_EXIF_IFD, 1, 1, [1, 0, 0, 0]);
        let src = le_ifd0(&[ori, bad_ptr], 0, &[]);
        let x = Exif::parse(&src).expect("parses");
        assert_eq!(x.orientation(), Some(Orientation::Rotate90));
        let out = x.to_bytes();
        // The 0x8769 entry survived the round-trip (LE tag bytes 0x69, 0x87).
        assert!(out.windows(2).any(|w| w == TAG_EXIF_IFD.to_le_bytes()));
    }

    /// A structural sub-IFD pointer left un-extracted (malformed type) must NOT
    /// be re-emitted on a *filtering* rewrite: keeping it would write a dangling
    /// offset, and for a GPS/Exif pointer it leaves a stray pointer the policy
    /// meant to strip. (The pure-serialize `to_bytes` path preserves it, per
    /// `short_subifd_pointer_is_preserved`; the filter path cleans it up.)
    #[test]
    fn stray_structural_pointer_dropped_on_filtering_rewrite() {
        let ori = entry_inline(TAG_ORIENTATION, TIFF_SHORT, 1, [6, 0, 0, 0]);
        // 0x8825 (GPS) as SHORT/count-1: not an extractable 4-byte pointer, so it
        // survives parse sitting in IFD0 (classified Other).
        let bad_gps = entry_inline(TAG_GPS_IFD, TIFF_SHORT, 1, [1, 0, 0, 0]);
        let src = le_ifd0(&[ori, bad_gps], 0, &[]);
        let x = Exif::parse(&src).expect("parses");
        // A pruning policy (drops gps) forces a rewrite; the stray GPS pointer
        // must not be re-emitted as a dangling offset.
        let policy = ExifPolicy::KEEP_ALL.with_gps(Retention::Discard);
        let out = x.filtered(&policy).to_bytes();
        assert!(
            !out.windows(2).any(|w| w == TAG_GPS_IFD.to_le_bytes()),
            "stray GPS pointer must be dropped on a filtering rewrite, not left dangling"
        );
        assert_eq!(
            Exif::parse(&out).unwrap().orientation(),
            Some(Orientation::Rotate90),
            "real metadata still round-trips"
        );
    }

    /// `retain_reconciled` prunes AND reconciles orientation in one pass, with the
    /// same output the old retain-then-reparse-twice path produced.
    #[test]
    fn retain_reconciled_reconciles_in_one_pass() {
        let ori = entry_inline(TAG_ORIENTATION, TIFF_SHORT, 1, [6, 0, 0, 0]); // Rotate90
        let cr = entry_inline(TAG_COPYRIGHT, TIFF_ASCII, 3, [b'M', b'e', 0, 0]);
        let src = le_ifd0(&[ori, cr], 0, &[]);

        // Prune (drop gps → rewrite) + reconcile the tag to the field (baked upright).
        let policy = ExifPolicy::KEEP_ALL.with_gps(Retention::Discard);
        let out = retain_reconciled(&src, &policy, Some(Orientation::Identity)).expect("some");
        let x = Exif::parse(&out).unwrap();
        assert_eq!(
            x.orientation(),
            Some(Orientation::Identity),
            "tag reconciled"
        );
        assert_eq!(x.copyright().unwrap(), "Me", "rights preserved");

        // Keep-everything + tag already matches → zero-copy borrow (no rewrite).
        assert!(matches!(
            retain_reconciled(&src, &ExifPolicy::KEEP_ALL, Some(Orientation::Rotate90)),
            Some(Cow::Borrowed(_))
        ));
        // Keep-everything + mismatch → in-place owned rewrite.
        let fixed =
            retain_reconciled(&src, &ExifPolicy::KEEP_ALL, Some(Orientation::Rotate180)).unwrap();
        assert_eq!(
            Exif::parse(&fixed).unwrap().orientation(),
            Some(Orientation::Rotate180)
        );
        // want = None reproduces `retain` (keep-everything → borrow).
        assert!(matches!(
            retain_reconciled(&src, &ExifPolicy::KEEP_ALL, None),
            Some(Cow::Borrowed(_))
        ));
    }

    /// Encoding: a non-ASCII (Latin-1) copyright is exposed raw via
    /// `copyright_bytes`, viewed lossily via `copyright`, and — critically —
    /// survives a pruning rewrite **byte-exact** (no transcode, no corruption,
    /// no "fixing" to ASCII).
    #[test]
    fn non_ascii_copyright_preserved_byte_exact() {
        // 0xA9 = Latin-1 ©, invalid UTF-8.
        let e = entry_offset(TAG_COPYRIGHT, TIFF_ASCII, 5, 26);
        let src = le_ifd0(&[e], 0, b"\xA9 Me\0");
        let x = Exif::parse(&src).expect("parses");
        assert_eq!(x.copyright_bytes(), Some(&b"\xA9 Me"[..])); // exact bytes
        assert_eq!(x.copyright().unwrap(), "\u{FFFD} Me"); // lossy view

        // Force a rewrite that keeps rights (copyright). Bytes must be preserved
        // verbatim — NOT transcoded to the UTF-8 of U+FFFD.
        let policy = ExifPolicy::KEEP_ALL.with_gps(Retention::Discard);
        let out = x.filtered(&policy).to_bytes();
        let y = Exif::parse(&out).expect("re-parses");
        assert_eq!(
            y.copyright_bytes(),
            Some(&b"\xA9 Me"[..]),
            "Latin-1 copyright must round-trip byte-exact, not transcode"
        );
    }

    /// Canonicalization (regression for a fuzz-found non-idempotence):
    /// `to_bytes` is a byte-exact fixpoint even when input entries are not
    /// tag-sorted and carry out-of-line values — the ext layout follows the
    /// tag-sorted write order, so re-serializing the output reproduces it and
    /// filtering is idempotent.
    #[test]
    fn to_bytes_is_canonical_fixpoint() {
        let va = [0xAAu8; 10];
        let vb = [0xBBu8; 10];
        // Descending tag order (unsorted), both out-of-line (>4 bytes).
        let x = Exif {
            order: ByteOrder::Little,
            had_prefix: false,
            ifd0: vec![
                e(0x0200, TIFF_ASCII, 10, &va),
                e(0x0100, TIFF_ASCII, 10, &vb),
            ],
            exif_ifd: None,
            gps_ifd: None,
            interop_ifd: None,
            ifd1: None,
            thumbnail: None,
            text_encoding: TextEncoding::Ascii,
        };
        let b1 = x.to_bytes();
        let b2 = Exif::parse(&b1).expect("re-parses").to_bytes();
        assert_eq!(b1, b2, "to_bytes must be a byte-exact fixpoint (canonical)");
    }

    /// Exif 2.32 / CIPA DC-008 Table 6: Copyright/Artist may be **UTF-8**
    /// (type 129), not just ASCII (type 2). A UTF-8-typed Copyright must parse,
    /// read as Unicode, and round-trip (type + bytes preserved) — not get
    /// dropped as an unknown type.
    #[test]
    fn utf8_typed_copyright_parses_and_round_trips() {
        // "© Me\0" = C2 A9 20 4D 65 00 (6 bytes incl. NUL), stored out-of-line.
        let e = entry_offset(TAG_COPYRIGHT, TIFF_UTF8, 6, 26);
        let blob = le_ifd0(&[e], 0, b"\xC2\xA9 Me\0");
        let x = Exif::parse(&blob).expect("parses UTF-8-typed copyright");
        assert_eq!(x.copyright().unwrap(), "© Me");
        assert!(matches!(x.copyright().unwrap(), Cow::Borrowed(_))); // valid UTF-8
        let out = x.to_bytes();
        let y = Exif::parse(&out).expect("re-parses");
        assert_eq!(y.copyright().unwrap(), "© Me");
        assert_eq!(y.copyright_bytes(), Some(&b"\xC2\xA9 Me"[..]));
        // The UTF-8 type (129 → LE 0x81,0x00) survived the round-trip.
        assert!(out.windows(2).any(|w| w == TIFF_UTF8.to_le_bytes()));
    }

    /// Filtering is idempotent: re-filtering the result with the same policy
    /// yields byte-identical EXIF (relies on the canonical `to_bytes`).
    #[test]
    fn filtering_is_idempotent() {
        let src = sample(ByteOrder::Little, false);
        let policy = ExifPolicy::KEEP_ALL.with_gps(Retention::Discard);
        let once = match retain(&src, &policy) {
            Some(c) => c.into_owned(),
            None => return,
        };
        let twice = retain(&once, &policy).map(|c| c.into_owned());
        assert_eq!(Some(once), twice, "filtering must be idempotent");
    }

    /// Attribution vs device identity: the Exif-IFD creator/owner *name* tags
    /// (Photographer 0xA437, etc.) are `Rights` — a rights-keeping policy keeps
    /// them — while device tags (BodySerialNumber 0xA431) are `Camera` and get
    /// stripped. (Regression for the copyright-owner-vs-string classification.)
    #[test]
    fn attribution_tags_kept_device_tags_dropped() {
        let exif = Exif {
            order: ByteOrder::Little,
            had_prefix: false,
            ifd0: vec![e(TAG_ORIENTATION, TIFF_SHORT, 1, &[6, 0])],
            exif_ifd: Some(vec![
                e(TAG_BODY_SERIAL_NUMBER, TIFF_ASCII, 4, b"SN1\0"), // → Camera
                e(TAG_PHOTOGRAPHER, TIFF_ASCII, 4, b"Me\0\0"),      // → Rights
            ]),
            gps_ifd: None,
            interop_ifd: None,
            ifd1: None,
            thumbnail: None,
            text_encoding: TextEncoding::Ascii,
        };
        // Web keeps orientation + rights, drops camera/device.
        let out = exif
            .filtered(&ExifPolicy::ATTRIBUTED_ORIENTATION)
            .to_bytes();
        assert!(
            out.windows(2).any(|w| w == TAG_PHOTOGRAPHER.to_le_bytes()),
            "Photographer (attribution) must survive a rights policy"
        );
        assert!(
            !out.windows(2)
                .any(|w| w == TAG_BODY_SERIAL_NUMBER.to_le_bytes()),
            "BodySerialNumber (device identity) must be stripped"
        );
    }

    // ── Editing: set_copyright / set_artist (Exif 2.x ASCII vs Exif 3.0 UTF-8) ─

    /// One orientation-only IFD0 blob, for insert tests.
    fn orientation_only() -> alloc::vec::Vec<u8> {
        le_ifd0(
            &[entry_inline(TAG_ORIENTATION, TIFF_SHORT, 1, [6, 0, 0, 0])],
            0,
            &[],
        )
    }

    /// Insert a Copyright into a blob that had none, as Exif 2.x ASCII (type 2).
    /// Round-trips through serialize → parse; the other tags are untouched.
    #[test]
    fn set_copyright_inserts_ascii_type2() {
        let blob = orientation_only();
        let mut x = Exif::parse(&blob).unwrap();
        assert!(x.copyright().is_none());
        x.set_copyright("(c) 2026 Lilith");
        let out = x.to_bytes();
        let y = Exif::parse(&out).unwrap();
        assert_eq!(y.copyright().unwrap(), "(c) 2026 Lilith");
        assert_eq!(y.copyright_bytes(), Some(&b"(c) 2026 Lilith"[..]));
        assert_eq!(y.orientation(), Some(Orientation::Rotate90)); // unchanged
        // Stored as ASCII (type 2 → LE 0x02,0x00).
        assert!(out.windows(2).any(|w| w == TIFF_ASCII.to_le_bytes()));
    }

    /// Set a Copyright as Exif 3.0 UTF-8 (type 129); the declared type survives.
    #[test]
    fn set_copyright_utf8_writes_type129() {
        // Exif 3.0 / type-129 blob (the explicit opt-in).
        let mut x = Exif::new(TextEncoding::Utf8);
        x.set_copyright("© 2026 Lilith");
        let out = x.to_bytes();
        let y = Exif::parse(&out).unwrap();
        assert_eq!(y.copyright().unwrap(), "© 2026 Lilith");
        // UTF-8 type (129 → LE 0x81,0x00) is what was written.
        assert!(out.windows(2).any(|w| w == TIFF_UTF8.to_le_bytes()));
    }

    /// Setting Copyright replaces an existing entry in place (no duplicate).
    #[test]
    fn set_copyright_replaces_existing() {
        let src = sample(ByteOrder::Little, false); // has "(c) Me"
        let mut x = Exif::parse(&src).unwrap();
        assert_eq!(x.copyright().unwrap(), "(c) Me");
        x.set_copyright("(c) New Owner");
        let out = x.to_bytes();
        let y = Exif::parse(&out).unwrap();
        assert_eq!(y.copyright().unwrap(), "(c) New Owner");
        let n = y.ifd0.iter().filter(|e| e.tag == TAG_COPYRIGHT).count();
        assert_eq!(n, 1, "must replace, not duplicate");
    }

    /// Exif 2.x ASCII shoehorns UTF-8 bytes into the type-2 field (the de-facto
    /// convention): the bytes are the string's UTF-8, the type stays 2, and the
    /// value reads back as the same Unicode.
    #[test]
    fn set_copyright_ascii_carries_utf8_bytes_defacto() {
        let blob = orientation_only();
        let mut x = Exif::parse(&blob).unwrap();
        x.set_copyright("© Лилит"); // non-ASCII into type 2
        let out = x.to_bytes();
        let y = Exif::parse(&out).unwrap();
        assert_eq!(y.copyright_bytes(), Some("© Лилит".as_bytes()));
        assert_eq!(y.copyright().unwrap(), "© Лилит"); // valid UTF-8 → reads back
        assert!(out.windows(2).any(|w| w == TIFF_ASCII.to_le_bytes()));
    }

    /// `set_artist` mirrors `set_copyright` and lands in the `rights` category
    /// (kept by a rights-keeping policy, dropped when rights are discarded).
    #[test]
    fn set_artist_round_trips_and_is_rights() {
        let blob = orientation_only();
        let mut x = Exif::parse(&blob).unwrap();
        x.set_artist("Lilith");
        let out = x.to_bytes();
        let y = Exif::parse(&out).unwrap();
        assert_eq!(y.artist().unwrap(), "Lilith");
        let kept = y.filtered(&ExifPolicy::ATTRIBUTED_ORIENTATION).to_bytes();
        assert!(Exif::parse(&kept).unwrap().artist().is_some());
        let dropped = y
            .filtered(&ExifPolicy::KEEP_ALL.with_rights(Retention::Discard))
            .to_bytes();
        assert!(Exif::parse(&dropped).unwrap().artist().is_none());
    }

    /// An edited (owned) entry survives a layout-shifting rewrite: the value is
    /// owned, not aliased to a source offset, so the serializer relocates it like
    /// any other out-of-line value.
    #[test]
    fn edited_copyright_survives_filter_rewrite() {
        let src = sample(ByteOrder::Little, false);
        let mut x = Exif::parse(&src).unwrap();
        let long = "Copyright 2026 Lilith River — all rights reserved worldwide.";
        x.set_copyright(long); // long → out-of-line
        let out = x
            .filtered(&ExifPolicy::KEEP_ALL.with_gps(Retention::Discard))
            .to_bytes();
        let y = Exif::parse(&out).unwrap();
        assert_eq!(y.copyright().unwrap(), long);
        assert!(!y.has_gps());
        assert_eq!(y.orientation(), Some(Orientation::Rotate90));
    }

    /// Editing then serializing stays canonical (a byte-exact fixpoint), so an
    /// edited blob filters idempotently like a parsed one.
    #[test]
    fn edited_to_bytes_is_canonical_fixpoint() {
        let blob = orientation_only();
        let mut x = Exif::parse(&blob).unwrap();
        x.set_copyright("(c) Me");
        let b1 = x.to_bytes();
        let b2 = Exif::parse(&b1).unwrap().to_bytes();
        assert_eq!(b1, b2, "edited output must be a canonical fixpoint");
    }

    // ── Privacy hardening (MakerNote / SubIFDs / IFD1) ───────────────────────

    /// MakerNote (0x927C) is opaque and can embed GPS/serials; it must drop when
    /// GPS is stripped even if the `camera` category is kept (it can't be
    /// selectively scrubbed), and stay when both camera and gps are kept.
    #[test]
    fn makernote_dropped_when_gps_stripped_even_if_camera_kept() {
        let exif = Exif {
            order: ByteOrder::Little,
            had_prefix: false,
            ifd0: vec![
                e(TAG_ORIENTATION, TIFF_SHORT, 1, &[6, 0]),
                e(TAG_MAKER_NOTE, TIFF_UNDEFINED, 8, b"MAKER\0\0\0"),
            ],
            exif_ifd: None,
            gps_ifd: None,
            interop_ifd: None,
            ifd1: None,
            thumbnail: None,
            text_encoding: TextEncoding::Ascii,
        };
        // Keep camera, drop GPS → MakerNote must be gone (could carry location).
        let stripped = exif
            .filtered(&ExifPolicy::KEEP_ALL.with_gps(Retention::Discard))
            .to_bytes();
        assert!(
            !stripped
                .windows(2)
                .any(|w| w == TAG_MAKER_NOTE.to_le_bytes()),
            "MakerNote must be stripped when GPS is dropped"
        );
        // Even with camera+gps kept, pruning `other` forces a rewrite that would
        // relocate the opaque MakerNote and break its maker-internal offsets — so
        // a pruning rewrite drops it rather than emit a corrupted block.
        let pruned = exif
            .filtered(&ExifPolicy::KEEP_ALL.with_other(Retention::Discard))
            .to_bytes();
        assert!(
            !pruned.windows(2).any(|w| w == TAG_MAKER_NOTE.to_le_bytes()),
            "MakerNote dropped on a pruning rewrite (can't safely relocate)"
        );
        // Byte-exact preservation is the no-prune path: retain(KEEP_ALL) returns
        // the blob untouched, MakerNote intact.
        let blob = exif.to_bytes();
        let kept = retain(&blob, &ExifPolicy::KEEP_ALL).expect("keep-all");
        assert!(
            matches!(kept, Cow::Borrowed(_))
                && kept.windows(2).any(|w| w == TAG_MAKER_NOTE.to_le_bytes()),
            "MakerNote preserved byte-exact under keep-everything (no rewrite)"
        );
    }

    /// An unmodeled SubIFDs pointer (0x014A) is dropped on a rewrite rather than
    /// left as a dangling offset; the rest of IFD0 survives.
    #[test]
    fn subifds_pointer_dropped_on_rewrite() {
        let exif = Exif {
            order: ByteOrder::Little,
            had_prefix: false,
            ifd0: vec![
                e(TAG_ORIENTATION, TIFF_SHORT, 1, &[6, 0]),
                e(TAG_SUBIFDS, TIFF_LONG, 1, &[0x40, 0, 0, 0]),
            ],
            exif_ifd: None,
            gps_ifd: None,
            interop_ifd: None,
            ifd1: None,
            thumbnail: None,
            text_encoding: TextEncoding::Ascii,
        };
        let out = exif
            .filtered(&ExifPolicy::KEEP_ALL.with_gps(Retention::Discard))
            .to_bytes();
        assert!(
            !out.windows(2).any(|w| w == TAG_SUBIFDS.to_le_bytes()),
            "SubIFDs pointer must be dropped on rewrite (would dangle)"
        );
        assert_eq!(
            Exif::parse(&out).unwrap().orientation(),
            Some(Orientation::Rotate90)
        );
    }

    /// IFD1 (thumbnail dir) entries obey categories: keep the thumbnail image but
    /// drop camera → the thumbnail survives while IFD1's Make is stripped.
    #[test]
    fn ifd1_entries_filtered_by_category() {
        let exif = Exif {
            order: ByteOrder::Little,
            had_prefix: false,
            ifd0: vec![e(TAG_ORIENTATION, TIFF_SHORT, 1, &[6, 0])],
            exif_ifd: None,
            gps_ifd: None,
            interop_ifd: None,
            ifd1: Some(vec![e(TAG_MAKE, TIFF_ASCII, 4, b"Cam\0")]), // camera tag in IFD1
            thumbnail: Some(&[0xFF, 0xD8, 0xFF, 0xD9]),
            text_encoding: TextEncoding::Ascii,
        };
        let out = exif
            .filtered(&ExifPolicy::KEEP_ALL.with_camera(Retention::Discard))
            .to_bytes();
        let y = Exif::parse(&out).unwrap();
        assert!(y.has_thumbnail(), "thumbnail image must be kept");
        assert!(
            !out.windows(2).any(|w| w == TAG_MAKE.to_le_bytes()),
            "IFD1 camera tag (Make) must be stripped"
        );
    }

    // ── From-scratch construction (Exif::new) ────────────────────────────────

    /// Build a fresh EXIF from nothing: new → set_copyright → to_bytes → parse.
    #[test]
    fn new_from_scratch_copyright_round_trips() {
        let mut exif = Exif::new(TextEncoding::Ascii);
        assert!(exif.copyright().is_none());
        exif.set_copyright("(c) 2026 Lilith");
        let blob = exif.to_bytes();
        let y = Exif::parse(&blob).expect("fresh blob parses");
        assert_eq!(y.copyright().unwrap(), "(c) 2026 Lilith");
        assert!(!y.has_gps() && !y.has_thumbnail());
        // Copyright is `rights`, so it survives even the web preset.
        let kept = y.filtered(&ExifPolicy::ATTRIBUTED_ORIENTATION).to_bytes();
        assert_eq!(
            Exif::parse(&kept).unwrap().copyright().unwrap(),
            "(c) 2026 Lilith"
        );
    }

    /// `Exif::default()` == empty `new()`, and an empty blob round-trips.
    #[test]
    fn new_default_empty_round_trips() {
        let blob = Exif::default().to_bytes();
        let y = Exif::parse(&blob).expect("empty blob parses");
        assert!(y.copyright().is_none() && !y.has_gps() && !y.has_thumbnail());
    }

    // ── Orientation injection (set_orientation) ──────────────────────────────

    /// From-scratch authoring: new → set_copyright + set_orientation →
    /// to_bytes — the "stamp Orientation + Copyright on an image that carried
    /// no EXIF" blob — parses back with both fields readable.
    #[test]
    fn set_orientation_adds_entry_from_scratch() {
        let mut exif = Exif::new(TextEncoding::Ascii);
        assert!(exif.orientation().is_none());
        exif.set_copyright("(c) Me");
        exif.set_orientation(Orientation::Rotate90);
        let blob = exif.to_bytes();
        let y = Exif::parse(&blob).expect("fresh blob parses");
        assert_eq!(y.orientation(), Some(Orientation::Rotate90));
        assert_eq!(y.copyright().unwrap(), "(c) Me");
        // The injected entry is the canonical 1-count SHORT, and authored
        // output is already a serializer fixpoint.
        let en = y.ifd0.iter().find(|e| e.tag == TAG_ORIENTATION).unwrap();
        assert_eq!((en.kind, en.count), (TIFF_SHORT, 1));
        assert_eq!(blob, y.to_bytes());
    }

    /// Replacing an existing tag preserves its TIFF type — SHORT stays SHORT,
    /// LONG stays LONG — and re-injecting after a policy dropped the tag
    /// exercises the add path on a big-endian tree.
    #[test]
    fn set_orientation_replaces_existing_preserving_kind() {
        let bytes = sample(ByteOrder::Big, false); // SHORT Orientation=Rotate90
        let mut x = Exif::parse(&bytes).unwrap();
        x.set_orientation(Orientation::Identity);
        let out = x.to_bytes();
        let y = Exif::parse(&out).unwrap();
        assert_eq!(y.orientation(), Some(Orientation::Identity));
        let en = y.ifd0.iter().find(|e| e.tag == TAG_ORIENTATION).unwrap();
        assert_eq!((en.kind, en.count), (TIFF_SHORT, 1));

        // Drop the tag, then inject into the (big-endian) tag-less tree.
        let mut nb = y.filtered(&ExifPolicy::KEEP_ALL.with_orientation(Retention::Discard));
        assert!(nb.orientation().is_none());
        nb.set_orientation(Orientation::Rotate180);
        let re = nb.to_bytes();
        assert_eq!(
            Exif::parse(&re).unwrap().orientation(),
            Some(Orientation::Rotate180)
        );

        // A LONG carrier (spec-tolerated) keeps its type on an explicit set.
        let mut long = Exif {
            order: ByteOrder::Little,
            had_prefix: false,
            ifd0: vec![e(TAG_ORIENTATION, TIFF_LONG, 1, &[3, 0, 0, 0])],
            exif_ifd: None,
            gps_ifd: None,
            interop_ifd: None,
            ifd1: None,
            thumbnail: None,
            text_encoding: TextEncoding::Ascii,
        };
        long.set_orientation(Orientation::Rotate180);
        let lb = long.to_bytes();
        let z = Exif::parse(&lb).unwrap();
        assert_eq!(z.orientation(), Some(Orientation::Rotate180));
        let en = z.ifd0.iter().find(|e| e.tag == TAG_ORIENTATION).unwrap();
        assert_eq!((en.kind, en.count), (TIFF_LONG, 1));
    }

    /// A malformed non-integer Orientation carrier is replaced by the canonical
    /// SHORT entry on an explicit set — an authoring API must make the value
    /// readable (contrast `set_orientation_tag`, which leaves such carriers
    /// alone during reconciliation).
    #[test]
    fn set_orientation_replaces_non_integer_carrier() {
        let mut exif = Exif {
            order: ByteOrder::Little,
            had_prefix: false,
            ifd0: vec![e(TAG_ORIENTATION, TIFF_ASCII, 2, b"6\0")],
            exif_ifd: None,
            gps_ifd: None,
            interop_ifd: None,
            ifd1: None,
            thumbnail: None,
            text_encoding: TextEncoding::Ascii,
        };
        assert!(exif.orientation().is_none(), "ASCII carrier is unreadable");
        exif.set_orientation(Orientation::Rotate270);
        let blob = exif.to_bytes();
        let y = Exif::parse(&blob).unwrap();
        assert_eq!(y.orientation(), Some(Orientation::Rotate270));
        let en = y.ifd0.iter().find(|e| e.tag == TAG_ORIENTATION).unwrap();
        assert_eq!((en.kind, en.count), (TIFF_SHORT, 1));
    }

    /// Regression for fuzz zencodec#97 (`Metadata::filtered` non-idempotent):
    /// the orientation-reconcile path (`set_orientation_tag`) must canonicalize
    /// `count` to 1 when it rewrites the value. A malformed source entry with
    /// `count > 1` left next to a 1-element value serializes as a dangling
    /// out-of-line offset that re-parse silently drops — so `filtered` went
    /// `Some` → `None` and lost the orientation on the second pass.
    #[test]
    fn reconcile_orientation_canonicalizes_count_97() {
        let mut x = Exif::new(TextEncoding::Ascii);
        // count=20 SHORT (40 declared bytes) but only a 2-byte value — exactly
        // the malformed shape the fuzzer produced.
        x.ifd0.push(e(TAG_ORIENTATION, TIFF_SHORT, 20, &[0, 1]));
        x.set_orientation_tag(Orientation::Rotate90);
        let en = x.ifd0.iter().find(|e| e.tag == TAG_ORIENTATION).unwrap();
        assert_eq!(en.count, 1, "reconcile must canonicalize orientation count");
        // Round-trips and is a serializer fixpoint (the property that broke).
        let b1 = x.to_bytes();
        let y = Exif::parse(&b1).expect("must re-parse");
        assert_eq!(y.orientation(), Some(Orientation::Rotate90));
        assert_eq!(b1, y.to_bytes(), "must be a serializer fixpoint");
    }

    /// Regression for fuzz zencodec#30/#96: when a GPS sub-IFD pointer is
    /// successfully extracted, a *duplicate* GPS pointer tag must not survive in
    /// IFD0 — else `to_bytes` re-emits it and on re-parse it shadows the
    /// synthesized pointer, dropping the real sub-IFD (gps presence drift) and
    /// breaking the serializer fixpoint. (A short/unusable pointer that was NOT
    /// extracted stays as data — see `short_subifd_pointer_is_preserved`.)
    #[test]
    fn duplicate_gps_pointer_stripped_on_parse_30() {
        // MM TIFF, IFD0 @ 8 with two LONG GPS pointers (both usable), each → an
        // empty GPS IFD. take_pointer extracts the first (gps_ifd = Some), so the
        // second is a duplicate that must be stripped. Offsets: IFD0 spans
        // 0x08..0x26 (count + 2×12 + next), empty GPS IFDs at 0x26 and 0x2c.
        let mut t = vec![b'M', b'M', 0, 0x2a, 0, 0, 0, 8];
        t.extend_from_slice(&[0, 2]); // 2 entries
        t.extend_from_slice(&[0x88, 0x25, 0, 4, 0, 0, 0, 1, 0, 0, 0, 0x26]); // GPS LONG -> 0x26
        t.extend_from_slice(&[0x88, 0x25, 0, 4, 0, 0, 0, 1, 0, 0, 0, 0x2c]); // GPS LONG -> 0x2c (dup)
        t.extend_from_slice(&[0, 0, 0, 0]); // IFD0 next = 0
        t.extend_from_slice(&[0, 0, 0, 0, 0, 0]); // empty GPS IFD @ 0x26 (count0, next0)
        t.extend_from_slice(&[0, 0, 0, 0, 0, 0]); // empty GPS IFD @ 0x2c
        let x = Exif::parse(&t).expect("fixture must parse");
        assert!(x.has_gps(), "first GPS pointer should be extracted");
        assert!(
            !x.ifd0.iter().any(|e| e.tag == TAG_GPS_IFD),
            "duplicate GPS structural tag leaked into ifd0"
        );
        let b1 = x.to_bytes();
        let y = Exif::parse(&b1).expect("must re-parse");
        assert_eq!(x.has_gps(), y.has_gps(), "gps presence must round-trip");
        assert_eq!(b1, y.to_bytes(), "must be a serializer fixpoint");
    }

    /// Regression: a *duplicate* Interop (0xA005) pointer tag inside the Exif
    /// sub-IFD silently shrank `exif_ifd` by one entry on every round-trip
    /// instead of stopping at a fixpoint — `take_pointer` only ever removed
    /// the FIRST 0xA005 match, leaving a second occurrence as ordinary data
    /// that got consumed one-at-a-time on each subsequent parse. Found by code
    /// audit while investigating the same "which pointer tags get the
    /// duplicate sweep" question for zencodec#114/#115 (which turned out
    /// unrelated: see their closing comments), not a fuzz finding. The Interop
    /// IFD is now modeled as a tree edge (the `color` category), so the sweep
    /// also guards the GPS/Exif "shadows the synthesized pointer" mechanism
    /// (zencodec#30/#107) for it; the unresolvable pointers here must leave
    /// `interop_ifd` empty rather than surface as data.
    #[test]
    fn duplicate_interop_pointer_stripped_on_parse() {
        // MM TIFF, IFD0 @ 8 with one Exif-IFD pointer -> 0x1a (26). The Exif
        // sub-IFD there carries TWO Interop (0xA005) entries with different
        // (deliberately unresolvable) garbage values, so we can tell which one
        // survives if the sweep doesn't fire.
        let mut t = vec![b'M', b'M', 0, 0x2a, 0, 0, 0, 8];
        t.extend_from_slice(&[0, 1]); // IFD0 count = 1
        t.extend_from_slice(&[0x87, 0x69, 0, 4, 0, 0, 0, 1, 0, 0, 0, 0x1a]); // EXIF_IFD LONG -> 0x1a
        t.extend_from_slice(&[0, 0, 0, 0]); // IFD0 next = 0
        t.extend_from_slice(&[0, 2]); // Exif sub-IFD count = 2
        t.extend_from_slice(&[0xA0, 0x05, 0, 4, 0, 0, 0, 1, 0xAA, 0xAA, 0xAA, 0xAA]); // Interop dup #1
        t.extend_from_slice(&[0xA0, 0x05, 0, 4, 0, 0, 0, 1, 0xBB, 0xBB, 0xBB, 0xBB]); // Interop dup #2
        t.extend_from_slice(&[0, 0, 0, 0]); // Exif sub-IFD next = 0
        assert_eq!(t.len(), 56);

        let x = Exif::parse(&t).expect("fixture must parse");
        let exif_ifd = x.exif_ifd.as_ref().expect("Exif sub-IFD must be extracted");
        assert!(
            !exif_ifd.iter().any(|e| e.tag == TAG_INTEROP_IFD),
            "duplicate Interop structural tag leaked into exif_ifd as data"
        );
        let b1 = x.to_bytes();
        let y = Exif::parse(&b1).expect("must re-parse");
        assert_eq!(b1, y.to_bytes(), "must be a serializer fixpoint");
    }

    /// The `color` category: ColorSpace / Gamma (Exif IFD) and the whole
    /// Interoperability sub-IFD are kept or dropped together, the Interop
    /// pointer is re-synthesized inside the Exif IFD (never left dangling),
    /// and keeping colour alone is enough to keep an otherwise-empty Exif IFD.
    #[test]
    fn color_category_keeps_or_drops_interop_and_colorspace_together() {
        // MM TIFF: IFD0 {Make} → Exif IFD {ColorSpace=0xFFFF, Gamma, Interop →}
        // → Interop IFD {InteropIndex "R03"}.
        let mut t = vec![b'M', b'M', 0, 0x2A, 0, 0, 0, 8];
        t.extend_from_slice(&[0, 2]); // IFD0 count
        t.extend_from_slice(&[0x01, 0x0F, 0, 2, 0, 0, 0, 4, b'C', b'a', b'm', 0]); // Make
        t.extend_from_slice(&[0x87, 0x69, 0, 4, 0, 0, 0, 1, 0, 0, 0, 38]); // Exif IFD → 38
        t.extend_from_slice(&[0, 0, 0, 0]);
        assert_eq!(t.len(), 38);
        t.extend_from_slice(&[0, 3]); // Exif IFD count
        t.extend_from_slice(&[0xA0, 0x01, 0, 3, 0, 0, 0, 1, 0xFF, 0xFF, 0, 0]); // ColorSpace
        t.extend_from_slice(&[0xA0, 0x05, 0, 4, 0, 0, 0, 1, 0, 0, 0, 80]); // Interop → 80
        t.extend_from_slice(&[0xA5, 0x00, 0, 5, 0, 0, 0, 1, 0, 0, 0, 84]); // Gamma → RATIONAL @ 84
        t.extend_from_slice(&[0, 0, 0, 0]);
        assert_eq!(t.len(), 80);
        // Interop IFD @ 80 — wait: put the Gamma rational first, at 80..88, and
        // the Interop IFD at 88 instead (rebuild the two offsets below).
        t.truncate(38);
        t.extend_from_slice(&[0, 3]);
        t.extend_from_slice(&[0xA0, 0x01, 0, 3, 0, 0, 0, 1, 0xFF, 0xFF, 0, 0]);
        t.extend_from_slice(&[0xA0, 0x05, 0, 4, 0, 0, 0, 1, 0, 0, 0, 88]);
        t.extend_from_slice(&[0xA5, 0x00, 0, 5, 0, 0, 0, 1, 0, 0, 0, 80]);
        t.extend_from_slice(&[0, 0, 0, 0]);
        t.extend_from_slice(&[0, 0, 0, 22, 0, 0, 0, 10]); // Gamma = 22/10 @ 80
        assert_eq!(t.len(), 88);
        t.extend_from_slice(&[0, 1]); // Interop IFD count
        t.extend_from_slice(&[0x00, 0x01, 0, 2, 0, 0, 0, 4, b'R', b'0', b'3', 0]);
        t.extend_from_slice(&[0, 0, 0, 0]);

        let x = Exif::parse(&t).expect("fixture parses");
        assert!(x.has_color());
        let interop = x.interop_ifd.as_ref().expect("Interop IFD modeled");
        assert_eq!(interop.len(), 1);
        assert_eq!(interop[0].tag, 0x0001);
        assert_eq!(&*interop[0].value, b"R03\0");
        assert!(
            !x.exif_ifd
                .as_ref()
                .unwrap()
                .iter()
                .any(|e| e.tag == TAG_INTEROP_IFD),
            "pointer must be a tree edge, not data"
        );

        // Keep colour only (everything else discarded): Exif IFD survives with
        // exactly ColorSpace + Gamma + the synthesized Interop pointer.
        let color_only = ExifPolicy::DISCARD_ALL.with_color(Retention::Keep);
        let kept = x.filtered(&color_only);
        assert!(kept.has_color());
        assert!(!kept.has_camera());
        let bytes = kept.to_bytes();
        let re = Exif::parse(&bytes).expect("rewrite parses");
        assert!(re.ifd0.is_empty(), "Make dropped");
        let exif_tags: Vec<u16> = re
            .exif_ifd
            .as_ref()
            .unwrap()
            .iter()
            .map(|e| e.tag)
            .collect();
        assert_eq!(exif_tags, vec![TAG_COLOR_SPACE, TAG_GAMMA]);
        assert_eq!(
            &*re.exif_ifd.as_ref().unwrap()[1].value,
            &[0, 0, 0, 22, 0, 0, 0, 10]
        );
        assert_eq!(&*re.interop_ifd.as_ref().unwrap()[0].value, b"R03\0");
        assert_eq!(bytes, re.to_bytes(), "fixpoint");
        assert_eq!(
            kept.serialized_len(),
            bytes.len(),
            "serialized_len tracks interop"
        );

        // Drop colour: ColorSpace, Gamma and the Interop IFD all go; with nothing
        // else in the Exif IFD the IFD itself goes too.
        let no_color = ExifPolicy::KEEP_ALL.with_color(Retention::Discard);
        let dropped = x.filtered(&no_color);
        assert!(!dropped.has_color());
        assert!(dropped.interop_ifd.is_none());
        assert!(dropped.exif_ifd.is_none());
        let dropped_bytes = dropped.to_bytes();
        let re = Exif::parse(&dropped_bytes).unwrap();
        assert!(!re.has_color());
        assert_eq!(re.ifd0.len(), 1, "Make kept");

        // Every retaining preset keeps it.
        for p in [
            ExifPolicy::KEEP_ALL,
            ExifPolicy::ATTRIBUTED_ORIENTATION,
            ExifPolicy::ORIENTATION_ONLY,
        ] {
            assert!(Exif::parse(&x.filtered(&p).to_bytes()).unwrap().has_color());
        }
        assert!(retain(&t, &ExifPolicy::DISCARD_ALL).is_none());
    }

    /// One entry from every retention category (and every sub-split a later
    /// refinement may introduce), so preset outputs can be pinned byte-for-byte:
    /// IFD0 {Make, Orientation, HostComputer, Copyright, DateTime} → Exif IFD
    /// {ExposureTime, DateTimeOriginal, OffsetTimeOriginal, ColorSpace,
    /// ImageUniqueID, BodySerialNumber, LensModel}.
    fn every_category_fixture() -> alloc::vec::Vec<u8> {
        let exif = Exif {
            order: ByteOrder::Big,
            had_prefix: false,
            ifd0: vec![
                e(TAG_MAKE, TIFF_ASCII, 4, b"Cam\0"),
                e(TAG_ORIENTATION, TIFF_SHORT, 1, &[0, 6]),
                e(TAG_HOST_COMPUTER, TIFF_ASCII, 5, b"host\0"),
                e(TAG_DATETIME, TIFF_ASCII, 20, b"2020:01:02 03:04:05\0"),
                e(TAG_COPYRIGHT, TIFF_ASCII, 7, b"(c) Me\0"),
            ],
            exif_ifd: Some(vec![
                e(0x829A, TIFF_RATIONAL, 1, &[0, 0, 0, 1, 0, 0, 0, 60]), // ExposureTime (other)
                e(
                    TAG_DATETIME_ORIGINAL,
                    TIFF_ASCII,
                    20,
                    b"2020:01:02 03:04:05\0",
                ),
                e(TAG_OFFSET_TIME_ORIGINAL, TIFF_ASCII, 7, b"+01:00\0"),
                e(TAG_COLOR_SPACE, TIFF_SHORT, 1, &[0, 1]),
                e(TAG_IMAGE_UNIQUE_ID, TIFF_ASCII, 9, b"deadbeef\0"),
                e(TAG_BODY_SERIAL_NUMBER, TIFF_ASCII, 7, b"SN0001\0"),
                e(TAG_LENS_MODEL, TIFF_ASCII, 5, b"Lens\0"),
            ]),
            gps_ifd: None,
            interop_ifd: None,
            ifd1: None,
            thumbnail: None,
            text_encoding: TextEncoding::Ascii,
        };
        exif.to_bytes()
    }

    fn unhex(h: &str) -> alloc::vec::Vec<u8> {
        (0..h.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&h[i..i + 2], 16).unwrap())
            .collect()
    }

    /// Historical removal chains remain byte-identical for this fixture.
    /// Privacy tightening of Keep and CameraOwnerName is exercised separately.
    #[test]
    fn legacy_discard_chains_do_not_reintroduce_identifiers() {
        let src = every_category_fixture();
        assert_eq!(
            src,
            unhex(
                "4d4d002a000000080006010f00020000000443616d00011200030000000100060000013200020000001400000056013c0002000000050000006a82980002000000070000007087690004000000010000007800000000323032303a30313a30322030333a30343a303500686f73740000286329204d6500000007829a000500000001000000d29003000200000014000000da9011000200000007000000eea00100030000000100010000a420000200000009000000f6a43100020000000700000100a4340002000000050000010800000000000000010000003c323032303a30313a30322030333a30343a3035002b30313a3030000064656164626565660000534e3030303100004c656e730000"
            ),
            "fixture drifted"
        );
        let cases: [(&str, ExifPolicy, &str); 5] = [
            (
                "KEEP_ALL",
                ExifPolicy::KEEP_ALL,
                "4d4d002a000000080006010f00020000000443616d00011200030000000100060000013200020000001400000056013c0002000000050000006a82980002000000070000007087690004000000010000007800000000323032303a30313a30322030333a30343a303500686f73740000286329204d6500000007829a000500000001000000d29003000200000014000000da9011000200000007000000eea00100030000000100010000a420000200000009000000f6a43100020000000700000100a4340002000000050000010800000000000000010000003c323032303a30313a30322030333a30343a3035002b30313a3030000064656164626565660000534e3030303100004c656e730000",
            ),
            (
                "ATTRIBUTED_ORIENTATION",
                ExifPolicy::ATTRIBUTED_ORIENTATION,
                "4d4d002a00000008000301120003000000010006000082980002000000070000003287690004000000010000003a00000000286329204d6500000001a0010003000000010001000000000000",
            ),
            (
                "ORIENTATION_ONLY",
                ExifPolicy::ORIENTATION_ONLY,
                "4d4d002a000000080002011200030000000100060000876900040000000100000026000000000001a0010003000000010001000000000000",
            ),
            (
                "KEEP_ALL.with_camera(Discard)",
                ExifPolicy::KEEP_ALL.with_camera(Retention::Discard),
                "4d4d002a00000008000401120003000000010006000001320002000000140000003e82980002000000070000005287690004000000010000005a00000000323032303a30313a30322030333a30343a303500286329204d6500000004829a000500000001000000909003000200000014000000989011000200000007000000aca0010003000000010001000000000000000000010000003c323032303a30313a30322030333a30343a3035002b30313a30300000",
            ),
            (
                "KEEP_ALL.with_datetimes(Discard)",
                ExifPolicy::KEEP_ALL.with_datetimes(Retention::Discard),
                "4d4d002a000000080005010f00020000000443616d00011200030000000100060000013c0002000000050000004a82980002000000070000005087690004000000010000005800000000686f73740000286329204d6500000005829a0005000000010000009aa00100030000000100010000a420000200000009000000a2a431000200000007000000aca434000200000005000000b400000000000000010000003c64656164626565660000534e3030303100004c656e730000",
            ),
        ];
        for (name, policy, golden) in cases {
            let out = retain(&src, &policy).unwrap_or_else(|| panic!("{name}: dropped"));
            assert_eq!(
                out.as_ref(),
                unhex(golden).as_slice(),
                "{name}: output changed"
            );
        }
        assert!(retain(&src, &ExifPolicy::DISCARD_ALL).is_none());
    }

    /// The refinements: serials/IDs and time offsets can be kept or dropped
    /// independently of the identity/timestamp tags they used to travel with.
    #[test]
    fn device_ids_and_time_offsets_are_independent_refinements() {
        let src = every_category_fixture();
        let tags = |bytes: &[u8]| -> alloc::vec::Vec<u16> {
            let x = Exif::parse(bytes).unwrap();
            let mut t: alloc::vec::Vec<u16> = x.ifd0.iter().map(|e| e.tag).collect();
            t.extend(x.exif_ifd.iter().flatten().map(|e| e.tag));
            t.sort_unstable();
            t
        };
        let has = |bytes: &[u8], tag: u16| tags(bytes).contains(&tag);

        // Identity without the unit identifiers.
        let p = ExifPolicy::KEEP_ALL.with_device_ids(Retention::Discard);
        let out = retain(&src, &p).unwrap();
        assert!(has(&out, TAG_MAKE) && has(&out, TAG_LENS_MODEL));
        for t in [TAG_HOST_COMPUTER, TAG_BODY_SERIAL_NUMBER] {
            assert!(!has(&out, t), "device id {t:#06x} leaked");
        }
        let x = Exif::parse(&out).unwrap();
        assert!(x.has_camera() && !x.has_device_ids());

        assert!(
            has(&out, TAG_IMAGE_UNIQUE_ID),
            "image identity is independent"
        );

        // Unit identifiers without the identity (an odd policy, but expressible).
        let p = ExifPolicy::KEEP_ALL
            .with_camera(Retention::Discard)
            .with_device_ids(Retention::Keep);
        let out = retain(&src, &p).unwrap();
        assert!(!has(&out, TAG_MAKE) && !has(&out, TAG_LENS_MODEL));
        assert!(has(&out, TAG_BODY_SERIAL_NUMBER) && has(&out, TAG_HOST_COMPUTER));
        let x = Exif::parse(&out).unwrap();
        assert!(x.has_camera() && x.has_device_ids());

        // Timestamps without the time zone, and vice versa.
        let p = ExifPolicy::KEEP_ALL.with_time_offsets(Retention::Discard);
        let out = retain(&src, &p).unwrap();
        assert!(has(&out, TAG_DATETIME_ORIGINAL) && !has(&out, TAG_OFFSET_TIME_ORIGINAL));
        let x = Exif::parse(&out).unwrap();
        assert!(x.has_datetimes() && !x.has_time_offsets());
        let p = ExifPolicy::KEEP_ALL
            .with_datetimes(Retention::Discard)
            .with_time_offsets(Retention::Keep);
        let out = retain(&src, &p).unwrap();
        assert!(!has(&out, TAG_DATETIME_ORIGINAL) && has(&out, TAG_OFFSET_TIME_ORIGINAL));

        // The old builders still take the whole family with them.
        assert_eq!(
            ExifPolicy::KEEP_ALL
                .with_camera(Retention::Discard)
                .device_ids,
            Retention::Discard
        );
        assert_eq!(
            ExifPolicy::KEEP_ALL
                .with_datetimes(Retention::Discard)
                .time_offsets,
            Retention::Discard
        );
        assert!(ExifPolicy::KEEP_ALL.keeps_everything());
        assert!(
            !ExifPolicy::KEEP_ALL
                .with_device_ids(Retention::Discard)
                .keeps_everything()
        );
    }

    /// `entries()` walks every directory in order, yields raw type/count/value
    /// and never the structural pointers.
    #[test]
    fn entries_iterates_every_directory_without_structural_pointers() {
        // Full tree: IFD0 + Exif + Interop + GPS + IFD1(thumbnail).
        let ori = 6u16.to_be_bytes();
        let exif = Exif {
            order: ByteOrder::Big,
            had_prefix: true,
            ifd0: vec![
                e(TAG_MAKE, TIFF_ASCII, 4, b"Cam\0"),
                e(TAG_ORIENTATION, TIFF_SHORT, 1, &ori),
            ],
            exif_ifd: Some(vec![e(TAG_COLOR_SPACE, TIFF_SHORT, 1, &[0, 1])]),
            gps_ifd: Some(vec![e(0x0001, TIFF_ASCII, 2, b"N\0")]),
            interop_ifd: Some(vec![e(0x0001, TIFF_ASCII, 4, b"R98\0")]),
            ifd1: Some(vec![e(TAG_SOFTWARE, TIFF_ASCII, 3, b"sw\0")]),
            thumbnail: Some(&[0xFF, 0xD8, 0xFF, 0xD9]),
            text_encoding: TextEncoding::Ascii,
        };
        let bytes = exif.to_bytes();
        let x = Exif::parse(&bytes).unwrap();
        let got: alloc::vec::Vec<(Ifd, u16, u16, u32, &[u8])> = x
            .entries()
            .map(|r| (r.ifd, r.tag, r.kind, r.count, r.value))
            .collect();
        assert_eq!(
            got,
            vec![
                (Ifd::Ifd0, TAG_MAKE, TIFF_ASCII, 4, &b"Cam\0"[..]),
                (Ifd::Ifd0, TAG_ORIENTATION, TIFF_SHORT, 1, &ori[..]),
                (Ifd::Exif, TAG_COLOR_SPACE, TIFF_SHORT, 1, &[0, 1][..]),
                (Ifd::Interop, 0x0001, TIFF_ASCII, 4, &b"R98\0"[..]),
                (Ifd::Gps, 0x0001, TIFF_ASCII, 2, &b"N\0"[..]),
                (Ifd::Ifd1, TAG_SOFTWARE, TIFF_ASCII, 3, &b"sw\0"[..]),
            ]
        );
        assert!(x.entries().all(|r| {
            ![
                TAG_EXIF_IFD,
                TAG_GPS_IFD,
                TAG_INTEROP_IFD,
                TAG_THUMB_OFFSET,
                TAG_THUMB_LENGTH,
            ]
            .contains(&r.tag)
        }));
        assert!(x.has_thumbnail());
        // Filtering is visible through the same view.
        let pruned = x.filtered(&ExifPolicy::ORIENTATION_ONLY);
        let tags: alloc::vec::Vec<(Ifd, u16)> = pruned.entries().map(|r| (r.ifd, r.tag)).collect();
        assert_eq!(
            tags,
            vec![
                (Ifd::Ifd0, TAG_ORIENTATION),
                (Ifd::Exif, TAG_COLOR_SPACE),
                (Ifd::Interop, 0x0001)
            ]
        );
    }

    /// Regression for fuzz zencodec#96 (`exif_author` non-fixpoint): a dangling
    /// thumbnail offset/length pair (offset out of bounds → no thumbnail
    /// captured) must NOT round-trip as data entries. If it does, a rewrite
    /// relocates the IFD so the stale offset can land in-bounds, and the next
    /// parse captures a thumbnail the first did not — `to_bytes` stops being a
    /// fixpoint and a phantom thumbnail appears. The structural tags must be
    /// stripped on parse regardless of capture.
    #[test]
    fn dangling_thumbnail_pointer_does_not_survive_96() {
        // MM TIFF: IFD0 @ 8 (one orientation entry) → IFD1 @ 0x1a carrying
        // THUMB_OFFSET (LONG, value 0xFF00 — far out of bounds for this 56-byte
        // file) + THUMB_LENGTH. The thumbnail can't be captured; the tags must
        // not survive as data.
        let mut t = vec![b'M', b'M', 0, 0x2a, 0, 0, 0, 8];
        t.extend_from_slice(&[0, 1]); // IFD0 count = 1
        t.extend_from_slice(&[0x01, 0x12, 0, 3, 0, 0, 0, 1, 0, 1, 0, 0]); // orientation SHORT 1
        t.extend_from_slice(&[0, 0, 0, 0x1a]); // IFD0 next -> IFD1 @ 0x1a (26)
        t.extend_from_slice(&[0, 2]); // IFD1 count = 2
        t.extend_from_slice(&[0x02, 0x01, 0, 4, 0, 0, 0, 1, 0, 0, 0xFF, 0x00]); // THUMB_OFFSET = 0xFF00 (OOB)
        t.extend_from_slice(&[0x02, 0x02, 0, 4, 0, 0, 0, 1, 0, 0, 0, 0x10]); // THUMB_LENGTH = 16
        t.extend_from_slice(&[0, 0, 0, 0]); // IFD1 next = 0
        let x = Exif::parse(&t).expect("fixture must parse");
        assert!(!x.has_thumbnail(), "OOB thumbnail must not be captured");
        // The dangling structural tags must be gone from IFD1, not kept as data.
        if let Some(ifd1) = &x.ifd1 {
            assert!(
                !ifd1
                    .iter()
                    .any(|e| e.tag == TAG_THUMB_OFFSET || e.tag == TAG_THUMB_LENGTH),
                "dangling thumbnail tags leaked into ifd1 as data"
            );
        }
        let b1 = x.to_bytes();
        let y = Exif::parse(&b1).expect("must re-parse");
        assert!(
            !y.has_thumbnail(),
            "dangling thumbnail pointer resurrected after round-trip"
        );
        assert_eq!(b1, y.to_bytes(), "must be a serializer fixpoint");
    }
}

#[cfg(test)]
mod upsert_tests {
    use super::*;
    use alloc::vec::Vec;
    use zencodec::errors::{CategorizedError, ErrorCategory, InvalidKind, RequestError};
    use zencodec::helpers::{parse_exif_orientation, set_exif_color_space};

    const ALL_ORIENTATIONS: [Orientation; 8] = [
        Orientation::Identity,
        Orientation::FlipH,
        Orientation::Rotate180,
        Orientation::FlipV,
        Orientation::Transpose,
        Orientation::Rotate90,
        Orientation::Transverse,
        Orientation::Rotate270,
    ];

    fn push_u16(v: &mut Vec<u8>, be: bool, x: u16) {
        v.extend_from_slice(&if be { x.to_be_bytes() } else { x.to_le_bytes() });
    }

    fn push_u32(v: &mut Vec<u8>, be: bool, x: u32) {
        v.extend_from_slice(&if be { x.to_be_bytes() } else { x.to_le_bytes() });
    }

    fn write_u32_at(v: &mut [u8], off: usize, be: bool, x: u32) {
        let b = if be { x.to_be_bytes() } else { x.to_le_bytes() };
        v[off..off + 4].copy_from_slice(&b);
    }

    fn single_orient_tiff(
        be: bool,
        kind: u16,
        count: u32,
        raw_val: u32,
        prefixed: bool,
        with_makernote: bool,
    ) -> Vec<u8> {
        let mut tiff = Vec::new();
        tiff.extend_from_slice(if be { b"MM" } else { b"II" });
        push_u16(&mut tiff, be, 42);
        push_u32(&mut tiff, be, 8);
        let entries = if with_makernote { 2u16 } else { 1u16 };
        push_u16(&mut tiff, be, entries);
        push_u16(&mut tiff, be, 0x0112);
        push_u16(&mut tiff, be, kind);
        push_u32(&mut tiff, be, count);
        if kind == 3 {
            push_u16(&mut tiff, be, raw_val as u16);
            push_u16(&mut tiff, be, 0);
        } else {
            push_u32(&mut tiff, be, raw_val);
        }
        let exif_ifd_off_pos = if with_makernote {
            push_u16(&mut tiff, be, 0x8769);
            push_u16(&mut tiff, be, 4);
            push_u32(&mut tiff, be, 1);
            let p = tiff.len();
            push_u32(&mut tiff, be, 0);
            Some(p)
        } else {
            None
        };
        push_u32(&mut tiff, be, 0);

        if let Some(p) = exif_ifd_off_pos {
            let exif_off = tiff.len() as u32;
            let mn = b"VENDOR_MAKERNOTE_PAYLOAD";
            push_u16(&mut tiff, be, 1);
            push_u16(&mut tiff, be, 0x927C); // MakerNote
            push_u16(&mut tiff, be, 7); // UNDEFINED
            push_u32(&mut tiff, be, mn.len() as u32);
            let mn_off_pos = tiff.len();
            push_u32(&mut tiff, be, 0);
            push_u32(&mut tiff, be, 0);
            let mn_off = tiff.len() as u32;
            tiff.extend_from_slice(mn);
            write_u32_at(&mut tiff, p, be, exif_off);
            write_u32_at(&mut tiff, mn_off_pos, be, mn_off);
        }

        if prefixed {
            let mut out = b"Exif\0\0".to_vec();
            out.extend_from_slice(&tiff);
            out
        } else {
            tiff
        }
    }

    fn rich_tagless_tiff(be: bool, prefixed: bool, unsorted: bool) -> Vec<u8> {
        let mut tiff = Vec::new();
        tiff.extend_from_slice(if be { b"MM" } else { b"II" });
        push_u16(&mut tiff, be, 42);
        push_u32(&mut tiff, be, 8);
        push_u16(&mut tiff, be, 4);

        let make_bytes = b"ZenCam Pro\0";
        let copy_bytes = b"Copyright Test\0";

        let copy_off_pos;
        let make_off_pos;
        if unsorted {
            // Deliberately reversed order (Copyright before Make) to verify salvage.
            push_u16(&mut tiff, be, 0x8298);
            push_u16(&mut tiff, be, 2);
            push_u32(&mut tiff, be, copy_bytes.len() as u32);
            copy_off_pos = tiff.len();
            push_u32(&mut tiff, be, 0);

            push_u16(&mut tiff, be, 0x010F);
            push_u16(&mut tiff, be, 2);
            push_u32(&mut tiff, be, make_bytes.len() as u32);
            make_off_pos = tiff.len();
            push_u32(&mut tiff, be, 0);
        } else {
            push_u16(&mut tiff, be, 0x010F);
            push_u16(&mut tiff, be, 2);
            push_u32(&mut tiff, be, make_bytes.len() as u32);
            make_off_pos = tiff.len();
            push_u32(&mut tiff, be, 0);

            push_u16(&mut tiff, be, 0x8298);
            push_u16(&mut tiff, be, 2);
            push_u32(&mut tiff, be, copy_bytes.len() as u32);
            copy_off_pos = tiff.len();
            push_u32(&mut tiff, be, 0);
        }

        push_u16(&mut tiff, be, 0x8769);
        push_u16(&mut tiff, be, 4);
        push_u32(&mut tiff, be, 1);
        let exif_ifd_off_pos = tiff.len();
        push_u32(&mut tiff, be, 0);

        push_u16(&mut tiff, be, 0x8825);
        push_u16(&mut tiff, be, 4);
        push_u32(&mut tiff, be, 1);
        let gps_ifd_off_pos = tiff.len();
        push_u32(&mut tiff, be, 0);

        let next_ifd_pos = tiff.len();
        push_u32(&mut tiff, be, 0);

        let make_off = tiff.len() as u32;
        tiff.extend_from_slice(make_bytes);
        if tiff.len() % 2 != 0 {
            tiff.push(0);
        }
        let copy_off = tiff.len() as u32;
        tiff.extend_from_slice(copy_bytes);
        if tiff.len() % 2 != 0 {
            tiff.push(0);
        }

        let exif_ifd_off = tiff.len() as u32;
        push_u16(&mut tiff, be, 1);
        push_u16(&mut tiff, be, 0xA001);
        push_u16(&mut tiff, be, 3);
        push_u32(&mut tiff, be, 1);
        push_u16(&mut tiff, be, 1);
        push_u16(&mut tiff, be, 0);
        push_u32(&mut tiff, be, 0);

        let gps_ifd_off = tiff.len() as u32;
        push_u16(&mut tiff, be, 1);
        push_u16(&mut tiff, be, 0x0000);
        push_u16(&mut tiff, be, 1);
        push_u32(&mut tiff, be, 4);
        tiff.extend_from_slice(&[2, 3, 0, 0]);
        push_u32(&mut tiff, be, 0);

        let ifd1_off = tiff.len() as u32;
        let thumb = b"\xFF\xD8\xFF\xE0thumb\xFF\xD9";
        push_u16(&mut tiff, be, 2);
        push_u16(&mut tiff, be, 0x0201);
        push_u16(&mut tiff, be, 4);
        push_u32(&mut tiff, be, 1);
        let thumb_off_pos = tiff.len();
        push_u32(&mut tiff, be, 0);
        push_u16(&mut tiff, be, 0x0202);
        push_u16(&mut tiff, be, 4);
        push_u32(&mut tiff, be, 1);
        push_u32(&mut tiff, be, thumb.len() as u32);
        push_u32(&mut tiff, be, 0);

        let thumb_off = tiff.len() as u32;
        tiff.extend_from_slice(thumb);

        write_u32_at(&mut tiff, make_off_pos, be, make_off);
        write_u32_at(&mut tiff, copy_off_pos, be, copy_off);
        write_u32_at(&mut tiff, exif_ifd_off_pos, be, exif_ifd_off);
        write_u32_at(&mut tiff, gps_ifd_off_pos, be, gps_ifd_off);
        write_u32_at(&mut tiff, next_ifd_pos, be, ifd1_off);
        write_u32_at(&mut tiff, thumb_off_pos, be, thumb_off);

        if prefixed {
            let mut out = b"Exif\0\0".to_vec();
            out.extend_from_slice(&tiff);
            out
        } else {
            tiff
        }
    }

    #[test]
    fn absent_blob_synthesizes_or_returns_none() {
        assert_eq!(
            upsert_orientation(None, Orientation::Identity).unwrap(),
            None
        );
        for orient in ALL_ORIENTATIONS {
            if orient == Orientation::Identity {
                continue;
            }
            let out = upsert_orientation(None, orient)
                .unwrap()
                .expect("synthesized TIFF");
            assert!(matches!(out, Cow::Owned(_)));
            assert_eq!(out.len(), 26);
            assert_eq!(parse_exif_orientation(&out), Some(orient));
            assert_eq!(Exif::parse(&out).unwrap().orientation(), Some(orient));
        }
    }

    #[test]
    fn inline_fast_path_preserves_makernote_and_borrows_on_match() {
        for be in [false, true] {
            for kind in [3u16, 4] {
                for prefixed in [false, true] {
                    let blob = single_orient_tiff(be, kind, 1, 6, prefixed, true);
                    // Match borrows zero-copy.
                    let same = upsert_orientation(Some(&blob), Orientation::Rotate90)
                        .unwrap()
                        .unwrap();
                    assert!(matches!(same, Cow::Borrowed(s) if core::ptr::eq(s, blob.as_slice())));

                    // Mismatch (including Identity clear) patches in place, keeping MakerNote verbatim.
                    let cleared = upsert_orientation(Some(&blob), Orientation::Identity)
                        .unwrap()
                        .unwrap();
                    assert!(matches!(cleared, Cow::Owned(_)));
                    assert_eq!(cleared.len(), blob.len());
                    assert_eq!(
                        parse_exif_orientation(&cleared),
                        Some(Orientation::Identity)
                    );
                    assert!(
                        cleared
                            .windows(b"VENDOR_MAKERNOTE_PAYLOAD".len())
                            .any(|w| w == b"VENDOR_MAKERNOTE_PAYLOAD"),
                        "in-place patch must preserve MakerNote bytes verbatim"
                    );

                    // Out-of-range scalar (0 or 9) patches in place cleanly.
                    for bad_val in [0u32, 9] {
                        let weird = single_orient_tiff(be, kind, 1, bad_val, prefixed, true);
                        let fixed = upsert_orientation(Some(&weird), Orientation::Rotate180)
                            .unwrap()
                            .unwrap();
                        assert_eq!(fixed.len(), weird.len());
                        assert_eq!(parse_exif_orientation(&fixed), Some(Orientation::Rotate180));
                    }
                }
            }
        }
    }

    #[test]
    fn tagless_and_unsorted_multi_ifd_preserve_metadata_and_cross_validate_kamadak() {
        for be in [false, true] {
            for prefixed in [false, true] {
                for unsorted in [false, true] {
                    let blob = rich_tagless_tiff(be, prefixed, unsorted);

                    // Identity borrows unchanged.
                    let unchanged = upsert_orientation(Some(&blob), Orientation::Identity)
                        .unwrap()
                        .unwrap();
                    assert!(
                        matches!(unchanged, Cow::Borrowed(s) if core::ptr::eq(s, blob.as_slice()))
                    );

                    // Non-Identity canonically inserts Orientation while keeping all metadata.
                    let upserted = upsert_orientation(Some(&blob), Orientation::Rotate270)
                        .unwrap()
                        .unwrap();
                    assert!(matches!(upserted, Cow::Owned(_)));
                    assert_eq!(upserted.starts_with(b"Exif\0\0"), prefixed);
                    assert_eq!(
                        parse_exif_orientation(&upserted),
                        Some(Orientation::Rotate270)
                    );

                    let parsed = Exif::parse(&upserted).expect("re-parse upserted EXIF");
                    assert_eq!(parsed.orientation(), Some(Orientation::Rotate270));
                    assert_eq!(parsed.copyright().as_deref(), Some("Copyright Test"));
                    assert!(parsed.has_camera());
                    assert!(parsed.has_gps());
                    assert!(parsed.has_thumbnail());
                    assert!(set_exif_color_space(&upserted, false).is_some());

                    // Independent third-party parser check via kamadak-exif.
                    let tiff_slice = upserted.strip_prefix(b"Exif\0\0").unwrap_or(&upserted);
                    let k = exif::Reader::new()
                        .read_raw(tiff_slice.to_vec())
                        .expect("kamadak-exif must parse canonical output");
                    let k_orient = k
                        .get_field(exif::Tag::Orientation, exif::In::PRIMARY)
                        .and_then(|f| f.value.get_uint(0));
                    assert_eq!(k_orient, Some(8));

                    // Idempotent: second call borrows zero-copy.
                    let again = upsert_orientation(Some(&upserted), Orientation::Rotate270)
                        .unwrap()
                        .unwrap();
                    assert!(matches!(again, Cow::Borrowed(_)));
                }
            }
        }
    }

    #[test]
    fn duplicate_and_nonscalar_orientation_are_canonicalized() {
        // Duplicate 0x0112 entries (6 and 1) -> collapsed to a single canonical entry.
        let mut dup = b"II*\0".to_vec();
        push_u32(&mut dup, false, 8);
        push_u16(&mut dup, false, 2);
        for val in [6u16, 1u16] {
            push_u16(&mut dup, false, 0x0112);
            push_u16(&mut dup, false, 3);
            push_u32(&mut dup, false, 1);
            push_u16(&mut dup, false, val);
            push_u16(&mut dup, false, 0);
        }
        push_u32(&mut dup, false, 0);
        for orient in [Orientation::Rotate90, Orientation::Identity] {
            let out = upsert_orientation(Some(&dup), orient).unwrap().unwrap();
            assert!(matches!(out, Cow::Owned(_)));
            let parsed = Exif::parse(&out).unwrap();
            assert_eq!(
                parsed
                    .ifd0
                    .iter()
                    .filter(|e| e.tag == TAG_ORIENTATION)
                    .count(),
                1
            );
            assert_eq!(parsed.orientation(), Some(orient));
        }

        // Non-scalar (SHORT count=2) and non-integer (ASCII) orientation entries.
        let short_c2 = single_orient_tiff(false, 3, 2, 6, false, false);
        let ascii_orient = single_orient_tiff(false, 2, 1, b'6' as u32, false, false);
        for bad in [&short_c2, &ascii_orient] {
            let out = upsert_orientation(Some(bad), Orientation::FlipH)
                .unwrap()
                .unwrap();
            let parsed = Exif::parse(&out).unwrap();
            assert_eq!(parsed.orientation(), Some(Orientation::FlipH));
            assert_eq!(parse_exif_orientation(&out), Some(Orientation::FlipH));
        }
    }

    #[test]
    fn invalid_and_bigtiff_inputs_return_error() {
        for bad in [
            &[][..],
            b"not a tiff",
            b"II*\0\x08\0\0",
            b"II\x2b\x00\x08\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
            b"MM\x00\x2b\x00\x08\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
        ] {
            for orient in [Orientation::Identity, Orientation::Rotate90] {
                assert_eq!(
                    upsert_orientation(Some(bad), orient).unwrap_err(),
                    OrientationError::InvalidTiff
                );
            }
        }
        assert_eq!(
            OrientationError::InvalidTiff.category(),
            ErrorCategory::Request(RequestError::Invalid(InvalidKind::Parameters))
        );
        assert_eq!(
            OrientationError::LimitExceeded.category(),
            ErrorCategory::Request(RequestError::Invalid(InvalidKind::Parameters))
        );
        assert!(!alloc::format!("{}", OrientationError::InvalidTiff).is_empty());
    }
}

#[cfg(test)]
mod privacy_tests;
