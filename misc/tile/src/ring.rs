//! Lock-free bounded single-producer ring buffers with explicit credit flow control.

use std::{
    cell::UnsafeCell,
    fmt,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering, fence},
    },
    thread::Thread,
};

use crate::error::{PushError, TileError};

/// Aligns an inner value to a 64-byte cache line to avoid false sharing across CPU cores.
#[repr(align(64))]
#[derive(Debug, Default)]
pub struct CachePadded<T>(pub T);

impl<T> CachePadded<T> {
    /// Wraps `value` on its own 64-byte cache line.
    #[must_use]
    pub const fn new(value: T) -> Self {
        Self(value)
    }
}

/// Flow-control policy applied when a producer attempts to publish into a full ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkPolicy {
    /// Backpressure: the producer receives [`PushError::Full`] and keeps the item to retry later.
    Reliable,
    /// Lossy: the ring increments its drop counter and discards the newest item.
    DropNewest,
}

/// Lightweight park/unpark signal shared between a worker thread and its upstream rings.
///
/// The hot path checks a single atomic boolean when the consumer is awake, avoiding syscalls
/// unless the consumer explicitly armed the waker before parking.
#[derive(Debug, Default)]
pub struct TileWaker {
    parked: CachePadded<AtomicBool>,
    thread: OnceLock<Thread>,
}

impl TileWaker {
    /// Creates an unarmed waker.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Binds the current OS thread as the wake target for this waker.
    pub fn register_current_thread(&self) {
        let _ = self.thread.set(std::thread::current());
    }

    /// Marks the worker thread as about to park.
    ///
    /// Callers must re-check all incoming rings after calling [`Self::arm`] and before parking
    /// to prevent lost wakeups.
    pub fn arm(&self) {
        self.parked.0.store(true, Ordering::SeqCst);
    }

    /// Clears the parked flag once the worker resumes polling.
    pub fn disarm(&self) {
        self.parked.0.store(false, Ordering::Relaxed);
    }

    /// Wakes the bound thread if it is currently parked.
    #[inline]
    pub fn wake_if_parked(&self) {
        if self.parked.0.load(Ordering::Relaxed)
            && self.parked.0.swap(false, Ordering::AcqRel)
            && let Some(thread) = self.thread.get()
        {
            thread.unpark();
        }
    }

    /// Unconditionally unparks the bound thread (used during graceful shutdown).
    pub fn force_wake(&self) {
        self.parked.0.store(false, Ordering::Release);
        if let Some(thread) = self.thread.get() {
            thread.unpark();
        }
    }
}

struct RingInner<T> {
    name: String,
    depth: usize,
    mask: usize,
    policy: LinkPolicy,
    slots: Box<[UnsafeCell<T>]>,
    pub_seq: CachePadded<AtomicU64>,
    consumer_fseq: Box<[CachePadded<AtomicU64>]>,
    consumer_wakers: Box<[OnceLock<Arc<TileWaker>>]>,
    dropped: CachePadded<AtomicU64>,
}

// SAFETY: `RingInner<T>` synchronizes all slot accesses through `pub_seq` (producer Release,
// consumer Acquire) and `consumer_fseq` (consumer Release, producer Acquire). Only one producer
// (`LinkTx`) writes to `slots[seq & mask]`, and only after verifying all consumers have advanced
// past the prior occupant. Consumers only copy `T: Copy` values out before updating `consumer_fseq`.
unsafe impl<T: Copy + Send> Send for RingInner<T> {}
// SAFETY: Shared references to `RingInner<T>` are held exclusively by one `LinkTx` and `K`
// distinct `LinkRx` handles with disjoint consumer indices.
unsafe impl<T: Copy + Send> Sync for RingInner<T> {}

impl<T: Copy + Default> RingInner<T> {
    fn try_new(name: &str, depth: usize, policy: LinkPolicy, consumers: usize) -> Result<Arc<Self>, TileError> {
        if depth < 2 || !depth.is_power_of_two() {
            return Err(TileError::InvalidCapacity {
                name: name.to_owned(),
                capacity: depth,
            });
        }
        if consumers == 0 {
            return Err(TileError::NoConsumers { name: name.to_owned() });
        }

        let slots = (0..depth)
            .map(|_| UnsafeCell::new(T::default()))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let consumer_fseq = (0..consumers)
            .map(|_| CachePadded::new(AtomicU64::new(0)))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let consumer_wakers = (0..consumers)
            .map(|_| OnceLock::new())
            .collect::<Vec<_>>()
            .into_boxed_slice();

        Ok(Arc::new(Self {
            name: name.to_owned(),
            depth,
            mask: depth - 1,
            policy,
            slots,
            pub_seq: CachePadded::new(AtomicU64::new(0)),
            consumer_fseq,
            consumer_wakers,
            dropped: CachePadded::new(AtomicU64::new(0)),
        }))
    }
}

/// Read-only snapshot of ring telemetry collected without locking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RingStats {
    /// Total items published by the producer.
    pub published: u64,
    /// Lowest sequence number acknowledged across all consumers.
    pub min_consumed: u64,
    /// Current occupancy (`published - min_consumed`).
    pub depth_used: u64,
    /// Total items discarded under [`LinkPolicy::DropNewest`].
    pub dropped: u64,
}

/// Single-producer transmit endpoint of a bounded SPSC or SPMC ring buffer.
///
/// Intentionally `!Clone`: the type system enforces one writer per ring, eliminating
/// multi-producer sink races by construction.
pub struct LinkTx<T> {
    inner: Arc<RingInner<T>>,
    local_pub_seq: u64,
    cached_min_fseq: u64,
}

impl<T> fmt::Debug for LinkTx<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinkTx")
            .field("name", &self.inner.name)
            .field("depth", &self.inner.depth)
            .field("policy", &self.inner.policy)
            .field("local_pub_seq", &self.local_pub_seq)
            .finish()
    }
}

impl<T: Copy + Send> LinkTx<T> {
    /// Returns the link name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.inner.name
    }

    /// Returns the ring capacity in slots.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.inner.depth
    }

    /// Returns the configured [`LinkPolicy`].
    #[must_use]
    pub fn policy(&self) -> LinkPolicy {
        self.inner.policy
    }

    /// Returns a lock-free telemetry snapshot for this ring.
    #[must_use]
    pub fn stats(&self) -> RingStats {
        let published = self.local_pub_seq;
        let min_consumed = self.read_min_fseq();
        RingStats {
            published,
            min_consumed,
            depth_used: published.saturating_sub(min_consumed),
            dropped: self.inner.dropped.0.load(Ordering::Relaxed),
        }
    }

    /// Returns the estimated free slot count based on cached consumer credit, refreshing if empty.
    #[inline]
    #[must_use]
    pub fn available_credits(&mut self) -> usize {
        let depth = self.inner.depth as u64;
        let used = self.local_pub_seq.saturating_sub(self.cached_min_fseq);
        if used < depth {
            return (depth - used) as usize;
        }
        self.cached_min_fseq = self.read_min_fseq();
        let refreshed_used = self.local_pub_seq.saturating_sub(self.cached_min_fseq);
        depth.saturating_sub(refreshed_used) as usize
    }

    /// Publishes `item` into the ring and wakes any parked consumers.
    ///
    /// # Errors
    /// Returns [`PushError::Full`] if a [`LinkPolicy::Reliable`] ring is full, or
    /// [`PushError::Dropped`] if a [`LinkPolicy::DropNewest`] ring discarded `item`.
    #[inline]
    pub fn try_push(&mut self, item: T) -> Result<u64, PushError<T>> {
        let seq = self.try_push_no_wake(item)?;
        self.notify_consumers();
        Ok(seq)
    }

    /// Publishes `item` without issuing a wake barrier; call [`Self::notify_consumers`] after a batch.
    ///
    /// # Errors
    /// Returns [`PushError::Full`] or [`PushError::Dropped`] when the ring has no free credit.
    #[inline]
    pub fn try_push_no_wake(&mut self, item: T) -> Result<u64, PushError<T>> {
        if self.available_credits() == 0 {
            return match self.inner.policy {
                LinkPolicy::Reliable => Err(PushError::Full(item)),
                LinkPolicy::DropNewest => {
                    self.inner.dropped.0.fetch_add(1, Ordering::Relaxed);
                    Err(PushError::Dropped)
                }
            };
        }

        let seq = self.local_pub_seq;
        let slot_idx = (seq as usize) & self.inner.mask;
        // SAFETY: `available_credits() > 0` guarantees every consumer's `fseq` is strictly
        // greater than `seq - depth`, synchronized via `Acquire` in `read_min_fseq`. No reader
        // accesses `slots[slot_idx]` until `pub_seq` advances past `seq` with `Release`.
        unsafe {
            *self.inner.slots[slot_idx].get() = item;
        }
        let next_seq = seq + 1;
        self.local_pub_seq = next_seq;
        self.inner.pub_seq.0.store(next_seq, Ordering::Release);
        Ok(seq)
    }

    /// Wakes any consumer threads currently parked on this ring.
    #[inline]
    pub fn notify_consumers(&self) {
        // Dekker barrier: pairs with `TileWaker::arm` (`SeqCst`) so a newly published sequence
        // number is always visible before checking whether the consumer parked.
        fence(Ordering::SeqCst);
        for slot in &self.inner.consumer_wakers {
            if let Some(waker) = slot.get() {
                waker.wake_if_parked();
            }
        }
    }

    #[inline]
    fn read_min_fseq(&self) -> u64 {
        let mut min_seq = u64::MAX;
        for fseq in &self.inner.consumer_fseq {
            let v = fseq.0.load(Ordering::Acquire);
            if v < min_seq {
                min_seq = v;
            }
        }
        min_seq
    }
}

/// Consumer receive endpoint of a bounded SPSC or SPMC ring buffer.
///
/// Intentionally `!Clone`: each consumer owns a unique index in `consumer_fseq`.
pub struct LinkRx<T> {
    inner: Arc<RingInner<T>>,
    consumer_idx: usize,
    local_seq: u64,
}

impl<T> fmt::Debug for LinkRx<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinkRx")
            .field("name", &self.inner.name)
            .field("consumer_idx", &self.consumer_idx)
            .field("local_seq", &self.local_seq)
            .finish()
    }
}

impl<T: Copy + Send> LinkRx<T> {
    /// Returns the link name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.inner.name
    }

    /// Returns the ring capacity in slots.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.inner.depth
    }

    /// Returns the number of unread items currently visible to this consumer.
    #[inline]
    #[must_use]
    pub fn pending(&self) -> usize {
        let published = self.inner.pub_seq.0.load(Ordering::Acquire);
        published.saturating_sub(self.local_seq) as usize
    }

    /// Attaches a [`TileWaker`] so upstream publishes unpark the thread polling this receiver.
    pub fn attach_waker(&self, waker: Arc<TileWaker>) {
        let _ = self.inner.consumer_wakers[self.consumer_idx].set(waker);
    }

    /// Pops one item from the ring and advances this consumer's credit counter (`fseq`).
    #[inline]
    pub fn try_pop(&mut self) -> Option<T> {
        let published = self.inner.pub_seq.0.load(Ordering::Acquire);
        if self.local_seq >= published {
            return None;
        }
        let slot_idx = (self.local_seq as usize) & self.inner.mask;
        // SAFETY: `local_seq < published` (loaded with `Acquire`) guarantees the producer finished
        // writing `slots[slot_idx]` and will not reuse it until `consumer_fseq` advances past `local_seq`.
        let item = unsafe { *self.inner.slots[slot_idx].get() };
        self.local_seq += 1;
        self.inner.consumer_fseq[self.consumer_idx]
            .0
            .store(self.local_seq, Ordering::Release);
        Some(item)
    }

    /// Drains up to `out.len()` items in one batch and publishes `fseq` once at the end.
    #[inline]
    pub fn drain_batch(&mut self, out: &mut [T]) -> usize {
        let published = self.inner.pub_seq.0.load(Ordering::Acquire);
        let available = published.saturating_sub(self.local_seq) as usize;
        let count = available.min(out.len());
        if count == 0 {
            return 0;
        }

        let mask = self.inner.mask;
        let mut seq = self.local_seq;
        for dst in out.iter_mut().take(count) {
            let slot_idx = (seq as usize) & mask;
            // SAFETY: Every `seq < published` has been written and released by the producer, and
            // cannot be overwritten until `consumer_fseq` is updated below.
            *dst = unsafe { *self.inner.slots[slot_idx].get() };
            seq += 1;
        }

        self.local_seq = seq;
        self.inner.consumer_fseq[self.consumer_idx]
            .0
            .store(self.local_seq, Ordering::Release);
        count
    }

    /// Returns a lock-free telemetry snapshot for this ring.
    #[must_use]
    pub fn stats(&self) -> RingStats {
        let published = self.inner.pub_seq.0.load(Ordering::Acquire);
        let mut min_seq = u64::MAX;
        for fseq in &self.inner.consumer_fseq {
            let v = fseq.0.load(Ordering::Acquire);
            if v < min_seq {
                min_seq = v;
            }
        }
        RingStats {
            published,
            min_consumed: min_seq,
            depth_used: published.saturating_sub(min_seq),
            dropped: self.inner.dropped.0.load(Ordering::Relaxed),
        }
    }
}

/// Creates a bounded single-producer, single-consumer (SPSC) ring buffer.
///
/// # Errors
/// Returns [`TileError::InvalidCapacity`] if `depth < 2` or `depth` is not a power of two.
pub fn spsc_ring<T: Copy + Default + Send>(
    name: &str,
    depth: usize,
    policy: LinkPolicy,
) -> Result<(LinkTx<T>, LinkRx<T>), TileError> {
    let inner = RingInner::try_new(name, depth, policy, 1)?;
    let tx = LinkTx {
        inner: Arc::clone(&inner),
        local_pub_seq: 0,
        cached_min_fseq: 0,
    };
    let rx = LinkRx {
        inner,
        consumer_idx: 0,
        local_seq: 0,
    };
    Ok((tx, rx))
}

/// Creates a bounded single-producer, multi-consumer (SPMC) broadcast ring buffer.
///
/// Every consumer independently tracks its own `fseq` credit counter; the producer respects the
/// slowest consumer under [`LinkPolicy::Reliable`].
///
/// # Errors
/// Returns [`TileError::InvalidCapacity`] if `depth < 2` or not a power of two, or
/// [`TileError::NoConsumers`] if `consumers == 0`.
pub fn spmc_ring<T: Copy + Default + Send>(
    name: &str,
    depth: usize,
    policy: LinkPolicy,
    consumers: usize,
) -> Result<(LinkTx<T>, Vec<LinkRx<T>>), TileError> {
    let inner = RingInner::try_new(name, depth, policy, consumers)?;
    let tx = LinkTx {
        inner: Arc::clone(&inner),
        local_pub_seq: 0,
        cached_min_fseq: 0,
    };
    let rxs = (0..consumers)
        .map(|consumer_idx| LinkRx {
            inner: Arc::clone(&inner),
            consumer_idx,
            local_seq: 0,
        })
        .collect();
    Ok((tx, rxs))
}

/// Returns the pre-allocated memory footprint in bytes for a ring of `depth` items of type `T`.
#[must_use]
pub const fn ring_memory_bytes<T>(depth: usize) -> usize {
    depth.saturating_mul(std::mem::size_of::<T>())
}

const _: () = {
    const fn assert_send<T: Send>() {}
    assert_send::<LinkTx<crate::desc::FragDesc>>();
    assert_send::<LinkRx<crate::desc::FragDesc>>();
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spsc_reliable_enforces_credit_and_fifo_order() {
        let (mut tx, mut rx) = spsc_ring::<u64>("test", 4, LinkPolicy::Reliable).expect("valid ring");
        for i in 0..4 {
            assert_eq!(tx.try_push(i * 10), Ok(i));
        }
        assert_eq!(tx.try_push(99), Err(PushError::Full(99)));
        assert_eq!(rx.try_pop(), Some(0));
        assert_eq!(rx.try_pop(), Some(10));
        assert_eq!(tx.try_push(40), Ok(4));
        assert_eq!(tx.try_push(50), Ok(5));
        assert_eq!(tx.try_push(60), Err(PushError::Full(60)));

        let mut buf = [0u64; 8];
        let n = rx.drain_batch(&mut buf);
        assert_eq!(n, 4);
        assert_eq!(&buf[..n], &[20, 30, 40, 50]);
    }

    #[test]
    fn spsc_drop_newest_counts_drops_without_blocking() {
        let (mut tx, mut rx) = spsc_ring::<u32>("lossy", 2, LinkPolicy::DropNewest).expect("valid ring");
        assert_eq!(tx.try_push(1), Ok(0));
        assert_eq!(tx.try_push(2), Ok(1));
        assert_eq!(tx.try_push(3), Err(PushError::Dropped));
        assert_eq!(tx.try_push(4), Err(PushError::Dropped));
        assert_eq!(tx.stats().dropped, 2);
        assert_eq!(rx.try_pop(), Some(1));
        assert_eq!(rx.try_pop(), Some(2));
        assert_eq!(rx.try_pop(), None);
    }

    #[test]
    fn spmc_tracks_slowest_consumer_credit() {
        let (mut tx, mut rxs) = spmc_ring::<u32>("fanout", 2, LinkPolicy::Reliable, 2).expect("valid spmc");
        assert_eq!(tx.try_push(10), Ok(0));
        assert_eq!(tx.try_push(20), Ok(1));
        // Fast consumer drains both; slow consumer drains none.
        assert_eq!(rxs[0].try_pop(), Some(10));
        assert_eq!(rxs[0].try_pop(), Some(20));
        assert_eq!(tx.try_push(30), Err(PushError::Full(30)));
        // Once slow consumer drains one, producer regains 1 slot of credit.
        assert_eq!(rxs[1].try_pop(), Some(10));
        assert_eq!(tx.try_push(30), Ok(2));
    }
}
