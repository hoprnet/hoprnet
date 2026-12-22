//! Pre-allocated 4 KiB packet slab arenas with lock-free out-of-order slot reclamation.

use std::{
    cell::UnsafeCell,
    fmt,
    ops::{Deref, DerefMut},
    sync::{
        Arc,
        atomic::{AtomicU8, AtomicUsize, Ordering},
    },
};

use crate::{
    desc::{SLOT_SIZE, SlabOwnerId},
    error::{PushError, TileError},
    ring::{CachePadded, LinkPolicy, LinkRx, LinkTx, spsc_ring},
};

const STATE_IDLE: u8 = 0;
const STATE_MUT: u8 = u8::MAX;
const MAX_SHARED_READERS: u8 = STATE_MUT - 1;

/// One 4 KiB page-aligned packet buffer slot inside a [`SlabArena`].
#[repr(C, align(4096))]
struct SlabSlot([u8; SLOT_SIZE]);

struct SlabInner {
    owner: SlabOwnerId,
    slots: Box<[UnsafeCell<SlabSlot>]>,
    borrow_state: Box<[AtomicU8]>,
    in_use: CachePadded<AtomicUsize>,
}

// SAFETY: Every access to `slots[i]` passes through `borrow_state[i]` atomic state transitions
// (`0 -> 0xFF` for exclusive `&mut`, `0..0xFE -> n+1` for shared `&`) using Acquire/Release
// ordering, enforcing Rust's aliasing rules dynamically across threads.
unsafe impl Send for SlabInner {}
// SAFETY: Disjoint slots can be borrowed concurrently across threads, and any conflicting borrow
// on the same slot is rejected safely with `TileError::SlotBusy`.
unsafe impl Sync for SlabInner {}

/// Pre-allocated fixed-slot arena of 4 KiB packet buffers.
///
/// Each packet-producing tile owns one [`SlabOwner`] for allocation and reclamation while sharing
/// cheap [`SlabAccess`] handles with downstream tiles that read or mutate slots in place.
#[derive(Debug)]
pub struct SlabArena;

impl SlabArena {
    /// Allocates a fixed slab of `slot_count` 4 KiB slots (must be a power of two >= 2).
    ///
    /// # Errors
    /// Returns [`TileError::InvalidCapacity`] if `slot_count < 2` or not a power of two.
    pub fn try_new(owner: SlabOwnerId, slot_count: usize) -> Result<(SlabOwner, SlabAccess), TileError> {
        if slot_count < 2 || !slot_count.is_power_of_two() || slot_count > (u32::MAX as usize) {
            return Err(TileError::InvalidCapacity {
                name: format!("slab_{}", owner.0),
                capacity: slot_count,
            });
        }

        let mut slots = Vec::with_capacity(slot_count);
        for _ in 0..slot_count {
            slots.push(UnsafeCell::new(SlabSlot([0u8; SLOT_SIZE])));
        }
        let borrow_state = (0..slot_count)
            .map(|_| AtomicU8::new(STATE_IDLE))
            .collect::<Vec<_>>()
            .into_boxed_slice();

        let inner = Arc::new(SlabInner {
            owner,
            slots: slots.into_boxed_slice(),
            borrow_state,
            in_use: CachePadded::new(AtomicUsize::new(0)),
        });

        // Pre-populate free stack in reverse order so slot 0 allocates first.
        let mut free_stack = Vec::with_capacity(slot_count);
        for idx in (0..slot_count as u32).rev() {
            free_stack.push(idx);
        }

        let access = SlabAccess {
            inner: Arc::clone(&inner),
        };
        let slab_owner = SlabOwner {
            access: access.clone(),
            free_stack,
            return_rings: Vec::new(),
        };

        Ok((slab_owner, access))
    }

    /// Returns the fixed memory size in bytes for a slab with `slot_count` slots.
    #[must_use]
    pub const fn memory_bytes(slot_count: usize) -> usize {
        slot_count.saturating_mul(SLOT_SIZE + 1)
    }
}

/// Shared handle allowing tiles to read or mutate slots inside a [`SlabArena`] safely.
#[derive(Clone)]
pub struct SlabAccess {
    inner: Arc<SlabInner>,
}

impl fmt::Debug for SlabAccess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SlabAccess")
            .field("owner", &self.inner.owner)
            .field("capacity", &self.inner.slots.len())
            .field("in_use", &self.in_use())
            .finish()
    }
}

impl SlabAccess {
    /// Returns the owner identifier for this slab.
    #[must_use]
    pub fn owner(&self) -> SlabOwnerId {
        self.inner.owner
    }

    /// Returns the total number of 4 KiB slots in this slab.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.inner.slots.len()
    }

    /// Returns the approximate number of slots currently checked out.
    #[must_use]
    pub fn in_use(&self) -> usize {
        self.inner.in_use.0.load(Ordering::Relaxed)
    }

    /// Acquires exclusive mutable access to slot `slot_idx`.
    ///
    /// # Errors
    /// Returns [`TileError::SlotOutOfBounds`] if `slot_idx >= capacity`, or
    /// [`TileError::SlotBusy`] if another caller holds a live borrow on `slot_idx`.
    #[inline]
    pub fn try_slot_mut(&self, slot_idx: u32) -> Result<SlotMut<'_>, TileError> {
        let idx = slot_idx as usize;
        let capacity = self.inner.slots.len();
        if idx >= capacity {
            return Err(TileError::SlotOutOfBounds { slot_idx, capacity });
        }

        self.inner.borrow_state[idx]
            .compare_exchange(STATE_IDLE, STATE_MUT, Ordering::Acquire, Ordering::Relaxed)
            .map_err(|_| TileError::SlotBusy {
                owner: self.inner.owner.0,
                slot_idx,
            })?;

        Ok(SlotMut {
            inner: &self.inner,
            idx,
        })
    }

    /// Acquires shared read-only access to slot `slot_idx`.
    ///
    /// # Errors
    /// Returns [`TileError::SlotOutOfBounds`] if `slot_idx >= capacity`, or
    /// [`TileError::SlotBusy`] if `slot_idx` is exclusively borrowed or reader count saturates.
    #[inline]
    pub fn try_slot_ref(&self, slot_idx: u32) -> Result<SlotRef<'_>, TileError> {
        let idx = slot_idx as usize;
        let capacity = self.inner.slots.len();
        if idx >= capacity {
            return Err(TileError::SlotOutOfBounds { slot_idx, capacity });
        }

        let state = &self.inner.borrow_state[idx];
        let mut cur = state.load(Ordering::Relaxed);
        loop {
            if cur >= MAX_SHARED_READERS {
                return Err(TileError::SlotBusy {
                    owner: self.inner.owner.0,
                    slot_idx,
                });
            }
            match state.compare_exchange_weak(cur, cur + 1, Ordering::Acquire, Ordering::Relaxed) {
                Ok(_) => {
                    return Ok(SlotRef {
                        inner: &self.inner,
                        idx,
                    });
                }
                Err(next) => cur = next,
            }
        }
    }
}

/// Exclusive mutable RAII borrow of one 4 KiB slot in a [`SlabArena`].
pub struct SlotMut<'a> {
    inner: &'a SlabInner,
    idx: usize,
}

impl Deref for SlotMut<'_> {
    type Target = [u8; SLOT_SIZE];

    #[inline]
    fn deref(&self) -> &Self::Target {
        // SAFETY: `try_slot_mut` transitioned `borrow_state[idx]` from `STATE_IDLE` to
        // `STATE_MUT` with `Acquire`, guaranteeing exclusive access until `Drop`.
        unsafe { &(*self.inner.slots[self.idx].get()).0 }
    }
}

impl DerefMut for SlotMut<'_> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: `try_slot_mut` guarantees exclusive access to `slots[idx]` until `Drop`.
        unsafe { &mut (*self.inner.slots[self.idx].get()).0 }
    }
}

impl Drop for SlotMut<'_> {
    #[inline]
    fn drop(&mut self) {
        self.inner.borrow_state[self.idx].store(STATE_IDLE, Ordering::Release);
    }
}

/// Shared read-only RAII borrow of one 4 KiB slot in a [`SlabArena`].
pub struct SlotRef<'a> {
    inner: &'a SlabInner,
    idx: usize,
}

impl Deref for SlotRef<'_> {
    type Target = [u8; SLOT_SIZE];

    #[inline]
    fn deref(&self) -> &Self::Target {
        // SAFETY: `try_slot_ref` incremented `borrow_state[idx]` with `Acquire`, preventing
        // any exclusive `SlotMut` borrow while this guard is alive.
        unsafe { &(*self.inner.slots[self.idx].get()).0 }
    }
}

impl Drop for SlotRef<'_> {
    #[inline]
    fn drop(&mut self) {
        self.inner.borrow_state[self.idx].fetch_sub(1, Ordering::Release);
    }
}

/// Transmit handle for returning 4-byte slot indices back to a producing tile's [`SlabOwner`].
#[derive(Debug)]
pub struct FreeTx {
    owner: SlabOwnerId,
    tx: LinkTx<u32>,
}

impl FreeTx {
    /// Returns the slab owner identifier that this return ring feeds.
    #[must_use]
    pub fn owner(&self) -> SlabOwnerId {
        self.owner
    }

    /// Returns `slot_idx` to its owning [`SlabOwner`].
    ///
    /// # Errors
    /// Returns [`PushError::Full`] if the return ring is temporarily full (capacity is sized to
    /// hold the full slab so a well-sized return ring never fills).
    #[inline]
    pub fn try_free(&mut self, slot_idx: u32) -> Result<(), PushError<u32>> {
        self.tx.try_push_no_wake(slot_idx).map(|_| ())
    }
}

/// Single-owner allocator and slot reclaimer for one producing tile's [`SlabArena`].
///
/// Intentionally `!Clone`: allocation pops from a thread-local `Vec<u32>` with zero atomics.
pub struct SlabOwner {
    access: SlabAccess,
    free_stack: Vec<u32>,
    return_rings: Vec<LinkRx<u32>>,
}

impl fmt::Debug for SlabOwner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SlabOwner")
            .field("owner", &self.access.owner())
            .field("capacity", &self.access.capacity())
            .field("local_free", &self.free_stack.len())
            .field("return_rings", &self.return_rings.len())
            .finish()
    }
}

impl SlabOwner {
    /// Returns the owner identifier for this slab.
    #[must_use]
    pub fn owner(&self) -> SlabOwnerId {
        self.access.owner()
    }

    /// Returns a shared [`SlabAccess`] view for reading or mutating slots in this slab.
    #[must_use]
    pub fn access(&self) -> SlabAccess {
        self.access.clone()
    }

    /// Returns the total number of 4 KiB slots in this slab.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.access.capacity()
    }

    /// Returns the number of slots currently free on the local stack (excluding uncollected return rings).
    #[must_use]
    pub fn local_free(&self) -> usize {
        self.free_stack.len()
    }

    /// Registers a reliable SPSC [`FreeTx`] return ring for a downstream releasing tile.
    ///
    /// # Errors
    /// Returns [`TileError::InvalidCapacity`] if `ring_depth` is not a power of two >= 2.
    pub fn add_return_ring(&mut self, releaser_name: &str, ring_depth: usize) -> Result<FreeTx, TileError> {
        let ring_name = format!("free_{}_to_slab_{}", releaser_name, self.access.owner().0);
        let (tx, rx) = spsc_ring::<u32>(&ring_name, ring_depth, LinkPolicy::Reliable)?;
        self.return_rings.push(rx);
        Ok(FreeTx {
            owner: self.access.owner(),
            tx,
        })
    }

    /// Drains returned slot indices from all attached [`FreeTx`] rings onto the local free stack.
    pub fn reclaim(&mut self) -> usize {
        let mut reclaimed = 0usize;
        let mut batch = [0u32; 64];
        for rx in &mut self.return_rings {
            loop {
                let n = rx.drain_batch(&mut batch);
                if n == 0 {
                    break;
                }
                self.free_stack.extend_from_slice(&batch[..n]);
                reclaimed += n;
            }
        }
        if reclaimed > 0 {
            self.access.inner.in_use.0.fetch_sub(reclaimed, Ordering::Relaxed);
        }
        reclaimed
    }

    /// Pops one free slot index from the local stack, reclaiming from return rings if empty.
    ///
    /// Returns `None` when every slot in the pre-allocated slab is currently in flight.
    #[inline]
    pub fn alloc(&mut self) -> Option<u32> {
        let slot_idx = match self.free_stack.pop() {
            Some(idx) => idx,
            None => {
                if self.reclaim() == 0 {
                    return None;
                }
                self.free_stack.pop()?
            }
        };
        self.access.inner.in_use.0.fetch_add(1, Ordering::Relaxed);
        Some(slot_idx)
    }

    /// Returns a slot allocated by this same tile directly onto the local free stack.
    ///
    /// Used on the relay hot path where `net` both allocates on ingress and releases on egress
    /// with zero cross-tile traffic.
    #[inline]
    pub fn free_local(&mut self, slot_idx: u32) {
        debug_assert!(
            (slot_idx as usize) < self.access.capacity(),
            "free_local received out-of-bounds slot {slot_idx} for capacity {}",
            self.access.capacity()
        );
        self.free_stack.push(slot_idx);
        self.access.inner.in_use.0.fetch_sub(1, Ordering::Relaxed);
    }

    /// Acquires exclusive mutable access to `slot_idx` in this owner's slab.
    ///
    /// # Errors
    /// Propagates [`SlabAccess::try_slot_mut`].
    #[inline]
    pub fn try_slot_mut(&self, slot_idx: u32) -> Result<SlotMut<'_>, TileError> {
        self.access.try_slot_mut(slot_idx)
    }

    /// Acquires shared read-only access to `slot_idx` in this owner's slab.
    ///
    /// # Errors
    /// Propagates [`SlabAccess::try_slot_ref`].
    #[inline]
    pub fn try_slot_ref(&self, slot_idx: u32) -> Result<SlotRef<'_>, TileError> {
        self.access.try_slot_ref(slot_idx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desc::HOPR_PACKET_SIZE;

    #[test]
    fn slab_alloc_in_place_mutate_and_reclaim_round_trips() {
        let (mut owner, access) = SlabArena::try_new(SlabOwnerId(1), 4).expect("valid slab");
        let mut free_tx = owner.add_return_ring("net", 4).expect("valid return ring");

        let s0 = owner.alloc().expect("slot 0");
        let s1 = owner.alloc().expect("slot 1");
        let s2 = owner.alloc().expect("slot 2");
        let s3 = owner.alloc().expect("slot 3");
        assert_eq!(owner.alloc(), None);

        {
            let mut buf = access.try_slot_mut(s0).expect("exclusive borrow");
            buf[0..4].copy_from_slice(&[1, 2, 3, 4]);
            buf[HOPR_PACKET_SIZE - 1] = 0xAB;
            assert!(matches!(access.try_slot_mut(s0), Err(TileError::SlotBusy { .. })));
            assert!(matches!(access.try_slot_ref(s0), Err(TileError::SlotBusy { .. })));
        }
        {
            let r1 = access.try_slot_ref(s0).expect("shared read 1");
            let r2 = access.try_slot_ref(s0).expect("shared read 2");
            assert_eq!(r1[HOPR_PACKET_SIZE - 1], 0xAB);
            assert_eq!(r2[0..4], [1, 2, 3, 4]);
            assert!(matches!(access.try_slot_mut(s0), Err(TileError::SlotBusy { .. })));
        }

        // Local free and cross-tile FreeRing return both recycle slots.
        owner.free_local(s1);
        free_tx.try_free(s0).expect("return s0");
        free_tx.try_free(s2).expect("return s2");
        free_tx.try_free(s3).expect("return s3");

        assert_eq!(owner.alloc(), Some(s1));
        assert!(owner.alloc().is_some());
        assert!(owner.alloc().is_some());
        assert!(owner.alloc().is_some());
        assert_eq!(owner.alloc(), None);
    }
}
