use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    future::poll_fn,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Poll, Waker},
    time::Duration,
    vec::Vec,
};

use futures::{FutureExt, Stream, StreamExt};
use futures_timer::Delay;
use parking_lot::Mutex;
use tracing::trace;

pub use crate::error::SenderError;
#[cfg(all(feature = "telemetry", not(test)))]
use crate::metrics::METRIC_QUEUE_SIZE;
use crate::{
    config::{MixerConfig, UniformConfig},
    data::DelayedData,
};

/// Mixing and delaying channel using random delay function.
///
/// Mixing is performed by assigning random delays to the ingress timestamp of data,
/// then storing the values inside a binary heap with reversed ordering (max heap).
/// This effectively creates a min heap behavior, which is required to ensure that
/// data is released in order of their delay expiration.
///
/// When data arrives:
/// 1. A random delay is assigned
/// 2. Data is stored in the heap with its release timestamp
/// 3. The heap maintains ordering so items with earliest release time are at the top
///
/// This channel is bounded by `capacity` in the configuration. When the heap's items plus the
/// slots reserved by senders (see below) reach `capacity`, `poll_ready` returns `Pending` and
/// registers a sender waker, so the sender is notified once a slot frees: the receiver pops an
/// item, or a sender gives back an unused reservation.
///
/// A `poll_ready` that returns `Ready` reserves the slot, so the `start_send` that follows it
/// cannot fail with [`SenderError::Full`] because a concurrent sender used the slot first.
///
/// The timer used by the receiver to wait for the next release deadline is **not** stored
/// behind this mutex — it lives on the [`Receiver`] itself. Keeping it out of the shared
/// state is what lets the receiver poll the timer without blocking senders.
struct Channel<T> {
    /// Buffer holding the data with a timestamp ordering to ensure the min heap behavior.
    buffer: BinaryHeap<Reverse<DelayedData<T>>>,
    /// Waker for the receiver — signalled by `push_item` when a new item is added.
    waker: Option<std::task::Waker>,
    /// Wakers for senders blocked by capacity — signalled by the receiver after a pop and on drop,
    /// and by a sender that gives back an unused reservation (its `Drop`, or a `start_send` that
    /// finds the channel closed).
    sender_wakers: Vec<Waker>,
    /// Hard bound: senders block (poll_ready → Pending) when the buffered items plus the reserved
    /// slots reach this size.
    capacity: usize,
    /// Slots promised by a `poll_ready` that returned `Ready` and not yet used by a `start_send`.
    /// The bound applies to `buffer.len() + reserved`; a reservation is given back on the
    /// sender's `start_send` or `Drop`.
    reserved: usize,
    uniform: UniformConfig,
    // Read only by the telemetry path, so it is dead in non-telemetry / test builds.
    #[allow(dead_code)]
    metric_delay_window: u64,
}

impl<T> Channel<T> {
    /// Wake all senders blocked on capacity and clear the waker list.
    /// Safe to call with an empty list — it is a no-op.
    fn wake_sender_wakers(&mut self) {
        for waker in &self.sender_wakers {
            waker.wake_by_ref();
        }
        self.sender_wakers.clear();
    }

    /// Whether a further item can be accepted: buffered plus already-promised slots.
    fn has_free_slot(&self) -> bool {
        self.buffer.len() + self.reserved < self.capacity
    }
}

/// Channel with sender and receiver counters allowing closure tracking.
struct TrackedChannel<T> {
    channel: Arc<Mutex<Channel<T>>>,
    sender_count: Arc<AtomicUsize>,
    receiver_active: Arc<AtomicBool>,
}

impl<T> Clone for TrackedChannel<T> {
    fn clone(&self) -> Self {
        Self {
            channel: self.channel.clone(),
            sender_count: self.sender_count.clone(),
            receiver_active: self.receiver_active.clone(),
        }
    }
}

/// Sender object interacting with the mixing channel.
pub struct Sender<T> {
    channel: TrackedChannel<T>,
    /// A capacity slot promised by this sender's last successful `poll_ready` and not yet used by
    /// `start_send`. Never carried over to a clone: a clone has not polled for readiness itself.
    reserved: bool,
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        let channel = self.channel.clone();
        channel.sender_count.fetch_add(1, Ordering::Relaxed);

        Sender {
            channel,
            reserved: false,
        }
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        let last_sender = self.channel.sender_count.fetch_sub(1, Ordering::Relaxed) == 1;
        if !last_sender && !self.reserved {
            return;
        }

        let mut channel = self.channel.channel.lock();
        if last_sender && !self.channel.receiver_active.load(Ordering::Relaxed) {
            channel.waker = None;
        }
        // A slot promised to this sender but never used must go back, or it would be lost for the
        // lifetime of the channel.
        if self.reserved {
            channel.reserved -= 1;
            channel.wake_sender_wakers();
        }
    }
}

impl<T> Sender<T> {
    /// Send one item to the mixing channel.
    ///
    /// Fails with [`SenderError::Full`] when no slot is free. A slot reserved by this sender's own
    /// `Sink::poll_ready` still counts against the bound; use `Sink::start_send` to consume it.
    pub fn send(&self, item: T) -> Result<(), SenderError> {
        self.push_item(item, false)
    }

    /// Locked critical section shared between `Sink::start_send` and [`Sender::send`].
    ///
    /// With `reservation`, the slot taken by `Sink::poll_ready` is consumed instead of checked;
    /// the caller guarantees this sender holds one.
    #[tracing::instrument(level = "trace", skip(self, item))]
    fn push_item(&self, item: T, reservation: bool) -> Result<(), SenderError> {
        if !self.channel.receiver_active.load(Ordering::Relaxed) {
            if reservation {
                let mut channel = self.channel.channel.lock();
                channel.reserved -= 1;
                channel.wake_sender_wakers();
            }
            return Err(SenderError::Closed);
        }

        let mut channel = self.channel.channel.lock();

        let random_delay = channel.uniform.random_delay();

        if reservation {
            // `buffer.len() + reserved <= capacity` holds while the reservation is outstanding,
            // so the buffered item fits even at full capacity.
            channel.reserved -= 1;
        } else if !channel.has_free_slot() {
            trace!("buffer at capacity — cannot push");
            return Err(SenderError::Full);
        }

        trace!(delay_in_ms = random_delay.as_millis(), "generated mixer delay",);

        let delayed_data: DelayedData<T> = (std::time::Instant::now() + random_delay, item).into();
        channel.buffer.push(Reverse(delayed_data));

        if let Some(waker) = channel.waker.as_ref() {
            waker.wake_by_ref();
        }

        #[cfg(all(feature = "telemetry", not(test)))]
        {
            METRIC_QUEUE_SIZE.increment(1.0f64);
            crate::metrics::record_packet_delay(random_delay.as_millis() as f64, channel.metric_delay_window);
        }

        Ok(())
    }
}

impl<T> futures::sink::Sink<T> for Sender<T> {
    type Error = SenderError;

    fn poll_ready(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = self.get_mut();
        if !this.channel.receiver_active.load(Ordering::Relaxed) {
            return Poll::Ready(Err(SenderError::Closed));
        }

        let mut channel = this.channel.channel.lock();

        // Re-check under lock: receiver may have been dropped between the
        // fast-path read above and the lock acquisition.
        if !this.channel.receiver_active.load(Ordering::Relaxed) {
            return Poll::Ready(Err(SenderError::Closed));
        }

        // A slot is already promised to this sender and is what the next `start_send` will use;
        // checking again would park on the sender's own reservation.
        if this.reserved {
            return Poll::Ready(Ok(()));
        }

        if !channel.has_free_slot() {
            channel.sender_wakers.push(cx.waker().clone());
            return Poll::Pending;
        }

        // Take the slot now: another sender can fill the buffer before this one's `start_send`.
        channel.reserved += 1;
        this.reserved = true;

        Poll::Ready(Ok(()))
    }

    fn start_send(self: std::pin::Pin<&mut Self>, item: T) -> Result<(), Self::Error> {
        let this = self.get_mut();
        let reserved = std::mem::replace(&mut this.reserved, false);
        this.push_item(item, reserved)
    }

    fn poll_flush(self: std::pin::Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: std::pin::Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> Poll<Result<(), Self::Error>> {
        // The channel can only be closed by the receiver. The sender can be dropped at any point.
        Poll::Ready(Ok(()))
    }
}

/// Receiver object interacting with the mixer channel.
///
/// The receiver receives already mixed elements without any knowledge of
/// the original order.
///
/// The release-deadline timer lives on the receiver itself (not behind the shared
/// mutex). Senders therefore never wait on this timer's poll — a sender can push into
/// the buffer while the receiver is parked on the timer.
pub struct Receiver<T> {
    channel: TrackedChannel<T>,
    timer: Delay,
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        self.channel.receiver_active.store(false, Ordering::Relaxed);
        // Wake blocked senders so they observe the closed channel on their next poll.
        let mut channel = self.channel.channel.lock();
        channel.wake_sender_wakers();
    }
}

impl<T> Stream for Receiver<T> {
    type Item = T;

    #[tracing::instrument(level = "trace", skip(self, cx))]
    fn poll_next(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Option<Self::Item>> {
        let now = std::time::Instant::now();
        let no_senders = self.channel.sender_count.load(Ordering::Relaxed) == 0;

        // Phase 1: under lock, try to pop a due item; otherwise register the waker and
        // capture the duration to sleep. Drop the lock before touching the timer.
        //
        // When all senders have dropped (`no_senders`), we must still drain any items
        // remaining in the buffer before terminating the stream — returning `None`
        // with pending items in flight would silently discard packets the senders
        // enqueued before closing.
        let sleep_for = {
            let mut channel = self.channel.channel.lock();

            if channel.buffer.peek().map(|x| x.0.release_at < now).unwrap_or(false) {
                let data = channel
                    .buffer
                    .pop()
                    .expect("value must be present during the same locked access")
                    .0
                    .item;

                trace!(from = "direct", "yield item");

                #[cfg(all(feature = "telemetry", not(test)))]
                METRIC_QUEUE_SIZE.decrement(1.0f64);

                // Wake any blocked senders now that a slot is free.
                channel.wake_sender_wakers();

                return Poll::Ready(Some(data));
            }

            // Buffer is either empty or every item is still in the future.
            if channel.buffer.is_empty() && no_senders {
                // Nothing left to deliver and nobody is going to enqueue more.
                drop(channel);
                self.channel.receiver_active.store(false, Ordering::Relaxed);
                return Poll::Ready(None);
            }

            match channel.waker.as_mut() {
                Some(existing) => existing.clone_from(cx.waker()),
                None => channel.waker = Some(cx.waker().clone()),
            }

            match channel.buffer.peek() {
                Some(next) => next.0.release_at.duration_since(now),
                None => {
                    // Senders still alive (else we would have returned `None` above) —
                    // wait for one of them to push.
                    trace!(from = "direct", "pending (empty buffer)");
                    return Poll::Pending;
                }
            }
        };

        // Phase 2: poll the timer WITHOUT holding the mutex so senders can keep pushing.
        let this = self.get_mut();
        trace!("resetting the timer");
        this.timer.reset(sleep_for);
        futures::ready!(this.timer.poll_unpin(cx));

        // Phase 3: timer fired. Re-take the lock. Because there is only one receiver,
        // the item at the top is still present; senders can only have added more.
        // A newly-pushed item with an earlier deadline is also safe to pop — it merely
        // yields in a different order than originally expected, which is consistent
        // with the mixer's design of not preserving input order.
        let mut channel = this.channel.channel.lock();
        match channel.buffer.pop() {
            Some(entry) => {
                trace!(from = "timer", "yield item");

                #[cfg(all(feature = "telemetry", not(test)))]
                METRIC_QUEUE_SIZE.decrement(1.0f64);

                channel.wake_sender_wakers();

                Poll::Ready(Some(entry.0.item))
            }
            None => {
                trace!(from = "timer", "buffer drained before we re-acquired the lock");
                Poll::Pending
            }
        }
    }
}

impl<T> Receiver<T> {
    /// Receive a single delayed mixed item.
    pub async fn recv(&mut self) -> Option<T> {
        poll_fn(|cx| self.poll_next_unpin(cx)).await
    }
}

/// Instantiate a mixing channel and return the sender and receiver end of the channel.
pub fn channel<T>(cfg: MixerConfig) -> (Sender<T>, Receiver<T>) {
    #[cfg(all(feature = "telemetry", not(test)))]
    {
        // Initialize the lazy statics here
        lazy_static::initialize(&METRIC_QUEUE_SIZE);
        lazy_static::initialize(&crate::metrics::METRIC_MIXER_AVERAGE_DELAY);
        lazy_static::initialize(&crate::metrics::METRIC_MIXER_PACKET_DELAY);
    }

    let mut buffer = BinaryHeap::new();
    buffer.reserve(cfg.capacity);
    let uniform = cfg.uniform_config();
    let metric_delay_window = cfg.metric_delay_window();

    let channel = TrackedChannel {
        channel: Arc::new(Mutex::new(Channel::<T> {
            buffer,
            waker: None,
            sender_wakers: Vec::new(),
            capacity: cfg.capacity,
            reserved: 0,
            uniform,
            metric_delay_window,
        })),
        sender_count: Arc::new(AtomicUsize::new(1)),
        receiver_active: Arc::new(AtomicBool::new(true)),
    };
    (
        Sender {
            channel: channel.clone(),
            reserved: false,
        },
        Receiver {
            channel,
            timer: Delay::new(Duration::from_secs(0)),
        },
    )
}

#[cfg(test)]
mod tests {
    use anyhow::Context;
    use futures::{SinkExt, StreamExt};
    use tokio::time::timeout;

    use super::*;
    const PROCESSING_LEEWAY: Duration = Duration::from_millis(250);
    const MAXIMUM_SINGLE_DELAY_DURATION: Duration = Duration::from_millis(
        crate::config::HOPR_MIXER_MINIMUM_DEFAULT_DELAY_IN_MS + crate::config::HOPR_MIXER_DEFAULT_DELAY_RANGE_IN_MS,
    );

    /// Uniform config with the crate's default delay span (0–20 ms).
    fn uniform_default() -> MixerConfig {
        MixerConfig::new_uniform(
            Duration::from_millis(crate::config::HOPR_MIXER_MINIMUM_DEFAULT_DELAY_IN_MS),
            Duration::from_millis(crate::config::HOPR_MIXER_DEFAULT_DELAY_RANGE_IN_MS),
        )
    }

    #[tokio::test]
    async fn mixer_channel_should_pass_an_element() -> anyhow::Result<()> {
        let (tx, mut rx) = channel(uniform_default());
        tx.send(1)?;
        assert_eq!(rx.recv().await, Some(1));

        Ok(())
    }

    #[tokio::test]
    async fn mixer_channel_should_introduce_random_delay() -> anyhow::Result<()> {
        let start = std::time::SystemTime::now();

        let (tx, mut rx) = channel(uniform_default());
        tx.send(1)?;
        assert_eq!(rx.recv().await, Some(1));

        let elapsed = start.elapsed()?;

        assert!(elapsed < MAXIMUM_SINGLE_DELAY_DURATION + PROCESSING_LEEWAY);
        assert!(elapsed > Duration::from_millis(crate::config::HOPR_MIXER_MINIMUM_DEFAULT_DELAY_IN_MS));
        Ok(())
    }

    #[tokio::test]
    // #[tracing_test::traced_test]
    async fn mixer_channel_should_batch_on_sending_emulating_concurrency() -> anyhow::Result<()> {
        const ITERATIONS: usize = 10;

        let (tx, mut rx) = channel(uniform_default());

        let start = std::time::SystemTime::now();

        for i in 0..ITERATIONS {
            tx.send(i)?;
        }
        for _ in 0..ITERATIONS {
            let data = timeout(MAXIMUM_SINGLE_DELAY_DURATION, rx.next()).await?;
            assert!(data.is_some());
        }

        let elapsed = start.elapsed()?;

        assert!(elapsed < MAXIMUM_SINGLE_DELAY_DURATION + PROCESSING_LEEWAY);
        assert!(elapsed > Duration::from_millis(crate::config::HOPR_MIXER_MINIMUM_DEFAULT_DELAY_IN_MS));
        Ok(())
    }

    #[tokio::test]
    // #[tracing_test::traced_test]
    async fn mixer_channel_should_work_concurrently_and_properly_closed_channels() -> anyhow::Result<()> {
        const ITERATIONS: usize = 1000;

        let (tx, rx) = channel(uniform_default());

        let recv_task = tokio::task::spawn(async move { rx.collect::<Vec<_>>().await });

        let send_task =
            tokio::task::spawn(async move { futures::stream::iter(0..ITERATIONS).map(Ok).forward(tx).await });

        // This checks delivery and closure, so allow scheduling and sending time in addition
        // to the per-packet mixing delay, especially when the whole suite runs in parallel.
        let (mut received, send) = timeout(Duration::from_secs(5), async {
            futures::try_join!(recv_task, send_task)
        })
        .await
        .context("mixer did not deliver all messages and close")??;

        send?;
        received.sort_unstable();
        assert_eq!(received, (0..ITERATIONS).collect::<Vec<_>>());

        Ok(())
    }

    #[tokio::test]
    // #[tracing_test::traced_test]
    async fn mixer_channel_should_produce_mixed_output_from_the_supplied_input_using_sync_send() -> anyhow::Result<()> {
        const ITERATIONS: usize = 20; // highly unlikely that this produces the same order on the input given the size

        let (tx, rx) = channel(uniform_default());

        let input = (0..ITERATIONS).collect::<Vec<_>>();

        for i in input.iter() {
            tx.send(*i)?;
        }

        let mixed_output = timeout(
            2 * MAXIMUM_SINGLE_DELAY_DURATION,
            rx.take(ITERATIONS).collect::<Vec<_>>(),
        )
        .await?;

        tracing::info!(?input, ?mixed_output, "asserted data");
        assert_ne!(input, mixed_output);
        Ok(())
    }

    #[tokio::test]
    // #[tracing_test::traced_test]
    async fn mixer_channel_should_produce_mixed_output_from_the_supplied_input_using_async_send() -> anyhow::Result<()>
    {
        const ITERATIONS: usize = 20; // highly unlikely that this produces the same order on the input given the size

        let (mut tx, rx) = channel(uniform_default());

        let input = (0..ITERATIONS).collect::<Vec<_>>();

        for i in input.iter() {
            SinkExt::send(&mut tx, *i).await?;
        }

        let mixed_output = timeout(
            2 * MAXIMUM_SINGLE_DELAY_DURATION,
            rx.take(ITERATIONS).collect::<Vec<_>>(),
        )
        .await?;

        tracing::info!(?input, ?mixed_output, "asserted data");
        assert_ne!(input, mixed_output);
        Ok(())
    }

    #[tokio::test]
    // #[tracing_test::traced_test]
    async fn mixer_channel_should_produce_mixed_output_from_the_supplied_input_using_async_feed() -> anyhow::Result<()>
    {
        const ITERATIONS: usize = 20; // highly unlikely that this produces the same order on the input given the size

        let (mut tx, rx) = channel(uniform_default());

        let input = (0..ITERATIONS).collect::<Vec<_>>();

        for i in input.iter() {
            SinkExt::feed(&mut tx, *i).await?;
        }
        SinkExt::flush(&mut tx).await?;

        let mixed_output = timeout(
            2 * MAXIMUM_SINGLE_DELAY_DURATION,
            rx.take(ITERATIONS).collect::<Vec<_>>(),
        )
        .await?;

        tracing::info!(?input, ?mixed_output, "asserted data");
        assert_ne!(input, mixed_output);
        Ok(())
    }

    #[tokio::test]
    // #[tracing_test::traced_test]
    async fn mixer_channel_should_not_mix_the_order_if_the_min_delay_and_delay_range_is_0() -> anyhow::Result<()> {
        const ITERATIONS: usize = 40; // highly unlikely that this produces the same order on the input given the size

        let (tx, rx) = channel(MixerConfig::new_uniform(Duration::ZERO, Duration::ZERO));

        let input = (0..ITERATIONS).collect::<Vec<_>>();

        for i in input.iter() {
            tx.send(*i)?;
            tokio::time::sleep(std::time::Duration::from_micros(10)).await; // ensure we don't send too fast
        }

        let mixed_output = timeout(
            2 * MAXIMUM_SINGLE_DELAY_DURATION,
            rx.take(ITERATIONS).collect::<Vec<_>>(),
        )
        .await?;

        tracing::info!(?input, ?mixed_output, "asserted data");
        assert_eq!(input, mixed_output);

        Ok(())
    }

    #[tokio::test]
    async fn sender_should_return_closed_when_receiver_inactive() -> anyhow::Result<()> {
        let (tx, _rx) = channel::<i32>(uniform_default());

        // Simulate the receiver marking itself inactive (normally happens
        // in poll_next when sender_count drops to 0).
        tx.channel.receiver_active.store(false, Ordering::Relaxed);

        let result = tx.send(42);
        assert!(
            matches!(result, Err(SenderError::Closed)),
            "send with inactive receiver should return Closed, got: {result:?}"
        );
        Ok(())
    }

    /// Regression test for #7947 item 2: the receiver must not hold the channel
    /// mutex across its timer poll, otherwise a sender trying to push a new item
    /// would block until the original timer deadline expired.
    #[tokio::test]
    async fn sender_can_push_while_receiver_is_parked_on_timer() -> anyhow::Result<()> {
        // Mixer with a long minimum delay — the receiver's first poll will park on the
        // timer for at least this duration.
        let cfg = MixerConfig::new_uniform(Duration::from_millis(500), Duration::from_millis(1));
        let (tx, mut rx) = channel::<u32>(cfg);

        // Prime: push one item so the receiver's timer branch activates.
        tx.send(0)?;

        // Drive the receiver far enough to install the timer for the first item, then
        // try to push again from another task. If the mutex were held across the timer
        // poll, this second send would block for ~500 ms.
        let rx_task = tokio::task::spawn(async move {
            // Collect both items back.
            let first = rx.next().await;
            let second = rx.next().await;
            (first, second)
        });

        // Give the receiver a moment to enter the timer branch (it will have locked,
        // seen the not-yet-due item, stored the waker, unlocked, and started polling
        // the Delay).
        tokio::time::sleep(Duration::from_millis(50)).await;

        // The crucial assertion: this `send()` must return promptly — not block for
        // ~450 ms. We measure the latency of the send itself.
        let send_started = std::time::Instant::now();
        tx.send(1)?;
        let send_latency = send_started.elapsed();
        assert!(
            send_latency < Duration::from_millis(100),
            "sender was blocked by receiver's timer poll: send took {send_latency:?}"
        );

        // Sanity: both items eventually arrive.
        let (first, second) = timeout(Duration::from_millis(1500), rx_task)
            .await?
            .expect("receiver task should finish");
        assert!(first.is_some(), "first item must be received");
        assert!(second.is_some(), "second item must be received");
        Ok(())
    }

    /// Regression test: if the last sender drops after enqueueing items, the receiver
    /// must drain them before closing. Pre-fix the receiver returned `None` as soon as
    /// `sender_count == 0`, silently discarding anything still in the buffer.
    #[tokio::test]
    async fn receiver_drains_buffered_items_after_last_sender_drops() -> anyhow::Result<()> {
        let cfg = MixerConfig::new_uniform(Duration::ZERO, Duration::from_millis(1));
        let (tx, mut rx) = channel::<u32>(cfg);

        const ITERATIONS: usize = 16;
        for i in 0..ITERATIONS as u32 {
            tx.send(i)?;
        }

        // Drop the only sender. sender_count goes to 0, but buffer still has ITERATIONS items.
        drop(tx);

        // Must still yield every item before terminating.
        let mut received = 0usize;
        while let Some(_item) = timeout(Duration::from_millis(500), rx.next()).await? {
            received += 1;
        }
        assert_eq!(
            received,
            ITERATIONS,
            "receiver dropped {} pending items on sender shutdown",
            ITERATIONS - received
        );
        Ok(())
    }

    /// Regression test: all `Sender` clones push into the same shared heap,
    /// so items from different clones are drained by the single `Receiver`.
    ///
    /// Pre-fix (`MixerSink::clone` with per-clone heap): each clone has its own
    /// `BinaryHeap`; a separate receiver per clone would be required to observe
    /// all items. With a single receiver the other clone's items are silently lost.
    ///
    /// Post-fix (`Sender`/`Receiver` channel): one shared heap, one receiver
    /// sees every item regardless of which clone pushed it.
    #[tokio::test]
    async fn sender_clones_share_heap() -> anyhow::Result<()> {
        let cfg = MixerConfig::new_uniform(Duration::from_millis(50), Duration::from_millis(1));
        let (tx_a, mut rx) = channel::<u32>(cfg);
        let tx_b = tx_a.clone();

        tx_a.send(1)?;
        tx_b.send(2)?;
        drop(tx_a);
        drop(tx_b);

        // Single receiver must drain both items — proves the heap is shared.
        let mut got = vec![
            timeout(MAXIMUM_SINGLE_DELAY_DURATION + PROCESSING_LEEWAY, rx.next())
                .await?
                .expect("first item"),
            timeout(MAXIMUM_SINGLE_DELAY_DURATION + PROCESSING_LEEWAY, rx.next())
                .await?
                .expect("second item"),
        ];
        got.sort();
        assert_eq!(got, vec![1, 2]);
        assert!(rx.next().await.is_none(), "expected channel closed with no more items");
        Ok(())
    }

    #[tokio::test]
    async fn poll_ready_returns_pending_when_buffer_full() -> anyhow::Result<()> {
        let cfg = MixerConfig {
            capacity: 5,
            ..MixerConfig::new_uniform(Duration::ZERO, Duration::ZERO)
        };
        let (mut tx, _rx) = channel::<u32>(cfg);

        for i in 0..5 {
            tx.send(i)?;
        }

        // SinkExt::send should block because buffer is full. Verify with timeout.
        let result = timeout(Duration::from_millis(30), SinkExt::send(&mut tx, 99)).await;
        assert!(
            result.is_err(),
            "SinkExt::send should not complete when buffer is at capacity"
        );
        Ok(())
    }

    #[tokio::test]
    async fn send_returns_full_when_buffer_at_capacity() -> anyhow::Result<()> {
        let cfg = MixerConfig {
            capacity: 3,
            ..MixerConfig::new_uniform(Duration::ZERO, Duration::ZERO)
        };
        let (tx, _rx) = channel::<u32>(cfg);

        tx.send(1)?;
        tx.send(2)?;
        tx.send(3)?;

        let result = tx.send(4);
        assert!(
            matches!(result, Err(SenderError::Full)),
            "send should return Full when buffer is at capacity, got {result:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn send_succeeds_after_drain_frees_slot() -> anyhow::Result<()> {
        let cfg = MixerConfig {
            capacity: 3,
            ..MixerConfig::new_uniform(Duration::ZERO, Duration::ZERO)
        };
        let (tx, mut rx) = channel::<u32>(cfg);

        tx.send(1)?;
        tx.send(2)?;
        tx.send(3)?;

        assert!(
            matches!(tx.send(4), Err(SenderError::Full)),
            "send should fail at capacity"
        );

        // Drain one item — frees a slot.
        let drained = timeout(Duration::from_millis(100), rx.next()).await?;
        assert!(drained.is_some(), "should drain an item");

        // Now send must succeed.
        tx.send(5)?;
        Ok(())
    }

    #[tokio::test]
    async fn sink_backpressure_clears_after_receiver_drains_item() -> anyhow::Result<()> {
        let cfg = MixerConfig {
            capacity: 5,
            ..MixerConfig::new_uniform(Duration::ZERO, Duration::ZERO)
        };
        let (mut tx, mut rx) = channel::<u32>(cfg);

        for i in 0..5 {
            tx.send(i)?;
        }

        // Spawn a SinkExt::send — it will block at poll_ready.
        let send_task = tokio::task::spawn(async move {
            let _ = SinkExt::send(&mut tx, 42).await;
        });

        tokio::time::sleep(Duration::from_millis(30)).await;

        // Drain one item — frees a slot and wakes the blocked sender.
        let drained = rx.recv().await;
        assert!(drained.is_some(), "should drain one item");

        // The send task should now complete.
        let send_result = timeout(Duration::from_millis(100), send_task).await;
        assert!(send_result.is_ok(), "send task should complete after drain");

        Ok(())
    }

    /// A `poll_ready` that returned `Ready` must keep its slot until `start_send`, even when
    /// another sender tries to take it in between (#8802).
    #[tokio::test]
    async fn poll_ready_should_reserve_the_slot_it_promises_to_start_send() -> anyhow::Result<()> {
        let cfg = MixerConfig {
            capacity: 2,
            ..MixerConfig::new_uniform(Duration::ZERO, Duration::ZERO)
        };
        let (mut tx_a, _rx) = channel::<u32>(cfg);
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
    /// the channel.
    #[tokio::test]
    async fn dropping_a_sender_should_release_its_reserved_slot() -> anyhow::Result<()> {
        let cfg = MixerConfig {
            capacity: 1,
            ..MixerConfig::new_uniform(Duration::ZERO, Duration::ZERO)
        };
        let (mut tx_a, _rx) = channel::<u32>(cfg);
        futures::future::poll_fn(|cx| tx_a.poll_ready_unpin(cx)).await?;

        let mut tx_b = tx_a.clone();
        assert!(
            timeout(
                Duration::from_millis(30),
                futures::future::poll_fn(|cx| tx_b.poll_ready_unpin(cx))
            )
            .await
            .is_err(),
            "the whole capacity is reserved, so a second sender must park"
        );

        drop(tx_a);
        timeout(
            Duration::from_millis(30),
            futures::future::poll_fn(|cx| tx_b.poll_ready_unpin(cx)),
        )
        .await
        .context("dropping a sender must release its reservation")??;
        Ok(())
    }

    #[tokio::test]
    async fn capacity_does_not_affect_normal_operation_under_capacity() -> anyhow::Result<()> {
        let cfg = MixerConfig {
            capacity: 100,
            ..MixerConfig::new_uniform(Duration::ZERO, Duration::ZERO)
        };
        let (tx, mut rx) = channel::<u32>(cfg);

        const ITERATIONS: usize = 50;
        for i in 0..ITERATIONS as u32 {
            tx.send(i)?;
        }

        // Drop the sender so the receiver terminates when the buffer is drained.
        drop(tx);

        let mut received = 0usize;
        while let Some(_item) = timeout(Duration::from_millis(100), rx.next()).await? {
            received += 1;
        }
        assert_eq!(received, ITERATIONS, "all items must be delivered when under capacity");
        Ok(())
    }
}
