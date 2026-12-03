//! Storage admission tied to the allocation's last owner.
//!
//! The allowance covers retained vector capacity managed by this module. It is
//! not an RSS or whole-codec bound: allocator bookkeeping, reference-count
//! headers, transient allocation behavior, native codec workspace and explicit
//! copies made outside this module are excluded. Each allocation also consumes
//! one object slot. Clones and subviews share that charge.

use alloc::{collections::TryReserveError, sync::Arc, vec::Vec};
use core::{
    fmt,
    mem::size_of,
    num::NonZeroUsize,
    ops::Range,
    sync::atomic::{AtomicUsize, Ordering},
};

/// Storage could not be admitted or a requested view was invalid.
#[derive(Debug)]
#[non_exhaustive]
pub enum BudgetError {
    /// The requested capacity exceeds the remaining managed byte allowance.
    Bytes {
        /// Bytes requested by this allocation.
        requested: usize,
        /// Total configured allowance.
        limit: usize,
    },
    /// All managed allocation slots are occupied, including empty allocations.
    Objects {
        /// Total configured allocation slots.
        limit: usize,
    },
    /// Element-count arithmetic overflowed or exceeded addressable storage.
    SizeOverflow,
    /// The allocator refused the admitted allocation.
    Allocation(TryReserveError),
    /// The allocator exposed more capacity than admitted. That temporary
    /// allocation is freed before returning; it is never published to a caller.
    Capacity {
        /// Admitted byte count.
        admitted: usize,
        /// Actual vector capacity in bytes.
        actual: usize,
    },
    /// A subview lies outside its parent view.
    Range,
}
impl fmt::Display for BudgetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bytes { requested, limit } => write!(
                f,
                "cannot admit {requested} bytes under managed storage limit {limit}"
            ),
            Self::Objects { limit } => {
                write!(f, "managed storage allocation limit {limit} reached")
            }
            Self::SizeOverflow => f.write_str("storage size is not addressable"),
            Self::Allocation(_) => f.write_str("admitted storage allocation failed"),
            Self::Capacity { admitted, actual } => write!(
                f,
                "allocator exposed {actual} bytes for an admission of {admitted}"
            ),
            Self::Range => f.write_str("storage view is outside its parent"),
        }
    }
}
impl core::error::Error for BudgetError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Allocation(error) => Some(error),
            _ => None,
        }
    }
}

struct State {
    max_bytes: usize,
    max_objects: usize,
    bytes: AtomicUsize,
    objects: AtomicUsize,
}

/// Shared allowance for buffers created through this allocator.
///
/// Admission is thread-safe and occurs before vector allocation. Failed
/// allocation releases its reservation. A view of one byte retains the charge
/// for its whole backing allocation, including row padding and unused capacity.
#[derive(Clone)]
pub struct StorageBudget(Arc<State>);
impl StorageBudget {
    /// Set independent byte and allocation-count limits. Zero is a real limit.
    pub fn new(max_bytes: usize, max_objects: usize) -> Self {
        Self(Arc::new(State {
            max_bytes,
            max_objects,
            bytes: AtomicUsize::new(0),
            objects: AtomicUsize::new(0),
        }))
    }
    /// Bytes currently reserved, including admitted allocations still being built.
    pub fn reserved_bytes(&self) -> usize {
        self.0.bytes.load(Ordering::Acquire)
    }
    /// Allocation slots currently reserved. Reading this and `reserved_bytes`
    /// separately is diagnostic, not an atomic two-counter snapshot.
    pub fn reserved_objects(&self) -> usize {
        self.0.objects.load(Ordering::Acquire)
    }
    /// The byte allowance.
    pub fn max_bytes(&self) -> usize {
        self.0.max_bytes
    }
    /// The allocation-count allowance.
    pub fn max_objects(&self) -> usize {
        self.0.max_objects
    }

    /// Allocate zeroed bytes after admission. Mutation cannot resize the buffer.
    pub fn bytes(&self, len: usize) -> Result<OwnedStorage<u8>, BudgetError> {
        self.filled(len, 0)
    }
    /// Allocate zeroed 16-bit words, charging two bytes per word.
    pub fn words(&self, len: usize) -> Result<OwnedStorage<u16>, BudgetError> {
        self.filled(len, 0)
    }
    /// Allocate zeroed 32-bit floating-point samples, charging four bytes each.
    pub fn floats(&self, len: usize) -> Result<OwnedStorage<f32>, BudgetError> {
        self.filled(len, 0.0)
    }

    /// Allocate a fixed array of copyable values after byte/object admission.
    /// This also admits bounded codec tables and range indexes. Any storage
    /// referenced by a value is separate; only this array's capacity is charged.
    pub fn filled<T: Copy>(&self, len: usize, value: T) -> Result<OwnedStorage<T>, BudgetError> {
        self.prepare_filled(len, value)?.allocate()
    }

    /// Reserve array capacity without allocating or initializing its payload.
    ///
    /// Use this before a policy callback so the route can hold its allowance
    /// without materializing a large destination. Drop an unselected reservation
    /// to release it; allocation still may fail after policy selects the route.
    /// The stored fill value and allocator bookkeeping are outside the charge.
    pub fn prepare_filled<T: Copy>(
        &self,
        len: usize,
        value: T,
    ) -> Result<PreparedStorage<T>, BudgetError> {
        let bytes = len
            .checked_mul(size_of::<T>())
            .filter(|n| *n <= isize::MAX as usize)
            .ok_or(BudgetError::SizeOverflow)?;
        Ok(PreparedStorage {
            len,
            value,
            reservation: self.reserve(bytes)?,
        })
    }

    /// Reserve byte and object-slot capacity for a foreign/native backing owner
    /// without allocating a [`Vec`].
    ///
    /// Keep the returned [`StorageReservation`] attached to the backing owner (for
    /// example inside an `Arc` shared by views) so the charge is released atomically
    /// only after the last view drops. Zero bytes still occupies `objects` slots.
    pub fn reserve_backing(
        &self,
        bytes: usize,
        objects: NonZeroUsize,
    ) -> Result<StorageReservation, BudgetError> {
        let obj_count = objects.get();
        add_bounded(&self.0.objects, obj_count, self.0.max_objects).ok_or(BudgetError::Objects {
            limit: self.0.max_objects,
        })?;
        if add_bounded(&self.0.bytes, bytes, self.0.max_bytes).is_none() {
            self.0.objects.fetch_sub(obj_count, Ordering::Release);
            return Err(BudgetError::Bytes {
                requested: bytes,
                limit: self.0.max_bytes,
            });
        }
        Ok(StorageReservation {
            budget: self.clone(),
            bytes,
            objects: obj_count,
        })
    }

    fn reserve(&self, bytes: usize) -> Result<Reservation, BudgetError> {
        add_bounded(&self.0.objects, 1, self.0.max_objects).ok_or(BudgetError::Objects {
            limit: self.0.max_objects,
        })?;
        if add_bounded(&self.0.bytes, bytes, self.0.max_bytes).is_none() {
            self.0.objects.fetch_sub(1, Ordering::Release);
            return Err(BudgetError::Bytes {
                requested: bytes,
                limit: self.0.max_bytes,
            });
        }
        Ok(Reservation {
            budget: self.clone(),
            bytes,
        })
    }
}
impl fmt::Debug for StorageBudget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StorageBudget")
            .field("max_bytes", &self.max_bytes())
            .field("max_objects", &self.max_objects())
            .finish_non_exhaustive()
    }
}

fn add_bounded(counter: &AtomicUsize, amount: usize, limit: usize) -> Option<()> {
    let mut current = counter.load(Ordering::Acquire);
    loop {
        let next = current.checked_add(amount).filter(|n| *n <= limit)?;
        match counter.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Some(()),
            Err(actual) => current = actual,
        }
    }
}
/// Opaque RAII reservation for a foreign or native backing allocation charged
/// against a [`StorageBudget`].
///
/// Created by [`StorageBudget::reserve_backing`]. Dropping the reservation
/// releases its byte and object-slot charges via two separate atomic counter
/// updates. Attach it to the shared backing owner (not per-slice) so cloned
/// views never double-charge.
pub struct StorageReservation {
    budget: StorageBudget,
    bytes: usize,
    objects: usize,
}

impl StorageReservation {
    /// Bytes reserved by this guard.
    #[inline]
    #[must_use]
    pub const fn reserved_bytes(&self) -> usize {
        self.bytes
    }

    /// Object slots reserved by this guard.
    #[inline]
    #[must_use]
    pub const fn reserved_objects(&self) -> usize {
        self.objects
    }
}

impl Drop for StorageReservation {
    fn drop(&mut self) {
        self.budget.0.bytes.fetch_sub(self.bytes, Ordering::Release);
        self.budget
            .0
            .objects
            .fetch_sub(self.objects, Ordering::Release);
    }
}

impl fmt::Debug for StorageReservation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StorageReservation")
            .field("reserved_bytes", &self.bytes)
            .field("reserved_objects", &self.objects)
            .finish_non_exhaustive()
    }
}

struct Reservation {
    budget: StorageBudget,
    bytes: usize,
}
impl Drop for Reservation {
    fn drop(&mut self) {
        self.budget.0.bytes.fetch_sub(self.bytes, Ordering::Release);
        self.budget.0.objects.fetch_sub(1, Ordering::Release);
    }
}
struct Allocation<T> {
    // Field order matters: free the payload before releasing its charge.
    data: Vec<T>,
    reservation: Reservation,
}

/// An admitted array whose payload has not been allocated or initialized.
///
/// This owns one object slot and its full byte allowance. It is not cloneable:
/// consuming it transfers the same charge into storage, without re-admission.
/// Dropping it releases the charge. This is a managed allowance, not a promise
/// that the system allocator can satisfy a later request.
pub struct PreparedStorage<T> {
    len: usize,
    value: T,
    reservation: Reservation,
}
impl<T> PreparedStorage<T> {
    /// Managed capacity reserved for this array, in bytes.
    pub fn reserved_bytes(&self) -> usize {
        self.reservation.bytes
    }
}
impl<T: Copy> PreparedStorage<T> {
    /// Allocate and initialize the admitted array, retaining its reservation.
    /// On failure both the temporary payload and reservation are released.
    pub fn allocate(self) -> Result<OwnedStorage<T>, BudgetError> {
        let Self {
            len,
            value,
            reservation,
        } = self;
        let mut data = Vec::new();
        data.try_reserve_exact(len)
            .map_err(BudgetError::Allocation)?;
        let actual = data
            .capacity()
            .checked_mul(size_of::<T>())
            .ok_or(BudgetError::SizeOverflow)?;
        if actual > reservation.bytes {
            return Err(BudgetError::Capacity {
                admitted: reservation.bytes,
                actual,
            });
        }
        data.resize(len, value);
        Ok(OwnedStorage {
            allocation: Allocation { data, reservation },
        })
    }
}
impl<T> fmt::Debug for PreparedStorage<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedStorage")
            .field("elements", &self.len)
            .field("reserved_bytes", &self.reserved_bytes())
            .finish_non_exhaustive()
    }
}

/// Uniquely owned, fixed-size admitted storage. Created by `StorageBudget`.
pub struct OwnedStorage<T> {
    allocation: Allocation<T>,
}
impl<T> OwnedStorage<T> {
    /// The initialized elements.
    pub fn as_slice(&self) -> &[T] {
        &self.allocation.data
    }
    /// Mutate elements without changing capacity or releasing their charge.
    pub fn as_mut_slice(&mut self) -> &mut [T] {
        &mut self.allocation.data
    }
    /// Number of initialized elements, not bytes.
    pub fn len(&self) -> usize {
        self.allocation.data.len()
    }
    /// Whether the allocation has no elements; it still occupies an object slot.
    pub fn is_empty(&self) -> bool {
        self.allocation.data.is_empty()
    }
    /// Make storage shareable without copying its payload. The small `Arc`
    /// header allocation is outside the managed payload allowance.
    pub fn freeze(self) -> SharedStorage<T> {
        let len = self.len();
        SharedStorage {
            allocation: Arc::new(self.allocation),
            range: 0..len,
        }
    }
}
impl<T> fmt::Debug for OwnedStorage<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnedStorage")
            .field("elements", &self.len())
            .finish_non_exhaustive()
    }
}

/// Immutable shared view retaining its entire backing allocation's charge.
/// Dropping a queue entry or old configuration does not release storage held by
/// another view. Borrowed slices cannot outlive the owner that keeps it charged.
pub struct SharedStorage<T> {
    allocation: Arc<Allocation<T>>,
    range: Range<usize>,
}
impl<T> Clone for SharedStorage<T> {
    fn clone(&self) -> Self {
        Self {
            allocation: self.allocation.clone(),
            range: self.range.clone(),
        }
    }
}
impl<T> SharedStorage<T> {
    /// The elements of this view.
    pub fn as_slice(&self) -> &[T] {
        &self.allocation.data[self.range.clone()]
    }
    /// Number of visible elements, not bytes.
    pub fn len(&self) -> usize {
        self.range.len()
    }
    /// Whether this view has no visible elements.
    pub fn is_empty(&self) -> bool {
        self.range.is_empty()
    }
    /// A subview in this view's coordinates. Empty views keep the backing charge.
    pub fn slice(&self, range: Range<usize>) -> Result<Self, BudgetError> {
        if range.start > range.end || range.end > self.len() {
            return Err(BudgetError::Range);
        }
        Ok(Self {
            allocation: self.allocation.clone(),
            range: self.range.start + range.start..self.range.start + range.end,
        })
    }
    /// The full backing allocation's admitted byte charge, not this view's size.
    pub fn backing_allocation_bytes(&self) -> usize {
        self.allocation.reservation.bytes
    }
}
impl<T> fmt::Debug for SharedStorage<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedStorage")
            .field("elements", &self.len())
            .field("backing_allocation_bytes", &self.backing_allocation_bytes())
            .finish_non_exhaustive()
    }
}

impl<T: bytemuck::Pod> zenpixels::ByteStorage for OwnedStorage<T> {
    #[inline]
    fn as_bytes(&self) -> &[u8] {
        bytemuck::cast_slice(self.as_slice())
    }
}

impl<T: bytemuck::Pod> zenpixels::ByteStorageMut for OwnedStorage<T> {
    #[inline]
    fn as_bytes_mut(&mut self) -> &mut [u8] {
        bytemuck::cast_slice_mut(self.as_mut_slice())
    }
}

impl<T: bytemuck::Pod> zenpixels::ByteStorage for SharedStorage<T> {
    #[inline]
    fn as_bytes(&self) -> &[u8] {
        bytemuck::cast_slice(self.as_slice())
    }
}

impl<T: crate::plane::PlaneSample> crate::plane::SampleStorage for SharedStorage<T> {
    type Sample = T;
    fn samples(&self) -> &[T] {
        self.as_slice()
    }
}

#[cfg(test)]
mod byte_storage_tests {
    use super::*;
    use zenpixels::{PixelBuf, PixelFormat};

    #[test]
    fn owned_storage_backs_pixel_buf_zero_copy_and_releases_budget_on_drop() {
        let budget = StorageBudget::new(64, 2);
        let mut owned = budget.bytes(16).unwrap();
        owned.as_mut_slice().copy_from_slice(&(0u8..16).collect::<Vec<_>>());
        let ptr = owned.as_slice().as_ptr();
        assert_eq!(budget.reserved_bytes(), 16);
        assert_eq!(budget.reserved_objects(), 1);

        let buf = PixelBuf::from_external(owned, 2, 2, 8, PixelFormat::RGBA8_SRGB).unwrap();
        assert_eq!(buf.as_view().row(0).as_ptr(), ptr);
        assert_eq!(buf.as_view().row(1), &[8, 9, 10, 11, 12, 13, 14, 15]);
        assert_eq!(budget.reserved_bytes(), 16);

        drop(buf);
        assert_eq!(budget.reserved_bytes(), 0);
        assert_eq!(budget.reserved_objects(), 0);
    }
}
