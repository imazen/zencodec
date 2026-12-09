//! Sinks shared by drivers and tests.

use alloc::format;
use alloc::vec::Vec;

use zencodec::decode::{
    BatchMeta, DecodeRowSink, DeferredColorDelivery, RowMetadata, RowStrip, SinkError,
    StripDimensions,
};
use zenpixels::{
    ByteStorageMut, ColorSpace, PixelBuf, PixelBufParts, PixelFormat, PixelStorage, PixelView,
    PixelViewMut, Primaries, SignalRange, Transfer,
};

#[derive(Default)]
enum StripMetaState {
    #[default]
    None,
    Default,
    Custom(RowMetadata),
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum DeferredColorState {
    #[default]
    Inactive,
    Pending,
    Finished,
    Failed,
}

/// A sink that collects every final row into one tightly packed image.
///
/// `begin` sizes the buffer; `provide_next_buffer` hands out the rows in
/// place, so the decoder writes straight into the final image. Final-row
/// coverage is tracked separately: repeated or overlapping strips cannot hide
/// missing rows at finish. Sequential top-to-bottom delivery tracks coverage in
/// O(1) without allocating a bitmap; out-of-order or overlapping strips lazily
/// allocate an 8-byte-per-64-row coverage bitmap. Supplying a buffer does not
/// prove that the codec actually wrote every byte; native correctness remains
/// required.
///
/// Callers decoding many images on a worker thread can reuse a backing
/// [`PixelStorage`] across decodes via [`with_reusable_storage`](Self::with_reusable_storage),
/// [`reset_reusing_storage`](Self::reset_reusing_storage), and
/// [`into_reusable_storage`](Self::into_reusable_storage), eliminating per-image
/// allocation, zero-fill, and `munmap` overhead.
#[derive(Default)]
pub struct CollectSink {
    data: Option<PixelBufParts>,
    reusable: Option<PixelStorage>,
    width: u32,
    height: u32,
    used_bytes: usize,
    rows_written: u64,
    contiguous_rows: u32,
    covered_rows: Vec<u64>,
    unique_rows: u32,
    finished: bool,
    metadata: StripMetaState,
    deferred_color_allowed: bool,
    deferred_color: DeferredColorState,
}

impl CollectSink {
    /// An empty sink.
    pub fn new() -> Self {
        Self::default()
    }

    /// Opt in to retaining packed samples with unresolved color meaning.
    ///
    /// Allowed only before any begin. Typed access is hidden while pending
    /// and after failure; raw bytes remain incomplete/uninterpreted storage.
    /// Finalization changes the descriptor/provenance without copying pixels.
    /// Packed RGB, Gray and CMYK storage is supported; native planar delivery
    /// is declined. Ordinary begin is unchanged.
    /// Reset clears the lifecycle but retains this explicit opt-in.
    pub fn with_deferred_color(mut self) -> Result<Self, SinkError> {
        if self.data.is_some() || self.deferred_color != DeferredColorState::Inactive {
            return Err("CollectSink: deferred color must be enabled before begin".into());
        }
        self.deferred_color_allowed = true;
        Ok(self)
    }

    /// A sink pre-loaded with a reusable [`PixelStorage`] backing.
    ///
    /// When [`DecodeRowSink::begin`] is called, the backing is reused in place
    /// with zero allocation or zero-fill whenever it is mutable in place, large
    /// enough for the requested image, and satisfies the format's alignment
    /// requirement (matching native element alignment, 64-byte aligned storage,
    /// or pointer-aligned external mutable storage). Otherwise a fresh
    /// [`PixelBuf`] is allocated.
    pub fn with_reusable_storage(storage: PixelStorage) -> Self {
        Self {
            reusable: Some(storage),
            ..Self::default()
        }
    }

    /// Reset the sink for another decode while retaining its backing
    /// [`PixelStorage`] for reuse in the next [`DecodeRowSink::begin`].
    pub fn reset_reusing_storage(&mut self) {
        if let Some(parts) = self.data.take() {
            self.reusable = Some(parts.storage);
        }
        self.width = 0;
        self.height = 0;
        self.used_bytes = 0;
        self.rows_written = 0;
        self.contiguous_rows = 0;
        self.covered_rows.clear();
        self.unique_rows = 0;
        self.finished = false;
        self.metadata = StripMetaState::None;
        self.deferred_color = DeferredColorState::Inactive;
    }

    /// Reclaim the underlying [`PixelStorage`], whether from an active/finished
    /// decode or an unused reusable slot.
    pub fn into_reusable_storage(self) -> Option<PixelStorage> {
        self.data.map(|parts| parts.storage).or(self.reusable)
    }

    /// Output width, once `begin` has been called.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Output height, once `begin` has been called.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Output pixel format (hidden while deferred color is pending or failed), once `begin` has been called.
    pub fn pixel_format(&self) -> Option<PixelFormat> {
        self.typed_access_allowed()
            .then(|| self.data.as_ref().map(|parts| parts.format.clone()))
            .flatten()
    }

    /// Rows written so far (a row written twice counts twice).
    pub fn rows_written(&self) -> u64 {
        self.rows_written
    }

    /// Whether `finish` has been called.
    pub fn finished(&self) -> bool {
        self.finished
    }

    /// Raw collected storage, tightly packed.
    ///
    /// While deferred color is pending or failed these bytes are incomplete,
    /// uninterpreted storage, not an authoritative typed image.
    pub fn bytes(&self) -> &[u8] {
        self.data.as_ref().map_or(&[], |buffer| {
            &buffer.storage.as_bytes()[buffer.byte_offset..buffer.byte_offset + self.used_bytes]
        })
    }

    /// A zero-copy view of the collected image.
    pub fn as_pixel_view(&self) -> Option<PixelView<'_>> {
        if !self.typed_access_allowed() {
            return None;
        }
        let parts = self.data.as_ref()?;
        let view = PixelView::new(
            &parts.storage.as_bytes()[parts.byte_offset..parts.byte_offset + self.used_bytes],
            parts.width,
            parts.height,
            parts.stride_bytes,
            &parts.format,
        )
        .ok()?;
        Some(match (&self.metadata, self.finished) {
            (StripMetaState::Custom(metadata), true) => metadata.attach(view),
            _ => view,
        })
    }

    /// Take the finished image without copying its pixels or allocating.
    ///
    /// Returns `None` before [`DecodeRowSink::finish`] succeeds. Call this only
    /// after the driver returns success: a sink's finish is not proof that the
    /// decoder's later validation succeeded. Pixel evidence and provenance are
    /// retained. Container metadata remains in the decoder's completion details.
    pub fn into_buffer(self) -> Option<PixelBuf> {
        if !self.typed_access_allowed() {
            return None;
        }
        let parts = self.finished.then_some(self.data).flatten()?;
        let buffer = PixelBuf::from_parts(parts).ok()?;
        Some(match self.metadata {
            StripMetaState::Custom(metadata) => metadata.attach_owned(buffer),
            StripMetaState::None | StripMetaState::Default => buffer,
        })
    }

    /// Copy the collected image into an owned [`PixelBuf`].
    pub fn to_buffer(&self) -> Option<PixelBuf> {
        self.as_pixel_view()?.to_tight_buf().ok()
    }

    fn begin_storage(
        &mut self,
        width: u32,
        height: u32,
        descriptor: PixelFormat,
    ) -> Result<(), SinkError> {
        if self.data.is_some() {
            return Err("CollectSink: begin called twice".into());
        }
        // Leaves state unchanged on failure.
        descriptor.validate()?;
        let layout = descriptor.layout();
        let tight_dims = usize::try_from(width)
            .ok()
            .and_then(|w| w.checked_mul(layout.bytes_per_pixel()))
            .and_then(|stride| {
                usize::try_from(height)
                    .ok()
                    .and_then(|h| stride.checked_mul(h))
                    .map(|needed| (stride, needed))
            });

        if let (Some((stride_bytes, needed)), Some(storage)) = (tight_dims, self.reusable.as_ref())
        {
            let min_align = layout.min_alignment();
            let align_ok = storage.is_external() || storage.allocation_alignment() >= min_align;
            let ptr_aligned = (storage.as_bytes().as_ptr() as usize).is_multiple_of(min_align);
            if width != 0
                && height != 0
                && storage.is_mutable_in_place()
                && align_ok
                && ptr_aligned
                && stride_bytes.is_multiple_of(min_align)
                && storage.byte_len() >= needed
            {
                let storage = self.reusable.take().expect("checked above");
                let buffer = PixelBuf::from_storage_parts(
                    storage,
                    0,
                    width,
                    height,
                    stride_bytes,
                    descriptor,
                )?;
                self.covered_rows.clear();
                self.contiguous_rows = 0;
                self.unique_rows = 0;
                self.rows_written = 0;
                self.finished = false;
                self.metadata = StripMetaState::None;
                self.used_bytes = needed;
                self.data = Some(buffer.into_parts());
                self.width = width;
                self.height = height;
                return Ok(());
            }
        }

        // Allocates the format's own sample type, so the rows are aligned
        // whatever the allocator returns for bytes, and the decoded buffer can
        // move to a typed owner without a copy.
        let buffer = PixelBuf::new(width, height, descriptor)?;
        let parts = buffer.into_parts();
        let used_bytes = parts.stride_bytes * (height as usize);
        self.reusable = None;
        self.covered_rows.clear();
        self.contiguous_rows = 0;
        self.unique_rows = 0;
        self.rows_written = 0;
        self.finished = false;
        self.metadata = StripMetaState::None;
        self.used_bytes = used_bytes;
        self.data = Some(parts);
        self.width = width;
        self.height = height;
        Ok(())
    }

    fn validate_deferred_completion(
        &self,
        output: &zencodec::decode::OutputInfo,
    ) -> Result<(), SinkError> {
        if self.deferred_color != DeferredColorState::Pending || self.finished {
            return Err("CollectSink: no pending deferred color completion".into());
        }
        let parts = self
            .data
            .as_ref()
            .ok_or("CollectSink: finish before begin")?;
        if self.unique_rows != self.height {
            return Err("CollectSink: finish before every row was supplied".into());
        }
        output.native_format.validate()?;
        let before = parts.format.color();
        let after = output.native_format.color();
        // ICC profiles have an implicit full signal range. Source interpretation
        // can change, but the already-written codes and alpha semantics cannot.
        if output.width != self.width
            || output.height != self.height
            || output.native_format.layout() != parts.format.layout()
            || before.alpha() != after.alpha()
            || before.range().unwrap_or(SignalRange::Full)
                != after.range().unwrap_or(SignalRange::Full)
            || output.has_alpha != output.native_format.layout().order().has_alpha_slot()
        {
            return Err("CollectSink: deferred completion changed physical sample facts".into());
        }
        Ok(())
    }

    fn typed_access_allowed(&self) -> bool {
        matches!(
            self.deferred_color,
            DeferredColorState::Inactive | DeferredColorState::Finished
        )
    }

    fn fail_deferred_color(&mut self) {
        if self.deferred_color != DeferredColorState::Inactive {
            self.deferred_color = DeferredColorState::Failed;
            self.finished = false;
        }
    }

    #[cold]
    fn ensure_coverage_bitmap(&mut self) -> Result<(), SinkError> {
        if !self.covered_rows.is_empty() {
            return Ok(());
        }
        let words = usize::try_from(u64::from(self.height).div_ceil(64))
            .map_err(|_| SinkError::from("CollectSink: coverage too large"))?;
        self.covered_rows.try_reserve_exact(words)?;
        self.covered_rows.resize(words, 0);
        let full_words = (self.contiguous_rows / 64) as usize;
        for word in &mut self.covered_rows[..full_words] {
            *word = !0u64;
        }
        let rem = self.contiguous_rows % 64;
        if rem != 0 {
            self.covered_rows[full_words] = (1u64 << rem) - 1;
        }
        Ok(())
    }

    #[cold]
    fn mark_bitmap_rows(&mut self, y: u32, height: u32) {
        for row in y..y + height {
            let word = &mut self.covered_rows[(row / 64) as usize];
            let bit = 1u64 << (row % 64);
            if *word & bit == 0 {
                self.unique_rows += 1;
                *word |= bit;
            }
        }
    }

    #[inline]
    fn provide_buffer_inner(
        &mut self,
        meta: BatchMeta,
        size: StripDimensions,
        descriptor: &PixelFormat,
        metadata: Option<&RowMetadata>,
    ) -> Result<PixelViewMut<'_>, SinkError> {
        if let Err(error) = self.admit_buffer(meta, size, descriptor, metadata) {
            self.fail_deferred_color();
            return Err(error);
        }
        let StripDimensions { width, height } = size;
        let y = meta.y;
        let parts = self.data.as_mut().expect("admitted above");
        let start = parts.byte_offset + y as usize * parts.stride_bytes;
        let limit = parts.byte_offset + self.used_bytes;
        let rows = match PixelViewMut::new(
            &mut parts.storage.as_bytes_mut()[start..limit],
            width,
            height,
            parts.stride_bytes,
            &parts.format,
        ) {
            Ok(rows) => rows,
            Err(error) => {
                // The loan borrows data, so poison the disjoint lifecycle
                // fields here rather than borrowing the whole sink again.
                if self.deferred_color != DeferredColorState::Inactive {
                    self.deferred_color = DeferredColorState::Failed;
                    self.finished = false;
                }
                return Err(error.into());
            }
        };
        Ok(match metadata {
            Some(m) => rows.with_hdr(m.hdr.clone()),
            None => rows,
        })
    }

    fn admit_buffer(
        &mut self,
        meta: BatchMeta,
        size: StripDimensions,
        descriptor: &PixelFormat,
        metadata: Option<&RowMetadata>,
    ) -> Result<(), SinkError> {
        let StripDimensions { width, height } = size;
        if self.deferred_color == DeferredColorState::Failed {
            return Err("CollectSink: deferred color operation failed".into());
        }
        if self.deferred_color == DeferredColorState::Pending && height == 0 {
            return Err("CollectSink: zero-height deferred loan".into());
        }
        if self.deferred_color == DeferredColorState::Pending
            && metadata.is_some_and(|m| m.origin.is_some())
        {
            return Err(
                "CollectSink: source provenance is unresolved until deferred completion".into(),
            );
        }
        if !meta.is_final {
            return Err("CollectSink: provisional rows are not admitted".into());
        }
        let y = meta.y;
        if self.finished {
            return Err("CollectSink: rows after finish".into());
        }
        let Some(parts) = self.data.as_ref() else {
            return Err("CollectSink: rows before begin".into());
        };
        if width != self.width || descriptor != &parts.format {
            return Err(format!(
                "CollectSink: strip {width}x{height} {:?} does not match image {}x{} {:?}",
                descriptor.layout(),
                self.width,
                self.height,
                parts.format.layout()
            )
            .into());
        }
        let end = y
            .checked_add(height)
            .filter(|end| *end <= self.height)
            .ok_or_else(|| {
                SinkError::from(format!(
                    "CollectSink: rows {y}..{} exceed height {}",
                    y as u64 + height as u64,
                    self.height
                ))
            })?;

        let sequential = height == 0 || (self.covered_rows.is_empty() && y == self.contiguous_rows);
        if !sequential {
            self.ensure_coverage_bitmap()?;
        }

        if height != 0 {
            match (&mut self.metadata, metadata) {
                (StripMetaState::None, None) => {
                    self.metadata = StripMetaState::Default;
                }
                (StripMetaState::Default, None) => {}
                (StripMetaState::Custom(prior), None) => {
                    prior.merge(&RowMetadata::default())?;
                }
                (StripMetaState::None, Some(m)) => {
                    self.metadata = StripMetaState::Custom(m.clone());
                }
                (StripMetaState::Default, Some(m)) => {
                    let mut prior = RowMetadata::default();
                    prior.merge(m)?;
                    self.metadata = StripMetaState::Custom(prior);
                }
                (StripMetaState::Custom(prior), Some(m)) => {
                    prior.merge(m)?;
                }
            }

            if sequential {
                self.contiguous_rows = end;
                self.unique_rows = end;
            } else {
                self.mark_bitmap_rows(y, height);
            }
            self.rows_written += height as u64;
        }

        Ok(())
    }
}

impl core::fmt::Debug for CollectSink {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("CollectSink")
            .field("width", &self.width)
            .field("height", &self.height)
            .field(
                "layout",
                &self.data.as_ref().map(|parts| parts.format.layout()),
            )
            .field("rows_written", &self.rows_written)
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

impl DecodeRowSink for CollectSink {
    fn prefers_direct_write(&self) -> bool {
        true
    }
    fn begin(&mut self, width: u32, height: u32, descriptor: PixelFormat) -> Result<(), SinkError> {
        if self.deferred_color != DeferredColorState::Inactive {
            self.fail_deferred_color();
            return Err("CollectSink: ordinary begin during a deferred color lifecycle".into());
        }
        self.begin_storage(width, height, descriptor)
    }

    fn begin_deferred_color(
        &mut self,
        width: u32,
        height: u32,
        delivery: DeferredColorDelivery,
        provisional_format: PixelFormat,
        _header_info: &zencodec::ImageInfo,
    ) -> Result<bool, SinkError> {
        if self.data.is_some() || self.deferred_color != DeferredColorState::Inactive {
            self.fail_deferred_color();
            return Err("CollectSink: deferred color begin called after begin".into());
        }
        if !self.deferred_color_allowed || delivery != DeferredColorDelivery::Packed {
            return Ok(false);
        }
        // Admission may not assert source color that could still change.
        if !matches!(
            provisional_format.color(),
            ColorSpace::Rgb {
                primaries: Primaries::Unknown,
                transfer: Transfer::Unknown,
                ..
            } | ColorSpace::Gray {
                transfer: Transfer::Unknown,
                ..
            } | ColorSpace::Cmyk { icc: None, .. }
        ) {
            self.deferred_color = DeferredColorState::Failed;
            return Err("CollectSink: deferred format must leave source color unresolved".into());
        }
        if let Err(error) = self.begin_storage(width, height, provisional_format) {
            self.deferred_color = DeferredColorState::Failed;
            return Err(error);
        }
        self.deferred_color = DeferredColorState::Pending;
        Ok(true)
    }

    fn finish_deferred_color(
        &mut self,
        output: &zencodec::decode::OutputInfo,
        info: &zencodec::ImageInfo,
    ) -> Result<(), SinkError> {
        if let Err(error) = self.validate_deferred_completion(output) {
            self.fail_deferred_color();
            return Err(error);
        }
        // All validation precedes this descriptor/provenance assignment.
        let mut metadata = match &self.metadata {
            StripMetaState::Custom(m) => m.clone(),
            StripMetaState::None | StripMetaState::Default => RowMetadata::default(),
        };
        metadata.origin = Some(info.source_color.color_origin());
        self.data.as_mut().expect("validated above").format = output.native_format.clone();
        self.metadata = StripMetaState::Custom(metadata);
        self.deferred_color = DeferredColorState::Finished;
        self.finished = true;
        Ok(())
    }

    fn provide_next_buffer(
        &mut self,
        strip: RowStrip,
        descriptor: &PixelFormat,
    ) -> Result<PixelViewMut<'_>, SinkError> {
        self.provide_buffer_inner(
            BatchMeta::final_rows(strip.y),
            StripDimensions::new(strip.width, strip.height),
            descriptor,
            None,
        )
    }

    fn provide_buffer_with_metadata(
        &mut self,
        meta: BatchMeta,
        size: StripDimensions,
        descriptor: &PixelFormat,
        metadata: &RowMetadata,
    ) -> Result<PixelViewMut<'_>, SinkError> {
        self.provide_buffer_inner(meta, size, descriptor, Some(metadata))
    }

    fn push_rows(&mut self, meta: BatchMeta, rows: PixelView<'_>) -> Result<(), SinkError> {
        // Capture helper preflight errors too: overflow can refuse before
        // any of the sink's buffer callbacks are reached.
        let result = zencodec::helpers::copy_rows_to_sink(self, meta, &rows);
        if result.is_err() {
            self.fail_deferred_color();
        }
        result
    }

    fn push_strip(
        &mut self,
        meta: BatchMeta,
        strip: zenpixels::Strip<'_>,
    ) -> Result<(), SinkError> {
        match strip.into_pixel_view() {
            Some(rows) => self.push_rows(meta, rows),
            None => {
                self.fail_deferred_color();
                Err(alloc::boxed::Box::new(
                    zencodec::UnsupportedOperation::PixelFormat,
                ))
            }
        }
    }

    fn provide_pass_buffer(
        &mut self,
        _meta: BatchMeta,
        _size: StripDimensions,
        _format: &PixelFormat,
    ) -> Result<PixelViewMut<'_>, SinkError> {
        self.fail_deferred_color();
        Err("this sink does not accept provisional rows".into())
    }

    fn finish(&mut self) -> Result<(), SinkError> {
        if self.deferred_color != DeferredColorState::Inactive {
            self.fail_deferred_color();
            return Err("CollectSink: deferred color requires authoritative completion".into());
        }
        if self.finished {
            return Err("CollectSink: finish called twice".into());
        }
        if self.data.is_none() {
            return Err("CollectSink: finish before begin".into());
        }
        if self.unique_rows != self.height {
            return Err("CollectSink: finish before every row was supplied".into());
        }
        self.finished = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finish_without_begin_is_not_completion() {
        let mut sink = CollectSink::new();
        assert!(sink.finish().is_err());
        assert!(!sink.finished());
        assert!(sink.into_buffer().is_none());
    }

    #[test]
    fn completed_pixels_cannot_be_reopened_for_writing() {
        let mut sink = CollectSink::new();
        sink.begin(1, 1, PixelFormat::GRAY8_SRGB).unwrap();
        sink.provide_next_buffer(RowStrip::new(0, 1, 1), &PixelFormat::GRAY8_SRGB)
            .unwrap();
        sink.finish().unwrap();
        assert!(
            sink.provide_next_buffer(RowStrip::new(0, 1, 1), &PixelFormat::GRAY8_SRGB)
                .is_err()
        );
    }

    #[test]
    fn completion_requires_unique_coverage_and_closes_writes() {
        let mut sink = CollectSink::new();
        sink.begin(1, 65, PixelFormat::GRAY8_SRGB).unwrap();
        for _ in 0..65 {
            sink.provide_next_buffer(RowStrip::new(0, 1, 1), &PixelFormat::GRAY8_SRGB)
                .unwrap();
        }
        assert_eq!(sink.rows_written(), 65);
        assert!(sink.finish().is_err());
        assert!(!sink.finished());
        // Out-of-order and overlapping delivery remain valid.
        sink.provide_next_buffer(RowStrip::new(32, 1, 33), &PixelFormat::GRAY8_SRGB)
            .unwrap();
        sink.provide_next_buffer(RowStrip::new(1, 1, 32), &PixelFormat::GRAY8_SRGB)
            .unwrap();
        sink.finish().unwrap();
        assert!(
            sink.provide_next_buffer(RowStrip::new(0, 1, 1), &PixelFormat::GRAY8_SRGB)
                .is_err()
        );
        assert!(sink.into_buffer().is_some());
    }

    #[test]
    fn finished_storage_moves_without_copy_for_integer_and_float_rows() {
        for descriptor in [
            PixelFormat::RGB8_SRGB,
            PixelFormat::RGB16_SRGB,
            PixelFormat::RGBAF32_LINEAR,
        ] {
            let mut sink = CollectSink::new();
            sink.begin(3, 2, descriptor.clone()).unwrap();
            let original = sink.bytes().as_ptr();
            for y in 0..2 {
                let mut rows = sink
                    .provide_next_buffer(RowStrip::new(y, 3, 1), &descriptor)
                    .unwrap();
                rows.row_mut(0).fill(37 + y as u8);
            }
            sink.finish().unwrap();
            let buffer = sink.into_buffer().unwrap();
            assert_eq!(buffer.as_view().as_strided().unwrap().0.as_ptr(), original);
            assert_eq!(buffer.format().clone(), descriptor);
            for y in 0..2 {
                assert!(buffer.as_view().row(y).iter().all(|b| *b == 37 + y as u8));
            }
        }
    }

    #[test]
    fn unfinished_collectors_do_not_yield_owned_completion() {
        assert!(CollectSink::new().into_buffer().is_none());
        let mut sink = CollectSink::new();
        sink.begin(2, 1, PixelFormat::GRAY8_SRGB).unwrap();
        sink.provide_next_buffer(RowStrip::new(0, 2, 1), &PixelFormat::GRAY8_SRGB)
            .unwrap()
            .row_mut(0)
            .copy_from_slice(&[17, 23]);
        assert!(sink.into_buffer().is_none());
    }

    #[test]
    fn collect_sink_refuses_unrepresentable_capacity_without_panic_or_state_change() {
        let mut sink = CollectSink::new();
        // On 64-bit this fits usize but exceeds Vec's isize capacity limit;
        // on 32-bit the multiplication itself must refuse. Neither allocates.
        assert!(
            sink.begin(u32::MAX, u32::MAX, PixelFormat::GRAY8_SRGB)
                .is_err()
        );
        assert_eq!(sink.pixel_format(), None);
        assert_eq!((sink.width(), sink.height()), (0, 0));
        assert!(sink.bytes().is_empty());
        assert!(!sink.finished());
        sink.begin(3, 2, PixelFormat::GRAY8_SRGB).unwrap();
        for y in 0..2 {
            sink.provide_next_buffer(RowStrip::new(y, 3, 1), &PixelFormat::GRAY8_SRGB)
                .unwrap()
                .row_mut(0)
                .copy_from_slice(&[1 + y as u8, 3, 5]);
        }
        sink.finish().unwrap();
        assert_eq!(sink.bytes(), &[1, 3, 5, 2, 3, 5]);
        assert_eq!(sink.rows_written(), 2);
        assert!(sink.finished());
    }

    #[test]
    fn collect_sink_refuses_geometry_overflow() {
        let mut sink = CollectSink::new();
        assert!(
            sink.begin(u32::MAX, u32::MAX, PixelFormat::RGBAF32_LINEAR)
                .is_err()
        );
        assert!(sink.bytes().is_empty());
        assert_eq!(sink.pixel_format(), None);
    }
}

#[cfg(test)]
mod metadata_tests {
    use super::*;
    use zencodec::sample::ExactDepth;
    use zenpixels::{ColorOrigin, HdrMetadata, SampleClaims, SampleType, SignalRange};

    #[test]
    fn collected_strip_facts_cover_both_grids_and_keep_original_provenance() {
        let spec = PixelFormat::GRAY16_SRGB;
        let origin = ColorOrigin::from_cicp(zencodec::Cicp::DISPLAY_P3);
        let hdr = HdrMetadata::new(Some(zencodec::ContentLightLevel::new(1111, 227)), None);
        let mut sink = CollectSink::new();
        sink.begin(1, 2, spec.clone()).unwrap();
        // Nonoverlapping five-bit and three-bit full-range code grids first
        // share a 15-bit grid: lcm(5, 3). The loan order is deliberately reversed.
        for (row, bits, sample) in [(1, 3, 9362u16), (0, 5, 2114u16)] {
            let mut buffer = PixelBuf::from_typed(alloc::vec![sample], 1, 1, spec.clone())
                .unwrap()
                .with_origin(origin.clone())
                .with_hdr(hdr.clone());
            buffer.assume_claims(SampleClaims::NONE.with_depth(
                ExactDepth::new(SampleType::U16, SignalRange::Full, bits, 16).unwrap(),
            ));
            zencodec::helpers::copy_rows_to_sink(
                &mut sink,
                BatchMeta::final_rows(row),
                &buffer.as_view(),
            )
            .unwrap();
        }
        assert_eq!(
            sink.as_pixel_view().unwrap().attached_claims(),
            SampleClaims::NONE
        );
        sink.finish().unwrap();
        let view = sink.as_pixel_view().unwrap();
        let depth = view.attached_claims().depth.unwrap();
        assert_eq!((depth.color_bits(), depth.alpha_bits()), (15, 16));
        assert!(depth.holds_for(&view).unwrap());
        assert_eq!(view.row(0), 2114u16.to_ne_bytes());
        assert_eq!(view.row(1), 9362u16.to_ne_bytes());
        assert_eq!(view.origin(), Some(&origin));
        assert_eq!(view.hdr(), hdr);
        let address = sink.bytes().as_ptr();
        let output = sink.into_buffer().unwrap();
        assert_eq!(output.as_view().row(0).as_ptr(), address);
        assert_eq!(output.attached_claims().depth, Some(depth));
        assert_eq!(output.origin(), &origin);
        assert_eq!(output.hdr(), hdr);
    }

    #[test]
    fn sequential_fast_path_skips_bitmap_and_backfills_on_late_overlap() {
        let mut sink = CollectSink::new();
        sink.begin(2, 130, PixelFormat::GRAY8_SRGB).unwrap();
        // Deliver 70 sequential rows (spanning >1 u64 word): bitmap stays unallocated.
        for y in 0..70 {
            sink.provide_next_buffer(RowStrip::new(y, 2, 1), &PixelFormat::GRAY8_SRGB)
                .unwrap();
        }
        assert!(sink.covered_rows.is_empty());
        assert_eq!(sink.unique_rows, 70);
        // Overlapping row 10 triggers lazy bitmap backfill of rows 0..70.
        sink.provide_next_buffer(RowStrip::new(10, 2, 5), &PixelFormat::GRAY8_SRGB)
            .unwrap();
        assert!(!sink.covered_rows.is_empty());
        assert_eq!(sink.unique_rows, 70);
        assert!(sink.finish().is_err());
        // Deliver remaining rows 70..130 out of order.
        sink.provide_next_buffer(RowStrip::new(100, 2, 30), &PixelFormat::GRAY8_SRGB)
            .unwrap();
        sink.provide_next_buffer(RowStrip::new(70, 2, 30), &PixelFormat::GRAY8_SRGB)
            .unwrap();
        sink.finish().unwrap();
        assert_eq!(sink.unique_rows, 130);
    }

    #[test]
    fn default_and_custom_strip_metadata_disagreement_is_rejected() {
        let mut custom = RowMetadata::default();
        custom.origin = Some(ColorOrigin::from_cicp(zencodec::Cicp::DISPLAY_P3));
        // Default first, custom second -> error.
        let mut sink = CollectSink::new();
        sink.begin(2, 2, PixelFormat::GRAY8_SRGB).unwrap();
        sink.provide_next_buffer(RowStrip::new(0, 2, 1), &PixelFormat::GRAY8_SRGB)
            .unwrap();
        assert!(
            sink.provide_buffer_with_metadata(
                BatchMeta::final_rows(1),
                StripDimensions::new(2, 1),
                &PixelFormat::GRAY8_SRGB,
                &custom,
            )
            .is_err()
        );
        // Custom first, default second -> error.
        let mut sink = CollectSink::new();
        sink.begin(2, 2, PixelFormat::GRAY8_SRGB).unwrap();
        sink.provide_buffer_with_metadata(
            BatchMeta::final_rows(0),
            StripDimensions::new(2, 1),
            &PixelFormat::GRAY8_SRGB,
            &custom,
        )
        .unwrap();
        assert!(
            sink.provide_next_buffer(RowStrip::new(1, 2, 1), &PixelFormat::GRAY8_SRGB)
                .is_err()
        );
    }

    #[test]
    fn reusable_storage_avoids_reallocation_and_bounds_bytes_and_completion() {
        let mut sink = CollectSink::new();
        sink.begin(8, 8, PixelFormat::RGB8_SRGB).unwrap();
        let ptr1 = sink.bytes().as_ptr();
        for y in 0..8 {
            sink.provide_next_buffer(RowStrip::new(y, 8, 1), &PixelFormat::RGB8_SRGB)
                .unwrap()
                .row_mut(0)
                .fill(0xAA);
        }
        sink.finish().unwrap();
        assert_eq!(sink.bytes().len(), 8 * 8 * 3);

        // Reset and decode a smaller image into the same allocation.
        sink.reset_reusing_storage();
        sink.begin(4, 3, PixelFormat::RGB8_SRGB).unwrap();
        assert_eq!(sink.bytes().as_ptr(), ptr1);
        assert_eq!(sink.bytes().len(), 4 * 3 * 3);
        for y in 0..2 {
            sink.provide_next_buffer(RowStrip::new(y, 4, 1), &PixelFormat::RGB8_SRGB)
                .unwrap()
                .row_mut(0)
                .fill(0x55);
        }
        // Partial frame must still refuse finish even on reused storage.
        assert!(sink.finish().is_err());
        sink.provide_next_buffer(RowStrip::new(2, 4, 1), &PixelFormat::RGB8_SRGB)
            .unwrap()
            .row_mut(0)
            .fill(0x55);
        sink.finish().unwrap();
        assert!(sink.bytes().iter().all(|&b| b == 0x55));

        // Reclaim storage and pass into a new sink with Aligned64 or native storage.
        let storage = sink.into_reusable_storage().unwrap();
        let mut sink2 = CollectSink::with_reusable_storage(storage);
        sink2.begin(6, 6, PixelFormat::RGB8_SRGB).unwrap();
        assert_eq!(sink2.bytes().as_ptr(), ptr1);
        assert_eq!(sink2.bytes().len(), 6 * 6 * 3);
        for y in 0..6 {
            sink2
                .provide_next_buffer(RowStrip::new(y, 6, 1), &PixelFormat::RGB8_SRGB)
                .unwrap()
                .row_mut(0)
                .fill(0x33);
        }
        sink2.finish().unwrap();
        let buf = sink2.into_buffer().unwrap();
        assert_eq!(buf.as_view().as_strided().unwrap().0.as_ptr(), ptr1);
        assert_eq!(buf.as_view().width(), 6);
        assert_eq!(buf.as_view().height(), 6);
    }
}
