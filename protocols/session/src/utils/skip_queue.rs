use std::{
    collections::{BTreeMap, BTreeSet},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

use futures::FutureExt;
use tracing::instrument;

/// Internal type used by the [`skip_delay_channel`].
///
/// The queue holds at most one deadline per item: `deadlines` is the source of truth and `order`
/// indexes exactly those deadlines by release time. Re-arming an item therefore *replaces* its
/// deadline instead of queueing a second entry for it, however often it is re-armed. (An earlier
/// implementation kept a `BTreeSet` of entries ordered by deadline with an `Ord` that reported
/// `Ordering::Equal` for equal items regardless of deadline; that ordering is intransitive, so
/// `BTreeSet::replace` could insert a re-armed item next to its previous entry instead of
/// replacing it, and every duplicate was later released as its own retry.)
///
/// `T` must be `Clone` because an item is a key in both containers.
struct SkipDelayQueue<T> {
    /// The single deadline of every queued item.
    deadlines: BTreeMap<T, Instant>,
    /// Release order: `(deadline, item)` pairs, mirroring `deadlines`.
    order: BTreeSet<(Instant, T)>,
    next_wakeup: Option<futures_time::task::SleepUntil>,
    rx_waker: Option<Waker>,
    is_closed: bool,
}

/// An item with a deadline, which can be pushed into the [`SkipDelayQueue`].
///
/// For convenience, the type implements From traits from
/// `(T, Instant)`, `(T, Duration)` and `(T, Skip)`.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum DelayedItem<T> {
    /// Adds new (or replaces an existing) item with a deadline.
    New(T, Instant),
    /// Cancel a previously added item.
    Cancel(T),
}

/// A marker type for canceling items pushed into the [`SkipDelayQueue`].
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Skip;

impl<T> From<(T, Duration)> for DelayedItem<T> {
    fn from(value: (T, Duration)) -> Self {
        Self::New(value.0, Instant::now() + value.1)
    }
}

impl<T> From<(T, Instant)> for DelayedItem<T> {
    fn from(value: (T, Instant)) -> Self {
        Self::New(value.0, value.1)
    }
}

impl<T> From<(T, Skip)> for DelayedItem<T> {
    fn from(value: (T, Skip)) -> Self {
        Self::Cancel(value.0)
    }
}

impl<T: Ord + Clone> SkipDelayQueue<T> {
    /// Arms `item` for `at`, replacing any earlier deadline it had.
    fn arm(&mut self, item: T, at: Instant) {
        // Remove before inserting so both indexes hold the fresh item: `BTreeMap::insert` keeps
        // an Ord-equal key, which would leave `deadlines` holding a stale representative that a
        // `cancel_where` predicate reading a field `Ord` ignores would evaluate instead of the
        // item the receiver will yield.
        if let Some((old_item, old_at)) = self.deadlines.remove_entry(&item) {
            self.order.remove(&(old_at, old_item));
        }
        self.deadlines.insert(item.clone(), at);
        self.order.insert((at, item));
    }

    /// Drops `item`'s deadline, if it had one.
    fn disarm(&mut self, item: &T) {
        if let Some(old) = self.deadlines.remove(item) {
            self.order.remove(&(old, item.clone()));
        }
    }

    /// Cancels every item for which `matches` holds.
    fn cancel_matching(&mut self, matches: impl Fn(&T) -> bool) {
        let doomed: Vec<T> = self.deadlines.keys().filter(|item| matches(item)).cloned().collect();
        for item in doomed {
            self.disarm(&item);
        }
    }
}

impl<T> SkipDelayQueue<T> {
    const TOLERANCE: Duration = Duration::from_millis(5);

    /// Creates a new instance.
    ///
    /// As a common practice, [`futures::StreamExt::split`] can be called to
    /// get separate sending and receiving part of the queue.
    pub fn new() -> Self {
        Self {
            deadlines: BTreeMap::new(),
            order: BTreeSet::new(),
            next_wakeup: None,
            rx_waker: None,
            is_closed: false,
        }
    }
}

/// Receiver part for the [`skip_delay_channel`].
pub struct SkipDelayReceiver<T>(Arc<std::sync::Mutex<SkipDelayQueue<T>>>);

impl<T> Drop for SkipDelayReceiver<T> {
    #[instrument(name = "SkipDelayReceiver::drop", level = "trace", skip(self))]
    fn drop(&mut self) {
        // When the receiver is dropped, clear the poison and mark the queue as closed.
        self.0.clear_poison();
        let mut queue = self.0.lock().expect("cannot panic because poison is cleared");
        queue.is_closed = true;
        if let Some(waker) = queue.rx_waker.take() {
            waker.wake();
        }
    }
}

impl<T: Ord> futures::Stream for SkipDelayReceiver<T> {
    type Item = T;

    #[instrument(name = "SkipDelayReceiver::poll_next", level = "trace", skip(self, cx))]
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let Ok(mut queue) = self.0.lock() else {
            tracing::error!("poisoned mutex");
            return Poll::Ready(None);
        };

        // Wait until the timer is done, if any
        if let Some(next_wakeup) = queue.next_wakeup.as_mut() {
            tracing::trace!("polling timer");
            let _ = futures::ready!(next_wakeup.poll_unpin(cx));
            queue.next_wakeup = None;
        }

        tracing::trace!("timer finished");

        let now = Instant::now();
        // A cancelled item no longer occupies the queue at all, so the first entry is always a
        // live one and there is nothing to skip past.
        if let Some((at, _)) = queue.order.first() {
            return if at.saturating_duration_since(now) < SkipDelayQueue::<T>::TOLERANCE {
                // If the item is already in the past, yield it
                tracing::trace!("ready");
                let (_, item) = queue.order.pop_first().expect("the entry was just observed");
                queue.deadlines.remove(&item);
                Poll::Ready(Some(item))
            } else {
                // The next item is in the future, set up the timer and wake us up to start it
                tracing::trace!("pending new timer");
                queue.next_wakeup = Some(futures_time::task::sleep_until((*at).into()));
                cx.waker().wake_by_ref();
                Poll::Pending
            };
        }

        if !queue.is_closed {
            // Need more data, wake us up when some are added
            tracing::trace!("pending for data");
            queue.rx_waker = Some(cx.waker().clone());
            Poll::Pending
        } else {
            // We're done
            Poll::Ready(None)
        }
    }
}

/// Sender part for the [`skip_delay_channel`].
pub struct SkipDelaySender<T>(Option<Arc<std::sync::Mutex<SkipDelayQueue<T>>>>);

impl<T> Clone for SkipDelaySender<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> SkipDelaySender<T> {
    fn ensure_closure(&mut self) {
        if let Some(queue) = self.0.take() {
            let count_holders = Arc::strong_count(&queue);
            tracing::trace!(count_holders, "ensure_closure");

            // Check if the last holders are this instance and (potentially) the receiver
            if count_holders == 2 {
                Self::finalize_closure(queue);
            }
        }
    }

    fn finalize_closure(queue: Arc<std::sync::Mutex<SkipDelayQueue<T>>>) {
        tracing::trace!("finalize_closure");
        queue.clear_poison();
        let mut queue = queue.lock().expect("cannot panic because poison is cleared");
        queue.is_closed = true;
        if let Some(waker) = queue.rx_waker.take() {
            waker.wake();
        }
    }

    /// Forces closure of the queue (regardless of any remaining senders).
    pub fn force_close(&mut self) {
        if let Some(queue) = self.0.take() {
            Self::finalize_closure(queue);
        }
    }

    /// Cancels every item in the queue that satisfies `matches`, in one pass over the queue.
    ///
    /// This is the same as sending a [`Skip`] for each such item, except that the queue is locked and
    /// scanned once, however many items match. A cancelled item is removed from the queue outright, so
    /// the receiver does not need to be woken.
    pub fn cancel_where(&mut self, matches: impl Fn(&T) -> bool) -> Result<(), std::io::Error>
    where
        T: Ord + Clone,
    {
        if let Some(queue) = self.0.as_ref() {
            let mut queue = queue.lock().map_err(|_| std::io::ErrorKind::BrokenPipe)?;

            // This can happen only when the receiver was dropped.
            if queue.is_closed {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }

            queue.cancel_matching(matches);

            Ok(())
        } else {
            Err(std::io::ErrorKind::NotConnected.into())
        }
    }
}

impl<T: Ord + Clone> SkipDelaySender<T> {
    #[instrument(
        name = "SkipDelaySender::send_internal",
        level = "trace",
        skip(self, items, flush),
        ret
    )]
    fn send_internal<I: Iterator<Item = DelayedItem<T>>>(&self, items: I, flush: bool) -> Result<(), std::io::Error> {
        if let Some(queue) = self.0.as_ref() {
            let mut queue = queue.lock().map_err(|_| std::io::ErrorKind::BrokenPipe)?;

            // This can happen only when the receiver was dropped.
            if queue.is_closed {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }

            for item in items {
                match item {
                    DelayedItem::New(item, at) => {
                        tracing::trace!(at =  ?at.saturating_duration_since(Instant::now()), "inserting");
                        queue.arm(item, at);
                    }
                    DelayedItem::Cancel(item) => {
                        tracing::trace!("cancelling");
                        queue.disarm(&item);
                    }
                }
            }

            if flush {
                tracing::trace!("flushing");
                if let Some(waker) = queue.rx_waker.take() {
                    waker.wake();
                }
            }

            Ok(())
        } else {
            Err(std::io::ErrorKind::NotConnected.into())
        }
    }

    /// Sends the given single item and flushes the queue.
    pub fn send_one<I: Into<DelayedItem<T>>>(&mut self, item: I) -> Result<(), std::io::Error> {
        self.send_internal(std::iter::once(item.into()), true)
    }

    /// Sends many items at once and then flushes the queue.
    pub fn send_many<I: IntoIterator<Item = DelayedItem<T>>>(&mut self, items: I) -> Result<(), std::io::Error> {
        self.send_internal(items.into_iter(), true)
    }
}

impl<T> Drop for SkipDelaySender<T> {
    fn drop(&mut self) {
        self.ensure_closure();
    }
}

impl<T: Ord + Clone> futures::Sink<DelayedItem<T>> for SkipDelaySender<T> {
    type Error = std::io::Error;

    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        if self.0.is_some() {
            Poll::Ready(Ok(()))
        } else {
            Poll::Ready(Err(std::io::ErrorKind::NotConnected.into()))
        }
    }

    fn start_send(self: Pin<&mut Self>, item: DelayedItem<T>) -> Result<(), Self::Error> {
        self.send_internal(std::iter::once(item), false)
    }

    #[instrument(name = "SkipDelaySender::poll_flush", level = "trace", skip(self), ret)]
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        if let Some(queue) = self.0.as_ref() {
            let Ok(mut queue) = queue.lock() else {
                return Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()));
            };

            tracing::trace!("flushing");
            if let Some(waker) = queue.rx_waker.take() {
                waker.wake();
            }

            Poll::Ready(Ok(()))
        } else {
            Poll::Ready(Err(std::io::ErrorKind::NotConnected.into()))
        }
    }

    fn poll_close(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        if self.0.is_none() {
            return Poll::Ready(Err(std::io::ErrorKind::NotConnected.into()));
        }

        self.ensure_closure();
        Poll::Ready(Ok(()))
    }
}

/// A MPSC queue of [items](DelayedItem) with attached [`Instant`] that determines a deadline
/// at which it should be yielded from the [`Stream`](futures::Stream) side of the queue.
/// The queue also has the cancellation ability: an item that has been pushed into the
/// queue earlier can be canceled before it meets its deadline.
/// A canceled item will then be skipped in the output stream.
///
/// The items are internally sorted based on their deadline.
/// In a case when two items have equal deadlines, they are sorted according
/// to their values; therefore, items must implement [`Ord`].
///
/// If equal items are inserted, the deadline of the earlier one inserted is updated: an item is
/// queued at most once, so re-arming it moves its deadline instead of queueing it twice.
pub fn skip_delay_channel<T: Ord + Clone>() -> (SkipDelaySender<T>, SkipDelayReceiver<T>) {
    let queue = Arc::new(std::sync::Mutex::new(SkipDelayQueue::new()));
    (SkipDelaySender(Some(queue.clone())), SkipDelayReceiver(queue))
}

#[cfg(test)]
mod tests {
    use futures::{SinkExt, StreamExt, pin_mut};

    use super::*;

    /// The number of items currently queued, i.e. holding a deadline.
    fn queue_len<T: Ord + Clone>(tx: &SkipDelaySender<T>) -> usize {
        tx.0.as_ref()
            .map(|queue| {
                queue
                    .lock()
                    .expect("cannot panic because poison is cleared")
                    .deadlines
                    .len()
            })
            .unwrap_or(0)
    }

    #[test_log::test(tokio::test)]
    async fn skip_delay_queue_should_yield_items() -> anyhow::Result<()> {
        let (mut tx, rx) = skip_delay_channel();
        pin_mut!(rx);

        let now = Instant::now();
        tx.send((1, now + Duration::from_millis(100)).into()).await?;
        tx.close().await?;

        assert_eq!(Some(1), rx.next().await);
        assert!(now.elapsed() >= Duration::from_millis(100));
        assert_eq!(None, rx.next().await);

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn skip_delay_queue_should_replace_and_yield_items() -> anyhow::Result<()> {
        let (mut tx, rx) = skip_delay_channel();
        pin_mut!(rx);

        let now = Instant::now();
        tx.send((1, now + Duration::from_millis(100)).into()).await?;
        tx.send((1, now + Duration::from_millis(200)).into()).await?;
        tx.close().await?;

        assert_eq!(Some(1), rx.next().await);
        assert!(now.elapsed() >= Duration::from_millis(200));
        assert_eq!(None, rx.next().await);

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn skip_delay_queue_should_yield_items_from_multiple_senders() -> anyhow::Result<()> {
        let (mut tx, rx) = skip_delay_channel();
        pin_mut!(rx);

        let mut tx2 = tx.clone();

        let now = Instant::now();
        tx.send((2, now + Duration::from_millis(100)).into()).await?;
        tx.close().await?;

        tx2.send((1, now + Duration::from_millis(150)).into()).await?;
        tx2.close().await?;

        assert_eq!(Some(2), rx.next().await);
        assert!(now.elapsed() >= Duration::from_millis(100));
        assert_eq!(Some(1), rx.next().await);
        assert!(now.elapsed() >= Duration::from_millis(150));

        assert_eq!(None, rx.next().await);

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn skip_delay_queue_yielded_items_should_be_apart() -> anyhow::Result<()> {
        let (mut tx, rx) = skip_delay_channel();
        pin_mut!(rx);

        let now1 = Instant::now();
        tx.send((1, now1 + Duration::from_millis(100)).into()).await?;
        let now2 = Instant::now();
        tx.send((2, now2 + Duration::from_millis(200)).into()).await?;
        tx.close().await?;

        assert_eq!(Some(1), rx.next().await);
        assert!(now1.elapsed() >= Duration::from_millis(100));
        assert_eq!(Some(2), rx.next().await);
        assert!(now2.elapsed() >= Duration::from_millis(200));

        assert_eq!(None, rx.next().await);

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn skip_delay_queue_should_not_yield_cancelled_items() -> anyhow::Result<()> {
        let (mut tx, rx) = skip_delay_channel();
        pin_mut!(rx);

        let now = Instant::now();
        tx.send((1, now + Duration::from_millis(100)).into()).await?;
        tx.send((1, Skip).into()).await?;
        tx.close().await?;

        assert_eq!(None, rx.next().await);

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn skip_delay_queue_should_not_yield_items_cancelled_by_a_predicate() -> anyhow::Result<()> {
        let (mut tx, rx) = skip_delay_channel();
        pin_mut!(rx);

        let now = Instant::now();
        for item in 1..=5 {
            tx.send((item, now + Duration::from_millis(50)).into()).await?;
        }
        tx.cancel_where(|item| (2..=4).contains(item))?;
        tx.close().await?;

        assert_eq!(vec![1, 5], rx.collect::<Vec<_>>().await);

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn skip_delay_queue_should_not_cancel_by_a_predicate_once_the_receiver_is_gone() {
        let (mut tx, rx) = skip_delay_channel::<u32>();
        drop(rx);

        assert!(matches!(
            tx.cancel_where(|_| true),
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe
        ));
    }

    #[test_log::test(tokio::test)]
    async fn skip_delay_queue_should_yield_past_items_immediately() -> anyhow::Result<()> {
        let (mut tx, rx) = skip_delay_channel();
        pin_mut!(rx);

        let now = Instant::now();
        tx.send((1, now).into()).await?;
        tx.send((2, now).into()).await?;
        tx.close().await?;

        let now = Instant::now();
        assert_eq!(Some(1), rx.next().await);
        assert_eq!(Some(2), rx.next().await);
        assert_eq!(None, rx.next().await);

        assert!(now.elapsed() < Duration::from_millis(25));

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn skip_delay_queue_should_not_yield_future_cancelled_items() -> anyhow::Result<()> {
        let (mut tx, rx) = skip_delay_channel();
        pin_mut!(rx);

        let now = Instant::now();
        tx.send((1, now).into()).await?;
        tx.send((2, now + Duration::from_millis(100)).into()).await?;
        tx.send((2, Skip).into()).await?;
        tx.close().await?;

        assert_eq!(Some(1), rx.next().await);
        assert_eq!(None, rx.next().await);
        assert!(now.elapsed() < Duration::from_millis(50));

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn skip_delay_queue_should_discard_duplicate_entries() -> anyhow::Result<()> {
        let (mut tx, rx) = skip_delay_channel();
        pin_mut!(rx);

        let now = Instant::now();
        tx.send((1, now).into()).await?;
        tx.send((1, now).into()).await?;
        tx.close().await?;

        assert_eq!(Some(1), rx.next().await);
        assert_eq!(None, rx.next().await);

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn skip_delay_queue_should_yield_items_in_order() -> anyhow::Result<()> {
        let (mut tx, rx) = skip_delay_channel();
        pin_mut!(rx);

        let now = Instant::now();
        tx.send((2, now).into()).await?;
        tx.send((1, now).into()).await?;
        tx.close().await?;

        assert_eq!(Some(1), rx.next().await);
        assert_eq!(Some(2), rx.next().await);
        assert_eq!(None, rx.next().await);

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn skip_delay_queue_should_yield_fed_items_in_order() -> anyhow::Result<()> {
        let (mut tx, rx) = skip_delay_channel();
        pin_mut!(rx);

        let now = Instant::now();
        tx.feed((2, now).into()).await?;
        tx.feed((1, now).into()).await?;
        tx.flush().await?;
        tx.close().await?;

        assert_eq!(Some(1), rx.next().await);
        assert_eq!(Some(2), rx.next().await);
        assert_eq!(None, rx.next().await);

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn skip_delay_queue_should_not_send_items_when_closed() -> anyhow::Result<()> {
        let (mut tx, rx) = skip_delay_channel();
        pin_mut!(rx);
        tx.close().await?;

        let now = Instant::now();
        tx.send((1, now).into()).await.unwrap_err();
        tx.close().await.unwrap_err();

        assert_eq!(None, rx.next().await);

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn skip_delay_queue_should_continuously_yield_items() -> anyhow::Result<()> {
        let (mut tx, rx) = skip_delay_channel();

        let items = [5, 2, 1, 4, 3];

        let now = Instant::now();
        let timed_items = (0..5)
            .map(|i| (items[i], now + Duration::from_millis(100) * (i as u32)))
            .collect::<Vec<_>>();

        let timed_items_clone = timed_items.clone();
        let jh = hopr_utils::runtime::prelude::spawn(async move {
            for (n, time) in timed_items_clone {
                tx.send((n, time).into()).await?;
                hopr_utils::runtime::prelude::sleep(Duration::from_millis(50)).await;
            }
            tx.close().await?;
            Ok::<_, std::io::Error>(())
        });

        let collected = rx.map(|item| (item, Instant::now())).collect::<Vec<_>>().await;

        assert_eq!(timed_items.len(), collected.len());

        for (i, (item, received_at)) in collected.into_iter().enumerate() {
            assert_eq!(timed_items[i].0, item);
            if received_at < timed_items[i].1 {
                assert!(timed_items[i].1.saturating_duration_since(received_at) < Duration::from_millis(20));
            } else {
                assert!(received_at.saturating_duration_since(timed_items[i].1) < Duration::from_millis(20));
            }
        }

        jh.await??;
        Ok(())
    }

    /// Re-arming an item must replace its deadline instead of queueing a second entry for it.
    ///
    /// The retry pipelines re-arm the same frame over and over — the receiver on every arriving
    /// segment of the frame, the sender on every elapsed retry round — so a queue that grows a
    /// duplicate entry per re-arm releases one retry per duplicate.
    #[test_log::test(tokio::test)]
    async fn skip_delay_queue_should_not_duplicate_an_item_when_rearmed() -> anyhow::Result<()> {
        let (mut tx, rx) = skip_delay_channel();
        pin_mut!(rx);

        let now = Instant::now();
        for id in 0..12u32 {
            tx.send((id, now + Duration::from_millis(u64::from(id) + 1)).into())
                .await?;
        }
        // Re-arm the first item past all the others, as a retry does when its deadline moves out.
        tx.send((0, now + Duration::from_millis(1000)).into()).await?;

        assert_eq!(12, queue_len(&tx), "re-arming must replace the item's deadline");

        // Everything but the re-armed item is due within 12 ms; the re-armed one is not.
        let deadline = tokio::time::Instant::now() + Duration::from_millis(250);
        let mut seen = Vec::new();
        while let Ok(Some(item)) = tokio::time::timeout_at(deadline, rx.next()).await {
            seen.push(item);
        }
        seen.sort_unstable();
        assert_eq!(
            (1..12).collect::<Vec<_>>(),
            seen,
            "each item must be yielded exactly once"
        );

        Ok(())
    }

    /// Many frames re-armed on every arriving segment, as the incoming-retry queue is, must yield
    /// each frame once however many of its segments arrive between its arming and its deadline.
    #[test_log::test(tokio::test)]
    async fn skip_delay_queue_should_yield_a_rearmed_item_exactly_once() -> anyhow::Result<()> {
        const RTO_MS: u64 = 200;

        let (mut tx, rx) = skip_delay_channel();
        pin_mut!(rx);

        let now = Instant::now();
        let (frames, segments) = (30u32, 4u32);
        let mut arrival = 0u64;
        for _segment in 0..segments {
            for frame in 0..frames {
                tx.send((frame, now + Duration::from_millis(arrival + RTO_MS)).into())
                    .await?;
                arrival += 1;
            }
        }

        assert_eq!(frames as usize, queue_len(&tx), "one entry per frame while queued");

        let mut released = std::collections::BTreeMap::new();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(arrival + 3 * RTO_MS);
        while let Ok(Some(frame)) = tokio::time::timeout_at(deadline, rx.next()).await {
            *released.entry(frame).or_insert(0) += 1;
        }

        assert_eq!(frames as usize, released.len(), "every frame must be released");
        assert!(
            released.values().all(|count| *count == 1),
            "each frame must be released once, got {released:?}"
        );

        Ok(())
    }

    /// An item type whose `Ord` deliberately ignores a field, as [`crate::utils::RetriedFrameId`]
    /// ignores `retry_count`: the queue must let a `cancel_where` predicate see the freshest value
    /// of a re-armed item, i.e. the one the receiver would yield.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct PartialOrdItem {
        id: u32,
        generation: u64,
    }

    impl Ord for PartialOrdItem {
        fn cmp(&self, other: &Self) -> std::cmp::Ordering {
            self.id.cmp(&other.id)
        }
    }

    impl PartialOrd for PartialOrdItem {
        fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
            Some(self.cmp(other))
        }
    }

    #[test_log::test(tokio::test)]
    async fn skip_delay_queue_should_cancel_a_rearmed_item_by_its_freshest_value() -> anyhow::Result<()> {
        let (mut tx, rx) = skip_delay_channel();
        pin_mut!(rx);

        let now = Instant::now();
        tx.send((PartialOrdItem { id: 1, generation: 1 }, now + Duration::from_millis(50)).into())
            .await?;
        // Re-arm with a new generation: `Ord` treats both as the same item.
        tx.send((PartialOrdItem { id: 1, generation: 2 }, now + Duration::from_millis(50)).into())
            .await?;

        // A predicate on the field `Ord` ignores must see the fresh generation and cancel the item.
        tx.cancel_where(|item| item.generation == 2)?;

        let deadline = tokio::time::Instant::now() + Duration::from_millis(150);
        let mut seen = Vec::new();
        while let Ok(Some(item)) = tokio::time::timeout_at(deadline, rx.next()).await {
            seen.push(item);
        }

        assert!(
            seen.is_empty(),
            "the re-armed item must be cancelled by its fresh generation, got {seen:?}"
        );

        Ok(())
    }
}
