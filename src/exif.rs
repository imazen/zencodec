//! Always-on EXIF policy types and bounded classic-TIFF orientation/color reader & patcher.
//!
//! Full EXIF IFD-tree parsing, category filtering, and TIFF re-serialization live in the
//! optional `zenmeta` crate (`zenmeta::exif` and `zenmeta::metadata::filter`). Keeping only
//! the policy types and a small bounded classic-TIFF entry reader/patcher in `zencodec` lets
//! every codec reconcile orientation (`0x0112`) and ColorSpace (`0xA001`) without pulling
//! heavy metadata rewriting into its binary.

use alloc::borrow::Cow;
use alloc::vec::Vec;
use whereat::{At, at};
use zenpixels::Orientation;

const EXIF_PREFIX: &[u8] = b"Exif\0\0";
const TIFF_HEADER_SIZE: usize = 8;
const MAX_IFD_ENTRIES: u16 = 1000;

const TAG_ORIENTATION: u16 = 0x0112;
const TAG_SUB_IFDS: u16 = 0x014A;
const TAG_EXIF_IFD: u16 = 0x8769;
const TAG_GPS_IFD: u16 = 0x8825;
const TAG_INTEROP_IFD: u16 = 0xA005;
const TAG_COLOR_SPACE: u16 = 0xA001;

const TIFF_SHORT: u16 = 3;
const TIFF_LONG: u16 = 4;
const TIFF_IFD: u16 = 13;

/// TIFF byte order, preserved across a parse → serialize round-trip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByteOrder {
    /// Little-endian (`II`, Intel).
    Little,
    /// Big-endian (`MM`, Motorola).
    Big,
}

impl ByteOrder {
    /// Read a `u16` at `offset` in `buf`.
    #[inline]
    pub fn read_u16(self, buf: &[u8], offset: usize) -> Option<u16> {
        let bytes: [u8; 2] = buf.get(offset..offset.checked_add(2)?)?.try_into().ok()?;
        Some(match self {
            Self::Little => u16::from_le_bytes(bytes),
            Self::Big => u16::from_be_bytes(bytes),
        })
    }

    /// Read a `u32` at `offset` in `buf`.
    #[inline]
    pub fn read_u32(self, buf: &[u8], offset: usize) -> Option<u32> {
        let bytes: [u8; 4] = buf.get(offset..offset.checked_add(4)?)?.try_into().ok()?;
        Some(match self {
            Self::Little => u32::from_le_bytes(bytes),
            Self::Big => u32::from_be_bytes(bytes),
        })
    }

    #[inline]
    pub(crate) fn write_u16(self, dst: &mut [u8], value: u16) {
        let bytes = match self {
            Self::Little => value.to_le_bytes(),
            Self::Big => value.to_be_bytes(),
        };
        dst.copy_from_slice(&bytes);
    }

    #[inline]
    pub(crate) fn write_u32(self, dst: &mut [u8], value: u32) {
        let bytes = match self {
            Self::Little => value.to_le_bytes(),
            Self::Big => value.to_be_bytes(),
        };
        dst.copy_from_slice(&bytes);
    }
}

/// Element byte width for classic TIFF 6.0 / Exif 3.0 field types.
///
/// Recognizes types `1..=13` and Exif 3.0 UTF-8 (`type 129`, width 1).
/// Rejects BigTIFF-only types (`16..=18`) and unknown codes.
#[inline]
pub const fn classic_type_size(kind: u16) -> Option<usize> {
    Some(match kind {
        1 | 2 | 6 | 7 | 129 => 1,
        3 | 8 => 2,
        4 | 9 | 11 | 13 => 4,
        5 | 10 | 12 => 8,
        _ => return None,
    })
}

/// Parsed classic-TIFF header (magic `42`) over a borrowed EXIF/TIFF blob.
#[derive(Clone, Copy, Debug)]
pub struct ClassicTiff<'a> {
    /// TIFF bytes starting at `II` / `MM` (after any stripped `Exif\0\0` prefix).
    pub tiff: &'a [u8],
    /// Byte offset of `tiff` within the original caller buffer (`0` or `6`).
    pub prefix_len: usize,
    /// Byte order declared in the header.
    pub order: ByteOrder,
    /// Offset of IFD0 relative to `tiff`.
    pub ifd0_offset: usize,
}

/// One raw entry found in a classic-TIFF IFD.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawIfdEntry<'a> {
    /// Tag number.
    pub tag: u16,
    /// TIFF field type code.
    pub kind: u16,
    /// Declared element count.
    pub count: u32,
    /// Offset of the value bytes relative to the TIFF header.
    pub value_offset: usize,
    /// Whether the value is stored inline in the 4-byte value-or-offset field.
    pub is_inline: bool,
    /// Resolved value slice (`count * classic_type_size(kind)` bytes).
    pub value: &'a [u8],
}

impl<'a> ClassicTiff<'a> {
    /// Parse a classic-TIFF header from raw TIFF bytes or an `Exif\0\0`-prefixed APP1 payload.
    ///
    /// Rejects BigTIFF (magic `43`) and any header whose IFD0 offset is out of bounds.
    pub fn parse(data: &'a [u8]) -> Option<Self> {
        let (tiff, prefix_len) = match data.strip_prefix(EXIF_PREFIX) {
            Some(rest) => (rest, EXIF_PREFIX.len()),
            None => (data, 0),
        };
        if tiff.len() < TIFF_HEADER_SIZE {
            return None;
        }
        let order = match &tiff[..2] {
            b"II" => ByteOrder::Little,
            b"MM" => ByteOrder::Big,
            _ => return None,
        };
        if order.read_u16(tiff, 2)? != 42 {
            return None;
        }
        let ifd0_offset = usize::try_from(order.read_u32(tiff, 4)?).ok()?;
        if ifd0_offset < TIFF_HEADER_SIZE || ifd0_offset >= tiff.len() {
            return None;
        }
        Some(Self {
            tiff,
            prefix_len,
            order,
            ifd0_offset,
        })
    }

    /// Find the first valid entry with `target_tag` in the IFD at `ifd_offset`.
    ///
    /// Bounded to at most `MAX_IFD_ENTRIES` entries; skips individual entries with
    /// unknown types or out-of-bounds value spans without panicking.
    pub fn find_entry(&self, ifd_offset: usize, target_tag: u16) -> Option<RawIfdEntry<'a>> {
        let count = self.order.read_u16(self.tiff, ifd_offset)?;
        if count > MAX_IFD_ENTRIES {
            return None;
        }
        let entries_start = ifd_offset.checked_add(2)?;
        for i in 0..usize::from(count) {
            let e = entries_start.checked_add(i.checked_mul(12)?)?;
            if e.checked_add(12)? > self.tiff.len() {
                break;
            }
            let tag = self.order.read_u16(self.tiff, e)?;
            if tag != target_tag {
                continue;
            }
            let kind = self.order.read_u16(self.tiff, e + 2)?;
            let elem_count = self.order.read_u32(self.tiff, e + 4)?;
            let Some(elem_size) = classic_type_size(kind) else {
                continue;
            };
            let Some(total) = usize::try_from(elem_count)
                .ok()
                .and_then(|n| n.checked_mul(elem_size))
            else {
                continue;
            };
            let is_inline = total <= 4;
            let value_offset = if is_inline {
                e + 8
            } else {
                match usize::try_from(self.order.read_u32(self.tiff, e + 8)?) {
                    Ok(off) => off,
                    Err(_) => continue,
                }
            };
            let Some(end) = value_offset.checked_add(total) else {
                continue;
            };
            let Some(value) = self.tiff.get(value_offset..end) else {
                continue;
            };
            return Some(RawIfdEntry {
                tag,
                kind,
                count: elem_count,
                value_offset,
                is_inline,
                value,
            });
        }
        None
    }

    /// Read the first `SHORT` or `LONG` scalar from an entry, if its type is integer.
    pub fn entry_u32(&self, entry: &RawIfdEntry<'_>) -> Option<u32> {
        match entry.kind {
            TIFF_SHORT => self.order.read_u16(entry.value, 0).map(u32::from),
            TIFF_LONG | TIFF_IFD => self.order.read_u32(entry.value, 0),
            _ => None,
        }
    }

    /// Offset of the Exif sub-IFD (`0x8769`), if present in IFD0 and in bounds.
    pub fn exif_ifd_offset(&self) -> Option<usize> {
        let ptr = self.find_entry(self.ifd0_offset, TAG_EXIF_IFD)?;
        if ptr.count != 1 || !matches!(ptr.kind, TIFF_LONG | TIFF_IFD) {
            return None;
        }
        let off = usize::try_from(self.entry_u32(&ptr)?).ok()?;
        if off < TIFF_HEADER_SIZE || off == self.ifd0_offset || off >= self.tiff.len() {
            return None;
        }
        Some(off)
    }
}

/// Parse the EXIF Orientation tag (`0x0112`) from a classic-TIFF/EXIF blob.
pub(crate) fn parse_orientation(data: &[u8]) -> Option<Orientation> {
    let tiff = ClassicTiff::parse(data)?;
    let entry = tiff.find_entry(tiff.ifd0_offset, TAG_ORIENTATION)?;
    if !matches!(entry.kind, TIFF_SHORT | TIFF_LONG) {
        return None;
    }
    let val = tiff.entry_u32(&entry)?;
    u8::try_from(val).ok().and_then(Orientation::from_exif)
}

fn patch_inline_int(
    data: &[u8],
    tiff: &ClassicTiff<'_>,
    entry: &RawIfdEntry<'_>,
    val: u32,
) -> Option<Vec<u8>> {
    let size = match entry.kind {
        TIFF_SHORT => 2usize,
        TIFF_LONG => 4usize,
        _ => return None,
    };
    if !entry.is_inline
        || entry.count == 0
        || entry.value.len() < size
        || (entry.count as usize).saturating_mul(size) > 4
    {
        return None;
    }
    let off = tiff.prefix_len.checked_add(entry.value_offset)?;
    let mut out = data.to_vec();
    let dst = out.get_mut(off..off.checked_add(size)?)?;
    match tiff.order {
        ByteOrder::Big => dst.copy_from_slice(&val.to_be_bytes()[4 - size..]),
        ByteOrder::Little => dst.copy_from_slice(&val.to_le_bytes()[..size]),
    }
    Some(out)
}

/// Patch the inline EXIF Orientation tag (`0x0112`) in place, returning a new buffer.
pub(crate) fn set_orientation(data: &[u8], value: Orientation) -> Option<Vec<u8>> {
    let tiff = ClassicTiff::parse(data)?;
    let entry = tiff.find_entry(tiff.ifd0_offset, TAG_ORIENTATION)?;
    patch_inline_int(data, &tiff, &entry, u32::from(value.to_exif()))
}

/// Patch the inline EXIF ColorSpace tag (`0xA001`) in the Exif sub-IFD in place.
pub(crate) fn set_color_space(data: &[u8], value: u16) -> Option<Vec<u8>> {
    let tiff = ClassicTiff::parse(data)?;
    let exif_off = tiff.exif_ifd_offset()?;
    let entry = tiff.find_entry(exif_off, TAG_COLOR_SPACE)?;
    patch_inline_int(data, &tiff, &entry, u32::from(value))
}

/// Why [`upsert_exif_orientation`](crate::helpers::upsert_exif_orientation) refused
/// to reconcile an EXIF/TIFF blob with the requested [`Orientation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExifOrientationError {
    /// Input is not a valid classic TIFF (magic `42`), is BigTIFF (magic `43`),
    /// or has a truncated/out-of-bounds IFD0, next-IFD pointer, value span, or
    /// sub-IFD pointer.
    InvalidTiff,
    /// IFD0 has an unsupported or ambiguous layout: duplicate Orientation (`0x0112`)
    /// entries, a non-scalar (`count != 1`) or non-integer (`SHORT`/`LONG`)
    /// Orientation entry, or unsorted IFD0 entries when appending a replacement IFD0.
    UnsupportedLayout,
    /// Rewriting would exceed the 1,000-entry IFD0 bound or classic TIFF's 32-bit
    /// offset range.
    LimitExceeded,
    /// Fallible allocation failed while building the output buffer.
    AllocationFailed,
}

impl core::fmt::Display for ExifOrientationError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::InvalidTiff => "invalid or unsupported classic-TIFF EXIF blob",
            Self::UnsupportedLayout => "unsupported or ambiguous EXIF IFD0 orientation layout",
            Self::LimitExceeded => {
                "EXIF IFD0 entry count or TIFF offset exceeds classic-TIFF limits"
            }
            Self::AllocationFailed => "failed to allocate EXIF orientation output buffer",
        })
    }
}

impl core::error::Error for ExifOrientationError {}

impl crate::errors::CategorizedError for ExifOrientationError {
    fn category(&self) -> crate::ErrorCategory {
        match self {
            Self::InvalidTiff | Self::UnsupportedLayout | Self::LimitExceeded => {
                crate::ErrorCategory::Request(crate::errors::RequestError::Invalid(
                    crate::errors::InvalidKind::Parameters,
                ))
            }
            Self::AllocationFailed => {
                crate::ErrorCategory::Resource(crate::errors::ResourceError::OutOfMemory)
            }
        }
    }

    fn codec_name(&self) -> Option<&'static str> {
        None
    }
}

struct OrientSlot {
    value_offset: usize,
    width: usize,
    current_value: u32,
}

fn minimal_orientation_exif(orientation: Orientation) -> Result<Vec<u8>, At<ExifOrientationError>> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(26)
        .map_err(|_| at!(ExifOrientationError::AllocationFailed))?;
    buf.extend_from_slice(b"II"); // little-endian classic TIFF
    buf.extend_from_slice(&42u16.to_le_bytes()); // classic TIFF magic
    buf.extend_from_slice(&8u32.to_le_bytes()); // IFD0 offset
    buf.extend_from_slice(&1u16.to_le_bytes()); // 1 IFD0 entry
    buf.extend_from_slice(&TAG_ORIENTATION.to_le_bytes()); // Orientation tag
    buf.extend_from_slice(&TIFF_SHORT.to_le_bytes()); // SHORT
    buf.extend_from_slice(&1u32.to_le_bytes()); // count = 1
    buf.extend_from_slice(&u16::from(orientation.to_exif()).to_le_bytes()); // inline value
    buf.extend_from_slice(&0u16.to_le_bytes()); // inline pad
    buf.extend_from_slice(&0u32.to_le_bytes()); // next IFD offset = 0
    Ok(buf)
}

fn validate_target_ifd(
    tiff: &[u8],
    order: ByteOrder,
    offset: usize,
    ifd0_offset: usize,
) -> Result<(), At<ExifOrientationError>> {
    if offset < TIFF_HEADER_SIZE || offset == ifd0_offset {
        return Err(at!(ExifOrientationError::InvalidTiff)
            .at_str("IFD pointer targets TIFF header or cycles to IFD0"));
    }
    let count = order.read_u16(tiff, offset).ok_or_else(|| {
        at!(ExifOrientationError::InvalidTiff).at_str("IFD pointer targets past end of TIFF")
    })?;
    if count > MAX_IFD_ENTRIES {
        return Err(
            at!(ExifOrientationError::LimitExceeded).at_str("referenced IFD exceeds 1000 entries")
        );
    }
    let table_end = offset
        .checked_add(2)
        .and_then(|s| s.checked_add(usize::from(count).checked_mul(12)?))
        .and_then(|e| e.checked_add(4))
        .ok_or_else(|| {
            at!(ExifOrientationError::InvalidTiff).at_str("referenced IFD size overflow")
        })?;
    if table_end > tiff.len() {
        return Err(at!(ExifOrientationError::InvalidTiff)
            .at_str("referenced IFD extends past end of TIFF"));
    }
    Ok(())
}

fn validate_pre_append_ifd0(
    tiff: &ClassicTiff<'_>,
    entries_start: usize,
    count: u16,
    next_ifd_offset: u32,
) -> Result<(), At<ExifOrientationError>> {
    if next_ifd_offset != 0 {
        let next_off = usize::try_from(next_ifd_offset).map_err(|_| {
            at!(ExifOrientationError::InvalidTiff).at_str("next-IFD offset exceeds address space")
        })?;
        validate_target_ifd(tiff.tiff, tiff.order, next_off, tiff.ifd0_offset)?;
    }

    for i in 0..usize::from(count) {
        let e = entries_start + i * 12;
        let tag = tiff
            .order
            .read_u16(tiff.tiff, e)
            .ok_or_else(|| at!(ExifOrientationError::InvalidTiff))?;
        let kind = tiff
            .order
            .read_u16(tiff.tiff, e + 2)
            .ok_or_else(|| at!(ExifOrientationError::InvalidTiff))?;
        let elem_count = tiff
            .order
            .read_u32(tiff.tiff, e + 4)
            .ok_or_else(|| at!(ExifOrientationError::InvalidTiff))?;
        let elem_size = classic_type_size(kind).ok_or_else(|| {
            at!(ExifOrientationError::InvalidTiff).at_str("unknown or BigTIFF field type in IFD0")
        })?;
        let total = usize::try_from(elem_count)
            .ok()
            .and_then(|n| n.checked_mul(elem_size))
            .ok_or_else(|| {
                at!(ExifOrientationError::InvalidTiff).at_str("IFD0 entry byte size overflow")
            })?;
        let val_slice = if total <= 4 {
            &tiff.tiff[e + 8..e + 8 + total]
        } else {
            let val_off = usize::try_from(
                tiff.order
                    .read_u32(tiff.tiff, e + 8)
                    .ok_or_else(|| at!(ExifOrientationError::InvalidTiff))?,
            )
            .map_err(|_| at!(ExifOrientationError::InvalidTiff))?;
            if val_off < TIFF_HEADER_SIZE {
                return Err(at!(ExifOrientationError::InvalidTiff)
                    .at_str("IFD0 out-of-line value overlaps TIFF header"));
            }
            let val_end = val_off
                .checked_add(total)
                .ok_or_else(|| at!(ExifOrientationError::InvalidTiff))?;
            tiff.tiff.get(val_off..val_end).ok_or_else(|| {
                at!(ExifOrientationError::InvalidTiff)
                    .at_str("IFD0 out-of-line value extends past end of TIFF")
            })?
        };

        if matches!(tag, TAG_EXIF_IFD | TAG_GPS_IFD | TAG_INTEROP_IFD) {
            if elem_count != 1 || !matches!(kind, TIFF_LONG | TIFF_IFD) {
                return Err(at!(ExifOrientationError::InvalidTiff)
                    .at_str("sub-IFD pointer entry is not a single LONG/IFD offset"));
            }
            let sub_off = usize::try_from(
                tiff.order
                    .read_u32(val_slice, 0)
                    .ok_or_else(|| at!(ExifOrientationError::InvalidTiff))?,
            )
            .map_err(|_| at!(ExifOrientationError::InvalidTiff))?;
            validate_target_ifd(tiff.tiff, tiff.order, sub_off, tiff.ifd0_offset)?;
        } else if tag == TAG_SUB_IFDS {
            if elem_count == 0 || !matches!(kind, TIFF_LONG | TIFF_IFD) {
                return Err(at!(ExifOrientationError::InvalidTiff)
                    .at_str("SubIFDs pointer entry is not LONG/IFD offsets"));
            }
            if elem_count > u32::from(MAX_IFD_ENTRIES) {
                return Err(at!(ExifOrientationError::LimitExceeded)
                    .at_str("SubIFDs pointer count exceeds 1000"));
            }
            for k in 0..elem_count as usize {
                let sub_off = usize::try_from(
                    tiff.order
                        .read_u32(val_slice, k * 4)
                        .ok_or_else(|| at!(ExifOrientationError::InvalidTiff))?,
                )
                .map_err(|_| at!(ExifOrientationError::InvalidTiff))?;
                validate_target_ifd(tiff.tiff, tiff.order, sub_off, tiff.ifd0_offset)?;
            }
        }
    }

    Ok(())
}

/// Upsert the EXIF Orientation tag (`0x0112`) for an optional EXIF/TIFF blob.
pub(crate) fn upsert_orientation<'a>(
    data: Option<&'a [u8]>,
    orientation: Orientation,
) -> Result<Option<Cow<'a, [u8]>>, At<ExifOrientationError>> {
    let Some(bytes) = data else {
        return if orientation == Orientation::Identity {
            Ok(None)
        } else {
            Ok(Some(Cow::Owned(minimal_orientation_exif(orientation)?)))
        };
    };

    let tiff = ClassicTiff::parse(bytes).ok_or_else(|| {
        at!(ExifOrientationError::InvalidTiff).at_str("invalid or non-classic TIFF header")
    })?;
    let count = tiff
        .order
        .read_u16(tiff.tiff, tiff.ifd0_offset)
        .ok_or_else(|| {
            at!(ExifOrientationError::InvalidTiff).at_str("IFD0 entry count out of bounds")
        })?;
    if count > MAX_IFD_ENTRIES {
        return Err(
            at!(ExifOrientationError::LimitExceeded).at_str("IFD0 entry count exceeds 1000")
        );
    }
    let entries_start = tiff
        .ifd0_offset
        .checked_add(2)
        .ok_or_else(|| at!(ExifOrientationError::InvalidTiff))?;
    let entries_end =
        entries_start
            .checked_add(usize::from(count).checked_mul(12).ok_or_else(|| {
                at!(ExifOrientationError::InvalidTiff).at_str("IFD0 size overflow")
            })?)
            .ok_or_else(|| at!(ExifOrientationError::InvalidTiff))?;
    let next_ifd_end = entries_end
        .checked_add(4)
        .ok_or_else(|| at!(ExifOrientationError::InvalidTiff))?;
    let next_ifd_slice = tiff.tiff.get(entries_end..next_ifd_end).ok_or_else(|| {
        at!(ExifOrientationError::InvalidTiff).at_str("truncated IFD0 or missing next-IFD offset")
    })?;
    let next_ifd_offset = tiff
        .order
        .read_u32(next_ifd_slice, 0)
        .ok_or_else(|| at!(ExifOrientationError::InvalidTiff))?;

    // Scan all of IFD0 before taking any no-op, patch, or append path.
    let mut orient_slot: Option<OrientSlot> = None;
    let mut prev_tag: Option<u16> = None;
    let mut is_sorted = true;
    for i in 0..usize::from(count) {
        let e = entries_start + i * 12;
        let tag = tiff
            .order
            .read_u16(tiff.tiff, e)
            .ok_or_else(|| at!(ExifOrientationError::InvalidTiff))?;
        if let Some(prev) = prev_tag
            && tag < prev
        {
            is_sorted = false;
        }
        prev_tag = Some(tag);

        if tag == TAG_ORIENTATION {
            if orient_slot.is_some() {
                return Err(at!(ExifOrientationError::UnsupportedLayout)
                    .at_str("duplicate Orientation entry in IFD0"));
            }
            let kind = tiff
                .order
                .read_u16(tiff.tiff, e + 2)
                .ok_or_else(|| at!(ExifOrientationError::InvalidTiff))?;
            let elem_count = tiff
                .order
                .read_u32(tiff.tiff, e + 4)
                .ok_or_else(|| at!(ExifOrientationError::InvalidTiff))?;
            if elem_count != 1 {
                return Err(at!(ExifOrientationError::UnsupportedLayout)
                    .at_str("Orientation entry must have count 1"));
            }
            let (width, current_value) = match kind {
                TIFF_SHORT => (
                    2usize,
                    u32::from(
                        tiff.order
                            .read_u16(tiff.tiff, e + 8)
                            .ok_or_else(|| at!(ExifOrientationError::InvalidTiff))?,
                    ),
                ),
                TIFF_LONG => (
                    4usize,
                    tiff.order
                        .read_u32(tiff.tiff, e + 8)
                        .ok_or_else(|| at!(ExifOrientationError::InvalidTiff))?,
                ),
                _ => {
                    return Err(at!(ExifOrientationError::UnsupportedLayout)
                        .at_str("Orientation entry must have type SHORT or LONG"));
                }
            };
            orient_slot = Some(OrientSlot {
                value_offset: e + 8,
                width,
                current_value,
            });
        }
    }

    let want = u32::from(orientation.to_exif());

    if let Some(slot) = orient_slot {
        if slot.current_value == want {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        let off = tiff
            .prefix_len
            .checked_add(slot.value_offset)
            .ok_or_else(|| at!(ExifOrientationError::LimitExceeded))?;
        let end = off
            .checked_add(slot.width)
            .ok_or_else(|| at!(ExifOrientationError::LimitExceeded))?;
        let mut out = Vec::new();
        out.try_reserve_exact(bytes.len())
            .map_err(|_| at!(ExifOrientationError::AllocationFailed))?;
        out.extend_from_slice(bytes);
        let dst = out
            .get_mut(off..end)
            .ok_or_else(|| at!(ExifOrientationError::InvalidTiff))?;
        match slot.width {
            2 => tiff.order.write_u16(dst, want as u16),
            4 => tiff.order.write_u32(dst, want),
            _ => unreachable!("Orientation slot width is always 2 or 4"),
        }
        return Ok(Some(Cow::Owned(out)));
    }

    if orientation == Orientation::Identity {
        return Ok(Some(Cow::Borrowed(bytes)));
    }

    // Append a word-aligned replacement IFD0 containing the new Orientation tag.
    if !is_sorted {
        return Err(at!(ExifOrientationError::UnsupportedLayout)
            .at_str("IFD0 entries must be sorted by tag to append Orientation"));
    }
    let new_count = count
        .checked_add(1)
        .filter(|&n| n <= MAX_IFD_ENTRIES)
        .ok_or_else(|| {
            at!(ExifOrientationError::LimitExceeded)
                .at_str("inserting Orientation would exceed 1000 IFD0 entries")
        })?;

    validate_pre_append_ifd0(&tiff, entries_start, count, next_ifd_offset)?;

    let pad = usize::from(!tiff.tiff.len().is_multiple_of(2));
    let new_ifd0_off_usize =
        tiff.tiff.len().checked_add(pad).ok_or_else(|| {
            at!(ExifOrientationError::LimitExceeded).at_str("TIFF offset overflow")
        })?;
    let new_ifd0_off = u32::try_from(new_ifd0_off_usize).map_err(|_| {
        at!(ExifOrientationError::LimitExceeded)
            .at_str("appended IFD0 offset exceeds classic-TIFF u32 limit")
    })?;
    let new_ifd_bytes = 2usize + usize::from(new_count) * 12 + 4;
    let new_tiff_len = new_ifd0_off_usize
        .checked_add(new_ifd_bytes)
        .ok_or_else(|| at!(ExifOrientationError::LimitExceeded))?;
    if u32::try_from(new_tiff_len).is_err() {
        return Err(at!(ExifOrientationError::LimitExceeded)
            .at_str("appended TIFF length exceeds classic-TIFF u32 limit"));
    }
    let out_len = tiff
        .prefix_len
        .checked_add(new_tiff_len)
        .ok_or_else(|| at!(ExifOrientationError::LimitExceeded))?;

    let mut orient_entry = [0u8; 12];
    tiff.order
        .write_u16(&mut orient_entry[0..2], TAG_ORIENTATION);
    tiff.order.write_u16(&mut orient_entry[2..4], TIFF_SHORT);
    tiff.order.write_u32(&mut orient_entry[4..8], 1);
    tiff.order.write_u16(&mut orient_entry[8..10], want as u16);

    let mut out = Vec::new();
    out.try_reserve_exact(out_len)
        .map_err(|_| at!(ExifOrientationError::AllocationFailed))?;
    out.extend_from_slice(bytes);
    if pad == 1 {
        out.push(0);
    }
    tiff.order.write_u32(
        &mut out[tiff.prefix_len + 4..tiff.prefix_len + 8],
        new_ifd0_off,
    );

    let mut count_bytes = [0u8; 2];
    tiff.order.write_u16(&mut count_bytes, new_count);
    out.extend_from_slice(&count_bytes);

    let mut inserted = false;
    for i in 0..usize::from(count) {
        let e = entries_start + i * 12;
        let tag = tiff
            .order
            .read_u16(tiff.tiff, e)
            .ok_or_else(|| at!(ExifOrientationError::InvalidTiff))?;
        if !inserted && tag > TAG_ORIENTATION {
            out.extend_from_slice(&orient_entry);
            inserted = true;
        }
        out.extend_from_slice(&tiff.tiff[e..e + 12]);
    }
    if !inserted {
        out.extend_from_slice(&orient_entry);
    }
    out.extend_from_slice(next_ifd_slice);
    debug_assert_eq!(out.len(), out_len);
    Ok(Some(Cow::Owned(out)))
}

/// Keep-or-discard for a single metadata field. Explicit (no `bool`-direction
/// ambiguity).
///
/// `#[non_exhaustive]`: a future disposition (e.g. anonymize-in-place) can be
/// added without a breaking change. Query via [`keeps`](Self::keeps) /
/// [`discards`](Self::discards) rather than matching the variant, so callers
/// stay correct as variants are added.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Retention {
    /// Keep the field.
    Keep,
    /// Discard the field.
    Discard,
}

impl Retention {
    /// `true` if the field is kept.
    #[inline]
    #[must_use]
    pub const fn keeps(self) -> bool {
        matches!(self, Retention::Keep)
    }

    /// `true` if the field is dropped.
    #[inline]
    #[must_use]
    pub const fn discards(self) -> bool {
        matches!(self, Retention::Discard)
    }
}

/// Per-category EXIF retention. Categories not matched by a specific field
/// fall under [`other`](Self::other).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExifPolicy {
    /// Orientation tag (0x0112).
    pub orientation: Retention,
    /// Intentional attribution: Copyright, Artist, Photographer, ImageEditor.
    /// May contain names/contact details. CameraOwnerName is separate.
    pub rights: Retention,
    /// Embedded thumbnail (IFD1 + its image data).
    pub thumbnail: Retention,
    /// GPS sub-IFD (location).
    pub gps: Retention,
    /// Capture timestamps (DateTime / Original / Digitized + sub-second).
    pub datetimes: Retention,
    /// UTC offsets (`OffsetTime*`). Opt in explicitly: keeping timestamps does
    /// not enable these; discarding timestamps also discards their offsets.
    pub time_offsets: Retention,
    /// Descriptive camera/software information (Make/Model/lens/firmware).
    /// Keeping this does not enable identifiers or the owner's name. MakerNote
    /// is dropped on every rewrite because its opaque contents cannot be pruned.
    pub camera: Retention,
    /// Device identifiers: body/lens/DNG/Photoshop RAW serials, HostComputer, CameraLabel.
    /// Opt in with [`with_device_ids`](Self::with_device_ids).
    pub device_ids: Retention,
    /// CameraOwnerName and its Photoshop RAW alias, separate from attribution.
    /// Discarded by publishing presets, even when `rights` or `camera` is kept.
    pub camera_owner: Retention,
    /// ImageUniqueID: image identity, not device identity. Discarded by the
    /// publishing presets because it can correlate copies/derivatives.
    pub image_unique_id: Retention,
    /// Colour signalling: ColorSpace (0xA001), Gamma (0xA500) and the
    /// validated InteropIndex/Version (`R98` = sRGB / `R03` = Adobe RGB).
    /// For a JPEG without an ICC profile this is the only colour declaration,
    /// so every preset except [`DISCARD_ALL`](Self::DISCARD_ALL) keeps it.
    pub color: Retention,
    /// Everything else, including unknown/private tags, comments and embedded
    /// XMP/IPTC. Keeping this is NOT a privacy filter. Prefer a publishing preset.
    pub other: Retention,
}

impl ExifPolicy {
    /// Keep every category.
    pub const KEEP_ALL: Self = Self {
        orientation: Retention::Keep,
        rights: Retention::Keep,
        thumbnail: Retention::Keep,
        gps: Retention::Keep,
        datetimes: Retention::Keep,
        time_offsets: Retention::Keep,
        camera: Retention::Keep,
        device_ids: Retention::Keep,
        camera_owner: Retention::Keep,
        image_unique_id: Retention::Keep,
        color: Retention::Keep,
        other: Retention::Keep,
    };
    /// Discard every category (drops EXIF entirely).
    pub const DISCARD_ALL: Self = Self {
        orientation: Retention::Discard,
        rights: Retention::Discard,
        thumbnail: Retention::Discard,
        gps: Retention::Discard,
        datetimes: Retention::Discard,
        time_offsets: Retention::Discard,
        camera: Retention::Discard,
        device_ids: Retention::Discard,
        camera_owner: Retention::Discard,
        image_unique_id: Retention::Discard,
        color: Retention::Discard,
        other: Retention::Discard,
    };
    /// Keep orientation + rights + colour signalling (the web default).
    pub const ATTRIBUTED_ORIENTATION: Self = Self {
        orientation: Retention::Keep,
        rights: Retention::Keep,
        color: Retention::Keep,
        ..Self::DISCARD_ALL
    };
    /// Keep only what places pixels on screen: orientation + colour signalling.
    pub const ORIENTATION_ONLY: Self = Self {
        orientation: Retention::Keep,
        color: Retention::Keep,
        ..Self::DISCARD_ALL
    };

    /// Set the orientation category.
    #[must_use]
    pub const fn with_orientation(mut self, r: Retention) -> Self {
        self.orientation = r;
        self
    }
    /// Set the rights (copyright/artist) category.
    #[must_use]
    pub const fn with_rights(mut self, r: Retention) -> Self {
        self.rights = r;
        self
    }
    /// Set the thumbnail category.
    #[must_use]
    pub const fn with_thumbnail(mut self, r: Retention) -> Self {
        self.thumbnail = r;
        self
    }
    /// Set the GPS category.
    #[must_use]
    pub const fn with_gps(mut self, r: Retention) -> Self {
        self.gps = r;
        self
    }
    /// Keep timestamps without implicitly enabling UTC offsets. Discarding
    /// timestamps also discards offsets.
    #[must_use]
    pub const fn with_datetimes(mut self, r: Retention) -> Self {
        self.datetimes = r;
        if r.discards() {
            self.time_offsets = Retention::Discard;
        }
        self
    }
    /// Set only the timestamp UTC-offset category (`OffsetTime*`).
    #[must_use]
    pub const fn with_time_offsets(mut self, r: Retention) -> Self {
        self.time_offsets = r;
        self
    }
    /// Keep descriptive camera tags without implicitly enabling identifiers or
    /// ownership. Discarding camera information also discards device IDs, owner
    /// name and ImageUniqueID.
    #[must_use]
    pub const fn with_camera(mut self, r: Retention) -> Self {
        self.camera = r;
        if r.discards() {
            self.device_ids = Retention::Discard;
            self.camera_owner = Retention::Discard;
            self.image_unique_id = Retention::Discard;
        }
        self
    }
    /// Set only device identifiers (not ownership or image identity).
    #[must_use]
    pub const fn with_device_ids(mut self, r: Retention) -> Self {
        self.device_ids = r;
        self
    }
    /// Set only the camera owner's name.
    #[must_use]
    pub const fn with_camera_owner(mut self, r: Retention) -> Self {
        self.camera_owner = r;
        self
    }
    /// Set only ImageUniqueID (can correlate published copies/derivatives).
    #[must_use]
    pub const fn with_image_unique_id(mut self, r: Retention) -> Self {
        self.image_unique_id = r;
        self
    }
    /// Set the colour-signalling category (ColorSpace / Gamma / Interop IFD).
    #[must_use]
    pub const fn with_color(mut self, r: Retention) -> Self {
        self.color = r;
        self
    }
    /// Set the "everything else" category.
    #[must_use]
    pub const fn with_other(mut self, r: Retention) -> Self {
        self.other = r;
        self
    }

    /// Whether every category is kept (→ source passes through unchanged).
    pub fn keeps_everything(&self) -> bool {
        self.orientation.keeps()
            && self.rights.keeps()
            && self.thumbnail.keeps()
            && self.gps.keeps()
            && self.datetimes.keeps()
            && self.time_offsets.keeps()
            && self.camera.keeps()
            && self.device_ids.keeps()
            && self.camera_owner.keeps()
            && self.image_unique_id.keeps()
            && self.color.keeps()
            && self.other.keeps()
    }

    /// Whether every category is discarded (→ EXIF dropped entirely).
    pub fn discards_everything(&self) -> bool {
        *self == Self::DISCARD_ALL
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classic_type_size_accepts_exif3_utf8_and_rejects_bigtiff() {
        assert_eq!(classic_type_size(129), Some(1));
        assert_eq!(classic_type_size(16), None);
        assert_eq!(classic_type_size(17), None);
        assert_eq!(classic_type_size(18), None);
    }

    #[test]
    fn rejects_bigtiff_magic_and_out_of_bounds_ifd() {
        assert!(
            ClassicTiff::parse(b"II\x2b\x00\x08\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00")
                .is_none()
        );
        assert!(ClassicTiff::parse(b"II\x2a\x00\x04\x00\x00\x00").is_none());
        assert!(ClassicTiff::parse(b"II\x2a\x00\xff\x00\x00\x00").is_none());
    }
}
