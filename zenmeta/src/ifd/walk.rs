//! Crate-agnostic TIFF structure walk for structural inventories.
//!
//! Shared by `zentiff` and `zenraw`; each supplies its decoder rules.
//! The walk parses a TIFF header, every IFD reachable from the IFD
//! chain and from pointer entries, out-of-line values and the extents
//! (strips, tiles, free space, JPEG streams) the directories reference. A
//! crate supplies [`Rules`] saying what its decode path does with each piece;
//! the walk never decodes pixels.
//!
//! TIFF parts can interleave in any order, so a TIFF's parts are siblings in
//! file order: header, IFDs (each with one child `Field` per entry),
//! out-of-line values (`Field`, same tag as their entry) and extents.
//! Where parts overlap, each byte takes the strongest fate among the parts
//! covering it ([`Placed`]); the others are split around it, with a note in
//! both details. Nothing overlapping is ever emitted.

use alloc::borrow::Cow;
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::Cell;
use core::ops::Range;

use zencodec::inventory::{
    Disposition, Inventory, InventoryError, Part, PartId, PartKind, PartTag,
};

use super::tags::tag_name;

// ── Limits ─────────────────────────────────────────────────────────────

/// IFDs walked per TIFF. Real files carry a handful; multi-page scans a few
/// thousand.
const MAX_IFDS: usize = 4096;
/// Detail for bytes a walk could not account for because a budget or cap
/// stopped it.
pub const BUDGET_GAP: &str = "the walk stopped at a budget; the decoder may read these bytes";
/// Notes appended to one part's detail before the rest are only counted.
const MAX_NOTES: usize = 4;
/// Pieces one overlapping part may be split into.
const MAX_PIECES: usize = 64;
/// Kinds of path recorded for one directory.
const MAX_ROLES: usize = 8;

// ── Tags the walk itself interprets ────────────────────────────────────

pub const STRIP_OFFSETS: u16 = 273;
pub const STRIP_BYTE_COUNTS: u16 = 279;
pub const FREE_OFFSETS: u16 = 288;
pub const FREE_BYTE_COUNTS: u16 = 289;
pub const TILE_OFFSETS: u16 = 324;
pub const TILE_BYTE_COUNTS: u16 = 325;
pub const SUB_IFDS: u16 = 330;
pub const JPEG_IF_OFFSET: u16 = 513;
pub const JPEG_IF_LENGTH: u16 = 514;
pub const JPEG_Q_TABLES: u16 = 519;
pub const JPEG_DC_TABLES: u16 = 520;
pub const JPEG_AC_TABLES: u16 = 521;
pub const EXIF_IFD: u16 = 34665;
pub const GPS_IFD: u16 = 34853;
pub const INTEROP_IFD: u16 = 40965;

// ── Byte access ────────────────────────────────────────────────────────

pub fn get(d: &[u8], at: u64, n: u64) -> Option<&[u8]> {
    let s = usize::try_from(at).ok()?;
    let e = s.checked_add(usize::try_from(n).ok()?)?;
    d.get(s..e)
}

/// Byte order and offset width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    /// Byte order of integer fields in the TIFF/IFD structure.
    pub byte_order: zencodec::exif::ByteOrder,
    /// `true` for BigTIFF (64-bit offsets/counts), `false` for classic 32-bit TIFF.
    pub is_big_tiff: bool,
}

impl Layout {
    /// Construct a layout from byte order and BigTIFF flag.
    pub const fn new(byte_order: zencodec::exif::ByteOrder, is_big_tiff: bool) -> Self {
        Self {
            byte_order,
            is_big_tiff,
        }
    }

    /// Whether integer fields are stored little-endian (`II`).
    pub const fn is_little_endian(self) -> bool {
        matches!(self.byte_order, zencodec::exif::ByteOrder::Little)
    }

    pub fn u16(self, data: &[u8], offset: u64) -> Option<u16> {
        let b: [u8; 2] = get(data, offset, 2)?.try_into().ok()?;
        Some(if self.is_little_endian() {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        })
    }

    pub fn u32(self, data: &[u8], offset: u64) -> Option<u32> {
        let b: [u8; 4] = get(data, offset, 4)?.try_into().ok()?;
        Some(if self.is_little_endian() {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        })
    }

    pub fn u64(self, data: &[u8], offset: u64) -> Option<u64> {
        let b: [u8; 8] = get(data, offset, 8)?.try_into().ok()?;
        Some(if self.is_little_endian() {
            u64::from_le_bytes(b)
        } else {
            u64::from_be_bytes(b)
        })
    }

    /// An offset field: 4 bytes, 8 in BigTIFF.
    pub fn offset(self, data: &[u8], offset: u64) -> Option<u64> {
        if self.is_big_tiff {
            self.u64(data, offset)
        } else {
            self.u32(data, offset).map(u64::from)
        }
    }

    pub fn header_len(self) -> u64 {
        if self.is_big_tiff { 16 } else { 8 }
    }

    pub fn count_len(self) -> u64 {
        if self.is_big_tiff { 8 } else { 2 }
    }

    pub fn entry_len(self) -> u64 {
        if self.is_big_tiff { 20 } else { 12 }
    }

    /// Bytes a value may occupy inside its entry.
    pub fn inline_cap(self) -> u64 {
        if self.is_big_tiff { 8 } else { 4 }
    }
}

/// Size of one value of a TIFF field type, `None` for a type TIFF does not
/// define.
pub fn type_size(typ: u16) -> Option<u64> {
    Some(match typ {
        1 | 2 | 6 | 7 | 129 => 1,
        3 | 8 => 2,
        4 | 9 | 11 | 13 => 4,
        5 | 10 | 12 | 16 | 17 | 18 => 8,
        _ => return None,
    })
}

pub fn type_name(typ: u16) -> Cow<'static, str> {
    Cow::Borrowed(match typ {
        1 => "BYTE",
        2 => "ASCII",
        3 => "SHORT",
        4 => "LONG",
        5 => "RATIONAL",
        6 => "SBYTE",
        7 => "UNDEFINED",
        8 => "SSHORT",
        9 => "SLONG",
        10 => "SRATIONAL",
        11 => "FLOAT",
        12 => "DOUBLE",
        13 => "IFD",
        16 => "LONG8",
        17 => "SLONG8",
        18 => "IFD8",
        129 => "UTF8",
        other => return Cow::Owned(format!("type {other}")),
    })
}

// ── Parsed structure ───────────────────────────────────────────────────

/// Which directory an IFD is, by how the walk reached it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The n-th IFD of the main chain (page n).
    Page(u32),
    /// Reached through a SubIFDs-style pointer, or chained after one.
    Sub,
    /// The EXIF IFD (34665), or chained after it.
    Exif,
    /// The GPS IFD (34853), or chained after it.
    Gps,
    /// The Interoperability IFD (40965), or chained after it.
    Interop,
    /// A maker-note IFD inside a MakerNote (37500) value, walked by
    /// [`walk_ifd`] with the vendor's offset base.
    #[allow(dead_code)] // not every crate walks maker notes
    MakerNote,
}

/// One IFD entry.
#[derive(Clone, Debug)]
pub struct Entry {
    /// Absolute offset of the entry.
    pub offset: u64,
    pub tag: u16,
    /// TIFF field type code (e.g. `1` = BYTE, `3` = SHORT, `4` = LONG).
    pub field_type: u16,
    pub count: u64,
    /// Absolute offset of the 4-byte (BigTIFF: 8-byte) value-or-offset field.
    pub value_field_offset: u64,
    /// Remarks the walk attached to this entry.
    pub notes: Vec<String>,
}

/// Where an entry's value lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueLocation {
    /// The field type is not one TIFF defines.
    UnknownType,
    /// `count * size` overflows, or the offset does.
    SizeOverflow,
    /// No value bytes.
    Empty,
    /// Inside the entry.
    Inline,
    /// Out of line: absolute offset and byte length.
    OutOfLine { offset: u64, byte_len: u64 },
}

/// One directory.
#[derive(Debug)]
pub struct Ifd {
    /// Absolute offset of the directory.
    pub offset: u64,
    /// End of the bytes it covers, clipped to the TIFF's limit.
    pub end: u64,
    pub kind: Kind,
    pub name: String,
    /// Whether the decode path reads this directory by any path.
    pub followed: bool,
    pub entries: Vec<Entry>,
    /// Raw next-IFD pointer (relative to the TIFF's base).
    pub next_ifd_offset: u64,
    /// Why the directory could not be read whole.
    pub problem: Option<String>,
    /// Remarks about its next pointer.
    pub notes: Vec<String>,
    /// The IFD and entry whose pointer led here (`None` for the IFD chain).
    pub parent: Option<(usize, usize)>,
    /// Every kind of path that leads here, the first one first, each with
    /// whether the decode path follows it (a SubIFD that is also the EXIF
    /// IFD, an EXIF IFD that is also page 1).
    pub roles: Vec<(Kind, bool)>,
    /// Index of the last entry with each tag (decoders keeping a map keep
    /// the last of duplicate tags).
    pub last_entry_by_tag: BTreeMap<u16, usize>,
    /// Index of the first entry with a field type TIFF does not define.
    pub first_unknown_type_entry: Option<usize>,
    /// Pointer hops from the first directory of the walk (chained IFDs keep
    /// their predecessor's depth), as decoders that cap recursion count.
    pub depth: u8,
}

impl Ifd {
    /// Whether the IFD was reached as `kind` by any path.
    #[allow(dead_code)] // not every crate's rules need it
    pub fn is(&self, kind: Kind) -> bool {
        self.roles.iter().any(|&(k, _)| k == kind)
    }

    /// Whether the decode path follows a path that reaches it as `kind`.
    pub fn followed_as(&self, kind: Kind) -> bool {
        self.roles.iter().any(|&(k, f)| k == kind && f)
    }

    /// Whether some path reaches it as a page of the main chain.
    pub fn page(&self) -> Option<u32> {
        self.roles.iter().find_map(|&(k, _)| match k {
            Kind::Page(n) => Some(n),
            _ => None,
        })
    }

    /// Whether some path reaches it as an image directory (a page or a
    /// SubIFD).
    pub fn holds_image(&self) -> bool {
        self.roles
            .iter()
            .any(|&(k, _)| matches!(k, Kind::Page(_) | Kind::Sub))
    }
}

/// Push `text` onto `notes`, keeping at most `MAX_NOTES` and one marker.
pub fn add_note(notes: &mut Vec<String>, text: String) {
    if notes.len() < MAX_NOTES {
        notes.push(text);
    } else if notes.len() == MAX_NOTES {
        notes.push("further notes not listed".into());
    }
}

/// One parsed TIFF.
pub struct Walk<'a> {
    /// The input up to the TIFF's limit; positions are absolute.
    pub data: &'a [u8],
    /// Offsets stored in the TIFF are relative to this.
    pub base: u64,
    /// Byte order and classic-vs-BigTIFF offset width.
    pub layout: Layout,
    /// The TIFF version number from the header (42, 43, or a raw variant).
    pub magic: u16,
    pub header: Range<u64>,
    /// Whether the header parsed completely.
    pub header_ok: bool,
    /// Bytes after the header that belong to the file format (CR2), with
    /// their disposition and detail.
    pub header_ext: Option<(Range<u64>, Disposition, String)>,
    /// Why the header or IFD0 could not be read.
    pub fatal: Option<String>,
    pub ifds: Vec<Ifd>,
    /// Entries this walk may still parse. Disjoint entries cannot exceed
    /// `limit / 12`, so only overlapping or repeated IFDs (crafted files)
    /// run it out.
    pub entries_left: u64,
    /// IFD tables parsed so far: start → end. A table overlapping one of
    /// these is not walked.
    tables: BTreeMap<u64, u64>,
    /// Index into `ifds` by absolute offset.
    by_at: BTreeMap<u64, usize>,
    /// Whether [`Rules::cancelled`] stopped the walk.
    pub cancelled: bool,
    /// Whether a budget or cap stopped part of the walk: its gaps may hold
    /// bytes the decoder reads.
    pub budget_hit: bool,
    /// Directory pointers read from pointer entries ([`Rules::pointer_offsets`]),
    /// the walk's work on pointer arrays; the crates' tests bound it.
    #[allow(dead_code)] // read only by the crates' tests
    pub pointer_reads: u64,
    /// Bytes count-only chunk readers may still scan. Overlapping chunks
    /// would otherwise rescan the same bytes once per chunk.
    scan_left: Cell<u64>,
}

/// The entry budget for a walk over `limit` bytes.
fn entry_budget(limit: u64) -> u64 {
    limit / 12 + 4096
}

/// The count-only scan budget for a walk over `limit` bytes.
fn scan_budget(limit: u64) -> Cell<u64> {
    Cell::new(limit.saturating_mul(2).saturating_add(1 << 20))
}

impl Walk<'_> {
    pub fn limit(&self) -> u64 {
        self.data.len() as u64
    }

    /// Take `n` bytes from the count-only scan budget; false once it is
    /// spent.
    pub fn take_scan(&self, n: u64) -> bool {
        let left = self.scan_left.get();
        if n > left {
            return false;
        }
        self.scan_left.set(left - n);
        true
    }

    /// The start of an already-parsed IFD table that a table at `at` would
    /// overlap.
    fn table_overlap(&self, at: u64) -> Option<u64> {
        use core::ops::Bound::Excluded;
        if let Some((&s, &e)) = self.tables.range(..=at).next_back()
            && e > at
        {
            return Some(s);
        }
        let count = if self.layout.is_big_tiff {
            self.layout.u64(self.data, at)
        } else {
            self.layout.u16(self.data, at).map(u64::from)
        }
        .unwrap_or(0);
        let end = count
            .saturating_mul(self.layout.entry_len())
            .saturating_add(at)
            .saturating_add(self.layout.count_len() + self.layout.inline_cap())
            .min(self.limit());
        // A table at or past the limit is never parsed (and `at + 1` could
        // wrap): nothing to overlap.
        if end <= at {
            return None;
        }
        self.tables
            .range((Excluded(at), Excluded(end)))
            .next()
            .map(|(&s, _)| s)
    }

    /// The absolute position of a TIFF-relative offset.
    pub fn absolute_offset(&self, relative_offset: u64) -> Option<u64> {
        self.base.checked_add(relative_offset)
    }

    /// Where an IFD entry's value bytes live.
    pub fn value_location(&self, entry: &Entry) -> ValueLocation {
        let Some(size) = type_size(entry.field_type) else {
            return ValueLocation::UnknownType;
        };
        let Some(total) = size.checked_mul(entry.count) else {
            return ValueLocation::SizeOverflow;
        };
        if total == 0 {
            ValueLocation::Empty
        } else if total <= self.layout.inline_cap() {
            ValueLocation::Inline
        } else {
            match self
                .layout
                .offset(self.data, entry.value_field_offset)
                .and_then(|o| self.absolute_offset(o))
            {
                Some(offset) => ValueLocation::OutOfLine {
                    offset,
                    byte_len: total,
                },
                None => ValueLocation::SizeOverflow,
            }
        }
    }

    /// The entry's value bytes, when they lie inside the TIFF.
    pub fn entry_bytes(&self, entry: &Entry) -> Option<&[u8]> {
        match self.value_location(entry) {
            ValueLocation::Inline => {
                let total = type_size(entry.field_type)?.checked_mul(entry.count)?;
                get(self.data, entry.value_field_offset, total)
            }
            ValueLocation::OutOfLine { offset, byte_len } => get(self.data, offset, byte_len),
            ValueLocation::Empty => Some(&[]),
            _ => None,
        }
    }

    /// Unsigned integer values (BYTE, UNDEFINED, SHORT, LONG, IFD, LONG8,
    /// IFD8), at most `max` of them; other types yield nothing.
    pub fn entry_uints(&self, entry: &Entry, max: usize) -> Vec<u64> {
        let mut out = Vec::new();
        let size = match entry.field_type {
            1 | 7 => 1,
            3 => 2,
            4 | 13 => 4,
            16 | 18 => 8,
            _ => return out,
        };
        let Some(bytes) = self.entry_bytes(entry) else {
            return out;
        };
        for chunk in bytes.chunks_exact(size).take(max) {
            let v = match size {
                1 => u64::from(chunk[0]),
                2 => u64::from(self.layout.u16(chunk, 0).unwrap_or(0)),
                4 => u64::from(self.layout.u32(chunk, 0).unwrap_or(0)),
                _ => self.layout.u64(chunk, 0).unwrap_or(0),
            };
            out.push(v);
        }
        out
    }

    /// The single unsigned value of a one-element integer entry.
    #[allow(dead_code)] // not every crate's rules need it
    pub fn single_uint(&self, entry: &Entry) -> Option<u64> {
        if entry.count != 1 {
            return None;
        }
        self.entry_uints(entry, 1).first().copied()
    }

    /// The last entry with `tag` (decoders keeping a map keep the last of
    /// duplicate tags).
    pub fn find_entry<'i>(&self, ifd: &'i Ifd, tag: u16) -> Option<&'i Entry> {
        ifd.last_entry_by_tag
            .get(&tag)
            .and_then(|&i| ifd.entries.get(i))
    }
}

/// Parse the directory at absolute offset `at`. `None` when `at` is outside
/// the TIFF.
fn parse_ifd(
    data: &[u8],
    layout: Layout,
    offset: u64,
    kind: Kind,
    name: String,
    followed: bool,
    budget: &mut u64,
) -> Option<Ifd> {
    let len = data.len() as u64;
    if offset >= len {
        return None;
    }
    let mut ifd = Ifd {
        offset,
        end: len,
        kind,
        name,
        followed,
        entries: Vec::new(),
        next_ifd_offset: 0,
        problem: None,
        notes: Vec::new(),
        parent: None,
        roles: alloc::vec![(kind, followed)],
        last_entry_by_tag: BTreeMap::new(),
        first_unknown_type_entry: None,
        depth: 0,
    };
    let count = if layout.is_big_tiff {
        layout.u64(data, offset)
    } else {
        layout.u16(data, offset).map(u64::from)
    };
    let Some(count) = count else {
        ifd.problem = Some("entry count runs past the end of the data".into());
        return Some(ifd);
    };
    let declared_end = count
        .checked_mul(layout.entry_len())
        .and_then(|n| n.checked_add(offset))
        .and_then(|n| n.checked_add(layout.count_len()))
        .and_then(|n| n.checked_add(layout.inline_cap()));
    let mut e_at = offset + layout.count_len();
    let mut i = 0u64;
    while i < count {
        if *budget == 0 {
            ifd.problem = Some(
                "not read further: the file's entry budget is spent (overlapping or repeated IFDs)"
                    .into(),
            );
            break;
        }
        let Some(e_end) = e_at.checked_add(layout.entry_len()) else {
            break;
        };
        if e_end > len {
            break;
        }
        let (Some(tag), Some(field_type)) = (layout.u16(data, e_at), layout.u16(data, e_at + 2))
        else {
            break;
        };
        let (count_v, value_field_offset) = if layout.is_big_tiff {
            (layout.u64(data, e_at + 4), e_at + 12)
        } else {
            (layout.u32(data, e_at + 4).map(u64::from), e_at + 8)
        };
        let Some(count_v) = count_v else { break };
        ifd.entries.push(Entry {
            offset: e_at,
            tag,
            field_type,
            count: count_v,
            value_field_offset,
            notes: Vec::new(),
        });
        *budget -= 1;
        e_at = e_end;
        i += 1;
    }
    match declared_end {
        Some(end) if end <= len => {
            ifd.end = end;
            ifd.next_ifd_offset = layout.offset(data, end - layout.inline_cap()).unwrap_or(0);
        }
        _ if ifd.problem.is_none() => {
            ifd.problem = Some(format!(
                "declares {count} entries but runs past the end of the data"
            ));
        }
        _ => {}
    }
    for (i, e) in ifd.entries.iter().enumerate() {
        ifd.last_entry_by_tag.insert(e.tag, i);
        if ifd.first_unknown_type_entry.is_none() && type_size(e.field_type).is_none() {
            ifd.first_unknown_type_entry = Some(i);
        }
    }
    Some(ifd)
}

// ── What a decode path does ────────────────────────────────────────────

/// A disposition with an optional remark for the detail.
pub struct Fate {
    pub disposition: Disposition,
    pub note: Option<Cow<'static, str>>,
}

impl Fate {
    pub fn new(disposition: Disposition) -> Self {
        Self {
            disposition,
            note: None,
        }
    }

    pub fn because(disposition: Disposition, note: impl Into<Cow<'static, str>>) -> Self {
        Self {
            disposition,
            note: Some(note.into()),
        }
    }
}

/// How strongly a disposition says the decode path uses bytes, for picking
/// one fate among the paths that reach a directory.
fn rank(d: Disposition) -> u8 {
    match d {
        Disposition::Metadata(_) => 6,
        Disposition::Structure | Disposition::ImageData => 5,
        Disposition::Malformed => 4,
        Disposition::Dropped => 3,
        Disposition::Padding => 2,
        _ => 1,
    }
}

/// The fate of a piece of a directory reached by several paths: the
/// strongest of `fate(kind, followed)` over its roles, the first role on a
/// tie. A decoder that reads the directory by any path reads the piece.
pub fn union_fate(ifd: &Ifd, fate: impl Fn(Kind, bool) -> Fate) -> Fate {
    let mut best: Option<Fate> = None;
    for &(kind, followed) in &ifd.roles {
        let f = fate(kind, followed);
        if best
            .as_ref()
            .is_none_or(|b| rank(f.disposition) > rank(b.disposition))
        {
            best = Some(f);
        }
    }
    best.unwrap_or_else(|| Fate::new(Disposition::Unknown))
}

/// A short name for a kind of directory.
pub fn kind_name(kind: Kind) -> String {
    match kind {
        Kind::Page(n) => format!("page {n}"),
        Kind::Sub => "SubIFD".into(),
        Kind::Exif => "EXIF IFD".into(),
        Kind::Gps => "GPS IFD".into(),
        Kind::Interop => "Interop IFD".into(),
        Kind::MakerNote => "maker-note IFD".into(),
    }
}

/// How long the extents of an [`ExtentRule`] are.
#[allow(dead_code)] // not every crate's rules use every variant
pub enum Count {
    /// Byte counts in this tag, one per offset.
    Tag(u16),
    /// One extent from the first offset to the end of the TIFF.
    ToEnd,
    /// One extent of this many bytes from the first offset.
    Bytes(u64),
    /// A 64-byte old-style JPEG quantization table at each nonzero offset.
    /// Zero means no separate table; repeated offsets may share a table.
    JpegQuantization,
    /// An old-style JPEG Huffman table at each nonzero offset: 16 code-count
    /// bytes followed by their sum in symbol bytes. Reading the counts uses
    /// the walk's scan budget. Zero means no separate table.
    JpegHuffman,
}

/// An offset tag with the lengths of the extents it locates.
pub struct ExtentRule {
    pub offsets: u16,
    pub counts: Count,
    pub what: &'static str,
    pub kind: PartKind,
    pub fate: Fate,
}

/// What one decode path does with a TIFF's directories, entries and extents.
pub trait Rules {
    /// Accept a TIFF version number other than 42 and 43 (ORF, RW2).
    fn magic(&self, _magic: u16) -> bool {
        false
    }

    /// Bytes after the classic 8-byte header that the file format defines
    /// (CR2), and what the decode path does with them.
    fn header_extension(&self, _w: &Walk<'_>) -> Option<(u64, Fate)> {
        None
    }

    /// For a value the decode path consumes only in part: how many leading
    /// bytes it uses, and the fate of the rest (an ASCII value's bytes after
    /// its NUL, for example).
    fn value_tail(&self, _w: &Walk<'_>, _ifd: &Ifd, _index: usize) -> Option<(u64, Fate)> {
        None
    }

    /// How much of each strip or tile, located at `offs` with declared
    /// lengths `cnts`, the decoder reads. The default follows image-tiff:
    /// [`default_chunk_use`].
    fn chunk_use(
        &self,
        w: &Walk<'_>,
        ifd: &Ifd,
        tiles: bool,
        offs: &[u64],
        cnts: &[u64],
    ) -> Vec<ChunkUse> {
        default_chunk_use(w, ifd, tiles, offs, cnts)
    }

    /// The directory pointer entry `e` in a `kind` IFD leads to.
    fn pointer(&self, kind: Kind, e: &Entry) -> Option<(Kind, &'static str)> {
        match (e.tag, kind) {
            (SUB_IFDS, Kind::Page(_) | Kind::Sub) => Some((Kind::Sub, "SubIFD")),
            (EXIF_IFD, Kind::Page(_) | Kind::Sub) => Some((Kind::Exif, "EXIF IFD")),
            (GPS_IFD, Kind::Page(_) | Kind::Sub) => Some((Kind::Gps, "GPS IFD")),
            (INTEROP_IFD, Kind::Exif) => Some((Kind::Interop, "Interop IFD")),
            _ => None,
        }
    }

    /// The TIFF-relative offsets a pointer entry holds, at most `max` of
    /// them (the walk reads only as many as it can still queue).
    fn pointer_offsets(&self, w: &Walk<'_>, e: &Entry, max: usize) -> Vec<u64> {
        w.entry_uints(e, max)
    }

    /// Whether the decode path reads the directory the pointer entry `e` of
    /// `parent`, reached as a `kind` directory, leads to.
    fn follows(&self, w: &Walk<'_>, parent: &Ifd, kind: Kind, e: &Entry) -> bool;

    /// Whether the decode path reads the directory the next pointer of
    /// `ifd`, reached as a `kind` directory, leads to.
    fn follows_next(&self, w: &Walk<'_>, ifd: &Ifd, kind: Kind) -> bool;

    fn ifd(&self, w: &Walk<'_>, ifd: &Ifd) -> Fate;

    /// The entry (and, unless [`value`](Rules::value) says otherwise, its
    /// out-of-line value).
    fn entry(&self, w: &Walk<'_>, ifd: &Ifd, index: usize) -> Fate;

    /// The entry's out-of-line value.
    fn value(&self, w: &Walk<'_>, ifd: &Ifd, index: usize) -> Fate {
        self.entry(w, ifd, index)
    }

    /// Strips and tiles.
    fn image_data(&self, w: &Walk<'_>, ifd: &Ifd) -> Fate;

    /// A JPEG stream located by JPEGInterchangeFormat (513/514).
    fn jpeg_stream(&self, w: &Walk<'_>, ifd: &Ifd) -> Fate;

    /// External old-style JPEG tables (519, 520 or 521). Locating a table
    /// does not establish that the decoder uses it: an embedded JPEG header
    /// can supply tables instead. The default deliberately leaves consumption
    /// unknown, independently of strips and JPEGInterchangeFormat streams.
    ///
    /// Override only when the codec's rules establish the same disposition
    /// for every table reached by this tag. This is not privacy evidence.
    fn jpeg_table(&self, _w: &Walk<'_>, _ifd: &Ifd, _tag: u16) -> Fate {
        Fate::because(
            Disposition::Unknown,
            "referenced JPEG table; decoder consumption is not established",
        )
    }

    /// Whether the caller's stop token asks the walk to end early.
    fn cancelled(&self) -> bool {
        false
    }

    /// Why the decoder rejects the directory at absolute offset `at`,
    /// reached as `kind`, before reading its entries (an entry-count cap),
    /// if it does. Such a directory is walked as not followed.
    fn rejects(&self, _w: &Walk<'_>, _at: u64, _kind: Kind) -> Option<&'static str> {
        None
    }

    /// Extents `ifd` locates. The default covers strips, tiles, free space
    /// and JPEGInterchangeFormat streams and external JPEG tables of image IFDs.
    fn extents(&self, w: &Walk<'_>, ifd: &Ifd) -> Vec<ExtentRule> {
        if !ifd.holds_image() {
            return Vec::new();
        }
        alloc::vec![
            ExtentRule {
                offsets: STRIP_OFFSETS,
                counts: Count::Tag(STRIP_BYTE_COUNTS),
                what: "strip",
                kind: PartKind::Extent,
                fate: self.image_data(w, ifd),
            },
            ExtentRule {
                offsets: TILE_OFFSETS,
                counts: Count::Tag(TILE_BYTE_COUNTS),
                what: "tile",
                kind: PartKind::Extent,
                fate: self.image_data(w, ifd),
            },
            ExtentRule {
                offsets: FREE_OFFSETS,
                counts: Count::Tag(FREE_BYTE_COUNTS),
                what: "free space",
                kind: PartKind::Extent,
                fate: Fate::because(Disposition::Padding, "declared free space"),
            },
            ExtentRule {
                offsets: JPEG_IF_OFFSET,
                counts: Count::Tag(JPEG_IF_LENGTH),
                what: "JPEG stream",
                kind: PartKind::EmbeddedImage,
                fate: self.jpeg_stream(w, ifd),
            },
            ExtentRule {
                offsets: JPEG_Q_TABLES,
                counts: Count::JpegQuantization,
                what: "JPEG quantization table",
                kind: PartKind::Extent,
                fate: self.jpeg_table(w, ifd, JPEG_Q_TABLES),
            },
            ExtentRule {
                offsets: JPEG_DC_TABLES,
                counts: Count::JpegHuffman,
                what: "JPEG DC Huffman table",
                kind: PartKind::Extent,
                fate: self.jpeg_table(w, ifd, JPEG_DC_TABLES),
            },
            ExtentRule {
                offsets: JPEG_AC_TABLES,
                counts: Count::JpegHuffman,
                what: "JPEG AC Huffman table",
                kind: PartKind::Extent,
                fate: self.jpeg_table(w, ifd, JPEG_AC_TABLES),
            },
        ]
    }
}

/// Table lengths describe structural references, not JPEG validity or use.
/// No table payload is allocated or copied. A truncated count prefix still
/// claims its 16 bytes so placement marks the available part malformed.
fn jpeg_table_counts(
    w: &Walk<'_>,
    offsets: &[u64],
    huffman: bool,
    rules: &dyn Rules,
) -> (Vec<u64>, bool, bool) {
    let mut lengths = Vec::new();
    for &offset in offsets {
        if rules.cancelled() {
            return (lengths, false, true);
        }
        if offset == 0 {
            lengths.push(0);
        } else if !huffman {
            lengths.push(64);
        } else {
            if !w.take_scan(16) {
                return (lengths, true, false);
            }
            let counts = w.absolute_offset(offset).and_then(|at| get(w.data, at, 16));
            lengths.push(16 + counts.map_or(0, |v| v.iter().map(|&n| u64::from(n)).sum()));
        }
    }
    (lengths, false, false)
}

/// How much of one strip or tile the decoder reads.
#[derive(Clone, Debug, Default)]
pub struct ChunkUse {
    /// Leading bytes the decoder reads; the rest of the declared length is
    /// a `Dropped` tail. `None` when the end is not found (compressed data
    /// without a count-only reader).
    pub used: Option<u64>,
    /// What the tail is, for its detail.
    pub tail: &'static str,
    /// A remark for the chunk's detail.
    pub note: Option<String>,
    /// The decoder reads `used` bytes whatever the declared length, so a
    /// shorter declared length is read past (image-tiff reads uncompressed
    /// data by row size).
    pub past_count: bool,
    /// Another chunk's extent already covers this one (a decoder reading
    /// every row from the first strip): not listed on its own.
    pub covered: bool,
    /// The decoder never reads this chunk: listed alone as `Skipped`, why.
    pub unread: Option<&'static str>,
    /// What the decoder reads of this chunk was not worked out (a budget ran
    /// out): listed alone as `Unknown`, why.
    pub unknown: Option<&'static str>,
}

/// The decoded layout of one strip or tile.
#[derive(Clone, Copy, Debug)]
pub struct DecodedChunkGeometry {
    /// Decoded bytes of one chunk row (a whole tile row, padding included).
    pub row_bytes: u64,
    /// Chunk rows the decoder reads: those inside the image.
    pub active_rows: u64,
    /// Chunk rows declared (`TileLength` or `RowsPerStrip`).
    pub declared_rows: u64,
    /// Padding bytes per row past the image's right edge.
    pub pad_per_row: u64,
}

impl DecodedChunkGeometry {
    /// Decoded bytes the decoder reads from this chunk.
    pub fn active_bytes(&self) -> Option<u64> {
        self.row_bytes.checked_mul(self.active_rows)
    }
}

/// The decoded layout of `chunks` strips or tiles of `ifd` from its tags, as
/// image-tiff computes it (`readout_for_size`, `chunk_data_dimensions`);
/// `None` for subsampled YCbCr or missing dimensions.
pub fn chunk_geometry(
    w: &Walk<'_>,
    ifd: &Ifd,
    tiles: bool,
    chunks: usize,
) -> Option<Vec<DecodedChunkGeometry>> {
    let one = |tag: u16| {
        w.find_entry(ifd, tag)
            .and_then(|e| w.entry_uints(e, 1).first().copied())
    };
    if one(262) == Some(6) {
        return None;
    }
    let width = one(256)?;
    let height = one(257)?;
    let spp = one(277).unwrap_or(1).max(1);
    let bps = w
        .find_entry(ifd, 258)
        .map(|e| w.entry_uints(e, 64))
        .unwrap_or_else(|| alloc::vec![1]);
    let planar = one(284) == Some(2);
    let bits = if planar {
        *bps.first()?
    } else if bps.len() as u64 == spp {
        bps.iter().try_fold(0u64, |a, &b| a.checked_add(b))?
    } else {
        bps.first()?.checked_mul(spp)?
    };
    let row_bytes_fn = |px: u64| px.checked_mul(bits).map(|b| b.div_ceil(8));
    let mut out = Vec::with_capacity(chunks.min(1 << 20));
    if tiles {
        let (tw, tl) = (one(322)?.max(1), one(323)?.max(1));
        let across = width.div_ceil(tw).max(1);
        let per_plane = across.checked_mul(height.div_ceil(tl).max(1))?;
        let row_bytes = row_bytes_fn(tw)?;
        for k in 0..chunks as u64 {
            let i = k % per_plane;
            let (col, down) = (i % across, i / across);
            let cols_in = tw.min(width.saturating_sub(col.saturating_mul(tw)));
            out.push(DecodedChunkGeometry {
                row_bytes,
                active_rows: tl.min(height.saturating_sub(down.saturating_mul(tl))),
                declared_rows: tl,
                pad_per_row: row_bytes.saturating_sub(row_bytes_fn(cols_in)?),
            });
        }
        return Some(out);
    }
    let rps = one(278).unwrap_or(height).clamp(1, height.max(1));
    let per_plane = height.div_ceil(rps).max(1);
    let row_bytes = row_bytes_fn(width)?;
    for k in 0..chunks as u64 {
        let active_rows = rps.min(height.saturating_sub((k % per_plane).saturating_mul(rps)));
        out.push(DecodedChunkGeometry {
            row_bytes,
            active_rows,
            declared_rows: active_rows,
            pad_per_row: 0,
        });
    }
    Some(out)
}

/// Where a PackBits stream at `data` has produced `need` decoded bytes: the
/// compressed bytes image-tiff's `PackBitsReader` reads by then. `None` when
/// the stream ends first.
fn packbits_end(data: &[u8], need: u64) -> Option<u64> {
    let (mut pos, mut out) = (0usize, 0u64);
    while out < need {
        let h = *data.get(pos)? as i8;
        pos += 1;
        match h {
            -128 => {}
            -127..=-1 => {
                data.get(pos)?;
                pos += 1;
                out += (1 - i64::from(h)) as u64;
            }
            _ => {
                let take = (h as u64 + 1).min(need - out);
                pos = pos.checked_add(usize::try_from(take).ok()?)?;
                if pos > data.len() {
                    return None;
                }
                out += take;
            }
        }
    }
    Some(pos as u64)
}

/// [`Rules::chunk_use`]'s default, after image-tiff's `expand_chunk`: it
/// reads whole chunk rows (right-edge padding included, then discarded) for
/// the rows inside the image only. Uncompressed and PackBits chunks are split
/// at that point; for other compression the end of the coded data is not
/// found.
pub fn default_chunk_use(
    w: &Walk<'_>,
    ifd: &Ifd,
    tiles: bool,
    offs: &[u64],
    cnts: &[u64],
) -> Vec<ChunkUse> {
    let compression = w
        .find_entry(ifd, 259)
        .and_then(|e| w.entry_uints(e, 1).first().copied())
        .unwrap_or(1);
    let geom = chunk_geometry(w, ifd, tiles, cnts.len());
    let mut out = Vec::with_capacity(cnts.len().min(1 << 20));
    for (k, &n) in cnts.iter().enumerate() {
        let g = geom.as_ref().and_then(|g| g.get(k).copied());
        let mut u = ChunkUse::default();
        let Some(g) = g else {
            out.push(u);
            continue;
        };
        let below = g.active_rows < g.declared_rows;
        u.tail = if below {
            "rows below the image (edge-tile padding) and any bytes after them; never read"
        } else {
            "after the rows the decoder reads; never read"
        };
        if g.pad_per_row > 0 {
            u.note = Some(format!(
                "{} padding bytes per decoded row past the image's right edge are read and discarded",
                g.pad_per_row
            ));
        }
        match compression {
            // `create_reader` reads uncompressed data straight from the
            // file: by row size, not by the declared count.
            1 => {
                u.used = g.active_bytes();
                u.past_count = true;
            }
            32773 => {
                // Count-only PackBits over the bytes present, within the walk's
                // scan budget (overlapping chunks would rescan the same bytes).
                let start = offs.get(k).and_then(|&o| w.absolute_offset(o));
                let avail = start.map_or(0, |s| n.min(w.limit().saturating_sub(s)));
                let budget = start.is_some() && g.active_bytes().is_some() && w.take_scan(avail);
                if !budget {
                    u.unknown = Some(
                        "the count-only scan budget is spent; the decoder may read some or all of these bytes",
                    );
                }
                if let (true, Some(s), Some(need)) = (budget, start, g.active_bytes())
                    && let Some(d) = get(w.data, s, avail)
                {
                    match packbits_end(d, need) {
                        Some(end) => u.used = Some(end),
                        None if avail == n => {
                            u.used = Some(n);
                            u.note = Some(
                                "the PackBits data ends before the chunk's rows are complete"
                                    .into(),
                            );
                        }
                        None => {}
                    }
                }
            }
            // Deflate and ZSTD read the file to the end of the stream, which
            // may lie past the declared count.
            8 | 32946 | 50000 => {
                u.note = Some(
                    "the stream is read to its end, which may lie past the declared count".into(),
                );
            }
            _ => {}
        }
        if u.used.is_none() && (below || g.pad_per_row > 0) {
            let edge = "edge tile: its padding pixels are decoded and discarded";
            u.note = Some(match u.note.take() {
                Some(n) => format!("{n}; {edge}"),
                None => edge.into(),
            });
        }
        out.push(u);
    }
    out
}

/// Children for the parts of an entry's inline value field nothing reads:
/// an inline value's tail ([`Rules::value_tail`]) and, when not zero, the
/// field bytes past the value.
fn inline_children(
    w: &Walk<'_>,
    rules: &dyn Rules,
    ifd: &Ifd,
    ei: usize,
    entry: &mut PartCandidate,
) {
    let Some(e) = ifd.entries.get(ei) else { return };
    let size = match w.value_location(e) {
        ValueLocation::Inline => type_size(e.field_type)
            .and_then(|s| s.checked_mul(e.count))
            .unwrap_or(0),
        ValueLocation::Empty => 0,
        _ => return,
    };
    let cap = w.layout.inline_cap();
    let field = e.value_field_offset..e.value_field_offset + cap;
    if size > 0
        && let Some((keep, tail)) = rules.value_tail(w, ifd, ei)
        && keep < size
    {
        let mut detail = format!("{} value bytes {keep}..{size}", tag_name(ifd.kind, e.tag));
        if let Some(n) = &tail.note {
            push_note(&mut detail, n);
        }
        entry.children.push(PartCandidate::new(
            field.start + keep..field.start + size,
            PartKind::Field,
            PartTag::Code(u32::from(e.tag)),
            tail.disposition,
            detail,
        ));
    }
    let unused = field.start + size..field.end;
    if !unused.is_empty()
        && get(w.data, unused.start, unused.end - unused.start)
            .is_some_and(|b| b.iter().any(|&x| x != 0))
    {
        entry.children.push(PartCandidate::new(
            unused,
            PartKind::Gap,
            PartTag::None,
            Disposition::Padding,
            "unused bytes of the inline value field, not zero; nothing reads them".into(),
        ));
    }
}

/// Parse the TIFF whose header is at `base`, with every position below
/// `limit`, following pointers the way `rules` describes.
pub fn walk<'a>(data: &'a [u8], base: u64, limit: u64, rules: &dyn Rules) -> Walk<'a> {
    let limit = limit.min(data.len() as u64);
    let data = &data[..usize::try_from(limit).unwrap_or(data.len())];
    let mut w = Walk {
        data,
        base,
        layout: Layout::new(zencodec::exif::ByteOrder::Little, false),
        magic: 0,
        header: base..base,
        header_ok: false,
        header_ext: None,
        fatal: None,
        ifds: Vec::new(),
        entries_left: entry_budget(limit),
        scan_left: scan_budget(limit),
        tables: BTreeMap::new(),
        by_at: BTreeMap::new(),
        cancelled: false,
        budget_hit: false,
        pointer_reads: 0,
    };
    let rest = limit.saturating_sub(base);
    let layout = match get(data, base, 2) {
        Some(b"II") => Layout::new(zencodec::exif::ByteOrder::Little, false),
        Some(b"MM") => Layout::new(zencodec::exif::ByteOrder::Big, false),
        _ => {
            w.header = base..base + rest.min(2);
            w.fatal = Some("not a TIFF byte-order mark".into());
            return w;
        }
    };
    let (layout, ifd0) = match layout.u16(data, base + 2) {
        Some(43) => {
            let big = Layout {
                is_big_tiff: true,
                ..layout
            };
            // Bytesize of offsets (8) and a reserved zero.
            if big.u16(data, base + 4).is_some_and(|v| v != 8)
                || big.u16(data, base + 6).is_some_and(|v| v != 0)
            {
                w.header = base..base + rest.min(8);
                w.fatal = Some("BigTIFF header with an offset size other than 8".into());
                return w;
            }
            w.magic = 43;
            (big, big.u64(data, base + 8))
        }
        Some(m) if m == 42 || rules.magic(m) => {
            w.magic = m;
            (layout, layout.u32(data, base + 4).map(u64::from))
        }
        Some(m) => {
            w.header = base..base + rest.min(4);
            w.fatal = Some(format!("not a TIFF version number ({m})"));
            return w;
        }
        None => {
            w.header = base..limit;
            w.fatal = Some("truncated TIFF header".into());
            return w;
        }
    };
    w.layout = layout;
    let Some(ifd0) = ifd0 else {
        w.header = base..limit;
        w.fatal = Some("truncated TIFF header".into());
        return w;
    };
    w.header = base..base + layout.header_len();
    w.header_ok = true;
    if let Some((extra, fate)) = rules.header_extension(&w)
        && w.header.end + extra <= limit
    {
        let r = w.header.end..w.header.end + extra;
        let detail = fate.note.map(|n| n.into_owned()).unwrap_or_default();
        w.header_ext = Some((r, fate.disposition, detail));
    }

    let first = w.absolute_offset(ifd0);
    run_queue(&mut w, first, Kind::Page(0), "IFD0".into(), 0, rules);
    w
}

/// Configuration for [`walk_ifd`] when walking a headerless directory (such as a MakerNote IFD).
#[derive(Clone, Debug)]
pub struct IfdWalkConfig {
    /// Base offset that relative offsets inside the IFD are measured from.
    pub base: u64,
    /// Exclusive byte ceiling within `data`.
    pub limit: u64,
    /// Byte order and offset width.
    pub layout: Layout,
    /// Absolute offset of the first directory to parse.
    pub start_offset: u64,
    /// Role classification for the starting directory.
    pub kind: Kind,
    /// Human-readable name for the starting directory.
    pub name: String,
    /// Initial pointer recursion depth.
    pub depth: u8,
}

/// Walk the directories configured by `config` without a TIFF header of their
/// own (for example, a maker-note IFD).
#[allow(dead_code)] // not every crate walks maker notes
pub fn walk_ifd<'a>(data: &'a [u8], config: IfdWalkConfig, rules: &dyn Rules) -> Walk<'a> {
    let limit = config.limit.min(data.len() as u64);
    let data = &data[..usize::try_from(limit).unwrap_or(data.len())];
    let mut w = Walk {
        data,
        base: config.base,
        layout: config.layout,
        magic: 0,
        header: config.start_offset..config.start_offset,
        header_ok: true,
        header_ext: None,
        fatal: None,
        ifds: Vec::new(),
        entries_left: entry_budget(limit),
        scan_left: scan_budget(limit),
        tables: BTreeMap::new(),
        by_at: BTreeMap::new(),
        cancelled: false,
        budget_hit: false,
        pointer_reads: 0,
    };
    run_queue(
        &mut w,
        Some(config.start_offset),
        config.kind,
        config.name,
        config.depth,
        rules,
    );
    w
}

/// Where a pending directory's pointer came from.
#[derive(Clone, Copy)]
enum From {
    Header,
    Entry(usize, usize),
    Next(usize),
}

struct Pending {
    at: Option<u64>,
    kind: Kind,
    name: String,
    followed: bool,
    from: From,
    depth: u8,
}

/// Walk every directory reachable from the first one, breadth first. A
/// directory reached again by another kind of path records that kind, and
/// the pointers that kind follows are queued too.
fn run_queue(
    w: &mut Walk<'_>,
    first: Option<u64>,
    kind: Kind,
    name: String,
    depth: u8,
    rules: &dyn Rules,
) {
    let d = w.data;
    let lay = w.layout;
    let mut queue = VecDeque::new();
    queue.push_back(Pending {
        at: first,
        kind,
        name,
        followed: true,
        from: From::Header,
        depth,
    });
    while let Some(p) = queue.pop_front() {
        let note = |w: &mut Walk<'_>, text: String| match p.from {
            From::Header => w.fatal = Some(text),
            From::Entry(i, e) => add_note(&mut w.ifds[i].entries[e].notes, text),
            From::Next(i) => add_note(&mut w.ifds[i].notes, text),
        };
        let Some(at) = p.at else {
            note(w, format!("{} offset overflows", p.name));
            continue;
        };
        if rules.cancelled() {
            w.cancelled = true;
            break;
        }
        if let Some(&idx) = w.by_at.get(&at) {
            // Reached again: record the new kind of path and queue what it
            // follows from here.
            let ifd = &mut w.ifds[idx];
            // A page chain that comes back to a page is a loop (image-tiff's
            // cycle check ends the chain there), not another kind of path.
            let looped = matches!(p.kind, Kind::Page(_)) && ifd.page().is_some();
            let role = ifd.roles.iter().position(|&(k, _)| k == p.kind);
            let new_kind = !looped && role.is_none() && ifd.roles.len() < MAX_ROLES;
            let upgraded = !looped && p.followed && role.is_some_and(|r| !ifd.roles[r].1);
            match role {
                Some(r) if !looped => ifd.roles[r].1 |= p.followed,
                None if new_kind => ifd.roles.push((p.kind, p.followed)),
                _ => {}
            }
            if new_kind || upgraded {
                ifd.followed |= p.followed;
            }
            let text = if new_kind {
                format!(
                    "{} at {at} is also reached as {}",
                    p.name,
                    kind_name(p.kind)
                )
            } else {
                format!(
                    "{} at {at} was already walked (cycle or shared IFD)",
                    p.name
                )
            };
            note(w, text);
            if (new_kind || upgraded) && w.ifds[idx].problem.is_none() {
                enqueue(w, &mut queue, idx, p.kind, rules);
            }
            continue;
        }
        if w.ifds.len() >= MAX_IFDS {
            w.budget_hit = true;
            note(w, format!("not walked: more than {MAX_IFDS} IFDs"));
            continue;
        }
        // A table overlapping one already parsed is refused only when the
        // decode path does not read it: a directory the decoder follows (the
        // page chain, the EXIF target) is walked anyway, its parts split
        // around the other table, and the entry budget still bounds the
        // total.
        if let Some(other) = w.table_overlap(at) {
            if !p.followed {
                note(
                    w,
                    format!(
                        "{} at {at} overlaps the IFD table at {other}; not walked",
                        p.name
                    ),
                );
                continue;
            }
            note(
                w,
                format!(
                    "{} at {at} overlaps the IFD table at {other}; walked, because the decoder reads it",
                    p.name
                ),
            );
        }
        // A directory the decoder rejects outright (too many entries) is
        // walked as not followed.
        let mut followed = p.followed;
        if followed && let Some(why) = rules.rejects(w, at, p.kind) {
            followed = false;
            note(w, format!("{} at {at}: {why}", p.name));
        }
        let mut budget = w.entries_left;
        let parsed = parse_ifd(d, lay, at, p.kind, p.name.clone(), followed, &mut budget);
        w.entries_left = budget;
        if budget == 0 {
            w.budget_hit = true;
        }
        let Some(mut ifd) = parsed else {
            note(
                w,
                format!("{} offset {at} is past the end of the data", p.name),
            );
            continue;
        };
        if let From::Entry(i, e) = p.from {
            ifd.parent = Some((i, e));
        }
        ifd.depth = p.depth;
        if p.kind == Kind::Page(0) && ifd.problem.is_some() {
            w.fatal = Some(format!(
                "IFD0 {}",
                ifd.problem.as_deref().unwrap_or_default()
            ));
        }
        w.tables.insert(ifd.offset, ifd.end);
        let idx = w.ifds.len();
        w.by_at.insert(at, idx);
        let readable = ifd.problem.is_none();
        w.ifds.push(ifd);
        if readable {
            enqueue(w, &mut queue, idx, p.kind, rules);
        }
    }
}

/// Queue the directories IFD `idx`'s pointer entries and next pointer lead
/// to, as a `kind` directory sees them. Stops queueing at `MAX_IFDS`.
fn enqueue(
    w: &mut Walk<'_>,
    queue: &mut VecDeque<Pending>,
    idx: usize,
    kind: Kind,
    rules: &dyn Rules,
) {
    let base_name = w.ifds[idx].name.clone();
    let followed_here = w.ifds[idx].followed_as(kind);
    for ei in 0..w.ifds[idx].entries.len() {
        let e = &w.ifds[idx].entries[ei];
        let Some((child_kind, label)) = rules.pointer(kind, e) else {
            continue;
        };
        let followed = followed_here && rules.follows(w, &w.ifds[idx], kind, e);
        // Read only the pointers that can still be queued, plus one to tell
        // whether more were left: reading every array in full is quadratic.
        let room = MAX_IFDS.saturating_sub(queue.len() + w.ifds.len());
        if room == 0 {
            w.budget_hit = true;
            add_note(
                &mut w.ifds[idx].entries[ei].notes,
                format!("{label} pointers not walked: more than {MAX_IFDS} IFDs"),
            );
            continue;
        }
        let ptrs = rules.pointer_offsets(w, e, room + 1);
        w.pointer_reads += ptrs.len() as u64;
        if ptrs.is_empty() {
            let text = format!(
                "{label} pointer of type {} not read",
                type_name(e.field_type)
            );
            add_note(&mut w.ifds[idx].entries[ei].notes, text);
        }
        let numbered = ptrs.len() > 1 || child_kind == Kind::Sub;
        for (k, off) in ptrs.into_iter().enumerate() {
            if queue.len() + w.ifds.len() >= MAX_IFDS {
                w.budget_hit = true;
                add_note(
                    &mut w.ifds[idx].entries[ei].notes,
                    format!("further {label} pointers not walked: more than {MAX_IFDS} IFDs"),
                );
                break;
            }
            let name = match (numbered, base_name.len() > 48) {
                (true, false) => format!("{label} {k} of {base_name}"),
                (true, true) => format!("{label} {k} (nested)"),
                (false, false) => format!("{label} of {base_name}"),
                (false, true) => format!("{label} (nested)"),
            };
            queue.push_back(Pending {
                at: w.absolute_offset(off),
                kind: child_kind,
                name,
                followed,
                from: From::Entry(idx, ei),
                depth: w.ifds[idx].depth.saturating_add(1),
            });
        }
    }
    let next = w.ifds[idx].next_ifd_offset;
    if next != 0 && queue.len() + w.ifds.len() >= MAX_IFDS {
        w.budget_hit = true;
        add_note(
            &mut w.ifds[idx].notes,
            format!("not walked: more than {MAX_IFDS} IFDs"),
        );
    } else if next != 0 {
        let followed_next = followed_here && rules.follows_next(w, &w.ifds[idx], kind);
        let (kind, name) = match kind {
            Kind::Page(n) => (
                Kind::Page(n.saturating_add(1)),
                format!("IFD{}", n.saturating_add(1)),
            ),
            other if base_name.len() > 48 => (other, "IFD chained after a sub-IFD".into()),
            other => (other, format!("IFD chained after {base_name}")),
        };
        queue.push_back(Pending {
            at: w.absolute_offset(next),
            kind,
            name,
            followed: followed_next,
            from: From::Next(idx),
            depth: w.ifds[idx].depth,
        });
    }
}

// ── Parts before overlap resolution ────────────────────────────────────

/// A part before overlap resolution, with its own children.
pub struct PartCandidate {
    pub range: Range<u64>,
    pub kind: PartKind,
    pub tag: PartTag,
    pub label: Option<String>,
    pub disposition: Disposition,
    pub detail: String,
    pub children: Vec<PartCandidate>,
    /// For a container whose children account for its contents: the range
    /// they tile; uncovered bytes become `Unreferenced` gaps on emission.
    pub body: Option<Range<u64>>,
    /// The fate and detail of the body's gaps instead of `Unreferenced`
    /// (a walk inside stopped at a budget).
    pub gap: Option<(Disposition, String)>,
    notes: usize,
}

impl PartCandidate {
    pub fn new(
        range: Range<u64>,
        kind: PartKind,
        tag: PartTag,
        disposition: Disposition,
        detail: String,
    ) -> Self {
        Self {
            range,
            kind,
            tag,
            label: None,
            disposition,
            detail,
            children: Vec::new(),
            body: None,
            gap: None,
            notes: 0,
        }
    }

    pub fn note(&mut self, text: &str) {
        self.notes += 1;
        if self.notes <= MAX_NOTES {
            push_note(&mut self.detail, text);
        } else if self.notes == MAX_NOTES + 1 {
            push_note(&mut self.detail, "further overlaps not listed");
        }
    }
}

pub fn push_note(detail: &mut String, text: &str) {
    if !detail.is_empty() {
        detail.push_str("; ");
    }
    detail.push_str(text);
}

fn describe(c: &PartCandidate) -> String {
    let head = c.detail.split(';').next().unwrap_or("");
    format!(
        "{} {}..{} ({head})",
        c.kind.name(),
        c.range.start,
        c.range.end
    )
}

/// `c` cut to `r`, with its body and children cut the same way; `None`
/// when they do not meet. A cut child says so when `mark`.
fn clip(c: &PartCandidate, r: &Range<u64>, mark: bool) -> Option<PartCandidate> {
    let range = c.range.start.max(r.start)..c.range.end.min(r.end);
    if range.start >= range.end {
        return None;
    }
    let mut out = PartCandidate::new(
        range.clone(),
        c.kind,
        c.tag.clone(),
        c.disposition,
        c.detail.clone(),
    );
    out.label = c.label.clone();
    out.notes = c.notes;
    out.gap = c.gap.clone();
    out.body = c
        .body
        .as_ref()
        .map(|b| b.start.max(range.start)..b.end.min(range.end))
        .filter(|b| b.start < b.end);
    out.children = c
        .children
        .iter()
        .filter_map(|ch| clip(ch, &range, true))
        .collect();
    if mark && range != c.range {
        out.note("split by an overlapping part");
    }
    Some(out)
}

/// Parts that may overlap, resolved into non-overlapping siblings. Every
/// byte goes to the candidate whose fate at that byte (the deepest part of
/// its subtree there, or its body's gap fate) ranks strongest; on a tie the
/// candidate inserted first keeps it. Each candidate is then cut to the
/// stretches it won.
#[derive(Default)]
pub struct Placed {
    cands: Vec<PartCandidate>,
}

/// One stretch of a candidate with a single fate.
struct Seg {
    range: Range<u64>,
    rank: u8,
    cand: usize,
}

/// The fate rank of a container's body bytes no child covers.
fn gap_rank(c: &PartCandidate) -> u8 {
    rank(c.gap.as_ref().map_or(Disposition::Unreferenced, |g| g.0))
}

/// Split `c` (clipped to `within`) into stretches of one fate each.
fn segments(c: &PartCandidate, within: &Range<u64>, cand: usize, out: &mut Vec<Seg>) {
    let range = c.range.start.max(within.start)..c.range.end.min(within.end);
    if range.start >= range.end {
        return;
    }
    let body = c
        .body
        .as_ref()
        .filter(|b| b.start >= c.range.start && b.end <= c.range.end);
    let own = |r: Range<u64>, out: &mut Vec<Seg>| {
        if r.start >= r.end {
            return;
        }
        let Some(b) = body else {
            out.push(Seg {
                range: r,
                rank: rank(c.disposition),
                cand,
            });
            return;
        };
        let cuts = [
            (r.start..r.end.min(b.start), rank(c.disposition)),
            (r.start.max(b.start)..r.end.min(b.end), gap_rank(c)),
            (r.start.max(b.end)..r.end, rank(c.disposition)),
        ];
        for (r, rank) in cuts {
            if r.start < r.end {
                out.push(Seg {
                    range: r,
                    rank,
                    cand,
                });
            }
        }
    };
    let mut kids: Vec<&PartCandidate> = c.children.iter().collect();
    kids.sort_by_key(|ch| ch.range.start);
    let mut cursor = range.start;
    for ch in kids {
        let start = ch.range.start.clamp(range.start, range.end);
        if start > cursor {
            own(cursor..start, out);
        }
        segments(ch, &range, cand, out);
        cursor = cursor.max(ch.range.end.min(range.end));
    }
    own(cursor..range.end, out);
}

/// Record that `winner` took bytes `loser` covers.
fn beaten(by: &mut [Vec<usize>], loser: usize, winner: usize) {
    let list = &mut by[loser];
    if list.len() <= MAX_NOTES && !list.contains(&winner) {
        list.push(winner);
    }
}

impl Placed {
    /// Add a candidate. Insertion order breaks ties between equal fates.
    pub fn insert(&mut self, c: PartCandidate) {
        if c.range.start < c.range.end {
            self.cands.push(c);
        }
    }

    /// The parts in file order: each candidate cut to the bytes it won (at
    /// most `MAX_PIECES` pieces), plus an `Unknown` part for each stretch it
    /// won past that cap.
    pub fn into_sorted(self) -> Vec<PartCandidate> {
        use core::cmp::Reverse;
        let mut cands = self.cands;
        let n = cands.len();
        let mut segs = Vec::new();
        for (i, c) in cands.iter().enumerate() {
            segments(c, &c.range, i, &mut segs);
        }
        // Sweep the segment boundaries; the strongest active segment (first
        // candidate on a tie) wins each stretch between two boundaries.
        let mut events: Vec<(u64, bool, usize)> = Vec::with_capacity(segs.len() * 2);
        for (k, sg) in segs.iter().enumerate() {
            events.push((sg.range.start, true, k));
            events.push((sg.range.end, false, k));
        }
        events.sort_unstable_by_key(|&(x, start, k)| (x, start, k));
        let mut active: BTreeSet<(Reverse<u8>, usize, usize)> = BTreeSet::new();
        let mut live = alloc::vec![0u32; n];
        let mut won: Vec<Vec<Range<u64>>> = (0..n).map(|_| Vec::new()).collect();
        let mut by: Vec<Vec<usize>> = (0..n).map(|_| Vec::new()).collect();
        let mut top: Option<usize> = None;
        let mut added = Vec::new();
        let mut i = 0;
        while i < events.len() {
            let x = events[i].0;
            added.clear();
            while i < events.len() && events[i].0 == x {
                let (_, start, k) = events[i];
                let sg = &segs[k];
                let key = (Reverse(sg.rank), sg.cand, k);
                if start {
                    active.insert(key);
                    live[sg.cand] += 1;
                    added.push(sg.cand);
                } else {
                    active.remove(&key);
                    live[sg.cand] -= 1;
                }
                i += 1;
            }
            let now = active.first().map(|&(_, c, _)| c);
            if let Some(wc) = now {
                for &c in &added {
                    if c != wc {
                        beaten(&mut by, c, wc);
                    }
                }
                if let Some(p) = top
                    && p != wc
                    && live[p] > 0
                {
                    beaten(&mut by, p, wc);
                }
                if let Some(&(next, _, _)) = events.get(i) {
                    let r = &mut won[wc];
                    match r.last_mut() {
                        Some(last) if last.end == x => last.end = next,
                        _ => r.push(x..next),
                    }
                }
            }
            top = now;
        }
        // Notes: each winner names what it overlaps, and the children of a
        // candidate left in bytes others won.
        let descs: Vec<Option<String>> = (0..n)
            .map(|k| (!by[k].is_empty()).then(|| describe(&cands[k])))
            .collect();
        for loser in 0..n {
            let Some(desc) = &descs[loser] else { continue };
            for &wc in &by[loser] {
                cands[wc].note(&format!("overlaps {desc}"));
            }
            let mine = &won[loser];
            let lost = cands[loser]
                .children
                .iter()
                .filter(|ch| {
                    let k = mine.partition_point(|r| r.end <= ch.range.start);
                    mine.get(k).is_none_or(|r| r.start >= ch.range.end)
                })
                .count();
            if lost > 0 {
                let wc = by[loser][0];
                cands[wc].note(&format!(
                    "{lost} part(s) of {desc} lie in bytes other parts take and are not listed"
                ));
            }
        }
        let mut parts = Vec::new();
        for (k, c) in cands.into_iter().enumerate() {
            let pieces = core::mem::take(&mut won[k]);
            if pieces.len() == 1 && pieces[0] == c.range {
                parts.push(c);
                continue;
            }
            let others = by[k].len();
            let more = if others > MAX_NOTES { "+" } else { "" };
            let total = pieces.len();
            let listed = total.min(MAX_PIECES);
            let desc = descs[k].clone().unwrap_or_else(|| describe(&c));
            for (j, r) in pieces.into_iter().enumerate() {
                if j >= MAX_PIECES {
                    // Past the cap a piece is not listed, but the decoder may
                    // still read its bytes.
                    parts.push(PartCandidate::new(
                        r,
                        PartKind::Gap,
                        PartTag::None,
                        Disposition::Unknown,
                        format!(
                            "part of {desc}; not listed past {MAX_PIECES} overlaps; the decoder may read it"
                        ),
                    ));
                    continue;
                }
                let Some(mut piece) = clip(&c, &r, false) else {
                    continue;
                };
                piece.note(&format!(
                    "overlaps {}{more} other part(s); piece {} of {listed}{}",
                    others.max(1),
                    j + 1,
                    if total > listed {
                        "; the rest is not listed"
                    } else {
                        ""
                    }
                ));
                parts.push(piece);
            }
        }
        parts.sort_by_key(|c| c.range.start);
        parts
    }
}

/// A placed TIFF.
pub struct Placement {
    /// Parts in file order.
    pub parts: Vec<PartCandidate>,
    /// Furthest byte any part or claim reaches, clipped to the TIFF.
    pub logical_end: u64,
    /// Whether IFD0 was read whole.
    pub ifd0_ok: bool,
    /// Whether a budget or cap stopped part of the walk (gaps are then
    /// `Unknown`, [`BUDGET_GAP`]).
    pub budget_hit: bool,
}

/// Turn a walk into non-overlapping parts. `first` are placed right after
/// the header, ahead of the TIFF's own parts.
pub fn place(w: &mut Walk<'_>, rules: &dyn Rules, first: Vec<PartCandidate>) -> Placement {
    let limit = w.limit();
    let mut placed = Placed::default();
    let mut logical_end = w.header.end;
    let ifd0_ok = w
        .ifds
        .first()
        .is_some_and(|i| i.kind == Kind::Page(0) && i.problem.is_none());
    if !ifd0_ok {
        logical_end = limit;
    }
    if w.header.end > w.header.start {
        let mut c = if w.header_ok {
            let what = if w.layout.is_big_tiff {
                "BigTIFF header"
            } else {
                "TIFF header"
            };
            PartCandidate::new(
                w.header.clone(),
                PartKind::Header,
                PartTag::None,
                Disposition::Structure,
                what.into(),
            )
        } else {
            let why = w.fatal.clone().unwrap_or_default();
            PartCandidate::new(
                w.header.clone(),
                PartKind::Header,
                PartTag::None,
                Disposition::Malformed,
                why,
            )
        };
        if w.header_ok
            && let Some(why) = &w.fatal
        {
            c.note(why);
        }
        placed.insert(c);
    }
    if let Some((r, d, detail)) = w.header_ext.clone() {
        placed.insert(PartCandidate::new(
            r,
            PartKind::Header,
            PartTag::None,
            d,
            detail,
        ));
    }
    for c in first {
        logical_end = logical_end.max(c.range.end);
        placed.insert(c);
    }

    // Values and extents first, so pointer problems land on entries before
    // the entries become parts.
    let mut values: Vec<PartCandidate> = Vec::new();
    // Extent candidates for the whole TIFF: every listed part covers a byte,
    // so more than the input's length (plus slack) can never be listed.
    let mut extents_left = limit.saturating_add(4096);
    for i in 0..w.ifds.len() {
        if rules.cancelled() {
            w.cancelled = true;
            break;
        }
        let ifd = &w.ifds[i];
        if ifd.problem.is_some() {
            continue;
        }
        let mut notes: Vec<(usize, String)> = Vec::new();
        for (ei, e) in ifd.entries.iter().enumerate() {
            let ValueLocation::OutOfLine {
                offset: off,
                byte_len: size,
            } = w.value_location(e)
            else {
                continue;
            };
            let fate = rules.value(w, ifd, ei);
            let mut detail = format!("{} value, {}", tag_name(ifd.kind, e.tag), ifd.name);
            if let Some(n) = &fate.note {
                push_note(&mut detail, n);
            }
            let end = off.saturating_add(size);
            if off >= limit {
                notes.push((ei, format!("value at {off} is past the end of the data")));
                logical_end = limit;
                continue;
            }
            let mut disp = fate.disposition;
            if end > limit {
                push_note(&mut detail, "truncated by the end of the data");
                disp = Disposition::Malformed;
                logical_end = limit;
            }
            logical_end = logical_end.max(end.min(limit));
            let mut c = PartCandidate::new(
                off..end.min(limit),
                PartKind::Field,
                PartTag::Code(u32::from(e.tag)),
                disp,
                detail,
            );
            if end <= limit
                && let Some((keep, tail)) = rules.value_tail(w, ifd, ei)
                && keep < size
            {
                let mut t = String::new();
                if let Some(n) = &tail.note {
                    push_note(&mut t, n);
                }
                c.children.push(PartCandidate::new(
                    off + keep..end,
                    PartKind::Field,
                    PartTag::Code(u32::from(e.tag)),
                    tail.disposition,
                    t,
                ));
            }
            values.push(c);
        }
        for rule in rules.extents(w, ifd) {
            let Some(oe) = w.find_entry(ifd, rule.offsets) else {
                continue;
            };
            if extents_left == 0 {
                w.budget_hit = true;
                notes.push((
                    ifd.entries
                        .iter()
                        .rposition(|e| e.tag == rule.offsets)
                        .unwrap_or(0),
                    "further extents not listed: the file's extent budget is spent".into(),
                ));
                continue;
            }
            let max = usize::try_from((limit / 4 + 1).min(extents_left)).unwrap_or(usize::MAX);
            let offs = w.entry_uints(oe, max);
            let cnts = match rule.counts {
                Count::Tag(ct) => match w.find_entry(ifd, ct) {
                    Some(ce) => w.entry_uints(ce, max),
                    None => continue,
                },
                Count::ToEnd => offs
                    .first()
                    .and_then(|&o| w.absolute_offset(o))
                    .map(|a| alloc::vec![limit.saturating_sub(a)])
                    .unwrap_or_default(),
                Count::Bytes(n) => alloc::vec![n],
                Count::JpegQuantization | Count::JpegHuffman => {
                    let huffman = matches!(rule.counts, Count::JpegHuffman);
                    let (lengths, exhausted, cancelled) =
                        jpeg_table_counts(w, &offs, huffman, rules);
                    w.budget_hit |= exhausted || oe.count > max as u64;
                    w.cancelled |= cancelled;
                    lengths
                }
            };
            let oi = ifd
                .entries
                .iter()
                .rposition(|e| e.tag == rule.offsets)
                .unwrap_or(0);
            let pixels = rule.fate.disposition == Disposition::ImageData
                && matches!(rule.offsets, STRIP_OFFSETS | TILE_OFFSETS);
            let uses = if pixels {
                let n = offs.len().min(cnts.len());
                rules.chunk_use(w, ifd, rule.offsets == TILE_OFFSETS, &offs[..n], &cnts[..n])
            } else {
                Vec::new()
            };
            let emit = |r: Range<u64>,
                        first: usize,
                        last: usize,
                        values: &mut Vec<PartCandidate>,
                        notes: &mut Vec<(usize, String)>| {
                let which = if first == last {
                    format!("{} {first}", rule.what)
                } else {
                    format!("{}s {first}..={last}", rule.what)
                };
                if r.start >= limit {
                    notes.push((
                        oi,
                        format!("{which} at {} is past the end of the data", r.start),
                    ));
                    return;
                }
                let mut detail = format!("{}, {which}", ifd.name);
                if let Some(n) = &rule.fate.note {
                    push_note(&mut detail, n);
                }
                if pixels
                    && (first..=last).any(|k| {
                        uses.get(k).is_none_or(|u| {
                            u.used.is_none() && u.unread.is_none() && u.unknown.is_none()
                        })
                    })
                {
                    push_note(
                        &mut detail,
                        "bytes after the end of the coded data are not split out",
                    );
                }
                if first == last
                    && let Some(n) = uses.get(first).and_then(|u| u.note.as_deref())
                {
                    push_note(&mut detail, n);
                }
                let mut disp = rule.fate.disposition;
                if r.end > limit {
                    push_note(&mut detail, "truncated by the end of the data");
                    disp = Disposition::Malformed;
                }
                values.push(PartCandidate::new(
                    r.start..r.end.min(limit),
                    rule.kind,
                    PartTag::Code(u32::from(rule.offsets)),
                    disp,
                    detail,
                ));
            };
            // Merge index-consecutive extents that are also byte-contiguous.
            let mut run: Option<(Range<u64>, usize, usize)> = None;
            for (k, (&o, &n)) in offs.iter().zip(cnts.iter()).enumerate() {
                let Some(start) = w.absolute_offset(o) else {
                    notes.push((
                        oi,
                        format!("{} {k}: offset overflows the TIFF base", rule.what),
                    ));
                    continue;
                };
                if n == 0 || uses.get(k).is_some_and(|u| u.covered) {
                    continue;
                }
                if extents_left == 0 {
                    w.budget_hit = true;
                    break;
                }
                extents_left -= 1;
                // A chunk the decoder never reads is listed alone.
                let alone = uses.get(k).and_then(|u| {
                    u.unread
                        .map(|why| (Disposition::Skipped, why))
                        .or(u.unknown.map(|why| (Disposition::Unknown, why)))
                });
                if let Some((fate, why)) = alone {
                    if let Some((r, first, last)) = run.take() {
                        emit(r, first, last, &mut values, &mut notes);
                    }
                    let before = values.len();
                    let end = start.saturating_add(n);
                    logical_end = logical_end.max(end.min(limit));
                    emit(start..end, k, k, &mut values, &mut notes);
                    if values.len() > before
                        && let Some(c) = values.last_mut()
                    {
                        if c.disposition != Disposition::Malformed {
                            c.disposition = fate;
                        }
                        push_note(&mut c.detail, why);
                    }
                    continue;
                }
                // A chunk the decoder reads by size runs to what it reads.
                let read = uses
                    .get(k)
                    .filter(|u| u.past_count)
                    .and_then(|u| u.used)
                    .filter(|&used| used > n);
                let end = start.saturating_add(read.unwrap_or(n));
                logical_end = logical_end.max(end.min(limit));
                if end > limit {
                    logical_end = limit;
                }
                // A chunk declared longer than the bytes the decoder reads, or
                // with a remark of its own, is listed alone; the unread tail
                // becomes a child.
                let u = uses.get(k);
                let tail = u
                    .and_then(|u| u.used)
                    .filter(|&used| used < n && end <= limit);
                if tail.is_some() || read.is_some() || u.is_some_and(|u| u.note.is_some()) {
                    if let Some((r, first, last)) = run.take() {
                        emit(r, first, last, &mut values, &mut notes);
                    }
                    let before = values.len();
                    emit(start..end, k, k, &mut values, &mut notes);
                    if let Some(used) = read
                        && values.len() > before
                        && let Some(c) = values.last_mut()
                    {
                        push_note(
                            &mut c.detail,
                            &format!("declared {n} bytes; the decoder reads {used}, by row size"),
                        );
                    }
                    if let Some(used) = tail
                        && values.len() > before
                        && let Some(c) = values.last_mut()
                    {
                        let what = u.map_or("", |u| u.tail);
                        c.children.push(PartCandidate::new(
                            start + used..end,
                            rule.kind,
                            PartTag::Code(u32::from(rule.offsets)),
                            Disposition::Dropped,
                            format!("{what} (the decoder reads the first {used} bytes)"),
                        ));
                    }
                    continue;
                }
                run = match run {
                    Some((r, first, last)) if r.end == start && last + 1 == k => {
                        Some((r.start..end, first, k))
                    }
                    other => {
                        if let Some((r, first, last)) = other {
                            emit(r, first, last, &mut values, &mut notes);
                        }
                        Some((start..end, k, k))
                    }
                };
            }
            if let Some((r, first, last)) = run {
                emit(r, first, last, &mut values, &mut notes);
            }
        }
        for (ei, text) in notes {
            if let Some(e) = w.ifds[i].entries.get_mut(ei) {
                add_note(&mut e.notes, text);
            }
        }
    }

    // Directories with their entries.
    for ifd in &w.ifds {
        let fate = match &ifd.problem {
            Some(p) => Fate::because(Disposition::Malformed, p.clone()),
            None => rules.ifd(w, ifd),
        };
        let mut detail = format!("{}, {} entries", ifd.name, ifd.entries.len());
        if let Some(n) = &fate.note {
            push_note(&mut detail, n);
        }
        if ifd.roles.len() > 1 {
            let others: Vec<String> = ifd.roles[1..].iter().map(|&(k, _)| kind_name(k)).collect();
            push_note(
                &mut detail,
                &format!("also reached as {}", others.join(", ")),
            );
        }
        for n in &ifd.notes {
            push_note(&mut detail, &format!("next IFD: {n}"));
        }
        let mut c = PartCandidate::new(
            ifd.offset..ifd.end,
            PartKind::Ifd,
            PartTag::None,
            fate.disposition,
            detail,
        );
        logical_end = logical_end.max(ifd.end);
        if ifd.problem.is_some() {
            logical_end = limit;
        }
        for (ei, e) in ifd.entries.iter().enumerate() {
            let fate = if ifd.problem.is_some() {
                Fate::because(Disposition::Malformed, "in an unreadable IFD")
            } else {
                rules.entry(w, ifd, ei)
            };
            let mut detail = format!(
                "{} {}[{}]",
                tag_name(ifd.kind, e.tag),
                type_name(e.field_type),
                e.count
            );
            if let Some(n) = &fate.note {
                push_note(&mut detail, n);
            }
            for n in &e.notes {
                push_note(&mut detail, n);
            }
            let mut entry = PartCandidate::new(
                e.offset..e.offset + w.layout.entry_len(),
                PartKind::Field,
                PartTag::Code(u32::from(e.tag)),
                fate.disposition,
                detail,
            );
            if ifd.problem.is_none() {
                inline_children(w, rules, ifd, ei, &mut entry);
            }
            c.children.push(entry);
        }
        placed.insert(c);
    }
    // Overlapping bytes take the strongest fate (`Placed`); on a tie the
    // header, directories and then values in file order keep them.
    for v in values {
        placed.insert(v);
    }
    Placement {
        parts: placed.into_sorted(),
        logical_end,
        ifd0_ok,
        budget_hit: w.budget_hit,
    }
}

// ── Emission ───────────────────────────────────────────────────────────

/// Push `c` (and its children) under `parent`.
pub fn emit(
    inv: &mut Inventory,
    parent: Option<PartId>,
    c: PartCandidate,
) -> Result<(), InventoryError> {
    let body = c
        .body
        .clone()
        .filter(|b| b.start >= c.range.start && b.end <= c.range.end);
    let gap = c.gap.clone();
    let mut p = Part::new(c.kind, c.tag, c.range, c.disposition);
    if let Some(l) = c.label {
        p = p.with_label(l);
    }
    if !c.detail.is_empty() {
        p = p.with_detail(c.detail);
    }
    if let Some(b) = body.clone() {
        p = p.with_body(b);
    }
    let id = inv.push(parent, p)?;
    let mut children = c.children;
    children.sort_by_key(|ch| ch.range.start);
    for ch in children {
        emit(inv, Some(id), ch)?;
    }
    if body.is_some() {
        match gap {
            Some((d, detail)) => {
                let before = inv.parts().len();
                inv.fill_gaps(Some(id), d)?;
                for gap in inv.children(Some(id)) {
                    if gap.index() >= before {
                        inv.set_detail(gap, detail.clone());
                    }
                }
            }
            None => inv.fill_gaps(Some(id), Disposition::Unreferenced)?,
        }
    }
    Ok(())
}

/// Push top-level `parts` (non-overlapping, in file order) with gaps between
/// them: before `logical_end` a gap is `gap` (a lone odd-offset byte between
/// parts is a word-alignment pad); the caller's trailing fill covers the
/// rest.
pub fn emit_top(
    inv: &mut Inventory,
    data: &[u8],
    parts: Vec<PartCandidate>,
    logical_end: u64,
    gap: (Disposition, Option<String>),
) -> Result<(), InventoryError> {
    let len = data.len() as u64;
    let mut cursor = 0u64;
    let push_gap = |inv: &mut Inventory, r: Range<u64>| -> Result<(), InventoryError> {
        let end = r.end.min(logical_end);
        if r.start >= end {
            return Ok(());
        }
        let mut part = Part::new(PartKind::Gap, PartTag::None, r.start..end, gap.0);
        if let Some(d) = &gap.1 {
            part = part.with_detail(d.clone());
        } else if gap.0 == Disposition::Unreferenced
            && end - r.start == 1
            && r.start % 2 == 1
            && end < logical_end
        {
            let byte = get(data, r.start, 1).map_or(0, |b| b[0]);
            part = Part::new(
                PartKind::Gap,
                PartTag::None,
                r.start..end,
                Disposition::Padding,
            )
            .with_detail(if byte == 0 {
                "word-alignment pad byte"
            } else {
                "word-alignment pad byte (non-zero)"
            });
        }
        inv.push(None, part)?;
        Ok(())
    };
    for c in parts {
        if c.range.start > cursor {
            push_gap(inv, cursor..c.range.start)?;
        }
        cursor = cursor.max(c.range.end);
        emit(inv, None, c)?;
    }
    if cursor < len {
        push_gap(inv, cursor..len)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zencodec::inventory::MetadataKind;

    /// xorshift64*: deterministic, no dependency.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    const FATES: [Disposition; 10] = [
        Disposition::Metadata(MetadataKind::Xmp),
        Disposition::Metadata(MetadataKind::Exif),
        Disposition::Structure,
        Disposition::ImageData,
        Disposition::Malformed,
        Disposition::Dropped,
        Disposition::Padding,
        Disposition::Skipped,
        Disposition::Unknown,
        Disposition::Unreferenced,
    ];

    /// A random candidate inside `r`: a table with entry children, a value
    /// with a tail child, or a container with a body, children and a gap
    /// fate, nested up to `depth` levels.
    fn random_cand(rng: &mut Rng, r: Range<u64>, depth: u32) -> PartCandidate {
        let disp = FATES[rng.below(FATES.len() as u64) as usize];
        let mut c = PartCandidate::new(
            r.clone(),
            PartKind::Field,
            PartTag::None,
            disp,
            String::new(),
        );
        let len = r.end - r.start;
        if depth == 0 || len < 2 {
            return c;
        }
        let inner = match rng.below(4) {
            // A value with a tail it does not consume.
            0 => {
                let keep = rng.below(len);
                c.children
                    .push(random_cand(rng, r.start + keep..r.end, depth - 1));
                return c;
            }
            // A container: children tile part of its body.
            1 => {
                let a = r.start + rng.below(len);
                let b = a + 1 + rng.below(r.end - a);
                c.body = Some(a..b);
                if rng.below(2) == 0 {
                    c.gap = Some((Disposition::Unknown, "budget".into()));
                }
                a..b
            }
            // A table: entries anywhere in it.
            2 => r.clone(),
            _ => return c,
        };
        let mut at = inner.start;
        while at < inner.end && c.children.len() < 4 {
            let start = at + rng.below(3);
            if start >= inner.end {
                break;
            }
            let end = start + 1 + rng.below((inner.end - start).min(12));
            c.children.push(random_cand(rng, start..end, depth - 1));
            at = end;
        }
        c
    }

    /// The fate rank the inventory gives byte `b` of `c`: its deepest part
    /// there, or its body's gap fate.
    fn at(c: &PartCandidate, b: u64) -> Option<u8> {
        if !c.range.contains(&b) {
            return None;
        }
        for ch in &c.children {
            if let Some(r) = at(ch, b) {
                return Some(r);
            }
        }
        match &c.body {
            Some(body) if body.contains(&b) => Some(gap_rank(c)),
            _ => Some(rank(c.disposition)),
        }
    }

    /// Children lie inside their parent (and its body) and do not overlap.
    fn well_formed(c: &PartCandidate) {
        let mut kids: Vec<&PartCandidate> = c.children.iter().collect();
        kids.sort_by_key(|ch| ch.range.start);
        let mut end = c.range.start;
        for ch in kids {
            assert!(ch.range.start >= end && ch.range.end <= c.range.end);
            assert!(ch.range.start < ch.range.end);
            end = ch.range.end;
            well_formed(ch);
        }
        if let Some(b) = &c.body {
            assert!(b.start >= c.range.start && b.end <= c.range.end);
        }
    }

    #[test]
    fn every_byte_takes_the_strongest_fate() {
        const SPACE: u64 = 48;
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for round in 0..4000 {
            let n = 1 + rng.below(8) as usize;
            let cands: Vec<PartCandidate> = (0..n)
                .map(|_| {
                    let a = rng.below(SPACE);
                    let b = a + 1 + rng.below(SPACE - a);
                    random_cand(&mut rng, a..b, 3)
                })
                .collect();
            let expect: Vec<Option<u8>> = (0..SPACE)
                .map(|b| cands.iter().filter_map(|c| at(c, b)).max())
                .collect();
            let mut placed = Placed::default();
            for c in cands {
                placed.insert(c);
            }
            let parts = placed.into_sorted();
            let mut end = 0;
            for p in &parts {
                assert!(p.range.start >= end, "round {round}: siblings overlap");
                assert!(!p.detail.contains("not listed past"), "round {round}");
                end = p.range.end;
                well_formed(p);
            }
            for b in 0..SPACE {
                let got = parts.iter().find_map(|p| at(p, b));
                assert_eq!(got, expect[b as usize], "round {round}, byte {b}");
            }
        }
    }

    #[test]
    fn exif3_utf8_type_129_is_recognized() {
        assert_eq!(type_size(129), Some(1));
        assert_eq!(type_name(129), "UTF8");
    }
}
