//! Shared-pool virtual-clock timing-wheel mixer.
//!
//! The pool lives behind an `Arc<Mutex<_>>` and the sweep + wake timer run inline on the
//! consumer's `poll_next` — no dedicated thread, no cross-thread channel hand-off. The pool is a
//! flat `Vec` (see the internal `pool` module for why not a heap); the tradeoff for the dropped
//! thread isolation is holding the mutex across each sweep and mixing on the consumer task rather
//! than an isolated thread.

use std::{
    collections::VecDeque,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

use futures::{FutureExt, Stream, StreamExt};
use futures_timer::Delay;
use parking_lot::Mutex;

pub use crate::error::SenderError;
use crate::{
    config::MixerConfig,
    parked::ParkedSenders,
    pool::{self, Entry, PoissonParams, VirtualClock},
};

struct Pool<T> {
    entries: Vec<Entry<T>>,
    waker: Option<Waker>,
    /// Wakers for senders parked on the capacity bound — signalled by the receiver whenever a
    /// sweep releases items, when it observes closure, and on drop, and by a sender that gives
    /// back an unused reservation (its `Drop`, or a `start_send` that finds the channel closed).
    /// At most one per sender: a re-poll replaces its entry, and a sender that is dropped removes
    /// it.
    sender_wakers: ParkedSenders,
    /// Slots promised by a `poll_ready` that returned `Ready` and not yet used by a `start_send`.
    /// The capacity bound applies to `entries.len() + reserved`; a reservation is given back on
    /// the sender's `start_send` or `Drop`.
    reserved: usize,
    clock: VirtualClock,
}

impl<T> Pool<T> {
    /// Whether a further item can be accepted: buffered plus already-promised slots.
    fn has_free_slot(&self, capacity: usize) -> bool {
        self.entries.len() + self.reserved < capacity
    }
}

struct Shared<T> {
    pool: Arc<Mutex<Pool<T>>>,
    sender_count: Arc<AtomicUsize>,
    /// Next sender id to hand out; ids only need to be unique within the pool.
    next_sender_id: Arc<AtomicU64>,
    receiver_active: Arc<AtomicBool>,
    params: PoissonParams,
}

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Self {
            pool: self.pool.clone(),
            sender_count: self.sender_count.clone(),
            next_sender_id: self.next_sender_id.clone(),
            receiver_active: self.receiver_active.clone(),
            params: self.params,
        }
    }
}

fn wake<T>(pool: &mut Pool<T>) {
    if let Some(w) = pool.waker.take() {
        w.wake();
    }
}

/// Sender end of the shared-pool mixer.
pub struct Sender<T> {
    shared: Shared<T>,
    /// A capacity slot promised by this sender's last successful `poll_ready` and not yet used by
    /// `start_send`. Never carried over to a clone: a clone has not polled for readiness itself.
    reserved: bool,
    /// Identifies this sender's entry in `sender_wakers`; unique within the pool.
    id: u64,
    /// Whether this sender has an entry in `sender_wakers`, so `Drop` knows it must remove it.
    parked: bool,
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        self.shared.sender_count.fetch_add(1, Ordering::Relaxed);
        Self {
            shared: self.shared.clone(),
            reserved: false,
            id: self.shared.next_sender_id.fetch_add(1, Ordering::Relaxed),
            parked: false,
        }
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        // The receiver reads the count under the pool lock, which already orders it after every
        // push. `AcqRel` (paired with the receiver's `Acquire`) is kept so the count stays correct
        // on its own.
        let last_sender = self.shared.sender_count.fetch_sub(1, Ordering::AcqRel) == 1;
        if !last_sender && !self.reserved && !self.parked {
            return;
        }

        let mut pool = self.shared.pool.lock();
        if self.parked {
            pool.sender_wakers.unpark(self.id);
        }
        // A slot promised to this sender but never used must go back, or it would be lost for the
        // lifetime of the pool.
        if self.reserved {
            pool.reserved -= 1;
            pool.sender_wakers.wake_all();
        }
        if last_sender {
            // Last sender gone: wake the receiver so it can observe closure and drain.
            wake(&mut pool);
        }
    }
}

impl<T> Sender<T> {
    /// Push one item into the shared pool (never blocks beyond the brief lock).
    pub fn send(&self, item: T) -> Result<(), SenderError> {
        self.push(item, false)
    }

    /// Locked critical section shared between `Sink::start_send` and [`Sender::send`].
    ///
    /// With `reservation`, the slot taken by `Sink::poll_ready` is consumed instead of checked;
    /// the caller guarantees this sender holds one.
    fn push(&self, item: T, reservation: bool) -> Result<(), SenderError> {
        let mut pool = self.shared.pool.lock();
        // Check the flag *under the lock* so it orders against `Receiver::drop`, which sets it
        // while holding the same lock. An unlocked check would race: a receiver dropping between
        // the check and the push would leave the item in a pool nothing will ever sweep, yet
        // `send` would still return `Ok` and the caller would record a lost packet as delivered.
        if !self.shared.receiver_active.load(Ordering::Relaxed) {
            if reservation {
                pool.reserved -= 1;
                pool.sender_wakers.wake_all();
            }
            return Err(SenderError::Closed);
        }

        if reservation {
            // `entries.len() + reserved <= capacity` holds while the reservation is outstanding,
            // so the item still fits even with the pool at capacity.
            pool.reserved -= 1;
        } else if !pool.has_free_slot(self.shared.params.capacity()) {
            return Err(SenderError::Full);
        }

        let now = Instant::now();
        // Reborrow through the guard's `DerefMut` once, up front: splitting `pool.entries` and
        // `pool.clock` into two disjoint `&mut` requires a single concrete `&mut Pool<T>` — two
        // separate `&mut pool.field` expressions each re-invoke `DerefMut` on the guard itself and
        // the borrow checker can't see they're disjoint through that indirection.
        let pool: &mut Pool<T> = &mut pool;
        match pool::enqueue(&mut pool.entries, &mut pool.clock, &self.shared.params, now, now, item) {
            Ok(()) => {
                wake(pool);
                Ok(())
            }
            // Nothing entered the pool and no clock state advanced, so there is nothing to wake
            // the receiver for.
            Err(_) => Err(SenderError::Full),
        }
    }
}

impl<T> futures::sink::Sink<T> for Sender<T> {
    type Error = SenderError;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = self.get_mut();
        if !this.shared.receiver_active.load(Ordering::Relaxed) {
            return Poll::Ready(Err(SenderError::Closed));
        }

        let mut pool = this.shared.pool.lock();
        // Re-check under the lock: `Receiver::drop` clears the flag while holding it, so a
        // receiver dropped between the fast-path load above and this acquire is caught here —
        // `Closed` must win over `Pending`, or a sender would wait on a sweep that never runs.
        if !this.shared.receiver_active.load(Ordering::Relaxed) {
            return Poll::Ready(Err(SenderError::Closed));
        }

        // A slot is already promised to this sender and is what the next `start_send` will use;
        // checking again would park on the sender's own reservation.
        if this.reserved {
            // Defensive: `reserved` and `parked` are never both set (see below).
            if this.parked {
                pool.sender_wakers.unpark(this.id);
                this.parked = false;
            }
            return Poll::Ready(Ok(()));
        }

        if !pool.has_free_slot(this.shared.params.capacity()) {
            pool.sender_wakers.park(this.id, cx.waker());
            this.parked = true;
            return Poll::Pending;
        }

        // Defensive: an entry only exists while no slot is free, and every path that frees a slot
        // drains all entries. What matters here is clearing the flag, so `Drop` does not lock for
        // nothing.
        if this.parked {
            pool.sender_wakers.unpark(this.id);
            this.parked = false;
        }

        // Take the slot now: another sender can fill the pool before this one's `start_send`.
        pool.reserved += 1;
        this.reserved = true;

        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, item: T) -> Result<(), Self::Error> {
        let this = self.get_mut();
        let reserved = std::mem::replace(&mut this.reserved, false);
        this.push(item, reserved)
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }
}

/// Receiver end of the shared-pool mixer. Runs the sweep + adaptive timer inline.
pub struct Receiver<T> {
    shared: Shared<T>,
    timer: Delay,
    /// Items released by the last sweep, yielded one per `poll_next`.
    ready: VecDeque<T>,
    /// Reused scratch for `sweep` output.
    scratch: Vec<(Duration, T)>,
}

// `T: Unpin` is required so `poll_next` can `get_mut()` the receiver: its buffered fields
// (`VecDeque<T>`/`Vec<(_, T)>`) only implement `Unpin` when `T` does under the current toolchain.
// Removing it would need `unsafe` pin-projection, not worth it here.
impl<T: Unpin> Stream for Receiver<T> {
    type Item = T;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some(item) = this.ready.pop_front() {
                return Poll::Ready(Some(item));
            }

            let now = Instant::now();
            // Sweep outcome, decided under the lock and acted on after it drops.
            enum Next {
                Released,
                Closed,
                Sleep(Duration),
            }

            // Sweep under the lock, writing released items straight into the reused `scratch`
            // (a field disjoint from the pool guard). Draining `scratch` into `ready` and parking
            // the timer both happen *after* the guard drops, so senders never wait on that work.
            let next = {
                let mut pool = this.shared.pool.lock();
                // See the matching comment in `Sender::send`: split-borrowing `entries` and
                // `clock` needs one concrete `&mut Pool<T>`, not two separate derefs of the guard.
                let pool: &mut Pool<T> = &mut pool;

                // Read under the lock: whichever side takes it first decides. Every wake takes
                // `pool.waker`, so a last drop landing between an unlocked load and the
                // registration below could find none, and the stream would only end on the next
                // idle heartbeat. `Acquire` pairs with the sender's `AcqRel` decrement so observing
                // `0` guarantees every pushed entry is visible below.
                let no_senders = this.shared.sender_count.load(Ordering::Acquire) == 0;

                let earliest_v_release = pool::sweep(
                    &mut pool.entries,
                    &mut pool.clock,
                    &this.shared.params,
                    now,
                    &mut this.scratch,
                );

                #[cfg(all(feature = "telemetry", not(test)))]
                {
                    let len = pool.entries.len();
                    crate::metrics::METRIC_QUEUE_SIZE.set(len as f64);
                    crate::metrics::record_anonymity_set(len);
                }

                if !this.scratch.is_empty() {
                    // A release batch frees slots, so wake any sender parked on the capacity bound
                    // while the lock is still held. (A sender that gives back an unused
                    // reservation frees a slot too; that path wakes the parked senders itself.)
                    pool.sender_wakers.wake_all();
                    Next::Released
                } else if pool.entries.is_empty() && no_senders {
                    // Mark the channel closed under the lock, before waking, so a parked sender
                    // re-polled by the wake below observes `Closed` rather than parking again on a
                    // sweep that will never run.
                    this.shared.receiver_active.store(false, Ordering::Relaxed);
                    pool.sender_wakers.wake_all();
                    Next::Closed
                } else {
                    match pool.waker.as_mut() {
                        Some(w) => w.clone_from(cx.waker()),
                        None => pool.waker = Some(cx.waker().clone()),
                    }
                    Next::Sleep(pool::next_wake(earliest_v_release, &pool.clock, &this.shared.params))
                }
            };

            match next {
                Next::Released => {
                    for (delay, item) in this.scratch.drain(..) {
                        tracing::trace!(delay_ms = delay.as_millis() as u64, "mixer released packet");
                        #[cfg(all(feature = "telemetry", not(test)))]
                        {
                            crate::metrics::record_packet_delay(
                                delay.as_millis() as f64,
                                this.shared.params.metric_delay_window,
                            );
                            crate::metrics::record_window_miss(delay > this.shared.params.max_delay());
                        }
                        #[cfg(not(all(feature = "telemetry", not(test))))]
                        let _ = delay;
                        this.ready.push_back(item);
                    }
                    continue;
                }
                Next::Closed => {
                    return Poll::Ready(None);
                }
                Next::Sleep(sleep_for) => {
                    this.timer.reset(sleep_for);
                    match this.timer.poll_unpin(cx) {
                        Poll::Ready(()) => continue, // timer already elapsed; sweep again
                        Poll::Pending => return Poll::Pending,
                    }
                }
            }
        }
    }
}

impl<T: Unpin> Receiver<T> {
    /// Receive a single mixed item.
    pub async fn recv(&mut self) -> Option<T> {
        self.next().await
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        // Set the flag under the pool lock so it orders against `Sender::send`'s re-check: a
        // sender either sees the pool still open (and its push will be swept before this drop
        // completes) or sees `false` and returns `Closed` — never a silently orphaned push.
        let mut pool = self.shared.pool.lock();
        self.shared.receiver_active.store(false, Ordering::Relaxed);
        // Wake senders parked on capacity so they re-poll and observe `Closed`.
        pool.sender_wakers.wake_all();
    }
}

/// Instantiate a shared-pool timing-wheel mixing channel. No engine thread is spawned.
pub fn poisson_channel<T: Send>(cfg: MixerConfig) -> (Sender<T>, Receiver<T>) {
    let params = PoissonParams::from_mixer(&cfg);
    let shared = Shared {
        pool: Arc::new(Mutex::new(Pool {
            entries: Vec::with_capacity(params.capacity()),
            waker: None,
            sender_wakers: ParkedSenders::default(),
            reserved: 0,
            clock: VirtualClock::new(Instant::now()),
        })),
        sender_count: Arc::new(AtomicUsize::new(1)),
        // Id 0 is the first sender's.
        next_sender_id: Arc::new(AtomicU64::new(1)),
        receiver_active: Arc::new(AtomicBool::new(true)),
        params,
    };
    (
        Sender {
            shared: shared.clone(),
            reserved: false,
            id: 0,
            parked: false,
        },
        Receiver {
            shared,
            timer: Delay::new(pool::IDLE_HEARTBEAT),
            ready: VecDeque::new(),
            scratch: Vec::new(),
        },
    )
}

#[cfg(test)]
mod tests {
    use anyhow::Context;
    use futures::{SinkExt, StreamExt, task::Context as TaskContext};
    use tokio::time::timeout;

    use super::*;
    use crate::{
        config::{MixerType, PoissonConfig},
        parked::testing::counting_waker,
    };

    const CAP: Duration = Duration::from_millis(crate::config::HOPR_MIXER_DEFAULT_MAX_DELAY_IN_MS);
    const LEEWAY: Duration = Duration::from_millis(500);

    /// A Poisson config bounded to `capacity` pool entries, for the backpressure tests.
    fn cfg_with_capacity(capacity: usize) -> MixerConfig {
        MixerConfig {
            capacity,
            mixer_type: MixerType::Poisson(PoissonConfig::default()),
        }
    }

    #[tokio::test]
    async fn should_pass_an_element() -> anyhow::Result<()> {
        let (tx, mut rx) = poisson_channel(MixerConfig::default());
        tx.send(1)?;
        assert_eq!(timeout(CAP + LEEWAY, rx.recv()).await?, Some(1));
        Ok(())
    }

    #[tokio::test]
    async fn should_deliver_all_and_close() -> anyhow::Result<()> {
        const N: u32 = 2000;
        let (tx, mut rx) = poisson_channel::<u32>(MixerConfig::default());
        for i in 0..N {
            tx.send(i)?;
        }
        drop(tx);

        let mut got = Vec::with_capacity(N as usize);
        while let Some(item) = timeout(CAP + LEEWAY, rx.next()).await? {
            got.push(item);
        }
        got.sort_unstable();
        assert_eq!(
            got,
            (0..N).collect::<Vec<_>>(),
            "all items delivered exactly once before close"
        );
        Ok(())
    }

    #[tokio::test]
    async fn should_mix_under_load() -> anyhow::Result<()> {
        const N: usize = 3000;
        let cfg = MixerConfig::new_poisson(Duration::from_millis(50), 0.01);
        let (tx, mut rx) = poisson_channel::<(u32, Instant)>(cfg);

        let recv = tokio::spawn(async move {
            let mut delays = Vec::with_capacity(N);
            let mut max_seq: i64 = -1;
            let mut ooo = 0usize;
            while let Some((seq, sent)) = rx.next().await {
                delays.push(sent.elapsed().as_secs_f64() * 1000.0);
                if (seq as i64) < max_seq {
                    ooo += 1;
                }
                max_seq = max_seq.max(seq as i64);
            }
            (delays, ooo)
        });
        for seq in 0..N as u32 {
            tx.send((seq, Instant::now()))?;
        }
        drop(tx);

        let (delays, ooo) = tokio::time::timeout(Duration::from_secs(10), recv).await??;
        assert_eq!(delays.len(), N);
        let mean = delays.iter().sum::<f64>() / N as f64;
        assert!(mean > 3.0, "packets must be genuinely held (mean {mean:.2} ms)");
        assert!(ooo as f64 / N as f64 > 0.10, "output must be substantially mixed");
        Ok(())
    }

    #[tokio::test]
    async fn send_should_fail_after_receiver_dropped() -> anyhow::Result<()> {
        let (tx, rx) = poisson_channel::<u32>(MixerConfig::default());
        drop(rx);

        // `Receiver::drop` flips the flag under the pool lock, so this re-checks authoritatively.
        let result = tx.send(1);
        assert!(
            matches!(result, Err(SenderError::Closed)),
            "send after receiver drop should return Closed, got {result:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn should_stay_open_until_last_sender_clone_drops() -> anyhow::Result<()> {
        // Exercises the `sender_count` AcqRel/Acquire handshake: the channel must stay open while
        // any clone lives and close (yield `None`) only once the last one drops.
        let (tx_a, mut rx) = poisson_channel::<u32>(MixerConfig::default());
        let tx_b = tx_a.clone();

        tx_a.send(1)?;
        tx_b.send(2)?;
        drop(tx_a);
        drop(tx_b);

        let mut got = vec![
            timeout(CAP + LEEWAY, rx.next()).await?.expect("first item"),
            timeout(CAP + LEEWAY, rx.next()).await?.expect("second item"),
        ];
        got.sort_unstable();
        assert_eq!(got, vec![1, 2]);
        assert!(
            rx.next().await.is_none(),
            "channel should close only after both sender clones drop"
        );
        Ok(())
    }

    #[tokio::test]
    async fn passthrough_should_preserve_order() -> anyhow::Result<()> {
        const ITERATIONS: usize = 32;
        let (tx, rx) = poisson_channel(MixerConfig::new_poisson(Duration::ZERO, 0.01));

        let input = (0..ITERATIONS as u32).collect::<Vec<_>>();
        for i in input.iter() {
            tx.send(*i)?;
            tokio::time::sleep(Duration::from_micros(50)).await;
        }

        let output = timeout(2 * CAP + LEEWAY, rx.take(ITERATIONS).collect::<Vec<_>>()).await?;
        assert_eq!(input, output, "pass-through must preserve FIFO order");
        Ok(())
    }

    #[tokio::test]
    async fn sender_should_deliver_through_the_sink_api() -> anyhow::Result<()> {
        // The transport wires the sender as a `Sink`, so exercise that path (not just the
        // inherent `send`): `SinkExt::send` drives poll_ready -> start_send -> poll_flush.
        let (mut tx, mut rx) = poisson_channel::<u32>(MixerConfig::default());
        SinkExt::send(&mut tx, 7).await?;
        assert_eq!(timeout(CAP + LEEWAY, rx.recv()).await?, Some(7));
        Ok(())
    }

    #[tokio::test]
    async fn closing_a_sender_sink_should_preserve_queued_items_and_other_senders() -> anyhow::Result<()> {
        let (mut tx, rx) = poisson_channel(MixerConfig::new_poisson(Duration::ZERO, 0.01));
        let other = tx.clone();
        tx.send(1u32)?;
        SinkExt::close(&mut tx).await?;
        drop(tx);
        other.send(2u32)?;
        drop(other);

        let received = timeout(CAP + LEEWAY, rx.collect::<Vec<_>>()).await?;
        assert_eq!(received, vec![1, 2]);
        Ok(())
    }

    #[tokio::test]
    async fn send_should_return_full_when_the_pool_is_at_capacity() -> anyhow::Result<()> {
        const CAPACITY: usize = 3;
        // The receiver is never polled here, so no sweep can free a slot.
        let (tx, _rx) = poisson_channel::<u32>(cfg_with_capacity(CAPACITY));
        for item in 0..CAPACITY as u32 {
            tx.send(item)?;
        }

        let result = tx.send(CAPACITY as u32);
        assert!(
            matches!(result, Err(SenderError::Full)),
            "send should return Full once the pool holds capacity items, got {result:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn sink_send_should_park_until_a_release_frees_a_slot() -> anyhow::Result<()> {
        const CAPACITY: usize = 5;
        let (tx, mut rx) = poisson_channel::<u32>(cfg_with_capacity(CAPACITY));
        for item in 0..CAPACITY as u32 {
            tx.send(item)?;
        }

        let mut blocked_tx = tx.clone();
        let blocked = tokio::spawn(async move { SinkExt::send(&mut blocked_tx, 99).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !blocked.is_finished(),
            "a send at capacity must not complete before a slot frees"
        );

        let released = timeout(CAP + LEEWAY, rx.recv()).await?;
        assert!(released.is_some(), "the receiver should release a buffered item");

        let sent = timeout(Duration::from_millis(200), blocked)
            .await
            .context("the parked send should complete once a slot frees")?
            .context("the blocked send task should not panic")?;
        assert!(sent.is_ok(), "the parked send should complete with Ok, got {sent:?}");
        Ok(())
    }

    /// A `poll_ready` that returned `Ready` must keep its slot until `start_send`, even when
    /// another sender tries to take it in between (#8802).
    #[tokio::test]
    async fn poll_ready_should_reserve_the_slot_it_promises_to_start_send() -> anyhow::Result<()> {
        // The receiver is never polled, so no sweep can free a slot.
        let (mut tx_a, _rx) = poisson_channel::<u32>(cfg_with_capacity(2));
        tx_a.send(0)?; // one of the two slots is taken

        let tx_b = tx_a.clone();
        futures::future::poll_fn(|cx| tx_a.poll_ready_unpin(cx)).await?;

        assert!(
            matches!(tx_b.send(1), Err(SenderError::Full)),
            "another sender must not take the slot a ready poll_ready promised"
        );
        tx_a.start_send_unpin(2)
            .context("the slot promised by poll_ready must still be free in start_send")?;
        Ok(())
    }

    /// A sender dropped between `poll_ready` and `start_send` must hand its slot back: nothing
    /// else releases a reservation, so a leaked one would shrink the capacity for the lifetime of
    /// the pool.
    #[tokio::test]
    async fn dropping_a_sender_should_release_its_reserved_slot() -> anyhow::Result<()> {
        let (mut tx_a, _rx) = poisson_channel::<u32>(cfg_with_capacity(1));
        futures::future::poll_fn(|cx| tx_a.poll_ready_unpin(cx)).await?;

        let mut tx_b = tx_a.clone();
        let parked = timeout(
            Duration::from_millis(30),
            futures::future::poll_fn(|cx| tx_b.poll_ready_unpin(cx)),
        )
        .await;
        assert!(
            parked.is_err(),
            "the whole capacity is reserved, so a second sender must park"
        );

        drop(tx_a);
        timeout(
            Duration::from_millis(200),
            futures::future::poll_fn(|cx| tx_b.poll_ready_unpin(cx)),
        )
        .await
        .context("dropping a sender must release its reservation")??;
        Ok(())
    }

    #[tokio::test]
    async fn dropping_the_last_sender_should_wake_a_parked_receiver() -> anyhow::Result<()> {
        const CAPACITY: usize = 4;
        let (tx, mut rx) = poisson_channel::<u32>(cfg_with_capacity(CAPACITY));
        let other = tx.clone();

        let (counter, waker) = counting_waker();
        let mut cx = TaskContext::from_waker(&waker);
        assert!(
            rx.poll_next_unpin(&mut cx).is_pending(),
            "an empty channel with live senders must park the receiver"
        );

        // Assert on the registration, not the wake count: the idle-heartbeat timer also holds this
        // waker and may fire it at any time. Only a push or the last sender's `Drop` takes
        // `pool.waker`. The `is_none()` check below pins this engine's take-on-wake (`wake()`
        // takes `pool.waker`), which keeps the test independent of the heartbeat timer.
        drop(other);
        assert!(
            rx.shared.pool.lock().waker.is_some(),
            "dropping a non-last sender must leave the receiver's waker registered"
        );
        assert!(
            rx.poll_next_unpin(&mut cx).is_pending(),
            "the channel must stay open while a sender lives"
        );

        drop(tx);
        assert!(
            rx.shared.pool.lock().waker.is_none(),
            "dropping the last sender must take the receiver's waker"
        );
        assert!(
            counter.count() > 0,
            "dropping the last sender must wake the parked receiver"
        );
        assert!(
            matches!(rx.poll_next_unpin(&mut cx), Poll::Ready(None)),
            "the woken receiver must observe the closure"
        );
        Ok(())
    }

    #[tokio::test]
    async fn sending_after_the_receiver_dropped_should_return_closed_and_give_back_the_reservation()
    -> anyhow::Result<()> {
        const CAPACITY: usize = 4;
        let (mut tx, rx) = poisson_channel::<u32>(cfg_with_capacity(CAPACITY));
        let (_counter, waker) = counting_waker();
        let mut cx = TaskContext::from_waker(&waker);

        assert!(
            tx.poll_ready_unpin(&mut cx).is_ready(),
            "a channel with free slots must be ready"
        );
        assert_eq!(tx.shared.pool.lock().reserved, 1, "a ready poll must reserve a slot");

        drop(rx);

        let result = tx.start_send_unpin(1);
        assert!(
            matches!(result, Err(SenderError::Closed)),
            "start_send after the receiver dropped should return Closed, got {result:?}"
        );
        assert_eq!(tx.shared.pool.lock().reserved, 0, "the reservation must be given back");

        let result = tx.send(2);
        assert!(
            matches!(result, Err(SenderError::Closed)),
            "send after the receiver dropped should return Closed, got {result:?}"
        );
        assert_eq!(tx.shared.pool.lock().reserved, 0);
        Ok(())
    }

    #[tokio::test]
    async fn repolling_a_full_sender_should_keep_one_parked_waker() -> anyhow::Result<()> {
        const CAPACITY: usize = 2;
        // The receiver is never polled, so nothing frees a slot.
        let (mut tx, _rx) = poisson_channel::<u32>(cfg_with_capacity(CAPACITY));
        for item in 0..CAPACITY as u32 {
            tx.send(item)?;
        }

        let (_counter, waker) = counting_waker();
        let mut cx = TaskContext::from_waker(&waker);
        for _ in 0..5 {
            assert!(
                tx.poll_ready_unpin(&mut cx).is_pending(),
                "a full channel must park the sender"
            );
        }
        assert_eq!(
            tx.shared.pool.lock().sender_wakers.len(),
            1,
            "one sender must hold at most one parked waker"
        );
        Ok(())
    }

    #[tokio::test]
    async fn dropping_parked_senders_should_remove_their_wakers() -> anyhow::Result<()> {
        const CAPACITY: usize = 2;
        let (tx, mut rx) = poisson_channel::<u32>(MixerConfig {
            capacity: CAPACITY,
            mixer_type: MixerType::Poisson(PoissonConfig::default()),
        });
        for item in 0..CAPACITY as u32 {
            tx.send(item)?;
        }

        let mut parked = Vec::new();
        for _ in 0..3 {
            let mut sender = tx.clone();
            let (counter, waker) = counting_waker();
            assert!(
                sender
                    .poll_ready_unpin(&mut TaskContext::from_waker(&waker))
                    .is_pending(),
                "a full channel must park the sender"
            );
            parked.push((sender, counter));
        }
        assert_eq!(
            tx.shared.pool.lock().sender_wakers.len(),
            3,
            "every distinct sender parks once"
        );

        let (survivor, survivor_counter) = parked.remove(2);
        let dropped_counters = parked.iter().map(|(_, counter)| counter.clone()).collect::<Vec<_>>();
        drop(parked);
        assert_eq!(
            tx.shared.pool.lock().sender_wakers.len(),
            1,
            "dropped senders must remove their wakers"
        );

        timeout(CAP + LEEWAY, rx.recv())
            .await
            .context("the receiver should release an item")?
            .context("the channel should still be open")?;

        assert_eq!(
            survivor_counter.count(),
            1,
            "a release must wake the remaining parked sender"
        );
        assert!(
            dropped_counters.iter().all(|counter| counter.count() == 0),
            "dropped senders must not be woken"
        );
        assert_eq!(
            tx.shared.pool.lock().sender_wakers.len(),
            0,
            "a release drains the parked wakers"
        );
        drop(survivor);
        Ok(())
    }

    /// The production pattern: many short-lived sender clones, each timing out on a full channel.
    #[tokio::test]
    async fn timed_out_sends_on_a_full_channel_should_not_leave_parked_wakers() -> anyhow::Result<()> {
        const CAPACITY: usize = 2;
        const ITEMS: u32 = 64;
        const CONCURRENCY: usize = 8;
        // The receiver is never polled, so nothing frees a slot.
        let (tx, _rx) = poisson_channel::<u32>(cfg_with_capacity(CAPACITY));
        for item in 0..CAPACITY as u32 {
            tx.send(item)?;
        }

        let timed_out = Arc::new(AtomicUsize::new(0));
        futures::stream::iter(0..ITEMS)
            .for_each_concurrent(CONCURRENCY, |item| {
                let mut sender = tx.clone();
                let timed_out = timed_out.clone();
                async move {
                    if timeout(Duration::from_millis(2), SinkExt::send(&mut sender, item))
                        .await
                        .is_err()
                    {
                        timed_out.fetch_add(1, Ordering::SeqCst);
                    }
                }
            })
            .await;

        assert_eq!(
            timed_out.load(Ordering::SeqCst),
            ITEMS as usize,
            "every send must time out on a full channel"
        );
        assert_eq!(
            tx.shared.pool.lock().sender_wakers.len(),
            0,
            "no sender is left, so no waker may be parked"
        );
        Ok(())
    }

    #[tokio::test]
    async fn dropping_the_receiver_should_wake_a_sender_parked_at_capacity() -> anyhow::Result<()> {
        const CAPACITY: usize = 1;
        let (tx, rx) = poisson_channel::<u32>(cfg_with_capacity(CAPACITY));
        tx.send(1)?;

        let mut blocked_tx = tx.clone();
        let blocked = tokio::spawn(async move { SinkExt::send(&mut blocked_tx, 2).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !blocked.is_finished(),
            "a send at capacity must park while the receiver lives"
        );

        drop(rx);

        let result = timeout(Duration::from_millis(200), blocked)
            .await
            .context("dropping the receiver should wake the parked sender")?
            .context("the blocked send task should not panic")?;
        assert!(
            matches!(result, Err(SenderError::Closed)),
            "the parked send should wake into Closed once the receiver drops, got {result:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn sink_send_should_report_closed_when_the_receiver_is_gone_at_capacity() -> anyhow::Result<()> {
        const CAPACITY: usize = 2;
        let (mut tx, rx) = poisson_channel::<u32>(cfg_with_capacity(CAPACITY));
        tx.send(1)?;
        tx.send(2)?;
        drop(rx);

        let result = SinkExt::send(&mut tx, 3).await;
        assert!(
            matches!(result, Err(SenderError::Closed)),
            "Closed should take precedence over Full, got {result:?}"
        );
        Ok(())
    }
}
